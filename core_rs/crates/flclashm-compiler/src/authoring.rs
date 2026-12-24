//! Portable authoring declarations: custom profile assembly, authored rules,
//! scripts, rule providers, and proxy slot enumeration.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::{Map, Value};

use crate::crypto::md5_hex;
use crate::defaults::{join_posix_path, list_cloned, number_f64, object_cloned, text};
use crate::yaml::parse_profile;
use crate::{CompileInput, CompilerError};

const RULE_ACTIONS: &[&str] = &[
    "DOMAIN",
    "DOMAIN-SUFFIX",
    "DOMAIN-KEYWORD",
    "DOMAIN-REGEX",
    "DOMAIN-WILDCARD",
    "GEOSITE",
    "IP-CIDR",
    "IP-CIDR6",
    "IP-SUFFIX",
    "IP-ASN",
    "GEOIP",
    "SRC-GEOIP",
    "SRC-IP-ASN",
    "SRC-IP-CIDR",
    "SRC-IP-SUFFIX",
    "DST-PORT",
    "SRC-PORT",
    "IN-PORT",
    "IN-TYPE",
    "IN-USER",
    "IN-NAME",
    "REMATCH-NAME",
    "PROCESS-PATH",
    "PROCESS-PATH-REGEX",
    "PROCESS-PATH-WILDCARD",
    "PROCESS-NAME",
    "PROCESS-NAME-REGEX",
    "PROCESS-NAME-WILDCARD",
    "UID",
    "NETWORK",
    "DSCP",
    "RULE-SET",
    "AND",
    "OR",
    "NOT",
    "SUB-RULE",
    "MATCH",
];

pub(crate) fn authoring_collection(
    authoring: Option<&Value>,
    name: &str,
) -> Vec<Map<String, Value>> {
    authoring
        .and_then(Value::as_object)
        .and_then(|obj| obj.get(name))
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_object).cloned().collect())
        .unwrap_or_default()
}

pub(crate) fn authoring_id(value: Option<&Value>) -> String {
    let Some(val) = value else {
        return String::new();
    };
    if let Some(s) = val.as_str() {
        return s.to_owned();
    }
    if let Some(i) = val.as_i64() {
        return i.to_string();
    }
    if let Some(u) = val.as_u64() {
        return u.to_string();
    }
    String::new()
}

pub(crate) fn ordered_rows(mut rows: Vec<Map<String, Value>>) -> Vec<Map<String, Value>> {
    rows.sort_by(|a, b| {
        let oa = text(a.get("order"));
        let ob = text(b.get("order"));
        if oa == ob {
            std::cmp::Ordering::Equal
        } else if oa.is_empty() {
            std::cmp::Ordering::Greater
        } else if ob.is_empty() {
            std::cmp::Ordering::Less
        } else {
            oa.cmp(ob)
        }
    });
    rows
}

pub(crate) fn scoped_rows(
    authoring: Option<&Value>,
    collection: &str,
    profile_id: &str,
) -> Vec<Map<String, Value>> {
    ordered_rows(authoring_collection(authoring, collection))
        .into_iter()
        .filter(|row| text(row.get("profileId")) == profile_id)
        .collect()
}

pub(crate) fn rule_action(row: &Map<String, Value>) -> String {
    text(row.get("ruleAction"))
        .to_ascii_uppercase()
        .replace('_', "-")
}

pub(crate) fn rule_line(row: &Map<String, Value>) -> Result<String, CompilerError> {
    let action = rule_action(row);
    if !RULE_ACTIONS.contains(&action.as_str()) {
        return Err(CompilerError::ValidationFailed(
            "unsupported rule action".to_owned(),
        ));
    }
    let payload = if action == "RULE-SET" {
        text(row.get("ruleProvider"))
    } else {
        text(row.get("content"))
    };
    let target = if action == "SUB-RULE" {
        text(row.get("subRule"))
    } else {
        text(row.get("ruleTarget"))
    };
    if target.is_empty() || target.contains([',', '\r', '\n', '\0']) {
        return Err(CompilerError::ValidationFailed(
            "rule target is required".to_owned(),
        ));
    }
    let mut fields: Vec<&str> = vec![action.as_str()];
    if action != "MATCH" {
        if payload.is_empty() || payload.contains(['\r', '\n', '\0']) {
            return Err(CompilerError::ValidationFailed(
                "rule payload is required".to_owned(),
            ));
        }
        fields.push(payload);
    }
    fields.push(target);
    if matches!(
        action.as_str(),
        "GEOIP" | "IP-ASN" | "IP-CIDR" | "IP-CIDR6" | "IP-SUFFIX" | "RULE-SET"
    ) {
        if row.get("src").and_then(Value::as_bool) == Some(true) {
            fields.push("src");
        }
        if row.get("noResolve").and_then(Value::as_bool) == Some(true) {
            fields.push("no-resolve");
        }
    }
    Ok(fields.join(","))
}

pub(crate) fn parse_rule(line: &str) -> Result<Map<String, Value>, CompilerError> {
    let fields: Vec<&str> = line.split(',').map(str::trim).collect();
    if fields.is_empty() {
        return Err(CompilerError::ValidationFailed(
            "unsupported rule action".to_owned(),
        ));
    }
    let action = fields[0].to_ascii_uppercase();
    let mut row = Map::new();
    row.insert(
        "ruleAction".to_owned(),
        Value::String(action.replace('-', "_")),
    );
    let rest = &fields[1..];
    if action == "MATCH" {
        if rest.len() == 1 {
            row.insert("ruleTarget".to_owned(), Value::String(rest[0].to_owned()));
        }
    } else if matches!(action.as_str(), "AND" | "OR" | "NOT" | "SUB-RULE")
        || action.ends_with("REGEX")
    {
        if rest.len() > 1 {
            row.insert(
                "content".to_owned(),
                Value::String(rest[..rest.len() - 1].join(",")),
            );
            let key = if action == "SUB-RULE" {
                "subRule"
            } else {
                "ruleTarget"
            };
            row.insert(
                key.to_owned(),
                Value::String(rest[rest.len() - 1].to_owned()),
            );
        }
    } else if rest.len() >= 2 {
        let key = if action == "RULE-SET" {
            "ruleProvider"
        } else {
            "content"
        };
        row.insert(key.to_owned(), Value::String(rest[0].to_owned()));
        row.insert("ruleTarget".to_owned(), Value::String(rest[1].to_owned()));
        for &param in &rest[2..] {
            match param {
                "src" => {
                    row.insert("src".to_owned(), Value::Bool(true));
                }
                "no-resolve" => {
                    row.insert("noResolve".to_owned(), Value::Bool(true));
                }
                _ => {
                    return Err(CompilerError::ValidationFailed(
                        "unsupported rule parameter".to_owned(),
                    ));
                }
            }
        }
    }
    let _ = rule_line(&row)?;
    Ok(row)
}

pub(crate) fn current_script(settings: &Map<String, Value>) -> String {
    let scripts = object_cloned(settings.get("scriptProps"));
    let id = text(scripts.get("currentId"));
    if id.is_empty() {
        return String::new();
    }
    for entry in list_cloned(scripts.get("scripts")) {
        let script = object_cloned(Some(&entry));
        if text(script.get("id")) == id {
            return text(script.get("content")).to_owned();
        }
    }
    String::new()
}

pub(crate) fn authored_script(input: &CompileInput) -> Result<String, CompilerError> {
    let Some(profile) = &input.profile else {
        return Ok(current_script(&input.settings));
    };
    let metadata = &profile.metadata;
    if text(metadata.get("type")) == "custom" {
        return Ok(String::new());
    }
    let Some(extend) = metadata.get("extendType") else {
        return Ok(current_script(&input.settings));
    };
    if extend.as_str() != Some("script") {
        return Ok(String::new());
    }
    let id = authoring_id(metadata.get("scriptId"));
    if id.is_empty() {
        return Ok(String::new());
    }
    for row in authoring_collection(input.authoring.as_ref(), "scripts") {
        if authoring_id(row.get("id")) == id {
            let Some(content) = row.get("content") else {
                return Err(CompilerError::ValidationFailed(
                    "selected script content is unavailable".to_owned(),
                ));
            };
            return Ok(text(Some(content)).to_owned());
        }
    }
    Err(CompilerError::ValidationFailed(
        "selected script is unavailable".to_owned(),
    ))
}

pub(crate) fn authored_rules(
    config: &Map<String, Value>,
    input: &CompileInput,
    script: &str,
) -> Result<Vec<Value>, CompilerError> {
    let mut rules = list_cloned(config.get("rules"));
    let Some(profile) = &input.profile else {
        return Ok(rules);
    };
    if text(profile.metadata.get("type")) == "custom" || !script.is_empty() {
        return Ok(rules);
    }
    if let Some(extend) = profile.metadata.get("extendType")
        && extend.as_str() != Some("standard")
    {
        return Ok(rules);
    }
    let id = &profile.id;
    let mut disabled = HashSet::new();
    for row in scoped_rows(input.authoring.as_ref(), "disabledRules", id) {
        disabled.insert(authoring_id(row.get("ruleId")));
    }

    let raw_target = text(profile.metadata.get("matchTarget")).trim().to_owned();
    let target = if !raw_target.is_empty() {
        if raw_target.contains([',', '\r', '\n', '\0']) {
            return Err(CompilerError::ValidationFailed(
                "invalid match target".to_owned(),
            ));
        }
        rules = retarget_terminal_match(&rules, &raw_target);
        raw_target
    } else {
        last_match_target(&rules)
    };

    let mut extra = Vec::new();
    for pid in [id.as_str(), ""] {
        for row in scoped_rows(input.authoring.as_ref(), "rules", pid) {
            if disabled.contains(&authoring_id(row.get("id"))) {
                continue;
            }
            let mut row_copy = row.clone();
            if text(row_copy.get("ruleTarget")).eq_ignore_ascii_case("MATCH") && !target.is_empty()
            {
                row_copy.insert("ruleTarget".to_owned(), Value::String(target.clone()));
            }
            let line = rule_line(&row_copy)?;
            extra.push(Value::String(line));
        }
    }
    extra.extend(rules);
    Ok(extra)
}

fn last_match_target(rules: &[Value]) -> String {
    for rule in rules.iter().rev() {
        if let Ok(parsed) = parse_rule(text(Some(rule)))
            && rule_action(&parsed) == "MATCH"
        {
            return text(parsed.get("ruleTarget")).to_owned();
        }
    }
    String::new()
}

fn retarget_terminal_match(rules: &[Value], target: &str) -> Vec<Value> {
    let mut out = rules.to_vec();
    for slot in out.iter_mut().rev() {
        if let Ok(parsed) = parse_rule(text(Some(slot)))
            && rule_action(&parsed) == "MATCH"
        {
            *slot = Value::String(format!("MATCH,{target}"));
            break;
        }
    }
    out
}

pub(crate) fn custom_config(
    input: &CompileInput,
    profiles_dir: &str,
) -> Result<Map<String, Value>, CompilerError> {
    let profile = input.profile.as_ref().ok_or_else(|| {
        CompilerError::ValidationFailed("profile is required for custom config".to_owned())
    })?;
    let id = &profile.id;
    let mut groups: Vec<Value> = Vec::new();
    let mut named: HashSet<String> = HashSet::new();
    let mut used: HashSet<String> = HashSet::new();
    let mut all_proxies = false;
    let mut all_providers = false;

    for row in scoped_rows(input.authoring.as_ref(), "proxyGroups", id) {
        let group = group_definition(&row);
        for proxy in list_cloned(group.get("proxies")) {
            named.insert(text(Some(&proxy)).to_owned());
        }
        let fallback = text(group.get("empty-fallback"));
        if !fallback.is_empty() {
            named.insert(fallback.to_owned());
        }
        for provider in list_cloned(group.get("use")) {
            used.insert(text(Some(&provider)).to_owned());
        }
        all_proxies |= group.get("include-all-proxies").and_then(Value::as_bool) == Some(true);
        all_providers |= group.get("include-all-providers").and_then(Value::as_bool) == Some(true);
        groups.push(Value::Object(group));
    }

    let profile_rules = scoped_rows(input.authoring.as_ref(), "rules", id);
    for rule in &profile_rules {
        let target = text(rule.get("ruleTarget"));
        if !target.is_empty() && rule_action(rule) != "SUB-RULE" {
            named.insert(target.to_owned());
        }
    }

    for row in scoped_rows(input.authoring.as_ref(), "proxyChains", id) {
        if row.get("enabled").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        for hop in list_cloned(row.get("hops")) {
            named.insert(text(Some(&hop)).to_owned());
        }
    }

    let mut dialers: HashMap<String, String> = HashMap::new();
    for row in scoped_rows(input.authoring.as_ref(), "proxyDialers", id) {
        dialers.insert(
            authoring_id(row.get("proxyId")),
            text(row.get("target")).to_owned(),
        );
    }

    let mut defs: Vec<Map<String, Value>> = Vec::new();
    let mut by_name: HashMap<String, Map<String, Value>> = HashMap::new();
    let mut dial_by_name: HashMap<String, String> = HashMap::new();
    for row in ordered_rows(authoring_collection(
        input.authoring.as_ref(),
        "customProxies",
    )) {
        let mut def = object_cloned(row.get("definition"));
        let name = text(def.get("name")).to_owned();
        def.shift_remove("dialer-proxy");
        if let Some(dialer) = dialers.get(&authoring_id(row.get("id")))
            && !dialer.is_empty()
        {
            def.insert("dialer-proxy".to_owned(), Value::String(dialer.clone()));
            dial_by_name.insert(name.clone(), dialer.clone());
        }
        by_name.insert(name, def.clone());
        defs.push(def);
    }

    fn include_dep(
        name: &str,
        by_name: &HashMap<String, Map<String, Value>>,
        dial_by_name: &HashMap<String, String>,
        groups: &[Value],
        named: &mut HashSet<String>,
        visiting: &mut HashSet<String>,
        done: &mut HashSet<String>,
    ) -> Result<(), CompilerError> {
        if visiting.contains(name) {
            return Err(CompilerError::ValidationFailed(
                "cyclic custom dialer chain".to_owned(),
            ));
        }
        if done.contains(name) {
            return Ok(());
        }
        visiting.insert(name.to_owned());
        if by_name.contains_key(name) {
            named.insert(name.to_owned());
            if let Some(target) = dial_by_name.get(name)
                && !target.is_empty()
            {
                include_dep(target, by_name, dial_by_name, groups, named, visiting, done)?;
            }
        }
        for entry in groups {
            if let Some(g) = entry.as_object()
                && text(g.get("name")) == name
            {
                for p in list_cloned(g.get("proxies")) {
                    include_dep(
                        text(Some(&p)),
                        by_name,
                        dial_by_name,
                        groups,
                        named,
                        visiting,
                        done,
                    )?;
                }
            }
        }
        visiting.remove(name);
        done.insert(name.to_owned());
        Ok(())
    }

    let initial_named: Vec<String> = named.iter().cloned().collect();
    let mut visiting = HashSet::new();
    let mut done = HashSet::new();
    for name in initial_named {
        include_dep(
            &name,
            &by_name,
            &dial_by_name,
            &groups,
            &mut named,
            &mut visiting,
            &mut done,
        )?;
    }

    let proxies: Vec<Value> = defs
        .into_iter()
        .filter(|def| all_proxies || named.contains(text(def.get("name"))))
        .map(Value::Object)
        .collect();

    let mut providers = Map::new();
    let options = object_cloned(
        profile
            .metadata
            .get("overrides")
            .and_then(Value::as_object)
            .and_then(|o| o.get("proxy-providers")),
    );
    for source in input.profiles.values() {
        let mut label = text(source.metadata.get("label")).to_owned();
        if label.is_empty() {
            label.clone_from(&source.id);
        }
        if !all_providers && !used.contains(&label) {
            continue;
        }
        if source.source_missing {
            return Err(CompilerError::ValidationFailed(format!(
                "provider {label} source is unavailable"
            )));
        }
        let (parsed, _) = parse_profile(&source.text)
            .map_err(|err| CompilerError::ValidationFailed(format!("provider {label}: {err}")))?;
        let payload = list_cloned(parsed.get("proxies"));
        let mut entry = Map::new();
        entry.insert("type".to_owned(), Value::String("inline".to_owned()));
        entry.insert("payload".to_owned(), Value::Array(payload));
        for (k, v) in provider_definition(&object_cloned(options.get(&label))) {
            entry.insert(k, v);
        }
        providers.insert(label, Value::Object(entry));
    }

    let mut config = object_cloned(profile.metadata.get("customConfig"));
    config.insert("proxies".to_owned(), Value::Array(proxies));
    config.insert("proxy-groups".to_owned(), Value::Array(groups));
    config.insert(
        "proxy-providers".to_owned(),
        Value::Object(providers.clone()),
    );
    config.insert("rule-providers".to_owned(), Value::Object(Map::new()));
    config.insert("rules".to_owned(), Value::Array(Vec::new()));

    for name in &used {
        if !providers.contains_key(name) {
            return Err(CompilerError::ValidationFailed(format!(
                "missing proxy provider {name}"
            )));
        }
    }

    let mut rules = Vec::with_capacity(profile_rules.len());
    for row in &profile_rules {
        rules.push(Value::String(rule_line(row)?));
    }
    config.insert("rules".to_owned(), Value::Array(rules));
    inject_rule_providers(&mut config, input, profiles_dir)?;
    Ok(config)
}

fn group_definition(row: &Map<String, Value>) -> Map<String, Value> {
    const FIELDS: &[&str] = &[
        "name",
        "type",
        "proxies",
        "use",
        "use-position",
        "interval",
        "lazy",
        "disable-udp",
        "url",
        "timeout",
        "max-failed-times",
        "filter",
        "exclude-filter",
        "exclude-type",
        "expected-status",
        "tolerance",
        "strategy",
        "hash-key",
        "default-selected",
        "empty-fallback",
        "include-all-proxies",
        "include-all-providers",
        "hidden",
        "icon",
    ];
    let mut out = Map::new();
    for &key in FIELDS {
        let Some(value) = row.get(key) else {
            continue;
        };
        if value.is_null() || value.as_str() == Some("") {
            continue;
        }
        if matches!(key, "proxies" | "use") && list_cloned(Some(value)).is_empty() {
            continue;
        }
        out.insert(key.to_owned(), value.clone());
    }
    if row.get("include-all").and_then(Value::as_bool) == Some(true) {
        out.insert("include-all-proxies".to_owned(), Value::Bool(true));
        out.insert("include-all-providers".to_owned(), Value::Bool(true));
    }
    let kind = text(row.get("type"));
    if kind != "url-test" {
        out.shift_remove("tolerance");
    }
    if kind != "select" {
        out.shift_remove("default-selected");
    }
    if kind != "load-balance" {
        out.shift_remove("strategy");
        out.shift_remove("hash-key");
    } else if text(row.get("strategy")) == "round-robin" {
        out.shift_remove("hash-key");
    }

    let mut positions = Map::new();
    let count = list_cloned(row.get("proxies")).len() as f64;
    let use_pos = object_cloned(row.get("use-position"));
    for provider in list_cloned(row.get("use")) {
        let name = text(Some(&provider));
        if let Some(n) = number_f64(use_pos.get(name))
            && n < count
        {
            let clamped = if n < 0.0 { 0 } else { n as i64 };
            positions.insert(name.to_owned(), Value::from(clamped));
        }
    }
    if !positions.is_empty() {
        out.insert("use-position".to_owned(), Value::Object(positions));
    } else {
        out.shift_remove("use-position");
    }
    out
}

fn provider_definition(row: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for key in ["filter", "exclude-filter"] {
        if let Some(v) = row.get(key)
            && !v.is_null()
        {
            out.insert(key.to_owned(), v.clone());
        }
    }
    let mut check = object_cloned(row.get("health-check"));
    check.retain(|_, v| !v.is_null() && v.as_str() != Some(""));
    if !check.is_empty() {
        check.insert("enable".to_owned(), Value::Bool(true));
        if text(check.get("url")).is_empty() {
            check.insert(
                "url".to_owned(),
                Value::String("https://www.gstatic.com/generate_204".to_owned()),
            );
        }
        out.insert("health-check".to_owned(), Value::Object(check));
    }
    let mut overrides = object_cloned(row.get("override"));
    overrides.retain(|_, v| !v.is_null() && v.as_str() != Some(""));
    if !overrides.is_empty() {
        out.insert("override".to_owned(), Value::Object(overrides));
    }
    out
}

pub(crate) fn inject_rule_providers(
    config: &mut Map<String, Value>,
    input: &CompileInput,
    profiles_dir: &str,
) -> Result<(), CompilerError> {
    let mut used = HashSet::new();
    fn scan(value: &Value, used: &mut HashSet<String>) {
        match value {
            Value::String(s) => {
                for part in s.split("rule-set:").skip(1) {
                    let first = first_rule_set_token(part);
                    for name in first.split(',') {
                        if !name.is_empty() {
                            used.insert(name.to_owned());
                        }
                    }
                }
                let fields: Vec<&str> = s.split(',').collect();
                for (i, field) in fields.iter().enumerate() {
                    if field.trim_matches(|c| matches!(c, ' ' | '(' | ')')) == "RULE-SET"
                        && i + 1 < fields.len()
                    {
                        let name = fields[i + 1].trim_matches(|c| matches!(c, ' ' | '(' | ')'));
                        if !name.is_empty() {
                            used.insert(name.to_owned());
                        }
                    }
                }
            }
            Value::Array(arr) => {
                for item in arr {
                    scan(item, used);
                }
            }
            Value::Object(obj) => {
                for (k, v) in obj {
                    scan(&Value::String(k.clone()), used);
                    scan(v, used);
                }
            }
            _ => {}
        }
    }

    if let Some(rules) = config.get("rules") {
        scan(rules, &mut used);
    }
    if let Some(overrides) = input
        .profile
        .as_ref()
        .and_then(|p| p.metadata.get("overrides"))
    {
        scan(overrides, &mut used);
    }

    let mut providers = object_cloned(config.get("rule-providers"));
    for row in authoring_collection(input.authoring.as_ref(), "clashProviders") {
        let label = text(row.get("label")).to_owned();
        if !used.contains(&label) || providers.get(&label).is_some_and(|v| !v.is_null()) {
            continue;
        }
        let def = pure_rule_provider(&row, profiles_dir).map_err(|err| {
            CompilerError::ValidationFailed(format!("rule provider {label}: {err}"))
        })?;
        providers.insert(label, Value::Object(def));
    }
    config.insert(
        "rule-providers".to_owned(),
        Value::Object(providers.clone()),
    );

    let mut missing: Vec<&String> = used
        .iter()
        .filter(|name| !providers.get(*name).is_some_and(|v| !v.is_null()))
        .collect();
    missing.sort();
    if let Some(name) = missing.first() {
        return Err(CompilerError::ValidationFailed(format!(
            "missing rule provider {name}"
        )));
    }
    Ok(())
}

fn pure_rule_provider(
    row: &Map<String, Value>,
    profiles_dir: &str,
) -> Result<Map<String, Value>, CompilerError> {
    let behavior = match text(row.get("behavior")) {
        "" => "classical",
        other => other,
    };
    let format = match text(row.get("format")) {
        "" => "yaml",
        other => other,
    };
    let mut def = Map::new();
    def.insert("behavior".to_owned(), Value::String(behavior.to_owned()));
    def.insert("format".to_owned(), Value::String(format.to_owned()));

    let has_content = !text(row.get("contentBase64")).is_empty()
        || row.get("content").is_some_and(|v| !v.is_null());
    if !has_content {
        let address = text(row.get("url"));
        if !address.is_empty() {
            let id_addr = format!("{}@{address}", authoring_id(row.get("id")));
            let path = join_posix_path(&[
                profiles_dir,
                "providers",
                "authoring",
                &md5_hex(id_addr.as_bytes()),
            ]);
            def.insert("type".to_owned(), Value::String("http".to_owned()));
            def.insert("url".to_owned(), Value::String(address.to_owned()));
            def.insert("interval".to_owned(), Value::from(86400));
            def.insert("path".to_owned(), Value::String(path));
            return Ok(def);
        }
        return Err(CompilerError::ValidationFailed(
            "resource has no content".to_owned(),
        ));
    }

    // Pure compiler has no filesystem access; inline rule-set payloads require
    // an external resource compiler/materializer in the service layer.
    Err(CompilerError::ValidationFailed(
        "private resource directory is required".to_owned(),
    ))
}

fn first_rule_set_token(part: &str) -> &str {
    part.split([')', '(', '#', ' '])
        .find(|s| !s.is_empty())
        .unwrap_or("")
}

/// Identifies a proxy slot inside `config["proxies"]` or an inline
/// `config["proxy-providers"][provider]["payload"]`.
#[derive(Clone, Debug)]
pub(crate) enum ProxySlotRef {
    TopLevel(usize),
    InlineProvider { provider: String, index: usize },
}

/// Enumerates all proxy slots in deterministic order: top-level `proxies` first,
/// then inline `proxy-providers` in lexicographical provider-name order.
pub(crate) fn proxy_slots(config: &Map<String, Value>) -> Vec<ProxySlotRef> {
    let mut slots = Vec::new();
    if let Some(proxies) = config.get("proxies").and_then(Value::as_array) {
        for index in 0..proxies.len() {
            slots.push(ProxySlotRef::TopLevel(index));
        }
    }
    if let Some(providers) = config.get("proxy-providers").and_then(Value::as_object) {
        let sorted: BTreeMap<&String, &Value> = providers.iter().collect();
        for (name, provider_val) in sorted {
            if let Some(provider) = provider_val.as_object()
                && text(provider.get("type")) == "inline"
                && let Some(payload) = provider.get("payload").and_then(Value::as_array)
            {
                for index in 0..payload.len() {
                    slots.push(ProxySlotRef::InlineProvider {
                        provider: name.clone(),
                        index,
                    });
                }
            }
        }
    }
    slots
}

pub(crate) fn get_proxy_slot<'a>(
    config: &'a Map<String, Value>,
    slot: &ProxySlotRef,
) -> Option<&'a Value> {
    match slot {
        ProxySlotRef::TopLevel(index) => config
            .get("proxies")
            .and_then(Value::as_array)
            .and_then(|arr| arr.get(*index)),
        ProxySlotRef::InlineProvider { provider, index } => config
            .get("proxy-providers")
            .and_then(Value::as_object)
            .and_then(|providers| providers.get(provider))
            .and_then(Value::as_object)
            .and_then(|p| p.get("payload"))
            .and_then(Value::as_array)
            .and_then(|arr| arr.get(*index)),
    }
}

pub(crate) fn set_proxy_slot(
    config: &mut Map<String, Value>,
    slot: &ProxySlotRef,
    replacement: Value,
) {
    match slot {
        ProxySlotRef::TopLevel(index) => {
            if let Some(arr) = config.get_mut("proxies").and_then(Value::as_array_mut)
                && let Some(cell) = arr.get_mut(*index)
            {
                *cell = replacement;
            }
        }
        ProxySlotRef::InlineProvider { provider, index } => {
            if let Some(arr) = config
                .get_mut("proxy-providers")
                .and_then(Value::as_object_mut)
                .and_then(|providers| providers.get_mut(provider))
                .and_then(Value::as_object_mut)
                .and_then(|p| p.get_mut("payload"))
                .and_then(Value::as_array_mut)
                && let Some(cell) = arr.get_mut(*index)
            {
                *cell = replacement;
            }
        }
    }
}
