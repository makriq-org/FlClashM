//! Built-in Clash-compatible HTTP/1.1 and RFC 6455 WebSocket controller.
//!
//! Serves `/`, `/version`, `/configs`, `/proxies`, `/proxies/{name}`,
//! `/rules`, `/connections`, `/providers/proxies`, `/providers/rules`,
//! `/cache/fakeip/flush`, `/dns/flush`, `/traffic`, `/memory`, and `/logs`
//! with constant-time `secret` authentication, CORS handling, and deterministic
//! WebSocket closure when the controller stops or configuration changes.

use std::collections::BTreeMap;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, broadcast};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::udp_token_bridge::constant_time_eq;
use crate::{EngineError, LogLevel, LogRecord, TrafficSnapshot};

const WS_ACCEPT_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const MAX_HTTP_HEADER_BYTES: usize = 32 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 1 << 20;
const MAX_WS_PAYLOAD_BYTES: usize = 64 * 1024;
const MAX_WS_READ_BUFFER_BYTES: usize = MAX_WS_PAYLOAD_BYTES + 16;
const MAX_CONCURRENT_CONNECTIONS: usize = 128;
const HTTP_IO_TIMEOUT: Duration = Duration::from_secs(10);
const WS_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const WS_CLOSE_TIMEOUT: Duration = Duration::from_millis(500);

/// CORS policy for the embedded HTTP controller.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct ControllerCorsConfig {
    #[serde(default)]
    pub allow_origins: Vec<String>,
    #[serde(default)]
    pub allow_private_network: bool,
}

/// Configuration for [`EmbeddedController`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct ControllerConfig {
    #[serde(default)]
    pub external_controller: String,
    #[serde(default)]
    pub secret: String,
    #[serde(default)]
    pub cors: ControllerCorsConfig,
}

/// Read/control surface served by [`EmbeddedController`].
#[async_trait]
pub trait ControllerBackend: Send + Sync {
    async fn version(&self) -> String;
    async fn configs_json(&self) -> Value;
    async fn proxies_json(&self) -> Value;
    async fn proxy_by_name_json(&self, name: &str) -> Option<Value>;
    async fn select_proxy(&self, group: &str, proxy: &str) -> Result<(), EngineError>;
    async fn rules_json(&self) -> Value;
    async fn connections_json(&self) -> Value;
    async fn close_all_connections(&self) -> Result<(), EngineError>;
    async fn close_connection(&self, id: &str) -> Result<(), EngineError>;
    async fn proxy_providers_json(&self) -> Value;
    async fn rule_providers_json(&self) -> Value;
    async fn flush_fake_ip(&self) -> Result<(), EngineError>;
    async fn clear_dns_cache(&self) -> Result<(), EngineError>;
    async fn traffic(&self) -> TrafficSnapshot;
    async fn memory_bytes(&self) -> u64;
    fn subscribe_logs(&self) -> broadcast::Receiver<LogRecord>;
}

/// Running embedded HTTP/WebSocket controller handle.
pub struct EmbeddedController {
    addr: SocketAddr,
    cancel: CancellationToken,
    tasks: TaskTracker,
    stopped: AtomicBool,
}

impl EmbeddedController {
    /// Binds and starts the embedded controller on `config.external_controller`.
    pub async fn start(
        config: ControllerConfig,
        backend: Arc<dyn ControllerBackend>,
    ) -> Result<Self, EngineError> {
        if config.external_controller.trim().is_empty() {
            return Err(EngineError::InvalidConfig(
                "external-controller address is empty".to_owned(),
            ));
        }
        let listener = TcpListener::bind(config.external_controller.trim())
            .await
            .map_err(|err| EngineError::StartFailed(format!("controller bind: {err}")))?;
        let addr = listener
            .local_addr()
            .map_err(|err| EngineError::StartFailed(format!("controller local_addr: {err}")))?;

        let cancel = CancellationToken::new();
        let tasks = TaskTracker::new();
        let config = Arc::new(config);

        let loop_cancel = cancel.clone();
        let loop_tasks = tasks.clone();
        tasks.spawn(async move {
            accept_loop(listener, config, backend, loop_cancel, loop_tasks).await;
        });

        Ok(Self {
            addr,
            cancel,
            tasks,
            stopped: AtomicBool::new(false),
        })
    }

    /// Returns the actual bound socket address (useful when bound to port `0`).
    pub const fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Cancels the listener and every active HTTP/WebSocket task and awaits shutdown.
    pub async fn stop(&self) {
        if !self.stopped.swap(true, Ordering::SeqCst) {
            self.cancel.cancel();
            self.tasks.close();
        }
        self.tasks.wait().await;
    }

    /// Triggers non-blocking shutdown.
    pub fn cancel(&self) {
        if !self.stopped.swap(true, Ordering::SeqCst) {
            self.cancel.cancel();
            self.tasks.close();
        }
    }
}

impl Drop for EmbeddedController {
    fn drop(&mut self) {
        self.cancel();
    }
}

async fn accept_loop(
    listener: TcpListener,
    config: Arc<ControllerConfig>,
    backend: Arc<dyn ControllerBackend>,
    cancel: CancellationToken,
    tasks: TaskTracker,
) {
    let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNECTIONS));
    loop {
        tokio::select! {
            biased;
            () = cancel.cancelled() => return,
            accepted = listener.accept() => {
                let Ok((stream, _)) = accepted else {
                    return;
                };
                if cancel.is_cancelled() {
                    return;
                }
                let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
                    drop(stream);
                    continue;
                };
                let cfg = Arc::clone(&config);
                let b = Arc::clone(&backend);
                let conn_cancel = cancel.child_token();
                tasks.spawn(async move {
                    let _permit = permit;
                    handle_http_connection(stream, cfg, b, conn_cancel).await;
                });
            }
        }
    }
}

struct ParsedHttpRequest {
    method: String,
    path: String,
    query: BTreeMap<String, String>,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

async fn handle_http_connection(
    mut stream: TcpStream,
    config: Arc<ControllerConfig>,
    backend: Arc<dyn ControllerBackend>,
    cancel: CancellationToken,
) {
    let _ = stream.set_nodelay(true);
    let req = tokio::select! {
        biased;
        () = cancel.cancelled() => return,
        res = timeout(HTTP_IO_TIMEOUT, read_http_request(&mut stream)) => {
            match res {
                Ok(Ok(Some(req))) => req,
                _ => return,
            }
        }
    };

    let cors_headers = build_cors_headers(&config.cors, &req.headers);

    if req.method == "OPTIONS" {
        let _ = write_http_response(&mut stream, 204, "No Content", &cors_headers, &[]).await;
        return;
    }

    if !authorize_request(&config.secret, &req) {
        let body = json!({ "message": "Unauthorized" }).to_string();
        let _ = write_json_response(
            &mut stream,
            401,
            "Unauthorized",
            &cors_headers,
            body.as_bytes(),
        )
        .await;
        return;
    }

    let raw_path = req.path.trim_end_matches('/');
    let path = if raw_path.is_empty() { "/" } else { raw_path };
    let is_ws = is_websocket_upgrade(&req.headers);

    match (req.method.as_str(), path) {
        ("GET", "/") => {
            let body = json!({ "hello": "concord" }).to_string();
            let _ =
                write_json_response(&mut stream, 200, "OK", &cors_headers, body.as_bytes()).await;
        }
        ("GET", "/version") => {
            let version = backend.version().await;
            let body = json!({ "meta": true, "version": version }).to_string();
            let _ =
                write_json_response(&mut stream, 200, "OK", &cors_headers, body.as_bytes()).await;
        }
        ("GET", "/configs") => {
            let body = backend.configs_json().await.to_string();
            let _ =
                write_json_response(&mut stream, 200, "OK", &cors_headers, body.as_bytes()).await;
        }
        ("GET", "/proxies") => {
            let body = json!({ "proxies": backend.proxies_json().await }).to_string();
            let _ =
                write_json_response(&mut stream, 200, "OK", &cors_headers, body.as_bytes()).await;
        }
        ("GET", p) if p.starts_with("/proxies/") => {
            let encoded = &p["/proxies/".len()..];
            let name = percent_decode(encoded);
            match backend.proxy_by_name_json(&name).await {
                Some(item) => {
                    let body = item.to_string();
                    let _ =
                        write_json_response(&mut stream, 200, "OK", &cors_headers, body.as_bytes())
                            .await;
                }
                None => {
                    let body = json!({ "message": "proxy not found" }).to_string();
                    let _ = write_json_response(
                        &mut stream,
                        404,
                        "Not Found",
                        &cors_headers,
                        body.as_bytes(),
                    )
                    .await;
                }
            }
        }
        ("PUT", p) if p.starts_with("/proxies/") => {
            let group = percent_decode(&p["/proxies/".len()..]);
            let parsed: Result<Value, _> = serde_json::from_slice(&req.body);
            let proxy = parsed
                .ok()
                .and_then(|v| v.get("name").and_then(Value::as_str).map(str::to_owned))
                .unwrap_or_default();
            if proxy.is_empty() {
                let body = json!({ "message": "proxy name is required" }).to_string();
                let _ = write_json_response(
                    &mut stream,
                    400,
                    "Bad Request",
                    &cors_headers,
                    body.as_bytes(),
                )
                .await;
                return;
            }
            match backend.select_proxy(&group, &proxy).await {
                Ok(()) => {
                    let _ = write_http_response(&mut stream, 204, "No Content", &cors_headers, &[])
                        .await;
                }
                Err(err) => {
                    let body = json!({ "message": err.to_string() }).to_string();
                    let _ = write_json_response(
                        &mut stream,
                        400,
                        "Bad Request",
                        &cors_headers,
                        body.as_bytes(),
                    )
                    .await;
                }
            }
        }
        ("GET", "/rules") => {
            let body = json!({ "rules": backend.rules_json().await }).to_string();
            let _ =
                write_json_response(&mut stream, 200, "OK", &cors_headers, body.as_bytes()).await;
        }
        ("GET", "/connections") => {
            if is_ws {
                let interval = stream_interval(&req.query);
                serve_periodic_ws(stream, &req.headers, interval, cancel, move || {
                    let backend = Arc::clone(&backend);
                    async move { backend.connections_json().await }
                })
                .await;
            } else {
                let body = backend.connections_json().await.to_string();
                let _ = write_json_response(&mut stream, 200, "OK", &cors_headers, body.as_bytes())
                    .await;
            }
        }
        ("DELETE", "/connections") => {
            let _ = backend.close_all_connections().await;
            let _ = write_http_response(&mut stream, 204, "No Content", &cors_headers, &[]).await;
        }
        ("DELETE", p) if p.starts_with("/connections/") => {
            let id = percent_decode(&p["/connections/".len()..]);
            let _ = backend.close_connection(&id).await;
            let _ = write_http_response(&mut stream, 204, "No Content", &cors_headers, &[]).await;
        }
        ("GET", "/providers/proxies") => {
            let body = json!({ "providers": backend.proxy_providers_json().await }).to_string();
            let _ =
                write_json_response(&mut stream, 200, "OK", &cors_headers, body.as_bytes()).await;
        }
        ("GET", "/providers/rules") => {
            let body = json!({ "providers": backend.rule_providers_json().await }).to_string();
            let _ =
                write_json_response(&mut stream, 200, "OK", &cors_headers, body.as_bytes()).await;
        }
        ("POST", "/cache/fakeip/flush") => {
            let _ = backend.flush_fake_ip().await;
            let _ = write_http_response(&mut stream, 204, "No Content", &cors_headers, &[]).await;
        }
        ("POST", "/dns/flush") => {
            let _ = backend.clear_dns_cache().await;
            let _ = write_http_response(&mut stream, 204, "No Content", &cors_headers, &[]).await;
        }
        ("GET", "/traffic") => {
            if is_ws {
                let interval = stream_interval(&req.query);
                serve_periodic_ws(stream, &req.headers, interval, cancel, move || {
                    let backend = Arc::clone(&backend);
                    async move {
                        let t = backend.traffic().await;
                        json!({
                            "up": t.upload_speed_bps,
                            "down": t.download_speed_bps,
                        })
                    }
                })
                .await;
            } else {
                let t = backend.traffic().await;
                let body = json!({
                    "up": t.upload_speed_bps,
                    "down": t.download_speed_bps,
                })
                .to_string();
                let _ = write_json_response(&mut stream, 200, "OK", &cors_headers, body.as_bytes())
                    .await;
            }
        }
        ("GET", "/memory") => {
            if is_ws {
                let interval = stream_interval(&req.query);
                serve_periodic_ws(stream, &req.headers, interval, cancel, move || {
                    let backend = Arc::clone(&backend);
                    async move {
                        let inuse = backend.memory_bytes().await;
                        json!({ "inuse": inuse, "oslimit": 0 })
                    }
                })
                .await;
            } else {
                let inuse = backend.memory_bytes().await;
                let body = json!({ "inuse": inuse, "oslimit": 0 }).to_string();
                let _ = write_json_response(&mut stream, 200, "OK", &cors_headers, body.as_bytes())
                    .await;
            }
        }
        ("GET", "/logs") => {
            let min_level = req
                .query
                .get("level")
                .map(|s| LogLevel::parse(s))
                .unwrap_or(LogLevel::Info);
            let rx = backend.subscribe_logs();
            if is_ws {
                serve_logs_ws(stream, &req.headers, min_level, rx, cancel).await;
            } else {
                let body = json!({ "type": min_level.as_str(), "payload": "log stream ready" })
                    .to_string();
                let _ = write_json_response(&mut stream, 200, "OK", &cors_headers, body.as_bytes())
                    .await;
            }
        }
        _ => {
            let body = json!({ "message": "not found" }).to_string();
            let _ = write_json_response(
                &mut stream,
                404,
                "Not Found",
                &cors_headers,
                body.as_bytes(),
            )
            .await;
        }
    }
}

fn authorize_request(secret: &str, req: &ParsedHttpRequest) -> bool {
    if secret.is_empty() {
        return true;
    }
    if (req.method == "GET" || req.method == "HEAD")
        && (req.path == "/" || req.path == "/ui" || req.path.starts_with("/ui/"))
    {
        return true;
    }
    let header_token = req
        .headers
        .get("authorization")
        .and_then(|v| {
            let trimmed = v.trim();
            if trimmed
                .get(..7)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("bearer "))
            {
                Some(trimmed[7..].trim())
            } else {
                None
            }
        })
        .unwrap_or("");
    let token = if !header_token.is_empty() {
        header_token
    } else {
        req.query.get("token").map(String::as_str).unwrap_or("")
    };
    constant_time_eq(token.as_bytes(), secret.as_bytes())
}

fn build_cors_headers(
    cors: &ControllerCorsConfig,
    headers: &BTreeMap<String, String>,
) -> Vec<(String, String)> {
    let Some(origin) = headers.get("origin") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let allow_all =
        cors.allow_origins.is_empty() || cors.allow_origins.iter().any(|item| item == "*");
    if allow_all {
        out.push(("Access-Control-Allow-Origin".to_owned(), "*".to_owned()));
    } else if !origin.contains(['\r', '\n']) && cors.allow_origins.iter().any(|item| item == origin)
    {
        out.push(("Access-Control-Allow-Origin".to_owned(), origin.clone()));
        out.push(("Vary".to_owned(), "Origin".to_owned()));
    }
    out.push((
        "Access-Control-Allow-Methods".to_owned(),
        "GET, POST, PUT, PATCH, DELETE, OPTIONS".to_owned(),
    ));
    out.push((
        "Access-Control-Allow-Headers".to_owned(),
        "Authorization, Content-Type".to_owned(),
    ));
    if cors.allow_private_network
        && headers
            .get("access-control-request-private-network")
            .is_some_and(|v| v == "true")
    {
        out.push((
            "Access-Control-Allow-Private-Network".to_owned(),
            "true".to_owned(),
        ));
    }
    out
}

fn is_websocket_upgrade(headers: &BTreeMap<String, String>) -> bool {
    let upgrade_ws = headers
        .get("upgrade")
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    if !upgrade_ws {
        return false;
    }
    headers.get("connection").is_some_and(|v| {
        v.split(',')
            .any(|part| part.trim().eq_ignore_ascii_case("upgrade"))
    })
}

fn stream_interval(query: &BTreeMap<String, String>) -> Duration {
    let ms = query
        .get("interval")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(1000);
    Duration::from_millis(ms.clamp(100, 60_000))
}

async fn upgrade_websocket(
    stream: &mut TcpStream,
    headers: &BTreeMap<String, String>,
) -> io::Result<()> {
    let Some(key) = headers
        .get("sec-websocket-key")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    else {
        let _ = write_http_response(
            stream,
            400,
            "Bad Request",
            &[],
            b"missing Sec-WebSocket-Key",
        )
        .await;
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "missing Sec-WebSocket-Key",
        ));
    };

    let mut hasher = Sha1::new();
    hasher.update(key.as_bytes());
    hasher.update(WS_ACCEPT_GUID.as_bytes());
    let accept = BASE64_STANDARD.encode(hasher.finalize());

    let response = format!(
        "HTTP/1.1 101 Switching Protocols\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    stream.write_all(response.as_bytes()).await?;
    stream.flush().await
}

async fn write_ws_frame<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    opcode: u8,
    payload: &[u8],
) -> io::Result<()> {
    let mut header = [0u8; 10];
    header[0] = 0x80 | (opcode & 0x0f);
    let len = payload.len();
    let header_len = if len < 126 {
        header[1] = len as u8;
        2
    } else if len <= 0xffff {
        header[1] = 126;
        header[2..4].copy_from_slice(&(len as u16).to_be_bytes());
        4
    } else {
        header[1] = 127;
        header[2..10].copy_from_slice(&(len as u64).to_be_bytes());
        10
    };
    writer.write_all(&header[..header_len]).await?;
    if !payload.is_empty() {
        writer.write_all(payload).await?;
    }
    writer.flush().await
}

async fn write_ws_frame_bounded<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    opcode: u8,
    payload: &[u8],
    write_timeout: Duration,
    cancel: Option<&CancellationToken>,
) -> io::Result<()> {
    match cancel {
        Some(token) => {
            tokio::select! {
                biased;
                () = token.cancelled() => Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled")),
                res = timeout(write_timeout, write_ws_frame(writer, opcode, payload)) => {
                    res.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "websocket write timed out"))?
                }
            }
        }
        None => timeout(write_timeout, write_ws_frame(writer, opcode, payload))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "websocket write timed out"))?,
    }
}

enum ClientWsFrame {
    Ping(Vec<u8>),
    Close,
    Ignore,
    ProtocolError,
}

/// Cancel-safe RFC 6455 client frame reader that preserves partial bytes across
/// `tokio::select!` iterations.
struct WsFrameReader {
    buf: Vec<u8>,
}

impl WsFrameReader {
    fn new() -> Self {
        Self {
            buf: Vec::with_capacity(256),
        }
    }

    fn try_decode(&mut self) -> Option<ClientWsFrame> {
        if self.buf.len() < 2 {
            return None;
        }
        let fin = (self.buf[0] & 0x80) != 0;
        let opcode = self.buf[0] & 0x0f;
        let masked = (self.buf[1] & 0x80) != 0;
        if !masked {
            self.buf.clear();
            return Some(ClientWsFrame::ProtocolError);
        }
        let len_code = self.buf[1] & 0x7f;
        let (payload_len, mask_offset) = if len_code < 126 {
            (u64::from(len_code), 2usize)
        } else if len_code == 126 {
            if self.buf.len() < 4 {
                return None;
            }
            let len = u64::from(u16::from_be_bytes([self.buf[2], self.buf[3]]));
            (len, 4usize)
        } else {
            if self.buf.len() < 10 {
                return None;
            }
            let len = u64::from_be_bytes([
                self.buf[2],
                self.buf[3],
                self.buf[4],
                self.buf[5],
                self.buf[6],
                self.buf[7],
                self.buf[8],
                self.buf[9],
            ]);
            (len, 10usize)
        };

        if payload_len > MAX_WS_PAYLOAD_BYTES as u64
            || (opcode >= 0x8 && (!fin || payload_len > 125))
        {
            self.buf.clear();
            return Some(ClientWsFrame::ProtocolError);
        }

        let total_len = mask_offset + 4 + (payload_len as usize);
        if self.buf.len() < total_len {
            return None;
        }

        let mask_key = [
            self.buf[mask_offset],
            self.buf[mask_offset + 1],
            self.buf[mask_offset + 2],
            self.buf[mask_offset + 3],
        ];
        let payload_start = mask_offset + 4;
        let mut payload = self.buf[payload_start..total_len].to_vec();
        for (i, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask_key[i % 4];
        }
        self.buf.drain(..total_len);

        match opcode {
            0x8 => Some(ClientWsFrame::Close),
            0x9 => Some(ClientWsFrame::Ping(payload)),
            _ => Some(ClientWsFrame::Ignore),
        }
    }

    async fn read_next<R: AsyncReadExt + Unpin>(
        &mut self,
        reader: &mut R,
    ) -> io::Result<ClientWsFrame> {
        loop {
            if let Some(frame) = self.try_decode() {
                return Ok(frame);
            }
            if self.buf.len() >= MAX_WS_READ_BUFFER_BYTES {
                return Ok(ClientWsFrame::ProtocolError);
            }
            // `read_buf` is cancel-safe: if this future is dropped in `tokio::select!`,
            // any bytes already read remain intact inside `self.buf`.
            let n = reader.read_buf(&mut self.buf).await?;
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof"));
            }
        }
    }
}

async fn serve_periodic_ws<F, Fut>(
    mut stream: TcpStream,
    headers: &BTreeMap<String, String>,
    interval_dur: Duration,
    cancel: CancellationToken,
    sample: F,
) where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Value>,
{
    if timeout(HTTP_IO_TIMEOUT, upgrade_websocket(&mut stream, headers))
        .await
        .ok()
        .and_then(Result::ok)
        .is_none()
    {
        return;
    }
    let (mut reader, mut writer) = stream.into_split();
    let mut frame_reader = WsFrameReader::new();

    let first = sample().await.to_string();
    if write_ws_frame_bounded(
        &mut writer,
        0x1,
        first.as_bytes(),
        WS_WRITE_TIMEOUT,
        Some(&cancel),
    )
    .await
    .is_err()
    {
        return;
    }

    let mut ticker = tokio::time::interval(interval_dur);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker.tick().await;

    loop {
        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                let _ = write_ws_frame_bounded(&mut writer, 0x8, &[], WS_CLOSE_TIMEOUT, None).await;
                return;
            }
            frame = frame_reader.read_next(&mut reader) => {
                match frame {
                    Ok(ClientWsFrame::Ping(payload)) => {
                        if write_ws_frame_bounded(&mut writer, 0xA, &payload, WS_WRITE_TIMEOUT, Some(&cancel)).await.is_err() {
                            return;
                        }
                    }
                    Ok(ClientWsFrame::Ignore) => {}
                    Ok(ClientWsFrame::Close | ClientWsFrame::ProtocolError) | Err(_) => {
                        let _ = write_ws_frame_bounded(&mut writer, 0x8, &[], WS_CLOSE_TIMEOUT, None).await;
                        return;
                    }
                }
            }
            _ = ticker.tick() => {
                let payload = sample().await.to_string();
                if write_ws_frame_bounded(&mut writer, 0x1, payload.as_bytes(), WS_WRITE_TIMEOUT, Some(&cancel)).await.is_err() {
                    return;
                }
            }
        }
    }
}

async fn serve_logs_ws(
    mut stream: TcpStream,
    headers: &BTreeMap<String, String>,
    min_level: LogLevel,
    mut rx: broadcast::Receiver<LogRecord>,
    cancel: CancellationToken,
) {
    if timeout(HTTP_IO_TIMEOUT, upgrade_websocket(&mut stream, headers))
        .await
        .ok()
        .and_then(Result::ok)
        .is_none()
    {
        return;
    }
    let (mut reader, mut writer) = stream.into_split();
    let mut frame_reader = WsFrameReader::new();

    loop {
        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                let _ = write_ws_frame_bounded(&mut writer, 0x8, &[], WS_CLOSE_TIMEOUT, None).await;
                return;
            }
            frame = frame_reader.read_next(&mut reader) => {
                match frame {
                    Ok(ClientWsFrame::Ping(payload)) => {
                        if write_ws_frame_bounded(&mut writer, 0xA, &payload, WS_WRITE_TIMEOUT, Some(&cancel)).await.is_err() {
                            return;
                        }
                    }
                    Ok(ClientWsFrame::Ignore) => {}
                    Ok(ClientWsFrame::Close | ClientWsFrame::ProtocolError) | Err(_) => {
                        let _ = write_ws_frame_bounded(&mut writer, 0x8, &[], WS_CLOSE_TIMEOUT, None).await;
                        return;
                    }
                }
            }
            item = rx.recv() => {
                match item {
                    Ok(rec) if rec.level >= min_level => {
                        let body = json!({
                            "type": rec.level.as_str(),
                            "payload": rec.payload,
                        })
                        .to_string();
                        if write_ws_frame_bounded(&mut writer, 0x1, body.as_bytes(), WS_WRITE_TIMEOUT, Some(&cancel)).await.is_err() {
                            return;
                        }
                    }
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => {
                        let _ = write_ws_frame_bounded(&mut writer, 0x8, &[], WS_CLOSE_TIMEOUT, None).await;
                        return;
                    }
                }
            }
        }
    }
}

async fn read_http_request(stream: &mut TcpStream) -> io::Result<Option<ParsedHttpRequest>> {
    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 1024];
    let header_end = loop {
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
        if buf.len() >= MAX_HTTP_HEADER_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "HTTP header too large",
            ));
        }
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&tmp[..n]);
    };

    let header_text = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = header_text.split("\r\n");
    let Some(request_line) = lines.next() else {
        return Ok(None);
    };
    let mut parts = request_line.split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
        return Ok(None);
    };

    let (path, query) = split_path_and_query(target);
    let mut headers = BTreeMap::new();
    for line in lines {
        if line.contains(['\r', '\n']) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid HTTP header line",
            ));
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }

    let content_length = match headers.get("content-length") {
        None => 0usize,
        Some(raw) => raw.parse::<usize>().map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "invalid Content-Length header")
        })?,
    };
    if content_length > MAX_HTTP_BODY_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "HTTP body too large",
        ));
    }

    let mut body = buf[header_end + 4..].to_vec();
    if body.len() > content_length {
        body.truncate(content_length);
    }
    while body.len() < content_length {
        let need = content_length - body.len();
        let mut chunk = vec![0u8; need.min(4096)];
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated HTTP request body",
            ));
        }
        body.extend_from_slice(&chunk[..n]);
    }

    Ok(Some(ParsedHttpRequest {
        method: method.to_owned(),
        path,
        query,
        headers,
        body,
    }))
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn split_path_and_query(target: &str) -> (String, BTreeMap<String, String>) {
    let Some((path, raw_query)) = target.split_once('?') else {
        return (target.to_owned(), BTreeMap::new());
    };
    let mut query = BTreeMap::new();
    for pair in raw_query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        query.insert(percent_decode(k), percent_decode(v));
    }
    (path.to_owned(), query)
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

async fn write_json_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    extra_headers: &[(String, String)],
    body: &[u8],
) -> io::Result<()> {
    let mut headers = extra_headers.to_vec();
    headers.push((
        "Content-Type".to_owned(),
        "application/json; charset=utf-8".to_owned(),
    ));
    write_http_response(stream, status, reason, &headers, body).await
}

async fn write_http_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> io::Result<()> {
    let mut out = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in headers {
        out.push_str(k);
        out.push_str(": ");
        out.push_str(v);
        out.push_str("\r\n");
    }
    out.push_str("\r\n");
    timeout(HTTP_IO_TIMEOUT, async {
        stream.write_all(out.as_bytes()).await?;
        if !body.is_empty() {
            stream.write_all(body).await?;
        }
        stream.flush().await
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "HTTP response write timed out"))?
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use async_trait::async_trait;
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
    use serde_json::{Value, json};
    use sha1::{Digest, Sha1};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio::sync::broadcast;

    use super::{
        ControllerBackend, ControllerConfig, ControllerCorsConfig, EmbeddedController,
        WS_ACCEPT_GUID,
    };
    use crate::{EngineError, LogLevel, LogRecord, TrafficSnapshot};

    struct StubControllerBackend {
        logs: broadcast::Sender<LogRecord>,
    }

    impl StubControllerBackend {
        fn new() -> Self {
            let (logs, _) = broadcast::channel(32);
            Self { logs }
        }
    }

    #[async_trait]
    impl ControllerBackend for StubControllerBackend {
        async fn version(&self) -> String {
            "0.1.1-test".to_owned()
        }

        async fn configs_json(&self) -> Value {
            json!({ "mode": "rule", "mixed-port": 7890 })
        }

        async fn proxies_json(&self) -> Value {
            json!({ "DIRECT": { "name": "DIRECT", "type": "Direct" } })
        }

        async fn proxy_by_name_json(&self, name: &str) -> Option<Value> {
            (name == "DIRECT").then(|| json!({ "name": "DIRECT", "type": "Direct" }))
        }

        async fn select_proxy(&self, _group: &str, _proxy: &str) -> Result<(), EngineError> {
            Ok(())
        }

        async fn rules_json(&self) -> Value {
            json!([{ "type": "MATCH", "payload": "", "proxy": "DIRECT" }])
        }

        async fn connections_json(&self) -> Value {
            json!({ "downloadTotal": 100, "uploadTotal": 50, "connections": [], "memory": 4096 })
        }

        async fn close_all_connections(&self) -> Result<(), EngineError> {
            Ok(())
        }

        async fn close_connection(&self, _id: &str) -> Result<(), EngineError> {
            Ok(())
        }

        async fn proxy_providers_json(&self) -> Value {
            json!({})
        }

        async fn rule_providers_json(&self) -> Value {
            json!({})
        }

        async fn flush_fake_ip(&self) -> Result<(), EngineError> {
            Ok(())
        }

        async fn clear_dns_cache(&self) -> Result<(), EngineError> {
            Ok(())
        }

        async fn traffic(&self) -> TrafficSnapshot {
            TrafficSnapshot {
                upload_bytes: 50,
                download_bytes: 100,
                upload_speed_bps: 12,
                download_speed_bps: 34,
                active_connections: 1,
            }
        }

        async fn memory_bytes(&self) -> u64 {
            4096
        }

        fn subscribe_logs(&self) -> broadcast::Receiver<LogRecord> {
            self.logs.subscribe()
        }
    }

    async fn http_get(addr: std::net::SocketAddr, path: &str, auth: Option<&str>) -> String {
        let mut s = TcpStream::connect(addr).await.unwrap();
        let mut req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n");
        if let Some(token) = auth {
            req.push_str(&format!("Authorization: Bearer {token}\r\n"));
        }
        req.push_str("\r\n");
        s.write_all(req.as_bytes()).await.unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        out
    }

    #[tokio::test]
    async fn controller_enforces_secret_serves_rest_and_closes_ws_on_stop() {
        let backend = Arc::new(StubControllerBackend::new());
        let controller = EmbeddedController::start(
            ControllerConfig {
                external_controller: "127.0.0.1:0".to_owned(),
                secret: "top-secret".to_owned(),
                cors: ControllerCorsConfig::default(),
            },
            backend.clone(),
        )
        .await
        .unwrap();

        let unauth = http_get(controller.addr(), "/configs", None).await;
        assert!(unauth.starts_with("HTTP/1.1 401"));

        let ok = http_get(controller.addr(), "/configs", Some("top-secret")).await;
        assert!(ok.starts_with("HTTP/1.1 200"));
        assert!(ok.contains("\"mode\":\"rule\""));

        let rules = http_get(controller.addr(), "/rules?token=top-secret", None).await;
        assert!(rules.starts_with("HTTP/1.1 200"));
        assert!(rules.contains("MATCH"));

        // Upgrade WebSocket to /traffic and verify RFC 6455 frame + clean close on stop().
        let mut ws = TcpStream::connect(controller.addr()).await.unwrap();
        let ws_key = BASE64_STANDARD.encode(b"the sample nonce");
        let mut expected_hasher = Sha1::new();
        expected_hasher.update(ws_key.as_bytes());
        expected_hasher.update(WS_ACCEPT_GUID.as_bytes());
        let expected_accept = BASE64_STANDARD.encode(expected_hasher.finalize());
        let upgrade = format!(
            "GET /traffic?token=top-secret&interval=100 HTTP/1.1\r\n\
            Host: localhost\r\n\
            Upgrade: websocket\r\n\
            Connection: Upgrade\r\n\
            Sec-WebSocket-Key: {ws_key}\r\n\
            Sec-WebSocket-Version: 13\r\n\r\n"
        );
        ws.write_all(upgrade.as_bytes()).await.unwrap();

        let mut buf = [0u8; 512];
        let n = tokio::time::timeout(Duration::from_secs(2), ws.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        let response = String::from_utf8_lossy(&buf[..n]);
        assert!(response.contains("101 Switching Protocols"));
        assert!(response.contains(&format!("Sec-WebSocket-Accept: {expected_accept}")));

        // Emit a log line and verify controller stop closes the active WebSocket cleanly.
        let _ = backend.logs.send(LogRecord {
            level: LogLevel::Info,
            payload: "hello".to_owned(),
        });

        controller.stop().await;

        let mut tail = [0u8; 128];
        let closed_or_close_frame = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match ws.read(&mut tail).await {
                    Ok(0) | Err(_) => break true,
                    Ok(_) => {}
                }
            }
        })
        .await
        .unwrap();
        assert!(closed_or_close_frame);
    }

    #[tokio::test]
    async fn ws_survives_fragmented_client_ping_across_ticks_and_accepts_lowercase_bearer() {
        let backend = Arc::new(StubControllerBackend::new());
        let controller = EmbeddedController::start(
            ControllerConfig {
                external_controller: "127.0.0.1:0".to_owned(),
                secret: "top-secret".to_owned(),
                cors: ControllerCorsConfig::default(),
            },
            backend,
        )
        .await
        .unwrap();

        // Lowercase `bearer` scheme must be accepted per RFC 6750.
        let mut s = TcpStream::connect(controller.addr()).await.unwrap();
        s.write_all(
            b"GET /version HTTP/1.1\r\nHost: localhost\r\nAuthorization: bearer top-secret\r\n\r\n",
        )
        .await
        .unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).await.unwrap();
        assert!(resp.starts_with("HTTP/1.1 200"), "got: {resp}");

        // Upgrade WebSocket to /traffic with 100ms tick interval.
        let mut ws = TcpStream::connect(controller.addr()).await.unwrap();
        let ws_key = BASE64_STANDARD.encode(b"fragmented-nonce");
        let upgrade = format!(
            "GET /traffic?token=top-secret&interval=100 HTTP/1.1\r\n\
            Host: localhost\r\n\
            Upgrade: websocket\r\n\
            Connection: Upgrade\r\n\
            Sec-WebSocket-Key: {ws_key}\r\n\
            Sec-WebSocket-Version: 13\r\n\r\n"
        );
        ws.write_all(upgrade.as_bytes()).await.unwrap();

        // Read HTTP 101 headers first.
        let mut raw = Vec::new();
        let mut tmp = [0u8; 256];
        let hdr_end = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let n = ws.read(&mut tmp).await.unwrap();
                assert!(n > 0);
                raw.extend_from_slice(&tmp[..n]);
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            }
        })
        .await
        .unwrap();
        assert!(String::from_utf8_lossy(&raw[..hdr_end]).contains("101 Switching Protocols"));

        // Send a masked RFC 6455 Ping frame ("hi") split across multiple 100ms server ticks.
        let mask = [0x11u8, 0x22, 0x33, 0x44];
        let ping_frame = [
            0x89u8,
            0x82,
            mask[0],
            mask[1],
            mask[2],
            mask[3],
            b'h' ^ mask[0],
            b'i' ^ mask[1],
        ];
        ws.write_all(&ping_frame[..3]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(160)).await;
        ws.write_all(&ping_frame[3..]).await.unwrap();

        // Read frames until we see the Pong (opcode 0xA, payload "hi").
        let mut ws_buf = raw[hdr_end..].to_vec();
        let got_pong = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let mut offset = 0usize;
                while ws_buf.len() >= offset + 2 {
                    let opcode = ws_buf[offset] & 0x0f;
                    let len = usize::from(ws_buf[offset + 1] & 0x7f);
                    if len < 126 && ws_buf.len() >= offset + 2 + len {
                        let payload = &ws_buf[offset + 2..offset + 2 + len];
                        if opcode == 0xA && payload == b"hi" {
                            return true;
                        }
                        offset += 2 + len;
                    } else {
                        break;
                    }
                }
                if offset > 0 {
                    ws_buf.drain(..offset);
                }
                let n = ws.read(&mut tmp).await.unwrap();
                if n == 0 {
                    return false;
                }
                ws_buf.extend_from_slice(&tmp[..n]);
            }
        })
        .await
        .unwrap();
        assert!(got_pong, "expected Pong frame after fragmented Ping");

        controller.stop().await;
    }

    #[tokio::test]
    async fn controller_rejects_multibyte_authorization_header_without_panic() {
        let backend = Arc::new(StubControllerBackend::new());
        let controller = EmbeddedController::start(
            ControllerConfig {
                external_controller: "127.0.0.1:0".to_owned(),
                secret: "top-secret".to_owned(),
                cors: ControllerCorsConfig::default(),
            },
            backend,
        )
        .await
        .unwrap();

        // "aaaaaaé" is 8 UTF-8 bytes with 'é' straddling byte index 7.
        let mut s = TcpStream::connect(controller.addr()).await.unwrap();
        s.write_all(
            "GET /version HTTP/1.1\r\nHost: localhost\r\nAuthorization: aaaaaaé\r\n\r\n".as_bytes(),
        )
        .await
        .unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).await.unwrap();
        assert!(resp.starts_with("HTTP/1.1 401"), "got: {resp}");

        controller.stop().await;
    }
}
