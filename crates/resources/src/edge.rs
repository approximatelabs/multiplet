//! JSON at the boundary with fleet files and records written by an older node.
//!
//! Inside the crate, counts are `i64`, CPU time is `f64`, and CPU ids are `i32`.
//! A whole number may have been written as `512` or `512.0`. A node map may key a
//! node by its decimal text.

use serde_json::{Map, Number, Value};

use crate::error::{Error, Result};

pub fn object(value: &Value) -> Result<&Map<String, Value>> {
    value.as_object().ok_or_else(|| Error::invalid("expected an object"))
}

pub fn field<'a>(value: &'a Value, key: &str) -> Result<&'a Value> {
    object(value)?
        .get(key)
        .ok_or_else(|| Error::invalid(format!("missing {key}")))
}

pub fn opt<'a>(value: &'a Value, key: &str) -> Result<Option<&'a Value>> {
    Ok(object(value)?.get(key).filter(|v| !v.is_null()))
}

/// Preserve the decimal digits of a CPU request, including a reservation stored as text.
pub(crate) fn decimal(value: &Value) -> Result<&str> {
    value.as_number().map(Number::as_str).or_else(|| value.as_str())
        .ok_or_else(|| Error::control("CPU minimum must be positive and finite"))
}

/// A finite number. Booleans are not numbers.
pub fn finite(value: &Value) -> Result<f64> {
    let number = value.as_number().ok_or_else(|| Error::invalid("expected a number"))?;
    let parsed = number.as_f64().ok_or_else(|| Error::invalid("number is out of range"))?;
    if parsed.is_finite() {
        Ok(parsed)
    } else {
        Err(Error::invalid("number is not finite"))
    }
}

/// A whole number, including one written as `512.0`.
pub fn whole(value: &Value) -> Result<i64> {
    let refused = || Error::invalid(format!("expected an integer, found {value}"));
    let number = value.as_number().ok_or_else(refused)?;
    if let Some(i) = number.as_i64() {
        return Ok(i);
    }
    let f = number.as_f64().ok_or_else(refused)?;
    if f.is_finite() && f.fract() == 0.0 && f >= i64::MIN as f64 && f < i64::MAX as f64 {
        Ok(f as i64)
    } else {
        Err(refused())
    }
}

pub(crate) fn mib_or(value: &Value, key: &str, default: i64) -> Result<i64> {
    Ok(opt(value, key)?.map(whole).transpose()?.unwrap_or(default))
}

pub fn text(value: &Value) -> Result<&str> {
    value.as_str().ok_or_else(|| Error::invalid("expected a string"))
}

/// A record id: text as itself, a whole number as its decimal spelling.
pub fn id_text(value: &Value) -> Result<String> {
    if let Some(s) = value.as_str() {
        return Ok(s.to_owned());
    }
    Ok(whole(value)?.to_string())
}

/// Object key for a NUMA node. Older files may prefix the decimal with `\u{1}`.
pub fn node_key(key: &str) -> Option<i32> {
    let bare = key.strip_prefix('\u{1}').unwrap_or(key);
    bare.parse().ok()
}

pub fn lookup_node<'a>(map: &'a Map<String, Value>, node: i32) -> Option<&'a Value> {
    map.get(&node.to_string()).or_else(|| map.get(&format!("\u{1}{node}")))
}

pub fn cpu_id(value: &Value) -> Option<i32> {
    let n = whole(value).ok()?;
    i32::try_from(n).ok().filter(|id| *id >= 0)
}

pub fn cpu_list(value: &Value) -> Vec<i32> {
    value.as_array().map(|items| items.iter().filter_map(cpu_id).collect()).unwrap_or_default()
}

/// JSON number as written: a whole value stays an integer.
pub fn number(value: f64) -> Value {
    if value.is_finite() && value.fract() == 0.0 && value >= i64::MIN as f64 && value < i64::MAX as f64 {
        Value::Number((value as i64).into())
    } else {
        Number::from_f64(value).map(Value::Number).unwrap_or(Value::Null)
    }
}

/// Structural equality for records. Whole numbers compare as integers, so `1`
/// and `1.0` match and `1 << 53` does not match `(1 << 53) + 1`. A boolean is
/// not a number.
pub fn same(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| same(x, y))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len() && a.iter().all(|(key, value)| b.get(key).is_some_and(|other| same(value, other)))
        }
        _ => left == right || same_number(left, right),
    }
}

fn same_number(left: &Value, right: &Value) -> bool {
    if left.is_boolean() || right.is_boolean() {
        return false;
    }
    if let (Some(a), Some(b)) = (left.as_i64(), right.as_i64()) {
        return a == b;
    }
    if let (Some(a), Some(b)) = (left.as_u64(), right.as_u64()) {
        return a == b;
    }
    matches!((finite(left).ok(), finite(right).ok()), (Some(a), Some(b)) if a == b)
}

/// Compact JSON with keys in lexical order at every depth.
pub(crate) fn canonical_text(value: &Value) -> Result<String> {
    fn write(out: &mut Vec<u8>, value: &Value) -> serde_json::Result<()> {
        match value {
            Value::Object(fields) => {
                out.push(b'{');
                let mut entries: Vec<_> = fields.iter().collect();
                entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
                for (i, (key, value)) in entries.into_iter().enumerate() {
                    if i != 0 { out.push(b','); }
                    serde_json::to_writer(&mut *out, key)?;
                    out.push(b':');
                    write(out, value)?;
                }
                out.push(b'}');
            }
            Value::Array(items) => {
                out.push(b'[');
                for (i, item) in items.iter().enumerate() {
                    if i != 0 { out.push(b','); }
                    write(out, item)?;
                }
                out.push(b']');
            }
            scalar => serde_json::to_writer(out, scalar)?,
        }
        Ok(())
    }
    let mut out = Vec::new();
    write(&mut out, value)?;
    String::from_utf8(out).map_err(|err| Error::invalid(err.to_string()))
}
