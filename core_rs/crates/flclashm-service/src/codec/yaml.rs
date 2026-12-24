//! Bounded YAML profile parser (alias expansion limits, `<<` merge keys, REALITY short-id
//! string preservation) and ordered block-style YAML renderer.

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use saphyr_parser::{Event, Parser, ScalarStyle, Tag};
use serde_json::{Map, Number, Value};

use crate::store::MAX_PROFILE_BYTES;

const MAX_ALIAS_EXPANSION: usize = 2_000_000;
const MAX_ALIAS_BYTES: usize = MAX_PROFILE_BYTES * 2;
const MAX_YAML_DEPTH: usize = 128;

#[derive(Debug)]
enum YamlNode {
    Scalar {
        value: String,
        style: ScalarStyle,
        tag: Option<String>,
    },
    Seq(Vec<Rc<YamlNode>>),
    Map(Vec<(Rc<YamlNode>, Rc<YamlNode>)>),
    Alias(usize),
}

/// Parses a Clash YAML profile into a JSON object map, enforcing single-document,
/// alias cycle/expansion limits, `<<` merges, and duplicate-key rejection.
pub fn parse_profile_yaml(text: &str) -> Result<Map<String, Value>, String> {
    if text.len() > MAX_PROFILE_BYTES {
        return Err("profile exceeds size limit".to_owned());
    }
    let val = parse_yaml_value(text)?;
    match val {
        Value::Object(map) => Ok(map),
        _ => Err("profile root must be a YAML map".to_owned()),
    }
}

/// Parses a single YAML document into a [`serde_json::Value`] with bounded alias expansion.
pub fn parse_yaml_value(text: &str) -> Result<Value, String> {
    if text.len() > MAX_PROFILE_BYTES {
        return Err("profile exceeds size limit".to_owned());
    }

    let mut parser = Parser::new_from_str(text);
    let mut anchors: BTreeMap<usize, Rc<YamlNode>> = BTreeMap::new();
    let mut docs: Vec<Rc<YamlNode>> = Vec::new();

    #[derive(Debug)]
    enum Frame {
        Doc {
            root: Option<Rc<YamlNode>>,
        },
        Seq {
            items: Vec<Rc<YamlNode>>,
            anchor: usize,
        },
        Map {
            entries: Vec<(Rc<YamlNode>, Rc<YamlNode>)>,
            pending_key: Option<Rc<YamlNode>>,
            anchor: usize,
        },
    }

    let mut stack: Vec<Frame> = Vec::new();

    let push_node = |stack: &mut Vec<Frame>, node: Rc<YamlNode>| -> Result<(), String> {
        match stack.last_mut() {
            Some(Frame::Doc { root }) => {
                *root = Some(node);
                Ok(())
            }
            Some(Frame::Seq { items, .. }) => {
                items.push(node);
                Ok(())
            }
            Some(Frame::Map {
                entries,
                pending_key,
                ..
            }) => {
                if let Some(key) = pending_key.take() {
                    entries.push((key, node));
                } else {
                    *pending_key = Some(node);
                }
                Ok(())
            }
            None => Err("unexpected YAML event outside document".to_owned()),
        }
    };

    for item in &mut parser {
        let (event, _span) = item.map_err(|err| format!("invalid YAML: {err}"))?;
        match event {
            Event::StreamStart | Event::StreamEnd | Event::Nothing => {}
            Event::DocumentStart(_) => {
                if !docs.is_empty() {
                    return Err("profile must contain a single YAML document".to_owned());
                }
                stack.push(Frame::Doc { root: None });
            }
            Event::DocumentEnd => {
                if let Some(Frame::Doc { root }) = stack.pop()
                    && let Some(node) = root
                {
                    docs.push(node);
                }
            }
            Event::SequenceStart(anchor, tag) => {
                check_tag(tag.as_deref(), "seq")?;
                if stack.len() > MAX_YAML_DEPTH + 4 {
                    return Err("profile structure exceeds limits".to_owned());
                }
                stack.push(Frame::Seq {
                    items: Vec::new(),
                    anchor,
                });
            }
            Event::SequenceEnd => {
                let Some(Frame::Seq { items, anchor }) = stack.pop() else {
                    return Err("malformed YAML sequence".to_owned());
                };
                let node = Rc::new(YamlNode::Seq(items));
                if anchor != 0 {
                    anchors.insert(anchor, Rc::clone(&node));
                }
                push_node(&mut stack, node)?;
            }
            Event::MappingStart(anchor, tag) => {
                check_tag(tag.as_deref(), "map")?;
                if stack.len() > MAX_YAML_DEPTH + 4 {
                    return Err("profile structure exceeds limits".to_owned());
                }
                stack.push(Frame::Map {
                    entries: Vec::new(),
                    pending_key: None,
                    anchor,
                });
            }
            Event::MappingEnd => {
                let Some(Frame::Map {
                    entries,
                    pending_key,
                    anchor,
                }) = stack.pop()
                else {
                    return Err("malformed YAML mapping".to_owned());
                };
                if pending_key.is_some() {
                    return Err("malformed YAML mapping".to_owned());
                }
                let node = Rc::new(YamlNode::Map(entries));
                if anchor != 0 {
                    anchors.insert(anchor, Rc::clone(&node));
                }
                push_node(&mut stack, node)?;
            }
            Event::Scalar(value, style, anchor, tag) => {
                let tag_str = tag.map(|t| format_tag(&t));
                let node = Rc::new(YamlNode::Scalar {
                    value: value.into_owned(),
                    style,
                    tag: tag_str,
                });
                if anchor != 0 {
                    anchors.insert(anchor, Rc::clone(&node));
                }
                push_node(&mut stack, node)?;
            }
            Event::Alias(anchor) => {
                push_node(&mut stack, Rc::new(YamlNode::Alias(anchor)))?;
            }
        }
    }

    if docs.len() != 1 {
        return Err("profile must contain a single YAML document".to_owned());
    }

    let mut mat = Materializer {
        anchors: &anchors,
        active_aliases: BTreeSet::new(),
        expanded: 0,
        expanded_bytes: 0,
    };
    mat.materialize(&docs[0], 0, false, false)
}

fn format_tag(tag: &Tag) -> String {
    if tag.handle == "tag:yaml.org,2002:" || tag.handle == "!!" {
        format!("!!{}", tag.suffix)
    } else {
        format!("{}{}", tag.handle, tag.suffix)
    }
}

fn check_tag(tag: Option<&Tag>, expected: &str) -> Result<(), String> {
    let Some(t) = tag else {
        return Ok(());
    };
    let short = format_tag(t);
    if short != format!("!!{expected}") {
        return Err("unsupported profile YAML tag".to_owned());
    }
    Ok(())
}

struct Materializer<'a> {
    anchors: &'a BTreeMap<usize, Rc<YamlNode>>,
    active_aliases: BTreeSet<usize>,
    expanded: usize,
    expanded_bytes: usize,
}

impl Materializer<'_> {
    fn materialize(
        &mut self,
        node: &YamlNode,
        depth: usize,
        aliased: bool,
        preserve_short_id: bool,
    ) -> Result<Value, String> {
        if aliased {
            self.expanded += 1;
        }
        if depth > MAX_YAML_DEPTH
            || self.expanded > MAX_ALIAS_EXPANSION
            || self.expanded_bytes > MAX_ALIAS_BYTES
        {
            return Err("profile structure exceeds limits".to_owned());
        }

        match node {
            YamlNode::Alias(anchor) => {
                if !self.active_aliases.insert(*anchor) {
                    return Err("cyclic YAML alias".to_owned());
                }
                let target = self
                    .anchors
                    .get(anchor)
                    .ok_or_else(|| "unknown YAML alias".to_owned())?;
                let res = self.materialize(target, depth + 1, true, preserve_short_id);
                self.active_aliases.remove(anchor);
                res
            }
            YamlNode::Seq(items) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    out.push(self.materialize(item, depth + 1, aliased, preserve_short_id)?);
                }
                Ok(Value::Array(out))
            }
            YamlNode::Map(entries) => {
                let mut result = Map::new();
                // Process `<<` merges first (matching Go yaml.go).
                for (k, v) in entries {
                    if is_merge_key(k) {
                        let merged = self.materialize(v, depth + 1, aliased, false)?;
                        match merged {
                            Value::Object(map) => {
                                for (mk, mv) in map {
                                    result.insert(mk, mv);
                                }
                            }
                            Value::Array(list) => {
                                for item in list {
                                    if let Value::Object(map) = item {
                                        for (mk, mv) in map {
                                            result.insert(mk, mv);
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                let mut explicit = BTreeSet::new();
                for (k, v) in entries {
                    if is_merge_key(k) {
                        continue;
                    }
                    let key_name = self.materialize_key(k, depth + 1, aliased)?;
                    if !explicit.insert(key_name.clone()) {
                        return Err(format!("duplicate profile key \"{key_name}\""));
                    }
                    let child_short_id =
                        preserve_short_id || key_name == "reality-opts" || key_name == "short-id";
                    let val = self.materialize(
                        v,
                        depth + 1,
                        aliased,
                        child_short_id && key_name == "short-id",
                    )?;
                    result.insert(key_name, val);
                }
                Ok(Value::Object(result))
            }
            YamlNode::Scalar { value, style, tag } => {
                if aliased {
                    self.expanded_bytes = self.expanded_bytes.saturating_add(value.len());
                    if self.expanded_bytes > MAX_ALIAS_BYTES {
                        return Err("profile structure exceeds limits".to_owned());
                    }
                }
                parse_scalar(value, *style, tag.as_deref(), preserve_short_id)
            }
        }
    }

    fn materialize_key(
        &mut self,
        node: &YamlNode,
        depth: usize,
        aliased: bool,
    ) -> Result<String, String> {
        let val = self.materialize(node, depth, aliased, false)?;
        match val {
            Value::Null => Ok("null".to_owned()),
            Value::String(s) => Ok(s),
            Value::Bool(b) => Ok(b.to_string()),
            Value::Number(n) => Ok(n.to_string()),
            _ => Err("YAML mapping key must be scalar".to_owned()),
        }
    }
}

fn is_merge_key(node: &YamlNode) -> bool {
    matches!(
        node,
        YamlNode::Scalar {
            value,
            style: ScalarStyle::Plain,
            ..
        } if value == "<<"
    )
}

fn parse_scalar(
    raw: &str,
    style: ScalarStyle,
    tag: Option<&str>,
    force_string: bool,
) -> Result<Value, String> {
    if let Some(t) = tag {
        match t {
            "!!str" => return Ok(Value::String(raw.to_owned())),
            "!!null" => {
                return match raw {
                    "" | "~" | "null" | "Null" | "NULL" => Ok(Value::Null),
                    _ => Err("invalid explicitly tagged YAML scalar".to_owned()),
                };
            }
            "!!bool" => {
                return match raw.to_ascii_lowercase().as_str() {
                    "true" => Ok(Value::Bool(true)),
                    "false" => Ok(Value::Bool(false)),
                    _ => Err("invalid YAML boolean".to_owned()),
                };
            }
            "!!int" => {
                if let Some(n) = parse_yaml_int(raw) {
                    return Ok(Value::Number(n));
                }
                return Err("invalid YAML integer".to_owned());
            }
            "!!float" => {
                if let Ok(f) = raw.parse::<f64>()
                    && let Some(n) = Number::from_f64(f)
                {
                    return Ok(Value::Number(n));
                }
                return Err("invalid YAML float".to_owned());
            }
            _ => return Err("unsupported profile YAML tag".to_owned()),
        }
    }

    if style != ScalarStyle::Plain {
        return Ok(Value::String(raw.to_owned()));
    }

    match raw {
        "" | "~" | "null" | "Null" | "NULL" => Ok(Value::Null),
        "true" | "True" | "TRUE" => Ok(Value::Bool(true)),
        "false" | "False" | "FALSE" => Ok(Value::Bool(false)),
        _ => {
            if force_string {
                return Ok(Value::String(raw.to_owned()));
            }
            if let Some(n) = parse_yaml_int(raw) {
                return Ok(Value::Number(n));
            }
            if let Ok(f) = raw.parse::<f64>()
                && f.is_finite()
                && (raw.contains('.') || raw.contains('e') || raw.contains('E'))
                && let Some(n) = Number::from_f64(f)
            {
                return Ok(Value::Number(n));
            }
            Ok(Value::String(raw.to_owned()))
        }
    }
}

fn parse_yaml_int(raw: &str) -> Option<Number> {
    if raw.is_empty() || raw.contains('_') {
        return None;
    }
    if let Some(hex) = raw.strip_prefix("0x") {
        if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        return u64::from_str_radix(hex, 16).ok().map(Number::from);
    }
    if let Some(oct) = raw.strip_prefix("0o") {
        if oct.is_empty() || !oct.bytes().all(|b| matches!(b, b'0'..=b'7')) {
            return None;
        }
        return u64::from_str_radix(oct, 8).ok().map(Number::from);
    }
    if let Ok(i) = raw.parse::<i64>() {
        return Some(Number::from(i));
    }
    if let Ok(u) = raw.parse::<u64>() {
        return Some(Number::from(u));
    }
    None
}

/// Renders a JSON [`Value`] into ordered block-style YAML with 2-space indentation.
pub fn render_yaml_from_json(value: &Value) -> String {
    let mut out = String::new();
    write_yaml_value(value, 0, &mut out);
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

fn write_yaml_value(value: &Value, indent: usize, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => write_yaml_string(s, out),
        Value::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push('\n');
                    push_indent(out, indent);
                }
                out.push_str("- ");
                match item {
                    Value::Object(map) if !map.is_empty() => {
                        write_yaml_map(map, indent + 2, true, out);
                    }
                    Value::Array(nested) if !nested.is_empty() => {
                        out.push('\n');
                        push_indent(out, indent + 2);
                        write_yaml_value(item, indent + 2, out);
                    }
                    _ => write_yaml_value(item, indent + 2, out),
                }
            }
        }
        Value::Object(map) => {
            if map.is_empty() {
                out.push_str("{}");
                return;
            }
            write_yaml_map(map, indent, false, out);
        }
    }
}

fn write_yaml_map(map: &Map<String, Value>, indent: usize, first_inline: bool, out: &mut String) {
    for (idx, (k, v)) in map.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
            push_indent(out, indent);
        } else if !first_inline && indent > 0 && !out.is_empty() && !out.ends_with(' ') {
            push_indent(out, indent);
        }
        write_yaml_key(k, out);
        out.push(':');
        match v {
            Value::Object(child) if !child.is_empty() => {
                out.push('\n');
                push_indent(out, indent + 2);
                write_yaml_map(child, indent + 2, true, out);
            }
            Value::Array(child) if !child.is_empty() => {
                out.push('\n');
                push_indent(out, indent + 2);
                write_yaml_value(v, indent + 2, out);
            }
            _ => {
                out.push(' ');
                write_yaml_value(v, indent + 2, out);
            }
        }
    }
}

fn push_indent(out: &mut String, indent: usize) {
    for _ in 0..indent {
        out.push(' ');
    }
}

fn write_yaml_key(key: &str, out: &mut String) {
    if is_safe_plain_key(key) {
        out.push_str(key);
    } else {
        write_yaml_quoted_string(key, out);
    }
}

fn is_safe_plain_key(s: &str) -> bool {
    !s.is_empty()
        && !matches!(
            s,
            "true" | "false" | "null" | "~" | "True" | "False" | "Null" | "TRUE" | "FALSE" | "NULL"
        )
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && !s.starts_with('-')
        && !s.starts_with('.')
        && s.parse::<f64>().is_err()
        && parse_yaml_int(s).is_none()
}

fn write_yaml_string(s: &str, out: &mut String) {
    if is_safe_plain_scalar(s) {
        out.push_str(s);
        return;
    }
    write_yaml_quoted_string(s, out);
}

fn write_yaml_quoted_string(s: &str, out: &mut String) {
    if let Ok(encoded) = serde_json::to_string(s) {
        out.push_str(&encoded);
    } else {
        out.push_str("\"\"");
    }
}

fn is_safe_plain_scalar(s: &str) -> bool {
    if s.is_empty()
        || s.starts_with(' ')
        || s.ends_with(' ')
        || s.starts_with("- ")
        || s == "-"
        || matches!(
            s,
            "true"
                | "false"
                | "null"
                | "~"
                | "True"
                | "False"
                | "Null"
                | "TRUE"
                | "FALSE"
                | "NULL"
                | "yes"
                | "no"
                | "on"
                | "off"
        )
    {
        return false;
    }
    if s.parse::<f64>().is_ok() || parse_yaml_int(s).is_some() {
        return false;
    }
    !s.chars().any(|c| {
        c.is_control()
            || matches!(
                c,
                ':' | '#'
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | ','
                    | '&'
                    | '*'
                    | '!'
                    | '|'
                    | '>'
                    | '\''
                    | '"'
                    | '%'
                    | '@'
                    | '`'
                    | '?'
                    | '\n'
                    | '\r'
            )
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::parse_profile_yaml;

    #[test]
    fn yaml_short_id_and_radix_match_compiler_rules() {
        let parsed = parse_profile_yaml(
            "a: 0x+1\nb: 0o+7\nc: 0x10\nd: 0o10\nproxies:\n  - name: R\n    reality-opts:\n      short-id: null\n",
        )
        .expect("valid yaml");
        assert_eq!(parsed["a"], json!("0x+1"));
        assert_eq!(parsed["b"], json!("0o+7"));
        assert_eq!(parsed["c"], json!(16));
        assert_eq!(parsed["d"], json!(8));
        assert_eq!(
            parsed["proxies"][0]["reality-opts"]["short-id"],
            json!(null)
        );

        assert!(
            parse_profile_yaml("x: !!null notnull\n").is_err(),
            "explicit !!null with non-null scalar must be rejected"
        );
    }
}
