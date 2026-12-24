//! Authored proxy chains: exit-hop cloning with `dialer-proxy`, hidden middle
//! groups, `include-all` pinning, `GLOBAL` synthesis, and cycle detection.

use std::collections::{HashMap, HashSet};

use fancy_regex::Regex as FancyRegex;
use serde_json::{Map, Value};

use crate::CompilerError;
use crate::authoring::scoped_rows;
use crate::defaults::{list_cloned, object_cloned, text};

#[derive(Clone, Debug)]
pub(crate) struct ProxyChain {
    pub(crate) name: String,
    pub(crate) hops: Vec<String>,
}

const CHAIN_GROUP_TYPES: &[&str] = &["select", "url-test", "fallback", "load-balance"];

const CHAIN_MEMBERSHIP_KEYS: &[&str] = &[
    "name",
    "type",
    "proxies",
    "use",
    "include-all",
    "include-all-proxies",
    "include-all-providers",
    "filter",
    "exclude-filter",
    "exclude-type",
    "hidden",
    "default-selected",
];

const CHAIN_RESERVED_NAMES: &[&str] = &[
    "DIRECT",
    "REJECT",
    "REJECT-DROP",
    "COMPATIBLE",
    "PASS",
    "PASS-RULE",
    "GLOBAL",
    "MATCH",
];

const UNCHAINED_PROXY_TYPES: &[&str] = &["direct", "dns", "reject", "rematch"];

fn is_reserved_name(name: &str) -> bool {
    CHAIN_RESERVED_NAMES.contains(&name)
}

pub(crate) fn authored_proxy_chains(
    authoring: Option<&Value>,
    profile_id: &str,
) -> Result<Vec<ProxyChain>, CompilerError> {
    let mut chains = Vec::new();
    for row in scoped_rows(authoring, "proxyChains", profile_id) {
        let Some(hops_arr) = row.get("hops").and_then(Value::as_array) else {
            return Err(CompilerError::ValidationFailed(
                "proxy chain hops must contain names".to_owned(),
            ));
        };
        let mut hops = Vec::with_capacity(hops_arr.len());
        for item in hops_arr {
            let Some(s) = item.as_str() else {
                return Err(CompilerError::ValidationFailed(
                    "proxy chain hops must contain names".to_owned(),
                ));
            };
            hops.push(s.to_owned());
        }
        if hops.len() < 2 || hops.len() > 3 {
            return Err(CompilerError::ValidationFailed(
                "proxy chain requires two or three hops".to_owned(),
            ));
        }
        let enabled = match row.get("enabled") {
            None => true,
            Some(Value::Bool(b)) => *b,
            Some(_) => {
                return Err(CompilerError::ValidationFailed(
                    "proxy chain enabled must be a boolean".to_owned(),
                ));
            }
        };
        if !enabled {
            continue;
        }
        let name = text(row.get("name")).to_owned();
        if name.trim().is_empty() {
            return Err(CompilerError::ValidationFailed(
                "proxy chain name is required".to_owned(),
            ));
        }
        chains.push(ProxyChain { name, hops });
    }
    Ok(chains)
}

pub(crate) fn apply_authored_proxy_chains(
    config: &mut Map<String, Value>,
    chains: &[ProxyChain],
) -> Result<(), CompilerError> {
    if chains.is_empty() {
        return Ok(());
    }

    let mut builder = ChainBuilder {
        proxies: Vec::new(),
        groups: list_cloned(config.get("proxy-groups")),
        proxy_by_name: HashMap::new(),
        group_by_name: HashMap::new(),
        providers: HashSet::new(),
        taken: HashSet::new(),
        chain_names: HashSet::new(),
        resolved: HashMap::new(),
    };

    let mut original_proxies = Vec::new();
    for proxy in list_cloned(config.get("proxies")) {
        let values = object_cloned(Some(&proxy));
        let name = text(values.get("name")).to_owned();
        if !name.is_empty() {
            builder.proxies.push(Value::Object(values.clone()));
            builder.proxy_by_name.insert(name.clone(), values);
            original_proxies.push(name);
        }
    }

    let mut original_groups = Vec::new();
    let mut has_global = false;
    for group in &builder.groups {
        let values = object_cloned(Some(group));
        let name = text(values.get("name")).to_owned();
        if !name.is_empty() {
            if name == "GLOBAL" {
                has_global = true;
            }
            builder.group_by_name.insert(name.clone(), values);
            original_groups.push(name);
        }
    }

    for name in object_cloned(config.get("proxy-providers")).keys() {
        builder.providers.insert(name.clone());
    }

    for name in builder.proxy_by_name.keys() {
        builder.taken.insert(name.clone());
    }
    for name in builder.group_by_name.keys() {
        builder.taken.insert(name.clone());
    }
    for name in &builder.providers {
        builder.taken.insert(name.clone());
    }
    for &name in CHAIN_RESERVED_NAMES {
        builder.taken.insert(name.to_owned());
    }

    for chain in chains {
        if builder.reserved(&chain.name) {
            return Err(CompilerError::ValidationFailed(format!(
                "proxy chain {} collides with an existing outbound",
                chain.name
            )));
        }
        builder.chain_names.insert(chain.name.clone());
        builder.taken.insert(chain.name.clone());
    }

    let pinned = builder.pin()?;
    builder.groups = pinned;
    builder.group_by_name.clear();
    for group in &builder.groups {
        let values = object_cloned(Some(group));
        let name = text(values.get("name")).to_owned();
        if !name.is_empty() {
            builder.group_by_name.insert(name, values);
        }
    }

    for chain in chains {
        let mut seen = HashSet::new();
        for (index, hop) in chain.hops.iter().enumerate() {
            if !seen.insert(hop.as_str()) {
                return Err(CompilerError::ValidationFailed(format!(
                    "proxy chain {} repeats hop {hop}",
                    chain.name
                )));
            }
            if builder.chain_names.contains(hop) {
                return Err(CompilerError::ValidationFailed(format!(
                    "proxy chain {} references a proxy chain",
                    chain.name
                )));
            }
            if index == 0 {
                builder.validate_entry(hop).map_err(|err| {
                    CompilerError::ValidationFailed(format!("proxy chain {}: {err}", chain.name))
                })?;
            } else {
                builder.validate_hop(hop).map_err(|err| {
                    CompilerError::ValidationFailed(format!("proxy chain {}: {err}", chain.name))
                })?;
            }
        }
    }

    for chain in chains {
        builder.build(chain)?;
    }

    if !has_global {
        let global = builder.global_group(&original_proxies, &original_groups, chains);
        builder.groups.push(Value::Object(global));
    }

    config.insert("proxies".to_owned(), Value::Array(builder.proxies));
    config.insert("proxy-groups".to_owned(), Value::Array(builder.groups));
    Ok(())
}

#[derive(Clone, Debug)]
struct ChainGroupResolution {
    leaves: Vec<String>,
    default_leaf: String,
}

struct ChainBuilder {
    proxies: Vec<Value>,
    groups: Vec<Value>,
    proxy_by_name: HashMap<String, Map<String, Value>>,
    group_by_name: HashMap<String, Map<String, Value>>,
    providers: HashSet<String>,
    taken: HashSet<String>,
    chain_names: HashSet<String>,
    resolved: HashMap<String, ChainGroupResolution>,
}

impl ChainBuilder {
    fn reserved(&self, name: &str) -> bool {
        name.is_empty()
            || is_reserved_name(name)
            || self.proxy_by_name.contains_key(name)
            || self.group_by_name.contains_key(name)
            || self.providers.contains(name)
            || self.chain_names.contains(name)
    }

    fn unique(&mut self, base: &str) -> String {
        let mut name = base.to_owned();
        let mut attempt = 2usize;
        while self.taken.contains(&name) {
            name = format!("{base} {attempt}");
            attempt += 1;
        }
        self.taken.insert(name.clone());
        name
    }

    fn validate_entry(&self, name: &str) -> Result<(), String> {
        if is_reserved_name(name) {
            return Err(format!("hop {name} is not a chainable proxy or group"));
        }
        if !self.proxy_by_name.contains_key(name) && !self.group_by_name.contains_key(name) {
            return Err(format!("hop {name} is missing"));
        }
        Ok(())
    }

    fn validate_hop(&mut self, name: &str) -> Result<(), String> {
        if is_reserved_name(name) {
            return Err(format!("hop {name} is not a chainable proxy or group"));
        }
        let mut visiting = HashSet::new();
        let resolved = self.resolve_hop(name, &mut visiting)?;
        for leaf in &resolved.leaves {
            self.chainable_leaf(leaf)?;
        }
        Ok(())
    }

    fn chainable_leaf(&self, name: &str) -> Result<(), String> {
        if is_reserved_name(name) {
            return Err(format!("hop {name} is not a chainable proxy or group"));
        }
        let Some(proxy) = self.proxy_by_name.get(name) else {
            return Err(format!("hop {name} is not an inline proxy"));
        };
        let kind = text(proxy.get("type")).to_ascii_lowercase();
        if UNCHAINED_PROXY_TYPES.contains(&kind.as_str()) {
            return Err(format!("hop {name} has a type that ignores dialer-proxy"));
        }
        if !text(proxy.get("dialer-proxy")).is_empty() {
            return Err(format!("hop {name} already uses a dialer-proxy"));
        }
        Ok(())
    }

    fn resolve_hop(
        &mut self,
        name: &str,
        visiting: &mut HashSet<String>,
    ) -> Result<ChainGroupResolution, String> {
        if self.proxy_by_name.contains_key(name) {
            return Ok(ChainGroupResolution {
                leaves: vec![name.to_owned()],
                default_leaf: name.to_owned(),
            });
        }
        let Some(group) = self.group_by_name.get(name).cloned() else {
            return Err(format!("hop {name} is missing"));
        };
        if let Some(cached) = self.resolved.get(name) {
            return Ok(cached.clone());
        }
        if !visiting.insert(name.to_owned()) {
            return Err(format!("hop group {name} forms a cycle"));
        }

        let result = (|| -> Result<ChainGroupResolution, String> {
            if !list_cloned(group.get("use")).is_empty()
                || group.get("include-all-providers").and_then(Value::as_bool) == Some(true)
            {
                return Err(format!("hop group {name} uses providers"));
            }
            let exclusions = self.group_exclusions(&group)?;
            let mut leaves = Vec::new();
            let mut seen = HashSet::new();
            let mut default_leaf = String::new();
            let selected = text(group.get("default-selected")).to_owned();

            for member in list_cloned(group.get("proxies")) {
                let member_name = text(Some(&member));
                if member_name.is_empty() || exclusions.is_excluded(self, member_name) {
                    continue;
                }
                let child = self.resolve_hop(member_name, visiting)?;
                if default_leaf.is_empty() || member_name == selected {
                    default_leaf = child.default_leaf;
                }
                for leaf in child.leaves {
                    if seen.insert(leaf.clone()) {
                        leaves.push(leaf);
                    }
                }
            }
            if leaves.is_empty() {
                return Err(format!("hop group {name} has no proxies"));
            }
            Ok(ChainGroupResolution {
                leaves,
                default_leaf,
            })
        })();

        visiting.remove(name);
        if let Ok(ref res) = result {
            self.resolved.insert(name.to_owned(), res.clone());
        }
        result
    }

    fn proxy_names_sorted(&self) -> Vec<String> {
        let mut names: Vec<String> = self.proxy_by_name.keys().cloned().collect();
        names.sort();
        names
    }

    fn build(&mut self, chain: &ProxyChain) -> Result<(), CompilerError> {
        let mut through = chain.hops[0].clone();
        for index in 1..chain.hops.len() {
            let hop = &chain.hops[index];
            let mut visiting = HashSet::new();
            let resolved = self
                .resolve_hop(hop, &mut visiting)
                .map_err(CompilerError::ValidationFailed)?;
            let is_exit = index == chain.hops.len() - 1;
            let mut clone_of: HashMap<String, String> = HashMap::new();
            let mut clones: Vec<Value> = Vec::with_capacity(resolved.leaves.len());

            for leaf in &resolved.leaves {
                let base = if is_exit {
                    format!("{leaf} · {}", chain.name)
                } else {
                    format!("{leaf} · {} {index}", chain.name)
                };
                let name = self.unique(&base);
                let mut clone = self.proxy_by_name.get(leaf).cloned().unwrap_or_default();
                clone.insert("name".to_owned(), Value::String(name.clone()));
                clone.insert("dialer-proxy".to_owned(), Value::String(through.clone()));
                self.proxies.push(Value::Object(clone));
                clone_of.insert(leaf.clone(), name.clone());
                clones.push(Value::String(name));
            }

            let source = self.group_by_name.get(hop).cloned();
            let default_selected = source
                .as_ref()
                .and_then(|_| clone_of.get(&resolved.default_leaf))
                .cloned()
                .unwrap_or_default();

            if is_exit {
                let group = chain_group(&chain.name, source.as_ref(), clones, &default_selected);
                self.groups.push(Value::Object(group));
                continue;
            }
            if source.is_none() {
                if let Some(cloned_name) = clone_of.get(hop) {
                    through = cloned_name.clone();
                }
                continue;
            }
            let name = self.unique(&format!("{} · {index}", chain.name));
            let mut group = chain_group(&name, source.as_ref(), clones, &default_selected);
            group.insert("hidden".to_owned(), Value::Bool(true));
            self.groups.push(Value::Object(group));
            through = name;
        }
        Ok(())
    }

    fn global_group(
        &self,
        original_proxies: &[String],
        original_groups: &[String],
        chains: &[ProxyChain],
    ) -> Map<String, Value> {
        let mut members: Vec<Value> = vec![
            Value::String("DIRECT".to_owned()),
            Value::String("REJECT".to_owned()),
        ];
        for name in original_proxies {
            let kind = self
                .proxy_by_name
                .get(name)
                .map(|p| text(p.get("type")).to_ascii_lowercase())
                .unwrap_or_default();
            if matches!(kind.as_str(), "pass" | "pass-rule") {
                continue;
            }
            members.push(Value::String(name.clone()));
        }
        for name in original_groups {
            members.push(Value::String(name.clone()));
        }
        for chain in chains {
            members.push(Value::String(chain.name.clone()));
        }
        let mut group = Map::new();
        group.insert("name".to_owned(), Value::String("GLOBAL".to_owned()));
        group.insert("type".to_owned(), Value::String("select".to_owned()));
        group.insert("proxies".to_owned(), Value::Array(members));
        group
    }

    fn pin(&self) -> Result<Vec<Value>, CompilerError> {
        let sorted_proxies = self.proxy_names_sorted();
        let mut pinned = Vec::with_capacity(self.groups.len());

        for entry in &self.groups {
            let group = object_cloned(Some(entry));
            let include_all = group.get("include-all").and_then(Value::as_bool) == Some(true);
            let includes_proxies = include_all
                || group.get("include-all-proxies").and_then(Value::as_bool) == Some(true);
            if !includes_proxies {
                pinned.push(Value::Object(group));
                continue;
            }
            let group_name = text(group.get("name"));
            let filters = chain_patterns(group.get("filter")).map_err(|err| {
                CompilerError::ValidationFailed(format!("group {group_name} filter: {err}"))
            })?;
            let exclusions = self
                .group_exclusions(&group)
                .map_err(CompilerError::ValidationFailed)?;

            let mut next = Map::new();
            for (k, v) in &group {
                if k != "include-all" && k != "include-all-proxies" {
                    next.insert(k.clone(), v.clone());
                }
            }

            let mut members: Vec<Value> = Vec::new();
            let mut seen: HashSet<String> = HashSet::new();
            let mut add = |name: &str| {
                if name.is_empty()
                    || seen.contains(name)
                    || (self.proxy_by_name.contains_key(name) && exclusions.is_excluded(self, name))
                {
                    return;
                }
                seen.insert(name.to_owned());
                members.push(Value::String(name.to_owned()));
            };

            for member in list_cloned(group.get("proxies")) {
                add(text(Some(&member)));
            }
            for name in &sorted_proxies {
                if filters.is_empty() || chain_matches(&filters, name) {
                    add(name);
                }
            }
            if include_all && !self.providers.is_empty() {
                next.insert("include-all-providers".to_owned(), Value::Bool(true));
            }
            let uses_providers = !list_cloned(next.get("use")).is_empty()
                || next.get("include-all-providers").and_then(Value::as_bool) == Some(true);
            if members.is_empty() && !uses_providers {
                let fallback = match text(group.get("empty-fallback")) {
                    "" => "COMPATIBLE",
                    other => other,
                };
                members.push(Value::String(fallback.to_owned()));
            }
            next.insert("proxies".to_owned(), Value::Array(members));
            pinned.push(Value::Object(next));
        }

        Ok(pinned)
    }

    fn group_exclusions(&self, group: &Map<String, Value>) -> Result<GroupExclusions, String> {
        let patterns = chain_patterns(group.get("exclude-filter"))
            .map_err(|err| format!("group {} exclude-filter: {err}", text(group.get("name"))))?;
        let mut types = HashSet::new();
        for kind in text(group.get("exclude-type")).split('|') {
            if !kind.is_empty() {
                types.insert(kind.to_ascii_lowercase());
            }
        }
        Ok(GroupExclusions { patterns, types })
    }

    fn adapter_type(&self, name: &str) -> String {
        let raw = if let Some(group) = self.group_by_name.get(name) {
            text(group.get("type"))
        } else if let Some(proxy) = self.proxy_by_name.get(name) {
            text(proxy.get("type"))
        } else if is_reserved_name(name) {
            name
        } else {
            ""
        };
        let normalized = raw.replace('-', "").to_ascii_lowercase();
        match normalized.as_str() {
            "ss" => "shadowsocks".to_owned(),
            "ssr" => "shadowsocksr".to_owned(),
            "select" => "selector".to_owned(),
            _ => normalized,
        }
    }
}

struct GroupExclusions {
    patterns: Vec<FancyRegex>,
    types: HashSet<String>,
}

impl GroupExclusions {
    fn is_excluded(&self, builder: &ChainBuilder, name: &str) -> bool {
        chain_matches(&self.patterns, name)
            || (!self.types.is_empty() && self.types.contains(&builder.adapter_type(name)))
    }
}

fn chain_group(
    name: &str,
    source: Option<&Map<String, Value>>,
    clones: Vec<Value>,
    default_selected: &str,
) -> Map<String, Value> {
    let mut group = Map::new();
    let mut group_type = "select".to_owned();
    if let Some(src) = source {
        for (k, v) in src {
            if CHAIN_MEMBERSHIP_KEYS.contains(&k.as_str()) {
                continue;
            }
            group.insert(k.clone(), v.clone());
        }
        let candidate = text(src.get("type"));
        if CHAIN_GROUP_TYPES.contains(&candidate) {
            group_type = candidate.to_owned();
        }
    }
    group.insert("name".to_owned(), Value::String(name.to_owned()));
    group.insert("type".to_owned(), Value::String(group_type.clone()));
    group.insert("proxies".to_owned(), Value::Array(clones));
    if group_type == "select" && !default_selected.is_empty() {
        group.insert(
            "default-selected".to_owned(),
            Value::String(default_selected.to_owned()),
        );
    }
    group
}

fn chain_matches(patterns: &[FancyRegex], name: &str) -> bool {
    patterns
        .iter()
        .any(|pattern| pattern.is_match(name).unwrap_or(false))
}

fn chain_patterns(value: Option<&Value>) -> Result<Vec<FancyRegex>, String> {
    let source = text(value);
    if source.is_empty() {
        return Ok(Vec::new());
    }
    let mut patterns = Vec::new();
    for part in source.split('`') {
        let compiled =
            FancyRegex::new(part).map_err(|_| "unsupported regular expression".to_owned())?;
        patterns.push(compiled);
    }
    Ok(patterns)
}
