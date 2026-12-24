//! YAML 1.2 profile parser with legacy last-merge-wins semantics, `short-id`
//! retagging, cycle/depth/expansion guards, and declaration-order tracking.

use std::collections::{HashMap, HashSet};

use granit_parser::{Event, Options, Parser, ScalarStyle, Tag};
use serde_json::{Map, Number, Value};

use crate::CompilerError;

/// Maximum raw YAML profile size (16 MiB).
const MAX_PROFILE_BYTES: usize = 16 << 20;

/// Bounds values materialized through YAML aliases ("billion laughs" guard).
const MAX_ALIAS_EXPANSION: usize = 2_000_000;

/// Bounds cumulative scalar bytes materialized through YAML aliases (CWE-400 guard).
const MAX_ALIAS_BYTES: usize = MAX_PROFILE_BYTES * 2;

/// Bounds nesting depth, including nesting reached through aliases.
const MAX_YAML_DEPTH: usize = 128;

/// Bounds nodes visited/copied during `short-id` retagging.
const MAX_SHORT_ID_NODES: usize = 500_000;

#[derive(Clone, Debug)]
enum YamlTag {
    None,
    Core(String),
    Other,
}

impl YamlTag {
    fn from_opt(tag: Option<&Tag>) -> Self {
        let Some(tag) = tag else {
            return Self::None;
        };
        if let Some(suffix) = tag.suffix_in_namespace("tag:yaml.org,2002:") {
            return Self::Core(suffix.into_owned());
        }
        let (handle, suffix) = tag.parts();
        if handle == "!!" {
            return Self::Core(suffix.to_owned());
        }
        Self::Other
    }

    fn is_explicit(&self) -> bool {
        !matches!(self, Self::None)
    }

    fn core_name(&self) -> Option<&str> {
        match self {
            Self::Core(name) => Some(name.as_str()),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
enum YamlNode {
    Scalar {
        value: String,
        style: ScalarStyle,
        tag: YamlTag,
    },
    Seq {
        items: Vec<usize>,
        tag: YamlTag,
    },
    Map {
        entries: Vec<(usize, usize)>,
        tag: YamlTag,
    },
    Alias {
        target: usize,
    },
}

struct Arena {
    nodes: Vec<YamlNode>,
}

impl Arena {
    fn new() -> Self {
        Self { nodes: Vec::new() }
    }

    fn push(&mut self, node: YamlNode) -> usize {
        let id = self.nodes.len();
        self.nodes.push(node);
        id
    }
}

enum BuildFrame {
    Seq {
        items: Vec<usize>,
        anchor: usize,
        tag: YamlTag,
    },
    Map {
        entries: Vec<(usize, usize)>,
        pending_key: Option<usize>,
        anchor: usize,
        tag: YamlTag,
    },
}

/// Parses a YAML profile document into a normalized JSON object and returns the
/// declaration order of `dns.nameserver-policy` keys (if present).
pub(crate) fn parse_profile(
    text: &str,
) -> Result<(Map<String, Value>, Vec<String>), CompilerError> {
    if text.len() > MAX_PROFILE_BYTES {
        return Err(CompilerError::ValidationFailed(
            "profile exceeds size limit".to_owned(),
        ));
    }

    let (mut arena, root_id) = build_ast(text)?;

    if !matches!(arena.nodes.get(root_id), Some(YamlNode::Map { .. })) {
        return Err(CompilerError::ValidationFailed(
            "profile root must be a YAML map".to_owned(),
        ));
    }

    // Retag unquoted numeric `short-id` scalars so leading zeroes survive.
    let mut short_id_budget = ShortIdBudget { nodes: 0 };
    retag_short_ids(&mut arena, root_id, 0, &mut short_id_budget)?;

    let mut materializer = Materializer {
        arena: &arena,
        stack: HashSet::new(),
        expanded: 0,
        expanded_bytes: 0,
    };
    let root_value = materializer.materialize(root_id, 0, false)?;
    let Value::Object(root_map) = root_value else {
        return Err(CompilerError::ValidationFailed(
            "profile root must be a YAML map".to_owned(),
        ));
    };

    let policy_order = mapping_value(&arena, root_id, "dns")
        .and_then(|dns_node| mapping_value(&arena, dns_node, "nameserver-policy"))
        .map(|policy_node| mapping_key_order(&arena, policy_node, 0))
        .unwrap_or_default();

    Ok((root_map, policy_order))
}

fn build_ast(text: &str) -> Result<(Arena, usize), CompilerError> {
    let mut options = Options::default();
    options.emit_comments = false;

    let mut arena = Arena::new();
    let mut frames: Vec<BuildFrame> = Vec::new();
    let mut anchors: HashMap<usize, usize> = HashMap::new();
    let mut active_anchors: HashSet<usize> = HashSet::new();
    let mut doc_count: usize = 0;
    let mut root_id: Option<usize> = None;

    for ev in Parser::new_from_str_with_options(text, options) {
        let (event, _span) =
            ev.map_err(|err| CompilerError::ValidationFailed(format!("yaml: {}", err.info())))?;
        match event {
            Event::DocumentStart(..) => {
                doc_count += 1;
                if doc_count > 1 {
                    return Err(CompilerError::ValidationFailed(
                        "profile must contain a single YAML document".to_owned(),
                    ));
                }
            }
            Event::DocumentEnd => {}
            Event::Scalar(value, style, anchor, tag) => {
                if doc_count > 1 {
                    return Err(CompilerError::ValidationFailed(
                        "profile must contain a single YAML document".to_owned(),
                    ));
                }
                let node_id = arena.push(YamlNode::Scalar {
                    value: value.into_owned(),
                    style,
                    tag: YamlTag::from_opt(tag.as_deref()),
                });
                if anchor != 0 {
                    anchors.insert(anchor, node_id);
                }
                attach_node(&mut frames, &mut root_id, node_id)?;
            }
            Event::SequenceStart(_style, anchor, tag) => {
                if doc_count > 1 {
                    return Err(CompilerError::ValidationFailed(
                        "profile must contain a single YAML document".to_owned(),
                    ));
                }
                if frames.len() > MAX_YAML_DEPTH {
                    return Err(CompilerError::ValidationFailed(
                        "profile structure exceeds limits".to_owned(),
                    ));
                }
                if anchor != 0 {
                    active_anchors.insert(anchor);
                }
                frames.push(BuildFrame::Seq {
                    items: Vec::new(),
                    anchor,
                    tag: YamlTag::from_opt(tag.as_deref()),
                });
            }
            Event::SequenceEnd => {
                let Some(BuildFrame::Seq { items, anchor, tag }) = frames.pop() else {
                    return Err(CompilerError::ValidationFailed(
                        "unexpected YAML sequence end".to_owned(),
                    ));
                };
                if anchor != 0 {
                    active_anchors.remove(&anchor);
                }
                let node_id = arena.push(YamlNode::Seq { items, tag });
                if anchor != 0 {
                    anchors.insert(anchor, node_id);
                }
                attach_node(&mut frames, &mut root_id, node_id)?;
            }
            Event::MappingStart(_style, anchor, tag) => {
                if doc_count > 1 {
                    return Err(CompilerError::ValidationFailed(
                        "profile must contain a single YAML document".to_owned(),
                    ));
                }
                if frames.len() > MAX_YAML_DEPTH {
                    return Err(CompilerError::ValidationFailed(
                        "profile structure exceeds limits".to_owned(),
                    ));
                }
                if anchor != 0 {
                    active_anchors.insert(anchor);
                }
                frames.push(BuildFrame::Map {
                    entries: Vec::new(),
                    pending_key: None,
                    anchor,
                    tag: YamlTag::from_opt(tag.as_deref()),
                });
            }
            Event::MappingEnd => {
                let Some(BuildFrame::Map {
                    entries,
                    pending_key,
                    anchor,
                    tag,
                }) = frames.pop()
                else {
                    return Err(CompilerError::ValidationFailed(
                        "unexpected YAML mapping end".to_owned(),
                    ));
                };
                if pending_key.is_some() {
                    return Err(CompilerError::ValidationFailed(
                        "dangling YAML mapping key".to_owned(),
                    ));
                }
                if anchor != 0 {
                    active_anchors.remove(&anchor);
                }
                let node_id = arena.push(YamlNode::Map { entries, tag });
                if anchor != 0 {
                    anchors.insert(anchor, node_id);
                }
                attach_node(&mut frames, &mut root_id, node_id)?;
            }
            Event::Alias(anchor_id) => {
                if active_anchors.contains(&anchor_id) {
                    return Err(CompilerError::ValidationFailed(
                        "cyclic YAML alias".to_owned(),
                    ));
                }
                let Some(&target) = anchors.get(&anchor_id) else {
                    return Err(CompilerError::ValidationFailed(
                        "unknown YAML alias".to_owned(),
                    ));
                };
                let node_id = arena.push(YamlNode::Alias { target });
                attach_node(&mut frames, &mut root_id, node_id)?;
            }
            _ => {}
        }
    }

    let root = root_id.ok_or_else(|| {
        CompilerError::ValidationFailed("profile root must be a YAML map".to_owned())
    })?;
    Ok((arena, root))
}

fn attach_node(
    frames: &mut [BuildFrame],
    root_id: &mut Option<usize>,
    node_id: usize,
) -> Result<(), CompilerError> {
    match frames.last_mut() {
        None => {
            if root_id.is_some() {
                return Err(CompilerError::ValidationFailed(
                    "profile must contain a single YAML document".to_owned(),
                ));
            }
            *root_id = Some(node_id);
        }
        Some(BuildFrame::Seq { items, .. }) => {
            items.push(node_id);
        }
        Some(BuildFrame::Map {
            entries,
            pending_key,
            ..
        }) => {
            if let Some(key_id) = pending_key.take() {
                entries.push((key_id, node_id));
            } else {
                *pending_key = Some(node_id);
            }
        }
    }
    Ok(())
}

struct ShortIdBudget {
    nodes: usize,
}

impl ShortIdBudget {
    fn spend(&mut self, count: usize) -> Result<(), CompilerError> {
        self.nodes = self.nodes.saturating_add(count);
        if self.nodes > MAX_SHORT_ID_NODES {
            return Err(CompilerError::ValidationFailed(
                "profile short-id aliases exceed limits".to_owned(),
            ));
        }
        Ok(())
    }
}

fn resolve_alias(arena: &Arena, mut node_id: usize) -> Option<usize> {
    for _ in 0..=MAX_YAML_DEPTH {
        match arena.nodes.get(node_id)? {
            YamlNode::Alias { target } => node_id = *target,
            _ => return Some(node_id),
        }
    }
    None
}

fn retag_short_ids(
    arena: &mut Arena,
    node_id: usize,
    depth: usize,
    budget: &mut ShortIdBudget,
) -> Result<(), CompilerError> {
    if depth > MAX_YAML_DEPTH {
        return Err(CompilerError::ValidationFailed(
            "profile structure exceeds limits".to_owned(),
        ));
    }
    budget.spend(1)?;
    let children: Vec<usize> = match arena.nodes.get(node_id) {
        Some(YamlNode::Map { entries, .. }) => {
            let entries_snapshot = entries.clone();
            let mut updated_values: Vec<(usize, usize)> = Vec::new();
            let mut to_visit = Vec::with_capacity(entries_snapshot.len() * 2);
            for (idx, (k_id, v_id)) in entries_snapshot.into_iter().enumerate() {
                let is_short_id = matches!(
                    arena.nodes.get(k_id),
                    Some(YamlNode::Scalar { value, .. }) if value == "short-id"
                );
                let effective_v = if is_short_id {
                    if let Some(retagged) = retag_short_id_value(arena, v_id, budget)? {
                        updated_values.push((idx, retagged));
                        retagged
                    } else {
                        v_id
                    }
                } else {
                    v_id
                };
                to_visit.push(k_id);
                to_visit.push(effective_v);
            }
            if !updated_values.is_empty()
                && let Some(YamlNode::Map { entries, .. }) = arena.nodes.get_mut(node_id)
            {
                for (idx, new_v) in updated_values {
                    entries[idx].1 = new_v;
                }
            }
            to_visit
        }
        Some(YamlNode::Seq { items, .. }) => items.clone(),
        _ => Vec::new(),
    };

    for child in children {
        retag_short_ids(arena, child, depth + 1, budget)?;
    }
    Ok(())
}

fn retag_short_id_value(
    arena: &mut Arena,
    node_id: usize,
    budget: &mut ShortIdBudget,
) -> Result<Option<usize>, CompilerError> {
    let Some(target) = resolve_alias(arena, node_id) else {
        return Ok(None);
    };
    let seq_items = match arena.nodes.get(target) {
        Some(YamlNode::Seq { items, .. }) => Some(items.clone()),
        _ => None,
    };
    let Some(items) = seq_items else {
        return Ok(retag_number_scalar(arena, node_id));
    };
    budget.spend(items.len() + 1)?;
    let mut changed = false;
    let mut new_items = Vec::with_capacity(items.len());
    for item in items {
        if let Some(retagged) = retag_number_scalar(arena, item) {
            new_items.push(retagged);
            changed = true;
        } else {
            new_items.push(item);
        }
    }
    if !changed {
        return Ok(None);
    }
    let copied = arena.push(YamlNode::Seq {
        items: new_items,
        tag: YamlTag::None,
    });
    Ok(Some(copied))
}

fn retag_number_scalar(arena: &mut Arena, node_id: usize) -> Option<usize> {
    let target = resolve_alias(arena, node_id)?;
    let (value, is_plain_numeric) = match arena.nodes.get(target)? {
        YamlNode::Scalar { value, style, tag }
            if *style == ScalarStyle::Plain && !tag.is_explicit() =>
        {
            let numeric = numeric_scalar(value, true, true).is_some()
                && null_scalar(value).is_none()
                && bool_scalar(value).is_none();
            (value.clone(), numeric)
        }
        _ => return None,
    };
    if !is_plain_numeric {
        return None;
    }
    Some(arena.push(YamlNode::Scalar {
        value,
        style: ScalarStyle::Plain,
        tag: YamlTag::Core("str".to_owned()),
    }))
}

struct Materializer<'a> {
    arena: &'a Arena,
    stack: HashSet<usize>,
    expanded: usize,
    expanded_bytes: usize,
}

impl<'a> Materializer<'a> {
    fn materialize(
        &mut self,
        node_id: usize,
        depth: usize,
        aliased: bool,
    ) -> Result<Value, CompilerError> {
        if aliased {
            self.expanded += 1;
        }
        if depth > MAX_YAML_DEPTH
            || self.expanded > MAX_ALIAS_EXPANSION
            || self.expanded_bytes > MAX_ALIAS_BYTES
        {
            return Err(CompilerError::ValidationFailed(
                "profile structure exceeds limits".to_owned(),
            ));
        }
        if !self.stack.insert(node_id) {
            return Err(CompilerError::ValidationFailed(
                "cyclic YAML alias".to_owned(),
            ));
        }
        let result = self.materialize_inner(node_id, depth, aliased);
        self.stack.remove(&node_id);
        result
    }

    fn materialize_inner(
        &mut self,
        node_id: usize,
        depth: usize,
        aliased: bool,
    ) -> Result<Value, CompilerError> {
        let node =
            self.arena.nodes.get(node_id).ok_or_else(|| {
                CompilerError::ValidationFailed("unsupported YAML node".to_owned())
            })?;
        match node {
            YamlNode::Alias { target } => self.materialize(*target, depth + 1, true),
            YamlNode::Seq { items, tag } => {
                if tag.is_explicit() && tag.core_name() != Some("seq") {
                    return Err(CompilerError::ValidationFailed(
                        "unsupported profile YAML tag".to_owned(),
                    ));
                }
                let mut out = Vec::with_capacity(items.len());
                for &child in items {
                    out.push(self.materialize(child, depth + 1, aliased)?);
                }
                Ok(Value::Array(out))
            }
            YamlNode::Map { entries, tag } => {
                if tag.is_explicit() && tag.core_name() != Some("map") {
                    return Err(CompilerError::ValidationFailed(
                        "unsupported profile YAML tag".to_owned(),
                    ));
                }
                let mut result = Map::new();
                let mut explicit = HashSet::new();

                // First pass: apply `<<` merge entries with legacy last-merge-wins semantics.
                for &(k_id, v_id) in entries {
                    if !self.is_merge_key(k_id) {
                        continue;
                    }
                    let merged = self.materialize(v_id, depth + 1, aliased)?;
                    match merged {
                        Value::Array(list) => {
                            for item in list {
                                if let Value::Object(obj) = item {
                                    for (k, v) in obj {
                                        result.insert(k, v);
                                    }
                                }
                            }
                        }
                        Value::Object(obj) => {
                            for (k, v) in obj {
                                result.insert(k, v);
                            }
                        }
                        _ => {
                            // Legacy materialization ignores non-map merge entries.
                        }
                    }
                }

                // Second pass: explicit keys override merges and reject duplicates.
                for &(k_id, v_id) in entries {
                    if self.is_merge_key(k_id) {
                        continue;
                    }
                    let name = self.profile_key(k_id)?;
                    if !explicit.insert(name.clone()) {
                        return Err(CompilerError::ValidationFailed(format!(
                            "duplicate profile key \"{name}\""
                        )));
                    }
                    let value = self.materialize(v_id, depth + 1, aliased)?;
                    result.insert(name, value);
                }
                Ok(Value::Object(result))
            }
            YamlNode::Scalar { value, style, tag } => {
                if aliased {
                    self.expanded_bytes = self.expanded_bytes.saturating_add(value.len());
                    if self.expanded_bytes > MAX_ALIAS_BYTES {
                        return Err(CompilerError::ValidationFailed(
                            "profile structure exceeds limits".to_owned(),
                        ));
                    }
                }
                profile_scalar(value, *style, tag)
            }
        }
    }

    fn is_merge_key(&self, key_id: usize) -> bool {
        matches!(
            self.arena.nodes.get(key_id),
            Some(YamlNode::Scalar { value, .. }) if value == "<<"
        )
    }

    fn profile_key(&self, key_id: usize) -> Result<String, CompilerError> {
        let target = resolve_alias(self.arena, key_id)
            .ok_or_else(|| CompilerError::ValidationFailed("cyclic YAML alias".to_owned()))?;
        match self.arena.nodes.get(target) {
            Some(YamlNode::Scalar { value, style, tag }) => {
                let scalar = profile_scalar(value, *style, tag)?;
                Ok(scalar_to_key(&scalar))
            }
            _ => Err(CompilerError::ValidationFailed(
                "unsupported YAML mapping key".to_owned(),
            )),
        }
    }
}

fn scalar_to_key(val: &Value) -> String {
    match val {
        Value::Null => "null".to_owned(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn profile_scalar(value: &str, style: ScalarStyle, tag: &YamlTag) -> Result<Value, CompilerError> {
    if tag.is_explicit() {
        return match tag.core_name() {
            Some("str") => Ok(Value::String(value.to_owned())),
            Some("null") => null_scalar(value).ok_or_else(|| {
                CompilerError::ValidationFailed("invalid explicitly tagged YAML scalar".to_owned())
            }),
            Some("bool") => bool_scalar(value).map(Value::Bool).ok_or_else(|| {
                CompilerError::ValidationFailed("invalid explicitly tagged YAML scalar".to_owned())
            }),
            Some("int") => numeric_scalar(value, true, false).ok_or_else(|| {
                CompilerError::ValidationFailed("invalid explicitly tagged YAML scalar".to_owned())
            }),
            Some("float") => numeric_scalar(value, false, true).ok_or_else(|| {
                CompilerError::ValidationFailed("invalid explicitly tagged YAML scalar".to_owned())
            }),
            _ => Err(CompilerError::ValidationFailed(
                "unsupported profile YAML tag".to_owned(),
            )),
        };
    }

    if style != ScalarStyle::Plain {
        return Ok(Value::String(value.to_owned()));
    }
    if let Some(v) = null_scalar(value) {
        return Ok(v);
    }
    if let Some(b) = bool_scalar(value) {
        return Ok(Value::Bool(b));
    }
    if let Some(n) = numeric_scalar(value, true, true) {
        return Ok(n);
    }
    Ok(Value::String(value.to_owned()))
}

fn null_scalar(value: &str) -> Option<Value> {
    match value {
        "" | "null" | "Null" | "NULL" | "~" => Some(Value::Null),
        _ => None,
    }
}

fn bool_scalar(value: &str) -> Option<bool> {
    match value {
        "true" | "True" | "TRUE" => Some(true),
        "false" | "False" | "FALSE" => Some(false),
        _ => None,
    }
}

fn numeric_scalar(value: &str, allow_int: bool, allow_float: bool) -> Option<Value> {
    if value.is_empty() || value.contains('_') {
        return None;
    }
    if allow_int && let Some(hex_digits) = value.strip_prefix("0x") {
        if hex_digits.is_empty() || !hex_digits.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let n = u64::from_str_radix(hex_digits, 16).ok()?;
        let num = i64::try_from(n)
            .map(Number::from)
            .unwrap_or_else(|_| Number::from(n));
        return Some(Value::Number(num));
    }
    if allow_int && let Some(oct_digits) = value.strip_prefix("0o") {
        if oct_digits.is_empty() || !oct_digits.bytes().all(|b| matches!(b, b'0'..=b'7')) {
            return None;
        }
        let n = i64::from_str_radix(oct_digits, 8).ok()?;
        return Some(Value::Number(Number::from(n)));
    }
    let bytes = value.as_bytes();
    let starts_digit = bytes[0].is_ascii_digit();
    let signed_digit =
        bytes.len() > 1 && matches!(bytes[0], b'+' | b'-') && bytes[1].is_ascii_digit();
    if starts_digit || signed_digit {
        if allow_int && let Ok(n) = value.parse::<i64>() {
            return Some(Value::Number(Number::from(n)));
        }
        if allow_float && !value.contains(['x', 'X', 'p', 'P']) {
            let f = value.parse::<f64>().ok()?;
            return Number::from_f64(f).map(Value::Number);
        }
        return None;
    }
    if !allow_float {
        return None;
    }
    if bytes[0] == b'.' || (bytes.len() > 1 && matches!(bytes[0], b'+' | b'-') && bytes[1] == b'.')
    {
        let f = value.parse::<f64>().ok()?;
        return Number::from_f64(f).map(Value::Number);
    }
    None
}

fn mapping_value(arena: &Arena, node_id: usize, key: &str) -> Option<usize> {
    mapping_value_at_depth(arena, node_id, key, 0)
}

fn mapping_value_at_depth(arena: &Arena, node_id: usize, key: &str, depth: usize) -> Option<usize> {
    let target = resolve_alias(arena, node_id)?;
    if depth > MAX_YAML_DEPTH {
        return None;
    }
    let YamlNode::Map { entries, .. } = arena.nodes.get(target)? else {
        return None;
    };
    for &(k_id, v_id) in entries {
        if matches!(arena.nodes.get(k_id), Some(YamlNode::Scalar { value, .. }) if value == "<<") {
            continue;
        }
        if let Some(name) = key_name_for_order(arena, k_id)
            && name == key
        {
            return resolve_alias(arena, v_id);
        }
    }
    let mut found = None;
    for &(k_id, v_id) in entries {
        if !matches!(arena.nodes.get(k_id), Some(YamlNode::Scalar { value, .. }) if value == "<<") {
            continue;
        }
        let Some(merged) = resolve_alias(arena, v_id) else {
            continue;
        };
        let items: Vec<usize> = match arena.nodes.get(merged) {
            Some(YamlNode::Seq { items, .. }) => items.clone(),
            _ => vec![merged],
        };
        for item in items {
            if let Some(inherited) = mapping_value_at_depth(arena, item, key, depth + 1) {
                found = Some(inherited);
            }
        }
    }
    found
}

fn mapping_key_order(arena: &Arena, node_id: usize, depth: usize) -> Vec<String> {
    let Some(target) = resolve_alias(arena, node_id) else {
        return Vec::new();
    };
    if depth > MAX_YAML_DEPTH {
        return Vec::new();
    }
    let Some(YamlNode::Map { entries, .. }) = arena.nodes.get(target) else {
        return Vec::new();
    };
    let mut keys = Vec::new();
    let mut seen = HashSet::new();
    let mut add = |names: Vec<String>| {
        for name in names {
            if seen.insert(name.clone()) {
                keys.push(name);
            }
        }
    };
    for &(k_id, v_id) in entries {
        if matches!(arena.nodes.get(k_id), Some(YamlNode::Scalar { value, .. }) if value == "<<") {
            if let Some(merged) = resolve_alias(arena, v_id) {
                match arena.nodes.get(merged) {
                    Some(YamlNode::Seq { items, .. }) => {
                        for &item in items {
                            add(mapping_key_order(arena, item, depth + 1));
                        }
                    }
                    _ => add(mapping_key_order(arena, merged, depth + 1)),
                }
            }
            continue;
        }
        if let Some(name) = key_name_for_order(arena, k_id) {
            add(vec![name]);
        }
    }
    keys
}

fn key_name_for_order(arena: &Arena, key_id: usize) -> Option<String> {
    let target = resolve_alias(arena, key_id)?;
    let YamlNode::Scalar { value, style, tag } = arena.nodes.get(target)? else {
        return None;
    };
    let scalar = profile_scalar(value, *style, tag).ok()?;
    Some(scalar_to_key(&scalar))
}
