//! Structured driver errors carrying a wire class name, optional OS errno, path context,
//! and typed attributes. Branching code classifies errors through [`Error::kind`]
//! (`kernel::Kind`), `errno`, and typed predicates (`is_control`, `is_os`, `is_transient_fault`)
//! rather than dynamic class-name inheritance lookups.

mod attributes;
pub use attributes::Attributes;
use crate::doc::Value;
use crate::doc::DocExt as _;
use std::fmt;
use std::path::Path;

#[derive(Debug, Clone, PartialEq)]
pub struct Error {
    /// Error class name (`ControlError`, `NotFound`, `MissingKey`, ...).
    pub class: String,
    /// Structured arguments used for display and wire diagnostics.
    pub args: Vec<Value>,
    /// OS error fields: errno and affected paths.
    pub errno: Option<i32>,
    pub filename: Option<Value>,
    pub filename2: Option<Value>,
    /// Typed error attributes (`mib`, `cause`, `reason`, `cmd`/`timeout`/`output`/`stderr`).
    pub attrs: Attributes,
    /// Explicit cause (`from_cause`) and chained context (`during`).
    pub cause: Option<Box<Error>>,
    pub context: Option<Box<Error>>,
    pub suppress_context: bool,
    rendered: Option<String>,
}

pub type Result<T> = std::result::Result<T, Error>;

/// Every error class name recognized by [`kind_of_class`] (used by error-mapping tests).
pub const KNOWN_CLASSES: &[&str] = &[
    "Recoverable", "SignalInterrupt", "Cancelled", "ProcessExit", "ControlError",
    "Conflict", "Unsupported", "NotResumable", "Capacity", "AwaitingReclaim",
    "Unavailable", "FleetFailures", "HostTimeout", "HostReadError",
    "BootMemory", "Pending", "StopPreempted", "PermissionStale", "GateRefused",
    "ProviderFailure", "Refused", "ContractError", "IoError", "SpecialFile",
    "SameFile", "NotFound", "NotRegular", "AlreadyExists",
    "PermissionDenied", "NoSuchProcess", "NoChildProcess", "WouldBlock",
    "IsDirectory", "NotDirectory", "Interrupted", "Timeout",
    "ConnectionError", "BrokenPipe", "ConnectionRefused",
    "ConnectionReset", "ConnectionAborted", "InvalidValue", "InvalidJson",
    "EncodingError", "InvalidUtf8", "InvalidType",
    "MissingAttribute", "MissingKey", "OutOfBounds",
    "Overflow", "Runtime", "RecursionLimit",
    "NotImplemented", "Subprocess", "CommandTimeout",
    "ProcessFailed", "DatabaseError", "DatabaseCorrupt",
];

/// Map an error class name to its canonical [`kernel::Kind`].
pub fn kind_of_class(class: &str) -> kernel::Kind {
    use kernel::Kind as K;
    match class {
        "ResumeNotAuthority" | "NotResumable" => K::NotResumable,
        "NotAuthority" => K::NotAuthority,
        "InternalAddress" => K::InternalAddress,
        "CorruptLog" | "DatabaseCorrupt" => K::Corrupt,
        "Busy" => K::Busy,
        "GateRefused" => K::Refused,
        "PermissionStale" => K::Stale,
        "StopPreempted" => K::Preempted,
        "Conflict" => K::Conflict,
        "Unsupported" => K::Unsupported,
        "Capacity" | "AwaitingReclaim" => K::Capacity,
        "Unavailable" | "FleetFailures" | "HostTimeout" | "HostReadError" => {
            K::Unavailable
        }
        "Pending" | "VerificationPending" => K::Pending,
        "ProviderFailure" | "Refused" => K::ProviderFailure,
        "ControlError" | "BootMemory" | "ContractError" => K::Control,
        "CommandTimeout" | "Timeout" => K::Timeout,
        "IoError"
        | "SpecialFile"
        | "SameFile"
        | "NotFound"
        | "NotRegular"
        | "AlreadyExists"
        | "PermissionDenied"
        | "NoSuchProcess"
        | "NoChildProcess"
        | "WouldBlock"
        | "IsDirectory"
        | "NotDirectory"
        | "Interrupted"
        | "ConnectionError"
        | "BrokenPipe"
        | "ConnectionRefused"
        | "ConnectionReset"
        | "ConnectionAborted"
        | "DatabaseError" => K::Io,
        "InvalidValue"
        | "InvalidJson"
        | "EncodingError"
        | "InvalidUtf8"
        | "InvalidType"
        | "MissingAttribute"
        | "Overflow" => K::Invalid,
        "MissingKey" | "OutOfBounds" => K::NotFound,
        "SignalInterrupt" | "ProcessExit" | "Cancelled" => K::Interrupted,
        _ => K::Other,
    }
}

/// True when `kind` is one of the actionable control-plane/host control error kinds.
pub fn is_control_kind(kind: kernel::Kind) -> bool {
    matches!(
        kind,
        kernel::Kind::Control
            | kernel::Kind::Conflict
            | kernel::Kind::Unsupported
            | kernel::Kind::NotResumable
            | kernel::Kind::Capacity
            | kernel::Kind::Unavailable
            | kernel::Kind::Pending
            | kernel::Kind::Preempted
            | kernel::Kind::Stale
            | kernel::Kind::Refused
            | kernel::Kind::ProviderFailure
    )
}

/// True when `class` is a POSIX/OS error class (including `HostReadError` and `Timeout`).
pub fn is_os_class(class: &str) -> bool {
    (kind_of_class(class) == kernel::Kind::Io && class != "DatabaseError")
        || matches!(class, "Timeout" | "HostReadError")
}

/// True when `class` is a value/codec decode error class (`InvalidValue` and related categories).
pub fn is_value_class(class: &str) -> bool {
    matches!(
        class,
        "InvalidValue"
            | "InvalidJson"
            | "EncodingError"
            | "InvalidUtf8"
    )
}

/// True when `class` is a socket/pipe connection error class.
fn is_connection_class(class: &str) -> bool {
    matches!(
        class,
        "ConnectionError"
            | "BrokenPipe"
            | "ConnectionRefused"
            | "ConnectionReset"
            | "ConnectionAborted"
    )
}

/// Transient errno values: I/O error numbers indicating temporary host pressure or
/// interrupted/broken transport rather than a bad request.
pub const TRANSIENT_ERRNOS: &[i32] = &[
    libc::EINTR, libc::EIO, libc::EAGAIN, libc::EBUSY, libc::EMFILE, libc::ENFILE, libc::ENOBUFS,
    libc::ETIMEDOUT, libc::ECONNREFUSED, libc::ECONNRESET, libc::ECONNABORTED, libc::EPIPE,
];

pub fn strerror(errno: i32) -> String {
    unsafe {
        let p = libc::strerror(errno);
        if p.is_null() {
            return format!("Unknown error {errno}");
        }
        std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned()
    }
}

/// Map a POSIX errno to its OS error class name.
pub fn os_class(errno: i32) -> &'static str {
    match errno {
        libc::ENOENT => "NotFound",
        libc::EEXIST => "AlreadyExists",
        libc::EACCES | libc::EPERM => "PermissionDenied",
        libc::ESRCH => "NoSuchProcess",
        libc::ECHILD => "NoChildProcess",
        libc::EAGAIN | libc::EALREADY | libc::EINPROGRESS => "WouldBlock",
        libc::EISDIR => "IsDirectory",
        libc::ENOTDIR => "NotDirectory",
        libc::EINTR => "Interrupted",
        libc::ETIMEDOUT => "Timeout",
        libc::EPIPE | libc::ESHUTDOWN => "BrokenPipe",
        libc::ECONNREFUSED => "ConnectionRefused",
        libc::ECONNRESET => "ConnectionReset",
        libc::ECONNABORTED => "ConnectionAborted",
        _ => "IoError",
    }
}

impl Error {
    /// Construct an error with a single message argument.
    pub fn new(class: &str, text: impl Into<String>) -> Error {
        Self::with_args(class, vec![Value::String(text.into())])
    }

    /// Construct an error with explicit arguments.
    pub fn with_args(class: &str, args: Vec<Value>) -> Error {
        Error { class: class.to_string(), args, errno: None, filename: None, filename2: None, attrs: Attributes::default(), cause: None, context: None, suppress_context: false, rendered: None }
    }

    /// A peer error with a preformatted message and no structured arguments.
    pub fn from_rendered(class: &str, text: String) -> Error {
        let mut error = Self::with_args(class, Vec::new());
        error.rendered = Some(text);
        error
    }

    pub fn control(text: impl Into<String>) -> Error { Error::new("ControlError", text) }
    pub fn unavailable(text: impl Into<String>) -> Error { Error::new("Unavailable", text) }
    pub fn capacity(text: impl Into<String>) -> Error { Error::new("Capacity", text) }
    pub fn stop_preempted(text: impl Into<String>) -> Error { Error::new("StopPreempted", text) }
    pub fn contract(text: impl Into<String>) -> Error { Error::new("ContractError", text) }
    pub fn value(text: impl Into<String>) -> Error { Error::new("InvalidValue", text) }
    pub fn type_error(text: impl Into<String>) -> Error { Error::new("InvalidType", text) }
    pub fn attribute(text: impl Into<String>) -> Error { Error::new("MissingAttribute", text) }
    pub fn index(text: impl Into<String>) -> Error { Error::new("OutOfBounds", text) }

    /// Build a `NotResumable` error with `reason = "runtime_incompatible"`.
    pub fn not_resumable(text: impl Into<String>) -> Error {
        let mut e = Error::new("NotResumable", text);
        e.attrs.set("reason", Value::String("runtime_incompatible".into()));
        e
    }

    /// Build an `AwaitingReclaim` error carrying the requested `mib` attribute.
    pub fn awaiting_reclaim(mib: Value, text: impl Into<String>) -> Error {
        let mut e = Error::new("AwaitingReclaim", text);
        e.attrs.set("mib", mib);
        e
    }

    /// Build a `MissingKey` error displaying the formatted key.
    pub fn key(key: &Value) -> Error { Error::with_args("MissingKey", vec![key.clone()]) }
    pub fn key_str(key: &str) -> Error { Error::key(&Value::String(key.to_string())) }

    /// Build an OS error from an errno and optional path.
    pub fn os(errno: i32, path: Option<&Path>) -> Error {
        Error {
            class: os_class(errno).to_string(),
            args: vec![Value::int(errno as i128), Value::String(strerror(errno))],
            errno: Some(errno),
            filename: path.map(Value::of),
            filename2: None,
            attrs: Attributes::default(),
            cause: None, context: None, suppress_context: false,
            rendered: None,
        }
    }

    /// Text that could not be decoded: the bytes at `start..end` of `bytes` are not `encoding`.
    pub fn codec(class: &str, encoding: &str, bytes: &[u8], start: usize, end: usize, reason: &str) -> Self {
        let mut error = Self::with_args(class, vec![serde_json::Value::from(encoding), serde_json::Value::from(reason)]);
        let label = if encoding.eq_ignore_ascii_case("utf-8") { "UTF-8" } else { encoding };
        error.rendered = Some(if end == start + 1 {
            format!("invalid {label} byte 0x{:02x} at position {start}: {reason}", bytes.get(start).copied().unwrap_or(0))
        } else {
            format!("invalid {label} bytes at position {start}-{}: {reason}", end.saturating_sub(1))
        });
        error
    }

    pub fn os_message(errno: i32, text: &str) -> Error {
        let mut e = Error::os(errno, None);
        e.args[1] = serde_json::Value::from(text);
        e
    }

    /// Build an `IoError` without an OS errno.
    pub fn os_plain(text: impl Into<String>) -> Error { Error::new("IoError", text) }

    pub fn io(error: std::io::Error, path: Option<&Path>) -> Error {
        match error.raw_os_error() {
            Some(errno) => Error::os(errno, path),
            None => Error::os_plain(error.to_string()),
        }
    }

    pub fn last_os(path: Option<&Path>) -> Error { Error::io(std::io::Error::last_os_error(), path) }

    /// Build a `CommandTimeout` error with command, timeout, and captured output.
    pub fn timeout_expired(cmd: &[String], timeout: Option<f64>, stdout: Option<String>, stderr: Option<String>) -> Error {
        let cmd_value = Value::Array(cmd.iter().map(|a| Value::String(a.clone())).collect());
        let t = match timeout { Some(t) => Value::from_f64_or_int(t), None => Value::Null };
        let mut e = Error::with_args("CommandTimeout", vec![cmd_value.clone(), t.clone()]);
        e.attrs.set("cmd", cmd_value);
        e.attrs.set("timeout", t);
        e.attrs.set("output", stdout.map(Value::String).unwrap_or(Value::Null));
        e.attrs.set("stderr", stderr.map(Value::String).unwrap_or(Value::Null));
        e
    }

    pub fn during(mut self, prior: &Error) -> Error {
        let mut tail = &mut self;
        while let Some(ref mut context) = tail.context { tail = context; }
        tail.context = Some(Box::new(prior.clone()));
        self
    }

    pub fn from_cause(mut self, cause: Error) -> Error {
        self.context = Some(Box::new(cause.clone()));
        self.cause = Some(Box::new(cause));
        self.suppress_context = true;
        self
    }

    /// False only for termination/interrupt signals (`SignalInterrupt`, `ProcessExit`).
    pub fn is_recoverable(&self) -> bool {
        !matches!(
            self.class.as_str(),
            "SignalInterrupt" | "ProcessExit"
        )
    }

    pub fn is_control(&self) -> bool {
        is_control_kind(self.kind())
    }

    pub fn is_os(&self) -> bool {
        is_os_class(&self.class)
    }

    pub fn is_value(&self) -> bool {
        is_value_class(&self.class)
    }

    pub fn is_connection(&self) -> bool {
        is_connection_class(&self.class)
            || matches!(
                self.errno,
                Some(
                    libc::EPIPE
                        | libc::ESHUTDOWN
                        | libc::ECONNREFUSED
                        | libc::ECONNRESET
                        | libc::ECONNABORTED
                )
            )
    }

    pub fn is_preempted(&self) -> bool {
        matches!(
            self.kind(),
            kernel::Kind::Preempted | kernel::Kind::Stale | kernel::Kind::Refused
        )
    }

    pub fn is_awaiting_reclaim(&self) -> bool {
        self.class == "AwaitingReclaim"
    }

    pub fn is_boot_memory(&self) -> bool {
        self.class == "BootMemory"
    }

    /// An infrastructure fault worth retrying (a busy or locked SQLite database, a
    /// subprocess or socket timeout, a reset connection, an I/O stall).
    pub fn is_transient_fault(&self) -> bool {
        if matches!(self.kind(), kernel::Kind::Unavailable | kernel::Kind::Timeout)
            || self.is_connection()
        {
            return true;
        }
        if self.class == "DatabaseError" {
            let text = self.to_string();
            return ["locked", "busy", "disk I/O"]
                .iter()
                .any(|word| text.contains(word));
        }
        self.is_os() && self.errno.is_some_and(|n| TRANSIENT_ERRNOS.contains(&n))
    }

    /// Render the error and any chained cause or context.
    pub fn traceback(&self) -> String {
        let mut text = if let Some(cause) = &self.cause {
            format!("{}\n\nCaused by:\n", cause.traceback())
        } else if let Some(context) = self.context.as_ref().filter(|_| !self.suppress_context) {
            format!("{}\n\nCaused by:\n", context.traceback())
        } else {
            String::new()
        };
        text.push_str(&self.class);
        if !self.to_string().is_empty() {
            text.push_str(&format!(": {self}"));
        }
        text
    }

    pub fn serialized_text(&self) -> Result<Box<serde_json::value::RawValue>> {
        let mut text = String::new();
        crate::doc::dump_str(&mut text, &self.to_string());
        Ok(serde_json::value::RawValue::from_string(text)
            .map_err(kernel::Error::from)?)
    }

    /// Diagnostic representation including the class name and formatted arguments.
    pub fn repr(&self) -> String {
        let name = self.class.rsplit('.').next().unwrap_or(&self.class);
        format!("{}({})", name, self.args.iter().map(|a| a.repr()).collect::<Vec<_>>().join(", "))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(text) = &self.rendered {
            return f.write_str(text);
        }
        // guest_files.HostReadError: IoError(EIO, message) whose Display is its strerror.
        if self.class == "HostReadError" {
            if let Some(Value::String(text)) = self.attrs.get("strerror") {
                return write!(f, "{text}");
            }
        }
        if self.class == "CommandTimeout" {
            let cmd = self.attrs.get("cmd").map(|c| c.repr()).unwrap_or_default();
            let timeout = self.attrs.get("timeout").map(|t| t.str()).unwrap_or_default();
            return write!(f, "Command '{cmd}' timed out after {timeout} seconds");
        }
        if let (true, Some(errno)) = (self.is_os(), self.errno) {
            let text = match self.args.get(1) { Some(Value::String(s)) => s.clone(), Some(other) => other.str(), None => strerror(errno) };
            return match (&self.filename, &self.filename2) {
                (Some(a), Some(b)) => write!(f, "[Errno {errno}] {text}: {} -> {}", a.repr(), b.repr()),
                (Some(a), None) => write!(f, "[Errno {errno}] {text}: {}", a.repr()),
                _ => write!(f, "[Errno {errno}] {text}"),
            };
        }
        match self.args.as_slice() {
            [] => Ok(()),
            [value] if self.class == "MissingKey" => write!(f, "{}", value.repr()),
            [value] => write!(f, "{}", value.str()),
            _ => write!(f, "({})", self.args.iter().map(|a| a.repr()).collect::<Vec<_>>().join(", ")),
        }
    }
}

/// Preserve implicit error context when a cleanup clause fails.
pub fn finally<T>(outcome: Result<T>, cleanup: Result<()>) -> Result<T> {
    match (outcome, cleanup) {
        (Err(prior), Err(error)) => Err(error.during(&prior)),
        (_, Err(error)) => Err(error),
        (outcome, Ok(())) => outcome,
    }
}

impl std::error::Error for Error {}

#[cfg(test)]
mod hierarchy_tests {
    use super::{is_control_kind, is_os_class, kind_of_class, Error};
    use kernel::Kind;

    #[test]
    fn every_unavailable_is_transient_and_host_read_errors_are_os_errors_too() {
        for class in ["Unavailable", "FleetFailures", "HostTimeout", "HostReadError"] {
            assert_eq!(kind_of_class(class), Kind::Unavailable, "{class}");
            assert!(is_control_kind(kind_of_class(class)), "{class}");
        }
        assert!(is_os_class("HostReadError"));
        assert!(!is_os_class("HostTimeout"));
        assert_eq!(kind_of_class("Pending"), Kind::Pending);
        assert!(Error::new("SomethingUnknown", "x").is_recoverable());
        assert!(!Error::new("SomethingUnknown", "x").is_control());
        assert!(!Error::new("SignalInterrupt", "x").is_recoverable());
    }
}

// --------------------------------------------------------------------------------------
// Conversions between `hostbase::Error` and `kernel::Error` for callers bridging both
// error types.
// --------------------------------------------------------------------------------------

impl Error {
    /// What kind of failure this is, for code that branches on it.
    pub fn kind(&self) -> kernel::Kind {
        kind_of_class(&self.class)
    }
}

impl From<Error> for kernel::Error {
    fn from(e: Error) -> kernel::Error {
        let kind = e.kind();
        let mut out = kernel::Error::new(kind, e.to_string());
        out.errno = e.errno;
        if e.class == "NotRegular" {
            let kind = e.attrs.get("kind").and_then(|v| v.as_str()).unwrap_or("other");
            out.cause = Some(format!("not_regular:{kind}"));
        } else {
            out.cause = ["cause", "reason"].iter().find_map(|k| e.attrs.get(k).and_then(|v| v.as_str()).map(str::to_owned));
        }
        if kind == kernel::Kind::NotResumable && out.cause.is_none() {
            out.cause = Some(if e.class == "ResumeNotAuthority" { "not_this_authority" } else { "runtime_incompatible" }.into());
        }
        out.mib = e.attrs.get("mib").and_then(|m| m.as_i64());
        if let Some(details) = e.attrs.get("details").and_then(|v| v.as_object()).cloned() {
            out.details = Some(Box::new(details));
        }
        out
    }
}

impl From<kernel::Error> for Error {
    fn from(e: kernel::Error) -> Error {
        if let Some(kind) = e.not_regular_kind() {
            let mut out = Error::os_message(e.errno.unwrap_or(libc::EINVAL), &e.message);
            out.class = "NotRegular".into();
            out.errno = e.errno;
            out.attrs.set("kind", kind.into());
            return out;
        }
        let mut out = match (e.kind, e.errno) {
            (kernel::Kind::Io, Some(errno)) => Error::os_message(errno, &e.message),
            _ => Error::new(e.class(), e.message.clone()),
        };
        out.errno = e.errno;
        if let Some(cause) = &e.cause {
            out.attrs.set(if e.kind == kernel::Kind::NotResumable { "reason" } else { "cause" }, cause.as_str().into());
        }
        if let Some(mib) = e.mib { out.attrs.set("mib", serde_json::Value::from(mib)); }
        if let Some(details) = &e.details {
            out.attrs.set("details", Value::Object((**details).clone()));
        }
        out
    }
}

impl From<spec::Error> for Error {
    fn from(e: spec::Error) -> Error {
        Error::new(e.kind, e.to_string())
    }
}

#[test]
fn host_read_stays_unavailable_with_errno() {
    let mut error = Error::from_rendered("HostReadError", "host read failed".into());
    error.errno = Some(libc::EIO);
    let returned = Error::from(kernel::Error::from(error));
    assert!(returned.is_control(), "{}", returned.class);
    assert_eq!(returned.kind(), kernel::Kind::Unavailable);
    assert_eq!(returned.errno, Some(libc::EIO));
    assert_eq!(returned.to_string(), "host read failed");
}

