//! Portable HTTP(S) client abstraction (pure-Rust `ureq` + `rustls-rustcrypto`)
//! with Android root CA injection, optional Concord SOCKS5 tunnel routing,
//! streaming response support, and injectable deterministic clock.

use std::collections::BTreeMap;
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, Once, Weak};
use std::time::{Duration, Instant};

use chrono::{DateTime, TimeZone, Utc};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use rustls_pki_types::{CertificateDer, ServerName};
use thiserror::Error;
use ureq::ResponseExt as _;
use ureq::config::Config;
use ureq::http::Uri;
use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{
    Buffers, ConnectionDetails, Connector, LazyBuffers, NextTimeout, ShutdownHandle, Transport,
};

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

/// Loopback SOCKS5 endpoint used to route HTTP traffic through the Concord engine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Socks5Endpoint {
    pub addr: SocketAddr,
    pub username: Option<String>,
    pub password: Option<String>,
}

/// Per-request routing decision for [`RustlsHttpClient`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HttpRouteDecision {
    /// Dial the destination host directly.
    Direct,
    /// Route TCP through the given loopback SOCKS5 endpoint (resolving DNS remotely).
    Socks5(Socks5Endpoint),
    /// Connect to a checked DNS answer while keeping the original HTTP and TLS host.
    Pinned {
        ip: IpAddr,
        proxy: Option<Socks5Endpoint>,
    },
    /// Refuse the request because the required tunnel listener is not available.
    Unavailable(String),
}

/// Dynamic routing callback queried before establishing each outbound HTTP connection.
pub type HttpRouteResolver = Arc<dyn Fn() -> HttpRouteDecision + Send + Sync>;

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

/// Streaming HTTP request supporting arbitrary methods, request bodies, redirects,
/// cancellation, and chunked body delivery (used by `tunnelHTTPRequest`).
#[derive(Clone, Debug)]
pub struct StreamingHttpRequest {
    pub method: String,
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
    pub timeout: Duration,
    pub max_redirects: u32,
    pub max_response_bytes: u64,
    pub cancel: Option<Arc<AtomicBool>>,
}

/// Metadata returned by [`RustlsHttpClient::execute_streaming`].
#[derive(Clone, Debug)]
pub struct StreamingHttpResponse {
    pub status: u16,
    /// Multi-value response headers preserving canonical or wire names.
    pub headers: BTreeMap<String, Vec<String>>,
    pub final_url: String,
    pub written_len: u64,
}

/// Transport errors returned by [`HttpClient`].
#[derive(Debug, Error)]
pub enum HttpError {
    #[error("HTTP request failed: {0}")]
    Transport(String),

    #[error("response body exceeds size limit")]
    BodyTooLarge,

    #[error("request cancelled")]
    Cancelled,
}

/// Portable synchronous HTTP(S) client interface (injectable for stubs and loopback tests).
pub trait HttpClient: Send + Sync {
    fn get(&self, request: &HttpRequest) -> Result<HttpResponse, HttpError>;

    /// Executes a GET request with cooperative cancellation support.
    fn get_cancellable(
        &self,
        request: &HttpRequest,
        cancel: Option<Arc<AtomicBool>>,
    ) -> Result<HttpResponse, HttpError> {
        if cancel.as_ref().is_some_and(|f| f.load(Ordering::SeqCst)) {
            return Err(HttpError::Cancelled);
        }
        self.get(request)
    }
}

static RUSTLS_INIT: Once = Once::new();

fn ensure_rustls_provider() {
    RUSTLS_INIT.call_once(|| {
        let _ = rustls_rustcrypto::provider().install_default();
    });
}

fn build_rustls_client_config(extra_der_certs: &[Vec<u8>]) -> Arc<ClientConfig> {
    ensure_rustls_provider();
    let mut root_store = RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    if !extra_der_certs.is_empty() {
        let certs = extra_der_certs
            .iter()
            .map(|der| CertificateDer::from(der.as_slice()));
        // Silently skip legacy Android certificates that rustls/webpki cannot parse,
        // matching Go `addHostCertificates` so one old CA never breaks startup.
        let _ = root_store.add_parsable_certificates(certs);
    }
    let provider = Arc::new(rustls_rustcrypto::provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(rustls::ALL_VERSIONS)
        .expect("rustls protocol versions")
        .with_root_certificates(root_store)
        .with_no_client_auth();
    Arc::new(config)
}

/// Pure-Rust HTTP(S) client backed by `ureq` + `rustls-rustcrypto`, with optional
/// extra Android DER root CAs and optional Concord loopback SOCKS5 routing.
#[derive(Clone)]
pub struct RustlsHttpClient {
    tls_config: Arc<ClientConfig>,
    route_resolver: Option<HttpRouteResolver>,
}

impl fmt::Debug for RustlsHttpClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RustlsHttpClient")
            .field("has_route_resolver", &self.route_resolver.is_some())
            .finish()
    }
}

impl Default for RustlsHttpClient {
    fn default() -> Self {
        Self::new()
    }
}

impl RustlsHttpClient {
    /// Creates an HTTP client trusting the standard Mozilla root CAs.
    pub fn new() -> Self {
        Self::with_extra_root_certs(Vec::new())
    }

    /// Creates an HTTP client trusting both Mozilla root CAs and the supplied
    /// DER-encoded root certificates (e.g. Android system & user CA store).
    pub fn with_extra_root_certs(extra_der_certs: Vec<Vec<u8>>) -> Self {
        Self {
            tls_config: build_rustls_client_config(&extra_der_certs),
            route_resolver: None,
        }
    }

    /// Attaches a dynamic route resolver (Direct vs Concord SOCKS5 vs Unavailable).
    #[must_use]
    pub fn with_route_resolver(mut self, resolver: HttpRouteResolver) -> Self {
        self.route_resolver = Some(resolver);
        self
    }

    /// Clones this client's TLS root configuration with a different route resolver.
    #[must_use]
    pub fn with_same_tls_and_route(&self, resolver: Option<HttpRouteResolver>) -> Self {
        Self {
            tls_config: Arc::clone(&self.tls_config),
            route_resolver: resolver,
        }
    }

    pub(crate) fn build_agent(
        &self,
        timeout: Duration,
        max_redirects: u32,
        cancel: Option<Arc<AtomicBool>>,
    ) -> ureq::Agent {
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(timeout))
            .http_status_as_error(false)
            .max_redirects(max_redirects)
            .max_redirects_will_error(true)
            .build();
        let resolved_route = Arc::new(Mutex::new(None));
        let connector = FlClashmConnector {
            tls_config: Arc::clone(&self.tls_config),
            route_resolver: self.route_resolver.clone(),
            resolved_route: Arc::clone(&resolved_route),
            cancel: cancel.clone(),
        };
        let resolver = FlClashmResolver {
            route_resolver: self.route_resolver.clone(),
            resolved_route,
            cancel,
        };
        ureq::Agent::with_parts(config, connector, resolver)
    }

    /// Executes an HTTP request and streams response body chunks directly to `on_chunk`.
    ///
    /// Enforces `max_response_bytes` (both upfront via `Content-Length` and while streaming)
    /// and checks `request.cancel` before connecting, during socket I/O, and on every chunk.
    pub fn execute_streaming<F>(
        &self,
        request: &StreamingHttpRequest,
        mut on_chunk: F,
    ) -> Result<StreamingHttpResponse, HttpError>
    where
        F: FnMut(&[u8]) -> Result<(), String>,
    {
        if is_cancelled(&request.cancel) {
            return Err(HttpError::Cancelled);
        }

        let agent = self.build_agent(
            request.timeout,
            request.max_redirects,
            request.cancel.clone(),
        );
        let normalized_url = url::Url::parse(&request.url)
            .map(|u| u.to_string())
            .unwrap_or_else(|_| request.url.clone());

        let method = if request.method.trim().is_empty() {
            "GET"
        } else {
            request.method.trim()
        };
        let mut builder = ureq::http::Request::builder()
            .method(method)
            .uri(normalized_url.as_str());
        for (name, value) in &request.headers {
            builder = builder.header(name.as_str(), value.as_str());
        }
        let http_req = builder
            .body(request.body.as_slice())
            .map_err(|err| HttpError::Transport(err.to_string()))?;

        let response = agent
            .run(http_req)
            .map_err(|err| map_ureq_error(err, &request.cancel))?;

        if is_cancelled(&request.cancel) {
            return Err(HttpError::Cancelled);
        }

        let status = response.status().as_u16();
        let final_url = response.get_uri().to_string();

        let mut headers: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut declared_content_length: Option<u64> = None;
        for (name, value) in response.headers() {
            if let Ok(text) = value.to_str() {
                if name.as_str().eq_ignore_ascii_case("content-length")
                    && let Ok(parsed) = text.trim().parse::<u64>()
                {
                    declared_content_length = Some(parsed);
                }
                headers
                    .entry(name.as_str().to_owned())
                    .or_default()
                    .push(text.to_owned());
            }
        }

        if let Some(len) = declared_content_length
            && len > request.max_response_bytes
        {
            return Err(HttpError::BodyTooLarge);
        }

        let mut reader = response.into_body().into_reader();
        let mut buf = [0u8; 32 * 1024];
        let mut written_len: u64 = 0;

        loop {
            if is_cancelled(&request.cancel) {
                return Err(HttpError::Cancelled);
            }
            let read_n = reader
                .read(&mut buf)
                .map_err(|err| map_io_error(err, &request.cancel))?;
            if is_cancelled(&request.cancel) {
                return Err(HttpError::Cancelled);
            }
            if read_n == 0 {
                break;
            }
            let next_len = written_len.saturating_add(read_n as u64);
            if next_len > request.max_response_bytes {
                return Err(HttpError::BodyTooLarge);
            }
            on_chunk(&buf[..read_n]).map_err(HttpError::Transport)?;
            written_len = next_len;
        }

        Ok(StreamingHttpResponse {
            status,
            headers,
            final_url,
            written_len,
        })
    }
}

impl HttpClient for RustlsHttpClient {
    fn get(&self, request: &HttpRequest) -> Result<HttpResponse, HttpError> {
        self.get_cancellable(request, None)
    }

    fn get_cancellable(
        &self,
        request: &HttpRequest,
        cancel: Option<Arc<AtomicBool>>,
    ) -> Result<HttpResponse, HttpError> {
        if is_cancelled(&cancel) {
            return Err(HttpError::Cancelled);
        }
        let agent = self.build_agent(request.timeout, 10, cancel.clone());

        let normalized_url = url::Url::parse(&request.url)
            .map(|u| u.to_string())
            .unwrap_or_else(|_| request.url.clone());
        let mut req = agent.get(&normalized_url);
        for (name, value) in &request.headers {
            req = req.header(name.as_str(), value.as_str());
        }

        let response = req.call().map_err(|err| map_ureq_error(err, &cancel))?;
        if is_cancelled(&cancel) {
            return Err(HttpError::Cancelled);
        }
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
        let mut buf = [0u8; 32 * 1024];
        if (200..300).contains(&status) {
            loop {
                if is_cancelled(&cancel) {
                    return Err(HttpError::Cancelled);
                }
                let n = reader
                    .read(&mut buf)
                    .map_err(|err| map_io_error(err, &cancel))?;
                if is_cancelled(&cancel) {
                    return Err(HttpError::Cancelled);
                }
                if n == 0 {
                    break;
                }
                if body.len().saturating_add(n) > limit {
                    return Err(HttpError::BodyTooLarge);
                }
                body.extend_from_slice(&buf[..n]);
            }
        } else {
            // Preserve non-2xx HTTP status codes even when an error page exceeds
            // `max_body_bytes` or closes early, matching Go's status-before-body check.
            while body.len() < limit {
                if is_cancelled(&cancel) {
                    return Err(HttpError::Cancelled);
                }
                let want = (limit - body.len()).min(buf.len());
                match reader.read(&mut buf[..want]) {
                    Ok(0) | Err(_) => {
                        if is_cancelled(&cancel) {
                            return Err(HttpError::Cancelled);
                        }
                        break;
                    }
                    Ok(n) => {
                        if is_cancelled(&cancel) {
                            return Err(HttpError::Cancelled);
                        }
                        body.extend_from_slice(&buf[..n]);
                    }
                }
            }
        }

        Ok(HttpResponse {
            status,
            headers,
            body,
        })
    }
}

// ---------------------------------------------------------------------------
// Custom ureq Resolver + Connector (SOCKS5 tunnel routing + combined Rustls CA)
// ---------------------------------------------------------------------------

const CANCEL_POLL_SLICE: Duration = Duration::from_millis(150);

fn is_cancelled(cancel: &Option<Arc<AtomicBool>>) -> bool {
    cancel
        .as_ref()
        .is_some_and(|flag| flag.load(Ordering::SeqCst))
}

fn cancelled_io_error() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "request cancelled")
}

fn map_ureq_error(err: ureq::Error, cancel: &Option<Arc<AtomicBool>>) -> HttpError {
    if is_cancelled(cancel) {
        return HttpError::Cancelled;
    }
    HttpError::Transport(err.to_string())
}

fn map_io_error(err: io::Error, cancel: &Option<Arc<AtomicBool>>) -> HttpError {
    if is_cancelled(cancel) {
        return HttpError::Cancelled;
    }
    HttpError::Transport(err.to_string())
}

type SharedResolvedRoute = Arc<Mutex<Option<(Uri, HttpRouteDecision)>>>;

struct FlClashmResolver {
    route_resolver: Option<HttpRouteResolver>,
    resolved_route: SharedResolvedRoute,
    cancel: Option<Arc<AtomicBool>>,
}

impl fmt::Debug for FlClashmResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FlClashmResolver").finish()
    }
}

impl Resolver for FlClashmResolver {
    fn resolve(
        &self,
        uri: &Uri,
        config: &Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        if is_cancelled(&self.cancel) {
            return Err(ureq::Error::Io(cancelled_io_error()));
        }
        let decision = self
            .route_resolver
            .as_ref()
            .map(|r| r())
            .unwrap_or(HttpRouteDecision::Direct);
        if let Ok(mut guard) = self.resolved_route.lock() {
            *guard = Some((uri.clone(), decision.clone()));
        }
        match decision {
            HttpRouteDecision::Pinned { ip, .. } => {
                let (_, port) = uri_host_and_port(uri)?;
                let mut addrs = self.empty();
                addrs.push(SocketAddr::new(ip, port));
                Ok(addrs)
            }
            HttpRouteDecision::Direct => DefaultResolver::default().resolve(uri, config, timeout),
            HttpRouteDecision::Socks5(ep) => {
                // Return the loopback proxy address so host DNS is bypassed and
                // Concord resolves the destination hostname over SOCKS5 ATYP=0x03.
                let mut addrs = self.empty();
                addrs.push(ep.addr);
                Ok(addrs)
            }
            HttpRouteDecision::Unavailable(msg) => Err(ureq::Error::Io(io::Error::new(
                io::ErrorKind::NotConnected,
                msg,
            ))),
        }
    }
}

struct FlClashmConnector {
    tls_config: Arc<ClientConfig>,
    route_resolver: Option<HttpRouteResolver>,
    resolved_route: SharedResolvedRoute,
    cancel: Option<Arc<AtomicBool>>,
}

impl fmt::Debug for FlClashmConnector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FlClashmConnector").finish()
    }
}

struct TcpShutdownHandle(TcpStream);

impl ShutdownHandle for TcpShutdownHandle {
    fn shutdown(&self) {
        let _ = self.0.shutdown(Shutdown::Both);
    }
}

impl Connector<()> for FlClashmConnector {
    type Out = FlClashmTransport;

    fn connect(
        &self,
        details: &ConnectionDetails,
        _chained: Option<()>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        if is_cancelled(&self.cancel) {
            return Err(ureq::Error::Io(cancelled_io_error()));
        }

        // Reuse the exact route decision captured during `resolve` for this URI so a
        // TUN state change between `resolve` and `connect` can never dial a SOCKS5
        // loopback address directly as HTTP/TLS.
        let cached = self
            .resolved_route
            .lock()
            .ok()
            .and_then(|mut g| g.take())
            .filter(|(u, _)| u == details.uri)
            .map(|(_, d)| d);
        let (decision, addrs_matched_direct) = match cached {
            Some(d) => (d.clone(), matches!(d, HttpRouteDecision::Direct)),
            None => {
                let d = self
                    .route_resolver
                    .as_ref()
                    .map(|r| r())
                    .unwrap_or(HttpRouteDecision::Direct);
                (d, false)
            }
        };

        let connect_timeout = match details.timeout.after {
            ureq::unversioned::transport::time::Duration::Exact(d) => Some(d),
            ureq::unversioned::transport::time::Duration::NotHappening => None,
        };

        let raw_stream = match decision {
            HttpRouteDecision::Unavailable(msg) => {
                return Err(ureq::Error::Io(io::Error::new(
                    io::ErrorKind::NotConnected,
                    msg,
                )));
            }
            HttpRouteDecision::Pinned { ip, proxy } => {
                let (_, port) = uri_host_and_port(details.uri)?;
                if let Some(ep) = proxy {
                    dial_socks5_tcp(&ep, &ip.to_string(), port, connect_timeout, &self.cancel)
                        .map_err(ureq::Error::Io)?
                } else {
                    let mut addrs = ResolvedSocketAddrs::from_fn(|_| SocketAddr::new(ip, port));
                    addrs.push(SocketAddr::new(ip, port));
                    connect_direct(&addrs, connect_timeout, &self.cancel)
                        .map_err(ureq::Error::Io)?
                }
            }
            HttpRouteDecision::Socks5(ep) => {
                let (host, port) = uri_host_and_port(details.uri)?;
                dial_socks5_tcp(&ep, &host, port, connect_timeout, &self.cancel)
                    .map_err(ureq::Error::Io)?
            }
            HttpRouteDecision::Direct => {
                if addrs_matched_direct {
                    connect_direct(&details.addrs, connect_timeout, &self.cancel)
                        .map_err(ureq::Error::Io)?
                } else {
                    let fresh_addrs = DefaultResolver::default().resolve(
                        details.uri,
                        details.config,
                        details.timeout,
                    )?;
                    connect_direct(&fresh_addrs, connect_timeout, &self.cancel)
                        .map_err(ureq::Error::Io)?
                }
            }
        };

        let _ = raw_stream.set_nodelay(true);
        let shutdown_handle = raw_stream
            .try_clone()
            .ok()
            .map(|s| Arc::new(TcpShutdownHandle(s)));
        if let Some(handle) = &shutdown_handle {
            let weak: Weak<dyn ShutdownHandle> = Arc::downgrade(handle) as Weak<dyn ShutdownHandle>;
            (details.register_shutdown)(weak)?;
        }

        let buffers = LazyBuffers::new(
            details.config.input_buffer_size(),
            details.config.output_buffer_size(),
        );

        let inner = if details.needs_tls() {
            let (host, _) = uri_host_and_port(details.uri)?;
            let server_name = ServerName::try_from(host)
                .map_err(|_| ureq::Error::Tls("invalid TLS server name"))?;
            let mut conn = ClientConnection::new(Arc::clone(&self.tls_config), server_name)
                .map_err(ureq::Error::Rustls)?;
            let mut stream = raw_stream;
            complete_tls_handshake(&mut conn, &mut stream, connect_timeout, &self.cancel)
                .map_err(ureq::Error::Io)?;
            TransportInner::Tls(Box::new(StreamOwned::new(conn, stream)))
        } else {
            TransportInner::Plain(raw_stream)
        };

        Ok(Some(FlClashmTransport {
            buffers,
            inner,
            cancel: self.cancel.clone(),
            _shutdown_guard: shutdown_handle,
        }))
    }
}

enum TransportInner {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
}

struct FlClashmTransport {
    buffers: LazyBuffers,
    inner: TransportInner,
    cancel: Option<Arc<AtomicBool>>,
    _shutdown_guard: Option<Arc<TcpShutdownHandle>>,
}

impl fmt::Debug for FlClashmTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self.inner {
            TransportInner::Plain(_) => "plain",
            TransportInner::Tls(_) => "tls",
        };
        f.debug_struct("FlClashmTransport")
            .field("kind", &kind)
            .finish()
    }
}

impl FlClashmTransport {
    fn set_io_timeout_dur(&self, dur: Option<Duration>) {
        let sock = match &self.inner {
            TransportInner::Plain(s) => s,
            TransportInner::Tls(tls) => tls.get_ref(),
        };
        let _ = sock.set_read_timeout(dur);
        let _ = sock.set_write_timeout(dur);
    }

    fn deadline_from(timeout: NextTimeout) -> Option<Instant> {
        match timeout.after {
            ureq::unversioned::transport::time::Duration::Exact(d) => {
                Some(Instant::now() + d.max(Duration::from_millis(1)))
            }
            ureq::unversioned::transport::time::Duration::NotHappening => None,
        }
    }

    fn next_slice(&self, deadline: Option<Instant>) -> io::Result<Option<Duration>> {
        if is_cancelled(&self.cancel) {
            return Err(cancelled_io_error());
        }
        let remaining = match deadline {
            Some(dl) => {
                let rem = dl.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "I/O timed out"));
                }
                Some(rem)
            }
            None => None,
        };
        if self.cancel.is_some() {
            Ok(Some(
                remaining.map_or(CANCEL_POLL_SLICE, |r| r.min(CANCEL_POLL_SLICE)),
            ))
        } else {
            Ok(remaining)
        }
    }
}

impl Transport for FlClashmTransport {
    fn buffers(&mut self) -> &mut dyn Buffers {
        &mut self.buffers
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        let deadline = Self::deadline_from(timeout);
        let mut written = 0;
        while written < amount {
            let slice = self.next_slice(deadline).map_err(ureq::Error::Io)?;
            self.set_io_timeout_dur(slice);
            let chunk = &self.buffers.output()[written..amount];
            let res = match &mut self.inner {
                TransportInner::Plain(s) => s.write(chunk),
                TransportInner::Tls(tls) => tls.write(chunk),
            };
            match res {
                Ok(0) => {
                    return Err(ureq::Error::Io(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "failed to write to socket",
                    )));
                }
                Ok(n) => written += n,
                Err(err)
                    if self.cancel.is_some()
                        && matches!(
                            err.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                        ) =>
                {
                    if is_cancelled(&self.cancel) {
                        return Err(ureq::Error::Io(cancelled_io_error()));
                    }
                    if deadline.is_some_and(|dl| Instant::now() >= dl) {
                        return Err(ureq::Error::Io(err));
                    }
                }
                Err(err) => return Err(ureq::Error::Io(err)),
            }
        }
        Ok(())
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        let deadline = Self::deadline_from(timeout);
        loop {
            let slice = self.next_slice(deadline).map_err(ureq::Error::Io)?;
            self.set_io_timeout_dur(slice);
            let input = self.buffers.input_append_buf();
            let res = match &mut self.inner {
                TransportInner::Plain(s) => s.read(input),
                TransportInner::Tls(tls) => tls.read(input),
            };
            match res {
                Ok(n) => {
                    self.buffers.input_appended(n);
                    return Ok(n > 0);
                }
                Err(err)
                    if self.cancel.is_some()
                        && matches!(
                            err.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                        ) =>
                {
                    if is_cancelled(&self.cancel) {
                        return Err(ureq::Error::Io(cancelled_io_error()));
                    }
                    if deadline.is_some_and(|dl| Instant::now() >= dl) {
                        return Err(ureq::Error::Io(err));
                    }
                }
                Err(err) => return Err(ureq::Error::Io(err)),
            }
        }
    }

    fn is_open(&mut self) -> bool {
        let sock = match &self.inner {
            TransportInner::Plain(s) => s,
            TransportInner::Tls(tls) => tls.get_ref(),
        };
        sock.peer_addr().is_ok()
    }

    fn is_tls(&self) -> bool {
        matches!(self.inner, TransportInner::Tls(_))
    }
}

fn uri_host_and_port(uri: &Uri) -> Result<(String, u16), ureq::Error> {
    let authority = uri
        .authority()
        .ok_or_else(|| ureq::Error::BadUri("missing authority".to_owned()))?;
    let host = authority
        .host()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_owned();
    let default_port = match uri.scheme_str() {
        Some("https") => 443,
        _ => 80,
    };
    let port = authority.port_u16().unwrap_or(default_port);
    Ok((host, port))
}

fn connect_direct(
    addrs: &ResolvedSocketAddrs,
    timeout: Option<Duration>,
    cancel: &Option<Arc<AtomicBool>>,
) -> io::Result<TcpStream> {
    let deadline = timeout.map(|t| Instant::now() + t);
    let mut last_err = None;
    for addr in addrs.iter().copied() {
        if is_cancelled(cancel) {
            return Err(cancelled_io_error());
        }
        let attempt = match deadline {
            Some(dl) => {
                let remaining = dl.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "TCP connect timed out",
                    ));
                }
                TcpStream::connect_timeout(&addr, remaining)
            }
            None => TcpStream::connect(addr),
        };
        match attempt {
            Ok(stream) => return Ok(stream),
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.unwrap_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "no addresses")))
}

fn complete_tls_handshake(
    conn: &mut ClientConnection,
    stream: &mut TcpStream,
    timeout: Option<Duration>,
    cancel: &Option<Arc<AtomicBool>>,
) -> io::Result<()> {
    let deadline = timeout.map(|t| Instant::now() + t);
    while conn.is_handshaking() {
        if is_cancelled(cancel) {
            return Err(cancelled_io_error());
        }
        let remaining = match deadline {
            Some(dl) => {
                let rem = dl.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "TLS handshake timed out",
                    ));
                }
                Some(rem)
            }
            None => None,
        };
        let slice = if cancel.is_some() {
            Some(remaining.map_or(CANCEL_POLL_SLICE, |r| r.min(CANCEL_POLL_SLICE)))
        } else {
            remaining
        };
        let _ = stream.set_read_timeout(slice);
        let _ = stream.set_write_timeout(slice);
        match conn.complete_io(stream) {
            Ok(_) => {}
            Err(err)
                if cancel.is_some()
                    && matches!(
                        err.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
            {
                if is_cancelled(cancel) {
                    return Err(cancelled_io_error());
                }
                if deadline.is_some_and(|dl| Instant::now() >= dl) {
                    return Err(err);
                }
            }
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

fn socks5_io_slice(
    deadline: Option<Instant>,
    cancel: &Option<Arc<AtomicBool>>,
) -> io::Result<Option<Duration>> {
    if is_cancelled(cancel) {
        return Err(cancelled_io_error());
    }
    let remaining = match deadline {
        Some(dl) => {
            let rem = dl.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "SOCKS5 negotiation timed out",
                ));
            }
            Some(rem)
        }
        None => None,
    };
    if cancel.is_some() {
        Ok(Some(
            remaining.map_or(CANCEL_POLL_SLICE, |r| r.min(CANCEL_POLL_SLICE)),
        ))
    } else {
        Ok(remaining)
    }
}

fn socks5_write_all(
    stream: &mut TcpStream,
    mut buf: &[u8],
    deadline: Option<Instant>,
    cancel: &Option<Arc<AtomicBool>>,
) -> io::Result<()> {
    while !buf.is_empty() {
        let slice = socks5_io_slice(deadline, cancel)?;
        let _ = stream.set_write_timeout(slice);
        match stream.write(buf) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "failed to write SOCKS5 handshake",
                ));
            }
            Ok(n) => buf = &buf[n..],
            Err(err)
                if cancel.is_some()
                    && matches!(
                        err.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
            {
                if is_cancelled(cancel) {
                    return Err(cancelled_io_error());
                }
                if deadline.is_some_and(|dl| Instant::now() >= dl) {
                    return Err(err);
                }
            }
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

fn socks5_read_exact(
    stream: &mut TcpStream,
    mut buf: &mut [u8],
    deadline: Option<Instant>,
    cancel: &Option<Arc<AtomicBool>>,
) -> io::Result<()> {
    while !buf.is_empty() {
        let slice = socks5_io_slice(deadline, cancel)?;
        let _ = stream.set_read_timeout(slice);
        match stream.read(buf) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unexpected EOF during SOCKS5 handshake",
                ));
            }
            Ok(n) => buf = &mut buf[n..],
            Err(err)
                if cancel.is_some()
                    && matches!(
                        err.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
            {
                if is_cancelled(cancel) {
                    return Err(cancelled_io_error());
                }
                if deadline.is_some_and(|dl| Instant::now() >= dl) {
                    return Err(err);
                }
            }
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Dials `dest_host:dest_port` through an RFC 1928 / RFC 1929 SOCKS5 endpoint.
fn dial_socks5_tcp(
    ep: &Socks5Endpoint,
    dest_host: &str,
    dest_port: u16,
    timeout: Option<Duration>,
    cancel: &Option<Arc<AtomicBool>>,
) -> io::Result<TcpStream> {
    if is_cancelled(cancel) {
        return Err(cancelled_io_error());
    }
    let deadline = timeout.map(|t| Instant::now() + t);
    let mut stream = match deadline {
        Some(dl) => {
            let remaining = dl.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "SOCKS5 connect timed out",
                ));
            }
            TcpStream::connect_timeout(&ep.addr, remaining)?
        }
        None => TcpStream::connect(ep.addr)?,
    };

    let has_auth = ep.username.as_deref().is_some_and(|u| !u.is_empty());

    // Method negotiation
    if has_auth {
        socks5_write_all(&mut stream, &[0x05, 0x02, 0x00, 0x02], deadline, cancel)?;
    } else {
        socks5_write_all(&mut stream, &[0x05, 0x01, 0x00], deadline, cancel)?;
    }
    let mut method_reply = [0u8; 2];
    socks5_read_exact(&mut stream, &mut method_reply, deadline, cancel)?;
    if method_reply[0] != 0x05 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid SOCKS5 version",
        ));
    }
    match method_reply[1] {
        0x00 => {}
        0x02 if has_auth => {
            let user = ep.username.as_deref().unwrap_or("").as_bytes();
            let pass = ep.password.as_deref().unwrap_or("").as_bytes();
            if user.len() > 255 || pass.len() > 255 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "SOCKS5 credentials exceed 255 bytes",
                ));
            }
            let mut auth_req = Vec::with_capacity(3 + user.len() + pass.len());
            auth_req.push(0x01);
            auth_req.push(user.len() as u8);
            auth_req.extend_from_slice(user);
            auth_req.push(pass.len() as u8);
            auth_req.extend_from_slice(pass);
            socks5_write_all(&mut stream, &auth_req, deadline, cancel)?;
            let mut auth_reply = [0u8; 2];
            socks5_read_exact(&mut stream, &mut auth_reply, deadline, cancel)?;
            if auth_reply[1] != 0x00 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "SOCKS5 username/password authentication rejected",
                ));
            }
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "SOCKS5 proxy rejected authentication methods",
            ));
        }
    }

    // CONNECT request
    let mut req = Vec::with_capacity(7 + dest_host.len());
    req.extend_from_slice(&[0x05, 0x01, 0x00]);
    if let Ok(ip) = dest_host.parse::<IpAddr>() {
        match ip {
            IpAddr::V4(v4) => {
                req.push(0x01);
                req.extend_from_slice(&v4.octets());
            }
            IpAddr::V6(v6) => {
                req.push(0x04);
                req.extend_from_slice(&v6.octets());
            }
        }
    } else {
        let host_bytes = dest_host.as_bytes();
        if host_bytes.is_empty() || host_bytes.len() > 255 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid SOCKS5 target hostname",
            ));
        }
        req.push(0x03);
        req.push(host_bytes.len() as u8);
        req.extend_from_slice(host_bytes);
    }
    req.extend_from_slice(&dest_port.to_be_bytes());
    socks5_write_all(&mut stream, &req, deadline, cancel)?;

    let mut hdr = [0u8; 4];
    socks5_read_exact(&mut stream, &mut hdr, deadline, cancel)?;
    if hdr[0] != 0x05 || hdr[1] != 0x00 {
        return Err(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            format!("SOCKS5 CONNECT failed with reply code 0x{:02x}", hdr[1]),
        ));
    }
    match hdr[3] {
        0x01 => {
            let mut rest = [0u8; 6];
            socks5_read_exact(&mut stream, &mut rest, deadline, cancel)?;
        }
        0x04 => {
            let mut rest = [0u8; 18];
            socks5_read_exact(&mut stream, &mut rest, deadline, cancel)?;
        }
        0x03 => {
            let mut len = [0u8; 1];
            socks5_read_exact(&mut stream, &mut len, deadline, cancel)?;
            let mut rest = vec![0u8; usize::from(len[0]) + 2];
            socks5_read_exact(&mut stream, &mut rest, deadline, cancel)?;
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid SOCKS5 reply address type",
            ));
        }
    }

    Ok(stream)
}
