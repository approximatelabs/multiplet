use serde::{Deserialize, Serialize};
use std::fmt;

/// Error codes in the node API's JSON envelope.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Code {
    BadRequest,
    NotFound,
    Conflict,
    Capacity,
    NotResumable,
    Unsupported,
    ModelUnavailable,
    Unavailable,
    ProviderFailure,
    Internal,
    InternalAddress,
    BulkTransferRequired,
    RateLimited,
    Withdrawn,
    OutcomeUnknown,
    Applying,
    Dataset,
    Archived,
    InvalidMedia,
    VerificationPending,
    #[serde(untagged)]
    Outbox(String),
}

impl Code {
    /// The default HTTP status. Transport can use a more specific status for
    /// a bad request, such as 405 for a wrong method or 415 for content type.
    pub const fn status(&self) -> u16 {
        match self {
            Self::BadRequest | Self::Outbox(_) => 400,
            Self::NotFound => 404,
            Self::Conflict
            | Self::NotResumable
            | Self::Applying
            | Self::Withdrawn
            | Self::Dataset
            | Self::Archived
            | Self::VerificationPending => 409,
            Self::BulkTransferRequired => 413,
            Self::Unsupported | Self::InvalidMedia | Self::ModelUnavailable => 422,
            Self::RateLimited => 429,
            Self::ProviderFailure | Self::Internal | Self::InternalAddress => 500,
            Self::Capacity | Self::Unavailable | Self::OutcomeUnknown => 503,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    pub kind: &'static str,
    pub message: String,
    pub context: Option<Box<Error>>,
    pub suppress_context: bool,
}
impl Error {
    pub fn new(kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            context: None,
            suppress_context: false,
        }
    }
    pub fn is_validation(&self) -> bool {
        self.kind == "SpecError"
    }

    pub fn from_io(e: std::io::Error) -> Self {
        if let Some(inner) = e.get_ref().and_then(|src| src.downcast_ref::<Error>()) {
            return inner.clone();
        }
        let Some(n) = e.raw_os_error() else {
            return Self::new(
                if e.kind() == std::io::ErrorKind::TimedOut {
                    "Timeout"
                } else {
                    "IoError"
                },
                e.to_string(),
            );
        };
        let kind = match n {
            libc::EACCES | libc::EPERM => "PermissionDenied",
            libc::ENOENT => "NotFound",
            libc::ENOTDIR => "NotDirectory",
            libc::EISDIR => "IsDirectory",
            libc::EEXIST => "AlreadyExists",
            libc::EAGAIN | libc::EALREADY | libc::EINPROGRESS => "WouldBlock",
            libc::ECHILD => "NoChildProcess",
            libc::EPIPE | libc::ESHUTDOWN => "BrokenPipe",
            libc::ECONNABORTED => "ConnectionAborted",
            libc::ECONNREFUSED => "ConnectionRefused",
            libc::ECONNRESET => "ConnectionReset",
            libc::EINTR => "Interrupted",
            libc::ESRCH => "NoSuchProcess",
            libc::ETIMEDOUT => "Timeout",
            _ => "IoError",
        };
        let text = e.to_string();
        let reason = text
            .strip_suffix(&format!(" (os error {n})"))
            .unwrap_or(&text);
        Self::new(kind, format!("[Errno {n}] {reason}"))
    }
    pub fn during(mut self, previous: Error, suppress: bool) -> Self {
        self.context = Some(Box::new(previous));
        self.suppress_context = suppress;
        self
    }
    pub fn matches_category(&self, category: &str) -> bool {
        matches_category(self.kind, category)
    }
}
/// Error category matching across crate boundaries.
pub fn matches_category(kind: &str, category: &str) -> bool {
    if kind == category || category == "Recoverable" {
        return true;
    }
    let parents: &[&str] = match kind {
        "InvalidUtf8" => &["EncodingError", "InvalidValue"],
        "EncodingError" | "SparseError" | "InvalidJson" | "Error" => &["InvalidValue"],
        "WouldBlock"
        | "NoChildProcess"
        | "ConnectionAborted"
        | "Interrupted"
        | "NoSuchProcess"
        | "PermissionDenied"
        | "IsDirectory"
        | "NotDirectory"
        | "NotFound"
        | "AlreadyExists"
        | "Timeout"
        | "UrlError" => &["IoError"],
        "HttpError" => &["UrlError", "IoError"],
        "ConnectionClosed" => &[
            "ConnectionReset",
            "ConnectionError",
            "IoError",
            "BadHttpStatus",
            "HttpProtocol",
        ],
        "BadHttpStatus" | "IncompleteRead" => &["HttpProtocol"],
        "ConnectionReset" | "BrokenPipe" | "ConnectionRefused" => {
            &["ConnectionError", "IoError"]
        }
        _ => &[],
    };
    parents.contains(&category)
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        if self.suppress_context {
            None
        } else {
            self.context.as_deref().map(|e| e as _)
        }
    }
}
pub type Result<T> = std::result::Result<T, Error>;
pub fn spec(message: impl Into<String>) -> Error {
    Error::new("SpecError", message)
}

/// A name quoted for a message: `'name'` (or `"it's"`).
pub(crate) fn quoted(text: &str) -> String {
    if text.contains('\'') && !text.contains('"') {
        format!("\"{}\"", text.replace('\\', "\\\\"))
    } else {
        format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"))
    }
}

/// A path or name as dataset messages have always shown it: single-quoted, with Rust's
/// `escape_debug` escapes (`'it\'s'`, `'a\nb'`).
pub(crate) fn repr(text: &str) -> String {
    format!("'{}'", text.escape_debug())
}

/// Names as a bracketed list of quoted names for a message: `['a', 'b']`.
pub(crate) fn quoted_list<S: AsRef<str>>(names: impl IntoIterator<Item = S>) -> String {
    let names: Vec<_> = names.into_iter().map(|n| quoted(n.as_ref())).collect();
    format!("[{}]", names.join(", "))
}
