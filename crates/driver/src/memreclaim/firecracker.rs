//! The Firecracker API: HTTP/1.1 over the VMM's unix socket.
//!
//! A malformed answer is an error named after its framing fault (BadHttpStatus,
//! TruncatedBody, LineTooLong ...), not an IoError: a pass does not take it for an
//! unreachable VMM.

use std::io::{Read, Write};
use crate::memreclaim::deps::VmmSocket;
use std::path::Path;
use std::time::{Duration, Instant};
use std::os::fd::AsRawFd;

use crate::memreclaim::deps::Vmm;
use crate::memreclaim::errors::{Error, Result};
use serde_json::Value;

/// Control gate a managed fleet's effect passes through.
pub type Admission<'a> = &'a dyn Fn(&mut dyn FnMut() -> Result<()>) -> Result<()>;

/// The balloon device's two HTTP requests.
#[derive(Clone, Copy)]
pub(crate) enum BalloonRequest {
    Statistics,
    Set(i64),
}

impl BalloonRequest {
    fn endpoint(self) -> (&'static str, &'static str) {
        match self {
            Self::Statistics => ("GET", "/balloon/statistics"),
            Self::Set(_) => ("PATCH", "/balloon"),
        }
    }

    fn wire(self) -> (String, String) {
        let (method, path) = self.endpoint();
        let mut head = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nAccept-Encoding: identity\r\n");
        let body = if let Self::Set(mib) = self {
            let body = format!("{{\"amount_mib\":{mib}}}");
            head.push_str(&format!("Content-Length: {}\r\n", body.len()));
            body
        } else { String::new() };
        head.push_str("Content-Type: application/json\r\nAccept: application/json\r\n\r\n");
        (head, body)
    }
}

fn io(error: std::io::Error) -> Error {
    Error::io(&error, None)
}

fn socket_call<T>(
    stream: &mut VmmSocket, events: libc::c_short, deadline: Option<Instant>,
    mut call: impl FnMut(&mut VmmSocket) -> std::io::Result<T>,
) -> Result<T> {
    let timed_out = || Error::os_text("Timeout", "timed out");
    loop {
        if let Some(deadline) = deadline {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() { return Err(timed_out()); }
            let millis = left.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128) as i32;
            let mut fd = libc::pollfd { fd: stream.as_raw_fd(), events, revents: 0 };
            let ready = unsafe { libc::poll(&mut fd, 1, millis) };
            if ready == 0 { continue; }
            if ready < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted { continue; }
                return Err(io(error));
            }
        }
        loop { match call(stream) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) if deadline.is_some() && e.kind() == std::io::ErrorKind::WouldBlock => break,
            result => return result.map_err(io),
        }}
    }
}

fn sendall(stream: &mut VmmSocket, mut data: &[u8], timeout: Option<Duration>) -> Result<()> {
    let deadline = timeout.map(|t| Instant::now() + t);
    while !data.is_empty() {
        let n = socket_call(stream, libc::POLLOUT, deadline, |s| s.write(data))?;
        data = &data[n..];
    }
    Ok(())
}

struct Reader<'a> {
    stream: &'a mut VmmSocket,
    buffer: Vec<u8>,
    at: usize,
    eof: bool,
    timeout: Option<Duration>,
}

impl Reader<'_> {
    fn fill(&mut self) -> Result<bool> {
        if self.eof {
            return Ok(false);
        }
        let mut chunk = [0u8; 8192];
        let deadline = self.timeout.map(|t| Instant::now() + t);
        let n = match socket_call(self.stream, libc::POLLIN, deadline, |s| s.read(&mut chunk)) {
            Err(e) if e.errno == Some(libc::EAGAIN) => 0,
            result => result?,
        };
        if n == 0 {
            self.eof = true;
            return Ok(false);
        }
        self.buffer.extend_from_slice(&chunk[..n]);
        Ok(true)
    }

    fn line(&mut self, what: &str) -> Result<Option<Vec<u8>>> {
        loop {
            let bytes = &self.buffer[self.at..];
            let end = bytes.iter().position(|b| *b == b'\n').map(|i| i + 1);
            let n = end.unwrap_or(bytes.len());
            if n > 65536 {
                return Err(Error::other("LineTooLong", format!("got more than 65536 bytes when reading {what}")));
            }
            if end.is_some() || self.eof {
                let line = bytes[..n].to_vec();
                self.at += n;
                return Ok((n != 0).then_some(line));
            }
            self.fill()?;
        }
    }

    fn exactly(&mut self, n: usize) -> Result<Vec<u8>> {
        while self.buffer.len() - self.at < n {
            if !self.fill()? {
                let got = self.buffer.len() - self.at;
                return Err(Error::other(
                    "TruncatedBody",
                    format!("truncated response body: read {got} of {n} bytes"),
                ));
            }
        }
        let data = self.buffer[self.at..self.at + n].to_vec();
        self.at += n;
        Ok(data)
    }

    fn content(&mut self, length: Option<&str>) -> Result<Vec<u8>> {
        let Some(text) = length.map(str::trim) else { return self.rest() };
        let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
        if !unsigned.starts_with(|c: char| c.is_ascii_digit())
            || !unsigned.bytes().all(|c| c.is_ascii_digit() || c == b'_') {
            return self.rest();
        }
        let digits = unsigned.replace('_', "");
        if text.starts_with('-') && digits.bytes().any(|c| c != b'0') { return self.rest(); }
        if let Ok(length) = digits.parse::<usize>() { return self.exactly(length); }

        // An unrepresentable length can only end short. Report the declared length.
        let got = self.rest()?.len();
        let expected = digits.trim_start_matches('0');
        Err(Error::other("TruncatedBody", format!("truncated response body: read {got} of {expected} bytes")))
    }

    fn rest(&mut self) -> Result<Vec<u8>> {
        while self.fill()? {}
        let data = self.buffer[self.at..].to_vec();
        self.at = self.buffer.len();
        Ok(data)
    }
}

enum Chunk {
    Bytes(usize),
    Rest,
    Oversized,
}

// A chunk size may carry a sign, a 0x prefix and _ separators.
fn chunk_size(text: &str, received: usize) -> Result<Chunk> {
    let negative = text.starts_with('-');
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    let digits = if let Some(tail) = digits.strip_prefix("0x").or_else(|| digits.strip_prefix("0X")) {
        tail.strip_prefix('_').unwrap_or(tail)
    } else { digits };
    if digits.split('_').any(|part| part.is_empty() || !part.bytes().all(|b| b.is_ascii_hexdigit())) {
        return Err(Error::other("TruncatedBody", format!("truncated response body: read {received} bytes")));
    }
    let magnitude = usize::from_str_radix(&digits.replace('_', ""), 16).ok();
    match (negative, magnitude) {
        (_, Some(0)) => Ok(Chunk::Bytes(0)),
        (false, Some(n)) => Ok(Chunk::Bytes(n)),
        (false, None) => Ok(Chunk::Oversized),
        (true, Some(1)) => Ok(Chunk::Rest),
        (true, Some(n)) if n <= isize::MIN.unsigned_abs() => Err(Error::value("read length must be non-negative or -1")),
        _ => Err(Error::other("Overflow", "cannot fit 'int' into an index-sized integer")),
    }
}

/// Read one response: ``(status, body)``.
fn response(stream: &mut VmmSocket, method: &str, timeout: Option<Duration>) -> Result<(i64, Vec<u8>)> {
    let mut reader = Reader { stream, buffer: Vec::new(), at: 0, eof: false, timeout };
    loop {
        let Some(status_line) = reader.line("status line")? else {
            return Err(Error::os_text("ConnectionClosed", "Remote end closed connection without response"));
        };
        let text = status_line.iter().copied().map(char::from).collect::<String>();
        let bad = || Error::other("BadHttpStatus", text.clone());
        let mut parts = text.split_whitespace();
        let version = parts.next().unwrap_or("");
        if !version.starts_with("HTTP/") {
            return Err(bad());
        }
        let status: i64 = parts.next().and_then(|code| code.parse::<i64>().ok()).ok_or_else(bad)?;
        if !(100..=999).contains(&status) {
            return Err(bad());
        }
        if status != 100 && version != "HTTP/0.9" && !version.starts_with("HTTP/1.") {
            return Err(Error::other("UnknownProtocol", version));
        }
        let mut headers: Vec<(String, String)> = Vec::new();
        let mut parsing = true;
        let mut count = 0;
        loop {
            let header = reader.line("header line")?.unwrap_or_default();
            count += 1;
            if count > 100 { return Err(Error::other("HttpProtocol", "got more than 100 headers")); }
            if header.is_empty() || header == b"\r\n" || header == b"\n" { break; }
            if !parsing { continue; }
            // The header block is delimited by LF; a bare CR inside it
            // also ends a logical header.
            let line: String = header.into_iter().map(char::from).collect();
            for line in line.trim_end_matches(['\r','\n']).split('\r') {
                if line.starts_with([' ', '\t']) {
                    if let Some((_, value)) = headers.last_mut() { value.push('\n'); value.push_str(line); }
                } else if let Some((name, value)) = line.split_once(':')
                    .filter(|(name,_)| name.bytes().all(|b| (33..=126).contains(&b))) {
                    if !name.is_empty() { headers.push((name.to_ascii_lowercase(),value.to_string())); }
                } else if !line.starts_with("From ") {
                    parsing = false;
                    break;
                }
            }
        }
        let get = |key| headers.iter().find(|(name,_)| name == key)
            .map(|(_,v)| v.trim_start_matches([' ', '\t', '\r', '\n']));
        let chunked = get("transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked"));
        if status == 100 {
            continue; // skip "100 Continue"
        }
        if method == "HEAD" || !chunked && (status == 204 || status == 304 || (100..200).contains(&status)) {
            return Ok((status, Vec::new()));
        }
        if chunked {
            let mut body = Vec::new();
            loop {
                let size_line = reader.line("chunk size")?.unwrap_or_default();
                let size_text = String::from_utf8_lossy(&size_line);
                let size_text = size_text.split(';').next().unwrap_or("").trim_matches(|c: char| matches!(c, ' ' | '\t'..='\r')).to_string();
                let size = chunk_size(&size_text, body.len())?;
                if matches!(size, Chunk::Bytes(0)) {
                    while let Some(trailer) = reader.line("trailer line")? {
                        if trailer == b"\r\n" || trailer == b"\n" {
                            break;
                        }
                    }
                    return Ok((status, body));
                }
                let incomplete = |e: Error, n| if e.class == "TruncatedBody" {
                    Error::other("TruncatedBody", format!("truncated response body: read {n} bytes"))
                } else { e };
                match size {
                    Chunk::Bytes(n) => body.extend(reader.exactly(n).map_err(|e| incomplete(e, body.len()))?),
                    Chunk::Rest => body.extend(reader.rest()?),
                    Chunk::Oversized => {
                        reader.rest()?;
                        return Err(Error::other("TruncatedBody", format!("truncated response body: read {} bytes", body.len())));
                    }
                }
                reader.exactly(2).map_err(|e| incomplete(e, body.len()))?;
            }
        }
        return Ok((status, reader.content(get("content-length"))?));
    }
}

/// Read the response directly into its consumer's document type.
pub(crate) fn firecracker<T: serde::de::DeserializeOwned>(
    vmm: &dyn Vmm, sock: &Path, request: BalloonRequest, admission: Option<Admission>,
) -> Result<T> {
    let (method, path) = request.endpoint();
    let reclaim = &multiplet_config::get().reclaim;
    let timeout = match request {
        BalloonRequest::Statistics => reclaim.balloon_stats_timeout_s,
        BalloonRequest::Set(_) => reclaim.balloon_patch_timeout_s,
    };
    let connect = || -> Result<VmmSocket> {
        let stream = vmm.connect(sock, timeout)?;
        socket2::SockRef::from(&stream).set_nonblocking(true).map_err(io)?;
        Ok(stream)
    };
    let mut stream = if admission.is_some() { Some(connect()?) } else { None };
    let duration = || -> Result<Option<Duration>> {
        if timeout == 0. { return Ok(None); }
        if timeout.is_nan() { return Err(Error::value("Invalid value NaN (not a number)")); }
        if timeout * 1e9 >= -(i64::MIN as f64) || timeout * 1e9 < i64::MIN as f64 {
            return Err(Error::other("Overflow", "timestamp out of range for platform time_t"));
        }
        if timeout < 0.0 { return Err(Error::value("Timeout value out of range")); }
        Ok(Some(Duration::from_nanos((timeout * 1e9).ceil() as u64)))
    };
    let answer = (|| {
        let mut send = || {
            let (head, body) = request.wire();
            if stream.is_none() { stream = Some(connect()?); }
            let socket = stream.as_mut().ok_or_else(|| Error::other("ResponseNotReady", "Idle"))?;
            let timeout = if admission.is_some() { None } else { duration()? };
            sendall(socket, head.as_bytes(), timeout)?;
            sendall(socket, body.as_bytes(), timeout)
        };
        match admission {
            Some(gate) => gate(&mut send)?,
            None => send()?,
        }
        let socket = stream.as_mut().ok_or_else(|| Error::other("ResponseNotReady", "Idle"))?;
        response(socket, method, duration()?)
    })();
    if let Some(socket) = stream { socket.close()?; }
    let (status, data) = answer?;
    if status >= 300 {
        let shown = &data[..data.len().min(300)];
        return Err(Error::control(format!("firecracker {method} {path}: {status} {}", String::from_utf8_lossy(shown)))
            .with_status(status));
    }
    let text = if data.is_empty() { "null" } else {
        crate::memreclaim::errors::decode_utf8(data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&data))?
    };
    serde_json::from_str(text).map_err(|e| Error::class("InvalidJson", crate::memreclaim::errors::ErrorKind::Value, e.to_string()))
}

pub fn balloon_stats(vmm: &dyn Vmm, sock: &Path) -> Result<Value> {
    firecracker(vmm, sock, BalloonRequest::Statistics, None)
}

/// Under heavy host load (load average 270-670 on one node) the VMM's API thread
/// answered a PATCH in more than 2 s, so reclaim failed exactly when needed. A
/// failed call sets no pending state, so the next pass retries it.
pub fn set_balloon(vmm: &dyn Vmm, sock: &Path, mib: i64, admission: Option<Admission>) -> Result<()> {
    firecracker::<Value>(vmm, sock, BalloonRequest::Set(mib), admission).map(drop)
}
