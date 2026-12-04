pub use multiplet_spec::json;
pub use serde_json::{json, Value};
pub mod archive_pull;
mod archive_local;
mod arguments;
pub mod client;
pub mod commands;
pub mod config;
pub mod dataset;
pub mod fleetfile;
pub mod restore;
pub mod terminal;
pub mod text;
pub mod transfer;
mod view_local;

pub type Result<T> = std::result::Result<T, Error>;
#[derive(Clone, Debug)]
pub struct Error {
    pub class: String,
    pub message: String,
    pub code: i32,
}
impl Error {
    pub fn new(class: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            class: class.into(),
            message: message.into(),
            code: 1,
        }
    }
    pub fn client(message: impl Into<String>, code: i32) -> Self {
        Self {
            class: "ClientError".into(),
            message: message.into(),
            code,
        }
    }
    pub fn io(e: std::io::Error, path: &std::path::Path) -> Self {
        multiplet_spec::inputs::file_error(e, path).into()
    }
    pub fn is_io(&self) -> bool {
        matches!(
            self.class.as_str(),
            "IoError"
                | "NotFound"
                | "PermissionDenied"
                | "IsDirectory"
                | "NotDirectory"
                | "AlreadyExists"
        )
    }
    pub fn final_line(&self) -> String {
        format!(
            "{}{}{}",
            self.class,
            if self.message.is_empty() { "" } else { ": " },
            self.message
        )
    }
}
impl From<multiplet_spec::Error> for Error {
    fn from(e: multiplet_spec::Error) -> Self {
        Self::new(e.kind, e.message)
    }
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for Error {}
impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        if let Some(cause) = e.get_ref() {
            if let Some(error) = cause.downcast_ref::<Error>() {
                return error.clone();
            }
            if let Some(error) = cause.downcast_ref::<multiplet_spec::Error>() {
                return error.clone().into();
            }
        }
        use std::io::ErrorKind::*;
        let class = match e.kind() {
            BrokenPipe => "BrokenPipe",
            ConnectionReset => "ConnectionReset",
            ConnectionAborted => "ConnectionAborted",
            ConnectionRefused => "ConnectionRefused",
            UnexpectedEof => "IncompleteRead",
            TimedOut | WouldBlock => return Error::new("Timeout", "timed out"),
            _ => "IoError",
        };
        let msg = e.to_string();
        let message = match e.raw_os_error() {
            Some(n) => format!(
                "[Errno {n}] {}",
                msg.split(" (os error ").next().unwrap_or(&msg)
            ),
            None => msg,
        };
        Self::new(class, message)
    }
}
/// CLI requests and sidecars use spaced separators and finite binary64 decimals.
pub fn dump(value: &(impl serde::Serialize + ?Sized)) -> Result<String> {
    use std::io::{self, Write};
    struct WireFormat;
    impl serde_json::ser::Formatter for WireFormat {
        fn begin_array_value<W: Write + ?Sized>(&mut self, out: &mut W, first: bool) -> io::Result<()> {
            if first { Ok(()) } else { out.write_all(b", ") }
        }
        fn begin_object_key<W: Write + ?Sized>(&mut self, out: &mut W, first: bool) -> io::Result<()> {
            self.begin_array_value(out, first)
        }
        fn begin_object_value<W: Write + ?Sized>(&mut self, out: &mut W) -> io::Result<()> {
            out.write_all(b": ")
        }
        fn write_number_str<W: Write + ?Sized>(&mut self, out: &mut W, number: &str) -> io::Result<()> {
            if number.contains(['.', 'e', 'E']) {
                let n = number.parse().ok().and_then(serde_json::Number::from_f64)
                    .ok_or_else(|| io::Error::other("nonfinite number cannot be encoded as JSON"))?;
                write!(out, "{n}")
            } else {
                out.write_all(if number == "-0" { b"0" } else { number.as_bytes() })
            }
        }
    }
    let mut bytes = Vec::new();
    value.serialize(&mut serde_json::Serializer::with_formatter(&mut bytes, WireFormat))
        .map_err(|e| Error::new("InvalidValue", e.to_string()))?;
    Ok(ascii_json(String::from_utf8(bytes).map_err(|e| Error::new("EncodingError", e.to_string()))?))
}
fn ascii_json(text: String) -> String {
    if text.is_ascii() && !text.contains('\u{7f}') { return text; }
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c < '\u{7f}' {
            out.push(c);
        } else {
            for unit in c.encode_utf16(&mut [0; 2]) {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{unit:04x}");
            }
        }
    }
    out
}

/// Run the CLI; returns the exit status.
pub fn run_os(argv: &[std::ffi::OsString]) -> i32 {
    finish(commands::main_os(argv))
}
fn finish(result: Result<i32>) -> i32 {
    match result {
        Ok(status) => status,
        Err(error) if error.class == "ProcessExit" => error.code,
        Err(error) => {
            let _ = terminal::write(true, format!("{}\n", error.final_line()).as_bytes(), true);
            1
        }
    }
}

/// Seconds between polls of an export, an upload or a run version.
pub(crate) const POLL_SECONDS: f64 = 1.;
/// Wait `seconds`; a negative or unrepresentable wait is a ClientError.
pub(crate) fn sleep(seconds: f64) -> Result<()> {
    let delay = std::time::Duration::try_from_secs_f64(seconds)
        .map_err(|e| Error::client(format!("invalid wait duration: {e}"), 1))?;
    std::thread::sleep(delay);
    Ok(())
}
