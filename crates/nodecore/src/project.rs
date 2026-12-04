//! A plain per-fleet directory with restartable, append-only history projection.
use crate::retention;
use kernel::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{Seek, Write};
use std::path::{Path, PathBuf};

pub const VOLUMES_FORMAT: &str = "multiplet-volumes/v1";
/// The format of a fleet's folder as `sync` writes it. A release that changes what the
/// folder holds raises it: a fleet's folder recorded current under another format
/// (`fleets.projected_format`, orchestration::projections) is published again.
pub const FOLDER_FORMAT: i64 = 1;

/// The run folder's policy record (`policy.json`), also frozen into driver requests.
pub use hostbase::hostops::{Policy, POLICY};

/// Append and fsync; the file's length after.
fn append(path: &Path, chunk: &[u8]) -> Result<u64> {
    let mut f = fs::OpenOptions::new().create(true).append(true).open(path).map_err(|e| Error::os(&e, Some(path)))?;
    f.write_all(chunk).and_then(|_| f.flush()).and_then(|_| f.sync_all()).and_then(|_| f.stream_position())
        .map_err(|e| Error::os(&e, Some(path)))
}
fn warn(msg: &str) -> Result<()> {
    let mut e = std::io::stderr().lock();
    writeln!(e, "{msg}").and_then(|_| e.flush()).map_err(Error::from)
}

/// One volume of a fleet spec (`multiplet_spec::fleet::volumes_of`).
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Volume {
    pub mount: String,
    #[serde(default, rename = "readOnly")]
    pub read_only: bool,
    #[serde(default)]
    pub archive: Value,
    #[serde(default)]
    pub scope: Value,
    #[serde(default)]
    pub seed: Option<Seed>,
}

/// The dataset version a volume is seeded from.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Seed {
    #[serde(default)]
    pub dataset: Value,
    #[serde(default)]
    pub digest: Option<String>,
    #[serde(default)]
    pub source: Option<Value>,
}

use crate::datasets::DatasetStatus;

/// Write `value` unless the file already holds exactly it.
fn write_changed(path: &Path, value: &impl Serialize) -> Result<()> {
    let text = kernel::json::canonical_text(value)? + "\n";
    if fs::read_to_string(path).ok().as_deref() != Some(text.as_str()) {
        kernel::fs::atomic_write(path, text.as_bytes())?
    }
    Ok(())
}

/// What a fleet's folder holds of its journal.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Projection {
    pub name: String,
    pub uid: String,
    pub path: PathBuf,
    pub history_sequence: i64,
    pub retention: &'static str,
    pub redaction: bool,
}

/// `history/projection.json`: the journal cursor and each derived log's length.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Checkpoint {
    pub cursor: i64,
    #[serde(default)]
    pub lengths: BTreeMap<String, u64>,
}

#[derive(Default, Deserialize)]
struct Reference {
    asset: Option<String>,
}

fn invalid(what: &str, e: serde_json::Error) -> Error {
    Error::invalid(format!("{what}: {e}"))
}

/// A message operation's frozen context, replaced by what identifies it (the full
/// context is the operation's), memoized by its digest.
fn message_context(raw: &str, memo: &mut HashMap<String, String>) -> Result<String> {
    let digest = format!("{:x}", Sha256::digest(raw.as_bytes()));
    if let Some(v) = memo.get(&digest) {
        return Ok(v.clone());
    }
    let context: Value = serde_json::from_str(raw).map_err(|e| invalid("message context", e))?;
    let summary = kernel::json::canonical_text(&json!({
        "generation": context.get("generation"), "fleet_uid": context.get("fleet_uid"), "context_sha256": digest,
    }))?;
    memo.insert(digest, summary.clone());
    Ok(summary)
}

/// One journal row as its history line: `sequence` and the record, its JSON-text fields parsed.
pub fn history_line(seq: i64, stream: &str, record: &str, contexts: &mut HashMap<String, String>) -> Result<String> {
    let mut record: Map<String, Value> = serde_json::from_str(record).map_err(|e| invalid("journal record", e))?;
    if stream == "operations" && record.get("kind").and_then(Value::as_str) == Some("message") {
        if let Some(raw) = record.get("context").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            let replaced = message_context(raw, contexts)?;
            record.insert("context".into(), replaced.into());
        }
    }
    for key in ["spec", "body", "data", "payload", "result", "context", "summary"] {
        if let Some(Value::String(raw)) = record.get(key) {
            let parsed = serde_json::from_str(raw).map_err(|e| invalid(&format!("journal record {key}"), e))?;
            record.insert(key.into(), parsed);
        }
    }
    record.insert("sequence".into(), json!(seq));
    kernel::json::canonical_text(&record)
}

fn file_len(path: &Path) -> Result<u64> {
    Ok(fs::metadata(path).map_err(|e| Error::os(&e, Some(path)))?.len())
}

/// What the projector reads of the node's database for one fleet.
pub trait Journal {
    /// How far the fleet's journal was retired, and the archive that holds those rows.
    fn retired(&self, fleet: &str) -> Result<Option<(i64, String)>>;
    /// The fleet's journal rows after `cursor`, oldest first, at most `limit`.
    fn changes(&self, fleet: &str, cursor: i64, limit: i64) -> Result<Vec<Change>>;
    /// The fleet's first document, as JSON text.
    fn launch(&self, fleet: &str) -> Result<Option<String>>;
}
pub use ::store::journal::Change;

impl Journal for crate::storage::Store {
    fn retired(&self, fleet: &str) -> Result<Option<(i64, String)>> {
        Ok(self.connect(|db| Ok(::store::retired::get(db, fleet)?))?.map(|retired| (retired.through, retired.source)))
    }
    fn changes(&self, fleet: &str, cursor: i64, limit: i64) -> Result<Vec<Change>> {
        Ok(self.connect(|db| Ok(::store::journal::after(db, fleet, cursor, limit)?))?)
    }
    fn launch(&self, fleet: &str) -> Result<Option<String>> {
        Ok(self.connect(|db| Ok(::store::revisions::document(db, fleet, 1)?))?)
    }
}

/// Project the fleet's journal into `<workspace>/history` (restartable: a short or
/// missing log is rebuilt, an uncommitted tail truncated) and write its current view,
/// launch spec, policy, volumes and input assets beside it.
pub fn sync(store: &dyn Journal, root: &Path, fleet: &crate::fleet_view::FleetView) -> Result<Projection> {
    let work = root.join(&fleet.workspace);
    kernel::fs::mkdirs(&work)?;
    let history = work.join("history");
    if let Err(e) = fs::create_dir(&history) {
        if !history.is_dir() {
            return Err(Error::os(&e, Some(&history)));
        }
    }
    let checkpoint = work.join(retention::CHECKPOINT);
    let mut state: Checkpoint = match fs::read(&checkpoint) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| invalid("history checkpoint", e))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Checkpoint::default(),
        Err(e) => return Err(Error::os(&e, Some(&checkpoint))),
    };
    // Truncated derived logs can be rebuilt from the journal, unless it was retired.
    let mut seen = BTreeMap::<String, i64>::new();
    let mut damaged = false;
    for (name, size) in &state.lengths {
        let p = history.join(name);
        if !p.exists() || file_len(&p)? < *size {
            damaged = true;
            break;
        }
    }
    if damaged || !checkpoint.exists() {
        if let Some((through, source)) = store.retired(&fleet.name)? {
            (state, seen) = recovered(&history, through)?;
            warn(&format!("history of {}: checkpoint missing or a file short; its journal through {through} was retired \
                              (archive {source} holds it): kept the files, appending newer rows", fleet.name))?;
        } else if damaged {
            state = Checkpoint::default();
        }
    }
    for entry in fs::read_dir(&history).into_iter().flatten().flatten() {
        let p = entry.path();
        let Some(name) = p.file_name().and_then(|n| n.to_str()).filter(|n| n.ends_with(".jsonl")) else { continue };
        let expected = state.lengths.get(name).copied().unwrap_or(0);
        if file_len(&p)? != expected {
            let stream = fs::OpenOptions::new().read(true).write(true).open(&p).map_err(|e| Error::os(&e, Some(&p)))?;
            stream.set_len(expected).map_err(|e| Error::os(&e, Some(&p)))?;
        }
    }
    loop {
        let batch = store.changes(&fleet.name, state.cursor, 1000)?;
        let Some(last) = batch.last().map(|change| change.seq) else { break };
        let mut chunks = BTreeMap::<String, Vec<u8>>::new();
        let mut contexts = HashMap::new();
        for change in &batch {
            let (seq, stream) = (change.seq, change.stream.as_str());
            let name = format!("{stream}.jsonl");
            if seq <= seen.get(&name).copied().unwrap_or(0) {
                continue;
            }
            let line = history_line(seq, stream, &change.record, &mut contexts)?;
            let buf = chunks.entry(name).or_default();
            buf.extend(line.as_bytes());
            buf.push(b'\n');
        }
        for (name, data) in chunks {
            let len = append(&history.join(&name), &data)?;
            state.lengths.insert(name, len);
        }
        state.cursor = last;
        let text = kernel::json::canonical_text(&state)? + "\n";
        kernel::fs::atomic_write(&checkpoint, text.as_bytes())?;
    }
    let launch: Value = match store.launch(&fleet.name)? {
        Some(spec) => serde_json::from_str(&spec).map_err(|e| invalid("launch spec", e))?,
        None => return Err(Error::not_found(format!("fleet {} has no first revision", fleet.name))),
    };
    write_changed(&work.join("launch.json"), &launch)?;
    write_changed(&work.join("current.json"), fleet)?;
    write_changed(&work.join("policy.json"), &POLICY)?;
    let spec = &fleet.spec["spec"];
    if spec.get("volumes").is_some_and(|v| !v.is_null() && v != &json!({})) {
        write_changed(&work.join("volumes.json"), &volumes_record(root, spec)?)?;
    }
    let reference = |v: &Value| Reference::deserialize(v).ok().and_then(|r| r.asset);
    let mut assets: Vec<String> = vec![];
    if let Some(images) = launch["spec"]["images"].as_object() {
        assets.extend(images.values().filter_map(|image| image.get("setup").and_then(reference)));
    }
    if let Some(vms) = spec["vms"].as_array() {
        assets.extend(vms.iter().filter_map(|vm| vm.get("startup").and_then(reference)));
    }
    for asset in assets {
        let dest = work.join("inputs/assets").join(&asset);
        if !dest.exists() {
            kernel::fs::mkdirs(dest.parent().expect("an asset path has a parent"))?;
            let tmp = dest.with_extension("tmp");
            // Content only; the destination keeps its creation mode.
            let source = crate::assets::asset_path(root, &asset)?;
            let mut a = fs::File::open(&source).map_err(|e| Error::os(&e, Some(&source)))?;
            let mut b = fs::File::create(&tmp).map_err(|e| Error::os(&e, Some(&tmp)))?;
            std::io::copy(&mut a, &mut b).map_err(|e| Error::os(&e, Some(&tmp)))?;
            drop(b);
            fs::rename(&tmp, &dest).map_err(|e| Error::os(&e, Some(&dest)))?;
        }
    }
    Ok(Projection { name: fleet.name.clone(), uid: fleet.uid.clone(), path: work, history_sequence: state.cursor,
                    retention: "indefinite", redaction: false })
}

/// A retired journal's checkpoint, rebuilt from the complete lines its logs keep.
fn recovered(history: &Path, through: i64) -> Result<(Checkpoint, BTreeMap<String, i64>)> {
    let mut state = Checkpoint { cursor: through, lengths: BTreeMap::new() };
    let mut seen = BTreeMap::new();
    for (name, (length, seq)) in retention::complete_logs(history)? {
        state.lengths.insert(name.clone(), length);
        seen.insert(name, seq);
    }
    Ok((state, seen))
}

/// The volume inventory written into the run folder.
#[derive(Serialize)]
pub struct VolumeFile {
    format: &'static str,
    volumes: Vec<MountedVolume>,
    note: &'static str,
}
#[derive(Serialize)]
struct MountedVolume {
    name: String,
    mount: String,
    access: &'static str,
    archive: Value,
    scope: Value,
    path: Option<String>,
    source: Option<DatasetVersion>,
}
#[derive(Serialize)]
struct DatasetVersion {
    dataset: Value,
    digest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    origin: Option<Value>,
    #[serde(flatten)]
    size: Option<DatasetSize>,
}
#[derive(Serialize)]
struct DatasetSize { files: u64, bytes: u64 }

pub fn volumes_record(root: &Path, spec: &Value) -> Result<VolumeFile> {
    let mut volumes = Vec::new();
    for (name, volume) in volumes_of(spec)? {
        let source = if let Some(seed) = volume.seed {
            let status = match seed.digest.as_deref().filter(|d| multiplet_spec::seeds::is_digest(d)) {
                Some(digest) => crate::datasets::status(root, digest)?,
                None => None,
            };
            Some(DatasetVersion {
                dataset: seed.dataset, digest: seed.digest,
                origin: seed.source.filter(|v| !v.is_null() && v.as_str() != Some("")),
                size: match status {
                    Some(DatasetStatus::Ready(meta)) => Some(DatasetSize { files: meta.files, bytes: meta.bytes }),
                    _ => None,
                },
            })
        } else { None };
        volumes.push(MountedVolume {
            path: (!volume.read_only).then(|| format!("volumes/{name}")),
            name, mount: volume.mount, access: if volume.read_only { "read" } else { "write" },
            archive: volume.archive, scope: volume.scope, source,
        });
    }
    Ok(VolumeFile { format: VOLUMES_FORMAT, volumes,
        note: "A read-only volume's files are not in this run folder or its archive: they are the dataset version its digest names. Restoring the run needs that version." })
}

/// The fleet spec's volumes (`multiplet_spec::fleet::volumes_of`), each with its defaults.
pub fn volumes_of(spec: &Value) -> Result<BTreeMap<String, Volume>> {
    let Some(volumes) = spec.get("volumes").filter(|v| v.is_object()) else { return Ok(BTreeMap::new()) };
    BTreeMap::deserialize(volumes).map_err(|e| invalid("fleet volumes", e))
}
