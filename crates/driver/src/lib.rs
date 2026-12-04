//! Host driver: fleet lifecycle, VM orchestration, and health observation.

pub use hostbase::{doc, errors, filetree, hostops, refusals, system};
pub mod memreclaim;
pub mod seam;
pub mod pool;
pub mod driver;
pub mod host;
pub mod dispatch;
pub mod observe;
pub mod runtime;

pub use errors::{Error, Result};
pub use doc::Value;
pub(crate) use multiplet_disk::disk_quota::truthy;

/// ASCII JSON on the host process boundary (spaced) and in fleet registries (compact).
pub(crate) fn json_text(value: &serde_json::Value, spaced: bool) -> Result<String> {
    use std::io::{self, Write};
    struct Format(bool);
    impl serde_json::ser::Formatter for Format {
        fn begin_array_value<W: Write + ?Sized>(&mut self, out: &mut W, first: bool) -> io::Result<()> {
            if first { Ok(()) } else { out.write_all(if self.0 { b", " } else { b"," }) }
        }
        fn begin_object_key<W: Write + ?Sized>(&mut self, out: &mut W, first: bool) -> io::Result<()> {
            self.begin_array_value(out, first)
        }
        fn begin_object_value<W: Write + ?Sized>(&mut self, out: &mut W) -> io::Result<()> {
            out.write_all(if self.0 { b": " } else { b":" })
        }
        fn write_string_fragment<W: Write + ?Sized>(&mut self, out: &mut W, mut text: &str) -> io::Result<()> {
            while let Some((at, ch)) = text.char_indices().find(|(_, ch)| *ch >= '\u{7f}') {
                out.write_all(&text.as_bytes()[..at])?;
                for unit in ch.encode_utf16(&mut [0; 2]) { write!(out, "\\u{unit:04x}")?; }
                text = &text[at + ch.len_utf8()..];
            }
            out.write_all(text.as_bytes())
        }
    }
    let mut bytes = Vec::new();
    serde::Serialize::serialize(value, &mut serde_json::Serializer::with_formatter(&mut bytes, Format(spaced)))
        .map_err(|e| Error::value(e.to_string()))?;
    String::from_utf8(bytes).map_err(|e| Error::value(e.to_string()))
}
