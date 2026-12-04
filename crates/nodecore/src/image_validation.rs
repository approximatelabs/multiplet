//! Explicit view_image_v1 boundary. Guest files are never reopened on the node.
//!
//! Decode untrusted captured bytes in a disposable, memory/CPU/wall-limited process (the
//! ``image_validation_worker`` beside the executor). Host-owned flock slots bound
//! concurrent decoders across fleets and processes; ordinary shell results bypass it.

use kernel::{clock::Clock, Error, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use crate::vm_exec::Outcome;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    io::{Cursor, Read, Write},
    os::fd::{AsRawFd, RawFd},
    path::{Path, PathBuf},
    sync::LazyLock,
};

pub const WORKER: &str = "image_validation_worker";

/// The decoder's limits, published in every receipt.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Policy {
    pub version: u32,
    pub input_bytes: u64,
    pub frame_pixels: u64,
    pub frames: u32,
    pub decoded_bytes: u64,
    pub address_bytes: u64,
    pub cpu_seconds: u64,
    pub wall_seconds: f64,
    pub concurrency: u32,
    pub queue_seconds: f64,
}

pub const POLICY: Policy = Policy {
    version: 1,
    input_bytes: 5 << 20,
    frame_pixels: 4_194_304,
    frames: 128,
    decoded_bytes: 128 << 20,
    address_bytes: 192 << 20,
    cpu_seconds: 4,
    wall_seconds: 5.0,
    concurrency: 2,
    queue_seconds: 2.0,
};

/// What the worker reports of a fully decoded image.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Decoded {
    pub format: String,
    pub width: u32,
    pub height: u32,
    pub frames: u32,
    pub decoded_bytes: u64,
    pub peak_rss_kib: u64,
    pub address_limit: u64,
}

/// The ``image_validation`` receipt added to an accepted capture.
#[derive(Serialize)]
struct Receipt<'a> {
    version: u32,
    status: &'static str,
    sha256: String,
    policy: &'a Policy,
    #[serde(flatten)]
    decoded: Decoded,
}

pub(crate) static FRAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A@@view_image OK (png|jpeg|webp) (\d+|\?) (\d+|\?) (\d+)(?: (.*))?\z").unwrap());

/// Strict standard base64 (padded, no whitespace).
pub fn b64decode(encoded: &str) -> Result<Vec<u8>> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    STANDARD.decode(encoded).map_err(|e| Error::invalid(format!("invalid base64: {e}")))
}

/// One of the node's `concurrency` decoder slots (an flock in `directory`), waited for up to
/// `queue_seconds`. The lock is inherited by the worker (no O_CLOEXEC), so an orphaned worker
/// keeps its slot until it exits.
pub fn decoder_slot(directory: &Path, clock: &dyn Clock, policy: &Policy) -> Result<File> {
    kernel::fs::mkdirs(directory)?;
    let until = clock.monotonic() + policy.queue_seconds;
    loop {
        for slot in 0..policy.concurrency {
            let path = directory.join(format!("{slot}.lock"));
            let f = OpenOptions::new().append(true).create(true).open(&path).map_err(|e| Error::os(&e, Some(&path)))?;
            loop {
                if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                    return Ok(f);
                }
                let e = std::io::Error::last_os_error();
                match e.raw_os_error() {
                    Some(libc::EINTR) => continue,
                    Some(libc::EWOULDBLOCK) => break,
                    _ => return Err(Error::os(&e, Some(&path))),
                }
            }
        }
        if clock.monotonic() >= until {
            return Err(Error::invalid("node image validators are busy; call view_image again later"));
        }
        clock.sleep(0.02);
    }
}

fn peak_rss_kib() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let hwm = status.lines().find_map(|l| l.strip_prefix("VmHWM:")).and_then(|v| v.split_whitespace().next()?.parse().ok());
    hwm.unwrap_or_else(|| {
        let mut usage = std::mem::MaybeUninit::uninit();
        if unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) } < 0 {
            return 0;
        }
        unsafe { usage.assume_init() }.ru_maxrss as u64
    })
}

/// Decode `data` in a worker holding a decoder slot.
pub fn decode(worker: &NativeWorker, clock: &dyn Clock, policy: &Policy, data: &[u8], directory: &Path) -> Result<Decoded> {
    if data.is_empty() || data.len() as u64 > policy.input_bytes {
        return Err(Error::invalid("captured image exceeds node input byte limit"));
    }
    let slot = decoder_slot(directory, clock, policy)?;
    let (code, stdout) = worker.run(data, policy.wall_seconds, slot.as_raw_fd()).map_err(|e| {
        if e.kind == kernel::Kind::Timeout {
            Error::invalid("node image decoding exceeded its wall-time budget").with_cause(e.message)
        } else {
            e
        }
    })?;
    if code != 0 {
        return Err(Error::invalid(
            "cannot fully decode image within node limits; regenerate a complete PNG/JPEG/WebP or reduce dimensions/frames",
        ));
    }
    Ok(serde_json::from_slice(&stdout)?)
}

/// A `view_image` command result checked: its framed image decoded within the policy and the
/// receipt added, or the result replaced by a ``@@view_image ERR`` line saying why.
pub fn validate_result(
    mut capture: Outcome,
    directory: &Path,
    policy: &Policy,
    mut decode: impl FnMut(&[u8], &Path) -> Result<Decoded>,
) -> Result<Outcome> {
    let mut validate = || {
        if capture.exit != 0 || capture.timed_out || capture.truncated {
            return Err(Error::invalid("image capture failed or was interrupted/truncated; call view_image again"));
        }
        let text = &capture.output;
        if text.len() > 8 << 20 {
            return Err(Error::invalid("image capture exceeds node framing limit"));
        }
        let at = text.find("@@view_image ").ok_or_else(|| Error::invalid("image capture has no result marker"))?;
        let (head, rest) = text[at..].split_once('\n').map_or((&text[at..], None), |(h, t)| (h, Some(t)));
        if let Some(message) = head.strip_prefix("@@view_image ERR ") {
            return Err(Error::invalid(message));
        }
        let invalid = || Error::invalid("image capture framing/length is invalid");
        let encoded = rest.ok_or_else(invalid)?.trim();
        let m = FRAME.captures(head).ok_or_else(invalid)?;
        if m[4].parse::<usize>().ok() != Some(encoded.len()) {
            return Err(invalid());
        }
        if encoded.len() as u64 > policy.input_bytes.div_ceil(3) * 4 {
            return Err(Error::invalid("captured image exceeds node input byte limit"));
        }
        let data = b64decode(encoded)?;
        let decoded = decode(&data, directory)?;
        if decoded.format != m[1] {
            return Err(Error::invalid("captured image type disagrees with its decoded format"));
        }
        for (i, actual) in [(2, decoded.width), (3, decoded.height)] {
            if &m[i] != "?" && m[i].parse::<u32>().ok() != Some(actual) {
                return Err(Error::invalid("captured image dimensions disagree with decoded pixels"));
            }
        }
        let receipt = Receipt { version: 1, status: "ok", sha256: format!("{:x}", Sha256::digest(&data)), policy, decoded };
        Ok(serde_json::to_value(receipt)?)
    };
    match validate() {
        Ok(receipt) => {
            capture.image_validation = Some(receipt);
            Ok(capture)
        }
        Err(e) if matches!(e.kind, kernel::Kind::Invalid | kernel::Kind::Io) => Ok(Outcome {
            output: format!("@@view_image ERR {}\n", e.message),
            image_validation: Some(serde_json::json!({"version":1, "status":"error"})),
            ..Outcome::default()
        }),
        Err(e) => Err(e),
    }
}

fn codec_error(e: impl std::fmt::Display) -> Error {
    Error::invalid(e.to_string())
}

struct Dimensions {
    kind: &'static str,
    width: u32,
    height: u32,
    frames: u32,
}

impl Dimensions {
    fn checked(&self) -> Result<u64> {
        if !(1..=POLICY.frames).contains(&self.frames) {
            return Err(Error::invalid("image exceeds node frame limit"));
        }
        let pixels = u64::from(self.width) * u64::from(self.height);
        if !(1..=POLICY.frame_pixels).contains(&pixels) {
            return Err(Error::invalid("image exceeds node per-frame pixel limit"));
        }
        let decoded = pixels * 4 * u64::from(self.frames);
        if decoded > POLICY.decoded_bytes {
            return Err(Error::invalid("image exceeds node total decoded-pixel budget"));
        }
        Ok(decoded)
    }
}

fn pixels(data: &[u8]) -> Result<(Dimensions, u64)> {
    let stream = Cursor::new(data);
    let budget = || Error::invalid("image exceeds node decoded-pixel budget");
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        let decoder = || {
            let mut options = png::DecodeOptions::default();
            options.set_ignore_checksums(false);
            png::Decoder::new_with_options(stream.clone(), options).read_info().map_err(codec_error)
        };
        let header = decoder()?;
        let info = header.info();
        let frames = info.animation_control.map_or(1, |a| a.num_frames.saturating_add(u32::from(info.frame_control.is_none())));
        let dims = Dimensions { kind: "png", width: info.width, height: info.height, frames };
        let bytes = dims.checked()?;
        drop(header);
        let mut reader = decoder()?;
        let mut buf = vec![0; reader.output_buffer_size().ok_or_else(budget)?];
        for _ in 0..frames {
            reader.next_frame(&mut buf).map_err(codec_error)?;
        }
        reader.finish().map_err(codec_error)?;
        return Ok((dims, bytes));
    }
    if data.starts_with(&[255, 216]) {
        use zune_jpeg::{
            zune_core::{bytestream::ZCursor, options::DecoderOptions},
            JpegDecoder,
        };
        let options = DecoderOptions::default().set_max_width(65535).set_max_height(65535).set_strict_mode(true);
        let mut d = JpegDecoder::new_with_options(ZCursor::new(data), options);
        d.decode_headers().map_err(codec_error)?;
        let info = d.info().ok_or_else(|| Error::invalid("missing JPEG header"))?;
        let dims = Dimensions { kind: "jpeg", width: info.width.into(), height: info.height.into(), frames: 1 };
        let bytes = dims.checked()?;
        d.decode().map_err(codec_error)?;
        return Ok((dims, bytes));
    }
    if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") {
        let mut d = image_webp::WebPDecoder::new(stream).map_err(codec_error)?;
        let (width, height) = d.dimensions();
        let frames = if d.is_animated() { d.num_frames() } else { 1 };
        let dims = Dimensions { kind: "webp", width, height, frames };
        let bytes = dims.checked()?;
        let mut buf = vec![0; d.output_buffer_size().ok_or_else(budget)?];
        if d.is_animated() {
            for _ in 0..frames {
                d.read_frame(&mut buf).map_err(codec_error)?;
            }
        } else {
            d.read_image(&mut buf).map_err(codec_error)?
        }
        return Ok((dims, bytes));
    }
    Err(Error::invalid("only PNG, JPEG and WebP are supported"))
}

/// Called only in the disposable worker. Resource limits apply to its process.
fn decode_limited(data: &[u8]) -> Result<Decoded> {
    for (which, n) in [(libc::RLIMIT_AS, POLICY.address_bytes), (libc::RLIMIT_CPU, POLICY.cpu_seconds), (libc::RLIMIT_CORE, 0)] {
        if unsafe { libc::setrlimit(which, &libc::rlimit { rlim_cur: n, rlim_max: n }) } < 0 {
            return Err(Error::last_os(None));
        }
    }
    unsafe { libc::alarm(POLICY.wall_seconds as u32) };
    let (d, decoded_bytes) = pixels(data)?;
    let mut limit = std::mem::MaybeUninit::uninit();
    if unsafe { libc::getrlimit(libc::RLIMIT_AS, limit.as_mut_ptr()) } < 0 {
        return Err(Error::last_os(None));
    }
    Ok(Decoded {
        format: d.kind.into(),
        width: d.width,
        height: d.height,
        frames: d.frames,
        decoded_bytes,
        peak_rss_kib: peak_rss_kib(),
        address_limit: unsafe { limit.assume_init() }.rlim_cur,
    })
}

/// The worker's main: the image on stdin, its `Decoded` on stdout; exit 1 when it is refused.
pub fn worker(input: &mut dyn Read, output: &mut dyn Write) -> i32 {
    let result = (|| {
        let mut data = vec![];
        input.take(POLICY.input_bytes + 1).read_to_end(&mut data)?;
        if data.is_empty() || data.len() as u64 > POLICY.input_bytes {
            return Err(Error::invalid("image input exceeds budget"));
        }
        writeln!(output, "{}", serde_json::to_string(&decode_limited(&data)?)?)?;
        Ok(())
    })();
    i32::from(result.is_err())
}

pub struct NativeWorker {
    pub executable: PathBuf,
}

impl NativeWorker {
    pub fn beside(executor: &Path) -> Result<Self> {
        Ok(Self { executable: kernel::fs::resolve(executor)?.with_file_name(WORKER) })
    }

    /// `validate_result` with this worker, the node's policy and clock.
    pub fn validate_result(&self, value: Outcome, slots: &Path) -> Result<Outcome> {
        validate_result(value, slots, &POLICY, |b, p| decode(self, &kernel::clock::SystemClock, &POLICY, b, p))
    }

    /// The isolated decoder: stdin = data, its exit code and stdout; the slot fd inherited.
    fn run(&self, input: &[u8], timeout: f64, slot: RawFd) -> Result<(i32, Vec<u8>)> {
        let argv = [self.executable.as_os_str().to_owned(), "--worker".into()];
        let timeout = std::time::Duration::try_from_secs_f64(timeout)
            .map_err(|_| Error::invalid("invalid image worker timeout"))?;
        let done = crate::subprocess::run(&argv, input, Some(timeout), Some(slot))?;
        Ok((done.code, done.stdout))
    }
}

/// Encode a 2x2 image in each supported format and decode it back.
fn round_trip(format: image::ImageFormat) -> Result<()> {
    let img = image::RgbImage::from_pixel(2, 2, image::Rgb([0, 0, 255]));
    let mut encoded = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(img).write_to(&mut encoded, format).map_err(codec_error)?;
    pixels(encoded.get_ref())?;
    Ok(())
}

/// The node's readiness record of its image validator: the worker is executable and the
/// codecs it uses round-trip.
pub fn native_preflight(worker: &Path) -> Result<Value> {
    use std::os::unix::fs::PermissionsExt;
    let metadata = std::fs::metadata(worker).map_err(|e| Error::os(&e, Some(worker)))?;
    if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
        return Err(Error::control(format!("image validator worker {} is not executable", worker.display())));
    }
    for format in [image::ImageFormat::Png, image::ImageFormat::Jpeg, image::ImageFormat::WebP] {
        round_trip(format)?;
    }
    Ok(serde_json::json!({"backend": "rust", "worker": worker, "policy": POLICY}))
}
