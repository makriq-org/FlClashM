//! ByeDPI CLI option tokenizer and schema validator (`cli_schema.json`).

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;
use serde::Deserialize;
use url::Url;

use crate::CompilerError;
use crate::netpolicy::has_control_chars;

const CLI_SCHEMA_JSON: &str = include_str!("../data/cli_schema.json");

#[derive(Clone, Debug, Deserialize)]
struct CliOption {
    short: String,
    long: String,
    kind: String,
    scope: String,
    repeatable: bool,
    contexts: Vec<String>,
    forbidden: Option<String>,
}

fn cli_options() -> &'static [CliOption] {
    static CACHE: OnceLock<Vec<CliOption>> = OnceLock::new();
    CACHE.get_or_init(|| {
        serde_json::from_str(CLI_SCHEMA_JSON).expect("embedded cli_schema.json must be valid")
    })
}

/// Tokenizes and validates a ByeDPI strategy string against `cli_schema.json`.
pub(crate) fn cli_arguments(source: &str, context: &str) -> Result<Vec<String>, CompilerError> {
    let arguments = split_arguments(source)?;
    if arguments.is_empty() {
        return Err(CompilerError::ValidationFailed(
            "ByeDPI strategy requires at least one option".to_owned(),
        ));
    }

    let options = cli_options();
    let mut by_long: HashMap<&str, &CliOption> = HashMap::with_capacity(options.len());
    let mut by_short: HashMap<&str, &CliOption> = HashMap::with_capacity(options.len());
    for opt in options {
        by_long.insert(opt.long.as_str(), opt);
        by_short.insert(opt.short.as_str(), opt);
    }

    let mut seen: HashSet<String> = HashSet::new();
    let mut group: usize = 0;

    let mut record = |option: &CliOption, value: &str| -> Result<(), CompilerError> {
        if option.forbidden.is_some() {
            return Err(CompilerError::ValidationFailed(format!(
                "ByeDPI option is forbidden: {}",
                option.long
            )));
        }
        if !option.contexts.iter().any(|c| c == context) {
            return Err(CompilerError::ValidationFailed(format!(
                "ByeDPI option unavailable in this context: {}",
                option.long
            )));
        }
        if option.kind != "none" && !valid_cli_value(&option.kind, value) {
            return Err(CompilerError::ValidationFailed(format!(
                "invalid value for ByeDPI option: {}",
                option.long
            )));
        }
        let scope = if option.scope == "process" {
            "process".to_owned()
        } else {
            group.to_string()
        };
        let key = format!("{scope}:{}", option.long);
        if seen.contains(&key) && !option.repeatable {
            return Err(CompilerError::ValidationFailed(format!(
                "repeated ByeDPI option: {}",
                option.long
            )));
        }
        seen.insert(key);
        if option.scope == "groupSeparator" {
            group += 1;
        }
        Ok(())
    };

    let mut i = 0;
    while i < arguments.len() {
        let argument = &arguments[i];
        if let Some(long_part) = argument.strip_prefix("--") {
            let (name, mut value, has_value) = match long_part.split_once('=') {
                Some((n, v)) => (n, v.to_owned(), true),
                None => (long_part, String::new(), false),
            };
            let Some(&option) = by_long.get(name) else {
                return Err(CompilerError::ValidationFailed(format!(
                    "unknown ByeDPI option: {name}"
                )));
            };
            if option.kind != "none" {
                if !has_value {
                    i += 1;
                    if i >= arguments.len() {
                        return Err(CompilerError::ValidationFailed(
                            "ByeDPI option requires a value".to_owned(),
                        ));
                    }
                    value = arguments[i].clone();
                }
            } else if has_value {
                return Err(CompilerError::ValidationFailed(
                    "ByeDPI flag does not take a value".to_owned(),
                ));
            }
            record(option, &value)?;
            i += 1;
            continue;
        }

        if !argument.starts_with('-') || argument.len() == 1 {
            return Err(CompilerError::ValidationFailed(
                "unexpected ByeDPI positional argument".to_owned(),
            ));
        }

        let mut offset = 1;
        while offset < argument.len() {
            let Some(ch) = argument[offset..].chars().next() else {
                break;
            };
            let next_offset = offset + ch.len_utf8();
            let short_slice = &argument[offset..next_offset];
            let Some(&option) = by_short.get(short_slice) else {
                return Err(CompilerError::ValidationFailed(
                    "unknown ByeDPI short option".to_owned(),
                ));
            };
            let value = if option.kind != "none" {
                let val = if next_offset < argument.len() {
                    argument[next_offset..].to_owned()
                } else {
                    i += 1;
                    if i >= arguments.len() {
                        return Err(CompilerError::ValidationFailed(
                            "ByeDPI option requires a value".to_owned(),
                        ));
                    }
                    arguments[i].clone()
                };
                offset = argument.len();
                val
            } else {
                offset = next_offset;
                String::new()
            };
            record(option, &value)?;
        }
        i += 1;
    }

    Ok(arguments)
}

fn split_arguments(source: &str) -> Result<Vec<String>, CompilerError> {
    let mut args = Vec::new();
    let mut buffer = String::new();
    let mut quote: Option<char> = None;
    let mut escape = false;

    for r in source.chars() {
        if escape {
            buffer.push(r);
            escape = false;
        } else if r == '\\' {
            escape = true;
        } else if let Some(q) = quote {
            if r == q {
                quote = None;
            } else {
                buffer.push(r);
            }
        } else if r == '\'' || r == '"' {
            quote = Some(r);
        } else if r.is_whitespace() {
            if !buffer.is_empty() {
                args.push(std::mem::take(&mut buffer));
            }
        } else {
            buffer.push(r);
        }
    }
    if quote.is_some() || escape {
        return Err(CompilerError::ValidationFailed(
            "incomplete ByeDPI quote or escape".to_owned(),
        ));
    }
    if !buffer.is_empty() {
        args.push(buffer);
    }
    Ok(args)
}

fn int_range(value: &str, min: i64, max: i64) -> bool {
    value.parse::<i64>().is_ok_and(|n| n >= min && n <= max)
}

fn cli_range(value: &str, min: i64, max: i64) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^(\d+)(?:-(\d+))?$").expect("valid regex"));
    let Some(caps) = re.captures(value) else {
        return false;
    };
    let Ok(first) = caps[1].parse::<i64>() else {
        return false;
    };
    let last = match caps.get(2) {
        Some(m) => match m.as_str().parse::<i64>() {
            Ok(v) => v,
            Err(_) => return false,
        },
        None => first,
    };
    first >= min && last >= first && last <= max
}

fn enum_cli(value: &str, allowed: &[&str], priority: bool) -> bool {
    if value.is_empty() {
        return false;
    }
    for part in value.split(',') {
        if allowed.contains(&part) {
            continue;
        }
        if priority
            && let Some(num) = part.strip_prefix("p=")
            && num.parse::<f64>().is_ok_and(f64::is_finite)
        {
            continue;
        }
        return false;
    }
    true
}

fn valid_cli_value(kind: &str, value: &str) -> bool {
    if value.is_empty() {
        return false;
    }
    static TCP_TIMEOUT: OnceLock<Regex> = OnceLock::new();
    static TLS_TIMEOUT: OnceLock<Regex> = OnceLock::new();
    static POSITION: OnceLock<Regex> = OnceLock::new();
    static FAKE_TLS: OnceLock<Regex> = OnceLock::new();
    static ESCAPED: OnceLock<Regex> = OnceLock::new();

    match kind {
        "none" => true,
        "text" => !has_control_chars(value),
        "address" => Url::parse(&format!("socket://{value}"))
            .is_ok_and(|u| u.host_str().is_some_and(|h| !h.is_empty()) && u.port().is_none()),
        "bufferSize" => int_range(value, 1, 536_870_911),
        "connectionLimit" => int_range(value, 1, 32_766),
        "debugLevel" => int_range(value, 0, 2),
        "positiveInteger" => int_range(value, 1, 2_147_483_647),
        "nonNegativeInteger" => int_range(value, 0, 2_147_483_647),
        "uint8" => int_range(value, 1, 255),
        "tcpTimeout" => TCP_TIMEOUT
            .get_or_init(|| Regex::new(r"^\d+(?:\.\d+)?(?::\d+(?:\.\d+)?)?$").expect("valid regex"))
            .is_match(value),
        "tlsTimeout" => TLS_TIMEOUT
            .get_or_init(|| {
                Regex::new(r"^\d+(?:\.\d+)?(?::\d+(?:\.\d+)?(?::\d+(?:\.\d+)?)?)?$")
                    .expect("valid regex")
            })
            .is_match(value),
        "autoDetect" => enum_cli(
            value,
            &[
                "t", "r", "s", "n", "c", "torst", "redirect", "ssl_err", "none", "conn",
            ],
            true,
        ),
        "autoMode" => enum_cli(
            value,
            &["s", "o", "n", "swop", "onreconn", "noreconn"],
            false,
        ),
        "inlineData" => value.starts_with(':') && value.len() > 1,
        "protocolList" => enum_cli(
            value,
            &["t", "h", "u", "i", "tls", "http", "udp", "ipv4"],
            false,
        ),
        "portRange" => cli_range(value, 1, 65535),
        "positiveRange" => cli_range(value, 1, 2_147_483_647),
        "position" => POSITION
            .get_or_init(|| {
                Regex::new(r"^-?(?:0[xX][0-9a-fA-F]+|0[0-7]+|\d+)(?::[1-9]\d*(?::\d+)?)?(?:\+[shn][shemrn]{0,2})?$")
                    .expect("valid regex")
            })
            .is_match(value),
        "tlsRecordPosition" => {
            let re = POSITION.get_or_init(|| {
                Regex::new(r"^-?(?:0[xX][0-9a-fA-F]+|0[0-7]+|\d+)(?::[1-9]\d*(?::\d+)?)?(?:\+[shn][shemrn]{0,2})?$")
                    .expect("valid regex")
            });
            if !re.is_match(value) {
                return false;
            }
            let raw = value
                .split(':')
                .next()
                .unwrap_or("")
                .split('+')
                .next()
                .unwrap_or("");
            let negative = raw.starts_with('-');
            let unsigned = raw.strip_prefix('-').unwrap_or(raw);
            let parsed = if let Some(hex_str) =
                unsigned.strip_prefix("0x").or_else(|| unsigned.strip_prefix("0X"))
            {
                i64::from_str_radix(hex_str, 16)
            } else if unsigned.len() > 1 && unsigned.starts_with('0') {
                i64::from_str_radix(unsigned, 8)
            } else {
                unsigned.parse::<i64>()
            };
            let Ok(mut n) = parsed else {
                return false;
            };
            if negative {
                n = -n;
            }
            n <= 65535
        }
        "fakeTlsModifiers" => {
            let re = FAKE_TLS
                .get_or_init(|| Regex::new(r"^(?:m|msize)=\d+$").expect("valid regex"));
            value
                .split(',')
                .all(|part| matches!(part, "r" | "o" | "rand" | "orig") || re.is_match(part))
        }
        "escapedCharacter" => {
            value.chars().count() == 1
                || ESCAPED
                    .get_or_init(|| {
                        Regex::new(r"^\\(?:[rntrfbva\\]|x[0-9a-fA-F]{2}|[0-7]{1,3})$")
                            .expect("valid regex")
                    })
                    .is_match(value)
        }
        "httpModifiers" => enum_cli(
            value,
            &["h", "d", "r", "hcsmix", "dcsmix", "rmspace"],
            false,
        ),
        _ => false,
    }
}
