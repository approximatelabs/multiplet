//! Where a captured request keeps what the transcript shows of it, so a call is read once.
//!
//! A request capture holds the whole prompt as sent: every call repeats its agent's context.
//! The transcript shows only what each call added (``prompt_delta``: the messages after the
//! ones it shares with the call before) and four small fields. ``scan`` finds, without
//! building the prompt, the byte range of each message and the small fields; an ``Indexed``
//! keeps where the call's new messages are, so a later read parses only those.
//!
//! The answers are those of parsing the whole capture: messages are compared by their bytes
//! (equal bytes are equal values) and, where the bytes differ, by their values; a capture this
//! cannot read exactly (not an object, a duplicate key, invalid UTF-8) is left to the full
//! parse (``None``).
use crate::json::{self as codec, Json};
use crate::viewer::calls::{lenient, Data as Asked, Request, RequestBody};
use serde_json::Number;
use serde::Deserialize;
use serde_json::value::RawValue;
use std::hash::{Hash, Hasher};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::Path;

/// A request capture, scanned.
pub struct Scan {
    pub light: Request,
    /// Each message's byte range (``request_messages``: the body's ``messages``, else its
    /// ``input`` items).
    pub elements: Vec<(u64, u64)>,
    /// Each message's bytes, hashed (128 bits).
    pub hashes: Vec<u128>,
    pub size: u64,
    pub mtime: i128,
}

/// What a transcript needs of one call: its new messages' byte ranges.
pub struct Indexed {
    pub size: u64,
    pub mtime: i128,
    /// The call before: its capture's stem and (size, mtime) as compared (None: no such
    /// file, no messages shared).
    pub prev: Option<(String, Option<(u64, i128)>)>,
    pub from: usize,
    pub total: usize,
    pub delta: Vec<(u64, u64)>,
    pub light: Request,
}

#[derive(Deserialize)]
struct Top<'a> {
    #[serde(default, deserialize_with = "lenient")]
    at: Option<Number>,
    #[serde(default, deserialize_with = "lenient")]
    request_id: Option<String>,
    #[serde(borrow, default)]
    data: Option<&'a RawValue>,
}
#[derive(Deserialize)]
struct Data<'a> {
    #[serde(borrow, default)]
    body: Option<&'a RawValue>,
}
#[derive(Deserialize)]
struct Body<'a> {
    #[serde(default, deserialize_with = "lenient")]
    model: Option<String>,
    #[serde(borrow, default)]
    messages: Option<&'a RawValue>,
    #[serde(borrow, default)]
    input: Option<&'a RawValue>,
}

fn is_object(raw: &RawValue) -> bool {
    raw.get().starts_with('{')
}
fn is_array(raw: &RawValue) -> bool {
    raw.get().starts_with('[')
}

pub fn hash(bytes: &[u8]) -> u128 {
    let mut a = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut a);
    let mut b = std::collections::hash_map::DefaultHasher::new();
    0x9e37_79b9u32.hash(&mut b);
    bytes.hash(&mut b);
    (u128::from(a.finish()) << 64) | u128::from(b.finish())
}

/// ``(size, mtime ns)`` of a file, if it is one.
pub fn stamp(path: &Path) -> Option<(u64, i128)> {
    let m = std::fs::metadata(path).ok()?;
    m.is_file().then(|| (m.len(), i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec())))
}

/// The capture's bytes scanned; None when only the full parse reads it exactly.
pub fn scan(bytes: &[u8], size: u64, mtime: i128) -> Option<Scan> {
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    let skipped = (size as usize).saturating_sub(bytes.len()) as u64;
    let text = std::str::from_utf8(bytes).ok()?;
    if !text.trim_start().starts_with('{') {
        return None;
    }
    let top: Top = serde_json::from_str(text).ok()?;
    let mut light = Request { at: top.at, request_id: top.request_id, ..Default::default() };
    let mut list: Option<&RawValue> = None;
    if let Some(data) = top.data.filter(|d| is_object(d)) {
        let data: Data = serde_json::from_str(data.get()).ok()?;
        if let Some(body) = data.body.filter(|b| is_object(b)) {
            let body: Body = serde_json::from_str(body.get()).ok()?;
            light.data = Some(Asked { body: Some(RequestBody { model: body.model, ..Default::default() }), ..Default::default() });
            list = match body.messages {
                Some(m) => Some(m).filter(|m| is_array(m)),
                None => body.input.filter(|i| is_array(i)),
            };
        }
    }
    let mut elements = vec![];
    let mut hashes = vec![];
    if let Some(list) = list {
        let items: Vec<&RawValue> = serde_json::from_str(list.get()).ok()?;
        for item in items {
            let start = item.get().as_ptr() as usize - text.as_ptr() as usize;
            let end = start + item.get().len();
            elements.push((skipped + start as u64, skipped + end as u64));
            hashes.push(hash(item.get().as_bytes()));
        }
    }
    Some(Scan { light, elements, hashes, size, mtime })
}

/// A file's bytes and its scan; ``Ok(None)``: no such file (read as an empty request),
/// ``Err``: a capture for the full parse.
pub fn read_scan(path: &Path, counted: &dyn Fn(u64)) -> Result<Option<(Scan, Vec<u8>)>, ()> {
    let Some((size, mtime)) = stamp(path) else { return Ok(None) };
    let Ok(bytes) = std::fs::read(path) else { return Ok(None) };
    counted(bytes.len() as u64);
    if bytes.len() as u64 != size {
        return Err(()); // written while read
    }
    match scan(&bytes, size, mtime) {
        Some(s) => Ok(Some((s, bytes))),
        None => Err(()),
    }
}

/// Count shared leading messages by bytes, comparing their values when the bytes differ.
/// Read missing previous bytes on demand. A missing result requires the full parse.
pub fn common(prev: &Scan, prev_bytes: Option<&[u8]>, prev_path: &Path, cur: &Scan, cur_bytes: &[u8],
              counted: &dyn Fn(u64)) -> Option<usize> {
    let mut read: Option<Vec<u8>> = None;
    let n = prev.hashes.len().min(cur.hashes.len());
    for i in 0..n {
        if prev.hashes[i] == cur.hashes[i] {
            continue;
        }
        let before = match prev_bytes {
            Some(b) => b,
            None => {
                if read.is_none() {
                    if stamp(prev_path) != Some((prev.size, prev.mtime)) {
                        return None;
                    }
                    let bytes = std::fs::read(prev_path).ok()?;
                    counted(bytes.len() as u64);
                    read = Some(bytes);
                }
                read.as_deref().unwrap()
            }
        };
        let slice = |b: &[u8], (s, e): (u64, u64)| b.get(s as usize..e as usize).map(<[u8]>::to_vec);
        let a = codec::load_bytes(&slice(before, prev.elements[i])?).ok()?;
        let b = codec::load_bytes(&slice(cur_bytes, cur.elements[i])?).ok()?;
        if a != b {
            return Some(i);
        }
    }
    Some(n)
}

/// The messages ``from..`` of an indexed call, read from its capture; None when the file
/// is not the one indexed or a message cannot be read (the full parse answers).
pub fn delta(path: &Path, entry: &Indexed, counted: &dyn Fn(u64)) -> Option<Vec<Json>> {
    let file = std::fs::File::open(path).ok()?;
    let m = file.metadata().ok()?;
    if (m.len(), i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec())) != (entry.size, entry.mtime) {
        return None;
    }
    let mut out = Vec::with_capacity(entry.delta.len());
    for (start, end) in &entry.delta {
        let mut buf = vec![0u8; (end - start) as usize];
        file.read_exact_at(&mut buf, *start).ok()?;
        counted(buf.len() as u64);
        out.push(codec::load_bytes(&buf).ok()?);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full(bytes: &[u8]) -> (Json, Vec<Json>) {
        let request = codec::load_bytes(bytes).unwrap();
        let messages = crate::viewer::calls::request_messages(&Request::deserialize(&request).unwrap()).to_vec();
        (request, messages)
    }

    #[test]
    fn scans_as_the_full_parse_reads() {
        let cases: [&[u8]; 9] = [
            br#"{"at":1.5,"request_id":"r","data":{"body":{"model":"m","messages":[{"role":"user","content":"a\nb"}, {"role":"x"} ]}}}"#,
            br#"{"at":0,"data":{"body":{"input":[1,{"a":[2,3]}],"model":null}}}"#,
            br#"{"data":{"body":{"messages":"text","input":[1]}}}"#,
            br#"{"data":{"body":{"messages":[],"input":[1]}}}"#,
            br#"{"data":{"body":["x"]}}"#,
            br#"{"data":["a"]}"#,
            "\u{feff}{\"data\":{\"body\":{\"messages\":[\"\\ud800x\",2]}}}".as_bytes(),
            br#"{"request_id":null,"at":2,"data":{"body":{"model":{"n":1}}}}"#,
            br#"{"request_id":"\u00e9","at":"soon","data":{"body":{"model":7,"messages":[1]}}}"#,
        ];
        for bytes in cases {
            let s = scan(bytes, bytes.len() as u64, 0).unwrap_or_else(|| panic!("{}", String::from_utf8_lossy(bytes)));
            let (request, messages) = full(bytes);
            let got: Vec<Json> = s.elements.iter().map(|(a, b)| codec::load_bytes(&bytes[*a as usize..*b as usize]).unwrap()).collect();
            assert_eq!(got, messages, "{}", String::from_utf8_lossy(bytes));
            let want = Request::deserialize(&request).unwrap();
            let read = |r: &Request| (r.at.clone(), r.request_id.clone(), r.data.as_ref().and_then(|d| d.body.as_ref()).and_then(|b| b.model.clone()));
            assert_eq!(read(&s.light), read(&want), "{}", String::from_utf8_lossy(bytes));
        }
        for bad in [&br#"[1]"#[..], br#"{"at":1,"at":2}"#, br#"{"data":{"body":{"messages":[1,"#, b"{\"a\":\"\xff\"}"] {
            assert!(scan(bad, bad.len() as u64, 0).is_none(), "{}", String::from_utf8_lossy(bad));
        }
    }

    #[test]
    fn shares_messages_as_the_full_parse_compares_them() {
        let prev = br#"{"data":{"body":{"messages":[{"a":1},{"b":2},{"c":3}]}}}"#;
        let cur = br#"{"data":{"body":{"messages":[{"a": 1},{"b":2},{"d":4},{"e":5}]}}}"#;
        let (p, c) = (scan(prev, 0, 0).unwrap(), scan(cur, 0, 0).unwrap());
        assert_eq!(common(&p, Some(prev), Path::new("/"), &c, cur, &|_| {}), Some(2));
        let want = crate::viewer::calls::prompt_delta(&full(prev).1, &full(cur).1);
        let messages = c.elements[2..].iter().map(|(a, b)| codec::load_bytes(&cur[*a as usize..*b as usize]).unwrap()).collect();
        assert_eq!(crate::viewer::calls::RecordedPrompt::Delta { from: 2, total: 4, messages }, want);
    }
}
