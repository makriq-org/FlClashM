//! Portable HTTP(S) client abstraction (pure-Rust `ureq` + `rustls-rustcrypto`)
//! and injectable deterministic clock.

use std::collections::BTreeMap;
use std::io::Read;
use std::sync::Once;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use chrono::{DateTime, TimeZone, Utc};
use thiserror::Error;

/// Injectable wall-clock abstraction for deterministic TTL, notice, and schedule tests.
pub trait Clock: Send + Sync {
    /// Returns the current UTC timestamp.
    fn now(&self) -> DateTime<Utc>;
}

/// Real system clock backed by `Utc::now()`.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

/// Deterministic mutable clock for tests and golden scenarios.
#[derive(Debug)]
pub struct FixedClock {
    nanos: AtomicI64,
}

impl FixedClock {
    /// Creates a fixed clock set to `dt`.
    pub fn new(dt: DateTime<Utc>) -> Self {
        let nanos = dt.timestamp_nanos_opt().unwrap_or(0);
        Self {
            nanos: AtomicI64::new(nanos),
        }
    }

    /// Creates a fixed clock from an RFC3339 timestamp string.
    pub fn from_rfc3339(raw: &str) -> Result<Self, String> {
        let dt = DateTime::parse_from_rfc3339(raw)
            .map_err(|err| format!("invalid RFC3339 timestamp `{raw}`: {err}"))?
            .with_timezone(&Utc);
        Ok(Self::new(dt))
    }

    /// Sets the clock to `dt`.
    pub fn set(&self, dt: DateTime<Utc>) {
        let nanos = dt.timestamp_nanos_opt().unwrap_or(0);
        self.nanos.store(nanos, Ordering::SeqCst);
    }

    /// Advances the clock by `seconds`.
    pub fn advance_seconds(&self, seconds: i64) {
        let delta = seconds.saturating_mul(1_000_000_000);
        self.nanos.fetch_add(delta, Ordering::SeqCst);
    }
}

impl Clock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        Utc.timestamp_nanos(self.nanos.load(Ordering::SeqCst))
    }
}

/// Outbound HTTP GET request passed to [`HttpClient`].
#[derive(Clone, Debug)]
pub struct HttpRequest {
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub timeout: Duration,
    pub max_body_bytes: usize,
}

/// HTTP response returned by [`HttpClient`].
#[derive(Clone, Debug)]
pub struct HttpResponse {
    pub status: u16,
    /// Lowercase header names mapped to their first value.
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

/// Transport errors returned by [`HttpClient`].
#[derive(Debug, Error)]
pub enum HttpError {
    #[error("HTTP request failed: {0}")]
    Transport(String),

    #[error("response body exceeds size limit")]
    BodyTooLarge,
}

/// Portable synchronous HTTP(S) client interface (injectable for stubs and loopback tests).
pub trait HttpClient: Send + Sync {
    fn get(&self, request: &HttpRequest) -> Result<HttpResponse, HttpError>;
}

static RUSTLS_INIT: Once = Once::new();

fn ensure_rustls_provider() {
    RUSTLS_INIT.call_once(|| {
        let _ = rustls_rustcrypto::provider().install_default();
    });
}

/// Default pure-Rust HTTP(S) client backed by `ureq` + `rustls` + `rustls-rustcrypto`.
#[derive(Clone, Debug, Default)]
pub struct RustlsHttpClient;

impl RustlsHttpClient {
    pub fn new() -> Self {
        ensure_rustls_provider();
        Self
    }
}

impl HttpClient for RustlsHttpClient {
    fn get(&self, request: &HttpRequest) -> Result<HttpResponse, HttpError> {
        ensure_rustls_provider();
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(request.timeout))
            .http_status_as_error(false)
            .build();
        let agent = ureq::Agent::new_with_config(config);

        let normalized_url = url::Url::parse(&request.url)
            .map(|u| u.to_string())
            .unwrap_or_else(|_| request.url.clone());
        let mut req = agent.get(&normalized_url);
        for (name, value) in &request.headers {
            req = req.header(name.as_str(), value.as_str());
        }

        let response = req
            .call()
            .map_err(|err| HttpError::Transport(err.to_string()))?;
        let status = response.status().as_u16();

        let mut headers = BTreeMap::new();
        for (name, value) in response.headers() {
            if let Ok(text) = value.to_str() {
                headers
                    .entry(name.as_str().to_ascii_lowercase())
                    .or_insert_with(|| text.to_owned());
            }
        }

        let limit = request.max_body_bytes;
        let mut reader = response.into_body().into_reader();
        let mut body = Vec::new();
        if (200..300).contains(&status) {
            reader
                .by_ref()
                .take((limit as u64).saturating_add(1))
                .read_to_end(&mut body)
                .map_err(|err| HttpError::Transport(err.to_string()))?;
            if body.len() > limit {
                return Err(HttpError::BodyTooLarge);
            }
        } else {
            // Preserve non-2xx HTTP status codes even when an error page exceeds
            // `max_body_bytes` or closes early, matching Go's status-before-body check.
            let _ = reader.by_ref().take(limit as u64).read_to_end(&mut body);
        }

        Ok(HttpResponse {
            status,
            headers,
            body,
        })
    }
}
