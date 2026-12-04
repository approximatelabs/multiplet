//! The crate's one error type: a control refusal and its temporary `Unavailable` (a
//! condition of the node: callers try again), an OS error (with the text messages and
//! records carry), the sealed entry's exit, and the faults a malformed input raises.

use std::fmt;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    MissingAttribute,
    WouldBlock,
    MissingFile,
    MissingIndex,
    InvalidJson,
    MissingField,
    Overflow,
    Runtime,
    SameFile,
    SpecialFile,
    Process,
    CommandFailed,
    Utf8,
    Encoding,
    InvalidProject,
}

impl Fault {
    fn class(self) -> &'static str {
        match self {
            Self::MissingAttribute => "MissingAttribute",
            Self::WouldBlock => "WouldBlock",
            Self::MissingFile => "NotFound",
            Self::MissingIndex => "OutOfBounds",
            Self::InvalidJson => "InvalidJson",
            Self::MissingField => "MissingKey",
            Self::Overflow => "Overflow",
            Self::Runtime => "Runtime",
            Self::SameFile => "SameFile",
            Self::SpecialFile => "SpecialFile",
            Self::Process => "Subprocess",
            Self::CommandFailed => "ProcessFailed",
            Self::Utf8 => "InvalidUtf8",
            Self::Encoding => "InvalidUtf8",
            Self::InvalidProject => "error",
        }
    }
}

/// Errors shared by quota, image and export operations.
#[derive(Debug, Clone, PartialEq)]
pub enum Error {
    Control(String),
    Capacity(String),
    Unavailable(String),
    Os { errno: i32, message: String, filename: Option<String>, destination: Option<String> },
    Exit(String),
    Timeout { message: String, stdout: Option<Vec<u8>>, stderr: Option<Vec<u8>> },
    Invalid(String),
    Argument(String),
    Fault(Fault, String),
}

pub type Result<T> = std::result::Result<T, Error>;

// POSIX excludes NUL from a filename, so this prefix distinguishes an already
// quoted non-UTF-8 path label from every UTF-8 filename accepted by the kernel.
fn filename(path: &Path) -> String {
    path.to_str().map(str::to_owned).unwrap_or_else(|| format!("\0{}", crate::exports::paths::path_label(path)))
}

fn filename_repr(name: &str) -> String {
    name.strip_prefix('\0').map(str::to_owned).unwrap_or_else(|| crate::exports::paths::quote(name))
}

impl Error {
    /// Attach a path as the error's filename (for example, on `chdir` failure).
    pub(crate) fn with_path_object(mut self, path: &Path) -> Self {
        if let Self::Os { filename: slot, .. } = &mut self {
            *slot = Some(filename(path));
        }
        self
    }

    pub fn with_fd(mut self, fd: i32) -> Self {
        // WouldBlock interprets an integer third argument as
        // characters_written instead of displaying it as a filename.
        if !self.is_would_block() {
            if let Self::Os { filename, .. } = &mut self { *filename = Some(format!("\0{fd}")); }
        }
        self
    }

    /// Wire error class name for cross-crate callers.
    pub fn class(&self) -> &'static str {
        match self {
            Self::Control(_) => "ControlError",
            Self::Capacity(_) => "Capacity",
            Self::Unavailable(_) => "Unavailable",
            Self::Timeout { .. } => "CommandTimeout",
            Self::Exit(_) => "ProcessExit",
            Self::Invalid(_) => "InvalidValue",
            Self::Argument(_) => "InvalidType",
            Self::Fault(kind, _) => kind.class(),
            Self::Os { errno, .. } => match *errno {
                libc::EACCES | libc::EPERM => "PermissionDenied",
                libc::ENOENT => "NotFound",
                libc::EEXIST => "AlreadyExists",
                libc::ENOTDIR => "NotDirectory",
                libc::EISDIR => "IsDirectory",
                libc::ESRCH => "NoSuchProcess",
                libc::ECHILD => "NoChildProcess",
                libc::EAGAIN | libc::EINPROGRESS | libc::EALREADY => "WouldBlock",
                libc::EINTR => "Interrupted",
                libc::EPIPE | libc::ESHUTDOWN => "BrokenPipe",
                libc::ECONNABORTED => "ConnectionAborted",
                libc::ECONNREFUSED => "ConnectionRefused",
                libc::ECONNRESET => "ConnectionReset",
                libc::ETIMEDOUT => "Timeout",
                _ => "IoError",
            }
        }
    }

    pub fn control(message: impl Into<String>) -> Error {
        Error::Control(message.into())
    }

    pub fn capacity(message: impl Into<String>) -> Self {
        Self::Capacity(message.into())
    }

    pub fn is_capacity(&self) -> bool {
        matches!(self, Self::Capacity(_))
    }

    pub fn is_would_block(&self) -> bool {
        matches!(self.errno(), Some(libc::EAGAIN | libc::EINPROGRESS | libc::EALREADY))
    }

    pub fn unavailable(message: impl Into<String>) -> Error {
        Error::Unavailable(message.into())
    }

    /// `IoError(errno, message)` with a text of the caller's.
    pub fn os(errno: i32, message: impl Into<String>) -> Error {
        Error::Os { errno, message: message.into(), filename: None, destination: None }
    }

    /// The current `errno` for a failed call on `path`.
    pub fn last_os(path: Option<&Path>) -> Error {
        Error::from_io(&std::io::Error::last_os_error(), path)
    }

    pub fn from_errno(errno: i32, path: Option<&Path>) -> Error {
        Error::Os { errno, message: strerror(errno), destination: None, filename: path.map(filename) }
    }

    pub fn from_io(error: &std::io::Error, path: Option<&Path>) -> Error {
        match error.raw_os_error() {
            Some(errno) => Error::from_errno(errno, path),
            None => Error::Os { errno: 0, message: error.to_string(), destination: None, filename: path.map(filename) },
        }
    }

    pub fn two_paths(e: &std::io::Error, from: &Path, to: &Path) -> Self {
        let mut error = Self::from_io(e, Some(from));
        if let Self::Os { destination, .. } = &mut error { *destination = Some(filename(to)); }
        error
    }

    /// True for control, capacity, or unavailability errors.
    pub fn is_control(&self) -> bool {
        matches!(self, Error::Control(_) | Error::Capacity(_) | Error::Unavailable(_))
    }

    pub fn is_unavailable(&self) -> bool {
        matches!(self, Error::Unavailable(_))
    }

    /// True for OS/I/O errors.
    pub fn is_os(&self) -> bool {
        matches!(self, Error::Os { .. })
    }

    pub fn errno(&self) -> Option<i32> {
        match self {
            Error::Os { errno, .. } => Some(*errno),
            _ => None,
        }
    }

    /// True when the error represents `ENOENT` (not found).
    pub fn is_not_found(&self) -> bool {
        self.errno() == Some(libc::ENOENT)
    }
}

pub fn strerror(errno: i32) -> String {
    let text = std::io::Error::from_raw_os_error(errno).to_string();
    // Messages carry strerror's text alone, without Rust's " (os error N)".
    match text.rfind(" (os error ") {
        Some(at) => text[..at].to_string(),
        None => text,
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Control(m) | Error::Capacity(m) | Error::Unavailable(m) | Error::Exit(m)
            | Error::Timeout { message: m, .. } | Error::Invalid(m) | Error::Argument(m) | Error::Fault(_, m) => f.write_str(m),
            Error::Os { errno, message, filename: Some(name), destination } => {
                write!(f, "[Errno {errno}] {message}: {}", filename_repr(name))?;
                if let Some(to) = destination { write!(f, " -> {}", filename_repr(to))?; }
                Ok(())
            }
            Error::Os { errno, message, filename: None, .. } => write!(f, "[Errno {errno}] {message}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::from_io(&error, None)
    }
}

/// Run `cleanup` after `body`; a cleanup error takes precedence over the body's result.
pub fn finally<T>(body: Result<T>, cleanup: Result<()>) -> Result<T> {
    cleanup?;
    body
}
