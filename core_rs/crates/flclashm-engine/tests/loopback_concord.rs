//! Real Linux host loopback integration tests for `flclashm-engine` (`concord-engine`)
//! and `flclashm-coordinator` (`RuntimeCoordinator` + `ProcessTransportSupervisor`).
//!
//! Exercises the complete real data plane on loopback:
//! 1. `RuntimePlan` -> `RuntimeCoordinator` -> real `ConcordEngineAdapter` (`concord-engine`)
//!    + real external transport child process (`ProcessTransportSupervisor`) -> local TCP echo server,
//!      plus embedded HTTP controller (`/version`, `/proxies`, `/rules`, `/configs`) and clean shutdown.
//! 2. Pure-Rust `UdpTokenBridge` (SOCKS5 auth + 32-hex UDP token framing) -> upstream token-enforcing
//!    SOCKS5 UDP relay -> local UDP echo server.

#![cfg(all(unix, any(not(target_os = "android"), feature = "concord-native")))]

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use flclashm_api::{API_VERSION, ReceiptStatus, RuntimeState};
use flclashm_compiler::{CompilerError, RuntimePlan, TransportKind, TransportSpec};
use flclashm_coordinator::{
    AsyncPlanCompiler, CancellationToken, CoordinatorConfig, FileCoordinatorStore,
    NoopPlatformEffects, NoopPlatformLifecycle, ProcessSupervisorConfig,
    ProcessTransportSupervisor, RawRuntimeCommand, RuntimeCoordinator, SystemClock,
    TransportSupervisor,
};
use flclashm_engine::{
    ConcordEngineAdapter, ControllerConfig, ControllerCorsConfig, EngineAdapter, UdpTokenBridge,
};
use flclashm_platform::PlatformHost;
use flclashm_platform::test_support::MockPlatformHost;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::time::timeout;

/// Allocates an ephemeral unused loopback TCP port.
async fn reserve_loopback_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral loopback tcp port");
    listener.local_addr().expect("local_addr").port()
}

/// Spawns a local TCP echo server on `127.0.0.1:0` and returns its address + cancel token.
async fn spawn_tcp_echo_server() -> (SocketAddr, CancellationToken) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind tcp echo server");
    let addr = listener.local_addr().expect("echo local_addr");
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();

    tokio::spawn(async move {
        loop {
            tokio::select! {
                () = task_cancel.cancelled() => break,
                accepted = listener.accept() => {
                    let Ok((mut stream, _)) = accepted else { break; };
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        while let Ok(n) = stream.read(&mut buf).await {
                            if n == 0 {
                                break;
                            }
                            if stream.write_all(&buf[..n]).await.is_err() {
                                break;
                            }
                        }
                    });
                }
            }
        }
    });

    (addr, cancel)
}

/// Spawns a local UDP echo server on `127.0.0.1:0` and returns its address + cancel token.
async fn spawn_udp_echo_server() -> (SocketAddr, CancellationToken) {
    let socket = UdpSocket::bind("127.0.0.1:0")
        .await
        .expect("bind udp echo server");
    let addr = socket.local_addr().expect("udp echo local_addr");
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();

    tokio::spawn(async move {
        let mut buf = [0u8; 4096];
        loop {
            tokio::select! {
                () = task_cancel.cancelled() => break,
                recv = socket.recv_from(&mut buf) => {
                    let Ok((n, peer)) = recv else { break; };
                    let _ = socket.send_to(&buf[..n], peer).await;
                }
            }
        }
    });

    (addr, cancel)
}

/// Writes a self-contained single-process Perl RFC 1928 SOCKS5 TCP relay script
/// that simulates an external transport binary (NaiveProxy-style `config.json` arg).
/// Every successfully relayed CONNECT appends one line to `marker_file`.
fn write_fake_socks5_transport_script(dir: &Path, marker_file: &Path) -> PathBuf {
    let script_path = dir.join("fake-transport-socks5.pl");
    let marker_escaped = marker_file.to_string_lossy().replace('\'', "\\'");
    let script = format!(
        r#"#!/usr/bin/env perl
use strict;
use warnings;
use IO::Socket::INET;
use IO::Select;

$SIG{{TERM}} = sub {{ exit 0 }};
$SIG{{INT}}  = sub {{ exit 0 }};
$SIG{{PIPE}} = 'IGNORE';

my $cfg_path = $ARGV[0] // die "missing config path\n";
open my $fh, '<', $cfg_path or die "open $cfg_path: $!\n";
local $/;
my $raw = <$fh>;
close $fh;

$raw =~ /"listen"\s*:\s*"(?:socks:\/\/)?127\.0\.0\.1:(\d+)"/
    or die "cannot parse listen port from config\n";
my $port = $1;

my $server = IO::Socket::INET->new(
    LocalAddr => '127.0.0.1',
    LocalPort => $port,
    Proto     => 'tcp',
    Listen    => 32,
    ReuseAddr => 1,
) or die "bind 127.0.0.1:$port: $!\n";

sub read_exact {{
    my ($sock, $len) = @_;
    my $out = '';
    while (length($out) < $len) {{
        my $chunk = '';
        my $n = sysread($sock, $chunk, $len - length($out));
        return undef if !defined($n) || $n == 0;
        $out .= $chunk;
    }}
    return $out;
}}

sub write_all {{
    my ($sock, $data) = @_;
    my $off = 0;
    while ($off < length($data)) {{
        my $n = syswrite($sock, $data, length($data) - $off, $off);
        return 0 if !defined($n) || $n <= 0;
        $off += $n;
    }}
    return 1;
}}

while (my $client = $server->accept()) {{
    my $hdr = read_exact($client, 2);
    if (!defined $hdr) {{
        close $client;
        next;
    }}
    my ($ver, $nmethods) = unpack('CC', $hdr);
    if ($ver != 5) {{
        close $client;
        next;
    }}
    my $methods = read_exact($client, $nmethods);
    if (!defined $methods) {{
        close $client;
        next;
    }}
    write_all($client, "\x05\x00") or do {{ close $client; next; }};

    my $req = read_exact($client, 4);
    if (!defined $req) {{
        close $client;
        next;
    }}
    my ($rver, $cmd, $rsv, $atyp) = unpack('CCCC', $req);
    if ($rver != 5 || $cmd != 1) {{
        write_all($client, "\x05\x07\x00\x01\x00\x00\x00\x00\x00\x00");
        close $client;
        next;
    }}

    my $dst_host;
    if ($atyp == 1) {{
        my $ip = read_exact($client, 4);
        if (!defined $ip) {{ close $client; next; }}
        $dst_host = join('.', unpack('CCCC', $ip));
    }} elsif ($atyp == 3) {{
        my $lb = read_exact($client, 1);
        if (!defined $lb) {{ close $client; next; }}
        my $dlen = unpack('C', $lb);
        $dst_host = read_exact($client, $dlen);
        if (!defined $dst_host) {{ close $client; next; }}
    }} else {{
        write_all($client, "\x05\x08\x00\x01\x00\x00\x00\x00\x00\x00");
        close $client;
        next;
    }}
    my $pb = read_exact($client, 2);
    if (!defined $pb) {{ close $client; next; }}
    my $dst_port = unpack('n', $pb);

    my $upstream = IO::Socket::INET->new(
        PeerAddr => $dst_host,
        PeerPort => $dst_port,
        Proto    => 'tcp',
        Timeout  => 5,
    );
    if (!$upstream) {{
        write_all($client, "\x05\x05\x00\x01\x00\x00\x00\x00\x00\x00");
        close $client;
        next;
    }}

    if (open my $mf, '>>', '{marker_escaped}') {{
        print $mf "connect $dst_host:$dst_port\n";
        close $mf;
    }}

    write_all($client, "\x05\x00\x00\x01\x7f\x00\x00\x01\x00\x00") or do {{
        close $upstream;
        close $client;
        next;
    }};

    my $sel = IO::Select->new($client, $upstream);
    RELAY: while (my @ready = $sel->can_read(10)) {{
        for my $s (@ready) {{
            my $buf = '';
            my $n = sysread($s, $buf, 8192);
            if (!defined($n) || $n == 0) {{
                last RELAY;
            }}
            my $peer = ($s == $client) ? $upstream : $client;
            if (!write_all($peer, $buf)) {{
                last RELAY;
            }}
        }}
    }}

    close $upstream;
    close $client;
}}
"#
    );
    std::fs::write(&script_path, script).expect("write fake transport script");
    std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o700))
        .expect("chmod 0700 fake transport script");
    script_path
}

/// Static plan compiler returning a pre-built sealed `RuntimePlan` for loopback integration.
struct StaticPlanCompiler {
    plan_payload: serde_json::Value,
    transports: Vec<TransportSpec>,
}

#[async_trait]
impl AsyncPlanCompiler for StaticPlanCompiler {
    async fn compile_plan(
        &self,
        _input: &serde_json::Value,
        generation: u64,
        _cancel: CancellationToken,
    ) -> Result<Arc<RuntimePlan>, CompilerError> {
        RuntimePlan::seal(generation, &self.plan_payload, self.transports.clone())
    }
}

/// Performs an RFC 1928 SOCKS5 TCP CONNECT through `proxy_addr` to `target_addr`,
/// sends `payload`, reads back the exact echoed length, and returns the received bytes.
async fn socks5_tcp_echo(
    proxy_addr: SocketAddr,
    target_addr: SocketAddr,
    payload: &[u8],
) -> Vec<u8> {
    let mut stream = timeout(Duration::from_secs(5), TcpStream::connect(proxy_addr))
        .await
        .expect("connect to concord mixed-port timeout")
        .expect("connect to concord mixed-port");

    // Greeting: SOCKS5, 1 method: No Auth (0x00)
    stream
        .write_all(&[0x05, 0x01, 0x00])
        .await
        .expect("write socks5 greeting");
    let mut method_reply = [0u8; 2];
    timeout(Duration::from_secs(5), stream.read_exact(&mut method_reply))
        .await
        .expect("read socks5 greeting reply timeout")
        .expect("read socks5 greeting reply");
    assert_eq!(method_reply, [0x05, 0x00], "expected SOCKS5 no-auth reply");

    // CONNECT to IPv4 target
    let IpAddr::V4(ip) = target_addr.ip() else {
        panic!("expected IPv4 loopback target");
    };
    let mut req = Vec::with_capacity(10);
    req.extend_from_slice(&[0x05, 0x01, 0x00, 0x01]);
    req.extend_from_slice(&ip.octets());
    req.extend_from_slice(&target_addr.port().to_be_bytes());
    stream.write_all(&req).await.expect("write socks5 connect");

    // Read response header (VER, REP, RSV, ATYP)
    let mut rep_hdr = [0u8; 4];
    timeout(Duration::from_secs(5), stream.read_exact(&mut rep_hdr))
        .await
        .expect("read socks5 connect reply timeout")
        .expect("read socks5 connect reply");
    assert_eq!(rep_hdr[0], 0x05);
    assert_eq!(rep_hdr[1], 0x00, "SOCKS5 CONNECT failed: rep={rep_hdr:?}");
    let addr_len = match rep_hdr[3] {
        0x01 => 4,
        0x04 => 16,
        0x03 => {
            let mut l = [0u8; 1];
            stream.read_exact(&mut l).await.expect("domain len");
            usize::from(l[0])
        }
        other => panic!("unexpected SOCKS5 atyp {other}"),
    };
    let mut rest = vec![0u8; addr_len + 2];
    stream
        .read_exact(&mut rest)
        .await
        .expect("read socks5 bound addr");

    // Send payload and read echo
    stream.write_all(payload).await.expect("write echo payload");
    let mut echoed = vec![0u8; payload.len()];
    timeout(Duration::from_secs(5), stream.read_exact(&mut echoed))
        .await
        .expect("read echoed payload timeout")
        .expect("read echoed payload");
    let _ = stream.shutdown().await;
    echoed
}

/// Sends a minimal HTTP/1.1 GET request over TCP and returns `(status_code, body)`.
async fn http_get(addr: SocketAddr, path: &str, auth_bearer: Option<&str>) -> (u16, String) {
    let mut stream = TcpStream::connect(addr)
        .await
        .expect("connect to embedded controller");
    let auth_hdr = match auth_bearer {
        Some(secret) => format!("Authorization: Bearer {secret}\r\n"),
        None => String::new(),
    };
    let req =
        format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{auth_hdr}Connection: close\r\n\r\n");
    stream
        .write_all(req.as_bytes())
        .await
        .expect("write http request");
    let mut resp = Vec::new();
    timeout(Duration::from_secs(5), stream.read_to_end(&mut resp))
        .await
        .expect("read http response timeout")
        .expect("read http response");
    let text = String::from_utf8(resp).expect("utf8 http response");
    let (head, body) = text
        .split_once("\r\n\r\n")
        .expect("http header/body separator");
    let status_line = head.lines().next().expect("status line");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code token")
        .parse()
        .expect("parse status code");
    (status, body.to_owned())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn loopback_coordinator_concord_and_external_transport_echo() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let host: Arc<dyn PlatformHost> = Arc::new(MockPlatformHost::new(tmp.path()));
    let runtime_dir = host.paths().runtime_dir.clone();

    let (echo_addr, echo_cancel) = spawn_tcp_echo_server().await;
    let transport_port = reserve_loopback_port().await;
    let mixed_port = reserve_loopback_port().await;

    let marker_file = tmp.path().join("transport-relayed.log");
    let script_path = write_fake_socks5_transport_script(tmp.path(), &marker_file);

    let mut executables = HashMap::new();
    executables.insert(TransportKind::Naiveproxy, script_path);
    let mut sup_cfg = ProcessSupervisorConfig::for_host(Arc::clone(&host), executables);
    sup_cfg.readiness_timeout = Duration::from_secs(5);
    let supervisor = Arc::new(ProcessTransportSupervisor::new(sup_cfg));

    let engine = Arc::new(ConcordEngineAdapter::new(Arc::clone(&host)));

    let node_id = "naiveproxy-loopback".to_owned();
    let artifact_key = format!("built-in-proxies/naiveproxy/{node_id}/config.json");
    let mut files = BTreeMap::new();
    files.insert(
        artifact_key,
        format!(r#"{{"listen":"socks://127.0.0.1:{transport_port}"}}"#),
    );
    let transport_spec = TransportSpec {
        node_id: node_id.clone(),
        kind: TransportKind::Naiveproxy,
        name: "naive-node".to_owned(),
        host: "127.0.0.1".to_owned(),
        port: transport_port,
        udp: false,
        always_on: true,
        files,
        metadata: BTreeMap::new(),
    };

    let plan_payload = serde_json::json!({
        "config": {
            "mixed-port": mixed_port,
            "allow-lan": false,
            "mode": "rule",
            "log-level": "info",
            "ipv6": false,
            "dns": {
                "enable": false
            },
            "proxies": [
                {
                    "name": "naive-node",
                    "type": "socks5",
                    "server": "127.0.0.1",
                    "port": transport_port
                }
            ],
            "proxy-groups": [
                {
                    "name": "PROXY",
                    "type": "select",
                    "proxies": ["naive-node", "DIRECT"]
                }
            ],
            "rules": [
                "MATCH,PROXY"
            ]
        }
    });

    let store = Arc::new(
        FileCoordinatorStore::new(tmp.path().join("store/coordinator.json"))
            .expect("file coordinator store"),
    );
    let compiler = Arc::new(StaticPlanCompiler {
        plan_payload,
        transports: vec![transport_spec],
    });
    let coord = RuntimeCoordinator::open(CoordinatorConfig {
        instance_id: Some("loopback-inst-1".to_owned()),
        host: Arc::clone(&host),
        store,
        compiler,
        engine: engine.clone(),
        transports: supervisor.clone(),
        platform: Arc::new(NoopPlatformLifecycle::default()),
        effects: Arc::new(NoopPlatformEffects),
        clock: Arc::new(SystemClock),
        channel_capacity: 32,
    })
    .expect("open coordinator");

    // 1. Apply + Start through RuntimeCoordinator
    coord
        .submit_raw(RawRuntimeCommand {
            api_version: API_VERSION,
            operation_id: "op-apply-1".to_owned(),
            method: "apply".to_owned(),
            input_raw: Some(serde_json::json!({ "profileId": "loopback" }).to_string()),
            expected_generation: None,
        })
        .await
        .expect("submit apply");
    let apply_receipt = timeout(Duration::from_secs(10), coord.await_operation("op-apply-1"))
        .await
        .expect("await apply timeout")
        .expect("await apply");
    assert_eq!(
        apply_receipt.status,
        ReceiptStatus::Succeeded,
        "apply receipt failed: {:?}",
        apply_receipt.error
    );

    coord
        .submit_raw(RawRuntimeCommand {
            api_version: API_VERSION,
            operation_id: "op-start-1".to_owned(),
            method: "start".to_owned(),
            input_raw: None,
            expected_generation: None,
        })
        .await
        .expect("submit start");
    let start_receipt = timeout(Duration::from_secs(15), coord.await_operation("op-start-1"))
        .await
        .expect("await start timeout")
        .expect("await start");
    assert_eq!(
        start_receipt.status,
        ReceiptStatus::Succeeded,
        "start receipt failed: {:?}",
        start_receipt.error
    );

    let snap = coord.snapshot();
    assert_eq!(snap.observed.state, RuntimeState::Running);

    // 2. Verify ProcessTransportSupervisor wrote 0600 config under runtime_dir and child is Running
    let written_cfg =
        runtime_dir.join("runtimes/naiveproxy/host/nodes/naiveproxy-loopback/config.json");
    assert!(written_cfg.exists(), "expected prepared config.json");
    let mode = std::fs::metadata(&written_cfg)
        .expect("config.json metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600, "transport config.json must have 0600 mode");

    let obs = supervisor
        .observe(&node_id)
        .await
        .expect("observe transport");
    assert_eq!(obs.state, RuntimeState::Running);

    // 3. Verify ConcordEngineAdapter is live
    let diag = engine.diagnose().await.expect("concord diagnose");
    assert_eq!(diag.engine_name, "concord");
    assert_eq!(diag.state, RuntimeState::Running);

    // 4. Send real TCP traffic through Concord mixed-port -> external transport process -> echo server
    let concord_proxy = SocketAddr::from((Ipv4Addr::LOCALHOST, mixed_port));
    let payload = b"hello-flclashm-concord-external-transport-loopback";
    let echoed = socks5_tcp_echo(concord_proxy, echo_addr, payload).await;
    assert_eq!(echoed, payload);

    // Verify the external transport child process actually relayed the connection!
    let marker = std::fs::read_to_string(&marker_file).expect("read transport relay marker");
    assert!(
        marker.contains(&format!("connect 127.0.0.1:{}", echo_addr.port())),
        "expected external transport child process to relay to echo server, got: {marker:?}"
    );

    // Verify Concord recorded traffic bytes
    let traffic = engine.traffic_snapshot().await.expect("traffic snapshot");
    assert!(
        traffic.upload_bytes > 0 || traffic.download_bytes > 0,
        "expected non-zero concord traffic counters, got {traffic:?}"
    );

    // 5. Switch PROXY group to DIRECT inside Concord and verify direct echo still works
    engine
        .select_proxy("PROXY", "DIRECT")
        .await
        .expect("select DIRECT");
    assert_eq!(
        engine.selections().get("PROXY").map(String::as_str),
        Some("DIRECT")
    );
    let direct_payload = b"hello-flclashm-concord-direct-path";
    let direct_echo = socks5_tcp_echo(concord_proxy, echo_addr, direct_payload).await;
    assert_eq!(direct_echo, direct_payload);

    // 6. Start built-in HTTP/WebSocket controller backed by ConcordEngineAdapter
    let ctrl_addr = engine
        .configure_controller(Some(ControllerConfig {
            external_controller: "127.0.0.1:0".to_owned(),
            secret: "test-loopback-secret".to_owned(),
            cors: ControllerCorsConfig::default(),
        }))
        .await
        .expect("configure controller")
        .expect("controller addr");

    let (unauth_status, _) = http_get(ctrl_addr, "/version", None).await;
    assert_eq!(unauth_status, 401);

    let (ver_status, ver_body) =
        http_get(ctrl_addr, "/version", Some("test-loopback-secret")).await;
    assert_eq!(ver_status, 200);
    assert!(
        ver_body.contains("\"meta\":true"),
        "version body: {ver_body}"
    );

    let (proxies_status, proxies_body) =
        http_get(ctrl_addr, "/proxies", Some("test-loopback-secret")).await;
    assert_eq!(proxies_status, 200);
    assert!(proxies_body.contains("naive-node"));
    assert!(proxies_body.contains("PROXY"));

    let (rules_status, rules_body) =
        http_get(ctrl_addr, "/rules", Some("test-loopback-secret")).await;
    assert_eq!(rules_status, 200);
    assert!(rules_body.contains("PROXY"));

    // 7. Stop & shutdown coordinator + engine and verify zero lingering child process
    coord
        .submit_raw(RawRuntimeCommand {
            api_version: API_VERSION,
            operation_id: "op-stop-1".to_owned(),
            method: "stop".to_owned(),
            input_raw: None,
            expected_generation: None,
        })
        .await
        .expect("submit stop");
    let stop_receipt = timeout(Duration::from_secs(10), coord.await_operation("op-stop-1"))
        .await
        .expect("await stop timeout")
        .expect("await stop");
    assert_eq!(stop_receipt.status, ReceiptStatus::Succeeded);
    assert_eq!(coord.snapshot().observed.state, RuntimeState::Stopped);

    coord.shutdown().await.expect("coordinator shutdown");
    engine.shutdown().await;
    echo_cancel.cancel();

    // Transport child process must be stopped and its loopback port released.
    assert!(
        !supervisor
            .is_listening(&TransportSpec {
                node_id,
                kind: TransportKind::Naiveproxy,
                name: "naive-node".to_owned(),
                host: "127.0.0.1".to_owned(),
                port: transport_port,
                udp: false,
                always_on: true,
                files: BTreeMap::new(),
                metadata: BTreeMap::new(),
            })
            .await,
        "external transport port must close after stop/shutdown"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn loopback_udp_token_bridge_end_to_end() {
    let (udp_echo_addr, echo_cancel) = spawn_udp_echo_server().await;

    // Mock upstream ByeDPI SOCKS5 server requiring username/password + per-association
    // 32-char lowercase hex UDP token negotiated via ATYP=DOMAIN in UDP ASSOCIATE.
    let upstream_tcp = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock upstream tcp");
    let upstream_tcp_addr = upstream_tcp.local_addr().expect("upstream tcp addr");
    let upstream_udp = Arc::new(
        UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("bind mock upstream udp"),
    );
    let upstream_udp_addr = upstream_udp.local_addr().expect("upstream udp addr");
    let (token_tx, mut token_rx) = tokio::sync::watch::channel::<Option<Vec<u8>>>(None);
    let upstream_cancel = CancellationToken::new();

    // Upstream TCP control channel (RFC 1928 + RFC 1929 auth + UDP ASSOCIATE with 32-byte hex token)
    let tcp_cancel = upstream_cancel.clone();
    let udp_port_for_reply = upstream_udp_addr.port();
    tokio::spawn(async move {
        let Ok((mut stream, _)) = tokio::select! (
            () = tcp_cancel.cancelled() => return,
            res = upstream_tcp.accept() => res,
        ) else {
            return;
        };

        // Greeting
        let mut hdr = [0u8; 2];
        if stream.read_exact(&mut hdr).await.is_err() {
            return;
        }
        let mut methods = vec![0u8; usize::from(hdr[1])];
        if stream.read_exact(&mut methods).await.is_err() {
            return;
        }
        let _ = stream.write_all(&[0x05, 0x02]).await;

        // RFC 1929 auth
        let mut auth_hdr = [0u8; 2];
        if stream.read_exact(&mut auth_hdr).await.is_err() {
            return;
        }
        let mut user = vec![0u8; usize::from(auth_hdr[1])];
        if stream.read_exact(&mut user).await.is_err() {
            return;
        }
        let mut plen = [0u8; 1];
        if stream.read_exact(&mut plen).await.is_err() {
            return;
        }
        let mut pass = vec![0u8; usize::from(plen[0])];
        if stream.read_exact(&mut pass).await.is_err() {
            return;
        }
        assert_eq!(user, b"bridge-user");
        assert_eq!(pass, b"bridge-pass");
        let _ = stream.write_all(&[0x01, 0x00]).await;

        // UDP ASSOCIATE carrying 32-byte hex token in ATYP=0x03 domain field
        let mut req_hdr = [0u8; 5];
        if stream.read_exact(&mut req_hdr).await.is_err() {
            return;
        }
        assert_eq!(req_hdr[1], 0x03, "expected UDP ASSOCIATE");
        assert_eq!(req_hdr[3], 0x03, "expected ATYP=DOMAIN for ByeDPI token");
        assert_eq!(req_hdr[4], 32, "expected 32-char lowercase hex token");
        let mut tok = vec![0u8; 32];
        stream.read_exact(&mut tok).await.expect("read udp token");
        let mut port_tail = [0u8; 2];
        stream.read_exact(&mut port_tail).await.expect("read port");
        let _ = token_tx.send(Some(tok));

        let mut reply = vec![0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1];
        reply.extend_from_slice(&udp_port_for_reply.to_be_bytes());
        let _ = stream.write_all(&reply).await;

        // Hold control TCP open until cancelled
        let mut sink = [0u8; 64];
        loop {
            tokio::select! {
                () = tcp_cancel.cancelled() => break,
                res = stream.read(&mut sink) => {
                    match res {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
            }
        }
    });

    // Upstream UDP relay verifying 32-byte ASCII hex token prefix on incoming and prepending on reply
    let udp_cancel = upstream_cancel.clone();
    let upstream_udp_srv = Arc::clone(&upstream_udp);
    tokio::spawn(async move {
        let expected_token = tokio::select! {
            () = udp_cancel.cancelled() => return,
            res = token_rx.wait_for(|v| v.is_some()) => match res {
                Ok(guard) => guard.clone().expect("token present"),
                Err(_) => return,
            }
        };

        let mut buf = [0u8; 4096];
        let forward_sock = UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("bind forward udp");
        loop {
            tokio::select! {
                () = udp_cancel.cancelled() => break,
                recv = upstream_udp_srv.recv_from(&mut buf) => {
                    let Ok((n, client_addr)) = recv else { break; };
                    if n < 32 + 10 {
                        continue;
                    }
                    assert_eq!(&buf[..32], expected_token.as_slice(), "upstream UDP token mismatch");
                    let pkt = &buf[32..n];
                    assert_eq!(pkt[3], 0x01, "expected IPv4 SOCKS5 UDP target");
                    let dst_ip = Ipv4Addr::new(pkt[4], pkt[5], pkt[6], pkt[7]);
                    let dst_port = u16::from_be_bytes([pkt[8], pkt[9]]);
                    let dst = SocketAddr::from((dst_ip, dst_port));
                    let data = &pkt[10..];

                    forward_sock.send_to(data, dst).await.expect("forward udp to echo");
                    let mut reply_buf = [0u8; 4096];
                    let (rn, _) = timeout(Duration::from_secs(3), forward_sock.recv_from(&mut reply_buf))
                        .await
                        .expect("echo reply timeout")
                        .expect("echo reply");

                    // Return token-prefixed SOCKS5 UDP packet to bridge
                    let mut out = Vec::with_capacity(32 + 10 + rn);
                    out.extend_from_slice(&expected_token);
                    out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
                    out.extend_from_slice(&dst_ip.octets());
                    out.extend_from_slice(&dst_port.to_be_bytes());
                    out.extend_from_slice(&reply_buf[..rn]);
                    upstream_udp_srv.send_to(&out, client_addr).await.expect("send udp reply to bridge");
                }
            }
        }
    });

    // Start pure-Rust UdpTokenBridge
    let bridge = UdpTokenBridge::start_with_idle_timeout(
        "127.0.0.1",
        upstream_tcp_addr.port(),
        "bridge-user",
        "bridge-pass",
        Duration::from_secs(30),
    )
    .await
    .expect("start UdpTokenBridge");

    // Client connects to UdpTokenBridge with SOCKS5 auth + UDP ASSOCIATE
    let mut ctrl = TcpStream::connect(bridge.addr())
        .await
        .expect("connect to bridge");
    ctrl.write_all(&[0x05, 0x01, 0x02]).await.unwrap();
    let mut mrep = [0u8; 2];
    ctrl.read_exact(&mut mrep).await.unwrap();
    assert_eq!(mrep, [0x05, 0x02]);

    let mut auth = vec![0x01, 11];
    auth.extend_from_slice(b"bridge-user");
    auth.push(11);
    auth.extend_from_slice(b"bridge-pass");
    ctrl.write_all(&auth).await.unwrap();
    let mut arep = [0u8; 2];
    ctrl.read_exact(&mut arep).await.unwrap();
    assert_eq!(arep, [0x01, 0x00]);

    ctrl.write_all(&[0x05, 0x03, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
        .await
        .unwrap();
    let mut urep = [0u8; 10];
    ctrl.read_exact(&mut urep).await.unwrap();
    assert_eq!(urep[1], 0x00);
    let bridge_udp_port = u16::from_be_bytes([urep[8], urep[9]]);
    let bridge_udp_addr = SocketAddr::from((Ipv4Addr::LOCALHOST, bridge_udp_port));

    // Send standard SOCKS5 UDP packet (no token) to bridge -> bridge prepends token -> upstream -> echo server
    let client_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let IpAddr::V4(echo_ip) = udp_echo_addr.ip() else {
        panic!("expected ipv4");
    };
    let udp_payload = b"hello-udp-token-bridge";
    let mut pkt = Vec::with_capacity(10 + udp_payload.len());
    pkt.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
    pkt.extend_from_slice(&echo_ip.octets());
    pkt.extend_from_slice(&udp_echo_addr.port().to_be_bytes());
    pkt.extend_from_slice(udp_payload);
    client_udp.send_to(&pkt, bridge_udp_addr).await.unwrap();

    let mut recv = [0u8; 4096];
    let (n, _) = timeout(Duration::from_secs(5), client_udp.recv_from(&mut recv))
        .await
        .expect("bridge udp echo timeout")
        .expect("bridge udp echo");
    assert_eq!(&recv[10..n], udp_payload);

    drop(ctrl);
    bridge.stop().await;
    upstream_cancel.cancel();
    echo_cancel.cancel();
}

#[tokio::test]
async fn concord_controller_retries_after_bind_error_and_drops_without_arc_cycle() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let host: Arc<dyn PlatformHost> = Arc::new(MockPlatformHost::new(tmp.path()));
    let adapter = Arc::new(ConcordEngineAdapter::new(Arc::clone(&host)));

    // Occupy a loopback port so initial configure_controller fails.
    let occupied = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let occupied_addr = occupied.local_addr().unwrap();
    let cfg = ControllerConfig {
        external_controller: occupied_addr.to_string(),
        secret: "retry-secret".to_owned(),
        cors: ControllerCorsConfig::default(),
    };

    assert!(
        adapter
            .configure_controller(Some(cfg.clone()))
            .await
            .is_err(),
        "binding an occupied port must return an error"
    );

    // Release the port and retry with the exact same ControllerConfig: must succeed!
    drop(occupied);
    let bound = adapter
        .configure_controller(Some(cfg))
        .await
        .expect("retry after bind error must succeed")
        .expect("controller addr");
    assert_eq!(bound, occupied_addr);

    // Also verify inline proxy-providers with `flclashm-udp-token: true` attach a UdpTokenBridge.
    let inline_cfg = serde_json::json!({
        "mode": "rule",
        "mixed-port": 0,
        "proxy-providers": {
            "inline-dpi": {
                "type": "inline",
                "payload": [
                    {
                        "name": "InlineByeDPI",
                        "type": "socks5",
                        "server": "127.0.0.1",
                        "port": 35699,
                        "username": "u",
                        "password": "p",
                        "udp": true,
                        "flclashm-udp-token": true
                    }
                ]
            }
        },
        "rules": ["MATCH,DIRECT"]
    });
    adapter
        .apply_config(&flclashm_engine::EngineConfig {
            generation: 1,
            digest: "d1".to_owned(),
            payload_json: inline_cfg.to_string(),
        })
        .await
        .expect("apply_config with inline provider udp token must succeed");

    // Verify dropping the last Arc<ConcordEngineAdapter> without calling shutdown()
    // tears down the WeakControllerBackend without leaking an Arc cycle.
    let weak = Arc::downgrade(&adapter);
    drop(adapter);
    assert!(
        weak.upgrade().is_none(),
        "ConcordEngineAdapter must not leak via Arc cycle with EmbeddedController"
    );

    // Confirm the bound port is released shortly after drop.
    let rebound = timeout(Duration::from_secs(2), async {
        loop {
            if let Ok(ln) = TcpListener::bind(bound).await {
                break ln;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(rebound.is_ok(), "controller port must be released on drop");
}

#[tokio::test]
async fn concord_forget_stops_controller_and_allows_reapply() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let host: Arc<dyn PlatformHost> = Arc::new(MockPlatformHost::new(tmp.path()));
    let adapter = Arc::new(ConcordEngineAdapter::new(Arc::clone(&host)));

    let ctrl_addr = adapter
        .configure_controller(Some(ControllerConfig {
            external_controller: "127.0.0.1:0".to_owned(),
            secret: "forget-secret".to_owned(),
            cors: ControllerCorsConfig::default(),
        }))
        .await
        .expect("configure controller")
        .expect("controller addr");

    let cfg = serde_json::json!({
        "mode": "rule",
        "mixed-port": 0,
        "rules": ["MATCH,DIRECT"]
    });
    adapter
        .apply_config(&flclashm_engine::EngineConfig {
            generation: 1,
            digest: "d-forget-1".to_owned(),
            payload_json: cfg.to_string(),
        })
        .await
        .expect("initial apply_config");
    adapter.start().await.expect("initial start");
    assert_eq!(
        adapter.diagnose().await.unwrap().state,
        RuntimeState::Running
    );

    adapter.forget().await.expect("forget succeeds");
    let diag = adapter.diagnose().await.unwrap();
    assert_eq!(diag.state, RuntimeState::Stopped);
    assert_eq!(diag.applied_generation, None);
    assert_eq!(diag.applied_digest, None);

    // Controller listener must be closed and its port rebindable after forget().
    let rebound = timeout(Duration::from_secs(2), async {
        loop {
            if let Ok(ln) = TcpListener::bind(ctrl_addr).await {
                break ln;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(
        rebound.is_ok(),
        "controller port must be released on forget()"
    );
    drop(rebound);

    // Subsequent apply_config + start must succeed cleanly after forget().
    adapter
        .apply_config(&flclashm_engine::EngineConfig {
            generation: 2,
            digest: "d-forget-2".to_owned(),
            payload_json: cfg.to_string(),
        })
        .await
        .expect("reapply after forget");
    adapter.start().await.expect("restart after forget");
    let diag2 = adapter.diagnose().await.unwrap();
    assert_eq!(diag2.state, RuntimeState::Running);
    assert_eq!(diag2.applied_generation, Some(2));
    adapter.shutdown().await;
}

#[tokio::test]
async fn concord_connection_close_requires_non_empty_id_and_exposes_internal_socks() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let host: Arc<dyn PlatformHost> = Arc::new(MockPlatformHost::new(tmp.path()));
    let adapter = ConcordEngineAdapter::new_arc(Arc::clone(&host), 35);

    assert!(
        adapter.tunnel_socks_endpoint().is_none(),
        "stopped engine must not advertise a tunnel SOCKS5 endpoint"
    );

    let cfg = serde_json::json!({
        "mode": "rule",
        "mixed-port": 0,
        "rules": ["MATCH,DIRECT"]
    });
    adapter
        .apply_config(&flclashm_engine::EngineConfig {
            generation: 1,
            digest: "d-socks-1".to_owned(),
            payload_json: cfg.to_string(),
        })
        .await
        .expect("apply_config");
    adapter.start().await.expect("start");

    let ep = adapter
        .tunnel_socks_endpoint()
        .expect("running engine must expose private authenticated internal SOCKS5 endpoint");
    assert_eq!(ep.addr.ip(), std::net::Ipv4Addr::LOCALHOST);
    assert!(ep.addr.port() > 0);
    assert!(ep.username.as_deref().is_some_and(|u| !u.is_empty()));
    assert!(ep.password.as_deref().is_some_and(|p| !p.is_empty()));

    // connection.close must reject missing, empty, or non-string id instead of closing all.
    for bad_params in [
        None,
        Some(serde_json::json!({})),
        Some(serde_json::json!({ "id": "" })),
        Some(serde_json::json!({ "id": "   " })),
        Some(serde_json::json!({ "id": 42 })),
    ] {
        let res = adapter
            .execute_command(&flclashm_api::EngineCommand {
                method: "connection.close".to_owned(),
                params: bad_params,
            })
            .await;
        assert!(
            matches!(res, Err(flclashm_engine::EngineError::InvalidConfig(_))),
            "expected InvalidConfig for bad connection.close params, got: {res:?}"
        );
    }

    adapter.stop().await.expect("stop");
    assert!(
        adapter.tunnel_socks_endpoint().is_none(),
        "stopped engine must clear tunnel SOCKS5 availability"
    );
    adapter.shutdown().await;
}
