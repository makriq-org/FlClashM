//! Portable authoring declarations and rule formatting/parsing.
//!
//! Direct port of Go `core/backend/authoring/{collections,rules}.go`.
//! Profile references are always strings; declaration IDs preserve 64-bit JSON integers verbatim.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use thiserror::Error;

/// Canonical 10 authoring collection names.
pub const COLLECTION_NAMES: [&str; 10] = [
    "scripts",
    "rules",
    "disabledRules",
    "proxyGroups",
    "clashProviders",
    "customProxies",
    "proxyDialers",
    "proxyChains",
    "iconRecords",
    "iconSets",
];

/// Built-in mihomo outbound targets.
pub const BUILTIN_TARGETS: [&str; 5] = ["DIRECT", "REJECT", "REJECT-DROP", "PASS", "COMPATIBLE"];

/// Supported Clash rule actions.
const RULE_ACTIONS: [&str; 37] = [
    "DOMAIN",
    "DOMAIN-SUFFIX",
    "DOMAIN-KEYWORD",
    "DOMAIN-REGEX",
    "DOMAIN-WILDCARD",
    "GEOSITE",
    "IP-CIDR",
    "IP-CIDR6",
    "IP-SUFFIX",
    "IP-ASN",
    "GEOIP",
    "SRC-GEOIP",
    "SRC-IP-ASN",
    "SRC-IP-CIDR",
    "SRC-IP-SUFFIX",
    "DST-PORT",
    "SRC-PORT",
    "IN-PORT",
    "IN-TYPE",
    "IN-USER",
    "IN-NAME",
    "REMATCH-NAME",
    "PROCESS-PATH",
    "PROCESS-PATH-REGEX",
    "PROCESS-PATH-WILDCARD",
    "PROCESS-NAME",
    "PROCESS-NAME-REGEX",
    "PROCESS-NAME-WILDCARD",
    "UID",
    "NETWORK",
    "DSCP",
    "RULE-SET",
    "AND",
    "OR",
    "NOT",
    "SUB-RULE",
    "MATCH",
];

/// A single authoring declaration row (lossless JSON object preserving 64-bit integer IDs).
pub type AuthoringObject = Map<String, Value>;

/// All authoring collections keyed by canonical collection name.
pub type Collections = BTreeMap<String, Vec<AuthoringObject>>;

/// Snapshot returned by `authoring.snapshot`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthoringSnapshot {
    pub profiles: Vec<AuthoringObject>,
    pub revision: u64,
    pub collections: Collections,
}

/// Validation and parsing errors for authoring declarations and rules.
#[derive(Debug, Error)]
#[error("{0}")]
pub struct AuthoringError(pub String);

fn err(msg: impl Into<String>) -> AuthoringError {
    AuthoringError(msg.into())
}

/// Returns true if `name` is a built-in outbound target (`DIRECT`, `REJECT`, etc.).
pub fn is_builtin(name: &str) -> bool {
    BUILTIN_TARGETS.contains(&name)
}

/// Creates an empty [`Collections`] containing all 10 canonical collection keys.
pub fn empty_collections() -> Collections {
    let mut out = Collections::new();
    for name in COLLECTION_NAMES {
        out.insert(name.to_owned(), Vec::new());
    }
    out
}

/// Ensures all 10 canonical collection keys exist, preserving supplied rows.
pub fn normalize_collections(input: Collections) -> Collections {
    let mut out = empty_collections();
    for (key, rows) in input {
        out.insert(key, rows);
    }
    out
}

/// Decodes a [`Collections`] from an optional JSON [`Value`], returning normalized empty if absent.
pub fn collections_from_value(value: Option<&Value>) -> Result<Collections, AuthoringError> {
    let Some(val) = value else {
        return Ok(empty_collections());
    };
    if val.is_null() {
        return Ok(empty_collections());
    }
    let Some(obj) = val.as_object() else {
        return Err(err("authoring collections must be an object"));
    };
    let mut out = Collections::new();
    for (key, rows_val) in obj {
        if rows_val.is_null() {
            out.insert(key.clone(), Vec::new());
            continue;
        }
        let Some(arr) = rows_val.as_array() else {
            return Err(err(format!("authoring collection {key} must be an array")));
        };
        let mut rows = Vec::with_capacity(arr.len());
        for item in arr {
            let Some(row) = item.as_object() else {
                return Err(err("authoring declaration must be an object"));
            };
            rows.push(row.clone());
        }
        out.insert(key.clone(), rows);
    }
    Ok(normalize_collections(out))
}

/// Serializes [`Collections`] into a [`serde_json::Value`] preserving all 64-bit integer IDs.
pub fn collections_to_value(collections: &Collections) -> Value {
    let mut map = Map::new();
    for (key, rows) in collections {
        let items = rows.iter().cloned().map(Value::Object).collect();
        map.insert(key.clone(), Value::Array(items));
    }
    Value::Object(map)
}

/// Returns a string field value or empty string if missing/non-string.
pub fn field_str<'a>(obj: &'a AuthoringObject, key: &str) -> &'a str {
    obj.get(key).and_then(Value::as_str).unwrap_or("")
}

/// Formats a declaration ID (string or exact 64-bit integer) without float conversion.
pub fn id_string(raw: Option<&Value>) -> String {
    let Some(val) = raw else {
        return String::new();
    };
    if let Some(s) = val.as_str() {
        return s.to_owned();
    }
    if let Some(n) = val.as_i64() {
        return n.to_string();
    }
    if let Some(n) = val.as_u64() {
        return n.to_string();
    }
    String::new()
}

/// Stable-sorts declaration rows by their `"order"` string field (empty `"order"` sorts last).
pub fn ordered(rows: &[AuthoringObject]) -> Vec<AuthoringObject> {
    let mut out = rows.to_vec();
    out.sort_by(|a, b| {
        let ka = field_str(a, "order");
        let kb = field_str(b, "order");
        match (ka.is_empty(), kb.is_empty()) {
            (true, true) => std::cmp::Ordering::Equal,
            (true, false) => std::cmp::Ordering::Greater,
            (false, true) => std::cmp::Ordering::Less,
            (false, false) => ka.cmp(kb),
        }
    });
    out
}

/// Computes the unique primary key for a row in `collection`.
pub fn row_key(collection: &str, row: &AuthoringObject) -> String {
    match collection {
        "disabledRules" => format!(
            "{}\0{}",
            field_str(row, "profileId"),
            id_string(row.get("ruleId"))
        ),
        "proxyDialers" => format!(
            "{}\0{}",
            field_str(row, "profileId"),
            id_string(row.get("proxyId"))
        ),
        "iconRecords" => field_str(row, "url").to_owned(),
        _ => id_string(row.get("id")),
    }
}

/// Returns ordered rows scoped to `profile_id`.
pub fn scoped(rows: &[AuthoringObject], profile_id: &str) -> Vec<AuthoringObject> {
    ordered(rows)
        .into_iter()
        .filter(|row| field_str(row, "profileId") == profile_id)
        .collect()
}

/// Cascades deletion of `profile_id` across profile-owned authoring collections.
pub fn prune_profile(collections: &mut Collections, profile_id: &str) {
    let mut removed_rules = BTreeSet::new();
    if let Some(rules) = collections.get("rules") {
        for row in rules {
            if field_str(row, "profileId") == profile_id {
                removed_rules.insert(id_string(row.get("id")));
            }
        }
    }
    for key in [
        "rules",
        "disabledRules",
        "proxyGroups",
        "proxyDialers",
        "proxyChains",
    ] {
        if let Some(rows) = collections.get_mut(key) {
            rows.retain(|row| {
                let owned = field_str(row, "profileId") == profile_id;
                let dangling_disabled =
                    key == "disabledRules" && removed_rules.contains(&id_string(row.get("ruleId")));
                !owned && !dangling_disabled
            });
        }
    }
}

/// Merges `incoming` collections into `previous` by primary key.
pub fn merge_collections(previous: Collections, incoming: Collections) -> Collections {
    let mut out = normalize_collections(previous);
    for (key, rows) in incoming {
        let target = out.entry(key.clone()).or_default();
        let mut positions: BTreeMap<String, usize> = BTreeMap::new();
        for (idx, row) in target.iter().enumerate() {
            positions.insert(row_key(&key, row), idx);
        }
        for row in rows {
            let k = row_key(&key, &row);
            if let Some(&idx) = positions.get(&k) {
                target[idx] = row;
            } else {
                positions.insert(k, target.len());
                target.push(row);
            }
        }
    }
    out
}

fn valid_name(name: &str) -> bool {
    !name.trim().is_empty()
        && !name.chars().any(|c| matches!(c, '\0' | '\r' | '\n'))
        && name.len() <= 1024
}

/// Validates all relationships, references, names, and acyclicity across authoring collections.
pub fn validate_collections(
    collections: &Collections,
    profiles: &BTreeMap<String, AuthoringObject>,
) -> Result<(), AuthoringError> {
    let known: BTreeSet<&str> = COLLECTION_NAMES.into_iter().collect();
    let mut ids: BTreeMap<&str, BTreeMap<String, &AuthoringObject>> = BTreeMap::new();

    for (key, rows) in collections {
        if !known.contains(key.as_str()) {
            return Err(err(format!("unknown authoring collection {key}")));
        }
        let col_ids = ids.entry(key.as_str()).or_default();
        for row in rows {
            let id = row_key(key, row);
            if id.is_empty() || id.starts_with('\0') || id.ends_with('\0') {
                return Err(err(format!("{key} declaration requires an id")));
            }
            if col_ids.contains_key(&id) {
                return Err(err(format!("duplicate {key} id")));
            }
            col_ids.insert(id, row);

            match row.get("profileId") {
                Some(val) if !val.is_null() => {
                    let Some(pid) = val.as_str() else {
                        return Err(err(format!(
                            "{key} profileId must reference an existing string id"
                        )));
                    };
                    if pid.is_empty() || !profiles.contains_key(pid) {
                        return Err(err(format!(
                            "{key} profileId must reference an existing string id"
                        )));
                    }
                }
                _ => {
                    if matches!(
                        key.as_str(),
                        "proxyGroups" | "disabledRules" | "proxyDialers" | "proxyChains"
                    ) {
                        return Err(err(format!("{key} requires profileId")));
                    }
                }
            }
        }
    }

    let mut proxies: BTreeSet<String> = BTreeSet::new();
    let mut proxy_ids: BTreeMap<String, String> = BTreeMap::new();
    if let Some(rows) = collections.get("customProxies") {
        for row in rows {
            let Some(def) = row.get("definition").and_then(Value::as_object) else {
                return Err(err("custom proxy definition is required"));
            };
            let name = field_str(def, "name");
            if !valid_name(name) || is_builtin(name) || name == "GLOBAL" || proxies.contains(name) {
                return Err(err("custom proxy name is empty, reserved or duplicated"));
            }
            if field_str(def, "type").is_empty() {
                return Err(err("custom proxy type is required"));
            }
            proxies.insert(name.to_owned());
            proxy_ids.insert(id_string(row.get("id")), name.to_owned());
        }
    }

    let mut providers: BTreeSet<String> = BTreeSet::new();
    let mut rule_providers: BTreeSet<String> = BTreeSet::new();
    for profile in profiles.values() {
        if field_str(profile, "type") != "custom" {
            let label = field_str(profile, "label");
            if !label.is_empty() {
                providers.insert(label.to_owned());
            }
        }
    }

    for key in ["scripts", "clashProviders", "iconSets"] {
        let mut seen = BTreeSet::new();
        if let Some(rows) = collections.get(key) {
            for row in rows {
                let field = if key == "iconSets" { "name" } else { "label" };
                let name = field_str(row, field);
                if !valid_name(name) || !seen.insert(name.to_owned()) {
                    return Err(err(format!("{key} name is empty or duplicated")));
                }
                if key == "clashProviders" {
                    rule_providers.insert(name.to_owned());
                }
            }
        }
    }

    let mut groups: BTreeMap<String, BTreeMap<String, &AuthoringObject>> = BTreeMap::new();
    if let Some(rows) = collections.get("proxyGroups") {
        for row in rows {
            let pid = field_str(row, "profileId");
            let name = field_str(row, "name");
            let is_custom = profiles
                .get(pid)
                .is_some_and(|p| field_str(p, "type") == "custom");
            if !is_custom {
                return Err(err("proxy groups require a custom profile"));
            }
            let pid_groups = groups.entry(pid.to_owned()).or_default();
            if !valid_name(name)
                || is_builtin(name)
                || name == "GLOBAL"
                || proxies.contains(name)
                || pid_groups.contains_key(name)
            {
                return Err(err("group name is empty, reserved or duplicated"));
            }
            match field_str(row, "type") {
                "select" | "url-test" | "fallback" | "load-balance" | "relay" => {}
                _ => return Err(err("unsupported proxy group type")),
            }
            pid_groups.insert(name.to_owned(), row);
        }
    }

    let mut chain_names: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    if let Some(rows) = collections.get("proxyChains") {
        for row in rows {
            let pid = field_str(row, "profileId");
            let name = field_str(row, "name");
            let in_groups = groups.get(pid).is_some_and(|g| g.contains_key(name));
            let pid_chains = chain_names.entry(pid.to_owned()).or_default();
            if !valid_name(name)
                || is_builtin(name)
                || name == "GLOBAL"
                || proxies.contains(name)
                || in_groups
                || !pid_chains.insert(name.to_owned())
            {
                return Err(err("proxy chain name is empty, reserved or duplicated"));
            }
        }
    }

    let valid_target = |pid: &str, name: &str| -> bool {
        is_builtin(name)
            || name == "GLOBAL"
            || proxies.contains(name)
            || groups.get(pid).is_some_and(|g| g.contains_key(name))
    };
    let valid_rule_target = |pid: &str, name: &str| -> bool {
        valid_target(pid, name) || chain_names.get(pid).is_some_and(|c| c.contains(name))
    };

    if let Some(rows) = collections.get("proxyChains") {
        for row in rows {
            let pid = field_str(row, "profileId");
            if let Some(enabled) = row.get("enabled")
                && !enabled.is_boolean()
            {
                return Err(err("proxy chain enabled must be a boolean"));
            }
            let Some(hops_arr) = row.get("hops").and_then(Value::as_array) else {
                return Err(err("proxy chain hops must contain names"));
            };
            let mut hops = Vec::with_capacity(hops_arr.len());
            for item in hops_arr {
                let Some(s) = item.as_str() else {
                    return Err(err("proxy chain hops must contain names"));
                };
                hops.push(s);
            }
            if hops.len() < 2 || hops.len() > 3 {
                return Err(err("proxy chain requires two or three hops"));
            }
            let mut seen = BTreeSet::new();
            let is_custom = profiles
                .get(pid)
                .is_some_and(|p| field_str(p, "type") == "custom");
            for hop in hops {
                if !valid_name(hop) {
                    return Err(err("proxy chain hop is empty"));
                }
                if !seen.insert(hop) {
                    return Err(err("proxy chain repeats a hop"));
                }
                let is_chain = chain_names.get(pid).is_some_and(|c| c.contains(hop));
                if is_builtin(hop) || hop == "GLOBAL" || hop == "MATCH" || is_chain {
                    return Err(err(format!(
                        "proxy chain hop {hop} is not a chainable proxy or group"
                    )));
                }
                if is_custom && !valid_target(pid, hop) {
                    return Err(err(format!(
                        "proxy chain hop references missing proxy {hop}"
                    )));
                }
            }
        }
    }

    let mut edges: BTreeMap<String, BTreeMap<String, Vec<String>>> = BTreeMap::new();
    for (pid, named) in &groups {
        let pid_edges = edges.entry(pid.clone()).or_default();
        for (name, row) in named {
            let mut members = Vec::new();
            if let Some(val) = row.get("proxies")
                && !val.is_null()
            {
                let Some(arr) = val.as_array() else {
                    return Err(err("group proxies must contain names"));
                };
                for item in arr {
                    let Some(s) = item.as_str() else {
                        return Err(err("group proxies must contain names"));
                    };
                    members.push(s);
                }
            }
            let mut use_list = Vec::new();
            if let Some(val) = row.get("use")
                && !val.is_null()
            {
                let Some(arr) = val.as_array() else {
                    return Err(err("group use must contain provider names"));
                };
                for item in arr {
                    let Some(s) = item.as_str() else {
                        return Err(err("group use must contain provider names"));
                    };
                    use_list.push(s);
                }
            }
            for member in members {
                if !valid_target(pid, member) {
                    return Err(err(format!(
                        "group {name} references missing proxy {member}"
                    )));
                }
                pid_edges
                    .entry(name.clone())
                    .or_default()
                    .push(member.to_owned());
            }
            for provider in use_list {
                if !providers.contains(provider) {
                    return Err(err(format!(
                        "group {name} references missing provider {provider}"
                    )));
                }
            }
            for key in ["default-selected", "empty-fallback"] {
                let target = field_str(row, key);
                if !target.is_empty() && !valid_target(pid, target) {
                    return Err(err(format!("invalid group {key}")));
                }
            }
        }
    }

    if let Some(rows) = collections.get("proxyDialers") {
        for row in rows {
            let pid = field_str(row, "profileId");
            let proxy = proxy_ids
                .get(&id_string(row.get("proxyId")))
                .map(String::as_str)
                .unwrap_or("");
            let target = field_str(row, "target");
            if proxy.is_empty() || !valid_target(pid, target) {
                return Err(err("dialer references missing proxy or target"));
            }
            edges
                .entry(pid.to_owned())
                .or_default()
                .entry(proxy.to_owned())
                .or_default()
                .push(target.to_owned());
        }
    }

    for graph in edges.values() {
        let mut visiting = BTreeSet::new();
        let mut done = BTreeSet::new();
        for name in graph.keys() {
            check_cycle(name, graph, &mut visiting, &mut done)?;
        }
    }

    if let Some(rows) = collections.get("disabledRules") {
        let rule_ids = ids.get("rules");
        for row in rows {
            let rid = id_string(row.get("ruleId"));
            let rule = rule_ids.and_then(|m| m.get(&rid)).copied();
            let Some(rule_row) = rule else {
                return Err(err("disabled rule references missing or foreign rule"));
            };
            let rule_pid = field_str(rule_row, "profileId");
            if !rule_pid.is_empty() && rule_pid != field_str(row, "profileId") {
                return Err(err("disabled rule references missing or foreign rule"));
            }
        }
    }

    if let Some(rows) = collections.get("rules") {
        for row in rows {
            let _ = rule_line(row)?;
            let pid = field_str(row, "profileId");
            let is_custom = !pid.is_empty()
                && profiles
                    .get(pid)
                    .is_some_and(|p| field_str(p, "type") == "custom");
            if is_custom {
                let target = field_str(row, "ruleTarget");
                if !target.is_empty() && !valid_rule_target(pid, target) {
                    return Err(err(format!("rule references missing target {target}")));
                }
                let provider = field_str(row, "ruleProvider");
                if !provider.is_empty() && !rule_providers.contains(provider) {
                    return Err(err(format!(
                        "rule references missing rule provider {provider}"
                    )));
                }
            }
        }
    }

    Ok(())
}

fn check_cycle(
    name: &str,
    graph: &BTreeMap<String, Vec<String>>,
    visiting: &mut BTreeSet<String>,
    done: &mut BTreeSet<String>,
) -> Result<(), AuthoringError> {
    if visiting.contains(name) {
        return Err(err("cyclic proxy group or dialer chain"));
    }
    if done.contains(name) {
        return Ok(());
    }
    visiting.insert(name.to_owned());
    if let Some(children) = graph.get(name) {
        for child in children {
            check_cycle(child, graph, visiting, done)?;
        }
    }
    visiting.remove(name);
    done.insert(name.to_owned());
    Ok(())
}

/// Normalizes a rule declaration's `ruleAction` to uppercase hyphen-separated form.
pub fn rule_action(row: &AuthoringObject) -> String {
    field_str(row, "ruleAction")
        .to_ascii_uppercase()
        .replace('_', "-")
}

/// Formats an authoring rule object into a Clash rule string.
pub fn rule_line(row: &AuthoringObject) -> Result<String, AuthoringError> {
    let action = rule_action(row);
    if !RULE_ACTIONS.contains(&action.as_str()) {
        return Err(err("unsupported rule action"));
    }
    let payload = if action == "RULE-SET" {
        field_str(row, "ruleProvider")
    } else {
        field_str(row, "content")
    };
    let target = if action == "SUB-RULE" {
        field_str(row, "subRule")
    } else {
        field_str(row, "ruleTarget")
    };
    if target.is_empty()
        || target
            .chars()
            .any(|c| matches!(c, ',' | '\r' | '\n' | '\0'))
    {
        return Err(err("rule target is required"));
    }
    let mut fields = Vec::with_capacity(5);
    fields.push(action.as_str());
    if action != "MATCH" {
        if payload.is_empty() || payload.chars().any(|c| matches!(c, '\r' | '\n' | '\0')) {
            return Err(err("rule payload is required"));
        }
        fields.push(payload);
    }
    fields.push(target);
    if matches!(
        action.as_str(),
        "GEOIP" | "IP-ASN" | "IP-CIDR" | "IP-CIDR6" | "IP-SUFFIX" | "RULE-SET"
    ) {
        if row.get("src").and_then(Value::as_bool) == Some(true) {
            fields.push("src");
        }
        if row.get("noResolve").and_then(Value::as_bool) == Some(true) {
            fields.push("no-resolve");
        }
    }
    Ok(fields.join(","))
}

/// Parses a Clash rule line into an authoring rule object.
pub fn parse_rule(line: &str) -> Result<AuthoringObject, AuthoringError> {
    let fields: Vec<&str> = line.split(',').map(str::trim).collect();
    let Some(first) = fields.first() else {
        return Err(err("unsupported rule action"));
    };
    let action = first.to_ascii_uppercase();
    let mut row = AuthoringObject::new();
    row.insert(
        "ruleAction".to_owned(),
        Value::String(action.replace('-', "_")),
    );
    let rest = &fields[1..];
    if action == "MATCH" {
        if rest.len() == 1 {
            row.insert("ruleTarget".to_owned(), Value::String(rest[0].to_owned()));
        }
    } else if matches!(action.as_str(), "AND" | "OR" | "NOT" | "SUB-RULE")
        || action.ends_with("REGEX")
    {
        if rest.len() > 1 {
            row.insert(
                "content".to_owned(),
                Value::String(rest[..rest.len() - 1].join(",")),
            );
            let key = if action == "SUB-RULE" {
                "subRule"
            } else {
                "ruleTarget"
            };
            row.insert(
                key.to_owned(),
                Value::String(rest[rest.len() - 1].to_owned()),
            );
        }
    } else if rest.len() >= 2 {
        let key = if action == "RULE-SET" {
            "ruleProvider"
        } else {
            "content"
        };
        row.insert(key.to_owned(), Value::String(rest[0].to_owned()));
        row.insert("ruleTarget".to_owned(), Value::String(rest[1].to_owned()));
        for &param in &rest[2..] {
            match param {
                "src" => {
                    row.insert("src".to_owned(), Value::Bool(true));
                }
                "no-resolve" => {
                    row.insert("noResolve".to_owned(), Value::Bool(true));
                }
                _ => return Err(err("unsupported rule parameter")),
            }
        }
    }
    let _ = rule_line(&row)?;
    Ok(row)
}
