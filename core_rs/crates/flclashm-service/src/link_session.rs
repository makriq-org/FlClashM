//! Temporary LAN HTTP link receiver (`linkSession.start/get/stop`).
//!
//! Direct port of Go `core/backend/service/link_session.go`.
//! Opens an ephemeral TCP/HTTP listener with a 256-bit capability token and
//! automatic 2-minute expiration. Never imports links automatically.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use chrono::{DateTime, Utc};
use flclashm_api::LinkSession;
use url::{Url, form_urlencoded};

use crate::store::{lock_unpoisoned, random_hex};

/// Default link session lifetime (2 minutes).
pub const DEFAULT_LINK_SESSION_TTL: Duration = Duration::from_secs(120);

const MAX_HEADER_BYTES: usize = 4096;
const MAX_BODY_BYTES: usize = 20 << 10;
const MAX_LINK_BYTES: usize = 16_384;

const ALLOWED_SCHEMES: [&str; 14] = [
    "http",
    "https",
    "ss",
    "ssr",
    "vmess",
    "vless",
    "trojan",
    "hysteria",
    "hysteria2",
    "hy2",
    "tuic",
    "socks",
    "socks5",
    "wireguard",
];

const FORM_HTML: &str = r#"<!doctype html><meta name="viewport" content="width=device-width"><title>FlClashM</title><h1>FlClashM</h1><form method="post"><label>Subscription or proxy link <input name="link" type="text" maxlength="16384" required></label><button>Send</button></form>"#;

/// Optional configuration for [`LinkSessionManager`] (used by tests to bind loopback or shorten TTL).
#[derive(Clone, Debug)]
pub struct LinkSessionConfig {
    pub bind_ip: Option<Ipv4Addr>,
    pub ttl: Duration,
}

impl Default for LinkSessionConfig {
    fn default() -> Self {
        Self {
            bind_ip: None,
            ttl: DEFAULT_LINK_SESSION_TTL,
        }
    }
}

struct ActiveSession {
    token: String,
    url: String,
    host_header: String,
    pending: Option<String>,
    expires: DateTime<Utc>,
    stop_flag: Arc<AtomicBool>,
    addr: SocketAddr,
}

/// Manages at most one active ephemeral LAN link receiver session.
pub struct LinkSessionManager {
    config: LinkSessionConfig,
    inner: Arc<Mutex<Option<ActiveSession>>>,
}

impl LinkSessionManager {
    pub fn new(config: LinkSessionConfig) -> Self {
        Self {
            config,
            inner: Arc::new(Mutex::new(None)),
        }
    }

    /// Starts a fresh link session, closing any previous session first.
    pub fn start(&self) -> Result<LinkSession, String> {
        let mut guard = lock_unpoisoned(&self.inner);
        close_active(&mut guard);

        let bind_ip = match self.config.bind_ip {
            Some(ip) => ip,
            None => {
                discover_private_lan_ipv4().ok_or_else(|| "local network unavailable".to_owned())?
            }
        };
        let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(bind_ip), 0))
            .map_err(|err| format!("failed to bind link session: {err}"))?;
        let local_addr = listener
            .local_addr()
            .map_err(|err| format!("failed to inspect listener addr: {err}"))?;
        listener
            .set_nonblocking(true)
            .map_err(|err| format!("failed to configure listener: {err}"))?;

        let token = random_hex(32).map_err(|err| err.to_string())?;
        let ttl_chrono = chrono::Duration::from_std(self.config.ttl)
            .unwrap_or_else(|_| chrono::Duration::seconds(120));
        let expires = Utc::now() + ttl_chrono;
        let host_header = local_addr.to_string();
        let url = format!("http://{host_header}/{token}");
        let stop_flag = Arc::new(AtomicBool::new(false));

        let session = ActiveSession {
            token: token.clone(),
            url: url.clone(),
            host_header,
            pending: None,
            expires,
            stop_flag: Arc::clone(&stop_flag),
            addr: local_addr,
        };
        *guard = Some(session);

        let shared = Arc::clone(&self.inner);
        let token_for_thread = token.clone();
        let ttl = self.config.ttl;
        let _ = thread::Builder::new()
            .name("flclashm-link-session".to_owned())
            .spawn(move || {
                serve_loop(listener, shared, token_for_thread, stop_flag, ttl);
            });

        Ok(LinkSession {
            session_id: token,
            url,
            link: None,
            expires_at: expires.to_rfc3339(),
        })
    }

    /// Reads the state of an active session matching `session_id`.
    pub fn get(&self, session_id: &str) -> Result<LinkSession, String> {
        let mut guard = lock_unpoisoned(&self.inner);
        let now = Utc::now();
        if let Some(active) = guard.as_ref()
            && now >= active.expires
        {
            close_active(&mut guard);
        }
        let Some(active) = guard.as_ref() else {
            return Err("link session expired".to_owned());
        };
        if session_id.is_empty()
            || !constant_time_eq(active.token.as_bytes(), session_id.as_bytes())
        {
            return Err("link session expired".to_owned());
        }
        Ok(LinkSession {
            session_id: active.token.clone(),
            url: active.url.clone(),
            link: active.pending.clone(),
            expires_at: active.expires.to_rfc3339(),
        })
    }

    /// Stops the active session if its ID matches `session_id`.
    pub fn stop_id(&self, session_id: &str) {
        let mut guard = lock_unpoisoned(&self.inner);
        if let Some(active) = guard.as_ref()
            && !session_id.is_empty()
            && constant_time_eq(active.token.as_bytes(), session_id.as_bytes())
        {
            close_active(&mut guard);
        }
    }

    /// Unconditionally stops any active session (called on backend close / data reset).
    pub fn close(&self) {
        let mut guard = lock_unpoisoned(&self.inner);
        close_active(&mut guard);
    }
}

impl Drop for LinkSessionManager {
    fn drop(&mut self) {
        self.close();
    }
}

fn close_active(slot: &mut Option<ActiveSession>) {
    if let Some(active) = slot.take() {
        active.stop_flag.store(true, Ordering::SeqCst);
        // Nudge listener if needed (non-blocking loop wakes quickly either way).
        let _ = TcpStream::connect_timeout(&active.addr, Duration::from_millis(20));
    }
}

fn serve_loop(
    listener: TcpListener,
    shared: Arc<Mutex<Option<ActiveSession>>>,
    token: String,
    stop_flag: Arc<AtomicBool>,
    ttl: Duration,
) {
    let deadline = std::time::Instant::now() + ttl;
    while !stop_flag.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
        match listener.accept() {
            Ok((stream, _)) => {
                if stop_flag.load(Ordering::SeqCst) {
                    break;
                }
                let _ = handle_connection(stream, &shared, &token);
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(15));
            }
            Err(_) => break,
        }
    }
    let mut guard = lock_unpoisoned(&shared);
    if guard
        .as_ref()
        .is_some_and(|a| constant_time_eq(a.token.as_bytes(), token.as_bytes()))
    {
        guard.take();
    }
}

fn handle_connection(
    mut stream: TcpStream,
    shared: &Arc<Mutex<Option<ActiveSession>>>,
    expected_token: &str,
) -> std::io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;

    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    let mut total_hdr = 0usize;
    let n = reader.read_line(&mut request_line)?;
    total_hdr += n;
    if n == 0 || total_hdr > MAX_HEADER_BYTES {
        return Ok(());
    }
    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 2 {
        return write_response(
            &mut stream,
            400,
            "Bad Request",
            "text/plain; charset=utf-8",
            "Invalid request",
            &[],
        );
    }
    let method = parts[0];
    let raw_target = parts[1];
    let path = raw_target.split('?').next().unwrap_or(raw_target);

    let mut host = String::new();
    let mut origin = String::new();
    let mut content_length: usize = 0;

    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line)?;
        total_hdr = total_hdr.saturating_add(read);
        if total_hdr > MAX_HEADER_BYTES {
            return write_response(
                &mut stream,
                431,
                "Request Header Fields Too Large",
                "text/plain; charset=utf-8",
                "Headers too large",
                &[],
            );
        }
        if read == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            match key.as_str() {
                "host" => host = val.to_owned(),
                "origin" => origin = val.to_owned(),
                "content-length" => {
                    content_length = val.parse::<usize>().unwrap_or(MAX_BODY_BYTES + 1);
                }
                _ => {}
            }
        }
    }

    let mut guard = lock_unpoisoned(shared);
    let now = Utc::now();
    let Some(active) = guard.as_mut() else {
        return write_response(
            &mut stream,
            404,
            "Not Found",
            "text/plain; charset=utf-8",
            "Not found",
            &[],
        );
    };
    let expected_path = format!("/{expected_token}");
    if !constant_time_eq(active.token.as_bytes(), expected_token.as_bytes())
        || !constant_time_eq(path.as_bytes(), expected_path.as_bytes())
        || now >= active.expires
    {
        return write_response(
            &mut stream,
            404,
            "Not Found",
            "text/plain; charset=utf-8",
            "Not found",
            &[],
        );
    }
    if host != active.host_header {
        return write_response(
            &mut stream,
            400,
            "Bad Request",
            "text/plain; charset=utf-8",
            "Invalid host",
            &[],
        );
    }
    if !origin.is_empty() && origin != format!("http://{host}") {
        return write_response(
            &mut stream,
            403,
            "Forbidden",
            "text/plain; charset=utf-8",
            "Invalid origin",
            &[],
        );
    }

    match method {
        "GET" => write_response(
            &mut stream,
            200,
            "OK",
            "text/html; charset=utf-8",
            FORM_HTML,
            &[],
        ),
        "POST" => {
            if active.pending.is_some() {
                return write_response(
                    &mut stream,
                    409,
                    "Conflict",
                    "text/plain; charset=utf-8",
                    "Already received",
                    &[],
                );
            }
            if content_length > MAX_BODY_BYTES {
                return write_response(
                    &mut stream,
                    400,
                    "Bad Request",
                    "text/plain; charset=utf-8",
                    "Invalid request",
                    &[],
                );
            }
            let mut body = vec![0u8; content_length];
            if content_length > 0 && reader.read_exact(&mut body).is_err() {
                return write_response(
                    &mut stream,
                    400,
                    "Bad Request",
                    "text/plain; charset=utf-8",
                    "Invalid request",
                    &[],
                );
            }
            let link = form_urlencoded::parse(&body)
                .find(|(k, _)| k == "link")
                .map(|(_, v)| v.trim().to_owned())
                .unwrap_or_default();
            if link.is_empty()
                || link.len() > MAX_LINK_BYTES
                || link.chars().any(|c| matches!(c, '\r' | '\n' | '\0'))
            {
                return write_response(
                    &mut stream,
                    400,
                    "Bad Request",
                    "text/plain; charset=utf-8",
                    "Invalid link",
                    &[],
                );
            }
            let Ok(parsed) = Url::parse(&link) else {
                return write_response(
                    &mut stream,
                    400,
                    "Bad Request",
                    "text/plain; charset=utf-8",
                    "Invalid link",
                    &[],
                );
            };
            if !ALLOWED_SCHEMES.contains(&parsed.scheme().to_ascii_lowercase().as_str()) {
                return write_response(
                    &mut stream,
                    400,
                    "Bad Request",
                    "text/plain; charset=utf-8",
                    "Unsupported link",
                    &[],
                );
            }
            write_response(
                &mut stream,
                200,
                "OK",
                "text/plain; charset=utf-8",
                "Received. Confirm import on the TV.",
                &[],
            )?;
            stream.flush()?;
            active.pending = Some(link);
            Ok(())
        }
        _ => write_response(
            &mut stream,
            405,
            "Method Not Allowed",
            "text/plain; charset=utf-8",
            "Method not allowed",
            &[("Allow", "GET, POST")],
        ),
    }
}

fn write_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &str,
    extra_headers: &[(&str, &str)],
) -> std::io::Result<()> {
    let mut header = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Cache-Control: no-store\r\n\
         Referrer-Policy: no-referrer\r\n\
         Content-Security-Policy: default-src 'none'; form-action 'self'; frame-ancestors 'none'\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        header.push_str(&format!("{k}: {v}\r\n"));
    }
    header.push_str("\r\n");
    stream.write_all(header.as_bytes())?;
    stream.write_all(body.as_bytes())?;
    stream.flush()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Discovers a private IPv4 LAN address via a non-sending UDP route probe (portable, no libc).
fn discover_private_lan_ipv4() -> Option<Ipv4Addr> {
    for target in [
        "192.168.0.1:80",
        "10.0.0.1:80",
        "172.16.0.1:80",
        "1.1.1.1:80",
    ] {
        if let Ok(sock) = UdpSocket::bind("0.0.0.0:0")
            && sock.connect(target).is_ok()
            && let Ok(SocketAddr::V4(v4)) = sock.local_addr()
        {
            let ip = *v4.ip();
            if ip.is_private() && !ip.is_loopback() && !ip.is_link_local() {
                return Some(ip);
            }
        }
    }
    None
}
