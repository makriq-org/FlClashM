//! Profile inspection (`profile.inspect`), custom profile composition,
//! key-level overrides, and authoring import/copy helpers.
//!
//! Port of Go `core/backend/compile/{inspect,authoring,overrides}.go`
//! and `core/backend/service/{custom_import,copy_proxy}.go`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use flclashm_compiler::{CompileCapabilities, CompileInput, RawProfile, SecurityPolicy};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use url::Url;

use crate::authoring::{
    AuthoringObject, Collections, collections_from_value, field_str, id_string, ordered,
    rule_action, rule_line, scoped,
};
use crate::codec::compile_rules;
use crate::codec::yaml::parse_profile_yaml;
use crate::store::{MAX_PROFILE_BYTES, atomic_write_private, ensure_private_dir, sha256_hex};

/// Optional Android package resolution dependencies for [`inspect_profile_input_with_options`].
#[derive(Clone, Copy, Debug, Default)]
pub struct InspectPackageDeps<'a> {
    pub installed_packages: Option<&'a [String]>,
    pub package_lists: Option<&'a BTreeMap<String, String>>,
}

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
    inspect_profile_input_with_dir(input, "")
}

/// Inspects a [`CompileInput`], materializing referenced authoring rule-providers
/// under `<profiles_dir>/providers/authoring` when `profiles_dir` is provided.
pub fn inspect_profile_input_with_dir(
    input: &CompileInput,
    profiles_dir: &str,
) -> Result<ProfileInspection, String> {
    inspect_profile_input_with_options(input, profiles_dir, InspectPackageDeps::default())
}

/// Inspects a [`CompileInput`] with optional Android package resolution dependencies.
pub fn inspect_profile_input_with_options(
    input: &CompileInput,
    profiles_dir: &str,
    deps: InspectPackageDeps<'_>,
) -> Result<ProfileInspection, String> {
    let Some(profile) = &input.profile else {
        return Err("profile not found".to_owned());
    };
    let is_custom = profile.metadata.get("type").and_then(Value::as_str) == Some("custom");

    let (config, source_for_digest) = if is_custom {
        let cols: Collections =
            collections_from_value(input.authoring.as_ref()).map_err(|err| err.to_string())?;
        let mut cfg = build_custom_config_base(profile, &input.profiles, &cols)?;
        apply_key_overrides(
            &mut cfg,
            &input.settings,
            &profile.metadata,
            &input.capabilities.platform,
        )?;
        inject_rule_providers(&mut cfg, profile, &cols, profiles_dir)?;
        let encoded = serde_json::to_string(&cfg).unwrap_or_default();
        (cfg, encoded)
    } else {
        let cfg = parse_profile_yaml(&profile.text)?;
        (cfg, profile.text.clone())
    };

    let mut diagnostics = Vec::new();
    let access_control = inspect_access_control(
        &config,
        &profile.id,
        &input.capabilities,
        deps,
        &mut diagnostics,
    )?;
    Ok(fill_inspection(
        config,
        &source_for_digest,
        access_control,
        diagnostics,
    ))
}

/// Builds the full Clash config map for a `CompileInput` (used by `profile.render`).
pub fn build_profile_config(input: &CompileInput) -> Result<Map<String, Value>, String> {
    build_profile_config_with_dir(input, "")
}

/// Builds the full Clash config map for a `CompileInput` with rule-provider materialization.
pub fn build_profile_config_with_dir(
    input: &CompileInput,
    profiles_dir: &str,
) -> Result<Map<String, Value>, String> {
    build_profile_config_with_options(input, profiles_dir, InspectPackageDeps::default())
}

/// Builds the full Clash config map for a `CompileInput` with rule-provider materialization
/// and optional Android package resolution dependencies.
pub fn build_profile_config_with_options(
    input: &CompileInput,
    profiles_dir: &str,
    deps: InspectPackageDeps<'_>,
) -> Result<Map<String, Value>, String> {
    let inspection = inspect_profile_input_with_options(input, profiles_dir, deps)?;
    Ok(inspection.config)
}

fn fill_inspection(
    config: Map<String, Value>,
    source: &str,
    access_control: Option<Map<String, Value>>,
    diagnostics: Vec<String>,
) -> ProfileInspection {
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
        access_control,
        diagnostics,
    }
}

struct InspectPackageSelector {
    pattern: String,
    include: bool,
    scan: bool,
    inline: bool,
    regex: Option<Regex>,
}

fn parse_inspect_package_selector(
    raw_value: &str,
    inline: bool,
) -> Result<InspectPackageSelector, String> {
    let raw = raw_value.trim();
    let (include, pattern) = if let Some(rest) = raw.strip_prefix('!') {
        (false, rest.trim())
    } else {
        (true, raw)
    };
    if pattern.is_empty() {
        return Err("empty Android package selector".to_owned());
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
        let compiled = Regex::new(&expression)
            .map_err(|_| "invalid Android package regular expression".to_owned())?;
        Some(compiled)
    } else {
        None
    };
    Ok(InspectPackageSelector {
        pattern: pattern.to_owned(),
        include,
        scan,
        inline,
        regex,
    })
}

fn parse_inspect_package_body(body: &str) -> Result<Vec<InspectPackageSelector>, String> {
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
    parse_inspect_package_selectors(Some(&Value::Array(values)), false)
}

fn parse_inspect_package_selectors(
    value: Option<&Value>,
    inline: bool,
) -> Result<Vec<InspectPackageSelector>, String> {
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
        return Err("package selectors must be a list or string".to_owned());
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let text = match &item {
            Value::String(s) => s.trim().to_owned(),
            Value::Number(n) => n.to_string(),
            Value::Bool(b) => b.to_string(),
            Value::Null => String::new(),
            other => other.to_string(),
        };
        if text.is_empty() {
            continue;
        }
        out.push(parse_inspect_package_selector(&text, inline)?);
    }
    Ok(out)
}

fn is_inspect_http_url(value: &str) -> bool {
    Url::parse(value).is_ok_and(|u| {
        u.host_str().is_some_and(|h| !h.is_empty()) && matches!(u.scheme(), "http" | "https")
    })
}

fn inspect_package_urls(
    value: Option<&Value>,
    prefer_url: bool,
    field: &str,
    diagnostics: &mut Vec<String>,
) -> Result<Vec<String>, String> {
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
    let mut seen = BTreeSet::new();
    let mut ignored = false;
    for item in items {
        let mut address = String::new();
        let mut local = String::new();
        if let Some(s) = item.as_str() {
            let trimmed = s.trim();
            if is_inspect_http_url(trimmed) {
                address = trimmed.to_owned();
            } else if prefer_url && !trimmed.is_empty() {
                return Err("package source must be an HTTP(S) URL".to_owned());
            } else {
                local = trimmed.to_owned();
            }
        } else if let Some(descriptor) = item.as_object() {
            if let Some(p) = descriptor.get("path")
                && !p.is_null()
            {
                local = p.as_str().map(str::trim).unwrap_or("").to_owned();
            }
            if let Some(u) = descriptor.get("url")
                && !u.is_null()
            {
                address = u.as_str().map(str::trim).unwrap_or("").to_owned();
            }
            if prefer_url && address.is_empty() {
                if is_inspect_http_url(&local) {
                    address = std::mem::take(&mut local);
                } else if !local.is_empty() {
                    return Err("package source must be an HTTP(S) URL".to_owned());
                }
            }
            if !address.is_empty() && !is_inspect_http_url(&address) {
                return Err("invalid package source URL".to_owned());
            }
        } else {
            return Err("package source must be a string or map".to_owned());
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

/// Computes the profile-declared Android split-tunneling `accessControl` payload
/// matching Go `Compiler.inspectAccessControl`.
///
/// Include/exclude conflicts remain fatal errors. When wildcard/URL resolution requires
/// external dependencies (`installed_packages` or `package_lists`) that are unavailable,
/// inspection records a diagnostic and returns `Ok(None)` instead of blocking editor
/// inspection or `profile.render`.
fn inspect_access_control(
    config: &Map<String, Value>,
    profile_id: &str,
    capabilities: &CompileCapabilities,
    deps: InspectPackageDeps<'_>,
    diagnostics: &mut Vec<String>,
) -> Result<Option<Map<String, Value>>, String> {
    if capabilities.platform != "android" {
        return Ok(None);
    }
    let Some(tun) = config.get("tun").and_then(Value::as_object) else {
        return Ok(None);
    };
    let mut groups: [Vec<InspectPackageSelector>; 2] = [Vec::new(), Vec::new()];
    let mut unresolved_urls: [Vec<String>; 2] = [Vec::new(), Vec::new()];
    let mut has_source = false;
    let mut need_inventory = false;
    let mut missing_store = false;

    for (index, mode) in ["include", "exclude"].into_iter().enumerate() {
        let field = format!("tun.{mode}-package");
        let inline = parse_inspect_package_selectors(tun.get(&format!("{mode}-package")), true)?;
        for s in &inline {
            need_inventory |= s.scan;
        }
        groups[index] = inline;

        let mut urls = Vec::new();
        for kind in ["file", "url"] {
            let raw = tun.get(&format!("{mode}-package-{kind}"));
            need_inventory |= raw.is_some_and(|v| !v.is_null());
            let sources =
                inspect_package_urls(raw, kind == "url", &format!("{field}-{kind}"), diagnostics)?;
            urls.extend(sources);
        }
        has_source |= !urls.is_empty();
        if !urls.is_empty() {
            if let Some(store) = deps.package_lists {
                for address in urls {
                    let scoped_key = format!("{profile_id}:{address}");
                    if let Some(body) = store.get(&scoped_key).or_else(|| store.get(&address)) {
                        let parsed = parse_inspect_package_body(body)?;
                        for s in &parsed {
                            need_inventory |= s.scan;
                        }
                        groups[index].extend(parsed);
                    } else {
                        unresolved_urls[index].push(address);
                    }
                }
            } else {
                missing_store = true;
                unresolved_urls[index].extend(urls);
            }
        }
    }

    let has_include = !groups[0].is_empty() || !unresolved_urls[0].is_empty();
    let has_exclude = !groups[1].is_empty() || !unresolved_urls[1].is_empty();
    if has_include && has_exclude {
        return Err(
            "Android profile split tunneling requires either include or exclude selectors"
                .to_owned(),
        );
    }

    if missing_store {
        diagnostics.push("Android package list store is unavailable for inspection.".to_owned());
        return Ok(None);
    }
    if !unresolved_urls[0].is_empty() || !unresolved_urls[1].is_empty() {
        for address in unresolved_urls[0].iter().chain(unresolved_urls[1].iter()) {
            diagnostics.push(format!(
                "Android package list unavailable for inspection: {address}."
            ));
        }
        return Ok(None);
    }

    let mut inventory: Vec<String> = Vec::new();
    if need_inventory && (has_source || !groups[0].is_empty() || !groups[1].is_empty()) {
        let Some(installed) = deps.installed_packages.filter(|pkgs| !pkgs.is_empty()) else {
            diagnostics.push(
                "Android installed package inventory is unavailable for inspection.".to_owned(),
            );
            return Ok(None);
        };
        inventory = installed.iter().map(|p| p.trim().to_owned()).collect();
    }

    let mut access: Option<Map<String, Value>> = None;
    for (index, selectors) in groups.iter().enumerate() {
        if selectors.is_empty() {
            continue;
        }
        let mut resolved: Vec<String> = Vec::new();
        let mut exists: BTreeSet<String> = BTreeSet::new();
        let apply = |name: &str,
                     include: bool,
                     resolved: &mut Vec<String>,
                     exists: &mut BTreeSet<String>| {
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

        for s in selectors {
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
                let matched = match &s.regex {
                    Some(re) => re.is_match(name),
                    None => name == &s.pattern,
                };
                if matched {
                    apply(name, s.include, &mut resolved, &mut exists);
                }
            }
        }
        let resolved_vals: Vec<Value> = resolved.into_iter().map(Value::String).collect();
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
        SecurityPolicy.enforce_self_bypass(&mut acc, capabilities);
        access = Some(acc);
    }

    Ok(access)
}

/// Composes a custom profile from authoring declarations and referenced provider profiles.
pub fn build_custom_config(
    profile: &RawProfile,
    provider_profiles: &BTreeMap<String, RawProfile>,
    authoring_val: Option<&Value>,
) -> Result<Map<String, Value>, String> {
    build_custom_config_with_dir(profile, provider_profiles, authoring_val, "")
}

/// Composes a custom profile and materializes referenced `clashProviders` rule-providers
/// under `<profiles_dir>/providers/authoring`.
pub fn build_custom_config_with_dir(
    profile: &RawProfile,
    provider_profiles: &BTreeMap<String, RawProfile>,
    authoring_val: Option<&Value>,
    profiles_dir: &str,
) -> Result<Map<String, Value>, String> {
    let cols: Collections = collections_from_value(authoring_val).map_err(|err| err.to_string())?;
    let mut config = build_custom_config_base(profile, provider_profiles, &cols)?;
    inject_rule_providers(&mut config, profile, &cols, profiles_dir)?;
    Ok(config)
}

fn build_custom_config_base(
    profile: &RawProfile,
    provider_profiles: &BTreeMap<String, RawProfile>,
    cols: &Collections,
) -> Result<Map<String, Value>, String> {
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

fn inject_rule_providers(
    config: &mut Map<String, Value>,
    profile: &RawProfile,
    cols: &Collections,
    profiles_dir: &str,
) -> Result<(), String> {
    let mut used = BTreeSet::new();
    fn scan(value: &Value, used: &mut BTreeSet<String>) {
        match value {
            Value::String(s) => {
                for part in s.split("rule-set:").skip(1) {
                    let first = part
                        .split([')', '(', '#', ' '])
                        .find(|seg| !seg.is_empty())
                        .unwrap_or("");
                    for name in first.split(',') {
                        if !name.is_empty() {
                            used.insert(name.to_owned());
                        }
                    }
                }
                let fields: Vec<&str> = s.split(',').collect();
                for (i, field) in fields.iter().enumerate() {
                    if field.trim_matches(|c| matches!(c, ' ' | '(' | ')')) == "RULE-SET"
                        && i + 1 < fields.len()
                    {
                        let name = fields[i + 1].trim_matches(|c| matches!(c, ' ' | '(' | ')'));
                        if !name.is_empty() {
                            used.insert(name.to_owned());
                        }
                    }
                }
            }
            Value::Array(arr) => {
                for item in arr {
                    scan(item, used);
                }
            }
            Value::Object(obj) => {
                for (k, v) in obj {
                    scan(&Value::String(k.clone()), used);
                    scan(v, used);
                }
            }
            _ => {}
        }
    }

    if let Some(rules) = config.get("rules") {
        scan(rules, &mut used);
    }
    if let Some(overrides) = profile.metadata.get("overrides") {
        scan(overrides, &mut used);
    }
    if let Some(dns) = config.get("dns") {
        scan(dns, &mut used);
    }

    let mut providers = config
        .get("rule-providers")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    if let Some(rows) = cols.get("clashProviders") {
        for row in rows {
            let label = field_str(row, "label").to_owned();
            if label.is_empty()
                || !used.contains(&label)
                || providers.get(&label).is_some_and(|v| !v.is_null())
            {
                continue;
            }
            let def = build_rule_provider(row, profiles_dir)
                .map_err(|err| format!("rule provider {label}: {err}"))?;
            providers.insert(label, Value::Object(def));
        }
    }

    config.insert(
        "rule-providers".to_owned(),
        Value::Object(providers.clone()),
    );

    for name in &used {
        if !providers.get(name).is_some_and(|v| !v.is_null()) {
            return Err(format!("missing rule provider {name}"));
        }
    }
    Ok(())
}

fn build_rule_provider(
    row: &AuthoringObject,
    profiles_dir: &str,
) -> Result<Map<String, Value>, String> {
    let behavior = match field_str(row, "behavior") {
        "" => "classical",
        other => other,
    };
    let format = match field_str(row, "format") {
        "" => "yaml",
        other => other,
    };
    let mut def = Map::new();
    def.insert("behavior".to_owned(), Value::String(behavior.to_owned()));
    def.insert("format".to_owned(), Value::String(format.to_owned()));

    let content_bytes = extract_rule_resource_bytes(row)?;
    let Some(mut data) = content_bytes else {
        let address = field_str(row, "url");
        if !address.is_empty() {
            let id_addr = format!("{}@{address}", id_string(row.get("id")));
            let path = Path::new(profiles_dir)
                .join("providers")
                .join("authoring")
                .join(md5_hex(id_addr.as_bytes()));
            def.insert("type".to_owned(), Value::String("http".to_owned()));
            def.insert("url".to_owned(), Value::String(address.to_owned()));
            def.insert("interval".to_owned(), json!(86400));
            def.insert(
                "path".to_owned(),
                Value::String(path.to_string_lossy().into_owned()),
            );
            return Ok(def);
        }
        return Err("resource has no content".to_owned());
    };

    if data.len() > MAX_PROFILE_BYTES {
        return Err("rule resource exceeds size limit".to_owned());
    }
    let (info, mrs_bytes) = compile_rules(&data, false)?;
    let final_format = if let Some(mrs) = mrs_bytes {
        data = mrs;
        "mrs".to_owned()
    } else {
        info.format
    };
    if data.len() > MAX_PROFILE_BYTES {
        return Err("resource exceeds size limit".to_owned());
    }
    def.insert("format".to_owned(), Value::String(final_format.clone()));
    def.insert("behavior".to_owned(), Value::String(info.behavior));

    let dir = Path::new(profiles_dir).join("providers").join("authoring");
    if !dir.is_absolute() {
        return Err("private resource directory is required".to_owned());
    }
    ensure_private_dir(&dir).map_err(|err| err.to_string())?;
    let target = dir.join(format!("{}.{final_format}", sha256_hex(&data)));
    if !target.exists() {
        atomic_write_private(&target, ".resource-", &data).map_err(|err| err.to_string())?;
    }
    def.insert("type".to_owned(), Value::String("file".to_owned()));
    def.insert(
        "path".to_owned(),
        Value::String(target.to_string_lossy().into_owned()),
    );
    Ok(def)
}

fn extract_rule_resource_bytes(row: &AuthoringObject) -> Result<Option<Vec<u8>>, String> {
    if let Some(encoded) = row.get("contentBase64").and_then(Value::as_str)
        && !encoded.is_empty()
    {
        let decoded = STANDARD
            .decode(encoded)
            .map_err(|err| format!("invalid contentBase64: {err}"))?;
        return Ok(Some(decoded));
    }
    if let Some(content) = row.get("content").and_then(Value::as_str) {
        return Ok(Some(content.as_bytes().to_vec()));
    }
    Ok(None)
}

fn md5_hex(data: &[u8]) -> String {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    let mut a0: u32 = 0x67452301;
    let mut b0: u32 = 0xefcdab89;
    let mut c0: u32 = 0x98badcfe;
    let mut d0: u32 = 0x10325476;

    for chunk in msg.as_chunks::<64>().0 {
        let mut m = [0u32; 16];
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            m[i] = u32::from_le_bytes(*word);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let f = f.wrapping_add(a).wrapping_add(K[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f.rotate_left(S[i]));
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut digest = [0u8; 16];
    digest[0..4].copy_from_slice(&a0.to_le_bytes());
    digest[4..8].copy_from_slice(&b0.to_le_bytes());
    digest[8..12].copy_from_slice(&c0.to_le_bytes());
    digest[12..16].copy_from_slice(&d0.to_le_bytes());
    hex::encode(digest)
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
