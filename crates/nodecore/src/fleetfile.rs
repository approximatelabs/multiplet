//! The fleet file grammar (multiplet_spec, in spec/) as the node checks it.
//!
//! The grammar raises ``SpecError``. The node reports every actionable error as a
//! ``ControlError`` (its APIs answer 400, its CLI exits 2), so the grammar's
//! checking entry points are wrapped here and nothing else. Readers of a
//! normalized document (``vcpu_of``, ``network_of``, ...) are imported from
//! ``multiplet_spec::fleet`` directly.
use crate::{Error, Result};
use serde_json::Value;

fn control_error(e: multiplet_spec::Error) -> Error {
    let e = spec_error(e);
    if e.class == "SpecError" {
        Error::control(e.to_string()).from_cause(e)
    } else {
        e
    }
}
/// A fleet document (as the user wrote it) normalized; `bounds` checks the node's limits.
pub fn normalize(document: &Value, bounds: bool) -> Result<Value> {
    multiplet_spec::fleet::normalize(document, bounds).map_err(control_error)
}
/// `value` is a number of at least `minimum` (an integer when `integer`).
pub fn number(value: &Value, label: &str, minimum: f64, integer: bool) -> Result<()> {
    multiplet_spec::fleet::number(value, label, minimum, integer).map_err(control_error)
}

// `multiplet_spec::Error` stores the formatted missing-key representation as text, while
// `hostbase::Error` stores the underlying key value and formats it on display.
fn missing_key(repr: &str) -> Option<Value> {
    let quote = repr.chars().next()?;
    if !matches!(quote, '\'' | '"') {
        return serde_json::from_str(repr).ok();
    }
    Some(Value::String(repr.strip_prefix(quote)?.strip_suffix(quote)?.to_owned()))
}
pub(crate) fn spec_error(e: multiplet_spec::Error) -> Error {
    let mut error = if e.kind == "MissingKey" {
        missing_key(&e.message)
            .map(|k| Error::key(&k))
            .unwrap_or_else(|| Error::new(e.kind, e.message))
    } else {
        Error::new(e.kind, e.message)
    };
    if !e.suppress_context {
        if let Some(prior) = e.context {
            error.context = Some(Box::new(spec_error(*prior)));
        }
    }
    error
}
