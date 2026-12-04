//! Reuse unchanged entries from an earlier stop of this run.

use crate::{layout, reader::Archive, replies, runfolder, seal};
use multiplet_spec::datasets::LocalBlobs;
use crate::{is_int, key, text, pack::PackedEntry};
use multiplet_spec::Result;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub(crate) struct Previous {
    pub root: PathBuf,
    pub archive: Archive<LocalBlobs>,
    pub sealed: bool,
}

pub(crate) struct Vm {
    pub record: Value,
    pub disk: PackedEntry,
    pub files: Vec<(String, PackedEntry)>,
}

impl Vm {
    fn entries(&self) -> impl Iterator<Item = &PackedEntry> {
        std::iter::once(&self.disk).chain(self.files.iter().map(|(_, e)| e))
    }
}

#[derive(Default)]
pub(crate) struct Plan {
    pub files: BTreeMap<String, PackedEntry>,
    pub vms: BTreeMap<String, Vm>,
}

fn mtime(info: &fs::Metadata) -> i128 {
    i128::from(info.mtime()) * 1_000_000_000 + i128::from(info.mtime_nsec())
}

impl Previous {
    pub fn open(root: &Path, run_id: &Value) -> Result<Option<Self>> {
        let archive = Archive::open_local(root)?;
        let record = archive.manifest()?;
        if key(key(&record, "run")?, "id")? != run_id {
            return Ok(None);
        }
        let mut name = root.as_os_str().to_owned();
        name.push(".seal.json");
        let seal_path = PathBuf::from(name);
        let sealed = seal_path
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() < 64 << 20)
            && fs::read(&seal_path)
                .ok()
                .and_then(|bytes| multiplet_spec::json::parse(&bytes).ok())
                .is_some_and(|value| {
                    value.get("format").is_some_and(|f| f == seal::FORMAT)
                        && value.get("digest").map(text).as_ref() == archive.digest.as_ref()
                });
        Ok(Some(Self {
            root: root.to_path_buf(),
            archive,
            sealed,
        }))
    }

    fn good_blobs(&self) -> Vec<bool> {
        self.archive
            .reader
            .blobs
            .iter()
            .map(|blob| {
                let path = self.root.join("blobs").join(&blob.sha256);
                path.symlink_metadata()
                    .is_ok_and(|info| info.is_file() && Some(info.len()) == blob.byte_len())
            })
            .collect()
    }

    pub fn plan(
        &self,
        paths: &[(String, PathBuf)],
        disks: &BTreeMap<String, PathBuf>,
        vm_files: bool,
        progress: &dyn Fn(),
    ) -> Result<Plan> {
        let mut plan = Plan::default();
        let good = self.good_blobs();
        let available = |entry: &PackedEntry| entry.extents().iter().all(|e| good.get(e.blob) == Some(&true));
        for (name, source) in paths {
            progress();
            if runfolder::rewritten(name) || replies::carries(name).is_some() {
                continue;
            }
            let Ok(source) = runfolder::short(source) else {
                continue;
            };
            let Ok(info) = source.path.symlink_metadata() else {
                continue;
            };
            if !info.is_file() {
                continue;
            }
            let Some(entry) = self.archive.reader.entry(name)? else {
                continue;
            };
            if !matches!(entry.get("kind").and_then(Value::as_str).unwrap_or("file"), "file" | "sparse")
                || !is_int(key(&entry, "size")?, info.len().into())
                || !entry.get("mtime").is_some_and(|m| is_int(m, mtime(&info)))
                || !entry.get("mode").is_some_and(|m| is_int(m, (info.mode() & 0o7777).into()))
            {
                continue;
            }
            let entry = PackedEntry::parse(&entry, good.len())?;
            if available(&entry) { plan.files.insert(name.clone(), entry); }
        }
        if !disks.is_empty() {
            for record in self
                .archive
                .manifest()?
                .get("vms")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
            {
                progress();
                let id = text(key(&record, "id")?);
                let Some(source) = disks.get(&id) else {
                    continue;
                };
                let info = match source.symlink_metadata() {
                    Ok(info) if info.is_file() => info,
                    _ => continue,
                };
                let disk = record.get("disk").cloned().unwrap_or_default();
                if !disk.is_object()
                    || !disk.get("source_size").is_some_and(|n| is_int(n, info.len().into()))
                    || !disk.get("source_mtime").is_some_and(|n| is_int(n, mtime(&info)))
                    || disk.get("source").and_then(Value::as_str) != Some(&*source.file_name().unwrap_or_default().to_string_lossy())
                    || (vm_files && record.get("changed_files").is_none_or(Value::is_null))
                {
                    continue;
                }
                let Some(disk_entry) = self.archive.reader.entry(&layout::disk(&id))? else {
                    continue;
                };
                let disk_entry = PackedEntry::parse(&disk_entry, good.len())?;
                if !available(&disk_entry) {
                    continue;
                }
                let mut files = Vec::new();
                if vm_files {
                    for item in self.archive.reader.entries(&layout::vm_files(&id)) {
                        let item = item?;
                        let path = text(key(&item, "path")?);
                        let item = PackedEntry::parse(&item, good.len())?;
                        if !available(&item) {
                            files.clear();
                            break;
                        }
                        files.push((path, item));
                    }
                    if !record.get("changed_files").is_some_and(|n| is_int(n, files.len() as i128)) {
                        continue;
                    }
                }
                plan.vms.insert(
                    id,
                    Vm {
                        record,
                        disk: disk_entry,
                        files,
                    },
                );
            }
        }
        let mut live = BTreeMap::<usize, u64>::new();
        let mut seen = BTreeSet::new();
        for entry in plan
            .files
            .values()
            .chain(plan.vms.values().flat_map(Vm::entries))
        {
            for e in entry.extents() {
                if seen.insert((e.blob, e.offset)) {
                    let bytes = live.entry(e.blob).or_default();
                    *bytes = bytes.saturating_add(e.length);
                }
            }
        }
        let mut thin = BTreeSet::new();
        for (blob, live) in live {
            let size = self.archive.reader.blobs[blob]
                .byte_len()
                .unwrap_or(u64::MAX);
            if live < size.div_ceil(2) {
                thin.insert(blob);
            }
        }
        let keep = |entry: &PackedEntry| entry.extents().iter().all(|e| !thin.contains(&e.blob));
        plan.files.retain(|_, entry| keep(entry));
        plan.vms.retain(|_, vm| vm.entries().all(keep));
        Ok(plan)
    }
}
