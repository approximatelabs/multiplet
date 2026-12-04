//! The one error type: what went wrong (`Kind`), a message for people, and the
//! facts callers branch on (`errno` of an IO failure, `cause` of a refusal, `mib` of a
//! capacity refusal that waits for reclaim) plus the API's `details` object.

use std::fmt;
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The control state forbids the request (a bad command, a held fleet).
    Control,
    /// The gate refused execution; `cause` says why (control_policy, authorization_exhausted, ...).
    Refused,
    /// The permission is for another scope or epoch.
    Stale,
    /// The authority gate is held by someone else.
    Busy,
    /// A filesystem or system call failed (`errno`).
    Io,
    /// A value read or given does not have the expected shape.
    Invalid,
    /// The effects log is damaged (a bad frame followed by good ones).
    Corrupt,
    /// Anything else (a panicked job, a closed pool, a bug).
    Other,
    /// A named thing (fleet, agent, run, image, key) does not exist.
    NotFound,
    /// The request conflicts with the current state (HTTP 409).
    Conflict,
    /// The request is understood but this node does not support it (HTTP 422).
    Unsupported,
    /// The run cannot be resumed here; `cause` names why (runtime_incompatible, not_this_authority).
    NotResumable,
    /// This node is not the authority for the request (HTTP 403).
    NotAuthority,
    /// Not enough room now; `mib` is the memory a reclaim must free first, when known.
    Capacity,
    /// A dependency or the host is unavailable right now; retry later (HTTP 503).
    Unavailable,
    /// The answer is not ready yet (a build, a verification); poll again.
    Pending,
    /// A stop or a newer request took precedence over this one.
    Preempted,
    /// A model provider refused or failed.
    ProviderFailure,
    /// A subprocess, socket or wait ran out of time.
    Timeout,
    /// The process is shutting down.
    Interrupted,
    /// A tenant-visible payload contained an internal node or model address.
    InternalAddress,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Error {
    pub kind: Kind,
    pub message: String,
    pub errno: Option<i32>,
    /// Why: the refusal cause, or the reason a run is not resumable.
    pub cause: Option<String>,
    /// Capacity: the memory (MiB) a reclaim must free before this can start.
    pub mib: Option<i64>,
    /// The API error's `details` object.
    pub details: Option<Box<serde_json::Map<String, serde_json::Value>>>,
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn new(kind: Kind, message: impl Into<String>) -> Self {
        Error { kind, message: message.into(), errno: None, cause: None, mib: None, details: None }
    }
    pub fn control(message: impl Into<String>) -> Self {
        Self::new(Kind::Control, message)
    }
    pub fn stale(message: impl Into<String>) -> Self {
        Self::new(Kind::Stale, message)
    }
    pub fn refused(message: impl Into<String>, cause: &str) -> Self {
        Self::new(Kind::Refused, message).with_cause(cause)
    }
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(Kind::Invalid, message)
    }
    pub fn other(message: impl Into<String>) -> Self {
        Self::new(Kind::Other, message)
    }
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(Kind::NotFound, message)
    }
    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(Kind::Conflict, message)
    }
    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::new(Kind::Unsupported, message)
    }
    pub fn capacity(message: impl Into<String>) -> Self {
        Self::new(Kind::Capacity, message)
    }
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::new(Kind::Unavailable, message)
    }
    pub fn not_resumable(message: impl Into<String>, reason: &str) -> Self {
        Self::new(Kind::NotResumable, message).with_cause(reason)
    }
    pub fn internal_address(source: &str) -> Self {
        Self::new(Kind::InternalAddress, format!("internal address in {source}"))
    }
    pub fn not_regular(kind: &str) -> Self {
        Error {
            errno: Some(libc::EINVAL),
            cause: Some(format!("not_regular:{kind}")),
            ..Self::new(Kind::Io, format!("not a regular file (a {kind})"))
        }
    }
    pub fn not_regular_kind(&self) -> Option<&str> {
        self.cause.as_deref().and_then(|c| c.strip_prefix("not_regular:"))
    }
    pub fn with_cause(mut self, cause: impl Into<String>) -> Self {
        self.cause = Some(cause.into());
        self
    }
    /// The same error with `context: ` in front of its message.
    pub fn context(mut self, context: impl fmt::Display) -> Self {
        self.message = format!("{context}: {}", self.message);
        self
    }
    pub fn os(error: &std::io::Error, path: Option<&Path>) -> Self {
        let message = match path {
            Some(p) => format!("{error}: {}", p.display()),
            None => error.to_string(),
        };
        Error { errno: error.raw_os_error(), ..Self::new(Kind::Io, message) }
    }
    pub fn errno(errno: i32, path: Option<&Path>) -> Self {
        Self::os(&std::io::Error::from_raw_os_error(errno), path)
    }
    pub fn last_os(path: Option<&Path>) -> Self {
        Self::os(&std::io::Error::last_os_error(), path)
    }

    pub fn is(&self, kind: Kind) -> bool {
        self.kind == kind
    }
    /// A control-plane refusal, lifecycle outcome, or unavailable dependency.
    pub fn is_control(&self) -> bool {
        use Kind::*;
        matches!(self.kind, Control | Refused | Stale | Busy | Conflict | Unsupported |
            NotResumable | NotAuthority | Capacity | Unavailable | Pending | Preempted | ProviderFailure)
    }
    pub fn is_os(&self) -> bool {
        self.kind == Kind::Io
    }
    pub fn is_not_found(&self) -> bool {
        self.errno == Some(libc::ENOENT)
    }
    pub fn is_blocking(&self) -> bool {
        self.errno == Some(libc::EAGAIN)
    }
    /// An error that means "no usable state here" (control, IO, a bad value), as opposed
    /// to a damaged log or a bug.
    pub fn is_common(&self) -> bool {
        !matches!(self.kind, Kind::Corrupt | Kind::Other)
    }
    /// The class name the not-yet-typed callers dispatch on. Goes with the last of them.
    pub fn class(&self) -> &'static str {
        match self.kind {
            Kind::Control => "ControlError",
            Kind::Refused => "GateRefused",
            Kind::Stale => "PermissionStale",
            Kind::Busy => "Busy",
            Kind::Io if self.not_regular_kind().is_some() => "NotRegular",
            Kind::Io if self.is_not_found() => "NotFound",
            Kind::Io if self.is_blocking() => "WouldBlock",
            Kind::Io => "IoError",
            Kind::Invalid => "InvalidValue",
            Kind::Corrupt => "CorruptLog",
            Kind::Other => "Runtime",
            Kind::NotFound => "MissingKey",
            Kind::Conflict => "Conflict",
            Kind::Unsupported => "Unsupported",
            Kind::NotResumable => "NotResumable",
            Kind::NotAuthority => "NotAuthority",
            Kind::Capacity if self.mib.is_some() => "AwaitingReclaim",
            Kind::Capacity => "Capacity",
            Kind::Unavailable => "Unavailable",
            Kind::Pending => "Pending",
            Kind::Preempted => "StopPreempted",
            Kind::ProviderFailure => "ProviderFailure",
            Kind::Timeout => "Timeout",
            Kind::Interrupted => "SignalInterrupt",
            Kind::InternalAddress => "InternalAddress",
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Error::os(&error, None)
    }
}

impl From<serde_json::Error> for Error {
    fn from(error: serde_json::Error) -> Self {
        Error::invalid(error.to_string())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}
