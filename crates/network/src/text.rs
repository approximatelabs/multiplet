//! Text parsers shared by networking and its callers.

use crate::error::{Error, Result};

/// Split one shell line into words. An unclosed quote or a trailing backslash is an error.
pub fn shlex_split(text: &str) -> Result<Vec<String>> {
    shlex::split(text).ok_or_else(|| Error::Value("unclosed quote".into()))
}

/// Scheme and authority of a URL, the parts callers read.
#[derive(Debug, Clone, PartialEq)]
pub struct SplitUrl {
    pub scheme: String,
    /// Text between `//` and the next `/`, `?` or `#`, user and port included.
    pub netloc: String,
}

/// Split `url`. Leading controls and embedded tabs or newlines are ignored, matching
/// records this node already stored. A bracketed host that is not an IPv6 address
/// is an error.
pub fn urlsplit(url: &str) -> Result<SplitUrl> {
    let mut url: String = url.trim_start_matches(|c: char| (c as u32) <= 32).to_string();
    url.retain(|c| !matches!(c, '\t' | '\r' | '\n'));
    let (scheme, rest) = split_scheme(&url);
    let netloc = match rest.strip_prefix("//") {
        Some(rest) => {
            let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
            rest[..end].to_string()
        }
        None => String::new(),
    };
    if netloc.contains('[') != netloc.contains(']') {
        return Err(Error::Value("invalid URL".into()));
    }
    if netloc.contains('[') {
        let hostinfo = netloc.rsplit_once('@').map(|(_, host)| host).unwrap_or(&netloc);
        let rest = hostinfo.strip_prefix('[').ok_or_else(|| Error::Value("invalid URL".into()))?;
        let (host, after) = rest.split_once(']').ok_or_else(|| Error::Value("invalid URL".into()))?;
        if host.is_empty() || !(after.is_empty() || after.starts_with(':')) {
            return Err(Error::Value("invalid URL".into()));
        }
        match crate::ip::Ip::parse(host) {
            Ok(crate::ip::Ip::V6(_) | crate::ip::Ip::Scoped(..)) => {}
            _ => return Err(Error::Value("invalid URL".into())),
        }
    }
    Ok(SplitUrl { scheme, netloc })
}

fn split_scheme(url: &str) -> (String, &str) {
    let Some(index) = url.find(':') else { return (String::new(), url) };
    let head = &url[..index];
    let mut chars = head.chars();
    let Some(first) = chars.next() else { return (String::new(), url) };
    if first.is_ascii_alphabetic()
        && head.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        (head.to_ascii_lowercase(), &url[index + 1..])
    } else {
        (String::new(), url)
    }
}

impl SplitUrl {
    fn hostinfo(&self) -> (&str, Option<&str>) {
        let hostinfo = self.netloc.rsplit_once('@').map(|(_, host)| host).unwrap_or(&self.netloc);
        if let Some(rest) = hostinfo.strip_prefix('[') {
            let (hostname, after) = rest.split_once(']').unwrap_or((rest, ""));
            return (hostname, after.strip_prefix(':').filter(|port| !port.is_empty()));
        }
        match hostinfo.split_once(':') {
            Some((hostname, port)) if !port.is_empty() => (hostname, Some(port)),
            Some((hostname, _)) => (hostname, None),
            None => (hostinfo, None),
        }
    }

    /// Host, lower case, without a user or port. A zone id keeps its case. None when absent.
    pub fn hostname(&self) -> Option<String> {
        let (hostname, _) = self.hostinfo();
        if hostname.is_empty() {
            return None;
        }
        Some(match hostname.split_once('%') {
            Some((host, zone)) => format!("{}%{zone}", host.to_lowercase()),
            None => hostname.to_lowercase(),
        })
    }

    /// The explicit port, including `0`. None when the URL does not name one.
    pub fn port(&self) -> Result<Option<i64>> {
        let Some(port) = self.hostinfo().1 else { return Ok(None) };
        if !port.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(Error::Value("invalid port".into()));
        }
        let number: i64 = port.parse().map_err(|_| Error::Value("invalid port".into()))?;
        if number > 65535 {
            return Err(Error::Value("invalid port".into()));
        }
        Ok(Some(number))
    }
}
