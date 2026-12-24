//! Android `tun.app-isolation` resolution and explicit per-app rule detection.

use serde_json::{Map, Value};

use crate::CompilerError;
use crate::defaults::{list_cloned, owns_setting, text};

/// Owned-setting key mirroring Dart/Go `clash.tun.app-isolation`.
pub const APP_ISOLATION_SETTING_KEY: &str = "clash.tun.app-isolation";

const APP_ISOLATION_FIELD: &str = "app-isolation";

pub const APP_ISOLATION_OFF: &str = "off";
pub const APP_ISOLATION_BALANCED: &str = "balanced";
pub const APP_ISOLATION_STRICT: &str = "strict";

fn valid_app_isolation(value: &str) -> bool {
    matches!(
        value,
        APP_ISOLATION_OFF | APP_ISOLATION_BALANCED | APP_ISOLATION_STRICT
    )
}

fn parse_app_isolation(value: &Value, field: &str) -> Result<String, CompilerError> {
    let Some(raw) = value.as_str() else {
        return Err(CompilerError::ValidationFailed(format!(
            "{field} must be off, balanced or strict"
        )));
    };
    let mode = raw.trim().to_ascii_lowercase();
    if !valid_app_isolation(&mode) {
        return Err(CompilerError::ValidationFailed(format!(
            "{field} must be off, balanced or strict, not \"{raw}\""
        )));
    }
    Ok(mode)
}

/// Resolves the Android host app-isolation mode and strips the client-only
/// `tun.app-isolation` key from both `config` and `patch`.
pub(crate) fn resolve_app_isolation(
    config: &mut Map<String, Value>,
    patch: &mut Map<String, Value>,
    settings: &Map<String, Value>,
    override_network: bool,
    platform: &str,
) -> Result<Map<String, Value>, CompilerError> {
    let android = platform == "android";

    let raw_profile = config
        .get_mut("tun")
        .and_then(Value::as_object_mut)
        .and_then(|tun| tun.shift_remove(APP_ISOLATION_FIELD));

    let raw_local = patch
        .get_mut("tun")
        .and_then(Value::as_object_mut)
        .and_then(|tun| tun.shift_remove(APP_ISOLATION_FIELD));

    let profile_wins = raw_profile.is_some()
        && !override_network
        && !owns_setting(settings, APP_ISOLATION_SETTING_KEY);

    let (mode, source) = if let Some(raw) = raw_profile.filter(|_| profile_wins) {
        match parse_app_isolation(&raw, "tun.app-isolation") {
            Ok(parsed) => (parsed, "profile"),
            Err(err) => {
                if !android {
                    return Ok(Map::new());
                }
                return Err(err);
            }
        }
    } else if let Some(raw) = raw_local.filter(|v| !v.is_null()) {
        match parse_app_isolation(&raw, "tun.app-isolation") {
            Ok(parsed) => (parsed, "user"),
            Err(err) => {
                if !android {
                    return Ok(Map::new());
                }
                return Err(err);
            }
        }
    } else {
        (APP_ISOLATION_BALANCED.to_owned(), "default")
    };

    if !android {
        return Ok(Map::new());
    }
    let mut out = Map::new();
    out.insert("mode".to_owned(), Value::String(mode));
    out.insert("source".to_owned(), Value::String(source.to_owned()));
    Ok(out)
}

/// Reports whether the user or profile configured per-app split-tunneling rules
/// (as opposed to only automatic self-bypass).
pub(crate) fn has_explicit_app_access_rules(
    access: &Map<String, Value>,
    profile_access: Option<&Map<String, Value>>,
) -> bool {
    if profile_access.is_some() {
        return true;
    }
    if access.get("enable").and_then(Value::as_bool) != Some(true) {
        return false;
    }
    if text(access.get("mode")) == "acceptSelected" {
        return true;
    }
    !list_cloned(access.get("rejectList")).is_empty()
}
