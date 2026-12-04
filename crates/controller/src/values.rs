use crate::{Error, Result, Value};
use driver::doc::DocExt as _;

pub(crate) fn empty() -> Value {
    Value::Object(serde_json::Map::new())
}
pub(crate) fn get<'a>(value: &'a Value, key: &str) -> Result<&'a Value> {
    Ok(value.find(key)?.unwrap_or(&Value::Null))
}
pub(crate) fn decode_json(text: &str) -> Result<Value> {
    Ok(driver::doc::loads(text)?)
}

pub(crate) fn truth_or(v: &Value, default: Value) -> Value {
    if multiplet_spec::json::truthy(v) {
        v.clone()
    } else {
        default
    }
}
/// Convert a typed record into a JSON value at the caller boundary.
pub(crate) fn to_value<T: serde::Serialize>(v: &T) -> Result<Value> {
    serde_json::to_value(v).map_err(|e| Error::value(e.to_string()))
}

/// Decode a typed record from the legacy value at the caller boundary.
pub(crate) fn from_value<T: serde::de::DeserializeOwned>(v: &Value) -> Result<T> {
    Ok(T::deserialize(v).map_err(kernel::Error::from)?)
}

pub(crate) fn integer_number(n: &num_bigint::BigInt) -> Result<serde_json::Number> {
    Ok(n.to_string().parse().map_err(kernel::Error::from)?)
}

/// A command's request, read once at the command boundary: a malformed one is refused.
pub fn request<T: serde::de::DeserializeOwned>(payload: &Value) -> Result<T> {
    T::deserialize(payload).map_err(|e| Error::control(e.to_string()))
}
