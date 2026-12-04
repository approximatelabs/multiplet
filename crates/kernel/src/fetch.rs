//! The one HTTP client (reqwest). Redirects are returned to the caller, and a pinned
//! address bypasses proxies while retaining the original HTTP and TLS hostname.
use indexmap::IndexMap;
use reqwest::{blocking::{Client, Response as HttpResponse}, redirect::Policy, Method, NoProxy, Proxy};
use std::{
    fmt,
    io::{self, Read},
    net::{IpAddr, SocketAddr},
    time::Duration,
};
use url::{Host, Url};

pub struct Request {
    pub url: String,
    pub method: String,
    pub headers: IndexMap<String, String>,
    pub data: Option<Vec<u8>>,
    /// The whole request, body included, must finish within this; None leaves only the
    /// connect timeout.
    pub deadline: Option<Duration>,
}

impl Request {
    pub fn get(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            method: "GET".into(),
            headers: IndexMap::new(),
            data: None,
            deadline: None,
        }
    }
}

pub struct Response {
    pub status: u16,
    pub reason: String,
    pub headers: Vec<(String, String)>,
    body: Option<Box<HttpResponse>>,
}

impl Response {
    pub fn close(&mut self) {
        self.body = None;
    }

    pub fn read_bytes(&mut self, amount: Option<usize>) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        match amount {
            Some(limit) => self.take(limit as u64).read_to_end(&mut bytes)?,
            None => self.read_to_end(&mut bytes)?,
        };
        Ok(bytes)
    }
}

impl Read for Response {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        match &mut self.body {
            Some(body) => body.read(out).map_err(|error| {
                let timeout = error.kind() == io::ErrorKind::TimedOut
                    || error
                        .get_ref()
                        .and_then(|cause| cause.downcast_ref::<reqwest::Error>())
                        .is_some_and(reqwest::Error::is_timeout);
                let kind = if timeout { io::ErrorKind::TimedOut } else { io::ErrorKind::UnexpectedEof };
                io::Error::new(kind, error)
            }),
            None => Ok(0),
        }
    }
}

pub struct FetchError {
    pub kind: ErrorKind,
    pub message: String,
    pub response: Option<Response>,
}

impl FetchError {
    fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            response: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErrorKind {
    InvalidRequest,
    Connection,
    TimedOut,
    HttpStatus,
}

impl ErrorKind {
    pub fn class(self) -> &'static str {
        match self {
            Self::InvalidRequest => "InvalidValue",
            Self::Connection => "UrlError",
            Self::TimedOut => "Timeout",
            Self::HttpStatus => "HttpError",
        }
    }
}

impl fmt::Debug for FetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FetchError").field("kind", &self.kind).field("message", &self.message).finish()
    }
}

impl fmt::Display for FetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for FetchError {}

fn transport_error(error: reqwest::Error) -> FetchError {
    let error = error.without_url();
    let kind = if error.is_timeout() {
        ErrorKind::TimedOut
    } else if error.is_builder() {
        ErrorKind::InvalidRequest
    } else {
        ErrorKind::Connection
    };
    use std::error::Error as _;
    let mut detail = error.to_string();
    let mut source = error.source();
    while let Some(error) = source {
        detail.push_str(": ");
        detail.push_str(&error.to_string());
        source = error.source();
    }
    FetchError::new(kind, detail)
}

/// Parse an absolute HTTP(S) URL without accepting repaired or relative URLs.
pub fn parse_url(text: &str) -> Result<Url, FetchError> {
    let invalid = || FetchError::new(ErrorKind::InvalidRequest, "expected an HTTP or HTTPS URL with a host");
    let text = text.trim_matches(|ch: char| ch.is_ascii_whitespace());
    let (scheme, rest) = text.split_once("://").ok_or_else(invalid)?;
    if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
        || rest.is_empty()
        || rest.starts_with(['/', '\\', '?', '#'])
        || text
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte == b' ' || byte == b'\\')
    {
        return Err(invalid());
    }
    let url = Url::parse(text).map_err(|error| FetchError::new(ErrorKind::InvalidRequest, error.to_string()))?;
    if !url.has_host() {
        return Err(invalid());
    }
    Ok(url)
}

/// Environment proxy lookup: lowercase wins over uppercase (an empty lowercase value
/// disables proxying rather than falling back), and `REQUEST_METHOD` disables only
/// uppercase `HTTP_PROXY` (CGI httpoxy guard), not lowercase `http_proxy`.
fn env_proxy(scheme: &str) -> Option<String> {
    let var = |lower: &str, upper: &str, cgi_guard: bool| {
        std::env::var(lower)
            .or_else(|_| {
                if cgi_guard && std::env::var_os("REQUEST_METHOD").is_some() {
                    Err(std::env::VarError::NotPresent)
                } else {
                    std::env::var(upper)
                }
            })
            .ok()
    };
    let raw = match scheme {
        "http" => var("http_proxy", "HTTP_PROXY", true),
        "https" => var("https_proxy", "HTTPS_PROXY", false),
        _ => None,
    };
    match raw {
        Some(v) => (!v.is_empty()).then_some(v),
        None => var("all_proxy", "ALL_PROXY", false).filter(|v| !v.is_empty()),
    }
}

/// `no_proxy` / `NO_PROXY` for reqwest, stripping brackets from IPv6 literals (`[::1]`).
fn env_no_proxy() -> Option<NoProxy> {
    let raw = std::env::var("no_proxy").or_else(|_| std::env::var("NO_PROXY")).ok()?;
    let normalized = raw.split(',').map(|entry| entry.trim().replace(['[', ']'], "")).collect::<Vec<_>>().join(",");
    NoProxy::from_string(&normalized)
}

fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => IpAddr::V6(ip).to_canonical().is_loopback(),
        Some(Host::Domain(name)) => {
            name.eq_ignore_ascii_case("localhost") || name.eq_ignore_ascii_case("localhost.")
        }
        None => false,
    }
}

/// One request, no redirects followed. Without `address` the proxies named by the
/// environment apply (`http_proxy`, `https_proxy`, `no_proxy`), except that authenticated
/// plaintext loopback requests always connect directly so a proxy cannot intercept local
/// credentials. With `address` the connection goes to that IP directly, under the URL's
/// own name for HTTP and TLS.
pub fn urlopen(request: &Request, timeout: Duration, address: Option<&str>) -> Result<Response, FetchError> {
    urlopen_inner(request, timeout, address, true)
}

/// One request, no redirects followed, connecting directly without consulting environment
/// proxy variables (`http_proxy`, `https_proxy`, `all_proxy`).
pub fn urlopen_direct(request: &Request, timeout: Duration) -> Result<Response, FetchError> {
    urlopen_inner(request, timeout, None, false)
}

fn urlopen_inner(request: &Request, timeout: Duration, address: Option<&str>, allow_proxy: bool) -> Result<Response, FetchError> {
    let url = parse_url(&request.url)?;
    let method = request.method.parse::<Method>().map_err(|e| FetchError::new(ErrorKind::InvalidRequest, e.to_string()))?;
    let mut client = Client::builder().no_proxy().redirect(Policy::none()).http1_title_case_headers().connect_timeout(timeout)
        // No whole-request deadline unless the request sets one: a large transfer streams for as long as it takes. A dead
        // peer is found by TCP keepalive.
        .tcp_keepalive(Duration::from_secs(30));
    let has_auth = request.headers.keys().any(|name| name.eq_ignore_ascii_case("authorization"));
    let bypass_proxy = !allow_proxy || (url.scheme() == "http" && is_loopback(&url) && has_auth);
    if let Some(address) = address {
        let ip: IpAddr = address.parse().map_err(|_| FetchError::new(ErrorKind::InvalidRequest, "invalid pinned IP address"))?;
        match url.host().expect("validated URL") {
            Host::Domain(domain) => client = client.resolve(domain, SocketAddr::new(ip, url.port_or_known_default().unwrap())),
            Host::Ipv4(current) if ip == IpAddr::from(current) => {}
            Host::Ipv6(current) if ip == IpAddr::from(current) => {}
            _ => return Err(FetchError::new(ErrorKind::InvalidRequest, "URL does not match its pinned IP address")),
        }
    } else if !bypass_proxy {
        if let Some(proxy) = env_proxy(url.scheme()) {
            let proxy = if proxy.contains("://") { proxy } else { format!("http://{proxy}") };
            client = client.proxy(Proxy::all(proxy).map_err(transport_error)?.no_proxy(env_no_proxy()));
        }
    }
    if let Some(deadline) = request.deadline {
        client = client.timeout(deadline);
    }
    let client = client.build().map_err(transport_error)?;
    let mut outgoing = client.request(method, url);
    for (name, value) in &request.headers {
        outgoing = outgoing.header(name, value);
    }
    if let Some(data) = &request.data {
        outgoing = outgoing.body(data.clone());
    }
    let received = outgoing.send().map_err(transport_error)?;
    let status = received.status();
    let headers = received.headers()
        .iter()
        .map(|(name, value)| (name.to_string(), String::from_utf8_lossy(value.as_bytes()).into_owned()))
        .collect();

    let response = Response {
        status: status.as_u16(),
        reason: status.canonical_reason().unwrap_or("").into(),
        headers,
        body: Some(Box::new(received)),
    };
    if status.is_success() {
        Ok(response)
    } else {
        let reason = if status.is_redirection() {
            "redirect refused"
        } else {
            &response.reason
        };
        let mut error = FetchError::new(ErrorKind::HttpStatus, format!("HTTP {} {reason}", status.as_u16()));
        error.response = Some(response);
        Err(error)
    }
}
