//! Rule-set inspection, classification, compilation, and text dumping.
//!
//! Direct port of Go `core/profilecodec/{rules,dump}.go` and `service.inspectResource`.

use flclashm_api::{ProviderFormat, ProviderInspectResponse};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::mrs::{RuleBehavior, RuleFormat, ZSTD_MAGIC, dump_mrs, encode_mrs, parse_cidr_prefix};
use super::yaml::parse_yaml_value;

/// Maximum resource size in bytes (16 MiB).
pub const MAX_RESOURCE_BYTES: usize = 16 << 20;

/// Metadata produced when compiling/classifying a rule-set resource.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuleSetInfo {
    pub behavior: String,
    pub format: String,
}

/// Inspects raw resource bytes and returns format (`text` | `mrs` | `binary`), size, and editability.
pub fn inspect_resource(data: &[u8]) -> ProviderInspectResponse {
    let format = if data.starts_with(&ZSTD_MAGIC) {
        ProviderFormat::Mrs
    } else if std::str::from_utf8(data).is_ok() {
        ProviderFormat::Text
    } else {
        ProviderFormat::Binary
    };
    ProviderInspectResponse {
        format,
        size: data.len() as u64,
        editable: format == ProviderFormat::Text,
    }
}

/// Returns UTF-8 input unchanged or exports a domain/IPCIDR MRS blob as text.
pub fn dump_rules(buf: &[u8]) -> Result<Vec<u8>, String> {
    if buf.len() > MAX_RESOURCE_BYTES {
        return Err("resource exceeds 16 MiB limit".to_owned());
    }
    if buf.starts_with(&ZSTD_MAGIC) {
        let (_, text) = dump_mrs(buf)?;
        return Ok(text);
    }
    if std::str::from_utf8(buf).is_err() {
        return Err("binary resource cannot be exported as text".to_owned());
    }
    Ok(buf.to_vec())
}

/// Classifies and optionally compiles a rule-set (YAML/text/MRS).
/// Returns `(RuleSetInfo, Option<mrs_bytes>)`.
pub fn compile_rules(
    buf: &[u8],
    allow_empty: bool,
) -> Result<(RuleSetInfo, Option<Vec<u8>>), String> {
    if buf.len() > MAX_RESOURCE_BYTES {
        return Err("resource exceeds 16 MiB limit".to_owned());
    }
    if buf.starts_with(&ZSTD_MAGIC) {
        let (behavior, _) = dump_mrs(buf)?;
        return Ok((rule_set_info(RuleFormat::Mrs, behavior), None));
    }
    let (format, entries) = rule_set_entries(buf);
    if entries.is_empty() && allow_empty {
        return Ok((rule_set_info(format, RuleBehavior::Classical), None));
    }
    let (behavior, keys) = classify_rule_set(&entries)?;
    let info = rule_set_info(format, behavior);
    if behavior == RuleBehavior::Classical {
        return Ok((info, None));
    }
    let mrs =
        encode_mrs(behavior, &keys).map_err(|_| "rule set has no usable entries".to_owned())?;
    Ok((info, Some(mrs)))
}

fn rule_set_info(format: RuleFormat, behavior: RuleBehavior) -> RuleSetInfo {
    RuleSetInfo {
        behavior: behavior.as_str().to_owned(),
        format: format.as_str().to_owned(),
    }
}

fn rule_set_entries(buf: &[u8]) -> (RuleFormat, Vec<String>) {
    if let Ok(text) = std::str::from_utf8(buf)
        && let Ok(Value::Object(map)) = parse_yaml_value(text)
    {
        let has_payload = map.get("payload").is_some_and(Value::is_array);
        let has_rules = map.get("rules").is_some_and(Value::is_array);
        if has_payload || has_rules {
            let mut entries = Vec::new();
            for key in ["payload", "rules"] {
                if let Some(arr) = map.get(key).and_then(Value::as_array) {
                    for item in arr {
                        if let Some(s) = item.as_str() {
                            let trimmed = s.trim();
                            if !trimmed.is_empty() {
                                entries.push(trimmed.to_owned());
                            }
                        }
                    }
                }
            }
            return (RuleFormat::Yaml, entries);
        }
    }

    let text = String::from_utf8_lossy(buf);
    let mut entries = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("//") {
            continue;
        }
        entries.push(trimmed.to_owned());
    }
    (RuleFormat::Text, entries)
}

fn classify_rule_set(entries: &[String]) -> Result<(RuleBehavior, Vec<String>), String> {
    if entries.is_empty() {
        return Err("rule set has no usable entries".to_owned());
    }
    if entries.iter().any(|entry| entry.contains(',')) {
        return Ok(classify_classical(entries));
    }
    let mut cidrs = Vec::with_capacity(entries.len());
    for entry in entries {
        if let Some((addr, bits)) = parse_cidr_prefix(entry) {
            cidrs.push(format!("{addr}/{bits}"));
        }
    }
    if cidrs.is_empty() {
        return Ok((RuleBehavior::Domain, entries.to_vec()));
    }
    if cidrs.len() == entries.len() {
        return Ok((RuleBehavior::IpCidr, cidrs));
    }
    Err("rule set mixes domains and IP ranges".to_owned())
}

fn classify_classical(entries: &[String]) -> (RuleBehavior, Vec<String>) {
    let mut domains = Vec::with_capacity(entries.len());
    let mut cidrs = Vec::with_capacity(entries.len());
    for entry in entries {
        let Some((rule_type, raw_value)) = entry.split_once(',') else {
            return (RuleBehavior::Classical, Vec::new());
        };
        if raw_value.contains(',') {
            return (RuleBehavior::Classical, Vec::new());
        }
        let value = raw_value.trim();
        match rule_type.trim().to_ascii_uppercase().as_str() {
            "DOMAIN" => {
                if !plain_domain(value) {
                    return (RuleBehavior::Classical, Vec::new());
                }
                domains.push(value.to_owned());
            }
            "DOMAIN-SUFFIX" => {
                if !plain_domain(value) {
                    return (RuleBehavior::Classical, Vec::new());
                }
                domains.push(format!("+.{value}"));
            }
            "IP-CIDR" | "IP-CIDR6" => {
                if parse_cidr_prefix(value).is_none() || !value.contains('/') {
                    return (RuleBehavior::Classical, Vec::new());
                }
                cidrs.push(value.to_owned());
            }
            _ => return (RuleBehavior::Classical, Vec::new()),
        }
    }
    if cidrs.is_empty() {
        (RuleBehavior::Domain, domains)
    } else if domains.is_empty() {
        (RuleBehavior::IpCidr, cidrs)
    } else {
        (RuleBehavior::Classical, Vec::new())
    }
}

fn plain_domain(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('.')
        && !value.chars().any(|c| matches!(c, '+' | '*' | '/'))
}
