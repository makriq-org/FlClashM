//! Subscription downloader, provider-header parser/merger, and auto-update scheduler.
//!
//! Direct port of Go `core/backend/profiles/subscriptions.go`.

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, FixedOffset, NaiveDateTime, TimeZone, Utc};
use flclashm_api::ErrorCode;
use serde_json::{Map, Value, json};
use url::Url;

use crate::http::{Clock, HttpClient, HttpError, HttpRequest};
use crate::profiles::{ProfileRecord, ProfileRepository};
use crate::store::{
    MAX_PROFILE_BYTES, StorageError, lock_unpoisoned, validate_profile_id_from_metadata,
};

/// Upper bound for `profile-update-interval` header (366 days in hours).
const MAX_UPDATE_INTERVAL_HOURS: i64 = 24 * 366;

/// Callback providing device/HWID/Android TV headers when permitted.
pub type DeviceHeadersProvider =
    Arc<dyn Fn() -> Result<BTreeMap<String, String>, String> + Send + Sync>;

/// Structured subscription download/update failure carrying API v1 [`ErrorCode`] and details.
#[derive(Clone, Debug)]
pub struct SubscriptionError {
    pub message: String,
    pub error_code: ErrorCode,
    pub details: BTreeMap<String, Value>,
}

impl SubscriptionError {
    pub fn failed(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            error_code: ErrorCode::Failed,
            details: BTreeMap::new(),
        }
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            error_code: ErrorCode::Conflict,
            details: BTreeMap::new(),
        }
    }

    pub fn download_failed(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            error_code: ErrorCode::SubscriptionDownloadFailed,
            details: BTreeMap::new(),
        }
    }

    pub fn http_error(status: u16) -> Self {
        let mut details = BTreeMap::new();
        details.insert("status".to_owned(), json!(status));
        Self {
            message: format!("subscription HTTP status {status}"),
            error_code: ErrorCode::SubscriptionHttpError,
            details,
        }
    }
}

impl From<StorageError> for SubscriptionError {
    fn from(err: StorageError) -> Self {
        match err {
            StorageError::Conflict { .. } => Self::conflict(err.to_string()),
            other => Self::failed(other.to_string()),
        }
    }
}

/// Manages HTTP(S) subscription imports, updates, provider headers, and schedule checks.
pub struct Subscriptions {
    repository: Arc<ProfileRepository>,
    client: Arc<dyn HttpClient>,
    clock: Arc<dyn Clock>,
    user_agent: String,
    device_headers: Option<DeviceHeadersProvider>,
    legacy_utc_offset: i32,
    inflight: Mutex<BTreeSet<String>>,
}

impl Subscriptions {
    pub fn new(
        repository: Arc<ProfileRepository>,
        client: Arc<dyn HttpClient>,
        clock: Arc<dyn Clock>,
        user_agent: impl Into<String>,
        device_headers: Option<DeviceHeadersProvider>,
    ) -> Self {
        Self {
            repository,
            client,
            clock,
            user_agent: user_agent.into(),
            device_headers,
            legacy_utc_offset: 0,
            inflight: Mutex::new(BTreeSet::new()),
        }
    }

    /// Configures the legacy local UTC offset (seconds east of UTC) used when
    /// parsing timezone-less legacy `lastUpdateDate` timestamps in [`Self::due`].
    pub fn with_legacy_utc_offset(mut self, offset_secs: i32) -> Self {
        self.legacy_utc_offset = offset_secs;
        self
    }

    /// Returns the configured default User-Agent string.
    pub fn user_agent(&self) -> &str {
        &self.user_agent
    }

    /// Returns the configured HTTP client.
    pub fn client(&self) -> &Arc<dyn HttpClient> {
        &self.client
    }

    /// Refreshes an existing subscription profile by ID, checking `before_fetch` prior to
    /// HTTP download and delegating final persistence to `commit`.
    pub fn update_with_commit<F, C>(
        &self,
        id: &str,
        send_device_headers: bool,
        scheduled_revision: Option<u64>,
        cancel: Option<Arc<AtomicBool>>,
        before_fetch: F,
        commit: C,
    ) -> Result<ProfileRecord, SubscriptionError>
    where
        F: Fn() -> Result<(), SubscriptionError>,
        C: FnOnce(Map<String, Value>, &str, u64) -> Result<ProfileRecord, SubscriptionError>,
    {
        self.run_update(
            id,
            None,
            send_device_headers,
            scheduled_revision,
            cancel,
            Some(&before_fetch),
            commit,
        )
    }

    /// Refreshes an existing subscription profile by ID.
    pub fn update(
        &self,
        id: &str,
        send_device_headers: bool,
    ) -> Result<ProfileRecord, SubscriptionError> {
        self.run_update(
            id,
            None,
            send_device_headers,
            None,
            None,
            None,
            |meta, src, rev| self.repository.put(meta, src, rev).map_err(Into::into),
        )
    }

    /// Imports a new subscription profile from `metadata` (must include `"url"`).
    pub fn import(
        &self,
        metadata: Map<String, Value>,
        send_device_headers: bool,
    ) -> Result<ProfileRecord, SubscriptionError> {
        let id = validate_profile_id_from_metadata(&metadata)?;
        self.run_update(
            &id,
            Some(metadata),
            send_device_headers,
            None,
            None,
            None,
            |meta, src, rev| self.repository.put(meta, src, rev).map_err(Into::into),
        )
    }

    /// Imports a new subscription profile from `metadata`, checking `before_fetch` prior to
    /// HTTP download and delegating final persistence to `commit`.
    pub fn import_with_commit<F, C>(
        &self,
        metadata: Map<String, Value>,
        send_device_headers: bool,
        cancel: Option<Arc<AtomicBool>>,
        before_fetch: F,
        commit: C,
    ) -> Result<ProfileRecord, SubscriptionError>
    where
        F: Fn() -> Result<(), SubscriptionError>,
        C: FnOnce(Map<String, Value>, &str, u64) -> Result<ProfileRecord, SubscriptionError>,
    {
        let id = validate_profile_id_from_metadata(&metadata)?;
        self.run_update(
            &id,
            Some(metadata),
            send_device_headers,
            None,
            cancel,
            Some(&before_fetch),
            commit,
        )
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "internal helper shared by import and update entrypoints"
    )]
    fn run_update<C>(
        &self,
        id: &str,
        new_metadata: Option<Map<String, Value>>,
        send_device_headers: bool,
        scheduled_revision: Option<u64>,
        cancel: Option<Arc<AtomicBool>>,
        before_fetch: Option<&dyn Fn() -> Result<(), SubscriptionError>>,
        commit: C,
    ) -> Result<ProfileRecord, SubscriptionError>
    where
        C: FnOnce(Map<String, Value>, &str, u64) -> Result<ProfileRecord, SubscriptionError>,
    {
        {
            let mut inflight = lock_unpoisoned(&self.inflight);
            if !inflight.insert(id.to_owned()) {
                return Err(SubscriptionError::failed(
                    "subscription update already running",
                ));
            }
        }
        let _guard = InflightGuard {
            set: &self.inflight,
            id: id.to_owned(),
        };

        let cancel =
            cancel.or_else(|| scheduled_revision.map(|_| Arc::new(AtomicBool::new(false))));
        let watch = match (scheduled_revision, &cancel) {
            (Some(revision), Some(flag)) => {
                Some(self.repository.watch_download(id, revision, flag)?)
            }
            _ => None,
        };
        let profile = match new_metadata {
            Some(meta) => match self.repository.metadata(id) {
                Ok(_) => return Err(SubscriptionError::conflict("profile already exists")),
                Err(StorageError::NotFound(_)) => ProfileRecord {
                    source_missing: false,
                    metadata: meta,
                    source: String::new(),
                    revision: 0,
                    digest: String::new(),
                },
                Err(err) => return Err(err.into()),
            },
            None => self.repository.metadata(id)?,
        };

        let address = profile
            .metadata
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("");
        let mut parsed = Url::parse(address)
            .map_err(|_| SubscriptionError::failed("subscription URL must be HTTP(S)"))?;
        if parsed.host_str().is_none() || !matches!(parsed.scheme(), "http" | "https") {
            return Err(SubscriptionError::failed(
                "subscription URL must be HTTP(S)",
            ));
        }

        let settings = self.repository.snapshot().settings;
        let mut user_agent = self.user_agent.clone();
        let mut explicit_ua = false;
        if let Some(patch) = settings.get("patchClashConfig").and_then(Value::as_object)
            && let Some(val) = patch.get("global-ua")
            && !val.is_null()
            && let Some(s) = val.as_str()
        {
            user_agent = s.to_owned();
            explicit_ua = true;
        }
        if user_agent.is_empty() && !explicit_ua {
            user_agent = "FlClashM".to_owned();
        }

        let mut req_headers = BTreeMap::new();
        req_headers.insert("User-Agent".to_owned(), user_agent);

        let profile_consent = profile
            .metadata
            .get("sendDeviceHeaders")
            .and_then(Value::as_bool);
        let host_consent = settings.get("sendDeviceHeaders").and_then(Value::as_bool);
        if send_device_headers
            && profile_consent.unwrap_or(true)
            && host_consent.unwrap_or(true)
            && let Some(provider) = &self.device_headers
        {
            let extra = provider().map_err(SubscriptionError::failed)?;
            for (k, v) in extra {
                req_headers.insert(k, v);
            }
        }

        let age_secret = profile
            .metadata
            .get("ageSecretKey")
            .and_then(Value::as_str)
            .filter(|k| !k.is_empty());
        if let Some(secret) = age_secret {
            verify_age_secret_key(secret).map_err(SubscriptionError::failed)?;
        }

        let request = HttpRequest {
            url: parsed.to_string(),
            headers: req_headers,
            timeout: Duration::from_secs(120),
            max_body_bytes: MAX_PROFILE_BYTES,
        };
        if let Some(check) = before_fetch {
            check()?;
        }
        let response = self
            .client
            .get_cancellable(&request, cancel)
            .map_err(|err| match err {
                HttpError::BodyTooLarge => {
                    SubscriptionError::failed("subscription exceeds size limit")
                }
                HttpError::Transport(_) => {
                    SubscriptionError::download_failed("subscription download failed")
                }
                HttpError::Cancelled => SubscriptionError {
                    message: "subscription download cancelled".to_owned(),
                    error_code: ErrorCode::Cancelled,
                    details: BTreeMap::new(),
                },
            })?;
        // Unregister before commit so this update's own put() cannot trip our cancel flag.
        drop(watch);

        if !(200..300).contains(&response.status) {
            return Err(SubscriptionError::http_error(response.status));
        }

        let mut source = String::from_utf8(response.body)
            .map_err(|_| SubscriptionError::failed("profile must be UTF-8"))?;
        if let Some(secret) = profile
            .metadata
            .get("ageSecretKey")
            .and_then(Value::as_str)
            .filter(|k| !k.is_empty())
        {
            source = decode_age_profile(&source, secret).map_err(SubscriptionError::failed)?;
        }

        let mut metadata = profile.metadata.clone();
        let incoming = collect_provider_headers(&response.headers);
        let previous = extract_string_map(metadata.get("providerHeaders"));
        let merged = merge_provider_headers(&previous, &incoming);
        metadata.insert(
            "providerHeaders".to_owned(),
            serde_json::to_value(&merged).unwrap_or_else(|_| json!({})),
        );

        if let Some(raw_interval) = incoming.get("profile-update-interval")
            && let Ok(interval) = raw_interval.parse::<i64>()
            && interval > 0
            && interval <= MAX_UPDATE_INTERVAL_HOURS
        {
            let micros = interval.saturating_mul(3_600_000_000);
            metadata.insert("autoUpdateDuration".to_owned(), json!(micros));
        }

        if let Some(web_url) = response
            .headers
            .get("profile-web-page-url")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            metadata.insert(
                "profileWebPageUrl".to_owned(),
                Value::String(web_url.to_owned()),
            );
        }

        if let Some(domain) = provider_header(&incoming, "newdomain")
            && !domain.is_empty()
            && parsed.host_str() != Some(domain)
        {
            if domain
                .chars()
                .any(|c| matches!(c, '/' | '@' | '?' | '#' | '\\' | ' ' | '\t' | '\r' | '\n'))
            {
                return Err(SubscriptionError::failed(
                    "invalid subscription replacement host",
                ));
            }
            let normalized = if domain.contains(':') {
                let trimmed = domain.trim_matches(|c| c == '[' || c == ']');
                let addr: IpAddr = trimmed.parse().map_err(|_| {
                    SubscriptionError::failed("invalid subscription replacement host")
                })?;
                format!("[{addr}]")
            } else {
                domain.to_owned()
            };
            let previous_host = parsed.host_str().map(str::to_owned);
            parsed
                .set_host(Some(&normalized))
                .map_err(|_| SubscriptionError::failed("invalid subscription replacement host"))?;
            // The provider may migrate the URL, but it cannot authorize
            // scheduled disclosure of the path, query and device headers to a new host.
            if parsed.host_str() != previous_host.as_deref() {
                metadata.insert("autoUpdate".to_owned(), Value::Bool(false));
                metadata.insert("url".to_owned(), Value::String(parsed.to_string()));
            }
        }

        let missing_label = metadata.get("label").is_none_or(Value::is_null);
        if missing_label {
            let label = response
                .headers
                .get("content-disposition")
                .and_then(|v| parse_content_disposition_filename(v))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| id.to_owned());
            metadata.insert("label".to_owned(), Value::String(label));
        }

        let mut info = BTreeMap::from([
            ("upload", 0i64),
            ("download", 0i64),
            ("total", 0i64),
            ("expire", 0i64),
        ]);
        if let Some(raw_info) = response.headers.get("subscription-userinfo") {
            for part in raw_info.split(';') {
                if let Some((k, v)) = part.trim().split_once('=') {
                    let key = k.trim().to_ascii_lowercase();
                    if let Some(slot) = info.get_mut(key.as_str()) {
                        *slot = v.trim().parse::<i64>().unwrap_or(0);
                    }
                }
            }
        }
        metadata.insert(
            "subscriptionInfo".to_owned(),
            json!({
                "upload": info["upload"],
                "download": info["download"],
                "total": info["total"],
                "expire": info["expire"],
            }),
        );
        metadata.insert(
            "lastUpdateDate".to_owned(),
            Value::String(self.clock.now().to_rfc3339()),
        );

        commit(metadata, &source, profile.revision)
    }

    /// Returns IDs of auto-update-enabled URL profiles whose interval has elapsed at `now`.
    pub fn due(&self, now: DateTime<Utc>) -> Vec<String> {
        self.due_revisions(now)
            .into_iter()
            .map(|(id, _)| id)
            .collect()
    }

    pub(crate) fn due_revisions(&self, now: DateTime<Utc>) -> Vec<(String, u64)> {
        let state = self.repository.snapshot();
        let mut ids = Vec::new();
        for profile in state.profiles {
            let address = profile
                .metadata
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or("");
            if address.is_empty() {
                continue;
            }
            let enabled = profile
                .metadata
                .get("autoUpdate")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            if !enabled {
                continue;
            }
            let micros = profile
                .metadata
                .get("autoUpdateDuration")
                .and_then(Value::as_i64)
                .unwrap_or(24 * 3_600_000_000);
            if micros < 0 {
                continue;
            }
            let last = profile
                .metadata
                .get("lastUpdateDate")
                .and_then(Value::as_str)
                .unwrap_or("");
            if let Some(parsed) = parse_update_timestamp(last, self.legacy_utc_offset) {
                let elapsed_micros = now.timestamp_micros() - parsed.timestamp_micros();
                if elapsed_micros <= micros {
                    continue;
                }
            }
            if let Some(id) = profile.metadata.get("id").and_then(Value::as_str) {
                ids.push((id.to_owned(), profile.revision));
            }
        }
        ids
    }
}

struct InflightGuard<'a> {
    set: &'a Mutex<BTreeSet<String>>,
    id: String,
}

impl Drop for InflightGuard<'_> {
    fn drop(&mut self) {
        lock_unpoisoned(self.set).remove(&self.id);
    }
}

fn parse_update_timestamp(raw: &str, legacy_utc_offset_secs: i32) -> Option<DateTime<Utc>> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Some(dt.with_timezone(&Utc));
    }
    if let Ok(naive) = NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S%.f") {
        let offset =
            FixedOffset::east_opt(legacy_utc_offset_secs).or_else(|| FixedOffset::east_opt(0))?;
        return offset
            .from_local_datetime(&naive)
            .single()
            .map(|dt| dt.with_timezone(&Utc));
    }
    None
}

fn parse_content_disposition_filename(header: &str) -> Option<String> {
    let mut filename_star = None;
    let mut filename = None;
    for part in split_disposition_params(header).into_iter().skip(1) {
        let Some((raw_k, raw_v)) = part.trim().split_once('=') else {
            continue;
        };
        let key = raw_k.trim().to_ascii_lowercase();
        let val = unquote_disposition_value(raw_v.trim());
        if key == "filename*" {
            let cleaned = val
                .strip_prefix("UTF-8''")
                .or_else(|| val.strip_prefix("utf-8''"))
                .unwrap_or(&val);
            filename_star = Some(percent_decode_simple(cleaned));
        } else if key == "filename" {
            filename = Some(val);
        }
    }
    filename_star.or(filename)
}

fn split_disposition_params(header: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let bytes = header.as_bytes();
    let mut start = 0usize;
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, &b) in bytes.iter().enumerate() {
        if in_quotes {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_quotes = false;
            }
        } else if b == b'"' {
            in_quotes = true;
        } else if b == b';' {
            parts.push(&header[start..idx]);
            start = idx + 1;
        }
    }
    parts.push(&header[start..]);
    parts
}

fn unquote_disposition_value(raw: &str) -> String {
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        let inner = &raw[1..raw.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut escaped = false;
        for ch in inner.chars() {
            if escaped {
                out.push(ch);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else {
                out.push(ch);
            }
        }
        if escaped {
            out.push('\\');
        }
        out
    } else {
        raw.to_owned()
    }
}

fn percent_decode_simple(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(h) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(b) = u8::from_str_radix(h, 16)
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Looks up `flclashm-<suffix>`, falling back to `flclashx-<suffix>`.
pub fn provider_header<'a>(headers: &'a BTreeMap<String, String>, suffix: &str) -> Option<&'a str> {
    let modern = format!("flclashm-{suffix}");
    if let Some((_, val)) = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(&modern))
    {
        return Some(val.as_str());
    }
    let legacy = format!("flclashx-{suffix}");
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(&legacy))
        .map(|(_, val)| val.as_str())
}

/// Checks whether provider headers enable a special flag (`noglobal`, `onlytun`, `androidsecure`, etc.).
pub fn provider_special(headers: &BTreeMap<String, String>, flag: &str) -> bool {
    if let Some(combined) = provider_header(headers, "special") {
        return combined
            .split(',')
            .any(|token| token.trim().eq_ignore_ascii_case(flag));
    }
    if flag.eq_ignore_ascii_case("noglobal") {
        return provider_header(headers, "globalmode")
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("false"));
    }
    provider_header(headers, flag).is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
}

/// Extracts recognized provider headers from a lowercased HTTP response header map.
pub fn collect_provider_headers(headers: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut result = BTreeMap::new();
    for (name, value) in headers {
        let key = name.to_ascii_lowercase();
        let namespaced = key.starts_with("flclashm-") || key.starts_with("flclashx-");
        let collect = namespaced
            || matches!(
                key.as_str(),
                "announce"
                    | "support-url"
                    | "profile-update-interval"
                    | "x-hwid-max-devices-reached"
                    | "x-hwid-not-supported"
            );
        if collect && (namespaced || !value.is_empty()) {
            result.insert(key, value.clone());
        }
    }
    result
}

/// Merges incoming provider headers over previously stored ones, clearing transient keys.
pub fn merge_provider_headers(
    previous: &BTreeMap<String, String>,
    incoming: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut merged = previous.clone();
    for suffix in [
        "view",
        "settings",
        "widgets",
        "special",
        "update",
        "update-pre",
    ] {
        merged.remove(&format!("flclashm-{suffix}"));
        merged.remove(&format!("flclashx-{suffix}"));
    }
    for key in incoming.keys() {
        if let Some((_, suffix)) = key.split_once('-')
            && (key.starts_with("flclashm-") || key.starts_with("flclashx-"))
        {
            merged.remove(&format!("flclashm-{suffix}"));
            merged.remove(&format!("flclashx-{suffix}"));
        }
    }
    let has_special =
        incoming.contains_key("flclashm-special") || incoming.contains_key("flclashx-special");
    if !has_special {
        for prefix in ["flclashm-", "flclashx-"] {
            for suffix in ["androidsecure", "globalmode", "denywidgets"] {
                if incoming.contains_key(&format!("{prefix}{suffix}")) {
                    merged.remove("flclashm-special");
                    merged.remove("flclashx-special");
                }
            }
        }
    }
    for (k, v) in incoming {
        merged.insert(k.clone(), v.clone());
    }
    for key in [
        "announce",
        "support-url",
        "x-hwid-max-devices-reached",
        "x-hwid-not-supported",
    ] {
        if !incoming.contains_key(key) {
            merged.remove(key);
        }
    }
    merged
}

pub(crate) fn extract_string_map(val: Option<&Value>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Some(Value::Object(obj)) = val {
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                out.insert(k.clone(), s.to_owned());
            }
        }
    }
    out
}

const AGE_ARMOR_HEADER: &str = "-----BEGIN AGE ENCRYPTED FILE-----";

fn parse_age_identities(secret: &str) -> Result<Vec<Box<dyn age::Identity + Send + Sync>>, String> {
    if secret.lines().any(|line| {
        line.trim()
            .to_ascii_uppercase()
            .starts_with("AGE-SECRET-KEY-PQ-")
    }) {
        return Err(
            "post-quantum (AGE-SECRET-KEY-PQ-1) keys are not supported by this core".to_owned(),
        );
    }
    let file = age::IdentityFile::from_buffer(std::io::BufReader::new(secret.as_bytes()))
        .map_err(|err| format!("invalid age secret key: {err}"))?;
    let identities = file
        .into_identities()
        .map_err(|err| format!("invalid age secret key: {err}"))?;
    if identities.is_empty() {
        return Err("invalid age secret key: no identities found".to_owned());
    }
    Ok(identities)
}

/// Validates that `secret` contains at least one parseable `age` identity.
pub fn verify_age_secret_key(secret: &str) -> Result<(), String> {
    parse_age_identities(secret).map(|_| ())
}

/// Decrypts an ASCII-armored `age` profile using only the supplied identity;
/// plain YAML sources pass through unchanged (matching Go `compile.DecodeProfile`).
pub fn decode_age_profile(source: &str, secret: &str) -> Result<String, String> {
    use std::io::Read as _;

    if !source.starts_with(AGE_ARMOR_HEADER) {
        return Ok(source.to_owned());
    }
    let identities = parse_age_identities(secret)?;
    let decryptor = age::Decryptor::new_buffered(age::armor::ArmoredReader::new(source.as_bytes()))
        .map_err(|err| format!("age decrypt header: {err}"))?;
    let mut reader = decryptor
        .decrypt(
            identities
                .iter()
                .map(|id| id.as_ref() as &dyn age::Identity),
        )
        .map_err(|err| format!("age decrypt: {err}"))?;
    let mut out = Vec::new();
    reader
        .by_ref()
        .take((MAX_PROFILE_BYTES as u64).saturating_add(1))
        .read_to_end(&mut out)
        .map_err(|err| format!("age decrypt read: {err}"))?;
    if out.len() > MAX_PROFILE_BYTES {
        return Err("decrypted profile exceeds size limit".to_owned());
    }
    String::from_utf8(out).map_err(|_| "decrypted profile must be UTF-8".to_owned())
}
