//! Network policy, file, and process errors.

use std::fmt;

#[derive(Debug, Clone, PartialEq)]
pub enum Error {
    Control(String),
    Cleanup {
        error: Box<Error>,
        during: Box<Error>,
    },
    StopPreempted,
    Capacity(String),
    CapacityWithCause(String, Box<Error>),
    ControlWithCause(String, Box<Error>),
    /// A system call failed. Display is `[Errno N] strerror: filename`.
    Os {
        errno: i32,
        strerror: String,
        filename: Option<std::path::PathBuf>,
        filename2: Option<std::path::PathBuf>,
    },
    /// A required key was absent. The message is that key.
    Key(String),
    Value(String),
    Type(String),
    Timeout {
        message: String,
        output: Option<Vec<u8>>,
        stderr: Option<Vec<u8>>,
    },
    TimeoutText {
        message: String,
        output: String,
        stderr: String,
    },
    UnicodeDecode(String),
    UnicodeEncode(String),
    Gai(String),
    Index(String),
    Runtime(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn underlying(&self) -> &Self {
        match self {
            Self::Cleanup { error, .. } => error.underlying(),
            other => other,
        }
    }

    pub fn context(&self) -> Option<&Error> {
        match self {
            Self::Cleanup { during, .. }
            | Self::ControlWithCause(_, during)
            | Self::CapacityWithCause(_, during) => Some(during),
            _ => None,
        }
    }

    pub fn suppressed(&self) -> bool {
        matches!(
            self,
            Self::ControlWithCause(..) | Self::CapacityWithCause(..)
        )
    }

    pub fn control(message: impl Into<String>) -> Error {
        Error::Control(message.into())
    }

    /// A failed file operation on `path`.
    pub fn from_io(error: &std::io::Error, path: Option<&std::path::Path>) -> Error {
        if error.kind() == std::io::ErrorKind::InvalidInput
            && path.is_some_and(|p| p.as_os_str().as_encoded_bytes().contains(&0))
        {
            return Self::Value("embedded null byte".into());
        }
        let errno = error.raw_os_error().unwrap_or(0);
        let text = error.to_string();
        // std appends " (os error N)"; keep the strerror alone.
        let strerror = match text.rfind(" (os error ") {
            Some(index) => text[..index].to_string(),
            None => text,
        };
        Error::Os {
            errno,
            strerror,
            filename2: None,
            filename: path.map(std::path::Path::to_path_buf),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StopPreempted => f.write_str("a stop won while waiting for WireGuard handshake allowance"),
            Self::Control(message)
            | Self::ControlWithCause(message, _)
            | Self::Capacity(message)
            | Self::CapacityWithCause(message, _)
            | Self::Value(message)
            | Self::Type(message)
            | Self::Key(message)
            | Self::Index(message)
            | Self::Runtime(message)
            | Self::Gai(message)
            | Self::UnicodeDecode(message)
            | Self::UnicodeEncode(message)
            | Self::Timeout { message, .. }
            | Self::TimeoutText { message, .. } => f.write_str(message),
            Self::Cleanup { error, .. } => error.fmt(f),
            Self::Os {
                errno,
                strerror,
                filename,
                filename2,
            } => {
                if *errno != 0 || filename.is_some() {
                    write!(f, "[Errno {errno}] ")?;
                }
                f.write_str(strerror)?;
                if let Some(from) = filename {
                    write!(f, ": {from:?}")?;
                    if let Some(to) = filename2 {
                        write!(f, " -> {to:?}")?;
                    }
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.context().map(|cause| cause as &dyn std::error::Error)
    }
}

pub(crate) fn validate_os_path(path: &std::path::Path, call: &str, argument: &str) -> Result<()> {
    if path.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(Error::Value(format!(
            "{call}: embedded null character in {argument}"
        )));
    }
    Ok(())
}

pub(crate) fn unlink_missing_ok(path: &std::path::Path) -> Result<()> {
    validate_os_path(path, "unlink", "path")?;
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::from_io(&e, Some(path))),
    }
}

pub fn replace(from: &std::path::Path, to: &std::path::Path) -> Result<()> {
    validate_os_path(from, "replace", "src")?;
    validate_os_path(to, "replace", "dst")?;
    std::fs::rename(from, to).map_err(|e| {
        let mut error = Error::from_io(&e, Some(from));
        if let Error::Os { filename2, .. } = &mut error {
            *filename2 = Some(to.to_owned());
        }
        error
    })
}

/// Preserve a body failure when cleanup also fails.
pub fn finish<T>(body: Result<T>, cleanup: Result<()>) -> Result<T> {
    match (body, cleanup) {
        (Err(context), Err(error)) => Err(Error::Cleanup {
            error: Box::new(error),
            during: Box::new(context),
        }),
        (_, Err(error)) => Err(error),
        (body, Ok(())) => body,
    }
}

// The host code's class-named error (hostbase) of a network error.
mod host {
    use hostbase::errors::{os_class, Error};

    /// The class a network error reports under.
    pub fn network_class(e: &crate::Error) -> &'static str {
        use crate::Error as N;
        match e {
            N::Control(_) | N::ControlWithCause(..) => "ControlError",
            N::Cleanup { error, .. } => network_class(error),
            N::Capacity(_) | N::CapacityWithCause(..) => "Capacity",
            N::Os { errno, .. } => os_class(*errno),
            N::Key(_) => "MissingKey",
            N::Value(_) => "InvalidValue",
            N::StopPreempted => "StopPreempted",
            N::Type(_) => "InvalidType",
            N::Timeout { .. } | N::TimeoutText { .. } => "CommandTimeout",
            N::UnicodeDecode(_) => "InvalidUtf8",
            N::UnicodeEncode(_) => "InvalidUtf8",
            N::Gai(_) => "DnsLookup",
            N::Index(_) => "OutOfBounds",
            N::Runtime(_) => "Runtime",
        }
    }

    impl From<crate::Error> for hostbase::Error {
        fn from(err: crate::Error) -> hostbase::Error {
            use crate::Error as N;
            let text = |bytes: &Option<Vec<u8>>| bytes.as_ref().map(|b| String::from_utf8_lossy(b).into_owned());
            let mut out = match err.underlying() {
                N::Os { errno, strerror, filename, filename2 } if *errno != 0 => {
                    let mut out = Error::os_message(*errno, strerror);
                    out.filename = filename.as_deref().map(|p| p.to_string_lossy().into());
                    out.filename2 = filename2.as_deref().map(|p| p.to_string_lossy().into());
                    out
                }
                N::Timeout { output, stderr, .. } => {
                    let mut out = Error::from_rendered("CommandTimeout", err.to_string());
                    out.attrs.set("output", text(output).into());
                    out.attrs.set("stderr", text(stderr).into());
                    out
                }
                N::TimeoutText { output, stderr, .. } => {
                    let mut out = Error::from_rendered("CommandTimeout", err.to_string());
                    out.attrs.set("output", output.as_str().into());
                    out.attrs.set("stderr", stderr.as_str().into());
                    out
                }
                N::Key(_) => Error::from_rendered("MissingKey", err.to_string()),
                other => Error::new(network_class(other), err.to_string()),
            };
            if let Some(context) = err.context() {
                out.context = Some(Box::new(Error::from(context.clone())));
                if matches!(err, N::ControlWithCause(..) | N::CapacityWithCause(..)) {
                    out.cause = out.context.clone();
                }
            }
            out.suppress_context = err.suppressed();
            out
        }
    }
}
pub use host::network_class;
