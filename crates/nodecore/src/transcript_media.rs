//! Images in transcripts: read validated image bytes from an agent's durable execution
//! results (vm_exec), never from guest paths.

use crate::image_validation::{b64decode, FRAME};
use kernel::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use sha2::{Digest, Sha256};
use std::{fs::File, os::fd::AsRawFd, os::unix::fs::FileExt, path::Path};

pub const MAX_BYTES: usize = 5 << 20;
pub const MAX_RESULT: usize = 8 << 20;

/// One regular file below a trusted root, read as this process: every component a plain
/// name, no symlink followed.
pub fn open_file(root: &Path, parts: &[&str]) -> Result<File> {
    crate::guest_files::check_names(parts)?;
    let dir = File::open(root).map_err(|e| Error::os(&e, Some(root)))?;
    let names: Vec<std::ffi::OsString> = parts.iter().map(Into::into).collect();
    Ok(File::from(hostbase::filetree::Walker::new(dir.as_raw_fd()).open_regular(&names)?))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Ok,
    Error,
    Unavailable,
    #[serde(untagged)]
    Other(String),
}
impl Default for Status {
    fn default() -> Self { Self::Other(String::new()) }
}
impl<'de> Deserialize<'de> for Status {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let text = String::deserialize(d)?;
        Ok(match text.as_str() {
            "ok" => Self::Ok, "error" => Self::Error, "unavailable" => Self::Unavailable,
            _ => Self::Other(text),
        })
    }
}

/// An image a transcript shows (``type`` is always ``image``).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Image {
    #[serde(rename = "type")]
    pub kind: &'static str,
    /// ``ok``, ``error`` (the capture failed) or ``unavailable`` (its receipt is invalid).
    pub status: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frames: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_url: Option<String>,
}

impl Image {
    fn failed(status: Status, message: impl Into<String>) -> Image {
        Image { kind: "image", status, message: Some(message.into()), ..Default::default() }
    }
}

/// The image validation receipt (version 1) an execution result carries.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Receipt {
    #[serde(deserialize_with = "positive")]
    version: Option<u64>,
    status: Option<Status>,
    format: Option<String>,
    #[serde(deserialize_with = "positive")]
    width: Option<u64>,
    #[serde(deserialize_with = "positive")]
    height: Option<u64>,
    #[serde(deserialize_with = "positive")]
    frames: Option<u64>,
    sha256: Option<String>,
}

fn positive<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Option<u64>, D::Error> {
    Ok(Json::deserialize(d)?.as_u64().filter(|n| *n > 0))
}

fn digest_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

/// The image of execution result ``value`` of ``task``, when it has a version-1 receipt.
pub fn describe(value: &Json, task: u64) -> Option<Image> {
    let r = Receipt::deserialize(value.get("image_validation")?).ok()?;
    image(r, task, &value["output"])
}

fn image(r: Receipt, task: u64, output: &Json) -> Option<Image> {
    if r.version != Some(1) { return None }
    if r.status == Some(Status::Error) {
        let text = match output {
            Json::String(s) => s.as_str(),
            Json::Null => "",
            _ => "Image unavailable",
        };
        let message = text.find("@@view_image ERR ").map_or(text, |i| &text[i + 17..]);
        return Some(Image::failed(Status::Error, message.trim().chars().take(4096).collect::<String>()));
    }
    let dims = (r.width, r.height, r.frames);
    let valid = |(w, h, f): (u64, u64, u64)| {
        let pixels = w.saturating_mul(h);
        pixels <= 4 << 20 && f <= 128 && pixels.saturating_mul(f).saturating_mul(4) <= 128 << 20
    };
    match (dims, r.status.as_ref(), r.format.as_deref(), r.sha256.as_deref()) {
        ((Some(w), Some(h), Some(f)), Some(Status::Ok), Some(format @ ("png" | "jpeg" | "webp")), Some(sha))
            if valid((w, h, f)) && digest_hex(sha) =>
        {
            Some(Image {
                kind: "image",
                status: Status::Ok,
                task: Some(task),
                format: Some(format.into()),
                width: Some(w),
                height: Some(h),
                frames: Some(f),
                sha256: Some(sha.into()),
                ..Default::default()
            })
        }
        _ => Some(Image::failed(Status::Unavailable, "Stored image metadata is invalid")),
    }
}

// Only these fields of the execution file are read. In particular, skip the rest of
// the document while decoding its output exactly once.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Capture<'a> {
    output: Json,
    exit: Json,
    timed_out: Json,
    truncated: Json,
    #[serde(borrow)]
    image_validation: Option<&'a serde_json::value::RawValue>,
}

/// The image ``agent`` viewed in ``task`` (a decimal number), with its bytes as a data URL,
/// once its bytes, framing and type agree with the receipt.
pub fn load(work: &Path, agent: &str, task: &str) -> Result<Image> {
    let invalid = |m: &str| Error::invalid(m);
    let number = (!task.is_empty() && task.len() <= 20 && task.bytes().all(|b| b.is_ascii_digit())
        && !(task.len() > 1 && task.starts_with('0')))
        .then(|| task.parse::<u64>().ok())
        .flatten()
        .ok_or_else(|| invalid("invalid media task"))?;
    let key = crate::vm_exec::execution_key(agent, number);
    let captured = {
        let fd = open_file(work, &["executions", &key, "result.json"])?;
        if fd.metadata()?.len() > MAX_RESULT as u64 {
            return Err(invalid("stored image result exceeds byte limit"));
        }
        let mut bytes = vec![0u8; MAX_RESULT + 1];
        let n = fd.read_at(&mut bytes, 0)?;
        bytes.truncate(n);
        bytes
    };
    if captured.len() > MAX_RESULT {
        return Err(invalid("stored image result exceeds byte limit"));
    }
    let execution: Capture = serde_json::from_slice(&captured)?;
    let mut meta = execution.image_validation.and_then(|r| serde_json::from_str(r.get()).ok())
        .and_then(|r| image(r, number, &execution.output))
        .filter(|m| m.status == Status::Ok)
        .ok_or_else(|| invalid("stored image is missing a successful validation receipt"))?;
    let flagged = |v: &Json| !matches!(v, Json::Null | Json::Bool(false)) && v.as_f64() != Some(0.0);
    if execution.exit.as_i64() != Some(0) || flagged(&execution.timed_out) || flagged(&execution.truncated) {
        return Err(invalid("stored image capture failed or was truncated"));
    }
    let framing = || invalid("stored image framing is invalid");
    let text = execution.output.as_str().ok_or_else(framing)?;
    if text.chars().count() > MAX_RESULT { return Err(framing()) }
    let (prefix, frame) = text.split_once("@@view_image ").ok_or_else(framing)?;
    if frame.contains("@@view_image ") { return Err(framing()); }
    let invalid_frame = || invalid("stored image framing/length is invalid");
    let (head, encoded) = text[prefix.len()..].split_once('\n').ok_or_else(invalid_frame)?;
    let frame = FRAME.captures(head).ok_or_else(invalid_frame)?;
    let encoded = encoded.trim();
    let len = encoded.chars().count();
    if len > MAX_BYTES.div_ceil(3) * 4 || frame[4].parse::<usize>().ok() != Some(len) {
        return Err(invalid_frame());
    }
    let data = b64decode(encoded)?;
    if data.is_empty() || data.len() > MAX_BYTES || meta.sha256.as_deref() != Some(&format!("{:x}", Sha256::digest(&data))) {
        return Err(invalid("stored image bytes do not match their validation receipt"));
    }
    let format = meta.format.clone().unwrap_or_default();
    let magic = match format.as_str() {
        "png" => data.starts_with(b"\x89PNG\r\n\x1a\n"),
        "jpeg" => data.starts_with(b"\xff\xd8\xff"),
        "webp" => data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP"),
        _ => false,
    };
    if &frame[1] != format || !magic {
        return Err(invalid("stored image type is invalid"));
    }
    for (i, known) in [(2, meta.width), (3, meta.height)] {
        if &frame[i] != "?" && frame[i].parse::<u64>().ok() != known {
            return Err(invalid("stored image dimensions disagree with receipt"));
        }
    }
    meta.mime = Some(format!("image/{format}"));
    meta.data_url = Some(format!("data:image/{format};base64,{encoded}"));
    Ok(meta)
}
