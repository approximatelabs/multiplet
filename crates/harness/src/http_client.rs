use crate::errors::{Error, Kind, Result};
use kernel::fetch::{self, ErrorKind, Request};
use std::time::Duration;

/// A failed exchange: running out of time is a timeout, an unreachable server an I/O error.
fn failed(error: fetch::FetchError) -> Error {
    let server_error = error.response.as_ref().is_some_and(|response| (500..600).contains(&response.status));
    let error = Error::new(match error.kind { ErrorKind::TimedOut => Kind::Timeout, ErrorKind::Connection => Kind::Io, _ => Kind::Other }, error.message);
    if server_error { error.with_cause("http_server_error") } else { error }
}

fn unread(error: std::io::Error) -> Error {
    Error::new(if error.kind() == std::io::ErrorKind::TimedOut { Kind::Timeout } else { Kind::Io }, error.to_string())
}

/// `GET url`, the whole exchange (connect, headers and body) within `timeout`; running out
/// of it is a `Kind::Timeout` error.
pub fn http_get(url: &str, authorization: Option<&str>, timeout: f64) -> Result<Vec<u8>> {
    let mut request = Request::get(url);
    if let Some(authorization) = authorization {
        request.headers.insert("Authorization".into(), authorization.into());
    }
    let timeout = Duration::try_from_secs_f64(timeout).map_err(|error| Error::invalid(error.to_string()))?;
    request.deadline = Some(timeout);
    let mut response = fetch::urlopen(&request, timeout, None).map_err(failed)?;
    response.read_bytes(None).map_err(unread)
}

/// `POST url` with a JSON `body`, the whole exchange within `timeout` (a `Kind::Timeout` error
/// when it runs out). An answer that is not 2xx is an error naming its status.
pub fn http_post_json(url: &str, authorization: Option<&str>, body: &[u8], timeout: f64) -> Result<Vec<u8>> {
    let mut request = Request::get(url);
    request.method = "POST".into();
    request.headers.insert("Content-Type".into(), "application/json".into());
    if let Some(authorization) = authorization {
        request.headers.insert("Authorization".into(), authorization.into());
    }
    request.data = Some(body.to_vec());
    let timeout = Duration::try_from_secs_f64(timeout).map_err(|error| Error::invalid(error.to_string()))?;
    request.deadline = Some(timeout);
    let mut response = fetch::urlopen(&request, timeout, None).map_err(failed)?;
    response.read_bytes(None).map_err(unread)
}
