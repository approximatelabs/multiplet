//! The reclaimer's error: a class name the controller and the node API report, and
//! the family a pass tells apart.

use std::fmt;

// --------------------------------------------------------------------------- #
// Exceptions
// --------------------------------------------------------------------------- #
/// The error families a pass tells apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    /// ``IoError`` and its subclasses (NotFound, Timeout, WouldBlock ...).
    Os,
    /// ``ControlError`` and subclasses other than the two below (Capacity, Unavailable ...).
    Control,
    /// ``resources.manager.Deferred`` (a Capacity, so a ControlError).
    Deferred,
    /// ``resources.manager.BurstHeld`` (a Capacity, so a ControlError).
    BurstHeld,
    /// `CommandTimeout`.
    CommandTimeout,
    Key,
    /// ``InvalidValue`` and subclasses (InvalidJson, InvalidUtf8).
    Value,
    Type,
    Index,
    /// Any other runtime error (attribute, arithmetic, HTTP client, ...).
    Other,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Error {
    pub kind: ErrorKind,
    /// The class name callers report.
    pub class: String,
    /// The message.
    pub text: String,
    /// Detailed arguments carried across the controller boundary.
    pub args_repr: Option<String>,
    /// ``exc.status`` (the HTTP status of a refused Firecracker request).
    pub status: Option<i64>,
    pub errno: Option<i32>,
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn class(class: &str, kind: ErrorKind, text: impl Into<String>) -> Error {
        Error { kind, class: class.to_string(), text: text.into(), args_repr: None, status: None, errno: None }
    }
    pub fn control(text: impl Into<String>) -> Error {
        Error::class("ControlError", ErrorKind::Control, text)
    }
    pub fn capacity(text: impl Into<String>) -> Error {
        Error::class("Capacity", ErrorKind::Control, text)
    }
    pub fn unavailable(text: impl Into<String>) -> Error {
        Error::class("Unavailable", ErrorKind::Control, text)
    }
    pub fn deferred(text: impl Into<String>) -> Error {
        Error::class("Deferred", ErrorKind::Deferred, text)
    }
    pub fn burst_held(text: impl Into<String>) -> Error {
        Error::class("BurstHeld", ErrorKind::BurstHeld, text)
    }
    pub fn value(text: impl Into<String>) -> Error {
        Error::class("InvalidValue", ErrorKind::Value, text)
    }
    pub fn type_error(text: impl Into<String>) -> Error {
        Error::class("InvalidType", ErrorKind::Type, text)
    }
    pub fn index(text: impl Into<String>) -> Error {
        Error::class("OutOfBounds", ErrorKind::Index, text)
    }
    pub fn key(key: &str) -> Error {
        Error::class("MissingKey", ErrorKind::Key, key)
    }
    pub fn attribute(type_name: &str, attribute: &str) -> Error {
        Error::class(
            "MissingAttribute",
            ErrorKind::Other,
            format!("expected an object with field '{attribute}' (got {type_name})"),
        )
    }
    pub fn other(class: &str, text: impl Into<String>) -> Error {
        Error::class(class, ErrorKind::Other, text)
    }
    pub fn timeout_expired(text: impl Into<String>) -> Error {
        Error::class("CommandTimeout", ErrorKind::CommandTimeout, text)
    }
    /// Construct an OS-backed I/O error with `errno` and message `strerror`.
    pub fn os(class: &str, errno: i32, strerror: &str) -> Error {
        let mut error = Error::class(class, ErrorKind::Os, format!("[Errno {errno}] {strerror}"));
        error.errno = Some(errno);
        error
    }
    /// An IoError raised with one message (``Timeout("timed out")``).
    pub fn os_text(class: &str, text: impl Into<String>) -> Error {
        Error::class(class, ErrorKind::Os, text)
    }
    pub fn with_status(mut self, status: i64) -> Error {
        self.status = Some(status);
        self
    }

    /// From a failed system call on ``path`` (named in the message).
    pub fn io(error: &std::io::Error, path: Option<&std::path::Path>) -> Error {
        use std::io::ErrorKind as K;
        if error.kind() == K::InvalidData && error.raw_os_error().is_none() {
            // read_text() of bytes that are not UTF-8: InvalidUtf8, a InvalidValue.
            return Error::class("InvalidUtf8", ErrorKind::Value, "invalid utf-8");
        }
        if error.kind() == K::InvalidInput && error.raw_os_error().is_none() && error.to_string().contains("NUL") {
            return Error::value("embedded null byte");
        }
        let Some(errno) = error.raw_os_error() else {
            let class = match error.kind() {
                K::TimedOut | K::WouldBlock => "Timeout",
                K::UnexpectedEof => "ConnectionReset",
                _ => "IoError",
            };
            return Error::os_text(class, error.to_string());
        };
        let class = match errno {
            libc::ENOENT => "NotFound",
            libc::EACCES | libc::EPERM => "PermissionDenied",
            libc::EEXIST => "AlreadyExists",
            libc::EISDIR => "IsDirectory",
            libc::ENOTDIR => "NotDirectory",
            libc::ESRCH => "NoSuchProcess",
            libc::ECHILD => "NoChildProcess",
            libc::EAGAIN | libc::EINPROGRESS | libc::EALREADY => "WouldBlock",
            libc::ECONNREFUSED => "ConnectionRefused",
            libc::ECONNABORTED => "ConnectionAborted",
            libc::ECONNRESET => "ConnectionReset",
            libc::EPIPE | libc::ESHUTDOWN => "BrokenPipe",
            libc::ETIMEDOUT => "Timeout",
            libc::EINTR => "Interrupted",
            _ => "IoError",
        };
        let full = error.to_string();
        let strerror = full.rsplit_once(" (os error").map_or(full.as_str(), |(text, _)| text);
        let mut result = Error::os(class, errno, strerror);
        if let Some(path) = path {
            result.text = format!("{}: {path:?}", result.text);
        }
        result
    }


}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.class, self.text)
    }
}

impl std::error::Error for Error {}

/// Map an error class name to its [`ErrorKind`] via `hostbase::errors::kind_of_class`:
/// a `HostReadError` is an `ErrorKind::Os` first, and every control subclass maps to `Control`.
pub fn kind_of(class: &str) -> ErrorKind {
    if hostbase::errors::is_os_class(class) {
        ErrorKind::Os
    } else if hostbase::errors::is_control_kind(hostbase::errors::kind_of_class(class)) {
        ErrorKind::Control
    } else if class == "MissingKey" {
        ErrorKind::Key
    } else if hostbase::errors::is_value_class(class) {
        ErrorKind::Value
    } else if class == "InvalidType" {
        ErrorKind::Type
    } else if class == "OutOfBounds" {
        ErrorKind::Index
    } else {
        ErrorKind::Other
    }
}

impl From<hostbase::errors::Error> for Error {
    fn from(e: hostbase::errors::Error) -> Self {
        let mut out = Error::class(&e.class, kind_of(&e.class), e.to_string());
        // Preserve structured diagnostics supplied by the shared driver boundary.
        if !matches!(e.args.as_slice(), [serde_json::Value::String(t)] if *t == out.text) {
            let name = e.class.rsplit('.').next().unwrap_or(&e.class);
            out.args_repr = e.repr().strip_prefix(name).map(str::to_owned);
        }
        out.errno = e.errno;
        out
    }
}

/// UTF-8 text, or a InvalidUtf8 (a InvalidValue).
pub(crate) fn decode_utf8(data: &[u8]) -> Result<&str> {
    std::str::from_utf8(data).map_err(|error| Error::class("InvalidUtf8", ErrorKind::Value, error.to_string()))
}
