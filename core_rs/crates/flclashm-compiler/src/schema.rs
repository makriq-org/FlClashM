//! External transport node key normalization, schema validation, and duration parsing.

use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::Duration;

use regex::Regex;
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::CompilerError;
use crate::defaults::{exact_integer, number_f64};

const NODE_SCHEMA_JSON: &str = include_str!("../../../../spec/node_schema.json");

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FieldSchema {
    path: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    additional_types: Vec<String>,
    #[serde(default)]
    required: bool,
    #[serde(default)]
    allowed_values: Vec<Value>,
    minimum: Option<f64>,
    maximum: Option<f64>,
    #[serde(default)]
    exclusive_minimum: bool,
    forbidden: Option<String>,
}

fn schemas() -> &'static HashMap<String, Vec<FieldSchema>> {
    static CACHE: OnceLock<HashMap<String, Vec<FieldSchema>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        serde_json::from_str(NODE_SCHEMA_JSON).expect("embedded node_schema.json must be valid")
    })
}

/// Recursively normalizes snake_case keys to kebab-case for external transport
/// nodes (except `proxy.headers`), rejecting canonical field collisions.
pub(crate) fn normalize_node(
    input: &Map<String, Value>,
) -> Result<Map<String, Value>, CompilerError> {
    normalize_keys(input, "proxy")
}

fn normalize_keys(
    input: &Map<String, Value>,
    path: &str,
) -> Result<Map<String, Value>, CompilerError> {
    let mut output = Map::with_capacity(input.len());
    for (original, value) in input {
        let key = original.replace('_', "-");
        if output.contains_key(&key) {
            return Err(CompilerError::ValidationFailed(
                "conflicting canonical transport field".to_owned(),
            ));
        }
        if path == "proxy" && key == "headers" {
            output.insert(key, value.clone());
            continue;
        }
        let next_path = format!("{path}.{key}");
        let normalized = match value {
            Value::Object(child) => Value::Object(normalize_keys(child, &next_path)?),
            Value::Array(items) => {
                let mut out_items = Vec::with_capacity(items.len());
                for item in items {
                    if let Some(child) = item.as_object() {
                        out_items.push(Value::Object(normalize_keys(child, &next_path)?));
                    } else {
                        out_items.push(item.clone());
                    }
                }
                Value::Array(out_items)
            }
            other => other.clone(),
        };
        output.insert(key, normalized);
    }
    Ok(output)
}

/// Validates a normalized external transport node against `node_schema.json`.
pub(crate) fn validate_node(
    node: &Map<String, Value>,
    node_type: &str,
) -> Result<(), CompilerError> {
    let Some(fields) = schemas().get(node_type) else {
        return Err(CompilerError::ValidationFailed(
            "unknown external transport".to_owned(),
        ));
    };
    let mut by_path = HashMap::with_capacity(fields.len());
    for field in fields {
        by_path.insert(field.path.as_str(), field);
    }
    validate_object(node, node_type, fields, &by_path)
}

fn validate_object(
    node: &Map<String, Value>,
    parent: &str,
    fields: &[FieldSchema],
    by_path: &HashMap<&str, &FieldSchema>,
) -> Result<(), CompilerError> {
    let prefix = format!("{parent}.");
    let mut direct: HashMap<&str, &FieldSchema> = HashMap::new();
    for field in fields {
        if let Some(key) = field.path.strip_prefix(&prefix)
            && !key.contains('.')
            && !key.ends_with("[]")
        {
            direct.insert(key, field);
        }
    }

    for (key, value) in node {
        let Some(&field) = direct.get(key.as_str()) else {
            return Err(CompilerError::ValidationFailed(format!(
                "{parent}.{key} is unknown"
            )));
        };
        if let Some(reason) = &field.forbidden {
            return if reason.is_empty() {
                Err(CompilerError::ValidationFailed(format!(
                    "{} is forbidden",
                    field.path
                )))
            } else {
                Err(CompilerError::ValidationFailed(format!(
                    "{} is forbidden: {reason}",
                    field.path
                )))
            };
        }
        validate_value(value, field)?;
        if let Some(child_obj) = value.as_object() {
            let child_prefix = format!("{}.", field.path);
            let has_children = fields.iter().any(|c| c.path.starts_with(&child_prefix));
            if has_children {
                validate_object(child_obj, &field.path, fields, by_path)?;
            }
        } else if let Some(list) = value.as_array() {
            let item_path = format!("{}[]", field.path);
            if let Some(&item_schema) = by_path.get(item_path.as_str()) {
                for entry in list {
                    validate_value(entry, item_schema)?;
                    if let Some(entry_obj) = entry.as_object() {
                        validate_object(entry_obj, &item_schema.path, fields, by_path)?;
                    }
                }
            }
        }
    }

    for (key, field) in direct {
        if field.required && field.forbidden.is_none() && !node.contains_key(key) {
            return Err(CompilerError::ValidationFailed(format!(
                "{} is required",
                field.path
            )));
        }
    }

    Ok(())
}

fn validate_value(value: &Value, field: &FieldSchema) -> Result<(), CompilerError> {
    let primary_match = matches_type(value, &field.kind);
    let matches = primary_match
        || field
            .additional_types
            .iter()
            .any(|t| matches_type(value, t));
    if !matches {
        return Err(CompilerError::ValidationFailed(format!(
            "{} must be {}",
            field.path, field.kind
        )));
    }
    if !field.allowed_values.is_empty() && primary_match {
        let found = field.allowed_values.iter().any(|allowed| allowed == value);
        if !found {
            return Err(CompilerError::ValidationFailed(format!(
                "{} has an unsupported value",
                field.path
            )));
        }
    }
    if let Some(n) = number_f64(Some(value)) {
        let too_small = field.minimum.is_some_and(|min| {
            n < min || (field.exclusive_minimum && (n - min).abs() < f64::EPSILON)
        });
        let too_large = field.maximum.is_some_and(|max| n > max);
        if !n.is_finite() || too_small || too_large {
            return Err(CompilerError::ValidationFailed(format!(
                "{} is outside its supported range",
                field.path
            )));
        }
    }
    Ok(())
}

pub(crate) fn matches_type(value: &Value, kind: &str) -> bool {
    match kind {
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "object" => value.is_object(),
        "list" => value.is_array(),
        "integer" => exact_integer(Some(value)).is_some(),
        "number" => value.as_f64().is_some_and(f64::is_finite),
        _ => false,
    }
}

pub(crate) fn bounded_int(
    value: Option<&Value>,
    fallback: i64,
    minimum: i64,
    maximum: i64,
) -> Result<i64, CompilerError> {
    let Some(val) = value else {
        return Ok(fallback);
    };
    if val.is_null() {
        return Ok(fallback);
    }
    let Some(n) = exact_integer(Some(val)) else {
        return Err(CompilerError::ValidationFailed(
            "integer outside supported range".to_owned(),
        ));
    };
    if n < minimum || n > maximum {
        return Err(CompilerError::ValidationFailed(
            "integer outside supported range".to_owned(),
        ));
    }
    Ok(n)
}

pub(crate) fn parse_duration(
    value: Option<&Value>,
    fallback: Duration,
    maximum: Duration,
    allow_zero: bool,
) -> Result<Duration, CompilerError> {
    let Some(val) = value else {
        return Ok(fallback);
    };
    if val.is_null() {
        return Ok(fallback);
    }
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    let re = PATTERN.get_or_init(|| Regex::new(r"^(\d+)(ms|s|m|h|d)$").expect("valid regex"));

    let result = if let Some(text) = val.as_str() {
        let Some(caps) = re.captures(text) else {
            return Err(CompilerError::ValidationFailed(
                "duration requires an explicit unit".to_owned(),
            ));
        };
        let n: u64 = caps[1]
            .parse()
            .map_err(|_| CompilerError::ValidationFailed("duration exceeds limit".to_owned()))?;
        let unit_ms: u64 = match &caps[2] {
            "ms" => 1,
            "s" => 1_000,
            "m" => 60_000,
            "h" => 3_600_000,
            "d" => 86_400_000,
            _ => unreachable!(),
        };
        let max_ms = u64::try_from(maximum.as_millis()).unwrap_or(u64::MAX);
        if n > max_ms / unit_ms {
            return Err(CompilerError::ValidationFailed(
                "duration exceeds limit".to_owned(),
            ));
        }
        Duration::from_millis(n * unit_ms)
    } else {
        let Some(n) = exact_integer(Some(val)) else {
            return Err(CompilerError::ValidationFailed(
                "invalid duration".to_owned(),
            ));
        };
        if n < 0 || (n as u64) > maximum.as_secs() {
            return Err(CompilerError::ValidationFailed(
                "invalid duration".to_owned(),
            ));
        }
        Duration::from_secs(n as u64)
    };

    if (!allow_zero && result.is_zero()) || result > maximum {
        return Err(CompilerError::ValidationFailed(
            "duration outside supported limits".to_owned(),
        ));
    }
    Ok(result)
}
