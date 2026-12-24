//! IP quality lookup and 72-hour bounded cache (`ip-quality.json`).
//!
//! Direct port of Go `core/backend/service/ip_quality.go`.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use flclashm_api::IpQualityResponse;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::http::{Clock, HttpClient, HttpRequest};
use crate::store::{atomic_write_private, lock_unpoisoned, read_bounded_optional};

/// Cache TTL for IP quality lookups (72 hours).
pub const IP_QUALITY_MAX_AGE_SECS: i64 = 72 * 3600;

/// Maximum cached IP records retained on disk.
const MAX_CACHED_RECORDS: usize = 128;

/// Maximum `ip-quality.json` file size (1 MiB).
const MAX_CACHE_FILE_BYTES: usize = 1 << 20;

/// Maximum response body size from ipinfo.io (64 KiB).
const MAX_IPINFO_BODY_BYTES: usize = 64 << 10;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct QualityCacheRecord {
    quality: Map<String, Value>,
    checked_at: DateTime<Utc>,
}

/// Manages cached IP quality lookups via `ipinfo.io`.
pub struct IpQualityCache {
    cache_path: Option<PathBuf>,
    client: Arc<dyn HttpClient>,
    clock: Arc<dyn Clock>,
    mu: Mutex<BTreeMap<String, QualityCacheRecord>>,
}

impl IpQualityCache {
    pub fn new(
        storage_dir: Option<PathBuf>,
        client: Arc<dyn HttpClient>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        let cache_path = storage_dir.map(|d| d.join("ip-quality.json"));
        Self {
            cache_path,
            client,
            clock,
            mu: Mutex::new(BTreeMap::new()),
        }
    }

    /// Clears persisted and in-memory IP quality cache entries.
    pub fn clear(&self) {
        let mut guard = lock_unpoisoned(&self.mu);
        guard.clear();
        if let Some(path) = &self.cache_path {
            let _ = std::fs::remove_file(path);
            let mut tmp = path.as_os_str().to_os_string();
            tmp.push(".tmp");
            let _ = std::fs::remove_file(PathBuf::from(tmp));
        }
    }

    /// Looks up IP quality for a public IP address, using cache unless `refresh` is true.
    pub fn get(&self, raw_ip: &str, refresh: bool) -> Result<IpQualityResponse, String> {
        let addr: IpAddr = raw_ip
            .parse()
            .map_err(|_| "public IP required".to_owned())?;
        if !is_public_global_unicast(addr) {
            return Err("public IP required".to_owned());
        }
        let ip = addr.to_string();

        let mut guard = lock_unpoisoned(&self.mu);
        if let Some(path) = &self.cache_path
            && let Ok(Some(bytes)) = read_bounded_optional(path, MAX_CACHE_FILE_BYTES)
            && let Ok(loaded) =
                serde_json::from_slice::<BTreeMap<String, QualityCacheRecord>>(&bytes)
        {
            *guard = loaded;
        }

        let now = self.clock.now();
        guard.retain(|_, rec| {
            rec.checked_at <= now && (now - rec.checked_at).num_seconds() < IP_QUALITY_MAX_AGE_SECS
        });

        if !refresh && let Some(cached) = guard.get(&ip) {
            return Ok(IpQualityResponse {
                quality: cached.quality.clone(),
                checked_at: cached.checked_at.to_rfc3339(),
            });
        }

        let resp = self
            .client
            .get(&HttpRequest {
                url: format!("https://ipinfo.io/{ip}/json"),
                headers: BTreeMap::new(),
                timeout: Duration::from_secs(8),
                max_body_bytes: MAX_IPINFO_BODY_BYTES,
            })
            .map_err(|err| err.to_string())?;

        if resp.status != 200 {
            return Err("IP quality source unavailable".to_owned());
        }

        let data: Value = serde_json::from_slice(&resp.body)
            .map_err(|err| format!("invalid IP quality response: {err}"))?;
        let Some(data_obj) = data.as_object() else {
            return Err("IP quality source returned invalid payload".to_owned());
        };
        let quality = parse_ip_quality(&ip, data_obj)?;
        let checked_at = self.clock.now();
        let record = QualityCacheRecord {
            quality: quality.clone(),
            checked_at,
        };

        while guard.len() >= MAX_CACHED_RECORDS {
            let oldest = guard
                .iter()
                .min_by_key(|(_, v)| v.checked_at)
                .map(|(k, _)| k.clone());
            if let Some(k) = oldest {
                guard.remove(&k);
            } else {
                break;
            }
        }
        guard.insert(ip, record);

        if let Some(path) = &self.cache_path
            && let Ok(encoded) = serde_json::to_vec(&*guard)
        {
            let _ = atomic_write_private(path, ".ip-quality-", &encoded);
        }

        Ok(IpQualityResponse {
            quality,
            checked_at: checked_at.to_rfc3339(),
        })
    }
}

fn is_public_global_unicast(addr: IpAddr) -> bool {
    match addr {
        IpAddr::V4(v4) => {
            !v4.is_private()
                && !v4.is_loopback()
                && !v4.is_link_local()
                && !v4.is_broadcast()
                && !v4.is_multicast()
                && !v4.is_unspecified()
                && !v4.is_documentation()
                && !(v4.octets()[0] == 100 && (v4.octets()[1] & 0xC0) == 64) // CGNAT 100.64.0.0/10
        }
        IpAddr::V6(v6) => {
            !v6.is_loopback()
                && !v6.is_multicast()
                && !v6.is_unspecified()
                && !v6.is_unique_local()
                && !v6.is_unicast_link_local()
        }
    }
}

fn hosting_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)host|cloud|server|data ?cent|vps|colo|cdn|amazon|aws|azure|microsoft|google|digitalocean|linode|akamai|vultr|hetzner|ovh|contabo|scaleway|selectel|timeweb|leaseweb|oracle|alibaba|tencent|netcup|ionos|hostinger|cloudflare").ok()
    })
    .as_ref()
}

fn mobile_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)mobile|cellular|wireless|\bmts\b|megafon|beeline|tele2|vodafone|t-mobile|telefonica|yota|kyivstar|lifecell|\blte\b|\b[345]g\b").ok()
    })
    .as_ref()
}

fn asn_number_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\d+").ok()).as_ref()
}

fn org_prefix_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^AS\d+\s+").ok()).as_ref()
}

fn parse_ip_quality(ip: &str, data: &Map<String, Value>) -> Result<Map<String, Value>, String> {
    if data.get("ip").and_then(Value::as_str) != Some(ip)
        || data.get("bogon").and_then(Value::as_bool) == Some(true)
    {
        return Err("IP quality source returned a different IP".to_owned());
    }
    let privacy = data.get("privacy").and_then(Value::as_object);
    let company = data.get("company").and_then(Value::as_object);
    let asn = data.get("asn").and_then(Value::as_object);

    fn text_of<'a>(map: Option<&'a Map<String, Value>>, key: &str) -> &'a str {
        map.and_then(|m| m.get(key))
            .and_then(Value::as_str)
            .unwrap_or("")
    }

    let mut org = text_of(company, "name").to_owned();
    if org.is_empty() {
        org = text_of(asn, "name").to_owned();
    }
    if org.is_empty() {
        let raw_org = data.get("org").and_then(Value::as_str).unwrap_or("");
        org = match org_prefix_regex() {
            Some(re) => re.replace(raw_org, "").into_owned(),
            None => raw_org.to_owned(),
        };
    }

    let mut kind = String::new();
    for declared in [text_of(company, "type"), text_of(asn, "type")] {
        match declared {
            "isp" => kind = "residential".to_owned(),
            "business" | "education" | "government" | "banking" => kind = "business".to_owned(),
            "hosting" => kind = "hosting".to_owned(),
            _ => {}
        }
        if !kind.is_empty() {
            break;
        }
    }
    if privacy
        .and_then(|p| p.get("hosting"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        kind = "hosting".to_owned();
    }
    if kind.is_empty() {
        let hostname = data.get("hostname").and_then(Value::as_str).unwrap_or("");
        let names = format!("{org} {hostname}");
        if hosting_regex().is_some_and(|re| re.is_match(&names)) {
            kind = "hosting".to_owned();
        } else if mobile_regex().is_some_and(|re| re.is_match(&names)) {
            kind = "mobile".to_owned();
        } else {
            kind = "residential".to_owned();
        }
    }

    let is_proxy = privacy
        .and_then(|p| p.get("proxy"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let is_vpn = privacy
        .and_then(|p| p.get("vpn"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || privacy
            .and_then(|p| p.get("relay"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
    let is_tor = privacy
        .and_then(|p| p.get("tor"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut result = Map::new();
    result.insert("ip".to_owned(), json!(ip));
    result.insert("source".to_owned(), json!("ipInfo"));
    result.insert("type".to_owned(), json!(kind));
    result.insert("isProxy".to_owned(), json!(is_proxy));
    result.insert("isVpn".to_owned(), json!(is_vpn));
    result.insert("isTor".to_owned(), json!(is_tor));
    result.insert("isAbuser".to_owned(), json!(false));

    if !org.is_empty() {
        result.insert("organization".to_owned(), json!(org));
    }

    let asn_source = match text_of(asn, "asn") {
        "" => data.get("org").and_then(Value::as_str).unwrap_or(""),
        v => v,
    };
    if let Some(re) = asn_number_regex()
        && let Some(m) = re.find(asn_source)
        && let Ok(val) = m.as_str().parse::<i64>()
        && val > 0
    {
        result.insert("asn".to_owned(), json!(val));
    }

    Ok(result)
}
