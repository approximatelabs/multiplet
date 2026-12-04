//! One error type, from the kernel. Three refusals stay distinguishable because a
//! caller retires a fleet, queues it, or rejects the spec on them: `cause` is
//! `runtime_incompatible`, `capacity`, or `unsupported`.

pub use kernel::{Error, Kind, Result};

use std::path::Path;

pub const CAUSE_RUNTIME: &str = "runtime_incompatible";
pub const CAUSE_CAPACITY: &str = "capacity";
pub const CAUSE_UNSUPPORTED: &str = "unsupported";

fn caused(message: impl Into<String>, cause: &str) -> Error {
    let mut error = Error::control(message);
    error.cause = Some(cause.to_owned());
    error
}

/// Journals were written by a runtime that cannot replay them. The fleet is retired.
pub fn not_resumable(message: impl Into<String>) -> Error {
    caused(message, CAUSE_RUNTIME)
}

/// The fleet can never fit the model cache. It is refused, not queued.
pub fn capacity(message: impl Into<String>) -> Error {
    caused(message, CAUSE_CAPACITY)
}

/// The node does not offer what the spec asks for.
pub fn unsupported(message: impl Into<String>) -> Error {
    caused(message, CAUSE_UNSUPPORTED)
}

pub fn is_not_resumable(error: &Error) -> bool {
    error.cause.as_deref() == Some(CAUSE_RUNTIME)
}
pub fn is_capacity(error: &Error) -> bool {
    error.cause.as_deref() == Some(CAUSE_CAPACITY)
}
/// Class name the driver and controller still dispatch on. Harness itself branches on `cause`.
pub fn public_class(error: &Error) -> &'static str {
    match error.cause.as_deref() {
        Some(CAUSE_RUNTIME) => "NotResumable",
        Some(CAUSE_CAPACITY) => "Capacity",
        Some(CAUSE_UNSUPPORTED) => "Unsupported",
        _ => error.class(),
    }
}

pub fn io(error: &std::io::Error, path: &Path) -> Error {
    Error::os(error, Some(path))
}

pub fn spec_error(error: multiplet_spec::Error) -> Error {
    if error.is_validation() {
        Error::control(error.message)
    } else {
        Error::invalid(error.message)
    }
}
