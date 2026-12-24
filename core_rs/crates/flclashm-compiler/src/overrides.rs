//! Per-key overrides for `dns`, `ntp`, `sniffer`, and `tun` sections.

use serde_json::{Map, Value, json};

use crate::CompilerError;
use crate::defaults::{list_cloned, merge_patch, object_cloned, split_values, text};

fn override_paths(section: &str) -> &'static [&'static str] {
    match section {
        "dns" => &[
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
        ],
        "ntp" => &[
            "enable",
            "server",
            "port",
            "interval",
            "dialer-proxy",
            "write-to-system",
        ],
        "sniffer" => &[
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
        ],
        "tun" => &[
            "mtu",
            "congestion-controller",
            "strict-route",
            "route-address",
            "route-exclude-address",
            "dns-hijack",
            "udp-timeout",
            "disable-icmp-forwarding",
            "gso",
        ],
        _ => &[],
    }
}

fn override_defaults(section: &str) -> Map<String, Value> {
    let val = match section {
        "dns" => json!({
            "enable": false,
            "listen": "",
            "listen-routing-mark": 0,
            "prefer-h3": false,
            "use-hosts": true,
            "use-system-hosts": true,
            "respect-rules": false,
            "ipv6": false,
            "ipv6-timeout": 100,
            "cache-algorithm": "lru",
            "cache-max-size": 4096,
            "default-nameserver": ["8.8.8.8", "1.1.1.1"],
            "enhanced-mode": "redir-host",
            "fake-ip-range": "198.18.0.1/16",
            "fake-ip-range6": "",
            "fake-ip-filter": ["dns.msftnsci.com", "www.msftnsci.com", "www.msftconnecttest.com"],
            "fake-ip-filter-mode": "blacklist",
            "fake-ip-ttl": 1,
            "nameserver-policy": {},
            "nameserver": ["https://dns.google/dns-query", "https://cloudflare-dns.com/dns-query"],
            "fallback": [],
            "fallback-lazy-query": false,
            "proxy-server-nameserver": [],
            "proxy-server-nameserver-policy": {},
            "direct-nameserver": [],
            "direct-nameserver-follow-policy": false,
            "fallback-filter": {
                "geoip": true,
                "geoip-code": "",
                "geosite": [],
                "ipcidr": [],
                "domain": []
            }
        }),
        "ntp" => json!({
            "enable": false,
            "server": "time.apple.com",
            "port": 123,
            "interval": 30,
            "dialer-proxy": "",
            "write-to-system": false
        }),
        "sniffer" => json!({
            "enable": false,
            "override-destination": true,
            "force-dns-mapping": true,
            "parse-pure-ip": true,
            "force-domain": [],
            "skip-domain": [],
            "skip-src-address": [],
            "skip-dst-address": [],
            "sniff": {
                "HTTP": { "ports": [] },
                "TLS": { "ports": [] },
                "QUIC": { "ports": [] }
            }
        }),
        _ => json!({}),
    };
    val.as_object().cloned().unwrap_or_default()
}

pub(crate) fn override_keys(
    source: &Map<String, Value>,
    section: &str,
) -> Result<Option<Vec<String>>, CompilerError> {
    let Some(value) = source.get(&format!("{section}-override-keys")) else {
        return Ok(None);
    };
    let Some(rows) = value.as_array() else {
        return Err(CompilerError::ValidationFailed(format!(
            "{section} override keys must be an array"
        )));
    };
    let allowed = override_paths(section);
    let mut keys = Vec::with_capacity(rows.len());
    for entry in rows {
        let Some(path) = entry.as_str() else {
            return Err(CompilerError::ValidationFailed(format!(
                "unsupported {section} override key"
            )));
        };
        if !allowed.contains(&path) {
            return Err(CompilerError::ValidationFailed(format!(
                "unsupported {section} override key"
            )));
        }
        keys.push(path.to_owned());
    }
    Ok(Some(keys))
}

pub(crate) fn selected_overrides(
    source: &Map<String, Value>,
    section: &str,
    custom: bool,
) -> Result<Option<Map<String, Value>>, CompilerError> {
    let Some(keys) = override_keys(source, section)? else {
        return Ok(None);
    };
    let mut values = override_defaults(section);
    let storage = if section == "tun" && source.get("tun-override").is_some_and(|v| !v.is_null()) {
        "tun-override"
    } else {
        section
    };
    let storage_obj = object_cloned(source.get(storage));
    merge_patch(&mut values, &storage_obj, "");

    if section == "sniffer"
        && let Some(supplied) = storage_obj.get("sniff").and_then(Value::as_object)
    {
        let mut sniff = object_cloned(values.get("sniff"));
        for (k, v) in supplied {
            sniff.insert(k.to_ascii_uppercase(), v.clone());
        }
        values.insert("sniff".to_owned(), Value::Object(sniff));
    }

    let mut out = Map::new();
    for path in &keys {
        let (parent, field) = match path.split_once('.') {
            Some((p, f)) => (p, Some(f)),
            None => (path.as_str(), None),
        };
        let value = match field {
            Some(f) => values
                .get(parent)
                .and_then(Value::as_object)
                .and_then(|child| child.get(f)),
            None => values.get(parent),
        };
        let Some(value) = value else {
            continue;
        };
        if value.is_null() {
            continue;
        }
        let empty = match value {
            Value::String(s) => s.is_empty(),
            Value::Array(a) => a.is_empty(),
            Value::Object(m) => m.is_empty(),
            _ => false,
        };
        if empty && (section != "dns" || custom || path == "nameserver") {
            continue;
        }
        if let Some(f) = field {
            let mut child = object_cloned(out.get(parent));
            child.insert(f.to_owned(), value.clone());
            out.insert(parent.to_owned(), Value::Object(child));
        } else {
            out.insert(parent.to_owned(), value.clone());
        }
    }

    for key in ["nameserver-policy", "proxy-server-nameserver-policy"] {
        if let Some(policy) = out.get_mut(key).and_then(Value::as_object_mut) {
            for val in policy.values_mut() {
                if let Some(s) = val.as_str() {
                    *val = split_values(s);
                }
            }
        }
    }

    Ok(Some(out))
}

pub(crate) fn merge_section(
    raw: &Map<String, Value>,
    patch: &Map<String, Value>,
    section: &str,
) -> Map<String, Value> {
    let mut result = raw.clone();
    for (key, value) in patch {
        if section == "dns" && key == "fallback-filter" {
            let mut nested = object_cloned(result.get(key));
            for (k, v) in object_cloned(Some(value)) {
                nested.insert(k, v);
            }
            result.insert(key.clone(), Value::Object(nested));
        } else if section == "sniffer" && key == "sniff" {
            let mut sniff = object_cloned(result.get(key));
            if sniff.is_empty() {
                for name in list_cloned(raw.get("sniffing")) {
                    let mut def = Map::new();
                    if let Some(wl) = raw.get("port-whitelist")
                        && !wl.is_null()
                    {
                        def.insert("ports".to_owned(), wl.clone());
                    }
                    sniff.insert(text(Some(&name)).to_ascii_uppercase(), Value::Object(def));
                }
            }
            for (name, entry) in object_cloned(Some(value)) {
                let to_remove: Vec<String> = sniff
                    .keys()
                    .filter(|old| old.eq_ignore_ascii_case(&name))
                    .cloned()
                    .collect();
                for old in to_remove {
                    sniff.shift_remove(&old);
                }
                sniff.insert(name.to_ascii_uppercase(), entry);
            }
            result.insert(key.clone(), Value::Object(sniff));
        } else {
            result.insert(key.clone(), value.clone());
        }
    }
    result
}

pub(crate) fn apply_key_overrides(
    config: &mut Map<String, Value>,
    settings: &Map<String, Value>,
    metadata: &Map<String, Value>,
    platform: &str,
) -> Result<bool, CompilerError> {
    let patch = object_cloned(settings.get("patchClashConfig"));
    let local = object_cloned(metadata.get("overrides"));
    let custom = text(metadata.get("type")) == "custom";
    let mut policy_changed = false;

    for source in [&patch, &local] {
        for section in ["dns", "ntp", "sniffer"] {
            let Some(fragment) = selected_overrides(source, section, custom)? else {
                continue;
            };
            if fragment
                .get("nameserver-policy")
                .is_some_and(|v| !v.is_null())
            {
                policy_changed = true;
            }
            let current = object_cloned(config.get(section));
            let merged = merge_section(&current, &fragment, section);
            config.insert(section.to_owned(), Value::Object(merged));
        }
    }

    if platform == "android"
        && let Some(ntp) = config.get_mut("ntp").and_then(Value::as_object_mut)
    {
        ntp.insert("write-to-system".to_owned(), Value::Bool(false));
    }

    Ok(policy_changed)
}
