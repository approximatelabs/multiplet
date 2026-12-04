//! JSON encoding at the spec, dataset and archive boundaries.
use crate::errors::*;
use serde_json::{ser::Formatter, Number, Value};
use std::{borrow::Cow, io::Write};

/// A JSON document (a leading byte order mark is skipped).
pub fn parse(bytes: &[u8]) -> Result<Value> {
    serde_json::from_slice(without_bom(bytes)).map_err(decode_error)
}

fn without_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes)
}

/// Read recorded JSON. JavaScript can slice strings between UTF-16 code units
/// before JSON.stringify escapes the resulting lone surrogate.
pub fn read_capture(bytes: &[u8]) -> serde_json::Result<Value> {
    let bytes = without_bom(bytes);
    let error = match serde_json::from_slice(bytes) {
        Ok(value) => return Ok(value),
        Err(error) => error,
    };
    let mut repaired = Cow::Borrowed(bytes);
    let mut quoted = false;
    let mut offset = 0;
    while offset < bytes.len() {
        match bytes[offset] {
            b'"' => quoted = !quoted,
            b'\\' if quoted => {
                if let Some(unit @ 0xd800..=0xdfff) = utf16_escape(&bytes[offset..]) {
                    if unit <= 0xdbff
                        && matches!(utf16_escape(&bytes[offset + 6..]), Some(0xdc00..=0xdfff))
                    {
                        offset += 12;
                        continue;
                    }
                    repaired.to_mut()[offset..offset + 6].copy_from_slice(b"\\ufffd");
                    offset += 6;
                    continue;
                }
                // An escaped quote or backslash is part of the string.
                offset += 1;
            }
            _ => {}
        }
        offset += 1;
    }
    match repaired {
        Cow::Owned(bytes) => serde_json::from_slice(&bytes),
        Cow::Borrowed(_) => Err(error),
    }
}

fn utf16_escape(bytes: &[u8]) -> Option<u16> {
    let hex = bytes.strip_prefix(b"\\u")?.get(..4)?;
    if !hex.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    u16::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()
}

fn decode_error(error: serde_json::Error) -> Error {
    Error::new("InvalidJson", error.to_string())
}

/// The canonical text of a value, from which content ids are derived: keys sorted, ASCII,
/// compact, and a fraction or exponent written as the shortest round-trip decimal
/// (`1e-05`, `1.0`), so ids issued before stay valid.
pub fn canonical(value: &Value) -> String {
    write(value, true, true, true)
}

/// `value` as JSON text: keys sorted or not, non-ASCII escaped or not, compact or spaced
/// (`, ` and `: `). Sorted compact text is canonical (`canonical`).
pub fn write(value: &Value, sort_keys: bool, ascii: bool, compact: bool) -> String {
    let mut value = value.clone();
    if sort_keys {
        value.sort_all_objects();
        if compact {
            canonical_numbers(&mut value);
        }
    }
    let text = if compact {
        serde_json::to_string(&value).expect("a JSON value serializes")
    } else {
        let mut out = Vec::new();
        serde::Serialize::serialize(
            &value,
            &mut serde_json::Serializer::with_formatter(&mut out, Spaced),
        )
        .expect("a JSON value serializes");
        String::from_utf8(out).expect("JSON is UTF-8")
    };
    if !ascii || text.bytes().all(|byte| byte < 127) {
        return text;
    }
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch < '\u{7f}' {
            out.push(ch);
        } else {
            use std::fmt::Write as _;
            for unit in ch.encode_utf16(&mut [0; 2]) {
                write!(out, "\\u{unit:04x}").unwrap();
            }
        }
    }
    out
}

fn canonical_numbers(value: &mut Value) {
    match value {
        Value::Number(n) if n.as_str().contains(['.', 'e', 'E']) => {
            let text = float_text(n.as_f64().expect("a JSON number"));
            *n = text.parse().expect("a finite number");
        }
        Value::Array(items) => items.iter_mut().for_each(canonical_numbers),
        Value::Object(map) => map.values_mut().for_each(canonical_numbers),
        _ => {}
    }
}

struct Spaced;
impl Formatter for Spaced {
    fn begin_array_value<W: Write + ?Sized>(
        &mut self,
        out: &mut W,
        first: bool,
    ) -> std::io::Result<()> {
        if first {
            Ok(())
        } else {
            out.write_all(b", ")
        }
    }
    fn begin_object_key<W: Write + ?Sized>(
        &mut self,
        out: &mut W,
        first: bool,
    ) -> std::io::Result<()> {
        self.begin_array_value(out, first)
    }
    fn begin_object_value<W: Write + ?Sized>(&mut self, out: &mut W) -> std::io::Result<()> {
        out.write_all(b": ")
    }
}


/// The shortest decimal that reads back as `x`, written as a float (`1.0`, `1e-05`, `1e+16`).
pub(crate) fn float_text(x: f64) -> String {
    if x.is_nan() {
        return "nan".into();
    }
    if x.is_infinite() {
        return if x.is_sign_negative() { "-inf" } else { "inf" }.into();
    }
    let sign = if x.is_sign_negative() { "-" } else { "" };
    if x == 0. {
        return format!("{sign}0.0");
    }
    // Use nearest-even shortest decimal digits. Rust Debug breaks some
    // equidistant shortest representations upwards (e.g. 1e15 + 0.25).
    let shortest = serde_json::Number::from_f64(x.abs()).unwrap().to_string();
    let (mantissa, exponent) = shortest
        .split_once(['e', 'E'])
        .map(|(m, e)| (m, e.parse::<i32>().unwrap()))
        .unwrap_or((&shortest, 0));
    let point = mantissa.find('.').unwrap_or(mantissa.len()) as i32;
    let digits = mantissa.replace('.', "");
    let lead = digits.len() - digits.trim_start_matches('0').len();
    let digits = digits.trim_matches('0');
    let power = exponent + point - lead as i32 - 1;
    if !(-4..16).contains(&power) {
        let fraction = if digits.len() > 1 {
            format!(".{}", &digits[1..])
        } else {
            String::new()
        };
        return format!("{sign}{}{fraction}e{power:+03}", &digits[..1]);
    }
    if power < 0 {
        return format!("{sign}0.{}{digits}", "0".repeat((-power - 1) as usize));
    }
    let point = power as usize + 1;
    if digits.len() <= point {
        return format!("{sign}{digits}{}.0", "0".repeat(point - digits.len()));
    }
    format!("{sign}{}.{}", &digits[..point], &digits[point..])
}

/// Whether a value is set: not null, false, zero or empty.
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0),
        Value::String(t) => !t.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

/// A value as messages show it: text as it is, anything else as `repr`.
pub fn display(v: &Value) -> String {
    match v {
        Value::String(t) => t.clone(),
        other => repr(other),
    }
}

/// A value as messages show it inside a structure: `null`, `true`, `"text"`, `1.5`, `[1, "a"]`,
/// `{"k": 1}`.
pub fn repr(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Bool(true) => "true".into(),
        Value::Bool(false) => "false".into(),
        Value::Number(n) if n.as_str().contains(['.', 'e', 'E']) => format!("{:?}", n.as_f64().unwrap_or(f64::NAN)),
        Value::Number(n) => n.as_str().parse::<num_bigint::BigInt>().map_or_else(|_| n.to_string(), |n| n.to_string()),
        Value::String(t) => format!("\"{}\"", t.escape_debug()),
        Value::Array(items) => format!("[{}]", items.iter().map(repr).collect::<Vec<_>>().join(", ")),
        Value::Object(map) => {
            format!("{{{}}}", map.iter().map(|(k, v)| format!("\"{}\": {}", k.escape_debug(), repr(v))).collect::<Vec<_>>().join(", "))
        }
    }
}

/// The type name messages give a value (`null`, `bool`, `int`, `float`, `string`, `array`, `object`).
pub fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.as_str().contains(['.', 'e', 'E']) => "float",
        Value::Number(_) => "int",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// `v[k]`: a MissingKey when the object has no `k`, a InvalidType when `v` is not an object.
pub fn key<'a>(v: &'a Value, k: &str) -> crate::errors::Result<&'a Value> {
    use crate::errors::Error;
    match v {
        Value::Object(map) => map.get(k).ok_or_else(|| Error::new("MissingKey", repr(&Value::from(k)))),
        Value::String(_) => Err(Error::new("InvalidType", "cannot index string with key")),
        Value::Array(_) => Err(Error::new("InvalidType", "cannot index array with key")),
        other => Err(Error::new("InvalidType", format!("expected object, got {}", type_name(other)))),
    }
}

/// Whether `v` is the integer `n` (a float equal to it counts, as in a comparison of numbers).
pub fn is_int(v: &Value, n: i128) -> bool {
    match v {
        Value::Number(x) if x.as_str().contains(['.', 'e', 'E']) => x.as_f64() == Some(n as f64) && (n as f64) as i128 == n,
        Value::Number(x) => x.as_str().parse::<i128>().ok() == Some(n),
        Value::Bool(b) => i128::from(*b) == n,
        _ => false,
    }
}

/// `v` as an integer, if it is one.
pub fn int(v: &Value) -> Option<num_bigint::BigInt> {
    match v {
        Value::Number(n) if !n.as_str().contains(['.', 'e', 'E']) => n.as_str().parse().ok(),
        Value::Bool(b) => Some(u8::from(*b).into()),
        _ => None,
    }
}

/// Return `null` when the object has no key `k`, or a `MissingAttribute` error when `v` is not an object.
pub fn get(v: &Value, k: &str) -> crate::errors::Result<Value> {
    match v {
        Value::Object(map) => Ok(map.get(k).cloned().unwrap_or_default()),
        other => Err(crate::errors::Error::new("MissingAttribute", format!("expected object, got {}", type_name(other)))),
    }
}

/// An integer as a JSON number.
pub fn number(n: &num_bigint::BigInt) -> Value {
    serde_json::from_str(&n.to_string()).expect("an integer is a JSON number")
}

/// `value` with its numbers in the form the fleet grammar writes them: an integer in plain
/// decimal (`-0` is `0`), a fraction or exponent as the shortest round-trip float (`1e5` is
/// `100000.0`). A float too large for a double is a InvalidValue.
pub fn reencode(value: &Value) -> Result<Value> {
    Ok(match value {
        Value::Number(n) if n.as_str().contains(['.', 'e', 'E']) => {
            let x: f64 = n.as_str().parse().expect("a JSON number");
            Value::Number(Number::from_f64(x).ok_or_else(|| Error::new("InvalidValue", "nonfinite number cannot be encoded as JSON"))?)
        }
        Value::Number(n) => {
            let n: num_bigint::BigInt = n.as_str().parse().expect("a JSON integer");
            Value::Number(n.to_string().parse().expect("an integer is a JSON number"))
        }
        Value::Array(items) => Value::Array(items.iter().map(reencode).collect::<Result<_>>()?),
        Value::Object(map) => Value::Object(map.iter().map(|(k, v)| Ok((k.clone(), reencode(v)?))).collect::<Result<_>>()?),
        other => other.clone(),
    })
}

/// JSON text in, the same document out as `write` gives it, numbers as `reencode` writes them.
pub fn rewrite(text: &str, sort_keys: bool, ascii: bool, compact: bool) -> Result<String> {
    Ok(write(&reencode(&parse(text.as_bytes())?)?, sort_keys, ascii, compact))
}
