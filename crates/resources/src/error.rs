//! Failures of admission, placement, and host enforcement.
//!
//! Filesystem failures are the kernel error. The variants here are the outcomes a
//! caller acts on: a spec that can never fit, a host that is full right now, a
//! reclaim that has to happen first, a stale permission, a busy gate.

use std::fmt;

use multiplet_kernel::Error as KernelError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The request can never succeed as stated.
    Control,
    /// It does not fit right now; try again when space frees.
    Capacity,
    /// A cgroup is still above the cap being applied. `Error::mib` is the headroom.
    ReclaimNeeded,
    /// The fleet fits once other fleets give back burst. `Error::mib` is that amount.
    AwaitingReclaim,
    /// The reclaimer should wait and look again.
    Deferred,
    /// Burst memory is fully lent.
    BurstHeld,
    /// The host cannot do this until a transient condition clears.
    Unavailable,
    /// An authority stop won the race.
    StopPreempted,
    /// The permission is for another epoch.
    PermissionStale,
    /// The gate refused. `cause` says why.
    GateRefused,
    /// Another holder has the authority gate.
    Busy,
    /// A system call failed. `errno` when known.
    Io,
    /// The path is not there (`errno` ENOENT). Also `is(Io)`.
    NotFound,
    /// The call would block (`errno` EAGAIN). Also `is(Io)`.
    WouldBlock,
    /// Permission denied. Also `is(Io)`.
    Denied,
    /// A value does not have the shape this code stores or accepts.
    Invalid,
    /// A bug, a panicked job, or a database failure.
    Other,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Error {
    pub kind: Kind,
    pub message: String,
    /// Headroom, in MiB, for `ReclaimNeeded` and `AwaitingReclaim`.
    pub mib: Option<f64>,
    pub errno: Option<i32>,
    pub cause: Option<String>,
    pub source: Option<Box<Error>>,
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn new(kind: Kind, message: impl Into<String>) -> Self {
        let kind_tag = kind;
        Error {
            kind,
            message: message.into(),
            mib: None,
            errno: None,
            cause: (kind_tag == Kind::GateRefused).then(|| "refused".into()),
            source: None,
        }
    }

    pub fn control(message: impl Into<String>) -> Self {
        Self::new(Kind::Control, message)
    }
    pub fn capacity(message: impl Into<String>) -> Self {
        Self::new(Kind::Capacity, message)
    }
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::new(Kind::Unavailable, message)
    }
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(Kind::Invalid, message)
    }
    pub fn io(message: impl Into<String>) -> Self {
        Self::new(Kind::Io, message)
    }
    pub fn other(message: impl Into<String>) -> Self {
        Self::new(Kind::Other, message)
    }
    pub fn gate_refused(message: impl Into<String>, cause: &str) -> Self {
        let mut error = Self::new(Kind::GateRefused, message);
        error.cause = Some(cause.to_owned());
        error
    }
    pub fn with_mib(mut self, mib: f64) -> Self {
        self.mib = Some(mib);
        self
    }

    pub fn is(&self, class: Kind) -> bool {
        use Kind::*;
        if self.kind == class {
            return true;
        }
        match class {
            Control => matches!(
                self.kind,
                Capacity | ReclaimNeeded | AwaitingReclaim | Deferred | BurstHeld
                    | Unavailable | StopPreempted | PermissionStale | GateRefused
            ),
            Capacity => matches!(self.kind, ReclaimNeeded | AwaitingReclaim | Deferred | BurstHeld),
            StopPreempted => matches!(self.kind, PermissionStale | GateRefused),
            Io => matches!(self.kind, NotFound | WouldBlock | Denied),
            _ => false,
        }
    }

    pub fn is_control(&self) -> bool {
        self.is(Kind::Control)
    }
    pub fn is_capacity(&self) -> bool {
        self.is(Kind::Capacity)
    }
    pub fn is_os(&self) -> bool {
        self.is(Kind::Io)
    }
    pub fn is_not_found(&self) -> bool {
        self.kind == Kind::NotFound || self.errno == Some(libc::ENOENT)
    }
    pub fn is_blocking(&self) -> bool {
        self.kind == Kind::WouldBlock || self.errno == Some(libc::EAGAIN)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source.as_deref().map(|e| e as _)
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        let kind = match error.raw_os_error() {
            Some(libc::ENOENT) => Kind::NotFound,
            Some(libc::EAGAIN | libc::EALREADY | libc::EINPROGRESS) => Kind::WouldBlock,
            Some(libc::EPERM | libc::EACCES) => Kind::Denied,
            None => match error.kind() {
                std::io::ErrorKind::NotFound => Kind::NotFound,
                std::io::ErrorKind::WouldBlock => Kind::WouldBlock,
                std::io::ErrorKind::PermissionDenied => Kind::Denied,
                _ => Kind::Io,
            },
            _ => Kind::Io,
        };
        Error {
            kind,
            message: error.to_string(),
            mib: None,
            errno: error.raw_os_error(),
            cause: None,
            source: None,
        }
    }
}

impl From<serde_json::Error> for Error {
    fn from(error: serde_json::Error) -> Self {
        Error::invalid(error.to_string())
    }
}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        let message = if matches!(error.sqlite_error_code(), Some(rusqlite::ErrorCode::CannotOpen)) {
            "unable to open database file".into()
        } else {
            error.to_string()
        };
        Error::other(message)
    }
}

impl From<KernelError> for Error {
    fn from(error: KernelError) -> Self {
        let kind = match error.kind {
            multiplet_kernel::Kind::Control => Kind::Control,
            multiplet_kernel::Kind::Refused => Kind::GateRefused,
            multiplet_kernel::Kind::Stale => Kind::PermissionStale,
            multiplet_kernel::Kind::Busy => Kind::Busy,
            multiplet_kernel::Kind::Io if error.is_not_found() => Kind::NotFound,
            multiplet_kernel::Kind::Io if error.is_blocking() => Kind::WouldBlock,
            multiplet_kernel::Kind::Io
                if matches!(error.errno, Some(libc::EACCES | libc::EPERM)) =>
            {
                Kind::Denied
            }
            multiplet_kernel::Kind::Io => Kind::Io,
            multiplet_kernel::Kind::Invalid => Kind::Invalid,
            multiplet_kernel::Kind::NotFound => Kind::NotFound,
            multiplet_kernel::Kind::Capacity => Kind::Capacity,
            multiplet_kernel::Kind::Unavailable | multiplet_kernel::Kind::Pending => Kind::Unavailable,
            multiplet_kernel::Kind::Preempted => Kind::StopPreempted,
            multiplet_kernel::Kind::Conflict
            | multiplet_kernel::Kind::Unsupported
            | multiplet_kernel::Kind::NotResumable
            | multiplet_kernel::Kind::NotAuthority => Kind::Control,
            _ => Kind::Other,
        };
        Error {
            kind,
            message: error.message,
            mib: None,
            errno: error.errno,
            cause: error.cause,
            source: None,
        }
    }
}
