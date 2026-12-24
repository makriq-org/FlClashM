//! Temporary LAN HTTP link receiver (`linkSession.start/get/stop`).
//!
//! Direct port of Go `core/backend/service/link_session.go`.
//! Opens an ephemeral TCP/HTTP listener with a 256-bit capability token and
//! automatic 2-minute expiration. Never imports links automatically.

use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use flclashm_api::LinkSession;
use url::{Url, form_urlencoded};

use crate::store::{lock_unpoisoned, random_hex};

/// Default link session lifetime (2 minutes).
pub const DEFAULT_LINK_SESSION_TTL: Duration = Duration::from_secs(120);

/// Default overall per-request wall-clock deadline (5 seconds).
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

const MAX_HEADER_BYTES: usize = 4096;
const MAX_BODY_BYTES: usize = 20 << 10;
const MAX_LINK_BYTES: usize = 16_384;
const MAX_CONCURRENT_CONNECTIONS: usize = 8;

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
    pub request_timeout: Duration,
}

impl Default for LinkSessionConfig {
    fn default() -> Self {
        Self {
            bind_ip: None,
            ttl: DEFAULT_LINK_SESSION_TTL,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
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
        let request_timeout = if self.config.request_timeout.is_zero() {
            DEFAULT_REQUEST_TIMEOUT
        } else {
            self.config.request_timeout
        };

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
        if let Err(err) = thread::Builder::new()
            .name("flclashm-link-session".to_owned())
            .spawn(move || {
                serve_loop(
                    listener,
                    shared,
                    token_for_thread,
                    stop_flag,
                    ttl,
                    request_timeout,
                );
            })
        {
            guard.take();
            return Err(format!("failed to start link session worker: {err}"));
        }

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

struct ActiveConnPermit {
    counter: Arc<AtomicUsize>,
}

impl Drop for ActiveConnPermit {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

fn try_acquire_conn_permit(counter: &Arc<AtomicUsize>) -> Option<ActiveConnPermit> {
    let mut current = counter.load(Ordering::Acquire);
    loop {
        if current >= MAX_CONCURRENT_CONNECTIONS {
            return None;
        }
        match counter.compare_exchange_weak(
            current,
            current + 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => {
                return Some(ActiveConnPermit {
                    counter: Arc::clone(counter),
                });
            }
            Err(observed) => current = observed,
        }
    }
}

fn serve_loop(
    listener: TcpListener,
    shared: Arc<Mutex<Option<ActiveSession>>>,
    token: String,
    stop_flag: Arc<AtomicBool>,
    ttl: Duration,
    request_timeout: Duration,
) {
    let deadline = Instant::now() + ttl;
    let active_conns = Arc::new(AtomicUsize::new(0));
    while !stop_flag.load(Ordering::SeqCst) && Instant::now() < deadline {
        match listener.accept() {
            Ok((mut stream, _)) => {
                if stop_flag.load(Ordering::SeqCst) {
                    break;
                }
                let Some(permit) = try_acquire_conn_permit(&active_conns) else {
                    let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
                    let _ = write_response(
                        &mut stream,
                        503,
                        "Service Unavailable",
                        "text/plain; charset=utf-8",
                        "Too many concurrent connections",
                        &[],
                    );
                    continue;
                };
                let shared_conn = Arc::clone(&shared);
                let token_conn = token.clone();
                let spawn_res = thread::Builder::new()
                    .name("flclashm-link-conn".to_owned())
                    .spawn(move || {
                        let _permit = permit;
                        let _ =
                            handle_connection(stream, &shared_conn, &token_conn, request_timeout);
                    });
                if spawn_res.is_err() {
                    // `permit` was moved into closure and dropped on Err, releasing slot.
                }
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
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

enum ReadLineOutcome {
    Line(usize),
    TooLarge,
    TimedOut,
}

fn read_bounded_line_with_deadline(
    reader: &mut BufReader<TcpStream>,
    out: &mut String,
    max_bytes: usize,
    deadline: Instant,
) -> std::io::Result<ReadLineOutcome> {
    out.clear();
    let mut raw = Vec::new();
    loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Ok(ReadLineOutcome::TimedOut);
        };
        if remaining.is_zero() {
            return Ok(ReadLineOutcome::TimedOut);
        }
        reader.get_ref().set_read_timeout(Some(remaining))?;
        let available = match reader.fill_buf() {
            Ok(buf) => buf,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) if matches!(err.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
                return Ok(ReadLineOutcome::TimedOut);
            }
            Err(err) => return Err(err),
        };
        if available.is_empty() {
            break;
        }
        let budget = max_bytes.saturating_sub(raw.len());
        if budget == 0 {
            return Ok(ReadLineOutcome::TooLarge);
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let line_chunk = pos + 1;
            if line_chunk > budget {
                reader.consume(budget);
                return Ok(ReadLineOutcome::TooLarge);
            }
            raw.extend_from_slice(&available[..line_chunk]);
            reader.consume(line_chunk);
            break;
        }
        if available.len() > budget {
            reader.consume(budget);
            return Ok(ReadLineOutcome::TooLarge);
        }
        let take_len = available.len();
        raw.extend_from_slice(&available[..take_len]);
        reader.consume(take_len);
        if raw.len() >= max_bytes {
            return Ok(ReadLineOutcome::TooLarge);
        }
    }
    *out = String::from_utf8(raw)
        .map_err(|_| std::io::Error::new(ErrorKind::InvalidData, "non-UTF-8 HTTP header"))?;
    Ok(ReadLineOutcome::Line(out.len()))
}

fn read_exact_with_deadline(
    reader: &mut BufReader<TcpStream>,
    buf: &mut [u8],
    deadline: Instant,
) -> std::io::Result<bool> {
    let mut offset = 0usize;
    while offset < buf.len() {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Ok(false);
        };
        if remaining.is_zero() {
            return Ok(false);
        }
        reader.get_ref().set_read_timeout(Some(remaining))?;
        match reader.read(&mut buf[offset..]) {
            Ok(0) => return Ok(false),
            Ok(n) => offset += n,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) if matches!(err.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
                return Ok(false);
            }
            Err(err) => return Err(err),
        }
    }
    Ok(true)
}

fn handle_connection(
    mut stream: TcpStream,
    shared: &Arc<Mutex<Option<ActiveSession>>>,
    expected_token: &str,
    request_timeout: Duration,
) -> std::io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_write_timeout(Some(request_timeout))?;

    let request_deadline = Instant::now() + request_timeout;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    let mut total_hdr = 0usize;

    match read_bounded_line_with_deadline(
        &mut reader,
        &mut request_line,
        MAX_HEADER_BYTES + 1,
        request_deadline,
    )? {
        ReadLineOutcome::Line(0) => return Ok(()),
        ReadLineOutcome::Line(n) => {
            total_hdr += n;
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
        }
        ReadLineOutcome::TooLarge => {
            return write_response(
                &mut stream,
                431,
                "Request Header Fields Too Large",
                "text/plain; charset=utf-8",
                "Headers too large",
                &[],
            );
        }
        ReadLineOutcome::TimedOut => {
            return write_response(
                &mut stream,
                408,
                "Request Timeout",
                "text/plain; charset=utf-8",
                "Request timeout",
                &[],
            );
        }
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
    let method = parts[0].to_owned();
    let raw_target = parts[1];
    let path = raw_target
        .split('?')
        .next()
        .unwrap_or(raw_target)
        .to_owned();

    let mut host = String::new();
    let mut origin = String::new();
    let mut content_length: usize = 0;

    loop {
        let remaining_budget = MAX_HEADER_BYTES.saturating_sub(total_hdr) + 1;
        let mut line = String::new();
        let read = match read_bounded_line_with_deadline(
            &mut reader,
            &mut line,
            remaining_budget,
            request_deadline,
        )? {
            ReadLineOutcome::Line(n) => n,
            ReadLineOutcome::TooLarge => {
                return write_response(
                    &mut stream,
                    431,
                    "Request Header Fields Too Large",
                    "text/plain; charset=utf-8",
                    "Headers too large",
                    &[],
                );
            }
            ReadLineOutcome::TimedOut => {
                return write_response(
                    &mut stream,
                    408,
                    "Request Timeout",
                    "text/plain; charset=utf-8",
                    "Request timeout",
                    &[],
                );
            }
        };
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

    // Validate request headers and session state under a brief lock, then release the
    // mutex before performing any blocking body read or socket response write.
    let expected_path = format!("/{expected_token}");
    let precheck: Result<(), (u16, &'static str, &'static str)> = {
        let guard = lock_unpoisoned(shared);
        let now = Utc::now();
        match guard.as_ref() {
            None => Err((404, "Not Found", "Not found")),
            Some(active)
                if !constant_time_eq(active.token.as_bytes(), expected_token.as_bytes())
                    || !constant_time_eq(path.as_bytes(), expected_path.as_bytes())
                    || now >= active.expires =>
            {
                Err((404, "Not Found", "Not found"))
            }
            Some(active) if host != active.host_header => Err((400, "Bad Request", "Invalid host")),
            Some(_) if !origin.is_empty() && origin != format!("http://{host}") => {
                Err((403, "Forbidden", "Invalid origin"))
            }
            Some(active) if method == "POST" && active.pending.is_some() => {
                Err((409, "Conflict", "Already received"))
            }
            Some(_) => Ok(()),
        }
    };

    if let Err((status, reason, body)) = precheck {
        return write_response(
            &mut stream,
            status,
            reason,
            "text/plain; charset=utf-8",
            body,
            &[],
        );
    }

    match method.as_str() {
        "GET" => write_response(
            &mut stream,
            200,
            "OK",
            "text/html; charset=utf-8",
            FORM_HTML,
            &[],
        ),
        "POST" => {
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
            if content_length > 0
                && !read_exact_with_deadline(&mut reader, &mut body, request_deadline)?
            {
                let (status, reason, msg) = if Instant::now() >= request_deadline {
                    (408, "Request Timeout", "Request timeout")
                } else {
                    (400, "Bad Request", "Invalid request")
                };
                return write_response(
                    &mut stream,
                    status,
                    reason,
                    "text/plain; charset=utf-8",
                    msg,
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

            // Re-acquire lock to verify session is still active, unexpired, and unoccupied
            // before recording `pending` and acknowledging 200 OK.
            let commit: Result<(), (u16, &'static str, &'static str)> = {
                let mut guard = lock_unpoisoned(shared);
                let now = Utc::now();
                match guard.as_mut() {
                    None => Err((404, "Not Found", "Not found")),
                    Some(active)
                        if !constant_time_eq(
                            active.token.as_bytes(),
                            expected_token.as_bytes(),
                        ) || now >= active.expires =>
                    {
                        Err((404, "Not Found", "Not found"))
                    }
                    Some(active) if active.pending.is_some() => {
                        Err((409, "Conflict", "Already received"))
                    }
                    Some(active) => {
                        active.pending = Some(link);
                        Ok(())
                    }
                }
            };
            if let Err((status, reason, msg)) = commit {
                return write_response(
                    &mut stream,
                    status,
                    reason,
                    "text/plain; charset=utf-8",
                    msg,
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
            stream.flush()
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

fn discover_private_lan_ipv4() -> Option<Ipv4Addr> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    let _ = sock.connect("192.0.2.1:80");
    if let Ok(SocketAddr::V4(v4)) = sock.local_addr() {
        let ip = *v4.ip();
        if is_private_lan_ipv4(ip) {
            return Some(ip);
        }
    }
    None
}

fn is_private_lan_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 10 || (o[0] == 172 && (16..=31).contains(&o[1])) || (o[0] == 192 && o[1] == 168)
}
