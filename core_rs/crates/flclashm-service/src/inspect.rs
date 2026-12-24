//! Profile inspection (`profile.inspect`), custom profile composition,
//! key-level overrides, and authoring import/copy helpers.
//!
//! Port of Go `core/backend/compile/{inspect,authoring,overrides}.go`
//! and `core/backend/service/{custom_import,copy_proxy}.go`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicI64, Ordering};

use flclashm_compiler::{CompileInput, RawProfile};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::authoring::{
    AuthoringObject, Collections, collections_from_value, field_str, id_string, ordered,
    rule_action, rule_line, scoped,
};
use crate::codec::yaml::parse_profile_yaml;
use crate::store::sha256_hex;

/// Inspection payload returned by `profile.inspect`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileInspection {
    pub authentication: Map<String, Value>,
    pub base: Map<String, Value>,
    pub outbounds: Map<String, Value>,
    pub config: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_control: Option<Map<String, Value>>,
    pub diagnostics: Vec<String>,
}

const DNS_OVERRIDE_PATHS: &[&str] = &[
    "enable",
    "listen",
    "listen-routing-mark",
    "use-hosts",
    "use-system-hosts",
    "ipv6",
    "ipv6-timeout",
    "respect-rules",
    "prefer-h3",
    "cache-algorithm",
    "cache-max-size",
    "enhanced-mode",
    "fake-ip-range",
    "fake-ip-range6",
    "fake-ip-filter",
    "fake-ip-filter-mode",
    "fake-ip-ttl",
    "default-nameserver",
    "nameserver-policy",
    "nameserver",
    "fallback",
    "fallback-lazy-query",
    "proxy-server-nameserver",
    "proxy-server-nameserver-policy",
    "direct-nameserver",
    "direct-nameserver-follow-policy",
    "fallback-filter.geoip",
    "fallback-filter.geoip-code",
    "fallback-filter.geosite",
    "fallback-filter.ipcidr",
    "fallback-filter.domain",
];

const NTP_OVERRIDE_PATHS: &[&str] = &[
    "enable",
    "server",
    "port",
    "interval",
    "dialer-proxy",
    "write-to-system",
];

const SNIFFER_OVERRIDE_PATHS: &[&str] = &[
    "enable",
    "override-destination",
    "force-dns-mapping",
    "parse-pure-ip",
    "force-domain",
    "skip-domain",
    "skip-src-address",
    "skip-dst-address",
    "sniff.HTTP",
    "sniff.TLS",
    "sniff.QUIC",
];

const TUN_OVERRIDE_PATHS: &[&str] = &[
    "mtu",
    "congestion-controller",
    "strict-route",
    "route-address",
    "route-exclude-address",
    "dns-hijack",
    "udp-timeout",
    "disable-icmp-forwarding",
    "gso",
];

fn section_paths(section: &str) -> &'static [&'static str] {
    match section {
        "dns" => DNS_OVERRIDE_PATHS,
        "ntp" => NTP_OVERRIDE_PATHS,
        "sniffer" => SNIFFER_OVERRIDE_PATHS,
        "tun" => TUN_OVERRIDE_PATHS,
        _ => &[],
    }
}

/// Returns the list of recognized override key paths present in an imported section.
pub fn import_override_keys(section: &str, value: &Map<String, Value>) -> Vec<Value> {
    let mut out = Vec::new();
    for &path in section_paths(section) {
        if let Some((parent, field)) = path.split_once('.') {
            if let Some(child) = value.get(parent).and_then(Value::as_object)
                && child.keys().any(|k| k.eq_ignore_ascii_case(field))
            {
                out.push(Value::String(path.to_owned()));
            }
        } else if value.contains_key(path) {
            out.push(Value::String(path.to_owned()));
        }
    }
    out
}

/// Inspects a [`CompileInput`] (both ordinary YAML profiles and custom authoring profiles).
pub fn inspect_profile_input(input: &CompileInput) -> Result<ProfileInspection, String> {
    let Some(profile) = &input.profile else {
        return Err("profile not found".to_owned());
    };
    let is_custom = profile.metadata.get("type").and_then(Value::as_str) == Some("custom");

    let (config, source_for_digest) = if is_custom {
        let mut cfg = build_custom_config(profile, &input.profiles, input.authoring.as_ref())?;
        apply_key_overrides(
            &mut cfg,
            &input.settings,
            &profile.metadata,
            &input.capabilities.platform,
        )?;
        let encoded = serde_json::to_string(&cfg).unwrap_or_default();
        (cfg, encoded)
    } else {
        let cfg = parse_profile_yaml(&profile.text)?;
        (cfg, profile.text.clone())
    };

    Ok(fill_inspection(config, &source_for_digest))
}

/// Builds the full Clash config map for a `CompileInput` (used by `profile.render`).
pub fn build_profile_config(input: &CompileInput) -> Result<Map<String, Value>, String> {
    let inspection = inspect_profile_input(input)?;
    Ok(inspection.config)
}

fn fill_inspection(config: Map<String, Value>, source: &str) -> ProfileInspection {
    let mut authentication = Map::new();
    authentication.insert("enable".to_owned(), Value::Bool(false));
    authentication.insert("username".to_owned(), Value::String(String::new()));
    authentication.insert("password".to_owned(), Value::String(String::new()));

    if let Some(entries) = config.get("authentication").and_then(Value::as_array) {
        for entry in entries {
            if let Some(line) = entry.as_str()
                && let Some((user, pass)) = line.split_once(':')
                && !user.is_empty()
            {
                authentication.insert("enable".to_owned(), Value::Bool(true));
                authentication.insert("username".to_owned(), Value::String(user.to_owned()));
                authentication.insert("password".to_owned(), Value::String(pass.to_owned()));
                break;
            }
        }
    }

    let proxies_list = config
        .get("proxies")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let groups_list = config
        .get("proxy-groups")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let providers_map = config
        .get("proxy-providers")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let rules_list = config
        .get("rules")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut outbounds = Map::new();
    outbounds.insert("proxies".to_owned(), Value::Array(proxies_list.clone()));
    outbounds.insert("proxy-groups".to_owned(), Value::Array(groups_list.clone()));
    outbounds.insert("proxy-providers".to_owned(), Value::Object(providers_map));

    let mut base_cfg = config.clone();
    for key in ["proxies", "proxy-groups", "rules", "sub-rules"] {
        base_cfg.remove(key);
    }

    let mut present: Vec<String> = config.keys().cloned().collect();
    if let Some(tun) = config.get("tun").and_then(Value::as_object) {
        for key in tun.keys() {
            present.push(format!("tun.{key}"));
        }
    }
    present.sort();

    let mut match_rules = Vec::new();
    for entry in &rules_list {
        if let Some(rule) = entry.as_str() {
            let kind = rule.split(',').next().unwrap_or("").trim();
            if kind.eq_ignore_ascii_case("MATCH") {
                match_rules.push(Value::String(rule.to_owned()));
            }
        }
    }

    let mut base = Map::new();
    base.insert("config".to_owned(), Value::Object(base_cfg));
    base.insert(
        "digest".to_owned(),
        Value::String(sha256_hex(source.as_bytes())),
    );
    base.insert(
        "present".to_owned(),
        Value::Array(present.into_iter().map(Value::String).collect()),
    );
    base.insert("proxies".to_owned(), json!(proxies_list.len()));
    base.insert("proxy-groups".to_owned(), json!(groups_list.len()));
    base.insert("rules".to_owned(), json!(rules_list.len()));
    base.insert("match-rules".to_owned(), Value::Array(match_rules));

    ProfileInspection {
        authentication,
        base,
        outbounds,
        config,
        access_control: None,
        diagnostics: Vec::new(),
    }
}

/// Composes a custom profile from authoring declarations and referenced provider profiles.
pub fn build_custom_config(
    profile: &RawProfile,
    provider_profiles: &BTreeMap<String, RawProfile>,
    authoring_val: Option<&Value>,
) -> Result<Map<String, Value>, String> {
    let cols: Collections = collections_from_value(authoring_val).map_err(|err| err.to_string())?;
    let id = &profile.id;

    let mut groups: Vec<Value> = Vec::new();
    let mut named: BTreeSet<String> = BTreeSet::new();
    let mut used_providers: BTreeSet<String> = BTreeSet::new();
    let mut all_proxies = false;
    let mut all_providers = false;

    if let Some(rows) = cols.get("proxyGroups") {
        for row in scoped(rows, id) {
            let group = group_definition(&row);
            if let Some(arr) = group.get("proxies").and_then(Value::as_array) {
                for p in arr {
                    if let Some(s) = p.as_str() {
                        named.insert(s.to_owned());
                    }
                }
            }
            if let Some(fb) = group.get("empty-fallback").and_then(Value::as_str)
                && !fb.is_empty()
            {
                named.insert(fb.to_owned());
            }
            if let Some(arr) = group.get("use").and_then(Value::as_array) {
                for p in arr {
                    if let Some(s) = p.as_str() {
                        used_providers.insert(s.to_owned());
                    }
                }
            }
            if group.get("include-all-proxies").and_then(Value::as_bool) == Some(true) {
                all_proxies = true;
            }
            if group.get("include-all-providers").and_then(Value::as_bool) == Some(true) {
                all_providers = true;
            }
            groups.push(Value::Object(group));
        }
    }

    let profile_rules = cols
        .get("rules")
        .map(|rows| scoped(rows, id))
        .unwrap_or_default();
    for rule in &profile_rules {
        let target = field_str(rule, "ruleTarget");
        if !target.is_empty() && rule_action(rule) != "SUB-RULE" {
            named.insert(target.to_owned());
        }
    }

    if let Some(chains) = cols.get("proxyChains") {
        for row in scoped(chains, id) {
            if row.get("enabled").and_then(Value::as_bool) == Some(false) {
                continue;
            }
            if let Some(hops) = row.get("hops").and_then(Value::as_array) {
                for hop in hops {
                    if let Some(s) = hop.as_str() {
                        named.insert(s.to_owned());
                    }
                }
            }
        }
    }

    let mut dialers: BTreeMap<String, String> = BTreeMap::new();
    if let Some(rows) = cols.get("proxyDialers") {
        for row in scoped(rows, id) {
            dialers.insert(
                id_string(row.get("proxyId")),
                field_str(&row, "target").to_owned(),
            );
        }
    }

    let mut defs: Vec<Map<String, Value>> = Vec::new();
    let mut by_name: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    let mut dial_by_name: BTreeMap<String, String> = BTreeMap::new();
    if let Some(rows) = cols.get("customProxies") {
        for row in ordered(rows) {
            let mut def = row
                .get("definition")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let name = def
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            def.remove("dialer-proxy");
            if let Some(dialer) = dialers.get(&id_string(row.get("id")))
                && !dialer.is_empty()
            {
                def.insert("dialer-proxy".to_owned(), Value::String(dialer.clone()));
                dial_by_name.insert(name.clone(), dialer.clone());
            }
            by_name.insert(name, def.clone());
            defs.push(def);
        }
    }

    let initial_named: Vec<String> = named.iter().cloned().collect();
    let mut visiting = BTreeSet::new();
    let mut done = BTreeSet::new();
    for name in initial_named {
        include_deps(
            &name,
            &by_name,
            &dial_by_name,
            &groups,
            &mut named,
            &mut visiting,
            &mut done,
        )?;
    }

    let proxies: Vec<Value> = defs
        .into_iter()
        .filter(|def| {
            let name = def.get("name").and_then(Value::as_str).unwrap_or("");
            all_proxies || named.contains(name)
        })
        .map(Value::Object)
        .collect();

    let mut providers = Map::new();
    let override_provider_opts = profile
        .metadata
        .get("overrides")
        .and_then(|o| o.get("proxy-providers"))
        .and_then(Value::as_object);
    for source in provider_profiles.values() {
        let label = source
            .metadata
            .get("label")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(&source.id);
        if !all_providers && !used_providers.contains(label) {
            continue;
        }
        if source.source_missing {
            return Err(format!("provider {label} source is unavailable"));
        }
        let parsed =
            parse_profile_yaml(&source.text).map_err(|err| format!("provider {label}: {err}"))?;
        let payload = parsed
            .get("proxies")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut entry = Map::new();
        entry.insert("type".to_owned(), Value::String("inline".to_owned()));
        entry.insert("payload".to_owned(), Value::Array(payload));
        if let Some(opts) = override_provider_opts
            .and_then(|m| m.get(label))
            .and_then(Value::as_object)
        {
            for (k, v) in provider_definition(opts) {
                entry.insert(k, v);
            }
        }
        providers.insert(label.to_owned(), Value::Object(entry));
    }

    for name in &used_providers {
        if !providers.contains_key(name) {
            return Err(format!("missing proxy provider {name}"));
        }
    }

    let mut rules = Vec::with_capacity(profile_rules.len());
    for row in &profile_rules {
        let line = rule_line(row).map_err(|err| err.to_string())?;
        rules.push(Value::String(line));
    }

    let mut config = profile
        .metadata
        .get("customConfig")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    config.insert("proxies".to_owned(), Value::Array(proxies));
    config.insert("proxy-groups".to_owned(), Value::Array(groups));
    config.insert("proxy-providers".to_owned(), Value::Object(providers));
    config.insert("rule-providers".to_owned(), Value::Object(Map::new()));
    config.insert("rules".to_owned(), Value::Array(rules));

    Ok(config)
}

fn include_deps(
    name: &str,
    by_name: &BTreeMap<String, Map<String, Value>>,
    dial_by_name: &BTreeMap<String, String>,
    groups: &[Value],
    named: &mut BTreeSet<String>,
    visiting: &mut BTreeSet<String>,
    done: &mut BTreeSet<String>,
) -> Result<(), String> {
    if visiting.contains(name) {
        return Err("cyclic custom dialer chain".to_owned());
    }
    if done.contains(name) {
        return Ok(());
    }
    visiting.insert(name.to_owned());
    if by_name.contains_key(name) {
        named.insert(name.to_owned());
        if let Some(target) = dial_by_name.get(name)
            && !target.is_empty()
        {
            include_deps(target, by_name, dial_by_name, groups, named, visiting, done)?;
        }
    }
    for entry in groups {
        if let Some(g) = entry.as_object()
            && g.get("name").and_then(Value::as_str) == Some(name)
            && let Some(members) = g.get("proxies").and_then(Value::as_array)
        {
            for member in members {
                if let Some(m) = member.as_str() {
                    include_deps(m, by_name, dial_by_name, groups, named, visiting, done)?;
                }
            }
        }
    }
    visiting.remove(name);
    done.insert(name.to_owned());
    Ok(())
}

fn group_definition(row: &AuthoringObject) -> Map<String, Value> {
    const KEYS: [&str; 22] = [
        "name",
        "type",
        "proxies",
        "use",
        "use-position",
        "interval",
        "lazy",
        "disable-udp",
        "url",
        "timeout",
        "max-failed-times",
        "filter",
        "exclude-filter",
        "exclude-type",
        "expected-status",
        "tolerance",
        "strategy",
        "hash-key",
        "default-selected",
        "empty-fallback",
        "include-all-proxies",
        "include-all-providers",
    ];
    let mut out = Map::new();
    for key in KEYS.into_iter().chain(["hidden", "icon"]) {
        let Some(val) = row.get(key) else {
            continue;
        };
        if val.is_null() || val.as_str() == Some("") {
            continue;
        }
        if matches!(key, "proxies" | "use") && val.as_array().is_some_and(Vec::is_empty) {
            continue;
        }
        out.insert(key.to_owned(), val.clone());
    }
    if row.get("include-all").and_then(Value::as_bool) == Some(true) {
        out.insert("include-all-proxies".to_owned(), Value::Bool(true));
        out.insert("include-all-providers".to_owned(), Value::Bool(true));
    }
    let kind = field_str(row, "type");
    if kind != "url-test" {
        out.remove("tolerance");
    }
    if kind != "select" {
        out.remove("default-selected");
    }
    if kind != "load-balance" {
        out.remove("strategy");
        out.remove("hash-key");
    } else if field_str(row, "strategy") == "round-robin" {
        out.remove("hash-key");
    }
    out
}

fn provider_definition(row: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for key in ["filter", "exclude-filter"] {
        if let Some(val) = row.get(key)
            && !val.is_null()
        {
            out.insert(key.to_owned(), val.clone());
        }
    }
    if let Some(check) = row.get("health-check").and_then(Value::as_object) {
        let mut cleaned = Map::new();
        for (k, v) in check {
            if !v.is_null() && v.as_str() != Some("") {
                cleaned.insert(k.clone(), v.clone());
            }
        }
        if !cleaned.is_empty() {
            cleaned.insert("enable".to_owned(), Value::Bool(true));
            if cleaned
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .is_empty()
            {
                cleaned.insert(
                    "url".to_owned(),
                    Value::String("https://www.gstatic.com/generate_204".to_owned()),
                );
            }
            out.insert("health-check".to_owned(), Value::Object(cleaned));
        }
    }
    if let Some(overrides) = row.get("override").and_then(Value::as_object) {
        let mut cleaned = Map::new();
        for (k, v) in overrides {
            if !v.is_null() && v.as_str() != Some("") {
                cleaned.insert(k.clone(), v.clone());
            }
        }
        if !cleaned.is_empty() {
            out.insert("override".to_owned(), Value::Object(cleaned));
        }
    }
    out
}

fn apply_key_overrides(
    config: &mut Map<String, Value>,
    settings: &Map<String, Value>,
    metadata: &Map<String, Value>,
    platform: &str,
) -> Result<(), String> {
    let patch = settings
        .get("patchClashConfig")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let local = metadata
        .get("overrides")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let custom = metadata.get("type").and_then(Value::as_str) == Some("custom");

    for source in [&patch, &local] {
        for section in ["dns", "ntp", "sniffer"] {
            let Some(fragment) = selected_overrides(source, section, custom)? else {
                continue;
            };
            let existing = config
                .get(section)
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let merged = merge_section(existing, &fragment, section);
            config.insert(section.to_owned(), Value::Object(merged));
        }
    }

    if platform == "android"
        && let Some(Value::Object(ntp)) = config.get_mut("ntp")
    {
        ntp.insert("write-to-system".to_owned(), Value::Bool(false));
    }
    Ok(())
}

fn selected_overrides(
    source: &Map<String, Value>,
    section: &str,
    custom: bool,
) -> Result<Option<Map<String, Value>>, String> {
    let Some(keys_val) = source.get(&format!("{section}-override-keys")) else {
        return Ok(None);
    };
    let Some(rows) = keys_val.as_array() else {
        return Err(format!("{section} override keys must be an array"));
    };
    let allowed = section_paths(section);
    let mut keys = Vec::with_capacity(rows.len());
    for entry in rows {
        let Some(p) = entry.as_str() else {
            return Err(format!("unsupported {section} override key"));
        };
        if !allowed.contains(&p) {
            return Err(format!("unsupported {section} override key"));
        }
        keys.push(p);
    }

    let storage = if section == "tun" && source.contains_key("tun-override") {
        "tun-override"
    } else {
        section
    };
    let mut values = source
        .get(storage)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if section == "sniffer"
        && let Some(supplied) = source
            .get(storage)
            .and_then(|s| s.get("sniff"))
            .and_then(Value::as_object)
    {
        let mut upper = Map::new();
        for (k, v) in supplied {
            upper.insert(k.to_ascii_uppercase(), v.clone());
        }
        values.insert("sniff".to_owned(), Value::Object(upper));
    }

    let mut out = Map::new();
    for path in keys {
        let (value, nested) = if let Some((parent, field)) = path.split_once('.') {
            (
                values
                    .get(parent)
                    .and_then(Value::as_object)
                    .and_then(|m| m.get(field)),
                Some((parent, field)),
            )
        } else {
            (values.get(path), None)
        };
        let Some(val) = value else {
            continue;
        };
        if val.is_null() {
            continue;
        }
        let empty = match val {
            Value::String(s) => s.is_empty(),
            Value::Array(a) => a.is_empty(),
            Value::Object(m) => m.is_empty(),
            _ => false,
        };
        if empty && (section != "dns" || custom || path == "nameserver") {
            continue;
        }
        if let Some((parent, field)) = nested {
            let entry = out
                .entry(parent.to_owned())
                .or_insert_with(|| Value::Object(Map::new()));
            if let Value::Object(child) = entry {
                child.insert(field.to_owned(), val.clone());
            }
        } else {
            out.insert(path.to_owned(), val.clone());
        }
    }
    Ok(Some(out))
}

fn merge_section(
    mut raw: Map<String, Value>,
    patch: &Map<String, Value>,
    section: &str,
) -> Map<String, Value> {
    for (key, value) in patch {
        if section == "dns"
            && key == "fallback-filter"
            && let Value::Object(p_obj) = value
        {
            let mut nested = raw
                .get(key)
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            for (k, v) in p_obj {
                nested.insert(k.clone(), v.clone());
            }
            raw.insert(key.clone(), Value::Object(nested));
        } else if section == "sniffer"
            && key == "sniff"
            && let Value::Object(p_obj) = value
        {
            let mut sniff = raw
                .get(key)
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            for (name, entry) in p_obj {
                let to_remove: Vec<String> = sniff
                    .keys()
                    .filter(|k| k.eq_ignore_ascii_case(name))
                    .cloned()
                    .collect();
                for old in to_remove {
                    sniff.remove(&old);
                }
                sniff.insert(name.to_ascii_uppercase(), entry.clone());
            }
            raw.insert(key.clone(), Value::Object(sniff));
        } else {
            raw.insert(key.clone(), value.clone());
        }
    }
    raw
}

static DECLARATION_SEQ: AtomicI64 = AtomicI64::new(0);

/// Generates a unique monotonic 64-bit integer declaration ID (never exceeding signed int64).
pub fn new_declaration_id() -> i64 {
    loop {
        let prev = DECLARATION_SEQ.load(Ordering::SeqCst);
        let now = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(1);
        let next = if now <= prev { prev + 1 } else { now };
        if DECLARATION_SEQ
            .compare_exchange(prev, next, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            return next;
        }
    }
}

/// Computes a canonical comparison key for a proxy definition (ignoring `name` and `dialer-proxy`).
pub fn proxy_comparable(def: &Map<String, Value>) -> String {
    let mut cleaned = def.clone();
    cleaned.remove("name");
    cleaned.remove("dialer-proxy");
    let normalized = normalize_comparable(&Value::Object(cleaned));
    serde_json::to_string(&normalized).unwrap_or_default()
}

fn normalize_comparable(val: &Value) -> Value {
    match val {
        Value::Number(n) => Value::String(n.to_string()),
        Value::Array(arr) => Value::Array(arr.iter().map(normalize_comparable).collect()),
        Value::Object(map) => {
            let mut sorted: BTreeMap<String, Value> = BTreeMap::new();
            for (k, v) in map {
                sorted.insert(k.clone(), normalize_comparable(v));
            }
            let mut out = Map::new();
            for (k, v) in sorted {
                out.insert(k, v);
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// Allocates a collision-free name (`Name`, `Name(1)`, `Name(2)`, ...) and records it in `taken`.
pub fn free_name(base: &str, taken: &mut BTreeSet<String>) -> String {
    let name = if base.trim().is_empty() {
        "Imported"
    } else {
        base
    };
    let mut candidate = name.to_owned();
    let mut i = 1u64;
    while taken.contains(&candidate) {
        candidate = format!("{name}({i})");
        i += 1;
    }
    taken.insert(candidate.clone());
    candidate
}
