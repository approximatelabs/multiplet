//! Capture a stopped run folder into the existing archive format.

use crate::{
    layout,
    pack::{self, Content, EntryBody, Metadata, PackedEntry, Version},
    previous::Previous,
    replies,
    restore::os_error,
    runfolder,
    sparse::Sparse,
    store,
};
use multiplet_disk::ext4::changes::{ChangedFiles, Kind};
use multiplet_kernel::clock::{wall_time, wall_time_ns};
use multiplet_kernel::run_layout;
use crate::{get, text, truthy};
use multiplet_spec::{json, Error, Result};
use serde_json::{json, Value};
use rusqlite::{params, Connection};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Instant;

const FORMAT: &str = "multiplet-run/v1";
const TEXT_LIMIT: u64 = 8 << 20;
const SPARSE_HOLES: u64 = 64 << 20;
const OWNERS: usize = 200_000;

pub struct Options<'a> {
    pub name: Option<&'a str>,
    pub source: Option<&'a Path>,
    pub node_root: Option<&'a Path>,
    pub disks: bool,
    /// Thread budget for VM disk compression, including its input reader.
    pub workers: u32,
    pub vm_files: bool,
    pub previous: Option<&'a Path>,
}

impl Default for Options<'_> {
    fn default() -> Self {
        Self {
            name: None,
            source: None,
            node_root: None,
            disks: false,
            workers: 1,
            vm_files: true,
            previous: None,
        }
    }
}

fn read_regular(path: &Path) -> io::Result<File> {
    let path = runfolder::short(path)?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path.path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    Ok(file)
}

fn read_record(path: &Path) -> Value {
    read_regular(path)
        .and_then(|file| {
            let mut bytes = Vec::new();
            file.take(16 << 20).read_to_end(&mut bytes)?;
            Ok(bytes)
        })
        .ok()
        .and_then(|bytes| json::parse(&bytes).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

fn meta(info: &fs::Metadata) -> Metadata {
    Metadata {
        mode: Some(info.mode() & 0o7777),
        mtime_ns: Some(info.mtime() as i128 * 1_000_000_000 + info.mtime_nsec() as i128),
    }
}

struct Inventory {
    files: Vec<(String, PathBuf)>,
    tops: BTreeMap<String, (u32, u32)>,
    exceptions: BTreeMap<String, (u32, u32)>,
    empty: Vec<String>,
    unreadable: Vec<(String, String)>,
}

/// Writable volumes whose spec set `archive: false` (excluded from run archives).
fn unarchived_volumes(root: &Path) -> std::collections::HashSet<String> {
    read_record(&root.join("volumes.json"))
        .get("volumes")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter(|v| v.get("archive").and_then(|a| a.as_bool()) == Some(false))
        .filter_map(|v| v.get("name").and_then(|n| n.as_str()).map(str::to_owned))
        .collect()
}

fn is_unarchived_volume_path(rel: &str, skip: &std::collections::HashSet<String>) -> bool {
    if skip.is_empty() {
        return false;
    }
    let Some(rest) = rel.strip_prefix("volumes/") else {
        return false;
    };
    let vol = rest.split('/').next().unwrap_or("");
    !vol.is_empty() && skip.contains(vol)
}

fn inventory(root: &Path, hosts: &runfolder::HostPaths) -> Result<Inventory> {
    let skip_volumes = unarchived_volumes(root);
    let mut files = Vec::new();
    let mut unreadable = Vec::new();
    let mut empty = Vec::new();
    let mut tops = BTreeMap::new();
    let mut exceptions = BTreeMap::new();
    let name = |path: &Path| runfolder::archive_name(path.strip_prefix(root).unwrap_or(path));
    let owner = |path: &Path,
                 name: &str,
                 tops: &mut BTreeMap<String, (u32, u32)>,
                 exceptions: &mut BTreeMap<String, (u32, u32)>| {
        if let Ok(info) = runfolder::short(path).and_then(|short| fs::symlink_metadata(short.path))
        {
            let top = name.split('/').next().unwrap_or(name);
            let ids = (info.uid(), info.gid());
            if *tops.entry(top.to_owned()).or_insert(ids) != ids && exceptions.len() < OWNERS {
                exceptions.insert(name.to_owned(), ids);
            }
        }
    };
    runfolder::walk(
        root,
        &mut |path, err| {
            unreadable.push((name(path), hosts.hide_text(&err.to_string())));
        },
        &mut |dir, children, names| {
            let rel = name(dir);
            let excluded = |path: &str| {
                layout::reserved(path)
                    || runfolder::hidden(path)
                    || is_unarchived_volume_path(path, &skip_volumes)
            };
            children.retain(|child| !excluded(&name(&dir.join(child))));
            children.sort();
            if dir != root {
                owner(dir, &rel, &mut tops, &mut exceptions);
                if children.is_empty() && names.is_empty() {
                    empty.push(rel);
                }
            }
            for child in names {
                let path = dir.join(child);
                let rel = name(&path);
                if !excluded(&rel) {
                    owner(&path, &rel, &mut tops, &mut exceptions);
                    files.push((rel, path));
                }
            }
            Ok(())
        },
    )
    .map_err(|err| os_error(err, root))?;
    files.sort_by(|a, b| a.0.cmp(&b.0));
    empty.sort();
    Ok(Inventory { files, unreadable, tops, exceptions, empty })
}

pub struct Pack<'a> {
    version: Version,
    staging: &'a Path,
    index: Connection,
    hosts: runfolder::HostPaths,
    profiles: Option<&'a serde_json::Map<String, Value>>,
    agent_profiles: Option<&'a serde_json::Map<String, Value>>,
    /// The instance each instance directory and capture folder belongs to.
    owners: BTreeMap<String, String>,
    rewritten: BTreeMap<String, BTreeMap<String, u64>>,
    reduced: BTreeMap<String, u64>,
    logical: u64,
    progress: &'a dyn Fn(),
}

impl Pack<'_> {
    pub fn scratch(&self) -> Result<File> {
        tempfile::tempfile_in(self.staging).map_err(|err| os_error(err, self.staging))
    }

    pub fn index(&self) -> &Connection {
        &self.index
    }

    pub fn profile(&self, name: &str) -> Option<&Value> {
        self.profiles?.get(name)
    }

    pub fn pulse(&self) {
        (self.progress)();
    }

    fn index_file(
        index: &Connection,
        path: &str,
        kind: &str,
        content: Option<&Content>,
        size: u64,
        meta: &Metadata,
        target: Option<&str>,
        text: Option<&str>,
    ) -> Result<()> {
        let object = if let Some(content) = content {
            let added = index
                .prepare_cached("INSERT OR IGNORE INTO objects(sha256,size,text) VALUES(?,?,?)")
                .map_err(store::sql_error)?
                .execute(params![content.sha256, content.size, text.is_some()])
                .map_err(store::sql_error)?;
            let id: i64 = index
                .prepare_cached("SELECT id FROM objects WHERE sha256=?")
                .map_err(store::sql_error)?
                .query_row([&content.sha256], |row| row.get(0))
                .map_err(store::sql_error)?;
            if let Some(text) = text {
                let should_index = added != 0
                    || index
                        .prepare_cached("UPDATE objects SET text=1 WHERE id=? AND text=0")
                        .map_err(store::sql_error)?
                        .execute([id])
                        .map_err(store::sql_error)?
                        != 0;
                if should_index {
                    index
                        .prepare_cached("INSERT INTO text(rowid,content) VALUES(?,?)")
                        .map_err(store::sql_error)?
                        .execute(params![id, text])
                        .map_err(store::sql_error)?;
                }
            }
            Some(id)
        } else {
            None
        };
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
        index
            .prepare_cached("INSERT INTO files VALUES(?,?,?,?,?,?,?,?,?)")
            .map_err(store::sql_error)?
            .execute(params![
                path,
                parent,
                name,
                kind,
                size,
                meta.mode,
                meta.mtime_ns.map(|time| time as f64 / 1e9),
                object,
                target
            ])
            .map_err(store::sql_error)?;
        Ok(())
    }

    fn file(&mut self, name: &str, path: &Path, info: &fs::Metadata, mut file: File) -> Result<()> {
        let opened = file.metadata().map_err(|err| os_error(err, path))?;
        if opened.ino() != info.ino() || opened.dev() != info.dev() {
            return Err(Error::new(
                "DataError",
                format!("{name}: file replaced while packing"),
            ));
        }
        let mut logical = None;
        let mut buffered: Option<Vec<u8>> = None;
        if runfolder::rewritten(name) {
            let mut copy = self.scratch()?;
            let tokens = self
                .hosts
                .hide(&mut file, &mut copy, self.progress)
                .map_err(|err| os_error(err, path))?;
            if !tokens.is_empty() {
                self.rewritten.insert(name.to_owned(), tokens.into_iter().collect());
            }
            file = copy;
        } else if let Some((dir, kind)) = replies::carries(name) {
            let agent = self.owners.get(dir).map_or_else(|| dir.rsplit('/').next().unwrap_or(dir), String::as_str);
            let profile = self.agent_profiles.and_then(|p| p.get(agent)).and_then(Value::as_str);
            if info.len() <= 2 << 20 {
                let mut buf = Vec::with_capacity(info.len() as usize);
                if replies::copy(&mut file, &mut buf, kind, profile, self.progress)? {
                    self.reduced.insert(name.to_string(), info.len());
                }
                buffered = Some(buf);
            } else {
                let mut copy = self.scratch()?;
                if replies::copy(
                    &mut file,
                    &mut copy,
                    kind,
                    profile,
                    self.progress,
                )? {
                    self.reduced.insert(name.to_string(), info.len());
                }
                file = copy;
            }
        } else if info.len().saturating_sub(info.blocks().saturating_mul(512)) >= SPARSE_HOLES {
            let extents = Sparse::scan(&file).map_err(|err| os_error(err, path))?;
            let mut copy = self.scratch()?;
            copy.write_all(&extents.header()?)
                .map_err(|err| os_error(err, path))?;
            extents
                .payload(&file, &mut copy, self.progress)
                .map_err(|err| os_error(err, path))?;
            logical = Some(extents.size);
            file = copy;
        }
        let content;
        let mut text = Vec::new();
        let size;
        if let Some(buf) = buffered {
            size = buf.len() as u64;
            content = self.version.add_file(
                name,
                &mut &buf[..],
                size,
                None,
                true,
                meta(info),
                self.progress,
            )?;
            if size <= TEXT_LIMIT && !name.starts_with("requests/") {
                text = buf;
            }
        } else {
            size = file.metadata().map_err(|err| os_error(err, path))?.len();
            file.rewind().map_err(|err| os_error(err, path))?;
            if logical.is_none() && size <= TEXT_LIMIT && !name.starts_with("requests/") {
                file.take(TEXT_LIMIT + 1)
                    .read_to_end(&mut text)
                    .map_err(|err| os_error(err, path))?;
                content = self.version.add_file(
                    name,
                    &mut &text[..],
                    size,
                    None,
                    true,
                    meta(info),
                    self.progress,
                )?;
            } else {
                content = self.version.add_file(
                    name,
                    &mut file,
                    size,
                    logical,
                    true,
                    meta(info),
                    self.progress,
                )?;
            }
        }
        let searchable = (text.len() as u64 == size && !text.contains(&0))
            .then(|| std::str::from_utf8(&text).ok())
            .flatten();
        self.logical += logical.unwrap_or(size);
        Self::index_file(&self.index,
            name,
            if logical.is_some() { "sparse" } else { "file" },
            Some(&content),
            logical.unwrap_or(size),
            &meta(info),
            None,
            searchable,
        )
    }

    /// Pack the file, symlink or special file at `path` as `name`. When it cannot be read
    /// (a mode that refuses the packer, a disk that fails it) nothing of it is packed and
    /// the error is returned, for the version's `unreadable` list.
    fn leaf(&mut self, name: &str, path: &Path) -> Result<Option<io::Error>> {
        (self.progress)();
        let source = (|| {
            let reachable = runfolder::short(path)?;
            let info = fs::symlink_metadata(&reachable.path)?;
            let file = if info.is_file() { Some(read_regular(path)?) } else { None };
            let target = if info.is_symlink() { Some(fs::read_link(&reachable.path)?) } else { None };
            Ok::<_, io::Error>((info, file, target))
        })();
        let (info, file, target) = match source {
            Ok(source) => source,
            Err(err) => return Ok(Some(err)),
        };
        if let Some(file) = file {
            return self.file(name, path, &info, file).map(|()| None);
        }
        let body = match target {
            Some(target) => EntryBody::Link(runfolder::archive_name(&target)), None => EntryBody::Special,
        };
        let mut metadata = meta(&info);
        if matches!(body, EntryBody::Link(_)) { metadata.mode = None; }
        let entry = PackedEntry { meta: metadata, body };
        let entry = self.version.insert(name, entry)?;
        Self::index_file(&self.index, name, entry.kind(), None, 0, &metadata, entry.target(), None)?;
        Ok(None)
    }

    fn inherited(&mut self, path: &str, entry: &PackedEntry, prior: &Previous) -> Result<()> {
        let size = entry.size().and_then(|n| n.as_u64()).unwrap_or(0);
        let content = match &entry.body {
            EntryBody::File { sha256, stored, .. } => Some(Content { sha256: sha256.clone(), size: stored.as_ref().and_then(|n| n.as_u64()).unwrap_or(size) }),
            _ => None,
        };
        let text = if entry.kind() == "file" && size <= TEXT_LIMIT && !path.starts_with("requests/") {
            let bytes = prior.archive.read(path)?;
            (!bytes.contains(&0)).then(|| String::from_utf8(bytes).ok()).flatten()
        } else {
            None
        };
        self.version.inherit(path, entry, prior, self.progress)?;
        self.logical += size;
        Self::index_file(&self.index, path, entry.kind(), content.as_ref(), size, &entry.meta, entry.target(), text.as_deref())
    }

    fn record(&mut self, path: &str, value: &Value) -> Result<()> {
        let bytes = json::write(value, true, false, false).into_bytes();
        self.bytes(path, &bytes)
    }

    fn bytes(&mut self, path: &str, bytes: &[u8]) -> Result<()> {
        self.derived(path, &mut &*bytes, bytes.len() as u64)
    }

    pub fn derived(&mut self, path: &str, input: &mut impl Read, size: u64) -> Result<()> {
        self.version.add_file(
            path,
            input,
            size,
            None,
            true,
            Metadata {
                mode: Some(0o644),
                mtime_ns: Some(wall_time_ns()),
            },
            self.progress,
        )?;
        Ok(())
    }

    fn vm_files(&mut self, vm: &str, image: &Path, unreadable: &mut Vec<(String, String)>) -> Result<usize> {
        let prefix = layout::vm_files(vm);
        let mut disk = match ChangedFiles::open(image) {
            Ok(disk) => disk,
            Err(error) => {
                unreadable.push((prefix, error.to_string()));
                return Ok(0);
            }
        };
        let mut count = 0;
        let mut buffer = vec![0; 1 << 20];
        while let Some(change) = disk.next() {
            self.pulse();
            let relative = runfolder::archive_name(&change.path);
            let path = if relative.is_empty() {
                prefix.clone()
            } else {
                format!("{prefix}/{relative}")
            };
            let metadata = Metadata {
                mode: Some(change.mode),
                mtime_ns: Some(change.mtime_ns),
            };
            if let Kind::File(inode) = change.kind {
                // Read before adding any extent to the version. A corrupt guest disk can
                // leave an unreadable file but cannot leave half an entry in the archive.
                let mut file = self.scratch()?;
                let mut reader = disk.file(&inode);
                let mut read_error = None;
                let mut text = Vec::new();
                loop {
                    self.pulse();
                    let bytes = match reader.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(n) => &buffer[..n],
                        Err(err) => {
                            read_error = Some(err.to_string());
                            break;
                        }
                    };
                    if bytes.iter().all(|byte| *byte == 0) {
                        file.seek(io::SeekFrom::Current(bytes.len() as i64))
                            .map_err(Error::from_io)?;
                    } else {
                        file.write_all(bytes).map_err(Error::from_io)?;
                    }
                    if inode.st_size <= TEXT_LIMIT {
                        text.extend_from_slice(bytes);
                    }
                }
                if let Some(error) = read_error {
                    unreadable.push((path, error));
                    continue;
                }
                file.set_len(inode.st_size).map_err(Error::from_io)?;
                file.rewind().map_err(Error::from_io)?;
                let content = self.version.add_file(
                    &path,
                    &mut file,
                    inode.st_size,
                    None,
                    true,
                    metadata,
                    self.progress,
                )?;
                let searchable = (inode.st_size <= TEXT_LIMIT && !text.contains(&0))
                    .then(|| std::str::from_utf8(&text).ok())
                    .flatten();
                Self::index_file(&self.index,
                    &path,
                    "file",
                    Some(&content),
                    inode.st_size,
                    &metadata,
                    None,
                    searchable,
                )?;
                self.logical += inode.st_size;
            } else {
                let body = match change.kind {
                    Kind::Link(target) => {
                        EntryBody::Link(runfolder::archive_name(Path::new(&target)))
                    }
                    Kind::Deleted => EntryBody::Deleted,
                    Kind::Opaque => EntryBody::Opaque,
                    Kind::Special => EntryBody::Special,
                    Kind::Unreadable(error) => {
                        unreadable.push((path, error));
                        continue;
                    }
                    Kind::File(_) => unreachable!(),
                };
                let entry = PackedEntry { meta: metadata, body };
                let entry = self.version.insert(&path, entry)?;
                Self::index_file(&self.index, &path, entry.kind(), None, 0, &metadata, entry.target(), None)?;
            }
            count += 1;
        }
        Ok(count)
    }

    fn disk(&mut self, vm: &str, source: &Path, workers: u32) -> Result<Value> {
        let file = read_regular(source).map_err(|err| os_error(err, source))?;
        let captured = Sparse::scan(&file).map_err(|err| os_error(err, source))?;
        let info = file.metadata().map_err(|err| os_error(err, source))?;
        let mut result = self.scratch()?;
        {
            let mut encoder = zstd::stream::write::Encoder::new(&mut result, 3)
                .map_err(|err| os_error(err, source))?;
            if workers > 1 {
                encoder
                    .multithread(workers - 1)
                    .map_err(|err| os_error(err, source))?;
            }
            encoder
                .write_all(&captured.header()?)
                .map_err(|err| os_error(err, source))?;
            captured
                .payload(&file, &mut encoder, self.progress)
                .map_err(|err| os_error(err, source))?;
            encoder.finish().map_err(|err| os_error(err, source))?;
        }
        let bytes = result
            .metadata()
            .map_err(|err| os_error(err, source))?
            .len();
        result.rewind().map_err(|err| os_error(err, source))?;
        let name = layout::disk(vm);
        let content = self.version.add_file(
            &name,
            &mut result,
            bytes,
            None,
            false,
            Metadata::default(),
            self.progress,
        )?;
        self.logical += bytes;
        Ok(json!({
            "path": name,
            "source": source.file_name().unwrap_or_default().to_string_lossy(),
            "source_size": info.len(),
            "source_mtime": meta(&info).mtime_ns.unwrap_or(0),
            "logical_bytes": captured.size,
            "allocated_bytes": captured.allocated(),
            "extents": captured.ranges.len(),
            "bytes": bytes,
            "sha256": content.sha256,
        }))
    }
}

fn subdirs(root: &Path) -> Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(os_error(err, root)),
    };
    let mut dirs = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|err| os_error(err, root))?;
        if entry
            .file_type()
            .map_err(|err| os_error(err, &entry.path()))?
            .is_dir()
        {
            dirs.push(entry.path());
        }
    }
    dirs.sort();
    Ok(dirs)
}

fn agents(root: &Path, models: &Value) -> Result<Value> {
    let empty = json!({});
    let profiles = models.get("agents").unwrap_or(&empty);
    let bindings = models.get("bindings").unwrap_or(&empty);
    let mut rows = Vec::new();
    for instance in run_layout::instances(root) {
        let data = instance.record;
        let pins = data.get("pins").unwrap_or(&empty);
        let props = data.get("props").unwrap_or(&empty);
        // Fleet agents have a home_vm prop even when they run without a VM.
        let role = if props.get("home_vm").is_some() {
            "agent"
        } else {
            "service"
        };
        let vm = get(props, "home_vm")?;
        let binding = get(&data, "model")?;
        let mut profile = get(profiles, &instance.name)?;
        if !truthy(&profile) && truthy(&binding) {
            profile = match &binding {
                Value::String(name) => get(bindings, name)?,
                _ => Value::Null,
            };
        }
        rows.push(json!({
            "id": instance.name,
            "dir": instance.dir,
            "role": role,
            "vm": vm,
            "model": binding,
            "profile": profile,
            "app": get(pins, "app")?,
            "model_pin": get(pins, "model")?,
            "tokenizer": get(pins, "tokenizer")?,
        }));
    }
    Ok(Value::Array(rows))
}

pub struct Analysis {
    pub tokenizers: Value,
    pub models: Value,
}

fn vm_disk(dir: &Path) -> Option<PathBuf> {
    ["root.ext4", "upper.ext4"]
        .iter()
        .map(|name| dir.join(name))
        .find(|source| source.symlink_metadata().is_ok_and(|info| info.is_file()))
}

pub fn pack(
    root: &Path,
    out: &Path,
    options: &Options<'_>,
    progress: &dyn Fn(),
    analyze: impl FnOnce(&mut Pack<'_>, &Path, &mut Value, &mut Value, &mut Value) -> Result<Analysis>,
) -> Result<Value> {
    let started = Instant::now();
    let root = root.canonicalize().map_err(|err| os_error(err, root))?;
    if !root.join("agents").is_dir() {
        return Err(Error::new(
            "DataError",
            format!("{} is not a run folder (no agents/)", root.display()),
        ));
    }
    if out.exists() {
        return Err(Error::new(
            "DataError",
            format!("{} already exists", out.display()),
        ));
    }
    let parent = out.parent().unwrap_or(Path::new("."));
    let work = tempfile::Builder::new()
        // Its process id names it: a packer that is called off removes its own.
        .prefix(&format!(".run-pack-{}-", std::process::id()))
        .tempdir_in(parent)
        .map_err(|err| os_error(err, parent))?;
    let version = work.path().join("version");
    fs::create_dir(&version).map_err(|err| os_error(err, &version))?;
    let mut paths = vec![root.as_path()];
    paths.extend(options.source);
    let hosts =
        runfolder::HostPaths::new(&paths, options.node_root).map_err(|err| os_error(err, &root))?;
    let mut inventory = inventory(&root, &hosts)?;
    let index = work.path().join("index.sqlite");
    let models = read_record(&root.join("runtime/models.json"));
    let mut writer = Pack {
        version: Version::new(&version)?,
        staging: work.path(),
        index: Connection::open(&index).map_err(store::sql_error)?,
        hosts,
        profiles: models["profiles"].as_object(),
        agent_profiles: models["agents"].as_object(),
        owners: run_layout::instances(&root)
            .into_iter()
            .flat_map(|i| {
                let captures = run_layout::captures_rel(&root, &i.name);
                [(i.dir, i.name.clone()), (captures, i.name)]
            })
            .collect(),
        rewritten: Default::default(),
        reduced: Default::default(),
        logical: 0,
        progress,
    };
    // Throwaway staging index built in one transaction inside a private temp dir and copied
    // into the archive once committed; disable per-page journal/fsync overhead during build.
    writer
        .index
        .execute_batch("PRAGMA synchronous=OFF; PRAGMA journal_mode=MEMORY; PRAGMA temp_store=MEMORY;")
        .map_err(store::sql_error)?;
    writer
        .index
        .execute_batch(store::SCHEMA)
        .map_err(store::sql_error)?;
    writer
        .index
        .execute_batch("BEGIN")
        .map_err(store::sql_error)?;
    let current = read_record(&root.join("current.json"));
    let id = current.get("name").cloned().unwrap_or_else(|| Value::from(root.file_name().unwrap_or_default().to_string_lossy()));
    let vm_dirs = subdirs(&root.join("vms"))?;
    let disks = if options.disks {
        vm_dirs
            .iter()
            .filter_map(|dir| {
                Some((
                    dir.file_name()?.to_string_lossy().into_owned(),
                    vm_disk(dir)?,
                ))
            })
            .collect()
    } else {
        BTreeMap::new()
    };
    let reuse = options.previous.and_then(|root| {
        match Previous::open(root, &id).and_then(|previous| {
            previous
                .map(|p| {
                    p.plan(&inventory.files, &disks, options.vm_files, progress)
                        .map(|plan| (p, plan))
                })
                .transpose()
        }) {
            Ok(reuse) => reuse,
            Err(error) => {
                eprintln!(
                    "could not use previous run version {}: {error}",
                    root.display()
                );
                None
            }
        }
    });
    let mut reused_files = 0;
    for (name, path) in &inventory.files {
        if let Some((prior, entry)) = reuse
            .as_ref()
            .and_then(|(prior, plan)| Some((prior, plan.files.get(name)?)))
        {
            writer.inherited(name, entry, prior)?;
            reused_files += 1;
        } else {
            if let Some(err) = writer.leaf(name, path)? {
                inventory.unreadable.push((name.clone(), writer.hosts.hide_text(&err.to_string())));
            }
        }
    }
    let field = |name: &str| current.get(name).cloned().unwrap_or_default();
    let mut run = json!({
        "id": id,
        "name": options.name.map_or_else(|| id.clone(), Value::from),
        "created": field("created"),
        "first_call": null,
        "last_call": null,
        "active_seconds": field("active_seconds"),
        "phase_at_pack": field("phase"),
    });
    let mut agents = agents(&root, &models)?;
    let mut vms = Vec::new();
    let mut workers = 1;
    for dir in vm_dirs {
        let vm = dir.file_name().unwrap_or_default().to_string_lossy();
        if let Some((prior, earlier)) = reuse
            .as_ref()
            .and_then(|(prior, plan)| Some((prior, plan.vms.get(vm.as_ref())?)))
        {
            writer.version.inherit(&layout::disk(&vm), &earlier.disk, prior, progress)?;
            let size = earlier.disk.size().ok_or_else(|| Error::new("MissingKey", "'size'"))?;
            writer.logical += size.as_u64().unwrap_or(0);
            for (path, file) in &earlier.files {
                writer.inherited(path, file, prior)?;
            }
            let mut record = earlier.record.clone();
            record["reused"] = true.into();
            if !options.vm_files {
                record["changed_files"] = Value::Null;
            }
            vms.push(record);
            continue;
        }
        let image = vm_disk(&dir);
        let changed = image
            .as_deref()
            .filter(|_| options.vm_files)
            .map(|image| writer.vm_files(&vm, image, &mut inventory.unreadable))
            .transpose()?;
        let disk = if let Some(source) = image.as_deref().filter(|_| options.disks) {
            workers = options.workers.max(1);
            Some(writer.disk(&vm, source, workers)?)
        } else {
            None
        };
        let preparation = read_record(&dir.join("disk-preparation.json"));
        let image = preparation
            .get("lower")
            .and_then(Value::as_str)
            .and_then(|path| Path::new(path).parent())
            .map(|path| read_record(&path.join("image.json")))
            .unwrap_or_else(|| json!({}));
        vms.push(json!({
            "id": vm,
            "disk_model": preparation.get("model").cloned().unwrap_or_default(),
            "base_image": image.get("tag").cloned().unwrap_or_default(),
            "changed_files": changed,
            "disk": disk,
        }));
    }
    writer.record(layout::OWNERS, &json!({"tops":inventory.tops, "exceptions":inventory.exceptions, "empty":inventory.empty}))?;
    let restore = json!({"rewritten": writer.rewritten, "replies": writer.reduced});
    writer.record(layout::RESTORE, &restore)?;
    writer.bytes(
        layout::SUMMARY,
        format!(
            "# {}\n\nAgents: {}\nVMs: {}\n",
            text(&run["name"]),
            agents.as_array().map_or(0, Vec::len),
            vms.len()
        )
        .as_bytes(),
    )?;
    writer
        .index
        .execute(
            "INSERT INTO meta VALUES('format',?), ('run',?)",
            params![FORMAT, text(&id)],
        )
        .map_err(store::sql_error)?;
    inventory.unreadable.sort_by(|a, b| a.0.cmp(&b.0));
    let objects: u64 = writer
        .index
        .query_row("SELECT COUNT(*) FROM objects", [], |row| row.get(0))
        .map_err(store::sql_error)?;
    let mut totals = json!({
        "agents": agents.as_array().map_or(0, Vec::len),
        "vms": vms.len(),
        "calls": 0,
        "entries": writer.version.entry_count() + 2,
        "logical_bytes": writer.logical,
        "unique_objects": objects,
        "unreadable": inventory.unreadable.len(),
        "reused_files": reused_files,
        "input_tokens": 0,
        "cached_tokens": 0,
        "output_tokens": 0,
        "cost_microdollars": 0,
    });
    let analysis = analyze(&mut writer, &root, &mut agents, &mut run, &mut totals)?;
    writer
        .index
        .execute_batch("COMMIT")
        .map_err(store::sql_error)?;
    totals["entries"] = (writer.version.entry_count() + 2).into();
    let mut record = json!({
        "format": FORMAT,
        "run": run,
        "agents": agents,
        "vms": vms,
        "tokenizers": analysis.tokenizers,
        "models": analysis.models,
        "totals": totals,
        "unreadable": inventory.unreadable.iter().map(|(path, error)| json!({"path":path, "error":error})).collect::<Vec<_>>(),
        "packing": {
            "packed_at": wall_time(),
            "seconds": {"total": started.elapsed().as_secs_f64()},
            "workers": workers,
        },
    });
    writer.record(layout::RUN, &record)?;
    let mut binary = read_regular(&index).map_err(|err| os_error(err, &index))?;
    let size = binary
        .metadata()
        .map_err(|err| os_error(err, &index))?
        .len();
    writer.version.add_file(
        layout::INDEX,
        &mut binary,
        size,
        None,
        false,
        Metadata::default(),
        progress,
    )?;
    drop(writer.index);
    let written = writer.version.finish()?;
    fs::rename(&version, out).map_err(|err| os_error(err, out))?;
    pack::sync_directory(parent)?;
    // The returned record also says what the version holds once written.
    record["totals"]["entries"] = written.entries.into();
    record["totals"]["stored_bytes"] = written.stored.into();
    record["digest"] = written.digest.into();
    record["blobs"] = written.blobs.into();
    record["stored"] = written.stored.into();
    record["new_blobs"] = written.new_blobs.into();
    Ok(record)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{reader::Archive, restore, seal};
    use std::os::unix::fs::FileExt;

    #[test]
    fn packs_changed_files_from_ext4_without_mounting_the_disk() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("run");
        let overlay = parent.path().join("overlay");
        for path in [
            root.join("agents"),
            root.join("vms/worker"),
            overlay.join("root/etc"),
            overlay.join("work"),
        ] {
            fs::create_dir_all(path).unwrap();
        }
        fs::write(
            overlay.join("root/etc/qualification.txt"),
            b"ext4 qualification",
        )
        .unwrap();
        fs::write(overlay.join("work/excluded.txt"), b"overlay work file").unwrap();
        std::os::unix::fs::symlink("/guest-only/path", overlay.join("root/target")).unwrap();
        let disk = root.join("vms/worker/upper.ext4");
        let image = File::create(&disk).unwrap();
        image.set_len(16 << 20).unwrap();
        let made = std::process::Command::new("mke2fs")
            .args(["-q", "-F", "-t", "ext4", "-d"])
            .arg(&overlay)
            .arg(&disk)
            .output()
            .unwrap();
        assert!(
            made.status.success(),
            "{}",
            String::from_utf8_lossy(&made.stderr)
        );
        let path = parent.path().join("archive");
        pack(
            &root,
            &path,
            &Options::default(),
            &|| {},
            |_, _, _, _, _| {
                Ok(Analysis {
                    tokenizers: json!({}),
                    models: json!({}),
                })
            },
        )
        .unwrap();
        let archive = Archive::open_local(&path).unwrap();
        let prefix = layout::vm_files("worker");
        assert_eq!(
            archive
                .read(&format!("{prefix}/etc/qualification.txt"))
                .unwrap(),
            b"ext4 qualification"
        );
        let link = archive.require(&format!("{prefix}/target")).unwrap();
        assert_eq!(link["target"], "/guest-only/path");
        assert!(archive.reader
            .stat(&format!("{prefix}/work/excluded.txt"))
            .unwrap()
            .is_none());
        let manifest = archive.manifest().unwrap();
        assert_eq!(manifest["vms"][0]["changed_files"], 2);
    }

    #[test]
    fn reuses_a_sealed_stop_without_retaining_removed_files() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("run");
        for dir in ["agents", "volumes/shared", "vms/worker"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(
            root.join("current.json"),
            br#"{"name":"test-fleet","phase":"stopped"}"#,
        )
        .unwrap();
        let mut seed = 9u64;
        let stable = (0..4096)
            .map(|_| {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                b'a' + ((seed >> 32) % 26) as u8
            })
            .collect::<Vec<_>>();
        fs::write(root.join("volumes/shared/kept.txt"), &stable).unwrap();
        fs::write(root.join("volumes/shared/removed.txt"), b"gone").unwrap();
        let disk = root.join("vms/worker/upper.ext4");
        let mut file = File::create(&disk).unwrap();
        file.write_all(b"sparse guest disk").unwrap();
        file.set_len(16 << 20).unwrap();
        let first = parent.path().join("1");
        let analyze = |_: &mut Pack<'_>, _: &Path, _: &mut Value, _: &mut Value, _: &mut Value| {
            Ok(Analysis {
                tokenizers: json!({}),
                models: json!({}),
            })
        };
        pack(
            &root,
            &first,
            &Options {
                disks: true,
                vm_files: false,
                ..Options::default()
            },
            &|| {},
            analyze,
        )
        .unwrap();
        let verified = seal::seal(&first, None, 2, None).unwrap();
        fs::write(
            parent.path().join("1.seal.json"),
            json::write(&verified, true, false, false),
        )
        .unwrap();
        fs::remove_file(root.join("volumes/shared/removed.txt")).unwrap();
        let second = parent.path().join("2");
        let result = pack(
            &root,
            &second,
            &Options {
                disks: true,
                vm_files: false,
                previous: Some(&first),
                ..Options::default()
            },
            &|| {},
            analyze,
        )
        .unwrap();
        let archive = Archive::open_local(&second).unwrap();
        assert_eq!(result["totals"]["reused_files"], 1);
        assert_eq!(archive.read("volumes/shared/kept.txt").unwrap(), stable);
        assert!(archive.reader.stat("volumes/shared/removed.txt").unwrap().is_none());
        let manifest = archive.manifest().unwrap();
        assert_eq!(manifest["vms"][0]["reused"], true);
        let raw = archive.require(&layout::disk("worker")).unwrap();
        let blob = &archive.reader.blobs[raw["data"][0][0].as_u64().unwrap() as usize];
        let digest = &blob.sha256;
        assert_eq!(
            first.join("blobs").join(&digest).metadata().unwrap().ino(),
            second.join("blobs").join(&digest).metadata().unwrap().ino()
        );
        assert!(!result["new_blobs"].as_array().unwrap().contains(&Value::from(digest.as_str())));
        seal::seal(&second, None, 2, None).unwrap();
    }

    #[test]
    fn packs_a_run_with_searchable_files_a_redacted_record_and_a_disk() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("original");
        for folder in [
            "agents/worker",
            "network/proxy-ca",
            "volumes/shared/empty",
            "vms/worker",
        ] {
            fs::create_dir_all(root.join(folder)).unwrap();
        }
        fs::write(
            root.join("volumes/shared/result.txt"),
            b"migrate native result\n",
        )
        .unwrap();
        fs::write(
            root.join("network/proxy-ca/private.pem"),
            b"hidden material",
        )
        .unwrap();
        fs::write(
            root.join("agents/worker/agent.json"),
            br#"{"id":"worker","props":{"home_vm":"worker"}}"#,
        )
        .unwrap();
        fs::write(
            root.join("current.json"),
            format!(r#"{{"name":"trial","workspace":"{}"}}"#, root.display()),
        )
        .unwrap();
        let image = File::create(root.join("vms/worker/upper.ext4")).unwrap();
        image.set_len(8 << 20).unwrap();
        image.write_all_at(&vec![42; 6 << 20], 0).unwrap();
        image.write_all_at(b"guest", 2048).unwrap();

        let path = parent.path().join("archive");
        let result = pack(
            &root,
            &path,
            &Options {
                disks: true,
                workers: 3,
                ..Options::default()
            },
            &|| {},
            |_, _, _, _, _| {
                Ok(Analysis {
                    tokenizers: json!({}),
                    models: json!({}),
                })
            },
        )
        .unwrap();
        assert_eq!(result["packing"]["workers"], 3);
        let sealed = seal::seal(&path, None, 2, None).unwrap();
        assert_eq!(sealed["digest"], result["digest"]);
        let archive = Archive::open_local(&path).unwrap();
        assert!(!archive
            .reader
            .entry("network/proxy-ca/private.pem")
            .unwrap()
            .is_some());
        let record = archive.reader.require("current.json").unwrap();
        let bytes = archive.reader.read(&record, None).unwrap();
        assert!(std::str::from_utf8(&bytes).unwrap().contains("<run>"));
        assert!(
            archive
                .with_db(|db| {
                    db.query_row(
                        "SELECT count(*) FROM text WHERE text MATCH 'mig'",
                        [],
                        |row| row.get::<_, u32>(0),
                    )
                    .map_err(store::sql_error)
                })
                .unwrap()
                > 0
        );
        // Its files come back as a dataset mount gives them (`restore::materialize`).
        let target = parent.path().join("restored");
        fs::create_dir_all(&target).unwrap();
        let entries = archive.reader.entries("").collect::<Result<Vec<_>>>().unwrap();
        restore::materialize(&restore::Direct, &archive.reader, &target, &entries, &restore::Options::default()).unwrap();
        assert_eq!(
            fs::read(target.join("volumes/shared/result.txt")).unwrap(),
            b"migrate native result\n"
        );
    }

    /// Every name a Linux filesystem allows in a run folder: a newline, quotes and
    /// brackets, a leading dash, bytes that are not UTF-8, a backslash that looks like an
    /// escape, 255 bytes.
    pub(crate) fn awkward_names() -> Vec<std::ffi::OsString> {
        use std::os::unix::ffi::OsStringExt;
        let mut names: Vec<Vec<u8>> = vec![
            b"print(\"a\", [1, 2])\nreturn {'b': (3,)}\n".to_vec(),
            b"\n".to_vec(),
            b"-rf".to_vec(),
            b"tab\there".to_vec(),
            b"cr\rhere".to_vec(),
            b"\xff\xfe not utf-8".to_vec(),
            b"looks escaped \\x41".to_vec(),
            b"back\\slash".to_vec(),
            b"quote\"s and 'single'".to_vec(),
            vec![b'n'; 255],
        ];
        names.push("unicode \u{2028} line separator".as_bytes().to_vec());
        names.into_iter().map(std::ffi::OsString::from_vec).collect()
    }

    fn analyze(_: &mut Pack<'_>, _: &Path, _: &mut Value, _: &mut Value, _: &mut Value) -> Result<Analysis> {
        Ok(Analysis { tokenizers: json!({}), models: json!({}) })
    }

    #[test]
    fn duplicate_leaf_reports_the_version_error_before_indexing() {
        let tmp = tempfile::tempdir().unwrap();
        let run = tmp.path().join("run");
        fs::create_dir_all(run.join("agents")).unwrap();
        std::os::unix::fs::symlink("missing", run.join("link")).unwrap();
        let err = pack(&run, &tmp.path().join("archive"), &Options::default(), &|| {}, |writer, root, _, _, _| {
            writer.leaf("link", &root.join("link"))?;
            Ok(Analysis { tokenizers: json!({}), models: json!({}) })
        }).unwrap_err();
        assert_eq!((err.kind, err.message.as_str()), ("DataError", r#"run version repeats path "link""#));
    }

    #[test]
    fn a_reused_disk_without_size_reports_the_missing_key() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("run");
        fs::create_dir_all(root.join("agents")).unwrap();
        fs::create_dir_all(root.join("vms/worker")).unwrap();
        let disk = root.join("vms/worker/upper.ext4");
        fs::write(&disk, b"disk").unwrap();
        let info = fs::metadata(disk).unwrap();
        let run = json!({"run":{"id":"run"},"vms":[{"id":"worker","disk":{"source":"upper.ext4",
            "source_size":info.len(),"source_mtime":meta(&info).mtime_ns}}]}).to_string();
        let prior = tmp.path().join("prior");
        fs::create_dir(&prior).unwrap();
        let mut version = Version::new(&prior).unwrap();
        version.add_file(layout::RUN, &mut run.as_bytes(), run.len() as u64, None, false, Metadata::default(), || {}).unwrap();
        version.insert(&layout::disk("worker"), PackedEntry { meta: Metadata::default(), body: EntryBody::Link("disk".into()) }).unwrap();
        version.finish().unwrap();

        let options = Options { disks: true, vm_files: false, previous: Some(&prior), ..Options::default() };
        let result = pack(&root, &tmp.path().join("next"), &options, &|| {}, |_, _, _, _, _| {
            Ok(Analysis { tokenizers: json!({}), models: json!({}) })
        }).unwrap_err();
        assert_eq!((result.kind, result.message.as_str()), ("MissingKey", "'size'"));
    }

    #[test]
    fn inherited_extent_outside_previous_blob_table_returns_data_error() {
        let tmp = tempfile::tempdir().unwrap();
        let run = tmp.path().join("run");
        fs::create_dir_all(run.join("agents")).unwrap();
        let path = tmp.path().join("archive");
        pack(&run, &path, &Options::default(), &|| {}, analyze).unwrap();
        let previous = Previous { root: path.clone(), archive: Archive::open_local(&path).unwrap(), sealed: false };
        let n = previous.archive.reader.blobs.len();
        let entry = PackedEntry::parse(&json!({"size":1,"sha256":"digest","data":[[n,0,1]]}), n+1).unwrap();
        let stage = tmp.path().join("stage");
        fs::create_dir(&stage).unwrap();
        let mut version = Version::new(&stage).unwrap();
        let err = version.inherit("f", &entry, &previous, &|| {}).unwrap_err();
        assert_eq!((err.kind, err.message.as_str()), ("DataError", "previous archive references an unknown blob"));
    }

    #[test]
    fn every_name_a_filesystem_allows_is_packed_restored_and_covered() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("run");
        let work = root.join("volumes/shared/vms/worker-0103/work");
        fs::create_dir_all(root.join("agents")).unwrap();
        fs::create_dir_all(&work).unwrap();
        fs::write(root.join("current.json"), br#"{"name":"names","phase":"stopped"}"#).unwrap();
        for (n, name) in awkward_names().iter().enumerate() {
            fs::write(work.join(name), format!("file {n}")).unwrap();
            fs::create_dir_all(work.join("dirs").join(name)).unwrap();
            fs::write(work.join("dirs").join(name).join(name), format!("nested {n}")).unwrap();
        }
        let path = parent.path().join("archive");
        pack(&root, &path, &Options::default(), &|| {}, analyze).unwrap();
        let archive = Archive::open_local(&path).unwrap();

        let restored = parent.path().join("restored");
        fs::create_dir_all(&restored).unwrap();
        let entries = archive.reader.entries("").collect::<Result<Vec<_>>>().unwrap();
        restore::materialize(&restore::Direct, &archive.reader, &restored, &entries, &restore::Options::default()).unwrap();
        let listing = |top: &Path| {
            let mut found = Vec::new();
            runfolder::walk(top, &mut |p, e| panic!("{}: {e}", p.display()), &mut |dir, _, names| {
                for name in names {
                    let path = dir.join(name);
                    found.push((path.strip_prefix(top).unwrap().to_owned(), fs::read(&path).unwrap()));
                }
                Ok(())
            })
            .unwrap();
            found.sort();
            found
        };
        let (original, copy) = (listing(&work), listing(&restored.join("volumes/shared/vms/worker-0103/work")));
        assert_eq!(original.len(), 2 * awkward_names().len());
        let missing: Vec<_> = original.iter().filter(|f| !copy.contains(f)).collect();
        let extra: Vec<_> = copy.iter().filter(|f| !original.contains(f)).collect();
        assert_eq!((missing, extra), (vec![], vec![]));

        let (problems, _, checked) =
            restore::covered(&archive.reader, &root, &[PathBuf::from("volumes")], None).unwrap();
        assert_eq!(problems, Vec::<String>::new());
        assert_eq!(checked, original.len());

        // The next stop reuses the sealed one.
        let verified = seal::seal(&path, None, 2, None).unwrap();
        fs::write(parent.path().join("archive.seal.json"), json::write(&verified, true, false, false)).unwrap();
        let second = parent.path().join("second");
        pack(&root, &second, &Options { previous: Some(&path), ..Options::default() }, &|| {}, analyze).unwrap();
        seal::seal(&second, None, 2, None).unwrap();
        let archive = Archive::open_local(&second).unwrap();
        let (problems, _, _) = restore::covered(&archive.reader, &root, &[PathBuf::from("volumes")], None).unwrap();
        assert_eq!(problems, Vec::<String>::new());
    }

    #[test]
    fn skips_writable_volumes_marked_archive_false() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("run");
        for dir in ["agents", "volumes/shared", "volumes/scratch"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(root.join("current.json"), br#"{"name":"scratch-test","phase":"stopped"}"#).unwrap();
        fs::write(
            root.join("volumes.json"),
            br#"{"volumes":[{"name":"shared","archive":true},{"name":"scratch","archive":false}]}"#,
        )
        .unwrap();
        fs::write(root.join("volumes/shared/keep.txt"), b"keep me").unwrap();
        fs::write(root.join("volumes/scratch/temp.bin"), b"do not archive").unwrap();
        let out = parent.path().join("archive");
        pack(&root, &out, &Options::default(), &|| {}, analyze).unwrap();
        let archive = Archive::open_local(&out).unwrap();
        assert_eq!(archive.read("volumes/shared/keep.txt").unwrap(), b"keep me");
        assert!(archive.reader.stat("volumes/scratch/temp.bin").unwrap().is_none());
    }
}
