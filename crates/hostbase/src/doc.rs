//! The dynamic value the host protocol and stored documents use: `serde_json::Value`, with
//! the accessors the driver's code reads it through (`DocExt`, `DocMapExt`). There is no
//! separate value type: a document is parsed once and used as it is.

use crate::errors::{Error, Result};
use std::cmp::Ordering;
use std::fmt::Write;

pub use serde_json::{Map, Value};
pub type JsonMap = serde_json::Map<String, serde_json::Value>;

use num_bigint::BigInt;
use num_traits::{FromPrimitive, ToPrimitive};

#[derive(Clone, Debug)]
pub enum Num {
    I(i128),
    Big(BigInt),
    F(f64),
}

impl Num {
    pub fn f(&self) -> f64 { match self { Num::I(i) => *i as f64, Num::F(f) => *f, Num::Big(i) => i.to_f64().unwrap() } }
    fn bigint(&self) -> BigInt { match self { Num::I(i) => (*i).into(), Num::Big(i) => i.clone(), Num::F(_) => unreachable!() } }
    fn cmp(&self, other: &Num) -> Option<Ordering> {
        fn int_float(i: BigInt, f: f64) -> Option<Ordering> {
            if f.is_nan() { return None; }
            if f.is_infinite() { return Some(if f > 0.0 { Ordering::Less } else { Ordering::Greater }); }
            Some(i.cmp(&BigInt::from_f64(f).unwrap()).then_with(|| 0.0f64.partial_cmp(&f.fract()).unwrap()))
        }
        match (self, other) {
            (Num::F(a), Num::F(b)) => a.partial_cmp(b),
            (i, Num::F(f)) => int_float(i.bigint(), *f),
            (Num::F(f), i) => int_float(i.bigint(), *f).map(Ordering::reverse),
            (Num::I(a), Num::I(b)) => Some(a.cmp(b)),
            (a, b) => Some(a.bigint().cmp(&b.bigint())),
        }
    }
}

/// Equality of two values where numbers compare by value (`1 == 1.0`), as documents
/// written by different producers have them.
pub fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Array(x), Value::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(a, b)| same(a, b)),
        (Value::Object(x), Value::Object(y)) => x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| same(v, w))),
        (Value::Number(_), Value::Number(_)) => a.num().zip(b.num()).is_some_and(|(x, y)| x.cmp(&y) == Some(Ordering::Equal)),
        _ => a == b,
    }
}

/// The accessors of a value.
pub trait DocExt: Sized {
    fn of<T: serde::Serialize>(value: T) -> Value { serde_json::to_value(value).expect("serializable value") }
    fn dict() -> Value { Value::Object(JsonMap::new()) }
    fn list() -> Value { Value::Array(Vec::new()) }
    fn str_list<S: AsRef<str>>(items: &[S]) -> Value { Value::Array(items.iter().map(|s| Value::String(s.as_ref().to_string())).collect()) }
    /// An integer value.
    fn int(i: i128) -> Value { i.into() }
    /// A float value; one that is not finite is null (JSON has no NaN).
    fn float(f: f64) -> Value { f.into() }
    /// A float; `from_f64_or_int` is for a timeout given as `60` or `0.5`.
    fn from_f64_or_int(f: f64) -> Value {
        if f.fract() == 0.0 && f.abs() < 1e15 { Value::int(f as i128) } else { Value::float(f) }
    }
    fn type_name(&self) -> &'static str;
    fn is_none(&self) -> bool;
    fn is_float(&self) -> bool;
    fn truthy(&self) -> bool;
    fn num(&self) -> Option<Num>;
    fn as_dict(&self) -> Option<&JsonMap>;
    fn as_dict_mut(&mut self) -> Option<&mut JsonMap>;
    fn as_list(&self) -> Option<&Vec<Value>>;
    fn item(&self, key: &str) -> Result<&Value>;
    fn item_mut(&mut self, key: &str) -> Result<&mut Value>;
    fn index(&self, index: usize) -> Result<&Value>;
    fn find(&self, key: &str) -> Result<Option<&Value>>;
    fn get_or<'a>(&'a self, key: &str, default: &'a Value) -> Result<&'a Value>;
    fn contains(&self, key: &str) -> Result<bool>;
    fn items(&self) -> Result<&JsonMap>;
    fn mapping(&self) -> Result<&JsonMap>;
    fn values(&self) -> Result<&JsonMap>;
    fn iter(&self) -> Result<Vec<Value>>;
    fn len(&self) -> Result<usize>;
    fn repr(&self) -> String;
    fn str(&self) -> String;
    fn number(&self) -> Option<f64>;
    fn to_int(&self) -> Result<i64>;
    fn number_value(&self) -> Result<f64>;
}

impl DocExt for Value {
    fn type_name(&self) -> &'static str { spec::json::type_name(self) }
    fn is_none(&self) -> bool { self.is_null() }
    fn is_float(&self) -> bool {
        matches!(self, Value::Number(n) if n.as_str().contains(['.', 'e', 'E']))
    }
    fn truthy(&self) -> bool {
        match self {
            Value::Number(n) => n.as_f64() != Some(0.0),
            other => spec::json::truthy(other),
        }
    }
    fn num(&self) -> Option<Num> {
        match self {
            Value::Bool(b) => Some(Num::I(*b as i128)),
            Value::Number(n) => {
                let text = n.as_str();
                if self.is_float() {
                    text.parse::<f64>().ok().map(Num::F)
                } else {
                    text.parse::<i128>().map(Num::I).ok().or_else(|| text.parse::<BigInt>().ok().map(Num::Big))
                }
            }
            _ => None,
        }
    }
    fn as_dict(&self) -> Option<&JsonMap> { self.as_object() }
    fn as_dict_mut(&mut self) -> Option<&mut JsonMap> { self.as_object_mut() }
    fn as_list(&self) -> Option<&Vec<Value>> { self.as_array() }
    fn item(&self, key: &str) -> Result<&Value> {
        match self {
            Value::Object(d) => d.get(key).ok_or_else(|| Error::key_str(key)),
            Value::Array(_) => Err(Error::type_error("cannot index array with key")),
            Value::String(_) => Err(Error::type_error("cannot index string with key")),
            other => Err(Error::type_error(format!("expected object, got {}", other.type_name()))),
        }
    }
    fn item_mut(&mut self, key: &str) -> Result<&mut Value> {
        if !self.as_object().is_some_and(|d| d.contains_key(key)) {
            return Err(self.item(key).err().unwrap_or_else(|| Error::key_str(key)));
        }
        Ok(self.as_object_mut().unwrap().get_mut(key).unwrap())
    }
    fn index(&self, index: usize) -> Result<&Value> {
        match self {
            Value::Array(l) => l.get(index).ok_or_else(|| Error::index("index out of range")),
            Value::Object(_) => Err(Error::key(&Value::from(index))),
            Value::String(_) => Err(Error::type_error("cannot index string by integer")),
            other => Err(Error::type_error(format!("expected array, got {}", other.type_name()))),
        }
    }
    fn find(&self, key: &str) -> Result<Option<&Value>> {
        match self {
            Value::Object(d) => Ok(d.get(key)),
            other => Err(no_attribute(other, "get")),
        }
    }
    fn get_or<'a>(&'a self, key: &str, default: &'a Value) -> Result<&'a Value> { Ok(self.find(key)?.unwrap_or(default)) }
    fn contains(&self, key: &str) -> Result<bool> {
        match self {
            Value::Object(d) => Ok(d.contains_key(key)),
            Value::Array(l) => Ok(l.iter().any(|v| v.as_str() == Some(key))),
            Value::String(s) => Ok(s.contains(key)),
            other => Err(Error::type_error(format!("expected a container, got {}", other.type_name()))),
        }
    }
    fn items(&self) -> Result<&JsonMap> { self.as_object().ok_or_else(|| no_attribute(self, "items")) }
    fn mapping(&self) -> Result<&JsonMap> {
        self.as_object().ok_or_else(|| Error::type_error(format!("expected an object, got {}", self.type_name())))
    }
    fn values(&self) -> Result<&JsonMap> { self.as_object().ok_or_else(|| no_attribute(self, "values")) }
    fn iter(&self) -> Result<Vec<Value>> {
        match self {
            Value::Array(l) => Ok(l.clone()),
            Value::Object(d) => Ok(d.keys().map(|k| Value::String(k.clone())).collect()),
            Value::String(s) => Ok(s.chars().map(|c| Value::String(c.to_string())).collect()),
            other => Err(Error::type_error(format!("expected an array or object, got {}", other.type_name()))),
        }
    }
    fn len(&self) -> Result<usize> {
        match self {
            Value::Array(l) => Ok(l.len()),
            Value::Object(d) => Ok(d.len()),
            Value::String(s) => Ok(s.chars().count()),
            other => Err(Error::type_error(format!("value of type '{}' has no length", other.type_name()))),
        }
    }
    fn repr(&self) -> String {
        match self {
            Value::Null => "null".into(),
            Value::Bool(true) => "true".into(),
            Value::Bool(false) => "false".into(),
            Value::Number(n) => match self.num() { Some(Num::F(f)) => float_repr(f), _ => n.to_string() },
            Value::String(s) => repr_str(s),
            Value::Array(_) | Value::Object(_) => {
                let mut text = String::new();
                dump(&mut text, self, false, ", ", ": ", true).expect("container repr");
                text
            }
        }
    }
    fn str(&self) -> String {
        match self {
            Value::String(s) => s.clone(),
            other => other.repr(),
        }
    }
    fn number(&self) -> Option<f64> { self.num().map(|n| n.f()) }
    fn to_int(&self) -> Result<i64> {
        match self {
            Value::Bool(b) => Ok(i64::from(*b)),
            Value::String(s) => decimal(s),
            Value::Number(n) if self.is_float() => {
                let f = n.as_f64().ok_or_else(|| Error::new("Overflow", "cannot convert float infinity to integer"))?;
                f.to_i64().ok_or_else(integer_overflow)
            }
            Value::Number(n) => n.as_i64().ok_or_else(integer_overflow),
            other => Err(Error::type_error(format!("expected an integer, found {}", other.type_name()))),
        }
    }
    fn number_value(&self) -> Result<f64> {
        match self.num() {
            Some(Num::I(i)) => Ok(i as f64),
            Some(Num::F(f)) => Ok(f),
            Some(Num::Big(n)) => n.to_f64().filter(|f| f.is_finite()).ok_or_else(|| Error::new("Overflow", "int too large to convert to float")),
            None => Err(Error::type_error(format!("expected a number, got {}", self.type_name()))),
        }
    }
}

/// The accessors of an object's map beyond `serde_json::Map`'s own.
pub trait DocMapExt {
    /// Set `key` to `value`, keeping an existing key's position.
    fn set(&mut self, key: &str, value: Value);
    /// Remove `key` if present, keeping the order of the remaining keys.
    fn pop(&mut self, key: &str) -> Option<Value>;
    fn update(&mut self, other: &JsonMap);
    fn from_pairs<K: Into<String>>(pairs: Vec<(K, Value)>) -> JsonMap;
}

impl DocMapExt for JsonMap {
    fn set(&mut self, key: &str, value: Value) { self.insert(key.to_owned(), value); }
    fn pop(&mut self, key: &str) -> Option<Value> { self.shift_remove(key) }
    fn update(&mut self, other: &JsonMap) {
        for (k, v) in other { self.insert(k.clone(), v.clone()); }
    }
    fn from_pairs<K: Into<String>>(pairs: Vec<(K, Value)>) -> JsonMap {
        pairs.into_iter().map(|(k, v)| (k.into(), v)).collect()
    }
}

fn no_attribute(value: &Value, name: &str) -> Error {
    Error::attribute(format!("expected an object for '{name}', got {}", value.type_name()))
}

/// Format a float as the shortest decimal representation that round-trips back to the same value.
fn float_repr(f: f64) -> String {
    if f.is_nan() {
        return "nan".into();
    }
    if f.is_infinite() {
        return if f > 0.0 { "inf".into() } else { "-inf".into() };
    }
    if f == 0.0 {
        return if f.is_sign_negative() { "-0.0".into() } else { "0.0".into() };
    }
    // Round-to-nearest-even at a shortest-decimal tie.
    let mut buffer = zmij::Buffer::new();
    let text = buffer.format_finite(f.abs());
    let (mantissa, shift) = text.split_once('e').map_or((text, 0), |(m,e)| (m,e.parse::<i32>().unwrap()));
    let point = mantissa.find('.').unwrap_or(mantissa.len());
    let all = mantissa.replace('.', "");
    let significant = all.trim_start_matches('0');
    let exponent = shift + point as i32 - (all.len() - significant.len()) as i32 - 1;
    let digits = significant.trim_end_matches('0').to_owned();
    let sign = if f < 0.0 { "-" } else { "" };
    if (-4..16).contains(&exponent) {
        let body = if exponent < 0 {
            format!("0.{}{}", "0".repeat((-exponent - 1) as usize), digits)
        } else if digits.len() as i32 <= exponent + 1 {
            format!("{}{}.0", digits, "0".repeat((exponent + 1) as usize - digits.len()))
        } else {
            format!("{}.{}", &digits[..(exponent + 1) as usize], &digits[(exponent + 1) as usize..])
        };
        format!("{sign}{body}")
    } else {
        let mantissa = if digits.len() == 1 { digits.clone() } else { format!("{}.{}", &digits[..1], &digits[1..]) };
        format!("{sign}{mantissa}e{}{:02}", if exponent < 0 { "-" } else { "+" }, exponent.abs())
    }
}

fn printable(c: char) -> bool { !c.is_control() }

/// Quoted string representation for diagnostics.
pub fn repr_str(s: &str) -> String {
    let quote = if s.contains(char::from(39)) && !s.contains('"') { '"' } else { char::from(39) };
    let mut out = String::new();
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if !printable(c) => {
                let code = c as u32;
                let _ = if code < 0x100 {
                    write!(out, "\\x{code:02x}")
                } else if code < 0x10000 {
                    write!(out, "\\u{code:04x}")
                } else {
                    write!(out, "\\U{code:08x}")
                };
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

fn decimal_digit(c: char) -> Option<char> {
    c.is_ascii_digit().then_some(c)
}

fn integer_overflow() -> Error {
    Error::new("Overflow", "integer is outside the i64 range")
}

fn decimal(text: &str) -> Result<i64> {
    let invalid = || Error::value(format!("invalid integer: {:.200}", repr_str(text)));
    let trimmed = text.trim();
    let digits = trimmed.strip_prefix(['+', '-']).unwrap_or(trimmed);
    let mut ascii = String::new();
    let mut after_digit = false;
    for c in digits.chars() {
        if c == '_' && after_digit { after_digit = false; continue; }
        ascii.push(decimal_digit(c).ok_or_else(invalid)?);
        after_digit = true;
    }
    if !after_digit { return Err(invalid()); }
    if ascii.len() > 4300 {
        return Err(Error::value(format!("integer string exceeds 4300-digit limit ({} digits)", ascii.len())));
    }
    if trimmed.starts_with('-') { ascii.insert(0, '-'); }
    ascii.parse().map_err(|_| integer_overflow())
}

/// Truncate a float toward zero into a `BigInt`; returns `InvalidValue` for NaN and `Overflow` for infinity.
pub fn float_integer(f: f64) -> Result<BigInt> {
    BigInt::from_f64(f.trunc()).ok_or_else(|| if f.is_nan() {
        Error::value("cannot convert float NaN to integer")
    } else {
        Error::new("Overflow", "cannot convert float infinity to integer")
    })
}

pub fn isdigit(text: &str) -> bool { !text.is_empty() && text.chars().all(|c| c.is_ascii_digit()) }

/// Return the last `n` characters of `text`.
pub(crate) fn tail_chars(text: &str, n: usize) -> &str {
    let count = text.chars().count();
    if count <= n {
        return text;
    }
    let (at, _) = text.char_indices().nth(count - n).unwrap();
    &text[at..]
}

pub(crate) fn dump_str(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            c if (c as u32) < 0x20 || (c as u32) > 0x7e => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    let _ = write!(out, "\\u{:04x}", unit);
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

pub fn decode_utf8(bytes: &[u8]) -> Result<String> {
    match std::str::from_utf8(bytes) {
        Ok(text) => Ok(text.to_string()),
        Err(e) => {
            let at = e.valid_up_to();
            let (reason, end) = match e.error_len() {
                None => ("unexpected end of data", bytes.len()),
                Some(n) => {
                    let lead = bytes[at];
                    if n > 1 || matches!(lead, 0xc2..=0xf4) { ("invalid continuation byte", at + n) } else { ("invalid start byte", at + 1) }
                }
            };
            Err(Error::codec("InvalidUtf8", "utf-8", bytes, at, end, reason))
        }
    }
}

// ---------------------------------------------------------------- writing JSON

fn scalar(out: &mut String, value: &Value) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => match value.num() { Some(Num::F(f)) => out.push_str(&float_repr(f)), _ => out.push_str(n.as_str()) },
        Value::String(s) => dump_str(out, s),
        Value::Array(_) | Value::Object(_) => unreachable!("container passed to scalar encoder"),
    }
}

/// Write `value` with the given separators; `sort` orders object keys; `repr` uses diagnostic
/// formatting (`null`, `true`, strings quoted with `'`).
fn dump(out: &mut String, value: &Value, sort: bool, item: &str, key: &str, repr: bool) -> Result<()> {
    match value {
        Value::Array(values) => {
            out.push('[');
            for (i, value) in values.iter().enumerate() {
                if i != 0 { out.push_str(item); }
                dump(out, value, sort, item, key, repr)?;
            }
            out.push(']');
        }
        Value::Object(dict) => {
            out.push('{');
            let mut pairs: Vec<_> = dict.iter().collect();
            if sort { pairs.sort_by(|a, b| a.0.cmp(b.0)); }
            for (i, (name, value)) in pairs.into_iter().enumerate() {
                if i != 0 { out.push_str(item); }
                if repr { out.push_str(&repr_str(name)) } else { dump_str(out, name) }
                out.push_str(key);
                dump(out, value, sort, item, key, repr)?;
            }
            out.push('}');
        }
        value if repr => out.push_str(&value.repr()),
        value => scalar(out, value),
    }
    Ok(())
}

/// The stored form of a value: keys sorted, no spaces.
pub fn encode(value: &Value) -> Result<String> {
    let mut out = String::new();
    dump(&mut out, value, true, ",", ":", false)?;
    Ok(out)
}

/// A value as JSON text (`, ` and `: ` between items, non-ASCII escaped).
pub fn try_dumps(value: &Value) -> Result<String> {
    let mut out = String::new();
    dump(&mut out, value, false, ", ", ": ", false)?;
    Ok(out)
}

pub fn dumps(value: &Value) -> String { try_dumps(value).expect("JSON-serializable value") }

/// Parse JSON text.
pub fn loads(text: &str) -> Result<Value> {
    serde_json::from_str(text).map_err(|e| Error::value(format!("{e}")))
}

/// Parse JSON bytes (UTF-8).
pub fn loads_bytes(bytes: &[u8]) -> Result<Value> {
    serde_json::from_slice(bytes).map_err(|e| Error::value(format!("{e}")))
}

pub use serde_json;

/// `assert_eq!` for values where numbers compare by value (`20` and `20.0` are the same
/// amount): for tests whose expectation is written as JSON.
#[macro_export]
macro_rules! assert_same {
    ($left:expr, $right:expr $(, $($arg:tt)+)?) => {{
        let left = $crate::doc::serde_json::to_value(&$left).expect("a JSON value");
        let right = $crate::doc::serde_json::to_value(&$right).expect("a JSON value");
        assert!($crate::doc::same(&left, &right), "assertion `left == right` failed\n  left: {left}\n right: {right}");
    }};
}
