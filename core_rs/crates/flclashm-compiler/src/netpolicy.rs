//! Pure network address and public-URL policy helpers (no DNS or socket I/O).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use serde_json::{Map, Value};
use url::Url;

use crate::CompilerError;
use crate::defaults::text;

/// Returns `true` if `ip` is a globally routable public IPv4/IPv6 address,
/// matching Go `netpolicy.PublicIP`.
pub(crate) fn is_public_ip(ip: IpAddr) -> bool {
    let ip = unmap_ip(ip);
    match ip {
        IpAddr::V4(v4) => {
            let [a, s, c, _] = v4.octets();
            a != 0
                && a != 10
                && a != 127
                && a < 224
                && !(a == 100 && (64..=127).contains(&s))
                && !(a == 169 && s == 254)
                && !(a == 172 && (16..=31).contains(&s))
                && !(a == 192 && s == 0 && (c == 0 || c == 2))
                && !(a == 192 && s == 168)
                && !(a == 192 && s == 88 && c == 99)
                && !(a == 198 && (s == 18 || s == 19))
                && !(a == 198 && s == 51 && c == 100)
                && !(a == 203 && s == 0 && c == 113)
        }
        IpAddr::V6(v6) => {
            let segs = v6.segments();
            // 2000::/3 and not 2001:db8::/32
            (segs[0] & 0xe000) == 0x2000 && !(segs[0] == 0x2001 && segs[1] == 0x0db8)
        }
    }
}

pub(crate) fn unmap_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        v4 => v4,
    }
}

/// Validates that `address` is a public HTTP(S) URL without credentials or fragment,
/// matching Go `netpolicy.ValidateURL`.
pub(crate) fn validate_public_url(address: &str) -> Result<String, CompilerError> {
    let u = Url::parse(address).map_err(|_| {
        CompilerError::ValidationFailed(
            "public HTTP(S) URL without credentials or fragment is required".to_owned(),
        )
    })?;
    let host_raw = u.host_str().unwrap_or("");
    if host_raw.is_empty()
        || !matches!(u.scheme(), "http" | "https")
        || !u.username().is_empty()
        || u.password().is_some()
        || u.fragment().is_some()
    {
        return Err(CompilerError::ValidationFailed(
            "public HTTP(S) URL without credentials or fragment is required".to_owned(),
        ));
    }
    if let Some(port) = u.port()
        && port == 0
    {
        return Err(CompilerError::ValidationFailed(
            "invalid endpoint port".to_owned(),
        ));
    }
    let host = host_raw
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    let host = host.trim_end_matches('.');
    if host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host.ends_with(".home.arpa")
    {
        return Err(CompilerError::ValidationFailed(
            "private endpoint host".to_owned(),
        ));
    }
    if let Ok(ip) = host.parse::<IpAddr>()
        && !is_public_ip(ip)
    {
        return Err(CompilerError::ValidationFailed(
            "private endpoint address".to_owned(),
        ));
    }
    Ok(u.to_string())
}

pub(crate) fn public_list_url(value: &str) -> Result<(), CompilerError> {
    let u = Url::parse(value).map_err(|_| {
        CompilerError::ValidationFailed("remote list requires public HTTPS".to_owned())
    })?;
    if u.scheme() != "https" {
        return Err(CompilerError::ValidationFailed(
            "remote list requires public HTTPS".to_owned(),
        ));
    }
    let _ = validate_public_url(value)?;
    Ok(())
}

/// Formats `host` and `port` like Go `net.JoinHostPort`.
pub(crate) fn join_host_port(host: &str, port: &str) -> String {
    if host.contains(':') && !(host.starts_with('[') && host.ends_with(']')) {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// Splits `host:port` or `[ipv6]:port` like Go `net.SplitHostPort`.
pub(crate) fn split_host_port(value: &str) -> Option<(&str, &str)> {
    if let Some(rest) = value.strip_prefix('[') {
        let (host, after) = rest.split_once("]:")?;
        if after.contains(':') || after.contains('[') || after.contains(']') {
            return None;
        }
        return Some((host, after));
    }
    let colon = value.rfind(':')?;
    let host = &value[..colon];
    let port = &value[colon + 1..];
    if host.contains(':') || host.contains('[') || host.contains(']') {
        return None;
    }
    Some((host, port))
}

/// Parses a bare IPv4/IPv6 literal (including bracketed IPv6) without zone or port.
pub(crate) fn parse_bare_ip(value: &str) -> Option<IpAddr> {
    if value.contains('%') {
        return None;
    }
    let candidate = if value.starts_with('[') && value.ends_with(']') {
        let inner = &value[1..value.len() - 1];
        if !inner.contains(':') {
            return None;
        }
        inner
    } else {
        value
    };
    candidate.parse::<IpAddr>().ok()
}

/// Validates and normalizes `dns-server` for OlcRTC and qWDTT:
/// omitted -> `"system"`, explicit -> `"system"`, bare IP (`:53`), or `IP:port`.
pub(crate) fn parse_bootstrap_dns(raw: &Map<String, Value>) -> Result<String, CompilerError> {
    if !raw.contains_key("dns-server") {
        return Ok("system".to_owned());
    }
    let dns = required_trimmed(raw, "dns-server")?;
    if dns.eq_ignore_ascii_case("system") {
        return Ok("system".to_owned());
    }
    if let Some(addr) = parse_bare_ip(&dns) {
        return Ok(join_host_port(&addr.to_string(), "53"));
    }
    let Some((host, port_text)) = split_host_port(&dns) else {
        return Err(CompilerError::ValidationFailed(
            "dns-server must be IP, IP:port, or system".to_owned(),
        ));
    };
    let port: u16 = port_text.parse().map_err(|_| {
        CompilerError::ValidationFailed("dns-server must be IP, IP:port, or system".to_owned())
    })?;
    if host.is_empty() || port == 0 {
        return Err(CompilerError::ValidationFailed(
            "dns-server must be IP, IP:port, or system".to_owned(),
        ));
    }
    let trimmed_host = host.trim_matches(|c| c == '[' || c == ']');
    if trimmed_host.contains('%') {
        return Err(CompilerError::ValidationFailed(
            "dns-server host must be an IP address".to_owned(),
        ));
    }
    let addr: IpAddr = trimmed_host.parse().map_err(|_| {
        CompilerError::ValidationFailed("dns-server host must be an IP address".to_owned())
    })?;
    Ok(join_host_port(&addr.to_string(), &port.to_string()))
}

pub(crate) fn required_trimmed(
    raw: &Map<String, Value>,
    key: &str,
) -> Result<String, CompilerError> {
    let value = text(raw.get(key));
    if value.is_empty() || value != value.trim() {
        return Err(CompilerError::ValidationFailed(format!(
            "{key} must be a nonempty trimmed string"
        )));
    }
    Ok(value.to_owned())
}

pub(crate) fn has_control_chars(value: &str) -> bool {
    value.chars().any(|c| (c as u32) < 32 || (c as u32) == 127)
}

/// Formats an IPv4 or IPv6 address identically to Go `netip.Addr.String()`.
pub(crate) fn canonical_ip_string(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                format!("::ffff:{v4}")
            } else {
                v6.to_string()
            }
        }
    }
}

/// Parses an IPv4/IPv6 CIDR prefix or bare IP (without zone).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct IpPrefix {
    pub(crate) addr: IpAddr,
    pub(crate) bits: u8,
}

impl IpPrefix {
    pub(crate) fn parse(s: &str) -> Option<Self> {
        if s.contains('%') {
            return None;
        }
        if let Some((ip_str, bits_str)) = s.split_once('/') {
            let addr: IpAddr = ip_str.parse().ok()?;
            let bits: u8 = bits_str.parse().ok()?;
            let max_bits = match addr {
                IpAddr::V4(_) => 32,
                IpAddr::V6(_) => 128,
            };
            if bits > max_bits {
                return None;
            }
            return Some(Self { addr, bits });
        }
        let addr: IpAddr = s.parse().ok()?;
        let bits = match addr {
            IpAddr::V4(_) => 32,
            IpAddr::V6(_) => 128,
        };
        Some(Self { addr, bits })
    }

    pub(crate) fn host_bits(self) -> u8 {
        let total = match self.addr {
            IpAddr::V4(_) => 32,
            IpAddr::V6(_) => 128,
        };
        total - self.bits
    }

    pub(crate) fn masked(self) -> Self {
        let addr = match self.addr {
            IpAddr::V4(v4) => {
                let mask = if self.bits == 0 {
                    0u32
                } else {
                    !0u32 << (32 - self.bits)
                };
                IpAddr::V4(Ipv4Addr::from(u32::from(v4) & mask))
            }
            IpAddr::V6(v6) => {
                let mask = if self.bits == 0 {
                    0u128
                } else {
                    !0u128 << (128 - self.bits)
                };
                IpAddr::V6(Ipv6Addr::from(u128::from(v6) & mask))
            }
        };
        Self {
            addr,
            bits: self.bits,
        }
    }
}

pub(crate) fn next_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(v4) => IpAddr::V4(Ipv4Addr::from(u32::from(v4).wrapping_add(1))),
        IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from(u128::from(v6).wrapping_add(1))),
    }
}
