//! Android profile split-tunneling package selector resolution (`tun.include-package`
//! / `tun.exclude-package` and `-file` / `-url` lists).

use std::collections::{BTreeMap, HashSet};

use fancy_regex::Regex as FancyRegex;
use serde_json::{Map, Value};
use url::Url;

use crate::CompilerError;
use crate::defaults::{object_cloned, sprint_value};

/// Owned-setting key mirroring Dart/Go `vpn.access-control`.
pub const ACCESS_CONTROL_SETTING_KEY: &str = "vpn.access-control";

struct Selector {
    pattern: String,
    include: bool,
    scan: bool,
    inline: bool,
    regex: Option<FancyRegex>,
}

fn parse_selector(value: &str, inline: bool) -> Result<Selector, CompilerError> {
    let raw = value.trim();
    let (include, pattern) = if let Some(rest) = raw.strip_prefix('!') {
        (false, rest.trim())
    } else {
        (true, raw)
    };
    if pattern.is_empty() {
        return Err(CompilerError::ValidationFailed(
            "empty Android package selector".to_owned(),
        ));
    }
    let mut scan = false;
    let mut expression = String::new();
    for prefix in ["re:", "regex:", "regexp:"] {
        if let Some(rest) = pattern.strip_prefix(prefix) {
            scan = true;
            expression = rest.to_owned();
            break;
        }
    }
    if !scan && pattern.contains('*') {
        scan = true;
        let escaped = regex::escape(pattern).replace(r"\*", ".*");
        expression = format!("^{escaped}$");
    }
    let regex = if scan {
        let compiled = FancyRegex::new(&expression).map_err(|_| {
            CompilerError::ValidationFailed("invalid Android package regular expression".to_owned())
        })?;
        Some(compiled)
    } else {
        None
    };
    Ok(Selector {
        pattern: pattern.to_owned(),
        include,
        scan,
        inline,
        regex,
    })
}

fn parse_selectors(value: Option<&Value>, inline: bool) -> Result<Vec<Selector>, CompilerError> {
    let Some(val) = value else {
        return Ok(Vec::new());
    };
    if val.is_null() {
        return Ok(Vec::new());
    }
    let items: Vec<Value> = if let Some(s) = val.as_str() {
        vec![Value::String(s.to_owned())]
    } else if let Some(arr) = val.as_array() {
        arr.clone()
    } else {
        return Err(CompilerError::ValidationFailed(
            "package selectors must be a list or string".to_owned(),
        ));
    };
    let mut result = Vec::with_capacity(items.len());
    for item in items {
        let trimmed = sprint_value(&item).trim().to_owned();
        if trimmed.is_empty() {
            continue;
        }
        result.push(parse_selector(&trimmed, inline)?);
    }
    Ok(result)
}

fn is_http_url(value: &str) -> bool {
    Url::parse(value).is_ok_and(|u| {
        u.host_str().is_some_and(|h| !h.is_empty()) && matches!(u.scheme(), "http" | "https")
    })
}

fn package_urls(
    value: Option<&Value>,
    prefer_url: bool,
    field: &str,
    diagnostics: &mut Vec<String>,
) -> Result<Vec<String>, CompilerError> {
    let Some(val) = value else {
        return Ok(Vec::new());
    };
    if val.is_null() {
        return Ok(Vec::new());
    }
    let items: Vec<Value> = match val.as_array() {
        Some(arr) => arr.clone(),
        None => vec![val.clone()],
    };
    let mut urls = Vec::new();
    let mut seen = HashSet::new();
    let mut ignored = false;

    for item in items {
        let mut address = String::new();
        let mut local = String::new();
        if let Some(s) = item.as_str() {
            let trimmed = s.trim();
            if is_http_url(trimmed) {
                address = trimmed.to_owned();
            } else if prefer_url && !trimmed.is_empty() {
                return Err(CompilerError::ValidationFailed(
                    "package source must be an HTTP(S) URL".to_owned(),
                ));
            } else {
                local = trimmed.to_owned();
            }
        } else if let Some(descriptor) = item.as_object() {
            if let Some(p) = descriptor.get("path")
                && !p.is_null()
            {
                local = sprint_value(p).trim().to_owned();
            }
            if let Some(u) = descriptor.get("url")
                && !u.is_null()
            {
                address = sprint_value(u).trim().to_owned();
            }
            if prefer_url && address.is_empty() {
                if is_http_url(&local) {
                    address = std::mem::take(&mut local);
                } else if !local.is_empty() {
                    return Err(CompilerError::ValidationFailed(
                        "package source must be an HTTP(S) URL".to_owned(),
                    ));
                }
            }
            if !address.is_empty() && !is_http_url(&address) {
                return Err(CompilerError::ValidationFailed(
                    "invalid package source URL".to_owned(),
                ));
            }
        } else {
            return Err(CompilerError::ValidationFailed(
                "package source must be a string or map".to_owned(),
            ));
        }

        ignored |= !local.is_empty();
        if !address.is_empty() && seen.insert(address.clone()) {
            urls.push(address);
        }
    }

    if ignored {
        diagnostics.push(format!(
            "Android ignored unsupported local profile path `{field}`."
        ));
    }
    Ok(urls)
}

fn parse_package_body(body: &str) -> Result<Vec<Selector>, CompilerError> {
    let mut values = Vec::new();
    for raw_line in body.lines() {
        let mut line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line.strip_prefix('-') {
            line = rest.trim();
        }
        if let Some((before, _)) = line.split_once(" #") {
            line = before.trim();
        }
        if !line.is_empty() && !line.starts_with('#') {
            values.push(Value::String(line.to_owned()));
        }
    }
    parse_selectors(Some(&Value::Array(values)), false)
}

pub(crate) fn strip_package_rules(config: &mut Map<String, Value>) {
    let Some(tun) = config.get_mut("tun").and_then(Value::as_object_mut) else {
        return;
    };
    for key in [
        "include-package",
        "exclude-package",
        "include-package-file",
        "include-package-url",
        "exclude-package-file",
        "exclude-package-url",
    ] {
        tun.shift_remove(key);
    }
}

pub(crate) fn split_packages(
    config: &mut Map<String, Value>,
    profile_id: &str,
    installed_packages: Option<&[String]>,
    package_lists: Option<&BTreeMap<String, String>>,
    diagnostics: &mut Vec<String>,
) -> Result<Option<Map<String, Value>>, CompilerError> {
    let mut tun = object_cloned(config.get("tun"));
    let mut groups: [Vec<Selector>; 2] = [Vec::new(), Vec::new()];
    let mut has_source = false;
    let mut need_inventory = false;

    for (index, mode) in ["include", "exclude"].into_iter().enumerate() {
        let field = format!("tun.{mode}-package");
        let inline = parse_selectors(tun.get(&format!("{mode}-package")), true)?;
        for s in &inline {
            need_inventory |= s.scan;
        }
        groups[index] = inline;

        let mut urls = Vec::new();
        for kind in ["file", "url"] {
            let raw = tun.get(&format!("{mode}-package-{kind}"));
            need_inventory |= raw.is_some_and(|v| !v.is_null());
            let sources =
                package_urls(raw, kind == "url", &format!("{field}-{kind}"), diagnostics)?;
            urls.extend(sources);
        }
        has_source |= !urls.is_empty();
        if !urls.is_empty() {
            let Some(store) = package_lists else {
                return Err(CompilerError::ValidationFailed(
                    "package list store is required".to_owned(),
                ));
            };
            for address in urls {
                let scoped_key = format!("{profile_id}:{address}");
                let body = store
                    .get(&scoped_key)
                    .or_else(|| store.get(&address))
                    .ok_or_else(|| {
                        CompilerError::ValidationFailed(format!(
                            "package list unavailable: {address}"
                        ))
                    })?;
                let parsed = parse_package_body(body)?;
                groups[index].extend(parsed);
            }
        }
    }

    if !groups[0].is_empty() && !groups[1].is_empty() {
        return Err(CompilerError::ValidationFailed(
            "Android profile split tunneling requires either include or exclude selectors"
                .to_owned(),
        ));
    }

    let mut inventory: Vec<String> = Vec::new();
    if need_inventory && (has_source || !groups[0].is_empty() || !groups[1].is_empty()) {
        let Some(installed) = installed_packages else {
            return Err(CompilerError::ValidationFailed(
                "installed package inventory is unavailable".to_owned(),
            ));
        };
        if installed.is_empty() {
            return Err(CompilerError::ValidationFailed(
                "installed package inventory is empty; check installed applications permission"
                    .to_owned(),
            ));
        }
        inventory = installed.iter().map(|p| p.trim().to_owned()).collect();
    }

    let mut access: Option<Map<String, Value>> = None;
    for (index, mode) in ["include", "exclude"].into_iter().enumerate() {
        if groups[index].is_empty() {
            if has_source {
                tun.shift_remove(&format!("{mode}-package"));
            }
            continue;
        }
        let mut resolved: Vec<String> = Vec::new();
        let mut exists: HashSet<String> = HashSet::new();

        let apply = |name: &str,
                     include: bool,
                     resolved: &mut Vec<String>,
                     exists: &mut HashSet<String>| {
            if include {
                if exists.insert(name.to_owned()) {
                    resolved.push(name.to_owned());
                }
            } else if exists.remove(name)
                && let Some(pos) = resolved.iter().position(|v| v == name)
            {
                resolved.remove(pos);
            }
        };

        for s in &groups[index] {
            if inventory.is_empty() {
                if !s.scan && s.inline {
                    apply(&s.pattern, s.include, &mut resolved, &mut exists);
                }
                continue;
            }
            for name in &inventory {
                if name.is_empty() {
                    continue;
                }
                let matched = if let Some(re) = &s.regex {
                    re.is_match(name).map_err(|_| {
                        CompilerError::ValidationFailed(
                            "package regular expression exceeded limits".to_owned(),
                        )
                    })?
                } else {
                    name == &s.pattern
                };
                if matched {
                    apply(name, s.include, &mut resolved, &mut exists);
                }
            }
        }

        let resolved_vals: Vec<Value> = resolved.into_iter().map(Value::String).collect();
        tun.insert(
            format!("{mode}-package"),
            Value::Array(resolved_vals.clone()),
        );

        let mut acc = Map::new();
        acc.insert("enable".to_owned(), Value::Bool(true));
        if index == 0 {
            acc.insert(
                "mode".to_owned(),
                Value::String("acceptSelected".to_owned()),
            );
            acc.insert("acceptList".to_owned(), Value::Array(resolved_vals));
            acc.insert("rejectList".to_owned(), Value::Array(Vec::new()));
        } else {
            acc.insert(
                "mode".to_owned(),
                Value::String("rejectSelected".to_owned()),
            );
            acc.insert("acceptList".to_owned(), Value::Array(Vec::new()));
            acc.insert("rejectList".to_owned(), Value::Array(resolved_vals));
        }
        access = Some(acc);
    }

    for key in [
        "include-package-file",
        "include-package-url",
        "exclude-package-file",
        "exclude-package-url",
    ] {
        tun.shift_remove(key);
    }
    if !tun.is_empty() {
        config.insert("tun".to_owned(), Value::Object(tun));
    }

    Ok(access)
}
