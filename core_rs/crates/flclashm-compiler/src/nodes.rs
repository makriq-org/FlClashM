//! External transport compiler for all 6 built-in transports:
//! `naiveproxy`, `byedpi`, `olcrtc`, `stormdns`, `qwdtt`, and `soar`.

use std::collections::{BTreeMap, HashSet};
use std::net::IpAddr;
use std::sync::OnceLock;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use regex::Regex;
use serde::Serialize;
use serde_json::{Map, Value, json};
use url::Url;

use crate::authoring::{get_proxy_slot, proxy_slots, set_proxy_slot};
use crate::cli::cli_arguments;
use crate::crypto::{hmac_sha256_hex, md5_hex, sha256_hex};
use crate::defaults::{list_cloned, number_f64, object_cloned, text};
use crate::netpolicy::{
    canonical_ip_string, has_control_chars, join_host_port, parse_bootstrap_dns, public_list_url,
    required_trimmed, split_host_port, validate_public_url,
};
use crate::overrides::{override_keys, selected_overrides};
use crate::resolvers::{STORM_SYSTEM_DNS, soar_resolvers, storm_resolver_lines};
use crate::schema::{bounded_int, normalize_node, parse_duration, validate_node};
use crate::{CompilerError, TransportKind, TransportSpec};

const BUNDLED_STRATEGIES: &str = include_str!("../data/byebyeedpi-strategies.list");
const SITE_YOUTUBE: &str = include_str!("../data/byebyeedpi-sites/youtube.sites");
const SITE_GOOGLEVIDEO: &str = include_str!("../data/byebyeedpi-sites/googlevideo.sites");
const SITE_DISCORD: &str = include_str!("../data/byebyeedpi-sites/discord.sites");
const SITE_SOCIAL: &str = include_str!("../data/byebyeedpi-sites/social.sites");
const SITE_TELEGRAM: &str = include_str!("../data/byebyeedpi-sites/telegram.sites");
const SITE_CLOUDFLARE: &str = include_str!("../data/byebyeedpi-sites/cloudflare.sites");
const SITE_GENERAL: &str = include_str!("../data/byebyeedpi-sites/general.sites");

const BYEDPI_FALLBACK: &str = include_str!("../data/byedpi-fallback.txt");
const DEFAULT_BYEDPI_DOH_RESOLVERS: &[&str] = &[
    "https://9.9.9.9/dns-query",
    "https://1.1.1.1/dns-query",
    "https://8.8.8.8/dns-query",
];
const MAX_OLCRTC_QR_FRAGMENT_SIZE: i64 = 2953;
const QWDTT_WORKERS_PER_CALL: i64 = 9;
const MAX_QWDTT_WORKERS: i64 = 54;
const STORMDNS_BINARY_SHA256: &str = "host";

/// Matches Go `net/url.shouldEscape(c, encodeUserPassword)`.
const GO_USER_PASSWORD_ENCODE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'!')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'\'')
    .add(b'(')
    .add(b')')
    .add(b'*')
    .add(b'/')
    .add(b':')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'@')
    .add(b'[')
    .add(b'\\')
    .add(b']')
    .add(b'^')
    .add(b'`')
    .add(b'{')
    .add(b'|')
    .add(b'}');

fn server_pattern() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[,/@?#\\\s]").expect("valid regex"))
}

fn header_pattern() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$").expect("valid regex"))
}

fn hex_key_64_pattern() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9a-fA-F]{64}$").expect("valid regex"))
}

fn storm_domain_pattern() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^[a-z0-9](?:[a-z0-9-]*[a-z0-9])?(?:\.[a-z0-9](?:[a-z0-9-]*[a-z0-9])?)*$")
            .expect("valid regex")
    })
}

fn parse_transport_kind(raw: &str) -> Option<TransportKind> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "naiveproxy" => Some(TransportKind::Naiveproxy),
        "byedpi" => Some(TransportKind::Byedpi),
        "olcrtc" => Some(TransportKind::Olcrtc),
        "stormdns" => Some(TransportKind::Stormdns),
        "qwdtt" => Some(TransportKind::Qwdtt),
        "soar" => Some(TransportKind::Soar),
        _ => None,
    }
}

/// Process-local deterministic fallback key when no explicit `service_key` is
/// supplied by the host/store, matching Go `processServiceKey`.
fn process_service_key() -> [u8; 32] {
    static KEY: OnceLock<[u8; 32]> = OnceLock::new();
    *KEY.get_or_init(|| {
        // Pure deterministic derivation within the process using std RandomState.
        use std::collections::hash_map::RandomState;
        use std::hash::{BuildHasher, Hasher};

        let mut key = [0u8; 32];
        for chunk in key.as_chunks_mut::<8>().0 {
            let state = RandomState::new();
            let mut hasher = state.build_hasher();
            hasher.write_u64(0x666c_636c_6173_686d);
            chunk.copy_from_slice(&hasher.finish().to_le_bytes());
        }
        key
    })
}

pub(crate) struct ExternalCompileOptions<'a> {
    pub(crate) port_offset: i32,
    pub(crate) service_key: Option<[u8; 32]>,
    pub(crate) remote_lists: &'a BTreeMap<String, String>,
    pub(crate) builtin_strategies: &'a [String],
}

impl<'a> ExternalCompileOptions<'a> {
    fn service_credentials(&self, node_id: &str) -> (String, String) {
        let key = self
            .service_key
            .filter(|k| *k != [0u8; 32])
            .unwrap_or_else(process_service_key);
        let derive = |role: &str| {
            let msg = format!("flclashm/node-auth/v1/{role}/{node_id}");
            hmac_sha256_hex(&key, msg.as_bytes())
        };
        (derive("user"), derive("password"))
    }

    fn effective_builtin_strategies(&self) -> Vec<String> {
        if !self.builtin_strategies.is_empty() {
            return self.builtin_strategies.to_vec();
        }
        BUNDLED_STRATEGIES
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(str::to_owned)
            .collect()
    }
}

/// Collects direct public HTTPS DoH resolvers configured by the profile or
/// explicit user DNS overrides (ignoring legacy `default_patch.json` defaults).
pub(crate) fn effective_user_doh(
    config: &Map<String, Value>,
    metadata: &Map<String, Value>,
    settings: &Map<String, Value>,
) -> Vec<String> {
    let profile_dns = object_cloned(config.get("dns"));
    let mut effective = Map::new();
    if let Some(v) = profile_dns.get("nameserver") {
        effective.insert("nameserver".to_owned(), v.clone());
    }
    if let Some(v) = profile_dns.get("fallback") {
        effective.insert("fallback".to_owned(), v.clone());
    }

    let settings_patch = object_cloned(settings.get("patchClashConfig"));
    let settings_dns = object_cloned(settings_patch.get("dns"));
    let has_shared_keys = override_keys(&settings_patch, "dns")
        .ok()
        .flatten()
        .is_some();
    let meta_overrides = object_cloned(metadata.get("overrides"));
    let has_meta_keys = override_keys(&meta_overrides, "dns")
        .ok()
        .flatten()
        .is_some();
    let custom = text(metadata.get("type")) == "custom";

    if settings.get("overrideDns").and_then(Value::as_bool) == Some(true)
        && !has_shared_keys
        && !has_meta_keys
    {
        if let Some(v) = settings_dns.get("nameserver") {
            effective.insert("nameserver".to_owned(), v.clone());
        } else {
            effective.shift_remove("nameserver");
        }
        if let Some(v) = settings_dns.get("fallback") {
            effective.insert("fallback".to_owned(), v.clone());
        } else {
            effective.shift_remove("fallback");
        }
    } else {
        for source in [&settings_patch, &meta_overrides] {
            if let Ok(Some(fragment)) = selected_overrides(source, "dns", custom) {
                if let Some(v) = fragment.get("nameserver") {
                    effective.insert("nameserver".to_owned(), v.clone());
                }
                if let Some(v) = fragment.get("fallback") {
                    effective.insert("fallback".to_owned(), v.clone());
                }
            }
        }
    }
    extract_profile_doh(&effective)
}

fn extract_profile_doh(dns: &Map<String, Value>) -> Vec<String> {
    if dns.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut add = |raw: Option<&Value>| match raw {
        Some(Value::String(s)) => add_doh_candidate(s, &mut out, &mut seen),
        Some(Value::Array(arr)) => {
            for item in arr {
                if let Some(s) = item.as_str() {
                    add_doh_candidate(s, &mut out, &mut seen);
                }
            }
        }
        _ => {}
    };
    add(dns.get("nameserver"));
    add(dns.get("fallback"));
    out
}

fn add_doh_candidate(value: &str, out: &mut Vec<String>, seen: &mut HashSet<String>) {
    let trimmed = value.trim();
    if trimmed.is_empty()
        || trimmed.contains('#')
        || trimmed.contains([' ', '\t', '\r', '\n'])
        || !trimmed.to_ascii_lowercase().starts_with("https://")
    {
        return;
    }
    if public_list_url(trimmed).is_err() {
        return;
    }
    if let Ok(u) = Url::parse(trimmed) {
        let canonical = u.to_string();
        if seen.insert(canonical.clone()) {
            out.push(canonical);
        }
    }
}

fn dedupe_resolvers(groups: &[&[String]]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for group in groups {
        for value in *group {
            if !value.is_empty() && seen.insert(value.clone()) {
                out.push(value.clone());
            }
        }
    }
    out
}

/// Validates and compiles all external transport nodes in `config`, rewriting
/// each external proxy entry in-place to an authenticated loopback SOCKS5 proxy.
pub(crate) fn compile_external_nodes(
    config: &mut Map<String, Value>,
    patch: &Map<String, Value>,
    profile_doh: &[String],
    opts: &ExternalCompileOptions<'_>,
) -> Result<Vec<TransportSpec>, CompilerError> {
    if opts.port_offset < 0 || opts.port_offset > 28_000 {
        return Err(CompilerError::ValidationFailed(
            "invalid external listener namespace".to_owned(),
        ));
    }

    if object_cloned(config.get("x-flclashm-runtime"))
        .get("engine")
        .and_then(Value::as_str)
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("naiveproxy"))
    {
        return Err(CompilerError::ValidationFailed(
            "legacy top-level naiveproxy runtime selection is unsupported".to_owned(),
        ));
    }
    config.shift_remove("x-flclashm-runtime");

    // Pre-validate remote list URLs before compiling individual nodes.
    validate_remote_list_declarations(config)?;

    let mut reserved: HashSet<u16> = HashSet::new();
    for source in [&*config, patch] {
        for key in [
            "port",
            "socks-port",
            "redir-port",
            "tproxy-port",
            "mixed-port",
        ] {
            if let Some(n) = number_f64(source.get(key))
                && n > 0.0
                && n <= 65535.0
            {
                reserved.insert(n as u16);
            }
        }
    }
    let controller_addr = if let Some(raw) = patch.get("external-controller") {
        text(Some(raw))
    } else {
        text(config.get("external-controller"))
    };
    if let Some(port) = controller_port(controller_addr) {
        reserved.insert(port);
    }

    let slots = proxy_slots(config);
    let builtin_strategies = opts.effective_builtin_strategies();
    let mut nodes = Vec::new();

    for slot in slots {
        let Some(entry_val) = get_proxy_slot(config, &slot) else {
            continue;
        };
        let raw_orig = object_cloned(Some(entry_val));
        let Some(kind) = parse_transport_kind(text(raw_orig.get("type"))) else {
            continue;
        };
        let raw = normalize_node(&raw_orig)?;
        validate_node(&raw, kind.as_str())?;

        let name = text(raw.get("name")).trim().to_owned();
        if name.is_empty() {
            return Err(CompilerError::ValidationFailed(
                "external node name is required".to_owned(),
            ));
        }

        let (base_start, size): (usize, usize) = match kind {
            TransportKind::Naiveproxy => (35_000, 512),
            TransportKind::Byedpi => (35_600, 256),
            TransportKind::Olcrtc => (35_900, 256),
            TransportKind::Stormdns => (36_200, 256),
            TransportKind::Qwdtt => (36_500, 256),
            TransportKind::Soar => (36_800, 256),
        };
        let start = base_start + (opts.port_offset as usize);
        let name_hash = md5_hex(name.as_bytes());
        let seed: usize = name_hash.chars().map(|c| c as usize).sum();
        let mut chosen_port: Option<u16> = None;
        for offset in 0..size {
            let candidate = start + (seed + offset) % size;
            if let Ok(port_u16) = u16::try_from(candidate)
                && port_u16 > 0
                && !reserved.contains(&port_u16)
            {
                chosen_port = Some(port_u16);
                break;
            }
        }
        let port = chosen_port.ok_or_else(|| {
            CompilerError::ValidationFailed("external listener port range exhausted".to_owned())
        })?;
        reserved.insert(port);

        let mut udp = matches!(kind, TransportKind::Byedpi | TransportKind::Qwdtt);
        if let Some(explicit_udp) = raw.get("udp") {
            udp = explicit_udp.as_bool() == Some(true);
        }
        if !matches!(kind, TransportKind::Byedpi | TransportKind::Qwdtt) && udp {
            return Err(CompilerError::ValidationFailed(
                "external transport does not support UDP".to_owned(),
            ));
        }
        let always_on = raw.get("always-on").and_then(Value::as_bool) == Some(true);
        let node_id = format!("{}-{name_hash}", kind.as_str());
        let (username, password) = opts.service_credentials(&node_id);

        let mut node = TransportSpec {
            node_id,
            kind,
            name: name.clone(),
            host: "127.0.0.1".to_owned(),
            port,
            udp,
            always_on,
            files: BTreeMap::new(),
            metadata: BTreeMap::new(),
        };
        node.metadata
            .insert("service-auth-user".to_owned(), username.clone());
        node.metadata
            .insert("service-auth-password".to_owned(), password.clone());

        let build_result = match kind {
            TransportKind::Naiveproxy => build_naive(&raw, &mut node, &username, &password),
            TransportKind::Olcrtc => build_olcrtc(&raw, &mut node, &username, &password),
            TransportKind::Byedpi => build_byedpi(
                &raw,
                &mut node,
                profile_doh,
                &builtin_strategies,
                opts.remote_lists,
            ),
            TransportKind::Stormdns => {
                build_stormdns(&raw, &mut node, &username, &password, opts.remote_lists)
            }
            TransportKind::Qwdtt => build_qwdtt(&raw, &mut node, &username, &password),
            TransportKind::Soar => {
                build_soar(&raw, &mut node, &username, &password, opts.remote_lists)
            }
        };
        if let Err(err) = build_result {
            return Err(CompilerError::ValidationFailed(format!(
                "{} node \"{name}\": {err}",
                kind.as_str()
            )));
        }

        let mut rewritten = Map::new();
        rewritten.insert("name".to_owned(), Value::String(name));
        rewritten.insert("type".to_owned(), Value::String("socks5".to_owned()));
        rewritten.insert("server".to_owned(), Value::String(node.host.clone()));
        rewritten.insert("port".to_owned(), Value::from(port));
        rewritten.insert("username".to_owned(), Value::String(username));
        rewritten.insert("password".to_owned(), Value::String(password));
        rewritten.insert("udp".to_owned(), Value::Bool(udp));
        if udp {
            rewritten.insert("flclashm-udp-token".to_owned(), Value::Bool(true));
        }

        set_proxy_slot(config, &slot, Value::Object(rewritten));
        nodes.push(node);
    }

    Ok(nodes)
}

fn validate_remote_list_declarations(config: &Map<String, Value>) -> Result<(), CompilerError> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();

    for slot in proxy_slots(config) {
        let Some(entry) = get_proxy_slot(config, &slot) else {
            continue;
        };
        let raw_orig = object_cloned(Some(entry));
        let kind = text(raw_orig.get("type")).trim().to_ascii_lowercase();
        if !matches!(kind.as_str(), "byedpi" | "stormdns" | "soar") {
            continue;
        }
        let raw = normalize_node(&raw_orig)?;
        let key = if kind == "byedpi" {
            "strategies"
        } else {
            "resolvers"
        };
        if let Some(v) = raw.get(key)
            && !v.is_array()
        {
            return Err(CompilerError::ValidationFailed(format!(
                "{key} requires a source list"
            )));
        }
        for item in list_cloned(raw.get(key)) {
            let address = text(Some(&item)).trim();
            if address.contains("://") && Url::parse(address).is_ok() {
                public_list_url(address)?;
                let id = format!("{kind}:{address}");
                if seen.insert(id) {
                    let count = counts
                        .entry(if kind == "byedpi" {
                            "byedpi"
                        } else if kind == "stormdns" {
                            "stormdns"
                        } else {
                            "soar"
                        })
                        .or_insert(0);
                    *count += 1;
                    if *count > 32 {
                        return Err(CompilerError::ValidationFailed(
                            "too many external remote lists".to_owned(),
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

fn controller_port(raw: &str) -> Option<u16> {
    let addr = raw.trim();
    if addr.is_empty() {
        return None;
    }
    let (_, port_str) = addr.rsplit_once(':')?;
    let port: u16 = port_str.trim().parse().ok()?;
    (port > 0).then_some(port)
}

fn write_artifact(
    node: &mut TransportSpec,
    filename: &str,
    value: &Value,
) -> Result<(), CompilerError> {
    let encoded =
        serde_json::to_string(value).map_err(|err| CompilerError::InvalidJson(err.to_string()))?;
    let key = format!(
        "built-in-proxies/{}/{}/{filename}",
        node.kind.as_str(),
        node.node_id
    );
    node.files.insert(key, encoded);
    Ok(())
}

fn encode_go_url(scheme: &str, user: &str, password: &str, host: &str, port: u16) -> String {
    let enc_user = utf8_percent_encode(user, GO_USER_PASSWORD_ENCODE_SET).to_string();
    let enc_pass = utf8_percent_encode(password, GO_USER_PASSWORD_ENCODE_SET).to_string();
    let host_port = join_host_port(host, &port.to_string());
    format!("{scheme}://{enc_user}:{enc_pass}@{host_port}")
}

// ============================================================================
// 1. NaiveProxy
// ============================================================================

fn build_naive(
    raw: &Map<String, Value>,
    node: &mut TransportSpec,
    service_user: &str,
    service_password: &str,
) -> Result<(), CompilerError> {
    let mut server = text(raw.get("server")).trim().to_owned();
    if server.is_empty() || server_pattern().is_match(&server) {
        return Err(CompilerError::ValidationFailed(
            "server must be a host name or IP".to_owned(),
        ));
    }
    if server.contains(['[', ']', ':']) {
        let stripped = server.trim_start_matches('[').trim_end_matches(']');
        if stripped.contains('%') {
            return Err(CompilerError::ValidationFailed(
                "invalid server address".to_owned(),
            ));
        }
        let addr: IpAddr = stripped
            .parse()
            .map_err(|_| CompilerError::ValidationFailed("invalid server address".to_owned()))?;
        server = canonical_ip_string(addr);
    }
    let port = bounded_int(raw.get("port"), 0, 1, 65535)? as u16;
    let user = text(raw.get("username"));
    let password = text(raw.get("password"));
    if user.trim().is_empty() || password.trim().is_empty() {
        return Err(CompilerError::ValidationFailed(
            "credentials must be nonempty strings".to_owned(),
        ));
    }
    let transport = match text(raw.get("transport")) {
        "" => "https",
        other => other,
    };

    let proxy_url = encode_go_url(transport, user, password, &server, port);
    let listen_url = encode_go_url(
        "socks",
        service_user,
        service_password,
        &node.host,
        node.port,
    );

    let mut native = Map::new();
    native.insert("listen".to_owned(), Value::String(listen_url));
    native.insert("proxy".to_owned(), Value::String(proxy_url));
    if let Some(ic) = raw.get("insecure-concurrency") {
        native.insert("insecure-concurrency".to_owned(), ic.clone());
    }
    if raw.get("post-quantum").and_then(Value::as_bool) == Some(false) {
        native.insert("no-post-quantum".to_owned(), Value::Bool(true));
    }
    if let Some(headers) = raw.get("headers").and_then(Value::as_object) {
        let mut names: Vec<&String> = headers.keys().collect();
        names.sort();
        let mut lines = Vec::with_capacity(names.len());
        for name in names {
            let Some(val_str) = headers[name].as_str() else {
                return Err(CompilerError::ValidationFailed(
                    "invalid naiveproxy header".to_owned(),
                ));
            };
            if !header_pattern().is_match(name) || has_control_chars(val_str) {
                return Err(CompilerError::ValidationFailed(
                    "invalid naiveproxy header".to_owned(),
                ));
            }
            lines.push(format!("{name}: {val_str}"));
        }
        if !lines.is_empty() {
            native.insert(
                "extra-headers".to_owned(),
                Value::String(lines.join("\r\n")),
            );
        }
    }
    if let Some(rules_val) = raw.get("host-resolver-rules") {
        let rules = text(Some(rules_val)).trim();
        if rules.is_empty() || has_control_chars(rules) {
            return Err(CompilerError::ValidationFailed(
                "host-resolver-rules must be a single line".to_owned(),
            ));
        }
        native.insert(
            "host-resolver-rules".to_owned(),
            Value::String(rules.to_owned()),
        );
    }

    write_artifact(node, "config.json", &Value::Object(native))
}

// ============================================================================
// 2. ByeDPI
// ============================================================================

fn bundled_test_preset(name: &str) -> Option<Vec<String>> {
    let raw = match name {
        "youtube" => SITE_YOUTUBE,
        "googlevideo" => SITE_GOOGLEVIDEO,
        "discord" => SITE_DISCORD,
        "social" => SITE_SOCIAL,
        "telegram" => SITE_TELEGRAM,
        "cloudflare" => SITE_CLOUDFLARE,
        "general" => SITE_GENERAL,
        _ => return None,
    };
    let mut urls = Vec::new();
    let mut seen = HashSet::new();
    for line in raw.lines() {
        let entry = line.trim();
        if entry.is_empty() || entry.starts_with('#') {
            continue;
        }
        let lower = entry.to_ascii_lowercase();
        let address = if !lower.starts_with("https://") && !lower.starts_with("http://") {
            format!("https://{entry}")
        } else {
            entry.to_owned()
        };
        if let Ok(canonical) = validate_public_url(&address)
            && seen.insert(canonical.clone())
        {
            urls.push(canonical);
        }
    }
    (!urls.is_empty()).then_some(urls)
}

fn build_byedpi(
    raw: &Map<String, Value>,
    node: &mut TransportSpec,
    profile_doh: &[String],
    builtin_strategies: &[String],
    remote_lists: &BTreeMap<String, String>,
) -> Result<(), CompilerError> {
    if raw.contains_key("strategy") {
        for key in ["strategies", "test-urls", "sni", "test-dns"] {
            if raw.contains_key(key) {
                return Err(CompilerError::ValidationFailed(
                    "manual strategy cannot be combined with auto-selection options".to_owned(),
                ));
            }
        }
        let strategy = required_trimmed(raw, "strategy")?;
        if strategy.contains("{sni}") {
            return Err(CompilerError::ValidationFailed(
                "manual strategy cannot use {sni}; specify the hostname directly or use strategies"
                    .to_owned(),
            ));
        }
        let _ = cli_arguments(&strategy, "args")?;
        let native = json!({
            "mode": "manual",
            "listenHost": node.host,
            "listenPort": node.port,
            "args": strategy,
        });
        return write_artifact(node, "config.json", &native);
    }

    let sources: Vec<Value> = match raw.get("strategies") {
        None => vec![Value::String("builtin:byebyeedpi".to_owned())],
        Some(Value::Array(arr)) => arr.clone(),
        Some(_) => {
            return Err(CompilerError::ValidationFailed(
                "strategies must be a list".to_owned(),
            ));
        }
    };

    let mut strategies: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut used_builtin = false;

    let mut append_strategy = |value: &str| -> Result<(), CompilerError> {
        let _ = cli_arguments(value, "strategy")?;
        if !seen.contains(value) && strategies.len() < 4096 {
            seen.insert(value.to_owned());
            strategies.push(value.to_owned());
        }
        Ok(())
    };

    for entry in &sources {
        let value = text(Some(entry));
        if value.is_empty() || value != value.trim() {
            return Err(CompilerError::ValidationFailed(
                "strategy source must be a nonempty trimmed string".to_owned(),
            ));
        }
        if value.starts_with("builtin:") {
            if value != "builtin:byebyeedpi" {
                return Err(CompilerError::ValidationFailed(
                    "unknown bundled strategy list".to_owned(),
                ));
            }
            if builtin_strategies.is_empty() {
                return Err(CompilerError::ValidationFailed(
                    "bundled strategy list is unavailable".to_owned(),
                ));
            }
            used_builtin = true;
            for strategy in builtin_strategies {
                append_strategy(strategy)?;
            }
        } else if value.to_ascii_lowercase().starts_with("https://") {
            public_list_url(value)?;
            let list_key = format!("byedpi:{value}");
            let Some(body) = remote_lists
                .get(&list_key)
                .or_else(|| remote_lists.get(value))
            else {
                continue;
            };
            let mut parsed = Vec::new();
            for line in body.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                let _ = cli_arguments(trimmed, "strategy")?;
                parsed.push(trimmed.to_owned());
                if parsed.len() >= 4096 {
                    break;
                }
            }
            for strategy in &parsed {
                append_strategy(strategy)?;
            }
        } else {
            append_strategy(value)?;
        }
    }

    if strategies.is_empty() {
        return Err(CompilerError::ValidationFailed(
            "auto node resolved an empty strategy list".to_owned(),
        ));
    }

    let default_test_urls = json!(["builtin:youtube", "builtin:googlevideo"]);
    let urls = parse_byedpi_test_urls(raw.get("test-urls").unwrap_or(&default_test_urls))?;

    let sni = if raw.contains_key("sni") {
        required_trimmed(raw, "sni")?
    } else {
        "google.com".to_owned()
    };
    if has_control_chars(&sni)
        || sni.chars().any(char::is_whitespace)
        || sni.contains(['/', '@', ':', '\\'])
    {
        return Err(CompilerError::ValidationFailed(
            "byedpi SNI must be a hostname".to_owned(),
        ));
    }

    let resolvers = parse_byedpi_test_dns(raw, profile_doh)?;
    let fallback = if used_builtin {
        BYEDPI_FALLBACK.trim().to_owned()
    } else {
        strategies[0].clone()
    };
    let _ = cli_arguments(&fallback, "fallbackArgs")?;

    let native = json!({
        "mode": "auto",
        "listenHost": node.host,
        "listenPort": node.port,
        "strategies": strategies,
        "strategyTest": {
            "urls": urls,
            "sni": sni,
            "resolver": resolvers[0],
            "resolvers": resolvers,
            "timeout": 5,
            "requests": 1,
            "concurrency": 16,
            "min-success-ratio": 1.0,
        },
        "selection": {
            "concurrency": 4,
            "foreground-timeout": 0,
            "background": true,
        },
        "cache": {
            "ttl": 604800,
            "recheck-after": 86400,
            "failure-threshold": 2,
            "retry-after": 300,
        },
        "fallbackArgs": fallback,
    });
    write_artifact(node, "config.json", &native)
}

fn parse_byedpi_test_urls(value: &Value) -> Result<Vec<String>, CompilerError> {
    let Some(values) = value.as_array() else {
        return Err(CompilerError::ValidationFailed(
            "test-urls must be a list".to_owned(),
        ));
    };
    if values.is_empty() {
        return Err(CompilerError::ValidationFailed(
            "test-urls must not be empty".to_owned(),
        ));
    }
    if values.len() > 32 {
        return Err(CompilerError::ValidationFailed(
            "test-urls must have at most 32 entries".to_owned(),
        ));
    }
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    let mut append_url = |address: String| -> Result<(), CompilerError> {
        if !seen.contains(&address) {
            if result.len() >= 256 {
                return Err(CompilerError::ValidationFailed(
                    "test-urls expands to at most 256 URLs".to_owned(),
                ));
            }
            seen.insert(address.clone());
            result.push(address);
        }
        Ok(())
    };
    for entry in values {
        let raw = text(Some(entry)).trim();
        if raw.is_empty() {
            return Err(CompilerError::ValidationFailed(
                "test-urls entry must be a nonempty string".to_owned(),
            ));
        }
        if let Some(preset_name) = raw.strip_prefix("builtin:") {
            let Some(preset_urls) = bundled_test_preset(preset_name) else {
                return Err(CompilerError::ValidationFailed(
                    "unknown bundled test-urls preset".to_owned(),
                ));
            };
            for u in preset_urls {
                append_url(u)?;
            }
            continue;
        }
        let canonical = validate_public_url(raw)?;
        append_url(canonical)?;
    }
    if result.is_empty() {
        return Err(CompilerError::ValidationFailed(
            "test-urls must not be empty".to_owned(),
        ));
    }
    Ok(result)
}

fn parse_byedpi_test_dns(
    raw: &Map<String, Value>,
    profile_doh: &[String],
) -> Result<Vec<String>, CompilerError> {
    let defaults: Vec<String> = DEFAULT_BYEDPI_DOH_RESOLVERS
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    let Some(val) = raw.get("test-dns") else {
        return Ok(dedupe_resolvers(&[profile_doh, &defaults]));
    };
    match val {
        Value::String(s) => {
            if s.is_empty() || s != s.trim() {
                return Err(CompilerError::ValidationFailed(
                    "test-dns must be a nonempty trimmed string".to_owned(),
                ));
            }
            if s.eq_ignore_ascii_case("system") {
                return Ok(vec!["system".to_owned()]);
            }
            if s.eq_ignore_ascii_case("auto") {
                return Ok(dedupe_resolvers(&[profile_doh, &defaults]));
            }
            public_list_url(s)?;
            let u =
                Url::parse(s).map_err(|err| CompilerError::ValidationFailed(err.to_string()))?;
            let custom = vec![u.to_string()];
            Ok(dedupe_resolvers(&[&custom, &defaults]))
        }
        Value::Array(arr) => {
            if arr.is_empty() || arr.len() > 16 {
                return Err(CompilerError::ValidationFailed(
                    "test-dns list must have between 1 and 16 DoH URLs".to_owned(),
                ));
            }
            let mut custom = Vec::with_capacity(arr.len());
            for item in arr {
                let s = text(Some(item));
                if s.is_empty() || s != s.trim() {
                    return Err(CompilerError::ValidationFailed(
                        "test-dns entry must be a nonempty trimmed DoH URL".to_owned(),
                    ));
                }
                public_list_url(s)?;
                let u = Url::parse(s)
                    .map_err(|err| CompilerError::ValidationFailed(err.to_string()))?;
                custom.push(u.to_string());
            }
            Ok(dedupe_resolvers(&[&custom, &defaults]))
        }
        _ => Err(CompilerError::ValidationFailed(
            "test-dns must be a string or list of DoH URLs".to_owned(),
        )),
    }
}

// ============================================================================
// 3. OlcRTC
// ============================================================================

fn default_olcrtc_transport(provider: &str) -> &'static str {
    match provider {
        "mtslink" | "dion" | "vkcalls" => "vp8channel",
        _ => "datachannel",
    }
}

fn build_olcrtc(
    raw: &Map<String, Value>,
    node: &mut TransportSpec,
    service_user: &str,
    service_password: &str,
) -> Result<(), CompilerError> {
    let provider = required_trimmed(raw, "provider")?;
    let room = required_trimmed(raw, "room")?;

    let has_provider_token = raw.contains_key("provider-token");
    if provider == "vkcalls" && has_provider_token {
        return Err(CompilerError::ValidationFailed(
            "olcrtc vkcalls does not accept provider-token".to_owned(),
        ));
    }
    let provider_token = if provider == "max" || has_provider_token {
        Some(required_trimmed(raw, "provider-token")?)
    } else {
        None
    };

    let room_channel = if raw.contains_key("room-channel") {
        Some(required_trimmed(raw, "room-channel")?)
    } else {
        None
    };

    let transport = match text(raw.get("transport")) {
        "" => default_olcrtc_transport(&provider).to_owned(),
        other => other.to_owned(),
    };

    match provider.as_str() {
        "salutejazz" | "max" | "ktalk" => {
            if transport != "datachannel" {
                return Err(CompilerError::ValidationFailed(
                    "selected olcrtc provider requires datachannel".to_owned(),
                ));
            }
        }
        "vkcalls" => {
            if transport != "vp8channel" && transport != "videochannel" {
                return Err(CompilerError::ValidationFailed(
                    "olcrtc vkcalls requires vp8channel or videochannel".to_owned(),
                ));
            }
        }
        "mtslink" | "dion" if transport != "vp8channel" => {
            return Err(CompilerError::ValidationFailed(
                "selected olcrtc provider requires vp8channel".to_owned(),
            ));
        }
        _ => {}
    }

    let key = required_trimmed(raw, "encryption-key").map_err(|_| {
        CompilerError::ValidationFailed(
            "encryption-key requires 64 hexadecimal characters".to_owned(),
        )
    })?;
    if !hex_key_64_pattern().is_match(&key) {
        return Err(CompilerError::ValidationFailed(
            "encryption-key requires 64 hexadecimal characters".to_owned(),
        ));
    }

    let dns = parse_bootstrap_dns(raw)?;
    let options = object_cloned(raw.get("transport-options"));

    if transport == "datachannel" {
        if raw.contains_key("transport-options") {
            return Err(CompilerError::ValidationFailed(
                "datachannel does not accept transport-options".to_owned(),
            ));
        }
    } else {
        let allowed: &[&str] = match transport.as_str() {
            "vp8channel" => &["fps", "batch-size"],
            "seichannel" => &["fps", "batch-size", "fragment-size", "ack-timeout"],
            "videochannel" => &[
                "codec",
                "width",
                "height",
                "fps",
                "fragment-size",
                "qr-recovery",
                "tile-module",
                "tile-rs",
            ],
            _ => &[],
        };
        for key in options.keys() {
            if !allowed.contains(&key.as_str()) {
                return Err(CompilerError::ValidationFailed(
                    "option is incompatible with the selected olcrtc transport".to_owned(),
                ));
            }
        }
    }

    if transport == "videochannel" {
        let codec = match text(options.get("codec")) {
            "" => "qrcode",
            other => other,
        };
        if codec == "tile" {
            if options.contains_key("fragment-size") || options.contains_key("qr-recovery") {
                return Err(CompilerError::ValidationFailed(
                    "tile codec does not accept QR options".to_owned(),
                ));
            }
            for dim in ["width", "height"] {
                if let Some(n) = number_f64(options.get(dim))
                    && (n - 1080.0).abs() > f64::EPSILON
                {
                    return Err(CompilerError::ValidationFailed(
                        "tile codec requires 1080 by 1080".to_owned(),
                    ));
                }
            }
        } else {
            if options.contains_key("tile-module") || options.contains_key("tile-rs") {
                return Err(CompilerError::ValidationFailed(
                    "QR codec does not accept tile options".to_owned(),
                ));
            }
            if let Some(n) = number_f64(options.get("fragment-size"))
                && (n < 1.0 || n > MAX_OLCRTC_QR_FRAGMENT_SIZE as f64)
            {
                return Err(CompilerError::ValidationFailed(
                    "QR fragment size is outside supported range".to_owned(),
                ));
            }
        }
    }
    if transport == "seichannel"
        && let Some(n) = number_f64(options.get("fragment-size"))
        && (n < 1.0 || n > 60000.0)
    {
        return Err(CompilerError::ValidationFailed(
            "SEI fragment size is outside supported range".to_owned(),
        ));
    }

    let mut auth = Map::new();
    auth.insert("provider".to_owned(), Value::String(provider.clone()));
    if let Some(token) = provider_token {
        auth.insert("token".to_owned(), Value::String(token));
    }

    let mut room_obj = Map::new();
    room_obj.insert("id".to_owned(), Value::String(room));
    if let Some(channel) = room_channel {
        room_obj.insert("channel".to_owned(), Value::String(channel));
    }

    let effective_dns = if dns == "system" {
        node.metadata
            .insert("depends-on-system-dns".to_owned(), "true".to_owned());
        "@flclashm-system-dns@".to_owned()
    } else {
        dns
    };

    node.metadata
        .insert("display-provider".to_owned(), provider);
    node.metadata
        .insert("display-transport".to_owned(), transport.clone());

    let mut native = Map::new();
    native.insert("mode".to_owned(), Value::String("cnc".to_owned()));
    native.insert("auth".to_owned(), Value::Object(auth));
    native.insert("room".to_owned(), Value::Object(room_obj));
    native.insert("crypto".to_owned(), json!({ "key": key }));
    native.insert(
        "net".to_owned(),
        json!({ "transport": transport, "dns": effective_dns }),
    );
    native.insert(
        "socks".to_owned(),
        json!({
            "host": "127.0.0.1",
            "port": node.port,
            "user": service_user,
            "pass": service_password,
        }),
    );

    let section = match transport.as_str() {
        "videochannel" => Some("video"),
        "vp8channel" => Some("vp8"),
        "seichannel" => Some("sei"),
        _ => None,
    };
    if let Some(sec) = section {
        let mut native_opts = Map::new();
        for (k, v) in &options {
            let target = match (sec, k.as_str()) {
                ("video", "fragment-size") => "qr_size",
                ("video", "qr-recovery") => "qr_recovery",
                ("video", "tile-module") => "tile_module",
                ("video", "tile-rs") => "tile_rs",
                (_, "batch-size") => "batch_size",
                (_, "fragment-size") => "fragment_size",
                (_, other) => other,
            };
            native_opts.insert(target.to_owned(), v.clone());
        }
        if sec == "sei" {
            let dur = parse_duration(
                options.get("ack-timeout"),
                Duration::from_secs(2),
                Duration::from_secs(24 * 3600),
                false,
            )?;
            native_opts.shift_remove("ack-timeout");
            native_opts.insert(
                "ack_timeout_ms".to_owned(),
                Value::from(dur.as_millis() as u64),
            );
        }
        native.insert(sec.to_owned(), Value::Object(native_opts));
    }

    write_artifact(node, "config.yaml", &Value::Object(native))
}

// ============================================================================
// 4. StormDNS
// ============================================================================

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StormFingerprint<'a> {
    runtime: &'a str,
    domains: &'a [String],
    resolvers: &'a [String],
    encryption: u8,
    key_digest: String,
}

fn build_stormdns(
    raw: &Map<String, Value>,
    node: &mut TransportSpec,
    service_user: &str,
    service_password: &str,
    remote_lists: &BTreeMap<String, String>,
) -> Result<(), CompilerError> {
    let mut domains = Vec::new();
    let mut seen = HashSet::new();
    for v in list_cloned(raw.get("domains")) {
        let s = text(Some(&v))
            .trim()
            .to_ascii_lowercase()
            .trim_end_matches('.')
            .to_owned();
        if !storm_domain_pattern().is_match(&s) {
            return Err(CompilerError::ValidationFailed(
                "invalid StormDNS domain".to_owned(),
            ));
        }
        if seen.insert(s.clone()) {
            domains.push(s);
        }
    }
    if domains.is_empty() {
        return Err(CompilerError::ValidationFailed(
            "StormDNS domains are required".to_owned(),
        ));
    }
    domains.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));

    let encryption = text(raw.get("encryption")).trim();
    let code: u8 = match encryption {
        "none" => 0,
        "xor" => 1,
        "chacha20" => 2,
        "aes-128-gcm" => 3,
        "aes-192-gcm" => 4,
        "aes-256-gcm" => 5,
        _ => {
            return Err(CompilerError::ValidationFailed(
                "invalid StormDNS encryption".to_owned(),
            ));
        }
    };

    let key = required_trimmed(raw, "encryption-key").map_err(|_| {
        CompilerError::ValidationFailed(
            "StormDNS encryption-key must be a nonempty trimmed string".to_owned(),
        )
    })?;

    let preset = match text(raw.get("preset")) {
        "" => "messenger",
        other => other,
    };
    let dup: [u8; 4] = match preset {
        "messenger" => [1, 7, 3, 8],
        "balanced" => [2, 5, 3, 6],
        "bulk" => [3, 3, 4, 4],
        _ => {
            return Err(CompilerError::ValidationFailed(
                "invalid StormDNS preset".to_owned(),
            ));
        }
    };

    let lines = storm_resolver_lines(raw.get("resolvers"), remote_lists)?;
    let fp_data = StormFingerprint {
        runtime: STORMDNS_BINARY_SHA256,
        domains: &domains,
        resolvers: &lines,
        encryption: code,
        key_digest: sha256_hex(key.as_bytes()),
    };
    let canonical = serde_json::to_string(&fp_data)
        .map_err(|err| CompilerError::InvalidJson(err.to_string()))?;
    let fingerprint = sha256_hex(canonical.as_bytes())[..16].to_owned();

    node.metadata
        .insert("cache-fingerprint".to_owned(), fingerprint.clone());
    node.metadata.insert(
        "stormdns-binary-sha256".to_owned(),
        STORMDNS_BINARY_SHA256.to_owned(),
    );
    let depends_sys_dns = lines.iter().any(|l| l == STORM_SYSTEM_DNS);
    node.metadata.insert(
        "depends-on-system-dns".to_owned(),
        depends_sys_dns.to_string(),
    );

    let resolvers_key = format!(
        "built-in-proxies/stormdns/{}/client_resolvers.template",
        node.node_id
    );
    node.files
        .insert(resolvers_key, format!("{}\n", lines.join("\n")));

    let mode = match text(raw.get("startup-mode")) {
        "" => "cached",
        other => other,
    };
    if !matches!(mode, "scan" | "cached" | "verified") {
        return Err(CompilerError::ValidationFailed(
            "invalid noninteractive startup mode".to_owned(),
        ));
    }

    let compression = if preset == "bulk" { 1 } else { 2 };
    let native_mode = if mode == "scan" { "resolvers" } else { "logs" };
    let domains_toml = format!(
        "[{}]",
        domains
            .iter()
            .map(|d| toml_string(d))
            .collect::<Vec<_>>()
            .join(", ")
    );

    let toml_lines = vec![
        "# Generated by FlClashM. Do not edit: the profile is the source of truth.".to_owned(),
        r#"PROTOCOL_TYPE = "SOCKS5""#.to_owned(),
        r#"LISTEN_IP = "127.0.0.1""#.to_owned(),
        format!("LISTEN_PORT = {}", node.port),
        "SOCKS5_AUTH = true".to_owned(),
        format!("DOMAINS = {domains_toml}"),
        format!("SOCKS5_USER = {}", toml_string(service_user)),
        format!("SOCKS5_PASS = {}", toml_string(service_password)),
        format!("DATA_ENCRYPTION_METHOD = {code}"),
        format!("ENCRYPTION_KEY = {}", toml_string(&key)),
        "LOCAL_DNS_ENABLED = false".to_owned(),
        "RESOLVER_BALANCING_STRATEGY = 3".to_owned(),
        "RECHECK_INACTIVE_SERVERS_ENABLED = true".to_owned(),
        "AUTO_DISABLE_TIMEOUT_SERVERS = true".to_owned(),
        format!("UPLOAD_PACKET_DUPLICATION_COUNT = {}", dup[0]),
        format!("DOWNLOAD_PACKET_DUPLICATION_COUNT = {}", dup[1]),
        format!("UPLOAD_SETUP_PACKET_DUPLICATION_COUNT = {}", dup[2]),
        format!("DOWNLOAD_SETUP_PACKET_DUPLICATION_COUNT = {}", dup[3]),
        format!("UPLOAD_COMPRESSION_TYPE = {compression}"),
        format!("DOWNLOAD_COMPRESSION_TYPE = {compression}"),
        "LOG_TO_FILE = true".to_owned(),
        format!(
            "LOG_DIR = {}",
            toml_string(&format!("cache/{fingerprint}/logs"))
        ),
        format!("STARTUP_MODE = {}", toml_string(native_mode)),
        format!("LOG_BASED_MTU_VERIFY = {}", mode == "verified"),
        "LOG_SCAN_MAX_DAYS = 30".to_owned(),
    ];

    let config_key = format!(
        "built-in-proxies/stormdns/{}/client_config.toml",
        node.node_id
    );
    node.files
        .insert(config_key, format!("{}\n", toml_lines.join("\n")));
    Ok(())
}

fn toml_string(value: &str) -> String {
    serde_json::to_string(value).expect("string JSON encoding cannot fail")
}

// ============================================================================
// 5. qWDTT
// ============================================================================

fn build_qwdtt(
    raw: &Map<String, Value>,
    node: &mut TransportSpec,
    service_user: &str,
    service_password: &str,
) -> Result<(), CompilerError> {
    let mut server = text(raw.get("server")).trim().to_owned();
    if server.is_empty()
        || server_pattern().is_match(&server)
        || server.contains(';')
        || has_control_chars(&server)
    {
        return Err(CompilerError::ValidationFailed(
            "server must be a host name or IP".to_owned(),
        ));
    }
    if server.contains(['[', ']', ':']) {
        let stripped = server.trim_start_matches('[').trim_end_matches(']');
        if stripped.contains('%') {
            return Err(CompilerError::ValidationFailed(
                "invalid server address".to_owned(),
            ));
        }
        let addr: IpAddr = stripped
            .parse()
            .map_err(|_| CompilerError::ValidationFailed("invalid server address".to_owned()))?;
        server = canonical_ip_string(addr);
    }

    let port = bounded_int(raw.get("port"), 0, 1, 65535)? as u16;
    let password = text(raw.get("password"));
    if password.trim().is_empty()
        || has_control_chars(password)
        || password.contains('|')
        || password != password.trim()
    {
        return Err(CompilerError::ValidationFailed(
            "password must be a nonempty single-line string without | or edge spaces".to_owned(),
        ));
    }

    let workers = qwdtt_workers(raw.get("workers"))?;

    let tunnel = match text(raw.get("tunnel")).trim().to_ascii_lowercase().as_str() {
        "" => "wireguard".to_owned(),
        other => other.to_owned(),
    };
    if !matches!(tunnel.as_str(), "wireguard" | "wireguard-direct" | "raw-ip") {
        return Err(CompilerError::ValidationFailed(
            "tunnel must be wireguard, wireguard-direct or raw-ip".to_owned(),
        ));
    }

    let obfs = match text(raw.get("obfs")).trim().to_ascii_lowercase().as_str() {
        "" => "audio".to_owned(),
        other => other.to_owned(),
    };
    if !matches!(obfs.as_str(), "audio" | "video" | "unified") {
        return Err(CompilerError::ValidationFailed(
            "obfs must be audio, video or unified".to_owned(),
        ));
    }

    let udp = raw.get("udp").is_none_or(|v| v.as_bool() == Some(true));

    let transport = match text(raw.get("turn-transport"))
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "" => "udp".to_owned(),
        other => other.to_owned(),
    };
    if !matches!(transport.as_str(), "udp" | "tcp") {
        return Err(CompilerError::ValidationFailed(
            "turn-transport must be udp or tcp".to_owned(),
        ));
    }

    let mut turn_servers: Vec<String> = Vec::new();
    if let Some(val) = raw.get("turn-servers") {
        let Some(entries) = val.as_array() else {
            return Err(CompilerError::ValidationFailed(
                "turn-servers must be a nonempty list of at most 64 addresses".to_owned(),
            ));
        };
        if entries.is_empty() || entries.len() > 64 {
            return Err(CompilerError::ValidationFailed(
                "turn-servers must be a nonempty list of at most 64 addresses".to_owned(),
            ));
        }
        for entry in entries {
            let address = text(Some(entry)).trim();
            let (host, entry_port) = qwdtt_turn_address(address)?;
            if !entry_port.is_empty() {
                turn_servers.push(join_host_port(&host, &entry_port));
            } else if host.contains(':') {
                turn_servers.push(format!("[{host}]"));
            } else {
                turn_servers.push(host);
            }
        }
    }

    let turn_port = bounded_int(raw.get("turn-port"), 0, 1, 65535)? as u16;
    let dns = parse_bootstrap_dns(raw)?;

    let mut native = Map::new();
    native.insert("mode".to_owned(), Value::String("socks".to_owned()));
    native.insert(
        "peer".to_owned(),
        Value::String(join_host_port(&server, &port.to_string())),
    );
    native.insert("password".to_owned(), Value::String(password.to_owned()));
    native.insert("vk-auth".to_owned(), Value::String("teams".to_owned()));
    native.insert("workers".to_owned(), Value::from(workers));
    native.insert("tunnel".to_owned(), Value::String(tunnel.clone()));
    native.insert("obfs".to_owned(), Value::String(obfs));
    native.insert("udp".to_owned(), Value::Bool(udp));
    native.insert(
        "turn-transport".to_owned(),
        Value::String(transport.clone()),
    );
    native.insert("dns-server".to_owned(), Value::String("system".to_owned()));
    native.insert(
        "socks".to_owned(),
        json!({
            "listen": join_host_port(&node.host, &node.port.to_string()),
            "username": service_user,
            "password": service_password,
            "auth": true,
            "udp": udp,
            "udp-token": udp,
        }),
    );
    native.insert("device-id".to_owned(), Value::String(node.node_id.clone()));
    native.insert(
        "captcha-mode".to_owned(),
        Value::String("native".to_owned()),
    );

    if !turn_servers.is_empty() {
        native.insert(
            "turn-servers".to_owned(),
            Value::Array(turn_servers.into_iter().map(Value::String).collect()),
        );
    }
    if turn_port > 0 {
        native.insert("turn-port".to_owned(), Value::from(turn_port));
    }

    node.metadata.insert("display-mode".to_owned(), tunnel);
    node.metadata
        .insert("display-transport".to_owned(), transport);
    if dns == "system" {
        native.insert("go-dns".to_owned(), Value::String("operator".to_owned()));
        node.metadata
            .insert("depends-on-system-dns".to_owned(), "true".to_owned());
    } else {
        native.insert("go-dns".to_owned(), Value::String(format!("custom:{dns}")));
    }

    write_artifact(node, "config.json", &Value::Object(native))
}

fn qwdtt_workers(value: Option<&Value>) -> Result<i64, CompilerError> {
    let workers = bounded_int(value, QWDTT_WORKERS_PER_CALL, 1, MAX_QWDTT_WORKERS)?;
    if workers < QWDTT_WORKERS_PER_CALL || workers % QWDTT_WORKERS_PER_CALL != 0 {
        return Err(CompilerError::ValidationFailed(
            "workers must be a multiple of 9 from 9 to 54 in VK Teams mode".to_owned(),
        ));
    }
    Ok(workers)
}

fn qwdtt_turn_address(value: &str) -> Result<(String, String), CompilerError> {
    if value.is_empty()
        || server_pattern().is_match(value)
        || value.contains(';')
        || has_control_chars(value)
    {
        return Err(CompilerError::ValidationFailed(
            "turn-servers entries must be host or host:port".to_owned(),
        ));
    }
    let (raw_host, port) = match split_host_port(value) {
        Some((h, p)) => (h, p.to_owned()),
        None => {
            let h = if value.starts_with('[') && value.ends_with(']') {
                &value[1..value.len() - 1]
            } else {
                value
            };
            (h, String::new())
        }
    };
    let host = raw_host.trim().to_owned();
    if host.is_empty() || host.contains(['[', ']', '/']) {
        return Err(CompilerError::ValidationFailed(
            "turn-servers entries must be host or host:port".to_owned(),
        ));
    }
    if host.contains(':') && (host.contains('%') || host.parse::<IpAddr>().is_err()) {
        return Err(CompilerError::ValidationFailed(
            "invalid turn server address".to_owned(),
        ));
    }
    if !port.is_empty() {
        let n: u16 = port.parse().map_err(|_| {
            CompilerError::ValidationFailed("turn server port must be within 1..65535".to_owned())
        })?;
        if n == 0 {
            return Err(CompilerError::ValidationFailed(
                "turn server port must be within 1..65535".to_owned(),
            ));
        }
    }
    Ok((host, port))
}

// ============================================================================
// 6. Soar
// ============================================================================

fn build_soar(
    raw: &Map<String, Value>,
    node: &mut TransportSpec,
    service_user: &str,
    service_password: &str,
    remote_lists: &BTreeMap<String, String>,
) -> Result<(), CompilerError> {
    let zone = text(raw.get("zone"))
        .trim()
        .to_ascii_lowercase()
        .trim_end_matches('.')
        .to_owned();
    if !storm_domain_pattern().is_match(&zone) {
        return Err(CompilerError::ValidationFailed(
            "invalid Soar zone".to_owned(),
        ));
    }
    if zone.len() > 45 {
        return Err(CompilerError::ValidationFailed(
            "Soar zone is too long to carry a handshake (max 45 characters)".to_owned(),
        ));
    }

    let pubkey = required_trimmed(raw, "pubkey").map_err(|_| {
        CompilerError::ValidationFailed("Soar pubkey must be a nonempty trimmed string".to_owned())
    })?;
    let decoded_key = BASE64_STANDARD.decode(pubkey.as_bytes()).map_err(|_| {
        CompilerError::ValidationFailed(
            "Soar pubkey must be a base64-encoded 32-byte Ed25519 public key".to_owned(),
        )
    })?;
    if decoded_key.len() != 32 {
        return Err(CompilerError::ValidationFailed(
            "Soar pubkey must be a base64-encoded 32-byte Ed25519 public key".to_owned(),
        ));
    }

    let tcp = match text(raw.get("tcp")).trim().to_ascii_lowercase().as_str() {
        "" => "auto".to_owned(),
        other => other.to_owned(),
    };
    if !matches!(tcp.as_str(), "auto" | "on" | "only" | "off") {
        return Err(CompilerError::ValidationFailed(
            "Soar tcp must be auto, on, only, or off".to_owned(),
        ));
    }

    let plan = soar_resolvers(raw.get("resolvers"), remote_lists)?;

    node.metadata.insert(
        "depends-on-system-dns".to_owned(),
        plan.has_system.to_string(),
    );
    node.metadata
        .insert("soar-discover".to_owned(), plan.discover.to_string());
    node.metadata.insert("display-tcp".to_owned(), tcp.clone());

    let native = json!({
        "zone": zone,
        "pubkey": pubkey,
        "resolvers": plan.direct,
        "candidates": plan.candidates,
        "discover": plan.discover,
        "tcp": tcp,
        "socks": {
            "listen": join_host_port(&node.host, &node.port.to_string()),
            "username": service_user,
            "password": service_password,
        },
    });
    write_artifact(node, "config.template.json", &native)
}

#[cfg(test)]
mod byedpi_tests {
    use super::*;

    #[test]
    fn bundled_strategies_pass_cli_policy() {
        for line in BUNDLED_STRATEGIES.lines().chain([BYEDPI_FALLBACK]) {
            let strategy = line.trim().replace("{sni}", "example.com");
            if strategy.is_empty() || strategy.starts_with('#') {
                continue;
            }
            for context in ["args", "strategy", "fallbackArgs"] {
                let args = cli_arguments(&strategy, context).unwrap();
                // The host runtime test launches these presets with strings.Fields.
                assert!(args.iter().eq(strategy.split_whitespace()));
            }
        }
    }

    #[test]
    fn control_options_are_rejected() {
        for arg in [
            "--tcp-timeout 1:2",
            "-T1",
            "--tls-timeout 1:2:3",
            "-W1",
            "--await-int 10",
            "-z10",
            "--rst",
            "-0",
            "--timeout 1",
        ] {
            for context in ["args", "strategy", "fallbackArgs"] {
                assert!(cli_arguments(arg, context).is_err(), "{arg} in {context}");
            }
        }
    }
}
