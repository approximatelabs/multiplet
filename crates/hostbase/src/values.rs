//! Value helpers the host code shares: paths from protocol values, keys and ids,
//! and the typed/untyped conversions at crate boundaries.

use crate::errors::{Error, Result};
use crate::doc::{Value, DocExt as _};
use crate::system;
use std::path::{Path, PathBuf};


/// A JSON value (or object) read as the typed record another crate takes, without a copy.
pub fn typed<'a, T: serde::de::DeserializeOwned>(value: impl serde::Deserializer<'a, Error = serde_json::Error>) -> Result<T> {
    T::deserialize(value).map_err(|e| Error::value(e.to_string()))
}

/// A typed record of another crate as a JSON value.
pub fn untyped(value: &impl serde::Serialize) -> Result<Value> {
    serde_json::to_value(value).map_err(|e| Error::value(e.to_string()))
}

/// Normalize a path string from a JSON value.
pub fn path_of(value: &Value) -> Result<PathBuf> {
    match value {
        Value::String(s) => Ok(system::lexical(Path::new(s))),
        other => Err(Error::type_error(format!(
            "expected a path string, got {}",
            other.type_name()
        ))),
    }
}

/// Lowercase hexadecimal SHA-256 digest of `text`.
pub fn sha256_hex(text: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

/// The SHA-256 of text parts joined (operation and setup VM uids).
pub fn hash_parts(parts: &[&Value]) -> Result<String> {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    for (i, part) in parts.iter().enumerate() {
        let s = part.as_str().ok_or_else(|| if i == 0 { concat_error(part.type_name(), "string") } else { concat_error("string", part.type_name()) })?;
        hash.update(s.as_bytes());
    }
    Ok(format!("{:x}", hash.finalize()))
}

fn concat_error(left: &str, right: &str) -> Error {
    Error::type_error(format!("cannot concatenate {left} and {right}"))
}

pub fn id_text(value: &Value) -> Result<&str> {
    value.as_str().ok_or_else(|| Error::type_error("expected an identifier string"))
}
