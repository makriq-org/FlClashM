//! Engine diagnostics: delay tests, DNS queries, outbound IP lookup,
//! service availability checks, and bounded HTTP probes.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

/// Delay sentinel meaning the probe timed out.
pub const DELAY_TIMED_OUT: i32 = -1;

/// Delay sentinel meaning the probe failed without a valid answer.
pub const DELAY_FAILED: i32 = -2;

/// Default diagnostic probe timeout (10 seconds).
pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum body size captured for outbound IP probes.
pub const OUTBOUND_IP_MAX_BODY: usize = 4096;

/// Stable service check status values shared with Dart UI.
pub const SERVICE_AVAILABLE: &str = "available";
pub const SERVICE_UNAVAILABLE: &str = "unavailable";
pub const SERVICE_RESTRICTED: &str = "restricted";
pub const SERVICE_DISALLOWED_ISP: &str = "disallowed-isp";
pub const SERVICE_BLOCKED: &str = "blocked";
pub const SERVICE_UNSUPPORTED_REGION: &str = "unsupported-region";
pub const SERVICE_ORIGINALS_ONLY: &str = "originals-only";
pub const SERVICE_COMING_SOON: &str = "coming-soon";
pub const SERVICE_TIMEOUT: &str = "timeout";
pub const SERVICE_FAILED: &str = "failed";

/// Services natively implemented inside Concord's prober.
pub const CONCORD_NATIVE_SERVICES: [&str; 12] = [
    "google",
    "github",
    "youtube",
    "chatgpt",
    "claude",
    "gemini",
    "netflix",
    "disney-plus",
    "prime-video",
    "spotify",
    "tiktok",
    "discord",
];

/// Result of a proxy latency test (`delay.test`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DelayResult {
    pub name: String,
    pub url: String,
    /// Positive milliseconds on success, [`DELAY_TIMED_OUT`] (-1), or [`DELAY_FAILED`] (-2).
    pub value: i32,
}

/// Result of an engine DNS resolution query (`dns.query`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DnsQueryResult {
    pub domain: String,
    #[serde(rename = "type")]
    pub qtype: String,
    #[serde(default)]
    pub rcode: String,
    #[serde(default)]
    pub answers: Vec<String>,
    #[serde(default)]
    pub cached: bool,
    #[serde(default)]
    pub delay_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Result of an outbound public IP probe.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutboundIpResult {
    pub url: String,
    pub body: String,
    pub delay: i64,
    #[serde(default)]
    pub chains: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub core_epoch: u64,
    pub picks_version: u64,
}

/// Result of a single service availability / geo-unblock check.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceCheckItem {
    pub name: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ip: Option<String>,
    #[serde(default)]
    pub delay: i64,
    #[serde(default)]
    pub chains: Vec<String>,
    #[serde(default)]
    pub checked_at: i64,
    #[serde(default)]
    pub core_epoch: u64,
    #[serde(default)]
    pub picks_version: u64,
}

/// Request parameters for a direct or proxy-routed HTTP diagnostic probe.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeRequest {
    pub url: String,
    #[serde(default)]
    pub method: String,
    #[serde(default)]
    pub proxy_name: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub timeout_ms: u64,
    #[serde(default)]
    pub max_body: usize,
}

/// Result of a diagnostic HTTP probe.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeResult {
    pub url: String,
    pub status_code: u16,
    pub delay: i64,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub chains: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Returns `true` when `body` contains at least one public, non-private,
/// non-CGNAT (`100.64.0.0/10`) IP address.
///
/// Mirrors `mentionsIp` in `core/outbound_ip.go` so rate-limit or captcha
/// HTTP 200 pages never win an outbound-IP race.
pub fn mentions_public_ip(body: &str) -> bool {
    for token in body.split(|c: char| !(c == '.' || c == ':' || c.is_ascii_alphanumeric())) {
        if token.is_empty() {
            continue;
        }
        let Ok(addr) = token.parse::<IpAddr>() else {
            continue;
        };
        if is_public_unicast(addr) {
            return true;
        }
    }
    false
}

fn is_public_unicast(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            !v4.is_private()
                && !v4.is_loopback()
                && !v4.is_link_local()
                && !v4.is_broadcast()
                && !v4.is_documentation()
                && !v4.is_unspecified()
                && !v4.is_multicast()
                && !is_cgnat_v4(v4)
        }
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_public_unicast(IpAddr::V4(mapped));
            }
            !v6.is_loopback()
                && !v6.is_unspecified()
                && !v6.is_multicast()
                && !v6.is_unique_local()
                && !v6.is_unicast_link_local()
        }
    }
}

fn is_cgnat_v4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    octets[0] == 100 && (octets[1] & 0b1100_0000) == 64
}

/// Executes a lightweight plain HTTP/1.1 probe to `http://host[:port]/path`,
/// optionally via a local HTTP/SOCKS5 proxy endpoint (`127.0.0.1:<port>`).
///
/// Used for loopback diagnostics and health probes without requiring an extra
/// HTTP client dependency.
pub async fn run_http_probe(req: &ProbeRequest, socks5_proxy: Option<(&str, u16)>) -> ProbeResult {
    let mut out = ProbeResult {
        url: req.url.clone(),
        chains: if req.proxy_name.is_empty() {
            Vec::new()
        } else {
            vec![req.proxy_name.clone()]
        },
        ..ProbeResult::default()
    };

    let Some((host, port, path)) = parse_http_url(&req.url) else {
        out.error = Some("failed".to_owned());
        out.message = Some(format!("unsupported or invalid HTTP URL: {}", req.url));
        return out;
    };

    let dur = if req.timeout_ms == 0 {
        DEFAULT_PROBE_TIMEOUT
    } else {
        Duration::from_millis(req.timeout_ms)
    };
    let max_body = if req.max_body == 0 {
        OUTBOUND_IP_MAX_BODY
    } else {
        req.max_body
    };
    let method = if req.method.is_empty() {
        "GET"
    } else {
        req.method.as_str()
    };
    if method.contains(['\r', '\n', ' ', '\t'])
        || req
            .headers
            .iter()
            .any(|(k, v)| k.contains(['\r', '\n', ':']) || v.contains(['\r', '\n']))
    {
        out.error = Some("failed".to_owned());
        out.message = Some("invalid HTTP method or header".to_owned());
        return out;
    }

    let host_header = if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };

    let start = Instant::now();
    let res = timeout(dur, async {
        let mut stream = match socks5_proxy {
            Some((proxy_host, proxy_port)) => {
                connect_via_socks5(proxy_host, proxy_port, &host, port).await?
            }
            None => TcpStream::connect((host.as_str(), port)).await?,
        };
        let mut request_buf =
            format!("{method} {path} HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\n");
        for (k, v) in &req.headers {
            request_buf.push_str(k);
            request_buf.push_str(": ");
            request_buf.push_str(v);
            request_buf.push_str("\r\n");
        }
        request_buf.push_str("\r\n");
        stream.write_all(request_buf.as_bytes()).await?;

        let mut raw = Vec::new();
        let cap = max_body.saturating_add(16 * 1024);
        let mut chunk = [0u8; 4096];
        while raw.len() < cap {
            let n = stream.read(&mut chunk).await?;
            if n == 0 {
                break;
            }
            let take = n.min(cap - raw.len());
            raw.extend_from_slice(&chunk[..take]);
        }
        Ok::<Vec<u8>, std::io::Error>(raw)
    })
    .await;

    out.delay = i64::try_from(start.elapsed().as_millis()).unwrap_or(i64::MAX);
    match res {
        Err(_) => {
            out.error = Some("timeout".to_owned());
            out.message = Some("probe timed out".to_owned());
        }
        Ok(Err(err)) => {
            out.error = Some("failed".to_owned());
            out.message = Some(err.to_string());
        }
        Ok(Ok(raw)) => {
            let text = String::from_utf8_lossy(&raw);
            if let Some((head, body)) = text.split_once("\r\n\r\n") {
                if let Some(status_line) = head.lines().next()
                    && let Some(code_str) = status_line.split_whitespace().nth(1)
                    && let Ok(code) = code_str.parse::<u16>()
                {
                    out.status_code = code;
                }
                let body_bytes = body.as_bytes();
                let take = body_bytes.len().min(max_body);
                out.body = String::from_utf8_lossy(&body_bytes[..take]).into_owned();
            } else {
                out.error = Some("failed".to_owned());
                out.message = Some("malformed HTTP response".to_owned());
            }
        }
    }
    out
}

fn parse_http_url(url: &str) -> Option<(String, u16, String)> {
    if url.contains(['\r', '\n', ' ', '\t']) {
        return None;
    }
    let rest = url.strip_prefix("http://")?;
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    if authority.is_empty() {
        return None;
    }
    let (host, port) = if let Some(inner_rest) = authority.strip_prefix('[') {
        let bracket_end = inner_rest.find(']')?;
        let host = &inner_rest[..bracket_end];
        let after = &inner_rest[bracket_end + 1..];
        let port = if after.is_empty() {
            80
        } else {
            let p = after.strip_prefix(':')?.parse::<u16>().ok()?;
            if p == 0 {
                return None;
            }
            p
        };
        (host.to_owned(), port)
    } else if authority.contains(['[', ']']) {
        return None;
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        let port = p.parse::<u16>().ok()?;
        if port == 0 {
            return None;
        }
        (h.to_owned(), port)
    } else {
        (authority.to_owned(), 80)
    };
    if host.is_empty() {
        return None;
    }
    Some((host, port, path.to_owned()))
}

async fn connect_via_socks5(
    proxy_host: &str,
    proxy_port: u16,
    target_host: &str,
    target_port: u16,
) -> std::io::Result<TcpStream> {
    let mut stream = TcpStream::connect((proxy_host, proxy_port)).await?;
    stream.write_all(&[0x05, 0x01, 0x00]).await?;
    let mut method = [0u8; 2];
    stream.read_exact(&mut method).await?;
    if method != [0x05, 0x00] {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "socks5 proxy rejected no-auth",
        ));
    }
    let mut req = vec![0x05, 0x01, 0x00];
    if let Ok(ip) = target_host.parse::<IpAddr>() {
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
        let host_bytes = target_host.as_bytes();
        if host_bytes.len() > 255 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "target hostname exceeds 255 bytes",
            ));
        }
        req.push(0x03);
        req.push(host_bytes.len() as u8);
        req.extend_from_slice(host_bytes);
    }
    req.extend_from_slice(&target_port.to_be_bytes());
    stream.write_all(&req).await?;

    let mut head = [0u8; 4];
    stream.read_exact(&mut head).await?;
    if head[0] != 0x05 || head[1] != 0x00 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            format!("socks5 connect failed with code {}", head[1]),
        ));
    }
    match head[3] {
        0x01 => {
            let mut skip = [0u8; 6];
            stream.read_exact(&mut skip).await?;
        }
        0x04 => {
            let mut skip = [0u8; 18];
            stream.read_exact(&mut skip).await?;
        }
        0x03 => {
            let mut l = [0u8; 1];
            stream.read_exact(&mut l).await?;
            let mut skip = vec![0u8; usize::from(l[0]) + 2];
            stream.read_exact(&mut skip).await?;
        }
        _ => {}
    }
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::{ProbeRequest, mentions_public_ip, run_http_probe};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn mentions_public_ip_filters_private_loopback_and_cgnat() {
        assert!(!mentions_public_ip(
            "127.0.0.1 10.0.0.1 192.168.1.5 100.64.1.2"
        ));
        assert!(!mentions_public_ip("rate limited, try later"));
        assert!(mentions_public_ip(r#"{"ip":"1.1.1.1"}"#));
        assert!(mentions_public_ip(
            "your address is 2001:4860:4860::8888 ok"
        ));
    }

    #[tokio::test]
    async fn http_probe_reads_status_and_bounded_body() {
        let ln = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = ln.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut conn, _) = ln.accept().await.unwrap();
            let mut req = [0u8; 512];
            let _ = conn.read(&mut req).await;
            conn.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n0123456789")
                .await
                .unwrap();
        });

        let result = run_http_probe(
            &ProbeRequest {
                url: format!("http://127.0.0.1:{port}/check"),
                method: "GET".to_owned(),
                proxy_name: "DIRECT".to_owned(),
                headers: Default::default(),
                timeout_ms: 2000,
                max_body: 6,
            },
            None,
        )
        .await;
        server.await.unwrap();
        assert_eq!(result.status_code, 200);
        assert_eq!(result.body, "012345");
        assert!(result.error.is_none());
    }

    #[tokio::test]
    async fn http_probe_rejects_malformed_brackets_and_crlf_without_panicking() {
        for bad_url in [
            "http://]/check",
            "http://foo]/check",
            "http://[::1:0/check",
            "http://127.0.0.1:0/check",
            "http://127.0.0.1/a\r\nX-Inject: 1",
        ] {
            let res = run_http_probe(
                &ProbeRequest {
                    url: bad_url.to_owned(),
                    method: "GET".to_owned(),
                    proxy_name: "DIRECT".to_owned(),
                    headers: Default::default(),
                    timeout_ms: 500,
                    max_body: 64,
                },
                None,
            )
            .await;
            assert_eq!(res.error.as_deref(), Some("failed"), "url={bad_url}");
            assert!(
                res.message
                    .as_deref()
                    .is_some_and(|m| m.contains("unsupported or invalid HTTP URL")),
                "expected URL validation failure for {bad_url}, got: {:?}",
                res.message
            );
        }

        let mut bad_headers = std::collections::BTreeMap::new();
        bad_headers.insert("X-Test".to_owned(), "val\r\nInjected: 1".to_owned());
        let res = run_http_probe(
            &ProbeRequest {
                url: "http://127.0.0.1:80/check".to_owned(),
                method: "GET".to_owned(),
                proxy_name: "DIRECT".to_owned(),
                headers: bad_headers,
                timeout_ms: 500,
                max_body: 64,
            },
            None,
        )
        .await;
        assert_eq!(res.error.as_deref(), Some("failed"));
        assert_eq!(
            res.message.as_deref(),
            Some("invalid HTTP method or header")
        );
    }
}
