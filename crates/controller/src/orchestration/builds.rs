//! Image builds: a build's status and times, and the queue changes a fleet makes
//! (resolve_tags, enqueue_fleet, requeue, mark_evicted).
use kernel::{Error, Result};
use multiplet_meter::execution_meter::Meter;
use nodecore::buildqueue::{self, BuildEvent, BuildPhase};
use nodecore::imagestore::{ImageRecord, ImageStore};
use nodecore::storage::{Database, Store};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Number, Value};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

pub const EVICTED_REASON: &str = "the image was evicted from this node's image store after it went unused; submit the build again to rebuild it";


/// The latest attempt's queued, started and finished times.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Times {
    pub queued_at: Option<f64>,
    pub started_at: Option<f64>,
    pub finished_at: Option<f64>,
}

/// A build with a host permission snapshot: how it ran.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Execution {
    pub version: i64,
    pub mode: String,
    pub operation_id: String,
    pub retired: bool,
    pub usage_quality: String,
}

/// A tag's build: its queue row (if any), whether its bytes are in the store, the
/// store's provenance record, the attempt's times and how it ran.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct BuildStatus {
    pub tag: String,
    pub phase: Option<BuildPhase>,
    #[serde(flatten)]
    pub row: Option<store::builds::Build>,
    pub in_store: bool,
    pub metadata: Option<ImageRecord>,
    #[serde(flatten)]
    pub times: Times,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution: Option<Execution>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_s: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enqueued: Option<bool>,
}

/// The latest attempt's times: queued (the last `build.queued`, else created), started
/// (the first `build.started` since) and finished (updated, once terminal).
pub fn times(store: &Store, tag: &str, phase: Option<BuildPhase>, created: Option<f64>, updated: Option<f64>) -> Result<Times> {
    times_in(store, None, tag, phase, created, updated)
}

/// `f` on `connection` (inside the caller's transaction, so it sees what that wrote) when one
/// is given, else on a connection of its own.
fn on<T>(store: &Store, connection: Option<&Database>, f: impl FnOnce(&Database) -> Result<T>) -> Result<T> {
    match connection {
        Some(db) => f(db),
        None => Ok(store.connect(|db| Ok(f(db)?))?),
    }
}

fn times_in(store: &Store, connection: Option<&Database>, tag: &str, phase: Option<BuildPhase>, created: Option<f64>, updated: Option<f64>) -> Result<Times> {
    let Some(created) = created else { return Ok(Times::default()) };
    let events: Vec<(String, f64)> = on(store, connection, |db| Ok(store::builds::queued_and_started(db, tag)?))?;
    let queued_at = events.iter().filter(|e| e.0 == "build.queued").map(|e| e.1).last().unwrap_or(created);
    let started_at = events.iter().find(|e| e.0 == "build.started" && e.1 >= queued_at).map(|e| e.1);
    let terminal = matches!(phase, Some(BuildPhase::Built | BuildPhase::Failed));
    Ok(Times { queued_at: Some(queued_at), started_at, finished_at: if terminal { updated } else { None } })
}

/// A build's host permission snapshot (its `build:<tag>` outbox body, stored in the
/// sorted encoding): written by the node's build queue, read by the build's status.
#[derive(Serialize, Deserialize)]
pub struct BuildSnapshot {
    pub version: i64,
    pub kind: String,
    pub mode: String,
    pub uid: String,
    pub workspace: String,
    pub generation: i64,
    pub epoch: i64,
    pub sequence: i64,
    pub operation_id: String,
    pub requested: nodecore::intents::Requested,
    pub effective: nodecore::intents::Requested,
    pub constraints: Vec<Value>,
    pub owner: Option<String>,
    pub vms: Vec<String>,
    pub bindings: Map<String, Value>,
    pub recovery: Map<String, Value>,
    // Numbers kept as they came: an integer stays an integer in the body.
    pub usage_start_seconds: Number,
    pub layout_digest: String,
    pub budget: BuildBudget,
}
#[derive(Serialize, Deserialize)]
pub struct BuildBudget {
    pub ceiling_seconds: Number,
    pub deadline: f64,
    pub remaining_seconds: Number,
}
impl BuildSnapshot {
    /// The snapshot that stops it, one epoch and one sequence on.
    pub fn stopped(self) -> Self {
        use nodecore::intents::Requested::Stopped;
        Self { epoch: self.epoch + 1, sequence: self.sequence + 1, requested: Stopped, effective: Stopped, ..self }
    }
    /// Its outbox body.
    pub fn body(&self) -> Result<String> {
        Ok(nodecore::storage::encode(&serde_json::to_value(self)?)?)
    }
}

/// The tag's build status, read through `connection` (inside the caller's transaction)
/// when one is given, else on a connection of its own.
pub fn status(store: &Store, connection: Option<&Database>, meter: &Meter, tag: &str) -> Result<BuildStatus> {
    let images = ImageStore::new(&store.root)?;
    let read = |db: &Database| store::builds::get(db, tag);
    let mut row = match connection {
        Some(db) => read(db)?,
        None => store.connect(|db| Ok(read(db)?))?,
    };
    let in_store = images.has(tag)?;
    let mut phase = row.as_ref().map(|b| b.phase).or_else(|| in_store.then_some(BuildPhase::Built));
    if phase == Some(BuildPhase::Built) && !in_store {
        phase = Some(BuildPhase::Evicted);
        if let Some(row) = &mut row {
            row.error = Some(EVICTED_REASON.into());
        }
    }
    let metadata = images.get(tag)?;
    let times = times_in(store, connection, tag, phase, row.as_ref().map(|r| r.created), row.as_ref().map(|r| r.updated))?;
    let mut status = BuildStatus { tag: tag.into(), phase, row, in_store, metadata, times, execution: None, duration_s: None, enqueued: None };
    let snapshot: Option<String> = on(store, connection, |db| Ok(::store::outbox::staged(db, &format!("build:{tag}"))?.map(|staged| staged.body)))?;
    let Some(snapshot) = snapshot else { return Ok(status) };
    let snapshot: BuildSnapshot = serde_json::from_str(&snapshot)?;
    let work = Path::new(&snapshot.workspace);
    let measured = meter.view(work, Default::default())?;
    let quality = measured.as_ref().map_or("unavailable".to_string(), |m| m.quality.clone());
    let operation_id = status.row.as_ref().and_then(|r| r.operation_id.clone());
    let retired = operation_id.is_some() && kernel::fleet_record::read::<nodecore::buildqueue::Build>(work)?.retired == operation_id;
    if let Some(m) = measured.as_ref().filter(|_| quality == "exact") {
        status.duration_s = Some((m.active_seconds - snapshot.usage_start_seconds.as_f64().unwrap_or(0.0)).max(0.0));
    }
    status.execution = Some(Execution { version: 1, mode: snapshot.mode, operation_id: snapshot.operation_id, retired, usage_quality: quality });
    Ok(status)
}

/// A dataset version a build of an image may see: its digest and mount.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Seed {
    pub digest: String,
    pub mount: String,
}

/// The dataset versions a fleet's volumes are seeded from, by volume.
pub type Seeds = BTreeMap<String, Seed>;

/// The seeded volumes of a fleet spec (its `spec` body).
pub fn seeds_of(spec: &Value) -> Result<Seeds> {
    Ok(nodecore::project::volumes_of(spec)?.into_iter()
        .filter_map(|(name, v)| Some((name, Seed { digest: v.seed?.digest?, mount: v.mount })))
        .collect())
}

/// What a setup script must name to read a volume at `mount`.
pub fn seed_marker(mount: &str) -> &[u8] {
    mount.trim_start_matches('/').as_bytes()
}

/// The setup script's bytes, or None when they are not on the node (cached once read;
/// a miss is not cached, the bytes may arrive later).
fn setup_script(root: &Path, digest: &str) -> Result<Option<Arc<Vec<u8>>>> {
    use std::collections::HashMap;
    use std::sync::{LazyLock, Mutex};
    static SETUP_BYTES: LazyLock<Mutex<HashMap<(std::path::PathBuf, String), Arc<Vec<u8>>>>> = LazyLock::new(Default::default);
    let key = (root.to_path_buf(), digest.to_string());
    if let Some(bytes) = SETUP_BYTES.lock().unwrap_or_else(|p| p.into_inner()).get(&key) {
        return Ok(Some(bytes.clone()));
    }
    let read = nodecore::assets::asset_path(root, digest).and_then(|path| std::fs::read(&path).map_err(|e| Error::os(&e, Some(&path))));
    match read {
        Ok(bytes) => {
            let bytes = Arc::new(bytes);
            SETUP_BYTES.lock().unwrap_or_else(|p| p.into_inner()).insert(key, bytes.clone());
            Ok(Some(bytes))
        }
        Err(e) if matches!(e.kind, kernel::Kind::Control | kernel::Kind::Io) => Ok(None),
        Err(e) => Err(e),
    }
}

/// The build's workspace under `projects/`.
pub fn workspace(tag: &str) -> String {
    format!("projects/_build-{}", tag.chars().skip("img-sha256-".len()).collect::<String>())
}

use multiplet_spec::normalized::ImageSpec as Image;

/// The seeds a build of `image` mounts and hashes into its tag: those whose mount its
/// setup script names; all when the script is not on this node; none without a setup.
fn build_seeds(root: &Path, image: &Image, seeds: &Seeds) -> Result<Seeds> {
    let Some(digest) = image.setup_asset().filter(|d| !d.is_empty()) else { return Ok(Seeds::new()) };
    if seeds.is_empty() {
        return Ok(Seeds::new());
    }
    let script = setup_script(root, digest)?;
    Ok(seeds.iter().filter(|(_, seed)| match &script {
        None => true,
        Some(bytes) => {
            let marker = seed_marker(&seed.mount);
            marker.is_empty() || bytes.windows(marker.len()).any(|w| w == marker)
        }
    }).map(|(k, v)| (k.clone(), v.clone())).collect())
}

/// The node's image build configuration (setting `image_build_config`).
fn build_config(db: &Database) -> Result<Value> {
    let text = store::settings::text(db, "image_build_config")?;
    Ok(match text { Some(text) => serde_json::from_str(&text)?, None => json!({}) })
}

/// A tag resolved from a fleet image and the seed versions that contributed to it.
pub struct BuildInput {
    pub name: String,
    pub tag: String,
    image: Image,
    seeds: Seeds,
}

pub fn build_inputs(store: &Store, platform: &Value, images: &Map<String, Value>, seeds: &Seeds) -> Result<(Vec<BuildInput>, Value)> {
    let config = store.connect(|db| Ok(build_config(db)?))?;
    let mut inputs = Vec::with_capacity(images.len());
    for (name, spec) in images {
        let image = Image::deserialize(spec).unwrap_or_default();
        let (tag, selected) = match image.prebuilt_tag() {
            Some(tag) => (tag.to_owned(), Seeds::new()),
            None => {
                let selected = build_seeds(&store.root, &image, seeds)?;
                let digests = selected.iter().map(|(name, seed)| (name.clone(), seed.digest.clone())).collect();
                let source = nodecore::imagestore::TagSource::deserialize(spec)?;
                (nodecore::imagestore::image_tag(&source, &config, &digests, platform)?, selected)
            }
        };
        inputs.push(BuildInput { name: name.clone(), tag, image, seeds: selected });
    }
    Ok((inputs, config))
}

/// Each image’s explicit or content-derived tag.
pub fn resolve_tags(store: &Store, platform: &Value, images: &Map<String, Value>, seeds: &Seeds) -> Result<BTreeMap<String, String>> {
    let (inputs, _) = build_inputs(store, platform, images, seeds)?;
    Ok(inputs.into_iter().map(|i| (i.name, i.tag)).collect())
}

impl BuildInput {
    /// Queue the resolved image with the same seed selection used for its content tag.
    pub fn queue(&self, db: &Database, config: &Value, submitter: Option<&str>, now: f64) -> Result<()> {
        let seed = if self.seeds.is_empty() { None } else { Some(kernel::json::canonical_text(&self.seeds)?) };
        store::builds::insert(db, &store::builds::NewBuild {
            tag: &self.tag,
            image: nodecore::imagestore::BUILD_IMAGE_NAME,
            base: match &self.image {
                Image::Build { base, .. } => base.as_str(),
                Image::Prebuilt { .. } => "golden",
            },
            setup: self.image.setup_asset(),
            seed,
            size_mib: self.image.size_mib(),
            config: kernel::json::canonical_text(config)?,
            workspace: workspace(&self.tag),
            submitted_by: submitter,
            now,
        })?;
        // fleet=NULL: a build is not per-fleet, so it is not journaled to a project.
        store::events::append(db, None, "build.queued", &json!({"tag": self.tag, "submitted_by": submitter}), now)
    }
}

/// A queue entry for every tag the fleet needs that is not in the store, shared by
/// content tag. A referenced `image:` tag must be built or pending.
#[allow(clippy::too_many_arguments)]
pub fn enqueue_fleet(db: &Database, store: &Store, platform: &Value, now: f64, submitter: Option<&str>,
                     images: &Map<String, Value>, seeds: &Seeds) -> Result<BTreeMap<String, String>> {
    let (inputs, config) = build_inputs(store, platform, images, seeds)?;
    let stored = ImageStore::new(&store.root)?;
    let mut tags = BTreeMap::new();
    for input in inputs {
        let tag = &input.tag;
        if !stored.has(tag)? {
            let phase = store::builds::get(db, tag)?.map(|b| b.phase);
            match (input.image.prebuilt_tag().is_some(), phase) {
                (true, None) => return Err(Error::conflict(format!(
                    "image reference {tag} is not built and has no pending build; build-submit it first or use the base+setup form"))),
                (true, Some(BuildPhase::Evicted | BuildPhase::Built)) => return Err(Error::conflict(format!(
                    "image reference {tag}: {EVICTED_REASON} (build-submit), or use the base+setup form"))),
                (true, _) => (),
                (false, Some(_)) => { requeue(db, &store.root, tag, submitter, now, &[BuildPhase::Evicted])?; }
                (false, None) => input.queue(db, &config, submitter, now)?,
            }
        }
        tags.insert(input.name, input.tag);
    }
    Ok(tags)
}

/// The image store decided to evict `tag`; its built row says so.
pub fn mark_evicted(db: &Database, tag: &str, now: f64) -> Result<()> {
    let target = buildqueue::transition(BuildPhase::Built, BuildEvent::Evicted)?;
    store::builds::moved(db, tag, &[BuildPhase::Built], target, &store::builds::Move { error: Some(EVICTED_REASON), ..Default::default() }, now)?;
    Ok(())
}

/// Queue a build in one of `phases` again as a new attempt; true if queued.
pub fn requeue(db: &Database, root: &Path, tag: &str, submitter: Option<&str>, now: f64, phases: &[BuildPhase]) -> Result<bool> {
    let Some(mut phase) = store::builds::get(db, tag)?.map(|b| b.phase) else { return Ok(false) };
    if phase == BuildPhase::Built && !ImageStore::new(root)?.has(tag)? {
        // The store's marker is written before this row is: a stop in between leaves it built.
        mark_evicted(db, tag, now)?;
        phase = BuildPhase::Evicted;
    }
    if !phases.contains(&phase) {
        return Ok(false);
    }
    let target = buildqueue::transition(phase, BuildEvent::Resubmitted)?;
    let again = store::builds::Move { new_attempt: true, attempts: store::builds::Attempts::Reset, submitted_by: Some(submitter), ..Default::default() };
    let queued = store::builds::moved(db, tag, &[phase], target, &again, now)?;
    if queued {
        let mut body = json!({"tag": tag, "submitted_by": submitter, "resubmitted": true});
        if phase == BuildPhase::Evicted {
            body["evicted"] = json!(true);
        }
        store::events::append(db, None, "build.queued", &body, now)?;
    }
    Ok(queued)
}
