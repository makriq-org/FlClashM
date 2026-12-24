//! Embedded compiler defaults, JSON object helpers, and deterministic ordering utilities.

use serde_json::{Map, Value};

const DEFAULT_PATCH_JSON: &str = include_str!("../data/default_patch.json");
const BYPASS_ROUTES_JSON: &str = include_str!("../data/bypass_routes.json");

pub(crate) fn default_patch() -> Map<String, Value> {
    serde_json::from_str(DEFAULT_PATCH_JSON).expect("embedded default_patch.json must be valid")
}

pub(crate) fn default_patch_policy_order() -> Vec<String> {
    let patch = default_patch();
    patch
        .get("dns")
        .and_then(Value::as_object)
        .and_then(|dns| dns.get("nameserver-policy"))
        .and_then(Value::as_object)
        .map(|policy| policy.keys().cloned().collect())
        .unwrap_or_default()
}

pub(crate) fn bypass_private_routes() -> Vec<Value> {
    serde_json::from_str(BYPASS_ROUTES_JSON).expect("embedded bypass_routes.json must be valid")
}

pub(crate) fn default_bypass_domains() -> Vec<Value> {
    [
        "*zhihu.com",
        "*zhimg.com",
        "*jd.com",
        "100ime-iat-api.xfyun.cn",
        "*360buyimg.com",
        "localhost",
        "*.local",
        "127.*",
        "10.*",
        "172.16.*",
        "172.17.*",
        "172.18.*",
        "172.19.*",
        "172.2*",
        "172.30.*",
        "172.31.*",
        "192.168.*",
    ]
    .into_iter()
    .map(|s| Value::String(s.to_owned()))
    .collect()
}

/// Returns string value if `value` is `Value::String`, else `""`.
pub(crate) fn text(value: Option<&Value>) -> &str {
    value.and_then(Value::as_str).unwrap_or("")
}

/// Formats any JSON scalar value like Go `fmt.Sprint` for stringification.
pub(crate) fn sprint_value(value: &Value) -> String {
    match value {
        Value::Null => "<nil>".to_owned(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Returns numeric value as `f64` if `value` is a JSON number.
pub(crate) fn number_f64(value: Option<&Value>) -> Option<f64> {
    value.and_then(Value::as_f64)
}

/// Returns integer value as `i64` if `value` is an exact integer JSON number.
pub(crate) fn exact_integer(value: Option<&Value>) -> Option<i64> {
    let n = value?.as_number()?;
    if let Some(i) = n.as_i64() {
        return Some(i);
    }
    if let Some(u) = n.as_u64() {
        return i64::try_from(u).ok();
    }
    None
}

/// Returns a cloned object map or an empty map.
pub(crate) fn object_cloned(value: Option<&Value>) -> Map<String, Value> {
    value
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

/// Returns a cloned array or an empty vec.
pub(crate) fn list_cloned(value: Option<&Value>) -> Vec<Value> {
    value.and_then(Value::as_array).cloned().unwrap_or_default()
}

/// Deep-merges `source` into `target` (recursive for objects).
pub(crate) fn merge_objects(target: &mut Map<String, Value>, source: &Map<String, Value>) {
    for (key, value) in source {
        if let Some(child) = value.as_object() {
            let mut old = target
                .get(key)
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            merge_objects(&mut old, child);
            target.insert(key.clone(), Value::Object(old));
        } else {
            target.insert(key.clone(), value.clone());
        }
    }
}

/// Dictionaries that are replaced whole rather than merged field by field.
fn is_replaced_patch_map(path: &str) -> bool {
    matches!(path, "hosts" | "dns.nameserver-policy")
}

/// Applies saved settings over defaults: nested objects merge field by field,
/// while whole-map dictionaries (`hosts`, `dns.nameserver-policy`) replace.
pub(crate) fn merge_patch(
    target: &mut Map<String, Value>,
    source: &Map<String, Value>,
    path: &str,
) {
    for (key, value) in source {
        let full = if path.is_empty() {
            key.clone()
        } else {
            format!("{path}.{key}")
        };
        if let Some(child) = value.as_object()
            && !is_replaced_patch_map(&full)
        {
            let mut old = target
                .get(key)
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            merge_patch(&mut old, child, &full);
            target.insert(key.clone(), Value::Object(old));
        } else {
            target.insert(key.clone(), value.clone());
        }
    }
}

/// Splits a comma/semicolon/space-separated string into a JSON array when
/// multiple values are present, or returns the original string otherwise.
pub(crate) fn split_values(value: &str) -> Value {
    let parts: Vec<&str> = value
        .split([',', ';', ' '])
        .filter(|s| !s.is_empty())
        .collect();
    if parts.len() > 1 {
        Value::Array(
            parts
                .into_iter()
                .map(|s| Value::String(s.to_owned()))
                .collect(),
        )
    } else {
        Value::String(value.to_owned())
    }
}

/// Checks whether `settings.appSetting.ownedSettings` contains `key`.
pub(crate) fn owns_setting(settings: &Map<String, Value>, key: &str) -> bool {
    settings
        .get("appSetting")
        .and_then(Value::as_object)
        .and_then(|app| app.get("ownedSettings"))
        .and_then(Value::as_array)
        .is_some_and(|list| list.iter().any(|item| item.as_str() == Some(key)))
}

/// Reorders `values` so keys in `preferred` (that exist in `values`) come first
/// in their declared order, followed by any remaining keys in sorted order.
pub(crate) fn ordered_object(
    values: &Map<String, Value>,
    preferred: &[String],
) -> Map<String, Value> {
    let mut out = Map::with_capacity(values.len());
    for key in preferred {
        if let Some(v) = values.get(key)
            && !out.contains_key(key)
        {
            out.insert(key.clone(), v.clone());
        }
    }
    let mut rest: Vec<&String> = values.keys().filter(|k| !out.contains_key(*k)).collect();
    rest.sort();
    for key in rest {
        out.insert(key.clone(), values[key].clone());
    }
    out
}

/// Joins path components using POSIX `/` semantics matching Go `filepath.Join`
/// on Android/Linux without touching the host filesystem.
pub(crate) fn join_posix_path(parts: &[&str]) -> String {
    let mut result = String::new();
    for part in parts {
        if part.is_empty() {
            continue;
        }
        if result.is_empty() {
            result.push_str(part.trim_end_matches('/'));
            if result.is_empty() && part.starts_with('/') {
                result.push('/');
            }
        } else {
            let trimmed = part.trim_matches('/');
            if trimmed.is_empty() {
                continue;
            }
            if !result.ends_with('/') {
                result.push('/');
            }
            result.push_str(trimmed);
        }
    }
    result
}
