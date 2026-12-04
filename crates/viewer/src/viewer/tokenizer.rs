//! Decode token IDs with a Hugging Face `tokenizer.json`. Covers
//! byte-level BPE (GPT-2 style) and SentencePiece-style vocabularies (``▁`` for spaces,
//! ``<0xNN>`` byte fallback).
use multiplet_kernel::{Error, Result};
use std::collections::{HashMap, HashSet};
use std::path::Path;

fn byte_decoder() -> HashMap<char, u8> {
    let mut printable: Vec<u32> = (('!' as u32)..=('~' as u32)).chain(0xA1..=0xAC).chain(0xAE..=0xFF).collect();
    let mut codes = printable.clone();
    let mut n = 0;
    for b in 0..256u32 {
        if !printable.contains(&b) {
            printable.push(b);
            codes.push(256 + n);
            n += 1;
        }
    }
    printable.into_iter().zip(codes).map(|(b, c)| (char::from_u32(c).unwrap(), b as u8)).collect()
}

pub struct Tokenizer {
    pieces: HashMap<i64, String>,
    added: HashSet<i64>,
    special: HashSet<i64>,
    bytes: Option<HashMap<char, u8>>,
}

impl Tokenizer {
    pub fn from_bytes(bytes: &[u8]) -> serde_json::Result<Self> {
        let document: serde_json::Value = serde_json::from_slice(bytes)?;
        let model = &document["model"];
        let mut pieces = HashMap::new();
        match model.get("vocab") {
            Some(serde_json::Value::Array(v)) => {
                for (i, e) in v.iter().enumerate() {
                    if let Some(p) = e.get(0).and_then(|p| p.as_str()) { pieces.insert(i as i64, p.to_string()); }
                }
            }
            Some(serde_json::Value::Object(v)) => {
                for (p, i) in v {
                    if let Some(i) = i.as_i64() { pieces.insert(i, p.clone()); }
                }
            }
            _ => {}
        }
        let (mut added, mut special) = (HashSet::new(), HashSet::new());
        for a in document.get("added_tokens").and_then(|a| a.as_array()).into_iter().flatten() {
            let Some(id) = a.get("id").and_then(|i| i.as_i64()) else { continue };
            pieces.insert(id, a.get("content").and_then(|c| c.as_str()).unwrap_or("").to_string());
            added.insert(id);
            if a.get("special").and_then(|s| s.as_bool()).unwrap_or(false) { special.insert(id); }
        }
        let decoder = &document["decoder"];
        let list = decoder["decoders"].as_array().map(Vec::as_slice).unwrap_or_else(|| std::slice::from_ref(decoder));
        let mut kinds = list.iter().filter_map(|d| d["type"].as_str()).peekable();
        let byte_level = if kinds.peek().is_none() { model["type"] == "BPE" } else { kinds.any(|k| k == "ByteLevel") };
        Ok(Tokenizer { pieces, added, special, bytes: byte_level.then(byte_decoder) })
    }

    pub fn load(path: &Path) -> Result<Tokenizer> {
        let text = std::fs::read_to_string(path).map_err(|e| Error::os(&e, Some(path)))?;
        Self::from_bytes(text.as_bytes()).map_err(|e| Error::invalid(e.to_string()))
    }

    pub fn decode(&self, ids: &[i64], skip_special: bool) -> String {
        let mut out = vec![];
        for i in ids {
            match self.pieces.get(i) {
                None => out.extend(format!("<unk:{i}>").bytes()),
                Some(p) if self.added.contains(i) => {
                    if !(skip_special && self.special.contains(i)) { out.extend(p.bytes()); }
                }
                Some(p) => match &self.bytes {
                    Some(map) => out.extend(p.chars().map(|c| map.get(&c).copied().unwrap_or(0x3F))),
                    None if p.chars().count() == 6 && p.starts_with("<0x") && p.ends_with('>') => {
                        out.push(u8::from_str_radix(&p[3..5], 16).unwrap_or(b'?'))
                    }
                    None => out.extend(p.replace('▁', " ").bytes()),
                },
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn decodes_byte_level_and_sentencepiece() {
        let bpe = Tokenizer::from_bytes(r#"{"model": {"type": "BPE", "vocab": {"Hello": 0, "Ġworld": 1, "Ċ": 2}},
            "added_tokens": [{"id": 3, "content": "<|end|>", "special": true}], "decoder": {"type": "ByteLevel"}}"#.as_bytes()).unwrap();
        assert_eq!(bpe.decode(&[0, 1, 2, 3, 9], false), "Hello world\n<|end|><unk:9>");
        assert_eq!(bpe.decode(&[0, 3], true), "Hello");
        let sp = Tokenizer::from_bytes(r#"{"model": {"type": "Unigram", "vocab": [["▁hi", 0.0], ["<0xE2>", 0.0], ["<0x82>", 0.0], ["<0xAC>", 0.0]]},
            "decoder": {"type": "Metaspace"}}"#.as_bytes()).unwrap();
        assert_eq!(sp.decode(&[0, 1, 2, 3], false), " hi€");
    }
}
