//! Reversible representation of non-UTF-8 file names in Rust's scalar-only String.
//! Keep path separators and ordinary text literal. Escape the marker itself.
use crate::exports::{Error, Result};
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};

const ESC: char = '\u{fdd0}';
const BASE: u32 = 0xe000;

pub fn push(out: &mut String, point: u32) {
    if let Some(c) = char::from_u32(point) {
        if c == ESC {
            out.push(ESC);
        }
        out.push(c);
    } else {
        debug_assert!((0xd800..=0xdfff).contains(&point));
        out.push(ESC);
        out.push(char::from_u32(BASE + point - 0xd800).unwrap());
    }
}

pub fn points(s: &str) -> impl Iterator<Item = u32> + '_ {
    let mut chars = s.chars().peekable();
    std::iter::from_fn(move || {
        let ch = chars.next()?;
        if ch == ESC {
            match chars.peek().copied() {
                Some(c) if c == ESC => {
                    chars.next();
                }
                Some(c) if (BASE..BASE + 0x800).contains(&(c as u32)) => {
                    chars.next();
                    return Some(c as u32 - BASE + 0xd800);
                }
                _ => {}
            }
        }
        Some(ch as u32)
    })
}

pub fn fsdecode(s: &OsStr) -> String {
    let mut out = String::new();
    for chunk in s.as_bytes().utf8_chunks() {
        for ch in chunk.valid().chars() {
            push(&mut out, ch as u32);
        }
        for b in chunk.invalid() {
            push(&mut out, 0xdc00 + u32::from(*b));
        }
    }
    out
}

pub fn fsencode(s: &str) -> Result<OsString> {
    if !s.contains(ESC) {
        return Ok(s.into());
    }
    let mut out = Vec::new();
    for (i, point) in points(s).enumerate() {
        if let Some(c) = char::from_u32(point) {
            out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
        } else if (0xdc80..=0xdcff).contains(&point) {
            out.push((point - 0xdc00) as u8);
        } else {
            return Err(Error::Fault(crate::exports::errors::Fault::Encoding, format!("invalid UTF-8 character '\\u{point:04x}' at position {i}: surrogates not allowed"),
            ));
        }
    }
    Ok(OsString::from_vec(out))
}

/// Convert a path representation into text for a tool that requires UTF-8.
pub fn utf8(text: &str) -> Result<std::borrow::Cow<'_, str>> {
    if !text.contains(ESC) {
        return Ok(text.into());
    }
    let decoded: Option<String> = points(text).map(char::from_u32).collect();
    decoded.map(Into::into)
        .ok_or_else(|| Error::Fault(crate::exports::errors::Fault::Encoding, "Path or argument is not UTF-8".into()))
}
