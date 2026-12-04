//! Requests to presigned object-store URLs a control plane hands this node: resumable
//! downloads, multipart part uploads and ranged reads, over the shared HTTP client
//! (kernel::fetch). A failure the store answered or a transport failure is an
//! ``Unavailable`` error with cause ``object_store`` (``is_store_error``).
use kernel::{Error, Result};
use kernel::fetch;
use std::{
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
    sync::Mutex,
    time::Duration,
};
/// The smallest multipart part an S3-compatible store accepts (all but the last).
pub const MIN_PART: i64 = 5 * 1024 * 1024;
pub const TIMEOUT_S: f64 = 60.0;
const CHUNK: usize = 1 << 20;

/// One answer: status, headers and a streamed body.
pub struct Reply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Box<dyn Read + Send>,
}
impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().rev().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}
/// One request to the store; an answer of any status is a ``Reply``.
pub fn send(method: &str, url: &str, headers: &[(String, String)], data: Option<Vec<u8>>, timeout: f64)
    -> Result<Reply> {
    let request = fetch::Request {
        url: url.into(),
        method: method.into(),
        headers: headers.iter().cloned().collect(),
        data,
        deadline: None,
    };
    let timeout = Duration::try_from_secs_f64(timeout).map_err(|e| Error::invalid(e.to_string()))?;
    let response = match fetch::urlopen(&request, timeout, None) {
        Ok(r) => r,
        Err(fetch::FetchError { response: Some(r), .. }) => r,
        Err(e) => return Err(refused(format!("{}: {}", e.kind.class(), e.message))),
    };
    Ok(Reply { status: response.status, headers: response.headers.clone(), body: Box::new(response) })
}

/// The object store refused a request or could not be reached.
pub fn refused(message: impl Into<String>) -> Error {
    Error::unavailable(message).with_cause(STORE)
}
const STORE: &str = "object_store";
/// The store answered 403 or 404: the URL is no good, asking again will not help.
const URL_REFUSED: &str = "url_refused";
/// The failure is the object store's (``refused``), not this node's.
pub fn is_store_error(e: &Error) -> bool {
    matches!(e.cause.as_deref(), Some(STORE | URL_REFUSED))
}
/// The store refused the URL itself (HTTP 403 or 404).
pub fn url_refused(e: &Error) -> bool {
    e.cause.as_deref() == Some(URL_REFUSED)
}
fn io(label: &str, e: std::io::Error) -> Error {
    refused(format!("{label}: {e}"))
}
/// The store's answer to a failed request: its status and the error ``<Code>`` it names.
fn http_error(label: &str, r: Reply) -> Error {
    let mut bytes = Vec::new();
    let _ = r.body.take(4096).read_to_end(&mut bytes);
    let text = String::from_utf8_lossy(&bytes);
    let code = text.split("<Code>").nth(1).and_then(|s| s.split_once("</Code>")).map_or("", |(c, _)| c);
    let e = refused(format!("{label}: HTTP {} {code}", r.status).trim_end());
    if matches!(r.status, 403 | 404) { e.with_cause(URL_REFUSED) } else { e }
}


/// Sleeps so bytes pass at ``rate`` per second (a quarter second of burst carries over).
pub struct Pacer {
    rate: f64,
    next: Mutex<Option<f64>>,
}
impl Pacer {
    pub fn new(rate: f64) -> Result<Self> {
        if !(rate > 0.) {
            return Err(Error::invalid("the rate must be positive"));
        }
        Ok(Self { rate, next: Mutex::new(None) })
    }
    pub fn pace(&self, n: usize, now: f64) -> f64 {
        let mut next = self.next.lock().unwrap();
        let at = next.unwrap_or(now).max(now - 0.25) + n as f64 / self.rate;
        *next = Some(at);
        at - now
    }
}

pub type Update<'a> = Option<&'a mut dyn FnMut(&[u8]) -> Result<()>>;
/// PUT ``length`` bytes of ``path`` from ``offset`` to a presigned URL; the ETag the store
/// answered. ``digest`` sees every byte sent; ``pace(n)`` runs before each chunk of ``n``.
#[allow(clippy::too_many_arguments)]
pub fn put_part(
    url: &str,
    path: &Path,
    offset: i64,
    length: i64,
    timeout: f64,
    mut digest: Update<'_>,
    mut pace: Option<&mut dyn FnMut(usize) -> Result<()>>,
) -> Result<String> {
    let label = "part upload";
    let offset = u64::try_from(offset).map_err(|_| Error::invalid("negative part offset"))?;
    let length = usize::try_from(length).map_err(|_| Error::invalid("negative part length"))?;
    let mut f = std::fs::File::open(path).map_err(|e| Error::os(&e, Some(path)))?;
    f.seek(SeekFrom::Start(offset)).map_err(|e| Error::os(&e, Some(path)))?;
    let mut data = Vec::with_capacity(length);
    f.take(length as u64).read_to_end(&mut data).map_err(|e| Error::os(&e, Some(path)))?;
    if data.len() < length {
        return Err(refused("the file is shorter than the part"));
    }
    for chunk in data.chunks(CHUNK) {
        if let Some(p) = pace.as_mut() {
            p(chunk.len())?;
        }
        if let Some(d) = digest.as_mut() {
            d(chunk)?;
        }
    }
    let headers = [("Content-Type".to_string(), "application/octet-stream".to_string())];
    let mut r = send("PUT", url, &headers, Some(data), timeout)?;
    if r.status != 200 {
        return Err(http_error(label, r));
    }
    let _ = (&mut r.body).take(4096).read_to_end(&mut Vec::new());
    r.header("etag")
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| refused(format!("{label}: no ETag in the answer")))
}

/// A presigned GET into ``path``, resuming from the bytes it already holds; the bytes it
/// holds after. ``digest`` sees every byte of the file, old and new.
pub fn download(
    url: &str,
    path: &Path,
    size: Option<i64>,
    timeout: f64,
    mut digest: Update<'_>,
) -> Result<i64> {
    let label = "download";
    let mut have = match std::fs::metadata(path) {
        Ok(m) => m.len() as i64,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
        Err(e) => return Err(Error::os(&e, Some(path))),
    };
    if let Some(d) = digest.as_mut().filter(|_| have > 0) {
        let mut f = std::fs::File::open(path).map_err(|e| Error::os(&e, Some(path)))?;
        let mut buffer = vec![0; CHUNK];
        loop {
            match f.read(&mut buffer).map_err(|e| Error::os(&e, Some(path)))? {
                0 => break,
                n => d(&buffer[..n])?,
            }
        }
    }
    if size == Some(have) {
        return Ok(have);
    }
    if size.is_some_and(|s| have > s) {
        return Err(refused("the partial file is longer than the object"));
    }
    let headers: Vec<(String, String)> =
        if have != 0 { vec![("Range".into(), format!("bytes={have}-"))] } else { vec![] };
    let mut r = send("GET", url, &headers, None, timeout)?;
    if r.status == 416 && size.is_none() {
        return Ok(have);
    }
    if !matches!(r.status, 200 | 206) {
        return Err(http_error(label, r));
    }
    let restart = r.status == 200 && have != 0;
    if restart {
        if digest.is_some() {
            return Err(refused("the store ignored Range; restart the download"));
        }
        have = 0;
    }
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(restart)
        .append(!restart)
        .open(path)
        .map_err(|e| Error::os(&e, Some(path)))?;
    let mut buffer = vec![0; CHUNK];
    loop {
        let n = r.body.read(&mut buffer).map_err(|e| io(label, e))?;
        if n == 0 {
            break;
        }
        f.write_all(&buffer[..n]).map_err(|e| Error::os(&e, Some(path)))?;
        if let Some(d) = digest.as_mut() {
            d(&buffer[..n])?;
        }
        have += n as i64;
    }
    f.sync_all().map_err(|e| Error::os(&e, Some(path)))?;
    if let Some(s) = size.filter(|s| *s != have) {
        return Err(refused(format!("download ended at {have} of {s} bytes")));
    }
    Ok(have)
}

