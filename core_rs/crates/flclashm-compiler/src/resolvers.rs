//! Embedded resolver lists and bounded IP/CIDR expansion for StormDNS and Soar.

use std::collections::{BTreeMap, HashSet};
use std::net::IpAddr;

use serde_json::Value;

use crate::CompilerError;
use crate::defaults::list_cloned;
use crate::netpolicy::{
    IpPrefix, join_host_port, next_ip, public_list_url, split_host_port, unmap_ip,
};

pub(crate) const STORM_SYSTEM_DNS: &str = "# @flclashm:system-dns";
pub(crate) const SOAR_SYSTEM_DNS: &str = "@flclashm-system-dns@";
const MAX_RESOLVER_HOSTS: usize = 65_536;
const SOAR_DIRECT_RESOLVER_LIMIT: usize = 16;

const BUILTIN_GLOBAL: &str = include_str!("../data/resolvers/global.list");
const BUILTIN_RU: &str = include_str!("../data/resolvers/ru.list");
const BUILTIN_IR: &str = include_str!("../data/resolvers/ir.list");
const BUILTIN_CN: &str = include_str!("../data/resolvers/cn.list");

fn builtin_resolver_body(name: &str) -> Option<&'static str> {
    match name {
        "global" => Some(BUILTIN_GLOBAL),
        "ru" => Some(BUILTIN_RU),
        "ir" => Some(BUILTIN_IR),
        "cn" => Some(BUILTIN_CN),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug)]
struct ResolverEntry {
    ip: IpAddr,
    port: u16,
}

impl ResolverEntry {
    fn line(self) -> String {
        if self.port == 53 {
            self.ip.to_string()
        } else {
            join_host_port(&self.ip.to_string(), &self.port.to_string())
        }
    }

    fn addr_port(self) -> String {
        join_host_port(&self.ip.to_string(), &self.port.to_string())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResolverSourceKind {
    System,
    Literal,
    Builtin,
    Remote,
}

struct ResolverSource {
    kind: ResolverSourceKind,
    entries: Vec<ResolverEntry>,
    bulk: bool,
}

fn parse_builtin_resolver_list(
    spec: &str,
    seen: &mut HashSet<IpAddr>,
    seen_prefixes: &mut HashSet<IpPrefix>,
    limit: usize,
) -> Result<Option<Vec<ResolverEntry>>, CompilerError> {
    let lower = spec.trim().to_ascii_lowercase();
    let Some(name) = lower.strip_prefix("builtin:") else {
        return Ok(None);
    };
    let Some(body) = builtin_resolver_body(name.trim()) else {
        return Err(CompilerError::ValidationFailed(format!(
            "unknown builtin resolver list \"{spec}\""
        )));
    };
    let (entries, raw_count) = parse_resolver_text_list(body, seen, seen_prefixes, limit);
    if raw_count == 0 {
        return Err(CompilerError::ValidationFailed(format!(
            "builtin resolver list \"{spec}\" is empty"
        )));
    }
    Ok(Some(entries))
}

fn parse_resolver_text_list(
    body: &str,
    seen: &mut HashSet<IpAddr>,
    seen_prefixes: &mut HashSet<IpPrefix>,
    limit: usize,
) -> (Vec<ResolverEntry>, usize) {
    let mut entries = Vec::new();
    let mut raw_count = 0usize;
    for raw_line in body.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Ok((parsed, count)) =
            expand_resolver_literal_bounded(line, seen, Some(seen_prefixes), limit)
        {
            raw_count += count;
            entries.extend(parsed);
        }
        if seen.len() >= limit {
            break;
        }
    }
    (entries, raw_count)
}

fn expand_resolver_literal_bounded(
    raw: &str,
    seen: &mut HashSet<IpAddr>,
    seen_prefixes: Option<&mut HashSet<IpPrefix>>,
    limit: usize,
) -> Result<(Vec<ResolverEntry>, usize), CompilerError> {
    let value = raw.trim();
    let mut port: u16 = 53;

    let prefix = if let Some(p) = IpPrefix::parse(value) {
        p
    } else {
        let (host, p_str) = if let Some(pair) = split_host_port(value) {
            pair
        } else if value.matches(':').count() == 1 {
            value.split_once(':').unwrap()
        } else {
            return Err(CompilerError::ValidationFailed(
                "not an address or prefix".to_owned(),
            ));
        };
        let n: u16 = p_str
            .parse()
            .map_err(|_| CompilerError::ValidationFailed("invalid resolver port".to_owned()))?;
        if n == 0 {
            return Err(CompilerError::ValidationFailed(
                "invalid resolver port".to_owned(),
            ));
        }
        port = n;
        IpPrefix::parse(host)
            .ok_or_else(|| CompilerError::ValidationFailed("not an address or prefix".to_owned()))?
    };

    let host_bits = prefix.host_bits();
    if host_bits > 16 {
        return Err(CompilerError::ValidationFailed(
            "resolver prefix exceeds host limit".to_owned(),
        ));
    }
    let mut count: usize = 1usize << host_bits;
    let masked = prefix.masked();
    let mut current = masked.addr;
    if masked.addr.is_ipv4() && host_bits > 1 {
        count -= 2;
        current = next_ip(current);
    } else if masked.addr.is_ipv6() && host_bits > 1 {
        count -= 1;
        current = next_ip(current);
    }

    if seen.len() >= limit
        || seen_prefixes
            .as_deref()
            .is_some_and(|set| set.contains(&masked))
    {
        return Ok((Vec::new(), count));
    }

    let alloc = count.min(limit.saturating_sub(seen.len()));
    let mut entries = Vec::with_capacity(alloc);
    let mut completed = true;
    for _ in 0..count {
        if seen.len() >= limit {
            completed = false;
            break;
        }
        let ip = unmap_ip(current);
        if seen.insert(ip) {
            entries.push(ResolverEntry { ip, port });
        }
        current = next_ip(current);
    }
    if completed && let Some(set) = seen_prefixes {
        set.insert(masked);
    }
    Ok((entries, count))
}

fn parse_resolver_sources(
    kind: &str,
    value: Option<&Value>,
    remote_lists: &BTreeMap<String, String>,
) -> Result<(Vec<ResolverSource>, bool, bool), CompilerError> {
    let values: Vec<Value> = match value {
        None | Some(Value::Null) => vec![Value::String("system".to_owned())],
        Some(v) => {
            let list = list_cloned(Some(v));
            if list.is_empty() {
                return Err(CompilerError::ValidationFailed(
                    "resolvers must not be empty".to_owned(),
                ));
            }
            list
        }
    };

    let has_system = values.iter().any(|v| {
        v.as_str()
            .is_some_and(|s| s.trim().eq_ignore_ascii_case("system"))
    });
    let limit = if has_system {
        MAX_RESOLVER_HOSTS - 16
    } else {
        MAX_RESOLVER_HOSTS
    };

    let mut seen: HashSet<IpAddr> = HashSet::new();
    let mut seen_prefixes: HashSet<IpPrefix> = HashSet::new();
    let mut sources = Vec::with_capacity(values.len());
    let mut has_builtin = false;

    for v in &values {
        let Some(raw) = v.as_str() else {
            return Err(CompilerError::ValidationFailed(
                "resolver sources require nonempty strings".to_owned(),
            ));
        };
        let s = raw.trim();
        if s.is_empty() {
            return Err(CompilerError::ValidationFailed(
                "resolver sources require nonempty strings".to_owned(),
            ));
        }
        if s.eq_ignore_ascii_case("system") {
            sources.push(ResolverSource {
                kind: ResolverSourceKind::System,
                entries: Vec::new(),
                bulk: false,
            });
            continue;
        }
        if let Some(entries) = parse_builtin_resolver_list(s, &mut seen, &mut seen_prefixes, limit)?
        {
            has_builtin = true;
            sources.push(ResolverSource {
                kind: ResolverSourceKind::Builtin,
                entries,
                bulk: true,
            });
            continue;
        }
        if s.contains("://") || s.to_ascii_lowercase().starts_with("http") {
            public_list_url(s)?;
            let mut entries = Vec::new();
            let mut raw_count = 0usize;
            let list_key = format!("{kind}:{s}");
            if let Some(body) = remote_lists.get(&list_key).or_else(|| remote_lists.get(s)) {
                (entries, raw_count) =
                    parse_resolver_text_list(body, &mut seen, &mut seen_prefixes, limit);
            }
            sources.push(ResolverSource {
                kind: ResolverSourceKind::Remote,
                entries,
                bulk: raw_count > SOAR_DIRECT_RESOLVER_LIMIT,
            });
            continue;
        }
        let (entries, raw_count) =
            expand_resolver_literal_bounded(s, &mut seen, Some(&mut seen_prefixes), limit)
                .map_err(|err| {
                    CompilerError::ValidationFailed(format!("resolver \"{s}\": {err}"))
                })?;
        sources.push(ResolverSource {
            kind: ResolverSourceKind::Literal,
            entries,
            bulk: raw_count > SOAR_DIRECT_RESOLVER_LIMIT,
        });
    }

    Ok((sources, has_system, has_builtin))
}

pub(crate) fn storm_resolver_lines(
    value: Option<&Value>,
    remote_lists: &BTreeMap<String, String>,
) -> Result<Vec<String>, CompilerError> {
    let (sources, _, _) = parse_resolver_sources("stormdns", value, remote_lists)?;
    let mut lines = Vec::new();
    let mut marked = false;
    for src in sources {
        if src.kind == ResolverSourceKind::System {
            if !marked {
                lines.push(STORM_SYSTEM_DNS.to_owned());
                marked = true;
            }
            continue;
        }
        for entry in src.entries {
            lines.push(entry.line());
        }
    }
    if lines.is_empty() {
        return Err(CompilerError::ValidationFailed(
            "StormDNS resolved no resolvers".to_owned(),
        ));
    }
    Ok(lines)
}

pub(crate) struct SoarResolverPlan {
    pub(crate) direct: Vec<String>,
    pub(crate) candidates: Vec<String>,
    pub(crate) discover: bool,
    pub(crate) has_system: bool,
}

pub(crate) fn soar_resolvers(
    value: Option<&Value>,
    remote_lists: &BTreeMap<String, String>,
) -> Result<SoarResolverPlan, CompilerError> {
    let (sources, has_system, has_builtin) = parse_resolver_sources("soar", value, remote_lists)?;

    let total_static: usize = sources
        .iter()
        .filter(|src| src.kind != ResolverSourceKind::System)
        .map(|src| src.entries.len())
        .sum();
    if !has_system && total_static == 0 {
        return Err(CompilerError::ValidationFailed(
            "Soar resolved no resolvers".to_owned(),
        ));
    }

    let discover = has_builtin || total_static > SOAR_DIRECT_RESOLVER_LIMIT;
    let mut direct = Vec::new();
    let mut candidates = Vec::new();
    let mut marked_system = false;
    let mut direct_static_count = 0usize;

    for src in sources {
        if src.kind == ResolverSourceKind::System {
            if !marked_system {
                direct.push(SOAR_SYSTEM_DNS.to_owned());
                marked_system = true;
            }
            continue;
        }
        if !discover {
            for entry in src.entries {
                direct.push(entry.addr_port());
            }
            continue;
        }
        for entry in src.entries {
            if !src.bulk
                && src.kind == ResolverSourceKind::Literal
                && direct_static_count < SOAR_DIRECT_RESOLVER_LIMIT
            {
                direct.push(entry.addr_port());
                direct_static_count += 1;
            } else {
                candidates.push(entry.addr_port());
            }
        }
    }

    Ok(SoarResolverPlan {
        direct,
        candidates,
        discover,
        has_system,
    })
}
