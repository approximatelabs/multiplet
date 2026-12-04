//! The fleet file's YAML, loaded once for every reader (the CLI, the node's public API).
//!
//! An anchored document is composed before its values are constructed: the expanded size is
//! checked while aliases are still references to nodes, so a few bytes of aliases that would
//! write out to gigabytes are refused in time proportional to the distinct nodes. Scalars
//! resolve as YAML 1.1 plain scalars do (`yes`/`no`/`on`/`off` are booleans, `0x1f` and
//! `1:30` are integers); a timestamp stays text. Mapping keys are unique strings.
use crate::bounds::{thousands, MAX_SPEC_BYTES};
use crate::errors::{quoted, Error, Result};
use regex::Regex;
use serde_json::{Map, Number, Value};
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use yaml_rust2::parser::{Event, Parser, Tag};
use yaml_rust2::scanner::TScalarStyle;

enum Kind {
    Scalar(String, TScalarStyle),
    Sequence(Vec<usize>),
    Mapping(Vec<usize>),
}

struct Node {
    kind: Kind,
    tag: Option<Tag>,
}

fn error(kind: &'static str, message: impl Into<String>) -> Error {
    Error::new(kind, message)
}

/// A YAML document (a single one) as a JSON value; an empty stream is null.
pub fn load(text: &str) -> Result<Value> {
    let mut parser = Parser::new_from_str(text);
    let mut nodes: Vec<Node> = vec![];
    let mut anchors = HashMap::new();
    let mut parents: Vec<usize> = vec![];
    let mut root = None;
    loop {
        let (event, _) = parser.next_token().map_err(|e| error("YAMLError", e.to_string()))?;
        let (kind, anchor, tag) = match event {
            Event::StreamEnd => break,
            Event::DocumentStart if root.is_some() => return Err(error("ComposerError", "expected a single document in the stream")),
            Event::SequenceEnd | Event::MappingEnd => {
                parents.pop();
                continue;
            }
            Event::Alias(anchor) => (None, anchor, None),
            Event::Scalar(text, style, anchor, tag) => (Some(Kind::Scalar(text, style)), anchor, tag),
            Event::MappingStart(anchor, tag) => (Some(Kind::Mapping(vec![])), anchor, tag),
            Event::SequenceStart(anchor, tag) => (Some(Kind::Sequence(vec![])), anchor, tag),
            _ => continue,
        };
        let container = matches!(kind, Some(Kind::Sequence(_) | Kind::Mapping(_)));
        let id = match kind {
            Some(kind) => {
                nodes.push(Node { kind, tag });
                if anchor != 0 {
                    anchors.insert(anchor, nodes.len() - 1);
                }
                nodes.len() - 1
            }
            None => *anchors.get(&anchor).ok_or_else(|| error("ComposerError", "found undefined alias"))?,
        };
        match parents.last() {
            Some(&parent) => match &mut nodes[parent].kind {
                Kind::Sequence(items) | Kind::Mapping(items) => items.push(id),
                Kind::Scalar(..) => unreachable!(),
            },
            None => root = Some(id),
        }
        if container {
            parents.push(id);
        }
    }
    let Some(root) = root else { return Ok(Value::Null) };
    expanded_bytes(&nodes, root, *MAX_SPEC_BYTES as usize, &mut HashMap::new(), &mut HashSet::new())?;
    construct(&nodes, root)
}

/// The size of a node with its aliases written out (scalars as quoted text), refusing an
/// alias cycle and anything past `top` bytes.
fn expanded_bytes(nodes: &[Node], id: usize, top: usize, memo: &mut HashMap<usize, usize>, open: &mut HashSet<usize>) -> Result<usize> {
    if let Some(&n) = memo.get(&id) {
        return Ok(n);
    }
    if !open.insert(id) {
        return Err(error("InvalidValue", "a YAML alias refers to a node that contains it"));
    }
    let mut n = 2;
    match &nodes[id].kind {
        Kind::Scalar(text, _) => n += text.len(),
        Kind::Sequence(items) => {
            for &item in items {
                n += 1 + expanded_bytes(nodes, item, top, memo, open)?;
            }
        }
        Kind::Mapping(items) => {
            for &item in items {
                n += 1 + expanded_bytes(nodes, item, top, memo, open)?;
            }
        }
    }
    open.remove(&id);
    if n > top {
        return Err(error("InvalidValue", format!("with its aliases written out the fleet file is more than {} bytes (limit max_spec_bytes)", thousands(top))));
    }
    memo.insert(id, n);
    Ok(n)
}

fn tag_of(node: &Node) -> Option<String> {
    node.tag.as_ref().map(|t| format!("{}{}", t.handle, t.suffix)).filter(|t| t != "!")
}

fn unknown_tag(tag: &str) -> Error {
    error("ConstructorError", format!("could not determine a constructor for the tag '{tag}'"))
}

fn construct(nodes: &[Node], id: usize) -> Result<Value> {
    let node = &nodes[id];
    let tag = tag_of(node);
    match &node.kind {
        Kind::Scalar(raw, style) => scalar(raw, *style, tag.as_deref()),
        Kind::Mapping(items) if tag.is_none() || tag.as_deref() == Some("tag:yaml.org,2002:map") => {
            let mut out = Map::new();
            for pair in items.chunks_exact(2) {
                let key = construct(nodes, pair[0])?;
                let shown = key.as_str().map_or_else(|| key.to_string(), quoted);
                match key {
                    Value::String(key) if !out.contains_key(&key) => {
                        out.insert(key, construct(nodes, pair[1])?);
                    }
                    _ => return Err(error("InvalidValue", format!("YAML mapping keys must be unique strings: {shown}"))),
                }
            }
            Ok(Value::Object(out))
        }
        Kind::Sequence(items) if tag.is_none() || tag.as_deref() == Some("tag:yaml.org,2002:seq") => {
            items.iter().map(|&item| construct(nodes, item)).collect::<Result<_>>().map(Value::Array)
        }
        _ => Err(unknown_tag(tag.as_deref().unwrap_or_default())),
    }
}

static INT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[-+]?(?:0b[01_]+|0[0-7_]+|0|[1-9][0-9_]*|0x[0-9a-fA-F_]+|[1-9][0-9_]*(?::[0-5]?[0-9])+)$").unwrap()
});
static FLOAT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:[-+]?[0-9][0-9_]*\.[0-9_]*(?:[eE][-+][0-9]+)?|\.[0-9][0-9_]*(?:[eE][-+][0-9]+)?|[-+]?[0-9][0-9_]*(?::[0-5]?[0-9])+\.[0-9_]*|[-+]?\.(?:inf|Inf|INF)|\.(?:nan|NaN|NAN))$").unwrap()
});

fn scalar(raw: &str, style: TScalarStyle, tag: Option<&str>) -> Result<Value> {
    let kind = match tag {
        Some(tag) => tag.strip_prefix("tag:yaml.org,2002:").ok_or_else(|| unknown_tag(tag))?,
        None if style != TScalarStyle::Plain => "str",
        None => match raw {
            "" | "~" | "null" | "Null" | "NULL" => "null",
            "true" | "True" | "TRUE" | "yes" | "Yes" | "YES" | "on" | "On" | "ON" => "bool",
            "false" | "False" | "FALSE" | "no" | "No" | "NO" | "off" | "Off" | "OFF" => "bool",
            _ if INT.is_match(raw) => "int",
            _ if FLOAT.is_match(raw) => "float",
            _ => "str",
        },
    };
    let invalid = || error("InvalidValue", format!("invalid {kind} {}", quoted(raw)));
    let sign = if raw.starts_with('-') { -1 } else { 1 };
    let digits = raw.replace('_', "");
    let digits = digits.trim_start_matches(['-', '+']);
    Ok(match kind {
        "null" => Value::Null,
        "str" | "timestamp" => Value::String(raw.into()),
        "bool" => match raw.to_lowercase().as_str() {
            "yes" | "on" | "true" => Value::Bool(true),
            "no" | "off" | "false" => Value::Bool(false),
            _ => return Err(invalid()),
        },
        "int" => {
            let (digits, base) = match (digits.strip_prefix("0x"), digits.strip_prefix("0b")) {
                (Some(hex), _) => (hex, 16),
                (_, Some(bin)) => (bin, 2),
                _ if digits.len() > 1 && digits.starts_with('0') => (digits, 8),
                _ => (digits, 10),
            };
            let mut value: i128 = 0;
            for part in digits.split(':') {
                let n = i128::from_str_radix(part, base).map_err(|_| invalid())?;
                value = value.checked_mul(60).and_then(|v| v.checked_add(n)).ok_or_else(invalid)?;
            }
            let value = value * sign as i128;
            if let Ok(v) = i64::try_from(value) {
                Value::from(v)
            } else {
                Value::Number(Number::from_string_unchecked(value.to_string()))
            }
        }
        "float" => {
            let mut value = 0.0;
            let mut place = 1.0;
            for part in digits.to_lowercase().split(':').rev() {
                value += part.parse::<f64>().map_err(|_| invalid())? * place;
                place *= 60.0;
            }
            Value::Number(Number::from_f64(value * sign as f64).ok_or_else(|| error("InvalidValue", format!("{raw} is not a finite number")))?)
        }
        other => return Err(unknown_tag(tag.unwrap_or(other))),
    })
}

#[cfg(test)]
mod tests {
    use super::load;
    use serde_json::json;

    #[test]
    fn aliases_cycles_keys_and_scalars() {
        let doc = load("a: &x [1, 2]\nb: *x\nc: yes\nd: 0x1f\ne: 1:30\nf: 2026-01-01\ng: '1'\nh: 1.5\n").unwrap();
        assert_eq!(doc, json!({"a": [1, 2], "b": [1, 2], "c": true, "d": 31, "e": 90, "f": "2026-01-01", "g": "1", "h": 1.5}));
        let mut text = "a0: &a0 [x, x, x, x, x, x, x, x, x, x]\n".to_string();
        for k in 1..12 {
            let p = format!("*a{}", k - 1);
            text += &format!("a{k}: &a{k} [{p}, {p}, {p}, {p}, {p}, {p}, {p}, {p}, {p}, {p}]\n");
        }
        let error = load(&text).unwrap_err();
        assert!(error.message.contains("max_spec_bytes"), "{error}");
        assert!(load("a: 1\na: 2\n").unwrap_err().message.contains("unique strings: 'a'"));
        assert!(load("1: x\n").unwrap_err().message.contains("unique strings"));
        assert!(load("a: !!python/object x\n").is_err());
    }
}
