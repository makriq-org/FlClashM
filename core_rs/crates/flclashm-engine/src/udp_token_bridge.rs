//! Pure-Rust asynchronous SOCKS5 UDP token bridge for ByeDPI and similar
//! loopback external transports.
//!
//! Adapts standard RFC 1928/1929 SOCKS5 outbounds (like Concord's) to
//! FlClashM's embedded external transports that require a per-association
//! 32-char lowercase hex UDP auth token (`flclashm-udp-token`) on loopback.
//!
//! All tasks and sockets are owned by a [`CancellationToken`] and
//! [`TaskTracker`], guaranteeing deterministic teardown with zero leaks.

use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use rand::Rng;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{RwLock, Semaphore};
use tokio::time::{Instant, timeout};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

/// Default idle timeout before reclaiming an inactive UDP association.
pub const DEFAULT_UDP_BRIDGE_IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Maximum IPv4 UDP payload size (65535 - 20 IPv4 - 8 UDP).
const MAX_IPV4_UDP_PAYLOAD: usize = 65_507;

/// Maximum concurrent client TCP/UDP sessions per bridge (bounds memory on Android).
const MAX_CONCURRENT_SESSIONS: usize = 512;

/// Length of the 16-byte random token encoded as lowercase hex.
const UDP_TOKEN_HEX_LEN: usize = 32;

/// Handshake timeout for client and upstream SOCKS5 negotiation.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Dial timeout when connecting to the loopback upstream transport.
const UPSTREAM_DIAL_TIMEOUT: Duration = Duration::from_secs(5);

/// Errors returned while constructing a [`UdpTokenBridge`].
#[derive(Debug, thiserror::Error)]
pub enum BridgeError {
    #[error("authenticated UDP token bridge requires authenticated IPv4 loopback upstream")]
    InvalidUpstream,

    #[error("UDP token bridge I/O error: {0}")]
    Io(#[from] io::Error),
}

struct BridgeShared {
    upstream: SocketAddr,
    user: Vec<u8>,
    pass: Vec<u8>,
    idle_timeout: Duration,
    cancel: CancellationToken,
    tasks: TaskTracker,
    session_permits: Arc<Semaphore>,
}

/// Loopback SOCKS5 proxy injecting and verifying ByeDPI's 32-byte hex UDP token.
pub struct UdpTokenBridge {
    port: u16,
    shared: Arc<BridgeShared>,
    stopped: AtomicBool,
}

impl UdpTokenBridge {
    /// Starts a new bridge bound to an ephemeral `127.0.0.1:0` TCP port.
    pub async fn start(
        upstream_host: &str,
        upstream_port: u16,
        user: &str,
        pass: &str,
    ) -> Result<Self, BridgeError> {
        Self::start_with_idle_timeout(
            upstream_host,
            upstream_port,
            user,
            pass,
            DEFAULT_UDP_BRIDGE_IDLE_TIMEOUT,
        )
        .await
    }

    /// Starts a new bridge with a custom monotonic idle timeout (useful in tests).
    pub async fn start_with_idle_timeout(
        upstream_host: &str,
        upstream_port: u16,
        user: &str,
        pass: &str,
        idle_timeout: Duration,
    ) -> Result<Self, BridgeError> {
        if upstream_host != "127.0.0.1"
            || upstream_port == 0
            || user.is_empty()
            || pass.is_empty()
            || user.len() > 255
            || pass.len() > 255
        {
            return Err(BridgeError::InvalidUpstream);
        }

        let listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port();
        let effective_idle = if idle_timeout.is_zero() {
            DEFAULT_UDP_BRIDGE_IDLE_TIMEOUT
        } else {
            idle_timeout
        };

        let shared = Arc::new(BridgeShared {
            upstream: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, upstream_port)),
            user: user.as_bytes().to_vec(),
            pass: pass.as_bytes().to_vec(),
            idle_timeout: effective_idle,
            cancel: CancellationToken::new(),
            tasks: TaskTracker::new(),
            session_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_SESSIONS)),
        });

        let accept_shared = Arc::clone(&shared);
        shared.tasks.spawn(async move {
            serve_loop(listener, accept_shared).await;
        });

        Ok(Self {
            port,
            shared,
            stopped: AtomicBool::new(false),
        })
    }

    /// Returns the local TCP port the bridge is listening on (`127.0.0.1:<port>`).
    pub const fn port(&self) -> u16 {
        self.port
    }

    /// Returns the local socket address (`127.0.0.1:<port>`).
    pub fn addr(&self) -> SocketAddr {
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, self.port))
    }

    /// Cancels all active sessions and waits until every background task finishes.
    pub async fn stop(&self) {
        if !self.stopped.swap(true, Ordering::SeqCst) {
            self.shared.cancel.cancel();
            self.shared.tasks.close();
        }
        self.shared.tasks.wait().await;
    }

    /// Triggers non-blocking cancellation of the bridge and all active sessions.
    pub fn cancel(&self) {
        if !self.stopped.swap(true, Ordering::SeqCst) {
            self.shared.cancel.cancel();
            self.shared.tasks.close();
        }
    }
}

impl Drop for UdpTokenBridge {
    fn drop(&mut self) {
        self.cancel();
    }
}

async fn serve_loop(listener: TcpListener, shared: Arc<BridgeShared>) {
    loop {
        tokio::select! {
            biased;
            () = shared.cancel.cancelled() => return,
            accepted = listener.accept() => {
                let Ok((client, _)) = accepted else {
                    return;
                };
                if shared.cancel.is_cancelled() {
                    return;
                }
                let Ok(permit) = Arc::clone(&shared.session_permits).try_acquire_owned() else {
                    drop(client);
                    continue;
                };
                let conn_shared = Arc::clone(&shared);
                shared.tasks.spawn(async move {
                    let _permit = permit;
                    handle_conn(client, conn_shared).await;
                });
            }
        }
    }
}

async fn send_socks5_error(client: &mut TcpStream, code: u8, cancel: &CancellationToken) {
    let reply = [0x05, code, 0x00, 0x01, 0, 0, 0, 0, 0, 0];
    tokio::select! {
        biased;
        () = cancel.cancelled() => {}
        _ = timeout(HANDSHAKE_TIMEOUT, client.write_all(&reply)) => {}
    }
}

async fn handle_conn(mut client: TcpStream, shared: Arc<BridgeShared>) {
    let _ = client.set_nodelay(true);

    let handshake = tokio::select! {
        biased;
        () = shared.cancel.cancelled() => return,
        res = timeout(HANDSHAKE_TIMEOUT, async {
            authenticate_client(&mut client, &shared.user, &shared.pass).await?;
            read_socks5_request(&mut client).await
        }) => res,
    };

    let Ok(Ok((cmd, req_bytes))) = handshake else {
        return;
    };

    let upstream_result = tokio::select! {
        biased;
        () = shared.cancel.cancelled() => return,
        res = timeout(UPSTREAM_DIAL_TIMEOUT, TcpStream::connect(shared.upstream)) => res,
    };
    let Ok(Ok(mut upstream)) = upstream_result else {
        send_socks5_error(&mut client, 0x05, &shared.cancel).await;
        return;
    };
    let _ = upstream.set_nodelay(true);

    let auth_res = tokio::select! {
        biased;
        () = shared.cancel.cancelled() => return,
        res = timeout(
            HANDSHAKE_TIMEOUT,
            socks5_client_auth(&mut upstream, &shared.user, &shared.pass),
        ) => res,
    };
    if !matches!(auth_res, Ok(Ok(()))) {
        send_socks5_error(&mut client, 0x01, &shared.cancel).await;
        return;
    }

    match cmd {
        0x01 => handle_tcp_connect(client, upstream, &req_bytes, &shared.cancel).await,
        0x03 => handle_udp_associate(client, upstream, &req_bytes, shared).await,
        _ => {
            send_socks5_error(&mut client, 0x07, &shared.cancel).await;
        }
    }
}

async fn handle_tcp_connect(
    mut client: TcpStream,
    mut upstream: TcpStream,
    req_bytes: &[u8],
    cancel: &CancellationToken,
) {
    let setup = tokio::select! {
        biased;
        () = cancel.cancelled() => return,
        res = timeout(HANDSHAKE_TIMEOUT, async {
            upstream.write_all(req_bytes).await?;
            let (reply_bytes, _) = read_socks5_reply(&mut upstream).await?;
            client.write_all(&reply_bytes).await?;
            Ok::<(), io::Error>(())
        }) => res,
    };
    if !matches!(setup, Ok(Ok(()))) {
        return;
    }

    tokio::select! {
        biased;
        () = cancel.cancelled() => {}
        _ = tokio::io::copy_bidirectional(&mut client, &mut upstream) => {}
    }
}

async fn handle_udp_associate(
    mut client: TcpStream,
    mut upstream: TcpStream,
    req_bytes: &[u8],
    shared: Arc<BridgeShared>,
) {
    let mut nonce = [0u8; 16];
    rand::rng().fill_bytes(&mut nonce);
    let token_str = hex::encode(nonce);
    let token_bytes = Arc::<[u8]>::from(token_str.into_bytes());

    let mut assoc = Vec::with_capacity(7 + token_bytes.len());
    assoc.extend_from_slice(&[0x05, 0x03, 0x00, 0x03, token_bytes.len() as u8]);
    assoc.extend_from_slice(&token_bytes);
    assoc.extend_from_slice(&[0x00, 0x00]);

    let upstream_reply = tokio::select! {
        biased;
        () = shared.cancel.cancelled() => return,
        res = timeout(HANDSHAKE_TIMEOUT, async {
            upstream.write_all(&assoc).await?;
            read_socks5_reply(&mut upstream).await
        }) => res,
    };

    let Ok(Ok((reply_bytes, Some(relay_addr)))) = upstream_reply else {
        send_socks5_error(&mut client, 0x01, &shared.cancel).await;
        return;
    };

    if reply_bytes.len() < 2
        || reply_bytes[1] != 0x00
        || relay_addr.port() == 0
        || !matches!(relay_addr.ip(), IpAddr::V4(ip) if ip.is_loopback())
    {
        send_socks5_error(&mut client, 0x01, &shared.cancel).await;
        return;
    }

    let expected_client_port = socks5_request_udp_endpoint_port(req_bytes);

    let Ok(client_udp) = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).await else {
        send_socks5_error(&mut client, 0x01, &shared.cancel).await;
        return;
    };
    let Ok(local_port) = client_udp.local_addr().map(|addr| addr.port()) else {
        send_socks5_error(&mut client, 0x01, &shared.cancel).await;
        return;
    };

    let Ok(upstream_udp) = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).await else {
        send_socks5_error(&mut client, 0x01, &shared.cancel).await;
        return;
    };
    if upstream_udp.connect(relay_addr).await.is_err() {
        send_socks5_error(&mut client, 0x01, &shared.cancel).await;
        return;
    }

    let client_reply = [
        0x05,
        0x00,
        0x00,
        0x01,
        127,
        0,
        0,
        1,
        (local_port >> 8) as u8,
        local_port as u8,
    ];
    let write_ok = tokio::select! {
        biased;
        () = shared.cancel.cancelled() => false,
        res = timeout(HANDSHAKE_TIMEOUT, client.write_all(&client_reply)) => matches!(res, Ok(Ok(()))),
    };
    if !write_ok {
        return;
    }

    let client_udp = Arc::new(client_udp);
    let upstream_udp = Arc::new(upstream_udp);
    let pinned_client: Arc<RwLock<Option<SocketAddr>>> = Arc::new(RwLock::new(None));

    let assoc_start = Instant::now();
    let last_activity_ns = Arc::new(AtomicU64::new(0));
    let assoc_cancel = shared.cancel.child_token();

    // Control plane watchers: end the UDP association as soon as either TCP control socket closes.
    let mut client_ctrl = client;
    let mut upstream_ctrl = upstream;
    let ctrl_cancel = assoc_cancel.clone();
    let client_watch = async move {
        let mut sink = [0u8; 64];
        loop {
            tokio::select! {
                biased;
                () = ctrl_cancel.cancelled() => break,
                res = client_ctrl.read(&mut sink) => {
                    match res {
                        Ok(0) | Err(_) => {
                            ctrl_cancel.cancel();
                            break;
                        }
                        Ok(_) => {}
                    }
                }
            }
        }
    };

    let ctrl_cancel = assoc_cancel.clone();
    let upstream_watch = async move {
        let mut sink = [0u8; 64];
        loop {
            tokio::select! {
                biased;
                () = ctrl_cancel.cancelled() => break,
                res = upstream_ctrl.read(&mut sink) => {
                    match res {
                        Ok(0) | Err(_) => {
                            ctrl_cancel.cancel();
                            break;
                        }
                        Ok(_) => {}
                    }
                }
            }
        }
    };

    // Monotonic idle timeout watchdog.
    let idle_timeout = shared.idle_timeout;
    let watchdog_activity = Arc::clone(&last_activity_ns);
    let watchdog_cancel = assoc_cancel.clone();
    let idle_watchdog = async move {
        let check_every = (idle_timeout / 2)
            .min(Duration::from_secs(15))
            .max(Duration::from_millis(10));
        let mut interval = tokio::time::interval(check_every);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        interval.tick().await; // skip immediate tick
        loop {
            tokio::select! {
                biased;
                () = watchdog_cancel.cancelled() => break,
                _ = interval.tick() => {
                    let elapsed = assoc_start.elapsed();
                    let last = Duration::from_nanos(watchdog_activity.load(Ordering::Relaxed));
                    if elapsed.saturating_sub(last) >= idle_timeout {
                        watchdog_cancel.cancel();
                        break;
                    }
                }
            }
        }
    };

    // Client UDP -> Upstream ByeDPI UDP (validate SOCKS5 UDP header and prepend token).
    let c2u_client = Arc::clone(&client_udp);
    let c2u_upstream = Arc::clone(&upstream_udp);
    let c2u_pinned = Arc::clone(&pinned_client);
    let c2u_token = Arc::clone(&token_bytes);
    let c2u_activity = Arc::clone(&last_activity_ns);
    let c2u_cancel = assoc_cancel.clone();
    let client_to_upstream = async move {
        let max_client_payload = MAX_IPV4_UDP_PAYLOAD.saturating_sub(UDP_TOKEN_HEX_LEN);
        let mut buf = vec![0u8; 65_535];
        let mut framed = vec![0u8; UDP_TOKEN_HEX_LEN + max_client_payload];
        framed[..UDP_TOKEN_HEX_LEN].copy_from_slice(&c2u_token);
        loop {
            tokio::select! {
                biased;
                () = c2u_cancel.cancelled() => break,
                res = c2u_client.recv_from(&mut buf) => {
                    let Ok((n, addr)) = res else {
                        c2u_cancel.cancel();
                        break;
                    };
                    if !addr.ip().is_loopback() {
                        continue;
                    }
                    if expected_client_port != 0 && addr.port() != expected_client_port {
                        continue;
                    }
                    if n > max_client_payload || !is_valid_socks5_udp_packet(&buf[..n]) {
                        continue;
                    }
                    {
                        let mut guard = c2u_pinned.write().await;
                        match *guard {
                            None => *guard = Some(addr),
                            Some(existing) if existing == addr => {}
                            Some(_) => continue,
                        }
                    }
                    touch_activity(&c2u_activity, assoc_start);
                    framed[UDP_TOKEN_HEX_LEN..UDP_TOKEN_HEX_LEN + n].copy_from_slice(&buf[..n]);
                    if c2u_upstream.send(&framed[..UDP_TOKEN_HEX_LEN + n]).await.is_err() {
                        c2u_cancel.cancel();
                        break;
                    }
                }
            }
        }
    };

    // Upstream ByeDPI UDP -> Client UDP (constant-time verify and strip token).
    let u2c_client = Arc::clone(&client_udp);
    let u2c_upstream = Arc::clone(&upstream_udp);
    let u2c_pinned = Arc::clone(&pinned_client);
    let u2c_token = Arc::clone(&token_bytes);
    let u2c_activity = Arc::clone(&last_activity_ns);
    let u2c_cancel = assoc_cancel.clone();
    let upstream_to_client = async move {
        let mut buf = vec![0u8; UDP_TOKEN_HEX_LEN + 65_535];
        loop {
            tokio::select! {
                biased;
                () = u2c_cancel.cancelled() => break,
                res = u2c_upstream.recv(&mut buf) => {
                    let Ok(n) = res else {
                        u2c_cancel.cancel();
                        break;
                    };
                    if n < UDP_TOKEN_HEX_LEN || !constant_time_eq(&buf[..UDP_TOKEN_HEX_LEN], &u2c_token) {
                        continue;
                    }
                    let payload = &buf[UDP_TOKEN_HEX_LEN..n];
                    if !is_valid_socks5_udp_packet(payload) {
                        continue;
                    }
                    let dest = *u2c_pinned.read().await;
                    let Some(dest) = dest else {
                        continue;
                    };
                    touch_activity(&u2c_activity, assoc_start);
                    if u2c_client.send_to(payload, dest).await.is_err() {
                        u2c_cancel.cancel();
                        break;
                    }
                }
            }
        }
    };

    tokio::join!(
        client_watch,
        upstream_watch,
        idle_watchdog,
        client_to_upstream,
        upstream_to_client,
    );
}

fn touch_activity(slot: &AtomicU64, start: Instant) {
    let ns = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
    slot.store(ns, Ordering::Relaxed);
}

/// Constant-time byte slice equality (no early exit on mismatching content).
pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

async fn authenticate_client(
    conn: &mut TcpStream,
    expected_user: &[u8],
    expected_pass: &[u8],
) -> io::Result<()> {
    let mut head = [0u8; 2];
    conn.read_exact(&mut head).await?;
    if head[0] != 0x05 || head[1] == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid socks5 greeting",
        ));
    }
    let mut methods = vec![0u8; usize::from(head[1])];
    conn.read_exact(&mut methods).await?;
    if !methods.contains(&0x02) {
        let _ = conn.write_all(&[0x05, 0xff]).await;
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "username/password auth required",
        ));
    }
    conn.write_all(&[0x05, 0x02]).await?;

    let mut auth_head = [0u8; 2];
    conn.read_exact(&mut auth_head).await?;
    if auth_head[0] != 0x01 {
        let _ = conn.write_all(&[0x01, 0x01]).await;
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid auth version",
        ));
    }
    let mut user_buf = vec![0u8; usize::from(auth_head[1])];
    conn.read_exact(&mut user_buf).await?;

    let mut p_len = [0u8; 1];
    conn.read_exact(&mut p_len).await?;
    let mut pass_buf = vec![0u8; usize::from(p_len[0])];
    conn.read_exact(&mut pass_buf).await?;

    let user_ok = constant_time_eq(&user_buf, expected_user);
    let pass_ok = constant_time_eq(&pass_buf, expected_pass);
    if !user_ok || !pass_ok {
        let _ = conn.write_all(&[0x01, 0x01]).await;
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "invalid credentials",
        ));
    }
    conn.write_all(&[0x01, 0x00]).await
}

async fn socks5_client_auth(conn: &mut TcpStream, user: &[u8], pass: &[u8]) -> io::Result<()> {
    conn.write_all(&[0x05, 0x01, 0x02]).await?;
    let mut method = [0u8; 2];
    conn.read_exact(&mut method).await?;
    if method != [0x05, 0x02] {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "upstream rejected auth method",
        ));
    }
    let mut auth = Vec::with_capacity(3 + user.len() + pass.len());
    auth.push(0x01);
    auth.push(user.len() as u8);
    auth.extend_from_slice(user);
    auth.push(pass.len() as u8);
    auth.extend_from_slice(pass);
    conn.write_all(&auth).await?;

    let mut resp = [0u8; 2];
    conn.read_exact(&mut resp).await?;
    if resp != [0x01, 0x00] {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "upstream auth failed",
        ));
    }
    Ok(())
}

async fn read_socks5_request(conn: &mut TcpStream) -> io::Result<(u8, Vec<u8>)> {
    let mut head = [0u8; 4];
    conn.read_exact(&mut head).await?;
    if head[0] != 0x05 || head[2] != 0x00 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid socks5 request header",
        ));
    }
    let mut raw = head.to_vec();
    match head[3] {
        0x01 => {
            let mut rest = [0u8; 6];
            conn.read_exact(&mut rest).await?;
            raw.extend_from_slice(&rest);
        }
        0x04 => {
            let mut rest = [0u8; 18];
            conn.read_exact(&mut rest).await?;
            raw.extend_from_slice(&rest);
        }
        0x03 => {
            let mut len_buf = [0u8; 1];
            conn.read_exact(&mut len_buf).await?;
            if len_buf[0] == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "empty domain name in socks5 request",
                ));
            }
            let mut rest = vec![0u8; usize::from(len_buf[0]) + 2];
            conn.read_exact(&mut rest).await?;
            raw.push(len_buf[0]);
            raw.extend_from_slice(&rest);
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported address type",
            ));
        }
    }
    Ok((head[1], raw))
}

async fn read_socks5_reply(conn: &mut TcpStream) -> io::Result<(Vec<u8>, Option<SocketAddr>)> {
    let mut head = [0u8; 4];
    conn.read_exact(&mut head).await?;
    if head[0] != 0x05 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid socks5 reply version",
        ));
    }
    let mut raw = head.to_vec();
    let relay = match head[3] {
        0x01 => {
            let mut rest = [0u8; 6];
            conn.read_exact(&mut rest).await?;
            raw.extend_from_slice(&rest);
            let mut ip = Ipv4Addr::new(rest[0], rest[1], rest[2], rest[3]);
            if ip.is_unspecified() {
                ip = Ipv4Addr::LOCALHOST;
            }
            let port = u16::from_be_bytes([rest[4], rest[5]]);
            Some(SocketAddr::V4(SocketAddrV4::new(ip, port)))
        }
        0x04 => {
            let mut rest = [0u8; 18];
            conn.read_exact(&mut rest).await?;
            raw.extend_from_slice(&rest);
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&rest[..16]);
            let mut ip = std::net::Ipv6Addr::from(octets);
            if ip.is_unspecified() {
                ip = std::net::Ipv6Addr::LOCALHOST;
            }
            let port = u16::from_be_bytes([rest[16], rest[17]]);
            Some(SocketAddr::new(IpAddr::V6(ip), port))
        }
        0x03 => {
            let mut len_buf = [0u8; 1];
            conn.read_exact(&mut len_buf).await?;
            if len_buf[0] == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "empty domain name in socks5 reply",
                ));
            }
            let mut rest = vec![0u8; usize::from(len_buf[0]) + 2];
            conn.read_exact(&mut rest).await?;
            raw.push(len_buf[0]);
            raw.extend_from_slice(&rest);
            None
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported reply address type",
            ));
        }
    };
    Ok((raw, relay))
}

fn socks5_request_udp_endpoint_port(req: &[u8]) -> u16 {
    if req.len() < 6 {
        return 0;
    }
    u16::from_be_bytes([req[req.len() - 2], req[req.len() - 1]])
}

/// Validates RFC 1928 section 7 UDP request header framing
/// (`RSV=0x0000`, `FRAG=0x00`, `ATYP` in `{IPv4, Domain, IPv6}`).
pub fn is_valid_socks5_udp_packet(pkt: &[u8]) -> bool {
    if pkt.len() < 4 || pkt[0] != 0x00 || pkt[1] != 0x00 || pkt[2] != 0x00 {
        return false;
    }
    match pkt[3] {
        0x01 => pkt.len() >= 10,
        0x04 => pkt.len() >= 22,
        0x03 => {
            if pkt.len() < 7 {
                return false;
            }
            let domain_len = usize::from(pkt[4]);
            domain_len > 0 && pkt.len() >= 4 + 1 + domain_len + 2
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddrV4};
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream, UdpSocket};

    use super::{BridgeError, UdpTokenBridge, is_valid_socks5_udp_packet};

    #[test]
    fn validates_socks5_udp_packet_headers() {
        assert!(!is_valid_socks5_udp_packet(&[]));
        assert!(!is_valid_socks5_udp_packet(&[
            0, 0, 1, 1, 1, 2, 3, 4, 0, 53
        ])); // FRAG != 0
        assert!(is_valid_socks5_udp_packet(&[0, 0, 0, 1, 1, 2, 3, 4, 0, 53]));
        assert!(!is_valid_socks5_udp_packet(&[0, 0, 0, 3, 0, 0, 53])); // empty domain
        assert!(is_valid_socks5_udp_packet(&[
            0, 0, 0, 3, 4, b'a', b'.', b'c', b'o', 0, 53
        ]));
    }

    #[tokio::test]
    async fn rejects_non_loopback_or_unauthenticated_upstream() {
        let err = UdpTokenBridge::start("192.168.1.1", 1080, "u", "p")
            .await
            .err()
            .expect("non-loopback must fail");
        assert!(matches!(err, BridgeError::InvalidUpstream));

        let err = UdpTokenBridge::start("127.0.0.1", 1080, "", "p")
            .await
            .err()
            .expect("empty user must fail");
        assert!(matches!(err, BridgeError::InvalidUpstream));
    }

    #[tokio::test]
    async fn relays_udp_with_token_framing_and_reclaims_on_idle_timeout() {
        // Fake ByeDPI SOCKS5 upstream supporting username/password auth + UDP ASSOCIATE with token.
        let upstream_tcp = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let upstream_port = upstream_tcp.local_addr().unwrap().port();
        let upstream_udp = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let relay_port = upstream_udp.local_addr().unwrap().port();

        let server = tokio::spawn(async move {
            let (mut conn, _) = upstream_tcp.accept().await.unwrap();
            let mut greeting = [0u8; 3];
            conn.read_exact(&mut greeting).await.unwrap();
            assert_eq!(greeting, [0x05, 0x01, 0x02]);
            conn.write_all(&[0x05, 0x02]).await.unwrap();

            let mut auth_head = [0u8; 2];
            conn.read_exact(&mut auth_head).await.unwrap();
            let mut user = vec![0u8; usize::from(auth_head[1])];
            conn.read_exact(&mut user).await.unwrap();
            let mut p_len = [0u8; 1];
            conn.read_exact(&mut p_len).await.unwrap();
            let mut pass = vec![0u8; usize::from(p_len[0])];
            conn.read_exact(&mut pass).await.unwrap();
            assert_eq!(user, b"svc-user");
            assert_eq!(pass, b"svc-pass");
            conn.write_all(&[0x01, 0x00]).await.unwrap();

            // Read UDP ASSOCIATE with 32-byte hex token in domain field.
            let mut req_head = [0u8; 5];
            conn.read_exact(&mut req_head).await.unwrap();
            assert_eq!(req_head[0], 0x05);
            assert_eq!(req_head[1], 0x03);
            assert_eq!(req_head[3], 0x03);
            assert_eq!(req_head[4], 32);
            let mut token = [0u8; 32];
            conn.read_exact(&mut token).await.unwrap();
            let mut port_tail = [0u8; 2];
            conn.read_exact(&mut port_tail).await.unwrap();

            conn.write_all(&[
                0x05,
                0x00,
                0x00,
                0x01,
                127,
                0,
                0,
                1,
                (relay_port >> 8) as u8,
                relay_port as u8,
            ])
            .await
            .unwrap();

            // Receive framed UDP packet, verify token, send spoofed bad token then valid echo.
            let mut buf = [0u8; 2048];
            let (n, peer) = upstream_udp.recv_from(&mut buf).await.unwrap();
            assert_eq!(&buf[..32], &token);
            let payload = &buf[32..n];
            // Send wrong token first (must be dropped by bridge).
            let mut bad = vec![b'0'; 32];
            bad.extend_from_slice(payload);
            upstream_udp.send_to(&bad, peer).await.unwrap();

            // Send valid token echo with mutated payload tail.
            let mut good = token.to_vec();
            good.extend_from_slice(payload);
            good.extend_from_slice(b"-pong");
            upstream_udp.send_to(&good, peer).await.unwrap();

            // Wait for control socket close triggered by idle timeout.
            let mut eof = [0u8; 1];
            let read = conn.read(&mut eof).await.unwrap();
            assert_eq!(read, 0);
        });

        let bridge = UdpTokenBridge::start_with_idle_timeout(
            "127.0.0.1",
            upstream_port,
            "svc-user",
            "svc-pass",
            Duration::from_millis(120),
        )
        .await
        .unwrap();

        let mut client = TcpStream::connect(bridge.addr()).await.unwrap();
        client.write_all(&[0x05, 0x01, 0x02]).await.unwrap();
        let mut method = [0u8; 2];
        client.read_exact(&mut method).await.unwrap();
        assert_eq!(method, [0x05, 0x02]);

        let mut auth = vec![0x01, 8];
        auth.extend_from_slice(b"svc-user");
        auth.push(8);
        auth.extend_from_slice(b"svc-pass");
        client.write_all(&auth).await.unwrap();
        let mut auth_resp = [0u8; 2];
        client.read_exact(&mut auth_resp).await.unwrap();
        assert_eq!(auth_resp, [0x01, 0x00]);

        client
            .write_all(&[0x05, 0x03, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
            .await
            .unwrap();
        let mut assoc_reply = [0u8; 10];
        client.read_exact(&mut assoc_reply).await.unwrap();
        assert_eq!(assoc_reply[1], 0x00);
        let bridge_udp_port = u16::from_be_bytes([assoc_reply[8], assoc_reply[9]]);

        let client_udp = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let mut socks_pkt = vec![0, 0, 0, 1, 1, 1, 1, 1, 0, 53];
        socks_pkt.extend_from_slice(b"ping");
        client_udp
            .send_to(
                &socks_pkt,
                SocketAddrV4::new(Ipv4Addr::LOCALHOST, bridge_udp_port),
            )
            .await
            .unwrap();

        let mut recv_buf = [0u8; 2048];
        let (n, _) =
            tokio::time::timeout(Duration::from_secs(2), client_udp.recv_from(&mut recv_buf))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(&recv_buf[10..n], b"ping-pong");

        // Wait for idle timeout to close control connection.
        let mut eof = [0u8; 1];
        let closed = tokio::time::timeout(Duration::from_secs(2), client.read(&mut eof))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(closed, 0);

        server.await.unwrap();
        bridge.stop().await;
    }

    #[tokio::test]
    async fn bridge_stop_cancels_stalled_handshake_promptly() {
        let bridge = UdpTokenBridge::start("127.0.0.1", 1080, "svc-user", "svc-pass")
            .await
            .unwrap();
        let mut stalled = TcpStream::connect(bridge.addr()).await.unwrap();
        // Send partial SOCKS5 greeting and stall.
        stalled.write_all(&[0x05]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;

        tokio::time::timeout(Duration::from_millis(500), bridge.stop())
            .await
            .expect("bridge.stop() must cancel stalled handshakes promptly");
    }
}
