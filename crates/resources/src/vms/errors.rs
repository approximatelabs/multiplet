//! Recovery classes the driver and the reclaimer branch on, carried on
//! [`multiplet_kernel::Error::cause`].

pub use multiplet_kernel::{Error, Kind, Result};

pub fn boot_memory(message: impl Into<String>) -> Error {
    tagged("BootMemory", Error::control(message))
}

pub fn stop_preempted(message: impl Into<String>) -> Error {
    tagged("StopPreempted", Error::control(message))
}

pub fn unavailable(message: impl Into<String>) -> Error {
    tagged("Unavailable", Error::control(message))
}

/// A Firecracker API response. `status` is what the reclaimer uses to tell a
/// definite "no balloon" (4xx) from a transient failure (missing or 5xx).
pub fn firecracker(status: u16, message: impl Into<String>) -> Error {
    tagged(format!("Firecracker:{status}"), Error::control(message))
}

pub fn timed_out(message: impl Into<String>) -> Error {
    tagged("CommandTimeout", Error::other(message))
}

pub fn remote_disconnected(message: impl Into<String>) -> Error {
    tagged("ConnectionClosed", Error::other(message))
}

fn tagged(cause: impl Into<String>, error: Error) -> Error {
    Error { cause: Some(cause.into()), ..error }
}

/// The name the driver and the reclaimer dispatch on.
/// A Firecracker HTTP failure stays `ControlError`; its status is [`firecracker_status`].
/// Any other `cause` is a product class (`BootMemory`, `StopPreempted`, `Capacity`, ...).
pub fn recovery_class(error: &Error) -> &str {
    match error.cause.as_deref() {
        Some(cause) if cause.starts_with("Firecracker:") => "ControlError",
        Some(cause) => cause,
        None => error.class(),
    }
}

/// Tag a product class onto an error without inventing a second error enum.
pub fn with_class(class: &str, error: Error) -> Error {
    tagged(class, error)
}

pub fn firecracker_status(error: &Error) -> Option<u16> {
    error.cause.as_deref()?.strip_prefix("Firecracker:")?.parse().ok()
}

pub fn is_timeout(error: &Error) -> bool {
    error.cause.as_deref() == Some("CommandTimeout")
}

pub fn os(errno: i32, path: Option<&std::path::Path>) -> Error {
    Error::os(&std::io::Error::from_raw_os_error(errno), path)
}

pub fn io(error: std::io::Error, path: Option<&std::path::Path>) -> Error {
    Error::os(&error, path)
}
