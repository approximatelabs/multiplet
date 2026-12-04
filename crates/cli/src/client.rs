use crate::*;
use multiplet_kernel::fetch::Request;
use percent_encoding::{percent_encode, AsciiSet, NON_ALPHANUMERIC};
use std::{net::IpAddr, path::Path, sync::LazyLock};
pub const HOSTED_ORIGIN: &str = "https://api.multiplet.ai";
pub fn redact(text: &str, token: &str) -> String {
    static TOKENS: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"\bmpt_[A-Za-z0-9]+").unwrap());
    let clean = if token.is_empty() {
        text.into()
    } else {
        text.replace(
            token,
            if token.starts_with("mpt_") {
                "mpt_[redacted]"
            } else {
                "[redacted]"
            },
        )
    };
    TOKENS.replace_all(&clean, "mpt_[redacted]").into_owned()
}
const PATH_SEGMENT: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'~');

pub fn quote(text: &str) -> String {
    percent_encode(text.as_bytes(), PATH_SEGMENT).to_string()
}
pub fn is_uuid(t: &str) -> bool {
        t.len() == 36
            && t.bytes().enumerate().all(|(i, c)| {
                if [8, 13, 18, 23].contains(&i) {
                    c == b'-'
                } else {
                    c.is_ascii_hexdigit()
                }
            })
}
fn endpoint(text: &str) -> Result<url::Url> {
    let url = multiplet_kernel::fetch::parse_url(text)
        .map_err(|error| Error::client(format!("invalid endpoint URL ({error})"), 2))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(Error::client("endpoint URLs cannot contain credentials", 2));
    }
    Ok(url)
}

pub fn origin_of(url: &str) -> Result<String> {
    Ok(endpoint(url)?.origin().ascii_serialization())
}

fn is_loopback(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => IpAddr::V6(ip).to_canonical().is_loopback(),
        Some(url::Host::Domain(name)) => name == "localhost",
        None => false,
    }
}
pub(crate) fn read_token(path: &Path) -> Result<(String, Option<String>)> {
    let text = config::read_text(path)
        .map_err(|err| Error::client(format!("cannot read token file: {}", err.message), 2))?;
    let text = text.trim();
    let (token, origin) = if text.starts_with('{') {
        let saved: config::SavedToken = serde_json::from_str(text)
            .map_err(|_| Error::client(format!("invalid token record in {}", path.display()), 2))?;
        (saved.token, Some(saved.origin))
    } else {
        (text.to_owned(), None)
    };
    if token.is_empty() || token.chars().any(char::is_whitespace) {
        return Err(Error::client("token file must hold one token", 2));
    }
    Ok((token, origin))
}
// Unicode decimal digits form contiguous runs in zero-to-nine order.
pub(crate) fn decimal_digit(c: char) -> Option<char> {
    static ND: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^\p{Nd}$").unwrap());
    if c.is_ascii() || !ND.is_match(&c.to_string()) {
        return None;
    }
    let mut first = c as u32;
    while first > 0 && char::from_u32(first - 1).is_some_and(|x| ND.is_match(&x.to_string())) {
        first -= 1
    }
    char::from_digit((c as u32 - first) % 10, 10)
}
// A 429 was refused before handling, including on writes with a request ID.
// Bound each wait and the total number of attempts.
/// Seconds to wait before retrying a 429: the Retry-After number (Unicode decimal digits read
/// as digits, `_` allowed between digits) bounded to 1..60, or 10 when it is missing or not a
/// number.
pub fn retry_after(header: Option<&str>) -> f64 {
    let Some(header) = header else { return 10. };
    let text: String = header.chars().map(|c| decimal_digit(c).unwrap_or(c)).collect();
    let chars: Vec<char> = text.trim().chars().collect();
    let mut number = String::with_capacity(chars.len());
    for (n, &c) in chars.iter().enumerate() {
        if c != '_' {
            number.push(c);
        } else if n == 0 || !chars[n - 1].is_ascii_digit() || !chars.get(n + 1).is_some_and(char::is_ascii_digit) {
            return 10.;
        }
    }
    match number.parse::<f64>() {
        Ok(seconds) if seconds < 1. => 1.,
        Ok(seconds) if seconds > 60. => 60.,
        Ok(seconds) => seconds,
        Err(_) => 10.,
    }
}
pub struct Client {
    pub base: String,
    pub prefix: &'static str,
    pub token: String,
    pub origin: String,
    pub hosted: bool,
}
impl Client {
    // A hosted credential on plain HTTP is visible along the route. A
    // loopback endpoint is local to the machine.
    pub fn new(url: &str, token: &str) -> Result<Self> {
        let base = url.trim().trim_end_matches('/');
        let lower = base.to_lowercase();
        if lower.contains("/node/") || lower.ends_with("/node") || lower.contains("/v1/commands") {
            return Err(Error::client("refusing a node-admin URL. Point the endpoint at this machine's node (http://127.0.0.1:8118), a control plane or the hosted API (https://api.multiplet.ai)",2));
        }
        let endpoint = endpoint(base)?;
        if endpoint.query().is_some() || endpoint.fragment().is_some() {
            return Err(Error::client("endpoint URLs cannot contain a query or fragment", 2));
        }
        let origin = endpoint.origin().ascii_serialization();
        let key = token.starts_with("mpt_");
        if endpoint.scheme() == "http" && !is_loopback(&endpoint) {
            let what = if key { "an mpt_ API key" } else { "an API token" };
            return Err(Error::client(
                format!("refusing to send {what} over plain http to {origin}: use https"),
                2,
            ));
        }
        let suffix = ["/cp/v1", "/v1"].into_iter().find(|p| lower.ends_with(p));
        let prefix = suffix.unwrap_or(if key { "/v1" } else { "/cp/v1" });
        let hosted = prefix == "/v1";
        if hosted && (!key || token.chars().count() < 10) {
            return Err(Error::client("the hosted API takes an mpt_ API key", 2));
        }
        if !hosted && key {
            return Err(Error::client(
                "an mpt_ API key is for the hosted API, not a control plane",
                2,
            ));
        }
        Ok(Self {
            base: base[..base.len() - suffix.unwrap_or("").len()].into(),
            prefix,
            token: token.into(),
            origin,
            hosted,
        })
    }
    pub fn url(&self) -> String {
        format!("{}{}", self.base, self.prefix)
    }
    pub fn kind(&self) -> &str {
        if self.hosted {
            "hosted"
        } else {
            "control plane"
        }
    }
    pub fn check_origin(&self, origin: &str, source: &str) -> Result<()> {
        let origin = origin_of(origin)?;
        if self.origin != origin {
            return Err(Error::client(format!("the token in {source} was issued for {origin}, not {0}, and is sent only to the origin it was issued for. To use {0}, run `multiplet login {0}` (or pass --token-file with a token for it)",self.origin),2));
        }
        Ok(())
    }
    /// The route that builds an image.
    pub fn build_route(&self) -> &'static str {
        if self.hosted {
            "/images/build"
        } else {
            "/builds"
        }
    }
    /// The route of the image tagged `tag`.
    pub fn image_route(&self, tag: &str) -> String {
        format!("{}/{}", if self.hosted { "/images" } else { "/builds" }, quote(tag))
    }
    pub fn path(&self, suffix: &str) -> String {
        format!("{}{suffix}", self.prefix)
    }
    /// Decode the reply at the HTTP boundary. Open endpoints can also return plain text.
    pub fn send<T: serde::de::DeserializeOwned>(&self, method: &str, suffix: &str, body: Option<&Value>, query: &[(&str, Option<String>)]) -> Result<T> {
        let data = self.request_bytes(method, &self.path(suffix), body.filter(|value| !value.is_null()), query)?;
        let text = String::from_utf8_lossy(&data);
        match serde_json::from_str(text.strip_prefix('\u{feff}').unwrap_or(&text)) {
            Ok(reply) => Ok(reply),
            Err(e) if e.is_data() => Err(Error::new("InvalidType", e.to_string())),
            Err(_) => T::deserialize(if data.is_empty() { Value::Null } else { Value::String(text.into_owned()) })
                .map_err(|e| Error::new("InvalidType", e.to_string())),
        }
    }
    /// The query's fields that are set, in order, as `key=value` (text as it is, other values
    /// as messages show them), percent-encoded with `+` for a space.
    fn full_url(&self, path: &str, query: &[(&str, Option<String>)]) -> String {
        let parts: Vec<String> = query
            .iter()
            .filter_map(|(k, v)| Some(format!("{}={}", quote(k), quote(v.as_deref()?)).replace("%20", "+")))
            .collect();
        let mut url = format!("{}{path}", self.base);
        if !parts.is_empty() {
            url.push('?');
            url.push_str(&parts.join("&"));
        }
        url
    }
    pub(crate) fn request_bytes<T: serde::Serialize>(&self, method: &str, path: &str, body: Option<&T>, query: &[(&str, Option<String>)]) -> Result<Vec<u8>> {
        if path.contains("/v1/commands") || path.starts_with("/node/") {
            return Err(Error::client(format!("refusing node-admin path {path}"), 2));
        }
        let mut req = Request::get(self.full_url(path, query));
        req.method = method.into();
        req.headers
            .insert("Authorization".into(), format!("Bearer {}", self.token));
        req.headers
            .insert("User-agent".into(), concat!("multiplet-cli/", env!("CARGO_PKG_VERSION")).into());
        if let Some(body) = body {
            req.data = Some(dump(body)?.into_bytes());
            req.headers
                .insert("Content-type".into(), "application/json".into());
        }
        let plain_loopback = endpoint(&self.base)
            .is_ok_and(|url| url.scheme() == "http" && is_loopback(&url));
        for attempt in 0..5 {
            let reply = if plain_loopback {
                open_direct(&req, 120)
            } else {
                open(&req, 120)
            };
            let mut r = reply.map_err(|x| {
                if x.class == "UrlError" {
                    Error::client(format!("cannot reach {}: {}", self.url(), x.message), 1)
                } else {
                    x
                }
            })?;
            if !(200..300).contains(&r.status) {
                let mut data = vec![];
                std::io::Read::read_to_end(&mut r.body, &mut data)?;
                if r.status == 429 && attempt < 4 {
                    let header = r
                        .headers
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case("retry-after"))
                        .map(|(_, v)| v.as_str());
                    sleep(retry_after(header))?;
                    continue;
                }
                return Err(Error::client(
                    format!(
                        "HTTP {} {method} {path}: {}",
                        r.status,
                        redact(&String::from_utf8_lossy(&data), &self.token)
                    ),
                    1,
                ));
            }
            return read(&mut r, None);
        }
        unreachable!()
    }
}
/// A reply; an error status is a reply too: the caller reads its body.
pub struct Reply {
    pub status: u16,
    pub reason: String,
    pub headers: Vec<(String, String)>,
    pub body: Box<dyn std::io::Read + Send>,
}
/// Send `r`, waiting at most `timeout` seconds to connect.
pub fn open(r: &Request, timeout: u64) -> Result<Reply> {
    let response = match multiplet_kernel::fetch::urlopen(r, std::time::Duration::from_secs(timeout), None) {
        Ok(response) | Err(multiplet_kernel::fetch::FetchError { response: Some(response), .. }) => response,
        Err(e) => return Err(Error::new(e.kind.class(), e.message)),
    };
    Ok(Reply { status: response.status, reason: response.reason.clone(), headers: response.headers.clone(), body: Box::new(response) })
}
/// Send `r` directly without consulting environment proxy variables, waiting at most
/// `timeout` seconds to connect.
pub fn open_direct(r: &Request, timeout: u64) -> Result<Reply> {
    let response = match multiplet_kernel::fetch::urlopen_direct(r, std::time::Duration::from_secs(timeout)) {
        Ok(response) | Err(multiplet_kernel::fetch::FetchError { response: Some(response), .. }) => response,
        Err(e) => return Err(Error::new(e.kind.class(), e.message)),
    };
    Ok(Reply { status: response.status, reason: response.reason.clone(), headers: response.headers.clone(), body: Box::new(response) })
}
/// The body of `r`, at most `size` bytes of it.
pub fn read(r: &mut Reply, size: Option<usize>) -> Result<Vec<u8>> {
    use std::io::Read;
    let mut data = vec![];
    match size {
        Some(n) => r.body.by_ref().take(n as u64).read_to_end(&mut data)?,
        None => r.body.read_to_end(&mut data)?,
    };
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::redact;

    #[test]
    fn redact_preserves_identifiers_containing_mpt_substring() {
        let body = r#"{"max_prompt_bytes":65536,"token":"mpt_secret123","hdr":"Bearer mpt_xyz9"}"#;
        let out = redact(body, "mpt_secret123");
        assert!(out.contains("\"max_prompt_bytes\":65536"), "got: {out}");
        assert!(!out.contains("mpt_secret123"), "got: {out}");
        assert!(!out.contains("mpt_xyz9"), "got: {out}");
        assert_eq!(out.matches("mpt_[redacted]").count(), 2, "got: {out}");
    }
}
