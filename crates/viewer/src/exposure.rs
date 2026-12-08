//! Internal-address guard: the platform's own addresses never reach a tenant.
//! addresses never reach a tenant. It rewrites nothing: it finds an internal address in
//! what a tenant would be shown and raises ``InternalAddress`` naming the source.
//!
//! Internal: the model endpoints and the node's own addresses (from its configuration)
//! and any Tailscale address (100.64.0.0/10, fd7a:115c:a1e0::/48). Matched as whole
//! addresses: ``10.0.0.1`` is not found in ``10.0.0.15``.
use multiplet_kernel::{Error, Result};
use serde::Deserialize;

/// Tailscale's address ranges: 100.64.0.0/10 and its IPv6 ULA prefix.
/// The longest a TAILNET match can be in characters (an IPv6 address is at most 39).
const MAX_TAILNET_CHARS: usize = 45;
const TAILNET: [&str; 2] = [
    r"100\.(?:6[4-9]|[7-9][0-9]|1[01][0-9]|12[0-7])\.[0-9]{1,3}\.[0-9]{1,3}",
    r"[fF][dD]7[aA]:115[cC]:[aA]1[eE]0:[0-9a-fA-F:]*[0-9a-fA-F]",
];
/// Host names that resolve only inside the platform's networks.
pub const PRIVATE_SUFFIXES: [&str; 5] = [".ts.net", ".internal", ".local", ".lan", ".home.arpa"];

/// The message names the source, never the address.
fn internal_address(source: &str) -> Error {
    Error::internal_address(source)
}

/// How an internal model endpoint appears in text: ``host:port``,
/// and its host alone where that is unmistakable (a private address or dotted private
/// name; a loopback or one-word host only with its port). A public host is not internal.
pub fn endpoint_terms(url: &str) -> Vec<String> {
    let Ok(parts) = multiplet_kernel::fetch::parse_url(url) else { return vec![] };
    let Some(host) = parts.host_str() else { return vec![] };
    let alone = match multiplet_kernel::exposure::canonical(host.trim_matches(['[', ']'])) {
        Some((address, _)) => {
            let (loopback, _, global) = multiplet_kernel::exposure::properties(address);
            if global {
                return vec![];
            }
            !loopback
        }
        None if host == "localhost" || !host.contains('.') => false,
        None if PRIVATE_SUFFIXES.iter().any(|s| host.ends_with(s)) => true,
        None => return vec![],
    };
    let mut hosts = vec![host.to_owned()];
    // Captures can still contain the configured spelling of an IPv6 address.
    if let Ok(uri) = url.trim().parse::<http::Uri>() {
        if let Some(raw) = uri.host().filter(|raw| *raw != host) {
            hosts.push(raw.to_owned());
        }
    }
    let port = parts.port_or_known_default();
    hosts.into_iter().flat_map(|host| {
        [port.map(|port| format!("{host}:{port}")), alone.then_some(host)].into_iter().flatten()
    }).collect()
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct GuardConfig {
    pub endpoints: Vec<String>,
    pub addresses: Vec<String>,
}

/// Encode raw bytes as `\xNN` escapes for a non-Unicode `regex::bytes::Regex`.
fn escape_bytes(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 4);
    for &b in bytes {
        use std::fmt::Write;
        let _ = write!(out, "\\x{b:02x}");
    }
    out
}

/// Convert a string to its Latin-1 byte representation when every char fits in `u8`.
fn latin1_bytes(s: &str) -> Option<Vec<u8>> {
    s.chars().map(|c| u8::try_from(c as u32).ok()).collect()
}

/// The internal addresses (exact strings, plus TAILNET).
pub struct Guard {
    /// Text: Unicode word characters (`\w`).
    text: fancy_regex::Regex,
    /// Bytes, read one byte per character (latin-1): ASCII word characters.
    bytes: fancy_regex::Regex,
    literals: Vec<String>,
    /// Zero-allocation byte-slice literal prefilter for `check_bytes` / `find_bytes`.
    bytes_prefilter: regex::bytes::Regex,
    /// Zero-allocation byte-slice candidate matcher (terms + TAILNET) for `check_bytes` / `find_bytes`.
    bytes_candidates: regex::bytes::Regex,
    /// The addresses alone, without the boundary checks: candidates found without
    /// backtracking. The full pattern then runs only on a short slice around each one; on
    /// a whole window (tens of KB) its lookarounds exceeded fancy_regex's backtracking
    /// limit and caused reads through the guard to fail.
    candidates: regex::Regex,
    /// The longest term in characters: how far past a candidate the slice reaches.
    longest: usize,
}

impl Guard {
    pub fn new(terms: impl IntoIterator<Item = String>) -> Result<Guard> {
        let mut terms: Vec<String> = terms.into_iter().filter(|t| !t.is_empty()).collect::<std::collections::BTreeSet<_>>().into_iter().collect();
        terms.sort_by_key(|t| std::cmp::Reverse(t.chars().count()));
        let alternation = terms.iter().map(|t| fancy_regex::escape(t).into_owned())
            .chain(TAILNET.iter().map(|t| t.to_string())).collect::<Vec<_>>().join("|");
        let compile = |word: &str| fancy_regex::Regex::new(&format!(r"(?<![{word}.-])(?:{alternation})(?![{word}-]|\.[{word}])"))
            .map_err(|e| Error::invalid(e.to_string()));
        let candidates = regex::Regex::new(&format!("(?:{alternation})")).map_err(|e| Error::invalid(e.to_string()))?;
        let longest = terms.iter().map(|t| t.chars().count()).max().unwrap_or(0).max(MAX_TAILNET_CHARS);
        let text = compile(r"\w")?;
        let bytes = compile("A-Za-z0-9_")?;
        let mut literals: Vec<String> = vec!["100.".into(), ":115".into()];
        for term in &terms {
            let head: String = term.chars().take(4).collect();
            if !literals.contains(&head) {
                literals.push(head);
            }
        }
        let bytes_prefilter_pat = literals
            .iter()
            .filter_map(|l| latin1_bytes(l))
            .map(|b| escape_bytes(&b))
            .collect::<Vec<_>>()
            .join("|");
        let bytes_prefilter = regex::bytes::Regex::new(&format!("(?-u:(?:{bytes_prefilter_pat}))"))
            .map_err(|e| Error::invalid(e.to_string()))?;
        let bytes_alternation = terms
            .iter()
            .filter_map(|t| latin1_bytes(t))
            .map(|b| escape_bytes(&b))
            .chain(TAILNET.iter().map(|t| t.to_string()))
            .collect::<Vec<_>>()
            .join("|");
        let bytes_candidates = regex::bytes::Regex::new(&format!("(?-u:(?:{bytes_alternation}))"))
            .map_err(|e| Error::invalid(e.to_string()))?;
        Ok(Guard { text, bytes, literals, bytes_prefilter, bytes_candidates, candidates, longest })
    }

    pub fn from_config(config: GuardConfig) -> Result<Guard> {
        Guard::new(config.endpoints.iter().flat_map(|url| endpoint_terms(url)).chain(config.addresses))
    }

    pub fn check_text(&self, text: &str, source: &str) -> Result<()> {
        self.check(text, &self.text, source)
    }

    pub fn check_bytes(&self, bytes: &[u8], source: &str) -> Result<()> {
        if !self.bytes_prefilter.is_match(bytes) || !self.bytes_candidates.is_match(bytes) {
            return Ok(());
        }
        if bytes.is_ascii() {
            let window = std::str::from_utf8(bytes).expect("ascii is valid utf-8");
            return self.check_matched(window, &self.bytes, source);
        }
        let window: String = bytes.iter().copied().map(char::from).collect();
        self.check_matched(&window, &self.bytes, source)
    }

    fn check(&self, window: &str, pattern: &fancy_regex::Regex, source: &str) -> Result<()> {
        if !self.literals.iter().any(|l| window.contains(l.as_str())) {
            return Ok(());
        }
        self.check_matched(window, pattern, source)
    }

    fn check_matched(&self, window: &str, pattern: &fancy_regex::Regex, source: &str) -> Result<()> {
        match self.matches(window, pattern) {
            Ok(true) => Err(internal_address(source)),
            Ok(false) => Ok(()),
            Err(e) => Err(Error::other(e.to_string())),
        }
    }

    /// Whether `pattern` matches `window`, the way `pattern.is_match(window)` answers:
    /// every match of the full pattern starts where an address does (a candidate), and its
    /// lookbehind reads one character before it, its lookahead at most two after it. So it
    /// runs on the slice from one character before each candidate to two past the longest
    /// an address there can be, and counts only a match starting at the candidate.
    fn matches(&self, window: &str, pattern: &fancy_regex::Regex) -> std::result::Result<bool, fancy_regex::Error> {
        Ok(self.next_match(window, pattern, 0)?.is_some())
    }

    /// The first full match of `pattern` in `window` starting at or after byte `at`, as
    /// (start, end), found as `matches` says.
    fn next_match(&self, window: &str, pattern: &fancy_regex::Regex, mut at: usize) -> std::result::Result<Option<(usize, usize)>, fancy_regex::Error> {
        while let Some(found) = self.candidates.find_at(window, at) {
            let start = found.start();
            let from = window[..start].char_indices().next_back().map_or(0, |(i, _)| i);
            let reach = self.longest.max(window[start..found.end()].chars().count()) + 2;
            let to = window[start..].char_indices().nth(reach).map_or(window.len(), |(i, _)| start + i);
            for m in pattern.find_iter(&window[from..to]) {
                let m = m?;
                if from + m.start() == start {
                    return Ok(Some((start, from + m.end())));
                }
            }
            // The next candidate may start inside this one (a shorter term, or an overlap).
            at = start + window[start..].chars().next().map_or(1, char::len_utf8);
        }
        Ok(None)
    }

    /// The model endpoints a run's harness configuration
    /// (runtime/affordance.json, parsed) names.
    pub(crate) fn from_runtime(config: Option<&[u8]>) -> Result<Guard> {
        fn urls(value: &serde_json::Value, out: &mut std::collections::BTreeSet<String>) {
            match value {
                serde_json::Value::Object(d) => {
                    for (k, v) in d.iter() {
                        match v {
                            serde_json::Value::String(s) if k == "url" && s.contains("://") => { out.insert(s.clone()); }
                            other => urls(other, out),
                        }
                    }
                }
                serde_json::Value::Array(items) => items.iter().for_each(|i| urls(i, out)),
                _ => {}
            }
        }
        let mut found = std::collections::BTreeSet::new();
        if let Some(bytes) = config { urls(&crate::json::load_bytes(bytes)?, &mut found); }
        Guard::new(found.iter().flat_map(|u| endpoint_terms(u)))
    }

    /// ``_find(window, start, limit, source)`` over bytes: a match from ``start`` (the byte
    /// before it is context only) that ends by ``limit``.
    fn find_bytes(&self, window: &[u8], start: usize, limit: usize, source: &str) -> Result<()> {
        if !self.bytes_prefilter.is_match(window) || !self.bytes_candidates.is_match(window) {
            return Ok(());
        }
        let text: String = window.iter().map(|&c| c as char).collect();
        // Positions: each byte is one char of the latin-1 text; translate to UTF-8 offsets.
        let offsets: Vec<usize> = text.char_indices().map(|(i, _)| i).chain(std::iter::once(text.len())).collect();
        let mut at = offsets[start.min(offsets.len() - 1)];
        while let Some((m_start, m_end)) = self.next_match(&text, &self.bytes, at).map_err(|e| Error::other(e.to_string()))? {
            let end_chars = offsets.partition_point(|o| *o < m_end);
            if end_chars <= limit {
                return Err(internal_address(source));
            }
            at = m_start + text[m_start..].chars().next().map_or(1, |c| c.len_utf8());
            if at > text.len() {
                break;
            }
        }
        Ok(())
    }

    /// ``scan(chunks, source)`` over bytes read in pieces, never holding more than a piece
    /// and OVERLAP: an address across a boundary is found, and a match ending within two
    /// bytes of a piece's end is judged with the next piece.
    pub fn scan(&self, chunks: &mut dyn Iterator<Item = Vec<u8>>, source: &str) -> Result<()> {
        const OVERLAP: usize = 4096;
        let (mut held, mut at_start): (Option<Vec<u8>>, bool) = (None, true);
        for data in chunks {
            if data.is_empty() {
                continue;
            }
            let window = match held.take() { None => data, Some(mut h) => { h.extend_from_slice(&data); h } };
            self.find_bytes(&window, if at_start { 0 } else { 1 }, window.len().saturating_sub(2), source)?;
            at_start = at_start && window.len() <= OVERLAP;
            held = Some(window[window.len().saturating_sub(OVERLAP)..].to_vec());
        }
        if let Some(h) = held {
            self.find_bytes(&h, if at_start { 0 } else { 1 }, h.len(), source)?;
        }
        Ok(())
    }
}

/// Whether a run is guarded (``read`` finds its ADDRESS_GUARD).
pub fn guarded(read: &dyn Fn(&str) -> Result<Option<Vec<u8>>>) -> Result<bool> {
    Ok(read("runtime/address-guard.json")?.is_some_and(|d| !d.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_whole_address_is_found_and_a_longer_one_is_not() {
        let g = Guard::new(vec!["10.0.0.1".to_string()]).unwrap();
        assert!(g.check_text("calls 10.0.0.1 now", "t").is_err());
        assert!(g.check_text("calls 10.0.0.15 now", "t").is_ok());
        assert!(g.check_text("v10.0.0.1", "t").is_ok());
        assert!(g.check_text("10.0.0.1.5", "t").is_ok());
    }

    #[test]
    fn a_large_window_is_checked_without_exhausting_backtracking() {
        // A node API reply of tens of MB (a fleet listing), then one internal address: the
        // whole-window pattern exceeded fancy_regex's backtracking limit on this input.
        let g = Guard::new(vec!["10.1.2.3:30001".to_string(), "10.1.2.3".to_string()]).unwrap();
        let mut text = r#"{"seq": 1, "active_seconds": 100.5, "cpu": 10.1, "created": 1793048855.3481617, "phase": "stopped"}, "#.repeat(300_000);
        assert!(g.bytes.is_match(&text).is_err(), "the whole-window pattern no longer fails here: this test proves nothing");
        assert!(g.check_text(&text, "t").is_ok());
        assert!(g.check_bytes(text.as_bytes(), "t").is_ok());
        text.push_str("then 10.1.2.3:30001 here");
        assert!(g.check_text(&text, "t").is_err());
        assert!(g.check_bytes(text.as_bytes(), "t").is_err());
    }

    #[test]
    fn candidate_matching_answers_as_the_whole_pattern_does() {
        let g = Guard::new(vec!["10.0.0.1".to_string(), "10.0.0.1:80".to_string(), "box.internal".to_string()]).unwrap();
        for text in ["10.0.0.1", "a10.0.0.1", "10.0.0.1.", "10.0.0.1.x", "10.0.0.1-", "10.0.0.1:80", "10.0.0.1:801",
                     "x box.internal", "box.internals", "-box.internal", "100.64.0.1", "100.64.0.1234", "fd7a:115c:a1e0::1g",
                     "fd7a:115c:a1e0::1 ok", "é10.0.0.1", "10.0.0.1é", "10.0.0.10.0.0.1", "", "100."] {
            assert_eq!(g.matches(text, &g.text).unwrap(), g.text.is_match(text).unwrap(), "{text:?}");
            let latin: String = text.bytes().map(char::from).collect();
            assert_eq!(g.matches(&latin, &g.bytes).unwrap(), g.bytes.is_match(&latin).unwrap(), "bytes {text:?}");
        }
    }

    #[test]
    fn tailnet_addresses_are_internal_in_text_and_bytes() {
        let g = Guard::new(Vec::<String>::new()).unwrap();
        assert!(g.check_text("http://100.64.10.25:8001/v1", "t").is_err());
        assert!(g.check_bytes(b"x 100.64.0.1 y", "t").is_err());
        assert!(g.check_text("100.63.0.1 and 100.128.0.1", "t").is_ok());
        let e = g.check_text("100.100.1.1", "node /info").unwrap_err();
        assert_eq!(e.to_string(), "internal address in node /info");
    }

    #[test]
    fn endpoint_terms_keep_private_hosts_and_drop_public_ones() {
        assert_eq!(endpoint_terms("http://10.1.2.3:30001/v1"), vec!["10.1.2.3:30001", "10.1.2.3"]);
        assert_eq!(endpoint_terms("http://127.0.0.1:8001"), vec!["127.0.0.1:8001"]);
        assert_eq!(endpoint_terms("http://gpu.internal:9000"), vec!["gpu.internal:9000", "gpu.internal"]);
        assert!(endpoint_terms("https://api.example.com/v1").is_empty());
        assert_eq!(endpoint_terms("http://modelhost:8000"), vec!["modelhost:8000"]);
    }

    #[test]
    fn captures_cannot_expose_the_configured_or_canonical_private_ipv6_address() {
        let guard = Guard::new(endpoint_terms("http://[fd00:0:0:0:0:0:0:1]:80/v1")).unwrap();
        for url in ["http://[fd00:0:0:0:0:0:0:1]:80/v1", "http://[fd00::1]:80/v1"] {
            assert!(guard.check_text(url, "capture").is_err(), "{url}");
        }
    }

    #[test]
    fn guard_config_defaults_missing_endpoints_or_addresses() {
        let empty: GuardConfig = serde_json::from_str("{}").unwrap();
        let guard = Guard::from_config(empty).unwrap();
        assert!(guard.check_text("100.64.0.1", "t").is_err());
        assert!(guard.check_text("10.0.0.1", "t").is_ok());

        let only_endpoints: GuardConfig = serde_json::from_str(r#"{"endpoints":["http://10.0.0.1:8000"]}"#).unwrap();
        assert!(Guard::from_config(only_endpoints).unwrap().check_text("10.0.0.1", "t").is_err());

        let only_addresses: GuardConfig = serde_json::from_str(r#"{"addresses":["10.0.0.2"]}"#).unwrap();
        assert!(Guard::from_config(only_addresses).unwrap().check_text("10.0.0.2", "t").is_err());
    }

    #[test]
    fn check_bytes_prefilter_matches_latin1_semantics_across_binary_and_non_ascii() {
        let g = Guard::new(vec![
            "10.0.0.1".to_string(),
            "box.internal".to_string(),
            "café.local".to_string(),
            "日本語.local".to_string(),
        ])
        .unwrap();
        let cases: &[&[u8]] = &[
            b"",
            b"\x00\xff\xfe\x80\x81\x82binary texture payload\xff\x00",
            b"{\"active_seconds\":100.5,\"name\":\"r\xc3\xa9sum\xc3\xa9\"}",
            b"\xff10.0.0.1\xff",
            b"\xff10.0.0.15\xff",
            b"x FD7A:115C:A1E0::1 y",
            b"x fd7a:115c:a1e0::1 y",
            b"\x80 100.64.0.1 \x80",
            b"\x80 100.63.0.1 \x80",
            b"prefix caf\xe9.local suffix",
            "prefix café.local suffix".as_bytes(),
            "prefix 日本語.local suffix".as_bytes(),
        ];
        for bytes in cases {
            let latin: String = bytes.iter().copied().map(char::from).collect();
            let expected = g.matches(&latin, &g.bytes).unwrap();
            assert_eq!(g.check_bytes(bytes, "t").is_err(), expected, "check_bytes {bytes:?}");
            let mut it = std::iter::once(bytes.to_vec());
            assert_eq!(g.scan(&mut it, "t").is_err(), expected, "scan {bytes:?}");
        }
    }
}
