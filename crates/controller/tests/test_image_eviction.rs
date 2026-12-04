//! Image eviction policy and interrupted passes.
//! Image bytes, eviction markers, manifests and recorded last use are real files.
use controller::orchestration::builds::Seeds;
use std::collections::BTreeMap;
#[path = "support/store.rs"]
mod store;
use driver::doc::DocExt as _;
use ::controller::{
    effects::*,
    Controller, Result, Value,
};
type JsonMap = serde_json::Map<String, Value>;
use nodecore::imagestore::{self, ImageStore};
use std::{
    cell::{Cell, RefCell},
    fs,
    path::{Path, PathBuf},
};
use tempfile::TempDir;

const MIB: usize = 1 << 20;
const EVICTIONS_PER_PASS: usize = 8;
const EVICTION_CHECK_SECONDS: f64 = 300.0;
const HOUR: f64 = 3600.;
const DAY: f64 = 86400.;
fn tag(n: usize) -> String {
    format!("img-sha256-{n:064x}")
}

struct Node {
    dir: TempDir,
    clock: Cell<f64>,
    config: RefCell<JsonMap>,
    refuse_status: Cell<bool>,
    arriving: RefCell<Option<Value>>,
    host_stopped: Cell<bool>,
    crash_after_delete: Cell<bool>,
}
impl Node {
    fn new() -> Controller<Self> {
        let scratch = Path::new(env!("CARGO_MANIFEST_DIR"));
        let target = std::env::var_os("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| scratch.join("target"));
        std::fs::create_dir_all(&target).unwrap();
        let temp = tempfile::tempdir_in(target).unwrap();
        let node = Controller::new(store::node(temp.path()), Self {
            dir: temp,
            clock: Cell::new(1000.),
            config: RefCell::new(JsonMap::from_iter([("imageStoreBytes".to_string(), ((1024 * MIB) as i64).into())])),
            refuse_status: Cell::new(false),
            arriving: RefCell::new(None),
            host_stopped: Cell::new(false),
            crash_after_delete: Cell::new(false),
        });
        node.effects.platform_value("imageStoreBytes", ((1024 * MIB) as i64).into());
        node
    }
    fn root(&self) -> &Path {
        self.dir.path()
    }
    /// A connection of its own to the node's control database (autocommit).
    fn sql(&self) -> rusqlite::Connection {
        let db = rusqlite::Connection::open(self.root().join("control.sqlite")).unwrap();
        nodecore::phases::register(&db).unwrap();
        db
    }
    fn images(&self) -> ImageStore {
        ImageStore::new(self.root()).unwrap()
    }
    fn stored(&self, n: usize) -> String {
        let tag = tag(n);
        self.images().put(&tag, &imagestore::ImageRecord { base: Some("golden".into()), config: serde_json::json!({}), built_by: Some("x".into()), at: Some(self.clock.get()), ..Default::default() }).unwrap();
        self.give_bytes(&tag);
        tag
    }
    fn give_bytes(&self, tag: &str) {
        let dir = self.images().root.join(tag);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("root.ext4"), vec![1; MIB]).unwrap();
        fs::write(dir.join("manifest.json"), "{}").unwrap();
        let work = imagestore::build_workspace(self.root(), tag).join("images/image");
        fs::create_dir_all(&work).unwrap();
        fs::write(work.join("prepared.ext4"), vec![1; 4096]).unwrap();
        fs::write(work.join("prepared.json"), "{}").unwrap();
        fs::write(work.join("setup.log"), "built\n").unwrap();
    }
    fn evicted(&self) -> Vec<String> {
        self.events()
            .iter()
            .filter(|(k, _)| k == "image.evicted")
            .map(|(_, v)| v.item("tag").unwrap().str())
            .collect()
    }
    /// Its image-store knobs are config store keys: this thread reads what they import.
    fn platform_value(&self, k: &str, v: Value) {
        self.config.borrow_mut().insert(k.into(), v);
        self.reimport();
    }
    fn reimport(&self) {
        let platform = driver::doc::try_dumps(&self.config.borrow().clone().into()).unwrap();
        multiplet_config::set_thread(multiplet_config::from_platform(&serde_json::from_str(&platform).unwrap()).0);
    }
    fn events(&self) -> Vec<(String, Value)> {
        self.read_rows("SELECT kind,body FROM events ORDER BY seq", &[])
            .into_iter()
            .map(|r| (r.item("kind").unwrap().str(), driver::doc::loads(r.item("body").unwrap().as_str().unwrap()).unwrap()))
            .collect()
    }
    fn read_rows(&self, query: &str, args: &[Value]) -> Vec<Value> {
        let args = args
            .iter()
            .map(|v| nodecore::storage::sql_value(&v).unwrap())
            .collect::<Vec<_>>();
        let db = self.sql();
        let mut stmt = db.prepare(query).unwrap();
        let keys = stmt
            .column_names()
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>();
        let rows = stmt
            .query_map(rusqlite::params_from_iter(&args), |r| {
                let mut record = JsonMap::new();
                for (i, k) in keys.iter().enumerate() {
                    let v: rusqlite::types::Value = r.get(i)?;
                    record.insert(k.clone().into(), nodecore::storage::from_sql(&v));
                }
                Ok(Value::Object(record))
            })
            .unwrap();
        rows.collect::<rusqlite::Result<Vec<_>>>().unwrap()
    }
}
fn sweep(c: &Controller<Node>, after: f64) -> Value {
    let n = &c.effects;
    n.clock.set(n.clock.get() + after);
    c.step_image_store(n.clock.get()).unwrap();
    c.connect(|db| Ok(::store::settings::get::<Value>(db, "image_store")?)).unwrap().unwrap_or(Value::Null)
}
impl FleetBuilds<nodecore::storage::Database> for Node {
    fn resolve_tags(&self, images: &serde_json::Map<String, Value>, seeds: &Seeds) -> Result<BTreeMap<String, String>> {
        assert!(seeds.is_empty());
        let mut tags = BTreeMap::new();
        for (name, image) in images {
            tags.insert(name.clone(), image.item("image")?.as_str().unwrap().to_owned());
        }
        Ok(tags)
    }
    fn seeds_of(&self, spec: &Value) -> Result<Seeds> {
        assert!(spec
            .item("volumes")?
            .as_dict()
            .unwrap()
            .values()
            .all(|v| v.find("seed").unwrap().is_none()));
        Ok(Seeds::new())
    }
    fn enqueue_fleet(&self, _: &nodecore::storage::Database, _: &str, _: &serde_json::Map<String, Value>, _: &Seeds) -> Result<BTreeMap<String, String>> {
        unreachable!()
    }
    fn requeue(&self, _: &nodecore::storage::Database, _: &str, _: Option<&str>, _: f64) -> Result<bool> {
        unreachable!()
    }
    fn build_tick(&self, _: f64) -> Result<()> {
        unreachable!()
    }
    fn digests(&self) -> Result<Value> {
        unreachable!()
    }
}
impl HostImages for Node {
    fn image_host_ready(&self) -> kernel::Result<()> {
        if let Some(fleet) = self.arriving.borrow_mut().take() {
            let writer = self.sql();
            writer.execute("INSERT INTO fleets(name,uid,generation,prepared,created,updated,workspace) VALUES('second','uid-second',1,?,0,0,'projects/second')",
                           (fleet.item("prepared").unwrap().number_value().unwrap() as i64,)).unwrap();
            writer.execute("INSERT INTO revisions(fleet,generation,spec,at) VALUES('second',1,?,0)",
                           (driver::doc::try_dumps(fleet.item("spec").unwrap()).unwrap(),)).unwrap();
            phase_to(&writer, "second", "uid-second", fleet.item("phase").unwrap().as_str().unwrap());
        }
        if self.refuse_status.get() {
            return Err(kernel::Error::control("the host service stopped"));
        }
        Ok(())
    }
    fn evict_image(&self, tag: &str) -> kernel::Result<u64> {
        if self.host_stopped.get() {
            return Err(kernel::Error::control("the host service stopped"));
        }
        let golden = self.config.borrow().get("goldenImage").and_then(|g| g.as_str().map(PathBuf::from));
        let done = imagestore::remove_bytes(self.root(), tag, golden.as_deref()).map_err(kernel::Error::from)?;
        if self.crash_after_delete.get() {
            return Err(kernel::Error::errno(libc::EIO, None).context("stopped before the index was written"));
        }
        Ok(done.freed_bytes)
    }
    fn dataset_images(&self) -> std::sync::Arc<nodecore::datasets::ImageFn> {
        std::sync::Arc::new(|_, _| Err(kernel::Error::control("no dataset image here").into()))
    }
}

#[test]
fn test_over_budget_the_least_recently_used_go_first() {
    let c = Node::new();
    let n = &c.effects;
    let tags = (1..=4).map(|i| n.stored(i)).collect::<Vec<_>>();
    for (i, t) in [3, 1, 4, 2].iter().enumerate() {
        n.images()
            .touch(&tag(*t), Some(n.clock.get() + 10. + i as f64));
    }
    n.platform_value("imageStoreBytes", (2 * MIB as i64 + 64 * 1024).into());
    let status = sweep(&c, 2. * HOUR);
    assert_eq!(n.evicted(), [tag(3), tag(1)]);
    assert_eq!(n.images().tags().unwrap(), [tag(2), tag(4)]);
    for t in [3, 1] {
        assert!(!n.images().root.join(tag(t)).exists())
    }
    assert_eq!(
        (
            status.item("images").unwrap(),
            status.item("evicted").unwrap(),
            status.item("full").unwrap()
        ),
        (&2.into(), &2.into(), &false.into())
    );
    assert!(
        status.item("bytes").unwrap().to_int().unwrap()
            <= status.item("limit_bytes").unwrap().to_int().unwrap()
    );
    assert_eq!(tags.len(), 4);
}
#[test]
fn test_under_budget_nothing_recent_is_evicted() {
    let c = Node::new();
    c.effects.stored(1);
    let s = sweep(&c, 2. * HOUR);
    assert!(c.effects.evicted().is_empty());
    assert_eq!(
        (s.item("images").unwrap(), s.item("full").unwrap()),
        (&1.into(), &false.into())
    );
}
#[test]
fn test_an_idle_image_is_evicted_under_budget() {
    let c = Node::new();
    let n = &c.effects;
    let old = n.stored(1);
    let fresh = n.stored(2);
    n.clock.set(n.clock.get() + 29. * DAY);
    n.images().touch(&fresh, Some(n.clock.get()));
    sweep(&c, 2. * DAY);
    assert_eq!(n.evicted(), [old]);
    assert_eq!(
        n.events()[0].1.item("reason").unwrap(),
        &serde_json::Value::from("idle")
    );
    assert_eq!(n.images().tags().unwrap(), [fresh]);
}
#[test]
fn test_idle_days_zero_keeps_idle_images_under_budget() {
    let c = Node::new();
    c.effects.platform_value("imageStoreIdleDays", 0.into());
    let old = c.effects.stored(1);
    sweep(&c, 400. * DAY);
    assert_eq!(c.effects.images().tags().unwrap(), [old]);
}
#[test]
fn test_the_pass_runs_at_its_cadence_only() {
    let c = Node::new();
    let n = &c.effects;
    n.stored(1);
    n.platform_value("imageStoreBytes", 4096.into());
    sweep(&c, 2. * HOUR);
    assert_eq!(n.evicted().len(), 1);
    n.stored(2);
    n.clock.set(n.clock.get() + 2. * HOUR);
    c.connect(|db| Ok(::store::settings::set(db, "image_store_checked_at", &n.clock.get())?))
        .unwrap();
    c.step_image_store(n.clock.get() + 10.).unwrap();
    assert_eq!(n.evicted().len(), 1);
}
#[test]
fn test_a_pass_decides_a_bounded_number_of_evictions() {
    let c = Node::new();
    let n = &c.effects;
    for i in 1..=EVICTIONS_PER_PASS + 2 {
        n.stored(i);
    }
    n.platform_value("imageStoreBytes", 4096.into());
    let s = sweep(&c, 2. * HOUR);
    assert_eq!(
        n.evicted(),
        (1..=EVICTIONS_PER_PASS)
            .map(tag)
            .collect::<Vec<_>>()
    );
    assert!(!s.item("full").unwrap().truthy());
    sweep(&c, EVICTION_CHECK_SECONDS + 1.);
    assert!(n.images().tags().unwrap().is_empty());
}
#[test]
fn test_a_stop_before_the_bytes_are_deleted_is_finished_by_the_next_pass() {
    let c = Node::new();
    let n = &c.effects;
    let t = n.stored(1);
    let images = n.images();
    n.platform_value("imageStoreBytes", 4096.into());
    n.host_stopped.set(true);
    sweep(&c, 2. * HOUR);
    assert!(!images.has(&t).unwrap());
    assert_eq!(images.evicting().unwrap(), [t.clone()].into());
    assert!(images.root.join(&t).join("root.ext4").exists());
    assert!(n.evicted().is_empty());
    n.host_stopped.set(false);
    sweep(&c, 61.);
    assert_eq!(n.evicted(), [t.clone()]);
    assert!(images.evicting().unwrap().is_empty());
    assert!(!images.root.join(&t).exists());
    assert!(driver::doc::loads(&fs::read_to_string(&images.manifest_path).unwrap())
        .unwrap()
        .find(&t)
        .unwrap()
        .is_none());
}
#[test]
fn test_a_stop_between_deleting_the_bytes_and_updating_the_index_is_consistent() {
    let c = Node::new();
    let n = &c.effects;
    let t = n.stored(1);
    let images = n.images();
    n.platform_value("imageStoreBytes", 4096.into());
    // The pass stops after the bytes are deleted, before the index is written.
    n.crash_after_delete.set(true);
    sweep(&c, 2. * HOUR);
    n.crash_after_delete.set(false);
    assert!(!images.root.join(&t).exists());
    assert!(driver::doc::loads(&fs::read_to_string(&images.manifest_path).unwrap())
        .unwrap()
        .find(&t)
        .unwrap()
        .is_some());
    assert!(!images.has(&t).unwrap());
    assert!(images.get(&t).unwrap().is_none());
    assert!(!images.tags().unwrap().contains(&t));
    sweep(&c, 61.);
    assert!(driver::doc::loads(&fs::read_to_string(&images.manifest_path).unwrap())
        .unwrap()
        .find(&t)
        .unwrap()
        .is_none());
    assert!(images.evicting().unwrap().is_empty());
    assert_eq!(n.evicted(), [t]);
}
#[test]
fn test_the_build_workspaces_copy_goes_and_its_log_stays() {
    let c = Node::new();
    let n = &c.effects;
    let t = n.stored(1);
    let w = imagestore::build_workspace(n.root(), &t).join("images/image");
    n.platform_value("imageStoreBytes", 4096.into());
    sweep(&c, 2. * HOUR);
    assert_eq!(n.evicted(), [t]);
    assert_eq!(
        fs::read_dir(w)
            .unwrap()
            .map(|p| p.unwrap().file_name())
            .collect::<Vec<_>>(),
        ["setup.log"]
    );
    let ev = n.events();
    let body = &ev[0].1;
    assert_eq!(body.item("reason").unwrap(), &serde_json::Value::from("budget"));
    assert!(body.item("freed_bytes").unwrap().to_int().unwrap() >= MIB as i64);
}

#[test]
fn test_a_tag_reserved_after_the_reservations_were_read_is_not_evicted() {
    let c = Node::new();
    let n = &c.effects;
    let tag = n.stored(1);
    let now = n.clock.get() + 2. * HOUR;
    let images = n.images();
    assert!(images.hold(&tag, Some(now)).unwrap());
    assert!(!images
        .begin_evict(&tag, &Default::default(), Some(now + 1.))
        .unwrap());
    assert!(images.has(&tag).unwrap());
    assert!(images
        .begin_evict(
            &tag,
            &Default::default(),
            Some(now + imagestore::RESERVE_S + 1.)
        )
        .unwrap());
    assert!(!images.hold(&tag, Some(now)).unwrap());
}

#[test]
fn test_last_use_of_an_older_image_comes_from_the_fleets_prepared_from_it() {
    let c = Node::new();
    let n = &c.effects;
    let used = tag(1);
    let unused = tag(2);
    let images = n.images();
    let record = n
        .root()
        .join("projects/some-stopped-fleet/images/worker/image.json");
    fs::create_dir_all(record.parent().unwrap()).unwrap();
    fs::write(
        &record,
        driver::doc::try_dumps(&serde_json::json!({"tag": used, "reused": true})).unwrap(),
    )
    .unwrap();
    let now = {
        use std::os::unix::fs::MetadataExt;
        let m = fs::metadata(&record).unwrap();
        m.mtime() as f64 + m.mtime_nsec() as f64 * 1e-9
    };
    n.clock.set(now);
    for t in [&used, &unused] {
        images
            .put(
                t,
                &imagestore::ImageRecord { base: Some("golden".into()), at: Some(now - 40. * DAY), ..Default::default() },
            )
            .unwrap();
        n.give_bytes(t);
        for kind in [".used", ".reserved"] {
            fs::remove_file(images.root.join(kind).join(t)).unwrap();
        }
    }
    sweep(&c, EVICTION_CHECK_SECONDS + 1.);
    assert_eq!(n.evicted(), [unused]);
    assert!((images.used_at(&used).unwrap() - now).abs() <= 1.);
}

#[test]
fn test_the_golden_image_and_other_files_are_never_deleted() {
    let c = Node::new();
    let n = &c.effects;
    let images = n.images();
    let golden = n.root().join("platform/golden.ext4");
    fs::create_dir(golden.parent().unwrap()).unwrap();
    fs::write(&golden, vec![b'g'; 4096]).unwrap();
    n.platform_value("goldenImage", golden.to_str().unwrap().into());
    let stray = images.root.join("golden.ext4");
    fs::write(&stray, vec![b'g'; MIB]).unwrap();
    let t = n.stored(1);
    n.platform_value("imageStoreBytes", 4096.into());
    sweep(&c, 2. * HOUR);
    assert_eq!(n.evicted(), [t]);
    assert!(golden.exists() && stray.exists());
    assert!(
        imagestore::remove_bytes(n.root(), "golden.ext4", None)
            .unwrap_err()
            .is_control()
    );
    let kept = n.stored(2);
    let tag = kept.as_str();
    assert!(imagestore::remove_bytes(n.root(), tag, None)
        .unwrap_err()
        .is_control());
    assert!(images.root.join(&kept).join("root.ext4").exists());
    let inside = images.root.join(&kept).join("golden.ext4");
    fs::write(&inside, b"g").unwrap();
    images
        .begin_evict(&kept, &Default::default(), None)
        .unwrap();
    assert!(imagestore::remove_bytes(n.root(), tag, Some(&inside))
        .unwrap_err()
        .is_control());
    assert!(inside.exists());
}

#[test]
fn test_budget_from_platform_config_and_its_default() {
    use std::{ffi::CString, mem::MaybeUninit, os::unix::ffi::OsStrExt};
    let c = Node::new();
    let n = &c.effects;
    let with = |layer| multiplet_config::config_with(layer);
    let budget = |config| multiplet_config::with(config, || imagestore::budget(n.root()).unwrap());
    assert_eq!(budget(with(serde_json::json!({"images.store_bytes": 123456}))), 123456);
    let root = CString::new(n.root().as_os_str().as_bytes()).unwrap();
    let mut stats = MaybeUninit::uninit();
    // statvfs initializes the complete output buffer on success.
    assert_eq!(
        unsafe { libc::statvfs(root.as_ptr(), stats.as_mut_ptr()) },
        0
    );
    let stat = unsafe { stats.assume_init() };
    let default = ((u128::from(stat.f_blocks) * u128::from(stat.f_frsize)) as f64 * 0.15) as u64;
    assert_eq!(budget(Default::default()), default);
    // What platform.json once said is imported once; a value the key cannot hold is refused.
    for bad in [serde_json::json!(0), serde_json::json!(true), serde_json::json!("9")] {
        let (config, refused) = multiplet_config::from_platform(&serde_json::json!({"imageStoreBytes": bad}));
        assert_eq!((budget(config), refused.len()), (default, 1));
    }
    let images = |p| multiplet_config::from_platform(&p).0.images.clone();
    assert_eq!(images(serde_json::json!({})).idle_s as f64, 30. * DAY);
    assert_eq!(images(serde_json::json!({"imageStoreIdleDays": 7})).idle_s as f64, 7. * DAY);
    assert_eq!(images(serde_json::json!({})).prebuilt_keep_s as f64, 30. * DAY);
    assert_eq!(images(serde_json::json!({"imageStorePrebuiltDays": 1.5})).prebuilt_keep_s as f64, 1.5 * DAY);
    n.platform_value("imageStoreBytes", (77 * MIB as i64).into());
    assert_eq!(
        sweep(&c, EVICTION_CHECK_SECONDS + 1.)
            .item("limit_bytes")
            .unwrap(),
        &serde_json::Value::from(77 * MIB as i64)
    );
    n.config
        .borrow_mut()
        .shift_remove("imageStoreBytes");
    n.reimport();
    assert_eq!(
        sweep(&c, EVICTION_CHECK_SECONDS + 1.)
            .item("limit_bytes")
            .unwrap(),
        &serde_json::Value::from(default as i64)
    );
}

/// The record a fleet's phase is read from (nodecore::phases::sql): its L1 head, what the host
/// holds and its job.
fn phase_to(db: &rusqlite::Connection, name: &str, uid: &str, phase: &str) {
    let effective = if matches!(phase, "stopped" | "stopping") { "stopped" } else { "running" };
    db.execute("UPDATE fleets SET intent=json_object('requested',?1,'effective',?1,'epoch',1,'constraints',json_object()) WHERE uid=?2",
               (effective, uid)).unwrap();
    let (observed, job) = match phase { "starting" => ("held", Some("start")), "running" | "stopping" => ("live", None), _ => ("stopped", None) };
    db.execute("UPDATE fleets SET observed=?,job=? WHERE name=?", (observed, job, name)).unwrap();
    let folded: Option<String> = db.query_row(&format!("SELECT {} FROM fleets WHERE name=?", nodecore::phases::sql("fleets")), [name], |r| r.get(0)).unwrap();
    assert_eq!(folded.as_deref(), Some(phase), "{name}");
}

fn record_prepared(n: &Node, name: &str, phase: &str, tag: &str) -> PathBuf {
    let workspace = format!("projects/{name}");
    n.sql().execute("INSERT INTO fleets(name,uid,generation,prepared,created,updated,workspace) VALUES(?,?,1,1,0,0,?)",
                 (name, name, &workspace)).unwrap();
    phase_to(&n.sql(), name, name, phase);
    let path = n.root().join(workspace).join("images/worker/image.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        &path,
        driver::doc::try_dumps(&serde_json::json!({"tag": tag, "reused": true})).unwrap(),
    )
    .unwrap();
    path
}

fn assert_sweep(status: &Value, images: i64, held_images: i64, evicted: i64, full: bool) {
    assert_eq!(status.item("images").unwrap(), &serde_json::Value::from(images));
    assert_eq!(status.item("held_images").unwrap(), &serde_json::Value::from(held_images));
    assert_eq!(status.item("evicted").unwrap(), &serde_json::Value::from(evicted));
    assert_eq!(status.item("full").unwrap(), &serde_json::Value::from(full));
}

#[test]
fn test_a_running_fleets_image_is_kept() {
    let c = Node::new();
    let n = &c.effects;
    let live = n.stored(1);
    let spare = n.stored(9);
    record_prepared(n, "live", "running", &live);
    n.platform_value("imageStoreBytes", 4096.into());
    assert_sweep(&sweep(&c, 2. * HOUR), 1, 1, 1, true);
    assert_eq!(n.evicted(), [spare]);
    assert!(n.images().has(&live).unwrap());
    assert!(n.images().root.join(live).join("root.ext4").exists());
}

#[test]
fn test_a_stopped_fleets_image_is_not_held() {
    let c = Node::new();
    let n = &c.effects;
    let held = n.stored(1);
    let record = record_prepared(n, "held", "stopped", &held);
    n.platform_value("imageStoreBytes", 4096.into());
    assert_sweep(&sweep(&c, 40. * DAY), 0, 0, 1, false);
    assert_eq!(n.evicted(), [held.clone()]);
    assert_eq!(
        driver::doc::loads(&fs::read_to_string(record).unwrap())
            .unwrap()
            .item("tag")
            .unwrap()
            .as_str(),
        Some(held.as_str())
    );
}

#[test]
fn test_a_queued_fleets_image_is_kept() {
    let c = Node::new();
    let n = &c.effects;
    let queued = n.stored(1);
    record_prepared(n, "waits", "queued", &queued);
    n.platform_value("imageStoreBytes", 4096.into());
    assert_sweep(&sweep(&c, 2. * HOUR), 1, 1, 0, true);
    assert!(n.images().has(&queued).unwrap());
}

#[test]
fn test_a_tag_with_a_build_in_progress_is_kept() {
    let c = Node::new();
    let n = &c.effects;
    let tag = tag(1);
    n.give_bytes(&tag);
    n.sql().execute("INSERT INTO builds(tag,image,base,config,phase,workspace,submitted_by,created,updated) VALUES(?,'worker','golden','{}','queued','work','build-submit',0,0)",[&tag]).unwrap();
    n.platform_value("imageStoreBytes", 4096.into());
    let queued = sweep(&c, 2. * HOUR);
    assert_sweep(&queued, 0, 0, 0, false);
    assert!(n.images().root.join(&tag).join("root.ext4").exists());
    n.images()
        .put(
            &tag,
            &imagestore::ImageRecord { base: Some("golden".into()), at: Some(n.clock.get() - 90. * DAY), ..Default::default() },
        )
        .unwrap();
    fs::remove_file(n.images().root.join(".reserved").join(&tag)).unwrap();
    n.sql().execute(
        "UPDATE builds SET phase='building',submitted_by='some-fleet'",
        [],
    )
    .unwrap();
    assert_sweep(&sweep(&c, EVICTION_CHECK_SECONDS + 1.), 1, 1, 0, true);
    assert!(n.evicted().is_empty() && n.images().has(&tag).unwrap());
}

#[test]
fn test_a_prebuilt_image_is_held_until_it_has_been_unused_for_its_days() {
    let c = Node::new();
    let n = &c.effects;
    let tag = n.stored(1);
    n.images().mark_prebuilt(&tag, Some(n.clock.get()));
    n.platform_value("imageStorePrebuiltDays", 10.into());
    n.platform_value("imageStoreBytes", 4096.into());
    let held = sweep(&c, 9. * DAY);
    assert_sweep(&held, 1, 1, 0, true);
    assert!(n.evicted().is_empty());
    assert_sweep(&sweep(&c, 2. * DAY), 0, 0, 1, false);
    assert_eq!(n.evicted(), [tag]);
}

#[test]
fn test_over_budget_with_nothing_evictable_raises_the_signal_and_evicts_nothing() {
    let c = Node::new();
    let n = &c.effects;
    let tags = [n.stored(1), n.stored(2)];
    for (name, tag) in ["one", "two"].iter().zip(&tags) {
        record_prepared(n, name, "running", tag);
    }
    n.platform_value("imageStoreBytes", 4096.into());
    let first = sweep(&c, 2. * HOUR);
    let second = sweep(&c, EVICTION_CHECK_SECONDS + 1.);
    assert!(n.evicted().is_empty());
    assert_eq!(n.images().tags().unwrap(), tags);
    assert_eq!(
        n.events()
            .iter()
            .filter(|(k, _)| k == "image_store.full")
            .count(),
        1
    );
    n.platform_value("imageStoreBytes", (1024 * MIB as i64).into());
    assert_sweep(&first, 2, 2, 0, true);
    assert_sweep(&second, 2, 2, 0, true);
    assert_sweep(&sweep(&c, EVICTION_CHECK_SECONDS + 1.), 2, 2, 0, false);
}

#[test]
fn refused_image_status_is_retried() {
    let c = Node::new();
    let n = &c.effects;
    let tag = n.stored(1);
    n.platform_value("imageStoreBytes", 4096.into());
    n.refuse_status.set(true);
    let refused = sweep(&c, 2. * HOUR);
    assert!(n.images().has(&tag).unwrap());
    assert!(n.images().evicting().unwrap().is_empty());
    n.refuse_status.set(false);
    let retry = sweep(&c, EVICTION_CHECK_SECONDS + 1.);
    assert!(!n.images().has(&tag).unwrap());
    assert_sweep(&refused, 1, 0, 0, false);
    assert_sweep(&retry, 0, 0, 1, false);
}

#[test]
fn unprepared_fleet_joins_during_eviction() {
    let c = Node::new();
    let n = &c.effects;
    let tag = n.stored(1);
    n.platform_value("imageStoreBytes", 4096.into());
    let fleet = driver::doc::loads(&format!(
        r#"{{"spec":{{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{{"labels":{{}},"name":"second"}},"spec":{{"agents":[{{"id":"agent-0000","vm":"worker-0000"}}],"command":"test","images":{{"worker":{{"image":"{tag}"}}}},"lifetime":{{"finish":"cold","seconds":3600,"warnings":[]}},"model":{{"profile":"default"}},"priority":0,"state":"running","vms":[{{"id":"worker-0000","image":"worker","memoryMiB":512,"network":{{"capture":"connections","captureContent":false,"internet":false}},"vcpu":1}}],"volumes":{{"shared":{{"archive":true,"mount":"/shared","readOnly":false,"scope":"fleet"}}}}}}}},"phase":"building","prepared":0}}"#
    ))
    .unwrap();
    n.arriving.replace(Some(fleet));
    let status = sweep(&c, 2. * HOUR);
    assert!(c.effects.arriving.borrow().is_none());
    assert_sweep(&status, 1, 1, 0, true);
    assert!(c.effects.images().has(&tag).unwrap());
    assert!(c.effects.images().evicting().unwrap().is_empty());
    assert_eq!(
        c.image_pins(None, Some(false)).unwrap(),
        std::collections::BTreeSet::from([tag])
    );
}
