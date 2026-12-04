use multiplet_kernel::{Error, Result};
pub(crate) use serde_json::{Map, Value as Json};

pub(crate) fn load_bytes(bytes: &[u8]) -> Result<Json> {
    multiplet_spec::json::read_capture(bytes)
        .map_err(|error| Error::invalid(error.to_string()))
}

/// A recorded document. Valid JSON with incompatible fields has no typed record.
pub(crate) fn record<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<Option<T>> {
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    match serde_json::from_slice(bytes) {
        Ok(record) => Ok(Some(record)),
        Err(_) => Ok(T::deserialize(load_bytes(bytes)?).ok()),
    }
}

/// Provider text can also be an array of content blocks or an arbitrary JSON payload.
pub(crate) fn display(value: &Json) -> std::borrow::Cow<'_, str> {
    match value.as_str() {
        Some(text) => text.into(),
        None => value.to_string().into(),
    }
}
/// A recorded payload can contain numbers outside the floating-point range.
pub(crate) fn has_content(value: &Json) -> bool {
    value.as_number().map_or_else(|| multiplet_spec::json::truthy(value), |n| n.as_f64() != Some(0.0))
}
