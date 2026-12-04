//! HTTP/1 request and response framing for the native egress proxy.

use std::io::{self, BufRead, BufReader, Read, Write};

const MAX_HEAD: usize = 64 << 10;
const MAX_HEADERS: usize = 128;
const MAX_CHUNK_LINE: usize = 4096;

pub(crate) type Headers = Vec<(String, Vec<u8>)>;

pub(crate) struct Request {
    pub method: String,
    pub target: String,
    pub headers: Headers,
}

pub(crate) struct Response {
    pub status: u16,
    pub reason: String,
    pub headers: Headers,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Framing {
    Empty,
    Bytes(u64),
    Chunked,
    UntilClose,
}

#[derive(Debug)]
pub(crate) struct Buffered<T>(BufReader<T>);

impl<T: Read> Buffered<T> {
    pub fn new(stream: T) -> Self {
        Self(BufReader::new(stream))
    }

    pub fn stream(&self) -> &T {
        self.0.get_ref()
    }
    pub fn stream_mut(&mut self) -> &mut T {
        self.0.get_mut()
    }
    pub fn has_pending(&self) -> bool {
        !self.0.buffer().is_empty()
    }
}
impl<T: Read> Read for Buffered<T> {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        self.0.read(data)
    }
}
impl<T: Read> BufRead for Buffered<T> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        self.0.fill_buf()
    }
    fn consume(&mut self, amount: usize) {
        self.0.consume(amount);
    }
}
impl<T: Write> Write for Buffered<T> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0.get_mut().write(data)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.get_mut().flush()
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn line(source: &mut impl BufRead, limit: usize, into: &mut Vec<u8>) -> io::Result<()> {
    let before = into.len();
    (source as &mut dyn BufRead)
        .take(limit as u64)
        .read_until(b'\n', into)?;
    if into.len() <= before || !into[before..].ends_with(b"\r\n") {
        return Err(invalid("incomplete or oversized HTTP line"));
    }
    Ok(())
}

fn head(source: &mut impl BufRead) -> io::Result<Option<Vec<u8>>> {
    if source.fill_buf()?.is_empty() {
        return Ok(None);
    }
    let mut data = Vec::new();
    loop {
        let previous = data.len();
        line(source, MAX_HEAD.saturating_sub(previous), &mut data)?;
        if data.len() - previous == 2 {
            return Ok(Some(data));
        }
    }
}

fn fields(headers: &[httparse::Header<'_>]) -> Headers {
    headers
        .iter()
        .map(|field| (field.name.to_ascii_lowercase(), field.value.to_vec()))
        .collect()
}

pub(crate) fn request(source: &mut impl BufRead) -> io::Result<Option<Request>> {
    let Some(data) = head(source)? else {
        return Ok(None);
    };
    let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut request = httparse::Request::new(&mut headers);
    let parsed = request
        .parse(&data)
        .map_err(|err| invalid(&err.to_string()))?;
    if parsed != httparse::Status::Complete(data.len()) {
        return Err(invalid("incomplete HTTP request"));
    }
    Ok(Some(Request {
        method: request
            .method
            .ok_or_else(|| invalid("missing HTTP method"))?
            .into(),
        target: request
            .path
            .ok_or_else(|| invalid("missing HTTP target"))?
            .into(),
        headers: fields(request.headers),
    }))
}

pub(crate) fn response(source: &mut impl BufRead) -> io::Result<Response> {
    let data = head(source)?.ok_or_else(|| invalid("upstream closed before its response"))?;
    let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut response = httparse::Response::new(&mut headers);
    let parsed = response
        .parse(&data)
        .map_err(|err| invalid(&err.to_string()))?;
    if parsed != httparse::Status::Complete(data.len()) {
        return Err(invalid("incomplete HTTP response"));
    }
    Ok(Response {
        status: response
            .code
            .ok_or_else(|| invalid("missing HTTP response status"))?,
        reason: response.reason.unwrap_or("").to_owned(),
        headers: fields(response.headers),
    })
}

pub(crate) fn one<'a>(headers: &'a Headers, key: &str) -> io::Result<Option<&'a [u8]>> {
    let mut values = headers
        .iter()
        .filter(|(name, _)| name == key)
        .map(|(_, value)| value.as_slice());
    let first = values.next();
    if values.next().is_some() {
        return Err(invalid("duplicate HTTP framing or routing header"));
    }
    Ok(first)
}

pub(crate) fn upgrades_websocket(headers: &Headers) -> io::Result<bool> {
    Ok(
        one(headers, "upgrade")?.is_some_and(|v| v.eq_ignore_ascii_case(b"websocket"))
            && tokens(headers, "connection").any(|v| v.eq_ignore_ascii_case("upgrade")),
    )
}

fn tokens<'a>(headers: &'a Headers, name: &'a str) -> impl Iterator<Item = &'a str> {
    headers
        .iter()
        .filter(move |(key, _)| key == name)
        .flat_map(|(_, v)| v.split(|&b| b == b','))
        .filter_map(|v| std::str::from_utf8(v).ok())
        .map(str::trim)
}

pub(crate) fn framing(headers: &Headers, response: bool) -> io::Result<Framing> {
    let transfer = one(headers, "transfer-encoding")?;
    let length = one(headers, "content-length")?;
    match (transfer, length) {
        (Some(_), Some(_)) => Err(invalid(
            "conflicting HTTP transfer encoding and content length",
        )),
        (Some(encoding), None) if encoding.eq_ignore_ascii_case(b"chunked") => Ok(Framing::Chunked),
        (Some(_), None) => Err(invalid("unsupported HTTP transfer encoding")),
        (None, Some(length)) if !length.is_empty() && length.iter().all(u8::is_ascii_digit) => {
            std::str::from_utf8(length)
                .ok()
                .and_then(|length| length.parse().ok())
                .map(Framing::Bytes)
                .ok_or_else(|| invalid("invalid HTTP content length"))
        }
        (None, Some(_)) => Err(invalid("invalid HTTP content length")),
        (None, None) if response => Ok(Framing::UntilClose),
        (None, None) => Ok(Framing::Empty),
    }
}

pub(crate) fn write_head(
    out: &mut impl Write,
    start: &str,
    headers: &Headers,
    framing: Framing,
    authority: Option<&str>,
    preserve_length: bool,
    websocket: bool,
) -> io::Result<()> {
    let nominated: Vec<_> = tokens(headers, "connection").collect();
    write!(out, "{start}\r\n")?;
    for (key, value) in headers {
        if matches!(
            key.as_str(),
            "connection"
                | "proxy-connection"
                | "proxy-authorization"
                | "proxy-authenticate"
                | "transfer-encoding"
                | "te"
                | "upgrade"
                | "keep-alive"
                | "trailer"
                | "expect"
        ) || (key == "host" && authority.is_some())
            || (key == "content-length" && !preserve_length)
            || nominated.iter().any(|name| key.eq_ignore_ascii_case(name))
        {
            continue;
        }
        write!(out, "{key}: ")?;
        out.write_all(value)?;
        out.write_all(b"\r\n")?;
    }
    if let Some(authority) = authority {
        write!(out, "Host: {authority}\r\n")?;
    }
    match framing {
        Framing::Bytes(length) if !preserve_length => write!(out, "Content-Length: {length}\r\n")?,
        Framing::Chunked => out.write_all(b"Transfer-Encoding: chunked\r\n")?,
        _ => (),
    }
    if websocket {
        out.write_all(b"Upgrade: websocket\r\nConnection: upgrade\r\n\r\n")?;
    } else {
        out.write_all(b"Connection: close\r\n\r\n")?;
    }
    out.flush()
}

fn copy_exact(source: &mut impl Read, out: &mut impl Write, amount: u64) -> io::Result<()> {
    let sent = io::copy(&mut source.take(amount), out)?;
    if sent == amount {
        Ok(())
    } else {
        Err(invalid("truncated HTTP body"))
    }
}

/// Keep small declared bodies for the audit log. A chunked or close-delimited
/// body, or a declared body bigger than the capture limit, streams through.
pub(crate) fn transfer(
    source: &mut impl BufRead,
    out: &mut impl Write,
    framing: Framing,
    capture: bool,
) -> io::Result<Option<Vec<u8>>> {
    let mut captured = None;
    match framing {
        Framing::Empty => captured = Some(Vec::new()),
        Framing::Bytes(length) if capture && length <= crate::egress::STREAM_BODY_BYTES as u64 => {
            let mut data = vec![0; length as usize];
            source.read_exact(&mut data)?;
            out.write_all(&data)?;
            captured = Some(data);
        }
        Framing::Bytes(length) => copy_exact(source, out, length)?,
        Framing::UntilClose => {
            io::copy(source, out)?;
        }
        Framing::Chunked => chunks(source, out)?,
    }
    out.flush()?;
    Ok(captured)
}

fn chunks(source: &mut impl BufRead, out: &mut impl Write) -> io::Result<()> {
    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        line(source, MAX_CHUNK_LINE, &mut buffer)?;
        let text = std::str::from_utf8(&buffer[..buffer.len() - 2])
            .map_err(|_| invalid("invalid HTTP chunk"))?;
        let size = text.split(';').next().unwrap_or("");
        if size.is_empty() || !size.bytes().all(|digit| digit.is_ascii_hexdigit()) {
            return Err(invalid("invalid HTTP chunk size"));
        }
        let length =
            u64::from_str_radix(size, 16).map_err(|_| invalid("invalid HTTP chunk size"))?;
        if length == 0 {
            // Consume trailers before ending the forwarded body. Only the
            // initial headers determine forwarding and capture policy.
            let mut left = MAX_HEAD;
            loop {
                buffer.clear();
                line(source, left, &mut buffer)?;
                if buffer == b"\r\n" {
                    break;
                }
                left -= buffer.len();
            }
            out.write_all(b"0\r\n\r\n")?;
            return Ok(());
        }
        write!(out, "{length:x}\r\n")?;
        copy_exact(source, out, length)?;
        let mut end = [0u8; 2];
        source.read_exact(&mut end)?;
        if end != *b"\r\n" {
            return Err(invalid("invalid HTTP chunk terminator"));
        }
        out.write_all(&end)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_message_boundaries_before_forwarding_an_upload() {
        let data = b"POST http://example.test/path HTTP/1.1\r\nHost: example.test\r\nContent-Length: 5\r\nTransfer-Encoding: chunked\r\n\r\n";
        let mut socket = &data[..];
        let request = request(&mut socket).unwrap().unwrap();
        assert!(framing(&request.headers, false).is_err());
    }

    #[test]
    fn passes_a_chunked_response_without_retaining_bodies_or_trailers() {
        let mut input = &b"3\r\nabc\r\n0\r\nEnd: true\r\n\r\n"[..];
        let mut output = Vec::new();
        assert_eq!(
            transfer(&mut input, &mut output, Framing::Chunked, true).unwrap(),
            None
        );
        assert_eq!(output, b"3\r\nabc\r\n0\r\n\r\n");
        assert!(input.is_empty());
    }
}
