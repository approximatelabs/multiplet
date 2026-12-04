use crate::{
    client::{quote, Client},
    terminal::progress,
    *,
};
use multiplet_kernel::fetch::Request;
use base64::Engine;
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    fs,
    io::{Read, Seek, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{mpsc, Arc, Condvar, Mutex},
};
pub const CHUNK: usize = 1 << 20;
pub const INLINE_MAX: usize = 4 << 20;
pub const PULL_WORKERS: usize = 8;
/// The assets too large to send inline (their base64 text holds over `INLINE_MAX` bytes).
pub fn large(assets: &serde_json::Map<String, Value>) -> Vec<String> {
    let mut names: Vec<String> = assets
        .iter()
        .filter(|(_, v)| v.as_str().map_or(0, |t| t.chars().count()) * 3 / 4 > INLINE_MAX)
        .map(|(k, _)| k.clone())
        .collect();
    names.sort();
    names
}
pub fn request(text: &str) -> Result<Request> {
    multiplet_kernel::fetch::parse_url(text)
        .map_err(|error| Error::client(format!("invalid transfer URL ({error})"), 1))?;
    Ok(Request::get(text))
}
pub fn put(url: &str, data: Vec<u8>) -> Result<()> {
    let mut req = request(url)?;
    req.method = "PUT".into();
    req.data = Some(data);
    req.headers
        .insert("Content-type".into(), "application/octet-stream".into());
    for attempt in 0..4 {
        let result: Result<()> = (|| {
            let mut r = open(&req)?;
            client::read(&mut r, None)?;
            Ok(())
        })();
        match result {
            Ok(()) => return Ok(()),
            Err(x) if x.class == "UrlError" || x.class == "HttpError" || x.is_io() => {
                if attempt == 3 {
                    return Err(Error::client(
                        format!(
                            "part upload failed: {} (run the command again to resume)",
                            x.message
                        ),
                        1,
                    ));
                }
                sleep(f64::from(1 << attempt))?
            }
            Err(x) => return Err(x),
        }
    }
    unreachable!()
}
pub fn open(req: &Request) -> Result<client::Reply> {
    // Object-store requests use the ordinary redirect policy. Authenticated
    // control-plane requests go directly through Http and never enter this loop.
    let mut next;
    let mut current = req;
    let mut visited = std::collections::HashMap::new();
    loop {
        let mut r = client::open(current, 300)?;
        if r.status == 0 || (200..300).contains(&r.status) {
            return Ok(r);
        }
        if matches!(r.status, 301 | 302 | 303 | 307 | 308) && current.method == "GET" {
            if let Some((_, location)) = r
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("location"))
                .or_else(|| {
                    r.headers
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case("uri"))
                })
            {
                if let Ok(url) = url::Url::parse(&current.url).and_then(|u| u.join(location)) {
                    let target = url.to_string();
                    let total = visited.len();
                    let count = visited.entry(target.clone()).or_insert(0);
                    if !matches!(url.scheme(), "http" | "https") {
                        r.reason = "unsupported redirect scheme".into();
                    } else if total >= 10 || *count >= 4 {
                        r.reason = "too many download redirects".into();
                    } else {
                        *count += 1;
                        next = Request::get(target);
                        next.headers = req.headers.clone();
                        next.headers.retain(|k, _| {
                            !k.eq_ignore_ascii_case("authorization")
                                && !k.eq_ignore_ascii_case("proxy-authorization")
                        });
                        current = &next;
                        continue;
                    }
                }
            }
        }
        let mut x = Error::new("HttpError", r.reason);
        x.code = r.status.into();
        return Err(x);
    }
}
fn text_of(v: &Value) -> Result<&str> {
    v.as_str().ok_or_else(|| Error::new("InvalidType", format!("expected str, got {}", json::type_name(v))))
}
#[derive(serde::Deserialize, PartialEq)]
#[serde(from = "String")]
enum UploadState { Uploading, Verifying, Verified, Other(String) }

impl From<String> for UploadState {
    fn from(state: String) -> Self {
        match state.as_str() {
            "uploading" => Self::Uploading,
            "verifying" => Self::Verifying,
            "verified" => Self::Verified,
            _ => Self::Other(state),
        }
    }
}

#[derive(serde::Deserialize)]
pub(crate) struct UploadPart {
    part_number: Option<u64>,
    pub url: String,
    offset: i64,
    length: i64,
}

impl UploadPart {
    pub fn offset(&self) -> Result<u64> {
        self.offset.try_into().map_err(|_| Error::new("InvalidValue", "a byte offset must not be negative"))
    }
    pub fn length(&self) -> Result<u64> {
        self.length.try_into().map_err(|_| Error::new("InvalidValue", "a byte offset must not be negative"))
    }
}

#[derive(Default, serde::Deserialize)]
pub(crate) struct Upload {
    #[serde(rename = "upload_id")] id: Option<String>,
    sha256: Option<String>,
    state: Option<UploadState>,
    #[serde(default, deserialize_with = "upload_error")] error: Option<Option<String>>,
}

fn upload_error<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Option<Option<String>>, D::Error> {
    serde::Deserialize::deserialize(d).map(Some)
}

impl Upload {
    pub(crate) fn begin(c: &Client, sha: &str, size: u64) -> Result<(Self, Vec<UploadPart>, Option<u64>)> {
        #[derive(serde::Deserialize)]
        struct Started { #[serde(flatten)] upload: Upload, urls: Option<Vec<UploadPart>>, parts: Option<u64> }
        let reply: Started = c.send("POST", "/uploads", Some(&json!({"sha256": sha, "size": size})), &[])?;
        Ok((reply.upload, reply.urls.unwrap_or_default(), reply.parts))
    }

    fn apply(&mut self, mut reply: Self, merge: bool) {
        if merge {
            reply.id = reply.id.or(self.id.take());
            reply.sha256 = reply.sha256.or(self.sha256.take());
            reply.state = reply.state.or(self.state.take());
            reply.error = reply.error.or(self.error.take());
        }
        *self = reply;
    }

    fn poll(&mut self, c: &Client, complete: bool, merge: bool) -> Result<()> {
        let id = self.id.as_deref().ok_or_else(|| Error::new("MissingKey", "'upload_id'"))?;
        let path = format!("/uploads/{}", quote(id));
        let reply = if complete {
            c.send("POST", &format!("{path}/complete"), Some(&json!({})), &[])?
        } else { c.send("GET", &path, None, &[])? };
        self.apply(reply, merge);
        Ok(())
    }

    pub(crate) fn complete(&mut self, c: &Client, merge: bool) -> Result<()> {
        let state = self.state.as_ref().ok_or_else(|| Error::new("MissingKey", "'state'"))?;
        if *state == UploadState::Uploading { self.poll(c, true, merge)?; }
        Ok(())
    }

    pub(crate) fn verify(&mut self, c: &Client, deadline: f64, asset: Option<&str>) -> Result<()> {
        while self.state == Some(UploadState::Verifying) && multiplet_kernel::clock::monotonic() < deadline {
            sleep(POLL_SECONDS)?;
            self.poll(c, false, asset.is_none())?;
        }
        let label = match self.state.as_ref().ok_or_else(|| Error::new("MissingKey", "'state'"))? {
            UploadState::Verified => return Ok(()),
            UploadState::Verifying => "verifying",
            UploadState::Uploading => "uploading",
            UploadState::Other(label) => label,
        };
        let error = self.error.as_ref().and_then(Option::as_deref).filter(|s| !s.is_empty()).unwrap_or("not verified yet");
        let message = match asset {
            Some(digest) => format!("upload of {digest} ended {label}: {error}"),
            None => format!("upload of blob {} ended {label}: {error} (push again to resume)",
                self.sha256.as_deref().ok_or_else(|| Error::new("MissingKey", "'sha256'"))?),
        };
        Err(Error::client(message, 1))
    }
}

pub fn upload_assets(c: &Client, assets: &mut serde_json::Map<String, Value>) -> Result<Vec<Value>> {
    let mut done = vec![];
    for digest in large(assets) {
        let data = base64::engine::general_purpose::STANDARD.decode(text_of(&assets[&digest])?)
            .map_err(|e| Error::new("InvalidValue", e.to_string()))?;
        let (mut upload, parts, count) = Upload::begin(c, &digest, data.len() as u64)?;
        for part in parts {
            progress(&format!("uploading {} part {}/{}", digest.chars().take(12).collect::<String>(),
                part.part_number.ok_or_else(|| Error::new("MissingKey", "'part_number'"))?, count.ok_or_else(|| Error::new("MissingKey", "'parts'"))?))?;
            let start = part.offset()?.min(data.len() as u64);
            let end = start.saturating_add(part.length()?).min(data.len() as u64);
            put(&part.url, data[start as usize..end as usize].to_vec())?;
        }
        upload.complete(c, false)?;
        upload.verify(c, multiplet_kernel::clock::monotonic() + 600., Some(&digest))?;
        assets.shift_remove(&digest);
        done.push(json!({"sha256":digest, "size":data.len(), "state":"verified"}));
    }
    Ok(done)
}
pub fn fetch(url: &str, part: &Path, size: u64, digest: &mut Sha256) -> Result<()> {
    let path = part;
    let had = if path.exists() {
        fs::metadata(&path).map_err(|e| Error::io(e, part))?.len()
    } else {
        0
    };
    if had > 0 {
        let mut f = fs::File::open(&path).map_err(|x| Error::io(x, part))?;
        std::io::copy(&mut f, digest)?;
    }
    if had == size {
        return Ok(());
    }
    let mut req = request(url)?;
    if had > 0 {
        req.headers.insert("Range".into(), format!("bytes={had}-"));
    }
    let mut r = open(&req)?;
    if had > 0 && r.status != 206 {
        return Err(Error::client(
            "the store ignored the resume request; delete the .part file and retry",
            1,
        ));
    }
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|x| Error::io(x, part))?;
    loop {
        let chunk = client::read(&mut r, Some(CHUNK))?;
        if chunk.is_empty() {
            return Ok(());
        }
        f.write_all(&chunk)?;
        digest.update(chunk)
    }
}
/// Reuse an export request when the persisted fleet, volume and path all match.
pub(crate) fn resume_request(sidecar: &Path, id: &str, source: Option<&str>, path: Option<&str>, part: Option<&Path>) -> Result<Value> {
    let mut wanted = json!({"fleet_id": id, "source": source, "path": path});
    let saved = config::read_text(sidecar).and_then(|text| Ok(json::parse(text.as_bytes())?));
    match saved {
        Ok(saved) => {
            if json::get(&saved, "fleet_id")?.as_str() == Some(id) && saved["source"] == wanted["source"]
                && saved["path"] == wanted["path"] {
                let rid = json::get(&saved, "request_id")?;
                if !rid.is_null() { return Ok(rid); }
            }
        }
        Err(e) if part.is_none() || e.is_io() || multiplet_spec::errors::matches_category(&e.class, "InvalidValue") => {}
        Err(e) => return Err(e),
    }
    if let Some(part) = part { config::unlink(part, true)?; }
    else if let Some(parent) = sidecar.parent() { config::mkdir(parent, None)?; }
    let rid = multiplet_spec::ids::uuid7(None)?;
    wanted["request_id"] = rid.clone().into();
    config::write(sidecar, &dump(&wanted)?, None)?;
    Ok(rid.into())
}

pub(crate) enum Export<'a> {
    Download(&'a Path),
    Registration,
}

enum ExportProgress {
    Ready,
    Failed,
    Pending,
}

impl Export<'_> {
    pub(crate) fn wait(&self, c: &Client, base: &str, body: Value, wait: f64, log: bool) -> Result<Value> {
        let mut view = c.send("POST", base, Some(&body), &[])?;
        let deadline = multiplet_kernel::clock::monotonic() + wait;
        let mut last = None;
        loop {
            let state = json::key(&view, "state")?.as_str().ok_or_else(|| Error::new("InvalidType", "expected an export state word"))?;
            let step = match state {
                "ready" => ExportProgress::Ready,
                "failed" => ExportProgress::Failed,
                _ => ExportProgress::Pending,
            };
            let refresh_url = matches!(step, ExportProgress::Ready);
            match step {
                ExportProgress::Ready if matches!(self, Self::Download(_)) && view.get("url").is_none() => (),
                ExportProgress::Ready => return Ok(view),
                ExportProgress::Failed => {
                    let message = match self {
                        Self::Download(sidecar) => { config::unlink(sidecar, true)?; "export failed" }
                        Self::Registration => "registering the fleet's files failed",
                    };
                    return Err(Error::client(format!("{message}: {}", json::display(&json::get(&view, "error")?)), 1));
                }
                ExportProgress::Pending => {
                    let name = match self { Self::Download(_) => "export", Self::Registration => "registration" };
                    if multiplet_kernel::clock::monotonic() > deadline {
                        return Err(Error::client(format!("{name} {} is still {}; run the command again to wait",
                            json::display(json::key(&view, "export_id")?), state), 1));
                    }
                    if log && last.as_deref() != Some(state) {
                        let subject = match self {
                            Self::Download(_) => format!("export {}", json::display(json::key(&view, "export_id")?)),
                            Self::Registration => format!("registering the fleet's files as dataset {}", json::display(&view["dataset"])),
                        };
                        progress(&format!("{subject}: {state}"))?;
                        last = Some(state.to_owned());
                    }
                    sleep(POLL_SECONDS)?;
                }
            }
            let path = format!("{base}/{}", quote(&json::display(json::key(&view, "export_id")?)));
            let next = c.send("GET", &path, None, &[])?;
            if refresh_url { return Ok(next) }
            view = next;
        }
    }
}

fn export_request(rid: Value, source: Option<&str>, path: Option<&str>) -> Value {
    let mut body = json!({"request_id": rid});
    if let Some(source) = source { body["source"] = source.into(); }
    if let Some(path) = path { body["path"] = path.into(); }
    body
}

pub fn download(
    c: &Client,
    id: &str,
    out: &Path,
    source: Option<&str>,
    path: Option<&str>,
    keep: bool,
    log: bool,
) -> Result<Value> {
    let normalized = text::lexical_path(out);
    let out = normalized.as_path();
    if matches!(out.to_str(), Some("." | "/" | "//")) {
        return Err(Error::new(
            "InvalidValue",
            format!("{} has an empty name", out.display()),
        ));
    }
    let sibling = |suffix: &str| {
        let mut name = out.as_os_str().to_owned();
        name.push(suffix);
        PathBuf::from(name)
    };
    let part = sibling(".part");
    let sidecar = sibling(".part.json");
    let rid = resume_request(&sidecar, id, source, path, Some(&part))?;
    let body = export_request(rid, source, path);
    let base = format!("/fleets/{}/exports", quote(id));
    let view = Export::Download(&sidecar).wait(c, &base, body, 21600., log)?;
    let mut hash = Sha256::new();
    let size = dataset::download_size(view["size"].as_number())?;
    fetch(text_of(json::key(&view, "url")?)?, &part, size, &mut hash)
        .map_err(|x| {
            if matches!(x.class.as_str(), "HttpError" | "UrlError") {
                Error::client(
                    format!(
                        "download interrupted: {} (run the command again to resume)",
                        x.message
                    ),
                    1,
                )
            } else {
                x
            }
        })?;
    let len = fs::metadata(&part)
        .map_err(|x| Error::io(x, &part))?
        .len();
    let sha = hex::encode(hash.finalize());
    if len != size || *json::key(&view, "sha256")? != *sha {
        config::unlink(&part, true)?;
        config::unlink(&sidecar, true)?;
        return Err(Error::client(
            "the download does not match the export's sha256; run the command again",
            1,
        ));
    }
    let single_file = json::get(&view, "kind")? == "file";
    if let Some((parent, name)) = path.map(|path| path.rsplit_once('/').unwrap_or(("", path)))
        .filter(|(_, name)| single_file && !name.is_empty())
    {
        let fleet = format!("/fleets/{}", quote(id));
        let _ = entries(
            c,
            &fleet,
            if parent.is_empty() { "/" } else { parent },
            source,
            |item| {
                if item.name != Some(name) {
                    return Ok(true);
                }
                if let Some(time) = item.file_mtime(len) {
                    let _ = multiplet_archive::restore::utime(&part, &part, time, false);
                }
                Ok(false)
            },
        );
    }
    if keep || single_file {
        config::replace(&part, out)?
    } else {
        if let Err(x) = extract(&part, out) {
            config::unlink(&part, true)?;
            config::unlink(&sidecar, true)?;
            return Err(x);
        }
        config::unlink(&part, false)?;
    }
    config::unlink(&sidecar, true)?;
    Ok(json!({
        "export_id": json::key(&view, "export_id")?,
        "sha256": sha,
        "bytes": len,
        "out": out.to_string_lossy(),
    }))
}
fn normalized_link(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir if normalized.file_name().is_some() => {
                normalized.pop();
            }
            component => normalized.push(component.as_os_str()),
        }
    }
    if normalized.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        normalized
    }
}

fn member_time(entry: &mut tar::Entry<'_, impl Read>) -> Result<std::time::SystemTime> {
    use std::time::{Duration, UNIX_EPOCH};
    if let Some(fields) = entry.pax_extensions()? {
        let mut mtime = None;
        for field in fields {
            let field = field?;
            if field.key_bytes() == b"mtime" {
                mtime = field
                    .value()
                    .ok()
                    .and_then(|value| value.parse::<f64>().ok());
            }
        }
        if let Some(t) = mtime {
            let whole = t.floor();
            let nanos = ((t - whole) * 1e9).floor() as u32;
            let time = if whole < 0. {
                UNIX_EPOCH.checked_sub(Duration::from_secs(-whole as u64))
            } else {
                UNIX_EPOCH.checked_add(Duration::from_secs(whole as u64))
            };
            return time
                .and_then(|t| t.checked_add(Duration::from_nanos(nanos.into())))
                .ok_or_else(|| Error::new("Overflow", "timestamp out of range"));
        }
    }
    UNIX_EPOCH
        .checked_add(Duration::from_secs(entry.header().mtime()?))
        .ok_or_else(|| Error::new("Overflow", "timestamp out of range"))
}

pub fn extract(tar: &Path, out: &Path) -> Result<()> {
    let dest = out;
    let created = !dest.exists();
    let result = (|| -> Result<()> {
        let mut file = fs::File::open(tar).map_err(|x| Error::io(x, tar))?;
        let mut magic = [0; 6];
        file.read_exact(&mut magic)?;
        file.rewind()?;
        let decoder = |f: fs::File| -> Result<Box<dyn Read>> {
            Ok(if magic.starts_with(&[31, 139]) {
                Box::new(flate2::read::MultiGzDecoder::new(f))
            } else if magic.starts_with(b"BZh") {
                Box::new(bzip2::read::MultiBzDecoder::new(f))
            } else if magic == [0xfd, b'7', b'z', b'X', b'Z', 0] || magic.starts_with(&[0x5d, 0, 0])
            {
                Box::new(xz2::read::XzDecoder::new_multi_decoder(f))
            } else if magic.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
                Box::new(zstd::Decoder::new(f)?)
            } else {
                Box::new(f)
            })
        };
        // Preflight the whole archive, then filter again as earlier members can
        // create symlinks. Stream both passes so bundle size does not bound RAM.
        let root = crate::config::resolve_missing(&dest)?;
        let mut directories = vec![];
        for unpack in [false, true] {
            if unpack {
                config::mkdir(out, None)?;
            }
            file.rewind()?;
            for entry in tar::Archive::new(decoder(file.try_clone()?)?).entries()? {
                let mut entry = entry?;
                let member = entry.path()?.into_owned();
                let repr = json::repr(&Value::from(member.to_string_lossy()));
                if member.is_absolute() || member.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
                    return Err(Error::client(format!("{repr} has an absolute path or a .. component"), 1));
                }
                let rel = member.as_path();
                let target = crate::config::resolve_missing(&root.join(rel))?;
                if !target.starts_with(&root) {
                    return Err(Error::client(
                        format!(
                            "{repr} would be extracted to {}, which is outside the destination",
                            json::repr(&Value::from(target.to_string_lossy()))
                        ),
                        1,
                    ));
                }
                let ty = entry.header().entry_type();
                if !(ty.is_dir()
                    || ty.is_file()
                    || ty.is_gnu_sparse()
                    || ty.is_contiguous()
                    || ty.is_hard_link()
                    || ty.is_symlink())
                {
                    return Err(Error::client(format!("{repr} is a special file"), 1));
                }
                let output = root.join(rel);
                let link = entry.link_name()?.map(|p| p.into_owned());
                if let Some(link) = &link {
                    if link.is_absolute() {
                        return Err(Error::client(
                            format!("{repr} is a link to an absolute path"),
                            1,
                        ));
                    }
                    let parent = if ty.is_symlink() {
                        output.parent().unwrap_or(&root)
                    } else {
                        &root
                    };
                    for name in [link.as_path(), normalized_link(link).as_path()] {
                        let linked = crate::config::resolve_missing(&parent.join(name))?;
                        if !linked.starts_with(&root) {
                            return Err(Error::client(
                                format!(
                                    "{repr} would link to {}, which is outside the destination",
                                    json::repr(&Value::from(linked.to_string_lossy()))
                                ),
                                1,
                            ));
                        }
                    }
                }
                if !unpack {
                    continue;
                }
                if let Some(parent) = output.parent() {
                    fs::create_dir_all(parent)?;
                }
                let mtime = member_time(&mut entry)?;
                let times = fs::FileTimes::new().set_accessed(mtime).set_modified(mtime);
                if ty.is_dir() {
                    fs::create_dir_all(&target)?;
                    directories.push((member, output, times));
                    continue;
                } else if let Some(link) = link {
                    if output.symlink_metadata().is_ok() {
                        fs::remove_file(&output)?;
                    }
                    if ty.is_symlink() {
                        std::os::unix::fs::symlink(normalized_link(&link), output)?;
                        continue;
                    } else {
                        fs::hard_link(root.join(normalized_link(&link)), &output)?;
                    }
                } else {
                    // A link an earlier member made is replaced, never written through.
                    if output.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
                        fs::remove_file(&output)?;
                    }
                    if ty.is_gnu_sparse() {
                        entry.set_preserve_mtime(false);
                        entry.unpack(&output)?;
                    } else {
                        let mut out = fs::File::create(&output)?;
                        std::io::copy(&mut entry, &mut out)?;
                    }
                }
                use std::os::unix::fs::PermissionsExt;
                let mut mode = entry.header().mode()? & 0o755;
                if mode & 0o100 == 0 {
                    mode &= !0o111;
                }
                fs::set_permissions(&output, fs::Permissions::from_mode(mode | 0o600))?;
                fs::File::open(&output)?.set_times(times)?;
            }
        }
        directories.sort_by(|a, b| b.0.as_os_str().cmp(a.0.as_os_str()));
        for (_, path, times) in directories {
            if path.symlink_metadata().is_ok_and(|m| m.is_dir())
                && crate::config::resolve_missing(&path)?.starts_with(&root)
            {
                fs::File::open(path)?.set_times(times)?;
            }
        }
        Ok(())
    })();
    result.map_err(|x| {
        if created {
            let _ = fs::remove_dir_all(dest);
        }
        Error::client(format!("the download was not extracted: {}", x.message), 1)
    })
}
fn file_chunk(c: &Client, base: &str, path: &str, volume: Option<&str>, offset: usize) -> Result<Arc<[u8]>> {
    let query = [
        ("volume", volume.map(str::to_owned)),
        ("path", Some(path.to_owned())),
        ("offset", Some(offset.to_string())),
        ("length", Some(CHUNK.to_string())),
    ];
    Ok(c.request_bytes::<()>("GET", &c.path(&format!("{base}/files/content")), None, &query)?.into())
}

fn file_chunks(
    c: &Client,
    base: &str,
    path: &str,
    volume: Option<&str>,
    first: Option<Arc<[u8]>>,
    mut write: impl FnMut(&[u8]) -> Result<()>,
) -> Result<usize> {
    let mut offset = 0;
    let mut chunk = match first {
        Some(chunk) => chunk,
        None => file_chunk(c, base, path, volume, offset)?,
    };
    loop {
        if !chunk.is_empty() {
            write(&chunk)?;
            offset += chunk.len()
        }
        if chunk.len() < CHUNK {
            return Ok(offset);
        }
        chunk = file_chunk(c, base, path, volume, offset)?;
    }
}

fn next_file_cursor(page: &Value, previous: Option<&str>) -> Result<Option<String>> {
    let cursor = &page["next_cursor"];
    if let Some(next) = cursor.as_str().filter(|s| !s.is_empty()) {
        if previous.is_none_or(|p| next > p) { return Ok(Some(next.to_owned())); }
    }
    if json::truthy(cursor) || json::truthy(&page["truncated"]) {
        return Err(Error::client("the files listing returned no usable next cursor", 1));
    }
    Ok(None)
}

fn file_page(c: &Client, route: &str, path: &str, volume: Option<&str>, cursor: Option<&str>) -> Result<Value> {
    let query = [("volume", volume.map(str::to_owned)), ("path", Some(path.to_owned())), ("cursor", cursor.map(str::to_owned))];
    let page: Value = c.send("GET", route, None, &query)?;
    if cursor.is_some() && !page.is_object() {
        return Err(Error::client("the files listing returned a malformed page", 1));
    }
    Ok(page)
}

fn page_items(page: &mut Value) -> Result<Vec<Value>> {
    match page.get_mut("items").map(Value::take) {
        Some(Value::Array(rows)) => Ok(rows),
        _ => Err(Error::client("the files listing returned malformed items", 1)),
    }
}

pub(crate) fn files(c: &Client, base: &str, path: &str, volume: Option<&str>) -> Result<Value> {
    let route = format!("{base}/files");
    let mut result = file_page(c, &route, path, volume, None)?;
    let mut next = next_file_cursor(&result, None)?;
    if next.is_some() {
        let mut all = page_items(&mut result)?;
        while let Some(cursor) = next {
            let mut page = file_page(c, &route, path, volume, Some(&cursor))?;
            all.extend(page_items(&mut page)?);
            next = next_file_cursor(&page, Some(&cursor))?;
        }
        result["items"] = Value::Array(all);
        result["truncated"] = false.into();
        result["next_cursor"] = Value::Null;
    }
    Ok(result)
}

/// Visit directory entries in order until the caller has what it needs.
pub(crate) fn entries(c: &Client, base: &str, path: &str, volume: Option<&str>, mut visit: impl FnMut(RemoteEntry<'_>) -> Result<bool>) -> Result<()> {
    let route = format!("{base}/files");
    let mut cursor = None;
    loop {
        let mut page = file_page(c, &route, path, volume, cursor.as_deref())?;
        if !page.is_object() && json::truthy(&page) {
            return Err(Error::client("the files listing returned a malformed page", 1));
        }
        if !page["items"].is_null() {
            for item in page_items(&mut page)? {
                let fields = item.as_object().ok_or_else(|| Error::client("the files listing returned a malformed entry", 1))?;
                let item = RemoteEntry { name: fields.get("name").and_then(Value::as_str), kind: fields.get("type").and_then(Value::as_str),
                    size: fields.get("size").and_then(Value::as_number), mtime: fields.get("mtime").and_then(Value::as_str) };
                if !visit(item)? { return Ok(()); }
            }
        }
        cursor = next_file_cursor(&page, cursor.as_deref())?;
        if cursor.is_none() { return Ok(()); }
    }
}

pub(crate) struct RemoteEntry<'a> {
    pub name: Option<&'a str>, pub kind: Option<&'a str>, pub size: Option<&'a serde_json::Number>, pub mtime: Option<&'a str>,
}

impl RemoteEntry<'_> {
    pub(crate) fn file_mtime(&self, size: u64) -> Option<multiplet_archive::restore::FileTimestamp> {
        let bytes = self.size?;
        if self.kind != Some("file") || !(bytes.as_u64() == Some(size) || bytes.is_f64() && bytes.as_f64() == Some(size as f64)) {
            return None;
        }
        let time = chrono::DateTime::parse_from_rfc3339(self.mtime?).ok()?;
        Some(multiplet_archive::restore::FileTimestamp {
            secs: i64::from(libc::time_t::try_from(time.timestamp()).ok()?), nanos: time.timestamp_subsec_nanos().min(999_999_999),
        })
    }

    fn kind(&self, sized: bool) -> EntryKind {
        match self.kind {
            Some("file") => EntryKind::File { sized },
            Some("dir") => EntryKind::Directory,
            other => EntryKind::Other(other.map(str::to_owned)),
        }
    }
}
// pull's interrupt cleanup also covers a signal during a blocking GET.
// A pull writes on the calling thread. Keep the C string alive until that
// thread has left the cleanup scope, including while its signal handler runs.
thread_local! {
    static PARTIAL_PULL: std::sync::atomic::AtomicPtr<libc::c_char> =
        const { std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()) };
}

pub fn interrupt_pull() {
    PARTIAL_PULL.with(|path| {
        let path = path.load(std::sync::atomic::Ordering::Acquire);
        if !path.is_null() {
            unsafe { libc::unlink(path) };
        }
    });
}

struct PullCleanup<'a> {
    _path: &'a std::ffi::CStr,
}
impl<'a> PullCleanup<'a> {
    fn register(path: &'a std::ffi::CStr) -> Self {
        PARTIAL_PULL.with(|p| {
            p.store(
                path.as_ptr().cast_mut(),
                std::sync::atomic::Ordering::Release,
            )
        });
        Self { _path: path }
    }
}
impl Drop for PullCleanup<'_> {
    fn drop(&mut self) {
        PARTIAL_PULL.with(|p| {
            p.store(std::ptr::null_mut(), std::sync::atomic::Ordering::Release);
        });
    }
}

#[derive(serde::Serialize)]
#[serde(untagged)]
enum PullReport {
    Written { path: String, bytes: usize, out: String },
    Skipped { path: String, skipped: Option<String> },
}

fn pull_file(
    c: &Client,
    base: &str,
    path: &str,
    volume: Option<&str>,
    out: &Path,
    first: Option<Arc<[u8]>>,
) -> Result<PullReport> {
    let local = out;
    let local_name = std::ffi::CString::new(local.as_os_str().as_encoded_bytes())
        .map_err(|_| Error::new("InvalidValue", "embedded null byte"))?;
    let mut f = fs::File::options()
        .write(true)
        .create(true)
        .truncate(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(local)
        .map_err(|x| Error::io(x, out))?;
    let _cleanup = PullCleanup::register(&local_name);
    let res = file_chunks(c, base, path, volume, first, |data| Ok(f.write_all(data)?));
    drop(f);
    let written = match res {
        Ok(written) => written,
        Err(err) => {
            let _ = config::unlink(out, true);
            return Err(err);
        }
    };
    Ok(PullReport::Written { path: path.to_owned(), bytes: written, out: out.to_string_lossy().into_owned() })
}

struct PullJob {
    index: usize,
    remote_path: String,
    local_path: PathBuf,
}

struct PullDone {
    index: usize,
    remote_path: String,
    local_path: PathBuf,
    chunk: Result<Arc<[u8]>>,
}

struct PullQueue {
    jobs: VecDeque<PullJob>,
    closed: bool,
    cancelled: bool,
}

// One persistent bounded worker pool for an entire directory pull. Workers
// prefetch each file's first chunk without wave barriers while the calling
// thread writes files and retains interrupt cleanup ownership.
struct PullPool<'scope, 'env> {
    c: &'env Client,
    base: &'env str,
    volume: Option<&'env str>,
    scope: &'scope std::thread::Scope<'scope, 'env>,
    workers: usize,
    spawned: usize,
    max_in_flight: usize,
    in_flight: usize,
    queue: &'env Mutex<PullQueue>,
    ready: &'env Condvar,
    done_tx: Option<mpsc::Sender<PullDone>>,
    done_rx: mpsc::Receiver<PullDone>,
    results: Vec<Option<PullReport>>,
    first_error: Option<(usize, Error)>,
}

impl<'scope, 'env> PullPool<'scope, 'env> {
    fn new(
        c: &'env Client,
        base: &'env str,
        volume: Option<&'env str>,
        scope: &'scope std::thread::Scope<'scope, 'env>,
        queue: &'env Mutex<PullQueue>,
        ready: &'env Condvar,
        workers: usize,
    ) -> Self {
        let workers = workers.max(1);
        let (done_tx, done_rx) = mpsc::channel();
        Self {
            c,
            base,
            volume,
            scope,
            workers,
            spawned: 0,
            max_in_flight: workers.saturating_mul(2),
            in_flight: 0,
            queue,
            ready,
            done_tx: Some(done_tx),
            done_rx,
            results: Vec::new(),
            first_error: None,
        }
    }

    fn reserve_slot(&mut self) -> usize {
        let index = self.results.len();
        self.results.push(None);
        index
    }

    fn record(&mut self, index: usize, entry: PullReport) {
        self.results[index] = Some(entry);
    }

    fn cancel(&self) {
        let mut state = self.queue.lock().unwrap();
        state.cancelled = true;
        state.jobs.clear();
        self.ready.notify_all();
    }

    fn note_error(&mut self, index: usize, err: Error) {
        self.cancel();
        if self.first_error.as_ref().is_none_or(|(i, _)| index < *i) {
            self.first_error = Some((index, err));
        }
    }

    fn handle_done(&mut self, done: PullDone) {
        self.in_flight = self.in_flight.saturating_sub(1);
        match done.chunk {
            Ok(chunk) if self.first_error.is_none() => {
                match pull_file(
                    self.c,
                    self.base,
                    &done.remote_path,
                    self.volume,
                    &done.local_path,
                    Some(chunk),
                ) {
                    Ok(entry) => self.results[done.index] = Some(entry),
                    Err(err) => self.note_error(done.index, err),
                }
            }
            Ok(_) => {}
            Err(err) => self.note_error(done.index, err),
        }
    }

    fn drain_ready(&mut self) {
        while let Ok(done) = self.done_rx.try_recv() {
            self.handle_done(done);
        }
    }

    fn submit(&mut self, remote_path: String, local_path: PathBuf) -> Result<()> {
        self.drain_ready();
        if let Some((_, err)) = &self.first_error {
            return Err(err.clone());
        }
        while self.in_flight >= self.max_in_flight {
            let done = self.done_rx.recv().unwrap();
            self.handle_done(done);
            if let Some((_, err)) = &self.first_error {
                return Err(err.clone());
            }
        }
        let index = self.reserve_slot();
        {
            let mut state = self.queue.lock().unwrap();
            state.jobs.push_back(PullJob {
                index,
                remote_path,
                local_path,
            });
            self.ready.notify_one();
        }
        self.in_flight += 1;
        if self.spawned < self.workers {
            self.spawned += 1;
            let c = self.c;
            let base = self.base;
            let volume = self.volume;
            let queue = self.queue;
            let ready = self.ready;
            let tx = self.done_tx.as_ref().unwrap().clone();
            self.scope.spawn(move || loop {
                let job = {
                    let mut state = queue.lock().unwrap();
                    while state.jobs.is_empty() && !state.closed && !state.cancelled {
                        state = ready.wait(state).unwrap();
                    }
                    if state.cancelled {
                        break;
                    }
                    match state.jobs.pop_front() {
                        Some(job) => job,
                        None => break,
                    }
                };
                let chunk = file_chunk(c, base, &job.remote_path, volume, 0);
                if tx
                    .send(PullDone {
                        index: job.index,
                        remote_path: job.remote_path,
                        local_path: job.local_path,
                        chunk,
                    })
                    .is_err()
                {
                    break;
                }
            });
        }
        Ok(())
    }

    fn finish(mut self, walked: Result<()>) -> Result<Vec<PullReport>> {
        if walked.is_err() {
            self.cancel();
        }
        {
            let mut state = self.queue.lock().unwrap();
            state.closed = true;
            self.ready.notify_all();
        }
        drop(self.done_tx.take());
        while let Ok(done) = self.done_rx.recv() {
            self.handle_done(done);
        }
        if let Some((_, err)) = self.first_error.take() {
            return Err(err);
        }
        walked?;
        Ok(self.results.drain(..).flatten().collect())
    }
}

impl Drop for PullPool<'_, '_> {
    fn drop(&mut self) {
        let mut state = self.queue.lock().unwrap();
        state.closed = true;
        state.cancelled = true;
        state.jobs.clear();
        self.ready.notify_all();
    }
}

enum EntryKind {
    File { sized: bool },
    Directory,
    Other(Option<String>),
}

struct DirChild {
    remote_path: String,
    name: String,
    kind: EntryKind,
}

fn validate_dir_child(path: &str, item: RemoteEntry<'_>) -> Result<DirChild> {
    let n = item.name.unwrap_or("");
    // A listing may only introduce one plain path component.
    if matches!(n, "" | "." | "..") || n.contains(['/', '\\', '\0']) {
        return Err(Error::client(
            format!("refusing unsafe file name {} under {path}", json::repr(&item.name.into())),
            1,
        ));
    }
    Ok(DirChild {
        remote_path: format!("{}/{n}", path.trim_end_matches('/')),
        name: n.to_owned(),
        kind: item.kind(item.size.and_then(serde_json::Number::as_u64).is_some()),
    })
}

fn pull_tree(
    c: &Client,
    base: &str,
    path: &str,
    volume: Option<&str>,
    out: &Path,
    kind: EntryKind,
    pool: &mut PullPool<'_, '_>,
) -> Result<()> {
    if matches!(kind, EntryKind::File { sized: true }) && pool.workers > 1 {
        pool.submit(path.to_owned(), out.to_path_buf())?;
    } else if matches!(kind, EntryKind::File { .. }) {
        let slot = pool.reserve_slot();
        let entry = pull_file(c, base, path, volume, out, None)?;
        pool.record(slot, entry);
    } else if matches!(kind, EntryKind::Directory) {
        let local = out;
        let replace_file = match fs::symlink_metadata(&local) {
            Ok(info) if info.is_dir() => false,
            Ok(info) if info.is_file() => true,
            Ok(_) => {
                return Err(Error::client(
                    format!("{} is not a directory", out.display()),
                    1,
                ));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                config::mkdir(out, None)?;
                false
            }
            Err(err) => return Err(Error::io(err, out)),
        };
        let handle_child = |child: DirChild, pool: &mut PullPool<'_, '_>| -> Result<()> {
            let dest = out.join(&child.name);
            pull_tree(c, base, &child.remote_path, volume, &dest, child.kind, pool)
        };
        if replace_file {
            // Confirm and validate the entire remote directory listing before
            // replacing an existing file at `out`, then create `out` without
            // following symlinks.
            let mut children = Vec::new();
            entries(c, base, path, volume, |item| {
                children.push(validate_dir_child(path, item)?);
                Ok(true)
            })?;
            let info = fs::symlink_metadata(&local).map_err(|err| Error::io(err, out))?;
            if !info.is_file() {
                return Err(Error::client(
                    format!("{} is not a directory", out.display()),
                    1,
                ));
            }
            config::unlink(out, false)?;
            fs::DirBuilder::new()
                .mode(0o777)
                .create(&local)
                .map_err(|err| Error::io(err, out))?;
            for child in children {
                handle_child(child, pool)?;
            }
        } else {
            entries(c, base, path, volume, |item| {
                let child = validate_dir_child(path, item)?;
                handle_child(child, pool)?;
                Ok(true)
            })?;
        }
    } else if let EntryKind::Other(skipped) = kind {
        let slot = pool.reserve_slot();
        pool.record(slot, PullReport::Skipped { path: path.to_owned(), skipped });
    }
    Ok(())
}
pub(crate) fn pull(
    c: &Client,
    base: &str,
    path: &str,
    source: Option<&str>,
    out: Option<PathBuf>,
) -> Result<i32> {
    let path = format!("/{}", path.trim_matches('/'));
    let volume = source;
    let out = out.as_deref().filter(|out| !out.as_os_str().is_empty());
    if out.is_some_and(|p| p.as_os_str() == "-") {
        file_chunks(c, base, &path, volume, None, |data| {
            terminal::write(false, data, true)
        })?;
        return Ok(0);
    }
    let (parent, name) = path.rsplit_once('/').unwrap();
    let parent = parent.trim_end_matches('/');
    let kind = if name.is_empty() {
        EntryKind::Directory
    } else {
        let mut found = None;
        entries(
            c,
            base,
            if parent.is_empty() { "/" } else { parent },
            volume,
            |item| {
                if item.name == Some(name) {
                    found = Some(item.kind(false));
                    return Ok(false);
                }
                Ok(true)
            },
        )?;
        found.ok_or_else(|| {
            Error::client(
                format!(
                    "{path} not found in the fleet's volume {}",
                    volume.filter(|v| !v.is_empty()).unwrap_or("(its default)")
                ),
                1,
            )
        })?
    };
    let out = out
        .or_else(|| (!name.is_empty()).then(|| Path::new(name)))
        .or_else(|| source.filter(|source| !source.is_empty()).map(Path::new))
        .unwrap_or(Path::new("files"));
    let dest = text::lexical_path(out);
    if let EntryKind::Other(other) = &kind {
        return Err(Error::client(format!("{path} is a {}; only files and directories can be pulled", other.as_deref().unwrap_or("None")), 1));
    }
    let queue = Mutex::new(PullQueue {
        jobs: VecDeque::new(),
        closed: false,
        cancelled: false,
    });
    let ready = Condvar::new();
    let report = std::thread::scope(|scope| {
        let mut pool = PullPool::new(c, base, volume, scope, &queue, &ready, PULL_WORKERS);
        let walked = pull_tree(c, base, &path, volume, &dest, kind, &mut pool);
        pool.finish(walked)
    })?;
    let output = ascii_json(match report.as_slice() { [one] => serde_json::to_string_pretty(one), rows => serde_json::to_string_pretty(rows) }.map_err(|e| Error::new("InvalidValue", e.to_string()))?);
    terminal::line(false, &client::redact(&output, &c.token))?;
    Ok(0)
}


#[cfg(test)]
mod upload_tests {
    use super::*;

    #[test]
    fn upload_replies_require_an_object_for_both_patch_and_replacement() {
        assert!(serde_json::from_value::<Upload>(json!([["state","verifying"]])).is_err());
        let mut upload = Upload::default();
        upload.apply(serde_json::from_value(json!({"state":"verifying","upload_id":"u"})).unwrap(), true);
        assert!(upload.state == Some(UploadState::Verifying));
        upload.apply(serde_json::from_value(json!({"state":"verified"})).unwrap(), false);
        assert!(upload.id.is_none());
    }

    #[test]
    fn asset_limit_counts_characters() {
        let chars = (INLINE_MAX + 1).div_ceil(3) * 4;
        let assets = serde_json::Map::from_iter([
            ("inline".into(), Value::from("é".repeat(chars / 2))),
            ("upload".into(), Value::from("x".repeat(chars))),
        ]);
        assert_eq!(large(&assets), ["upload"]);

    }

    #[test]
    fn partial_verification_replies_keep_the_upload_id_and_clear_a_previous_error() {
        let mut upload = Upload { id: None, sha256: None, state: None, error: None };
        upload.apply(serde_json::from_value(json!({"upload_id": "u1", "sha256": "digest", "state": "uploading", "error": "busy"})).unwrap(), true);
        upload.apply(serde_json::from_value(json!({"state": "verifying", "error": null})).unwrap(), true);
        assert_eq!(upload.id.as_deref(), Some("u1"));
        assert_eq!(upload.sha256.as_deref(), Some("digest"));
        assert_eq!(upload.error, Some(None));
        assert!(upload.state == Some(UploadState::Verifying));
        upload.apply(serde_json::from_value(json!({"state": "verified"})).unwrap(), true);
        assert!(upload.state == Some(UploadState::Verified));
    }
}

#[cfg(test)]
mod download_contract {
    use super::*;

    #[test]
    fn resume_reads_bom_preserves_numeric_ids_and_rejects_nonobjects() {
        let dir = tempfile::tempdir().unwrap();
        let sidecar = dir.path().join("resume");
        let part = dir.path().join("part");
        fs::write(&part, b"partial").unwrap();
        fs::write(&sidecar, "\u{feff}{\"fleet_id\":\"f\",\"path\":\"/\",\"request_id\":123}").unwrap();
        for partial in [Some(part.as_path()), None] {
            let rid = resume_request(&sidecar, "f", None, Some("/"), partial).unwrap();
            assert_eq!(rid, 123);
        }
        fs::write(&sidecar, b"[]").unwrap();
        let error = resume_request(&sidecar, "f", None, Some("/"), Some(&part)).unwrap_err();
        assert_eq!(error.class, "MissingAttribute");
        assert_eq!(fs::read(&part).unwrap(), b"partial");
    }

    #[test]
    fn absent_export_path_is_omitted() {
        assert_eq!(export_request(json!(42), Some("shared"), None), json!({"request_id":42,"source":"shared"}));
    }

    #[test]
    fn complete_partial_file_accepts_a_float_byte_count() {
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("part");
        fs::write(&part, b"test").unwrap();
        let mut hash = Sha256::new();
        fetch("unused", &part, dataset::download_size(json!(4.0).as_number()).unwrap(), &mut hash).unwrap();
        assert_eq!(hash.finalize(), Sha256::digest(b"test"));
    }
}
