//! Shared test fakes for disk quota tests: `FakeXfs`, `Node` (a node root on a fake XFS
//! with `free`/`size` bytes and a controllable clock), and disk space stubs.
#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use multiplet_disk::disk_quota::{self, Backend, QuotaOptions, Quotas, Usage, Used};
use multiplet_disk::errors::{Error, Result};
use multiplet_disk::exports::system::atomic_json;
use multiplet_disk::system::locked;
use serde_json::{json, Value};

pub const MIB: i128 = disk_quota::MIB;
pub const GIB: i128 = 1024 * MIB;

#[derive(Default)]
pub struct FakeState {
    pub usage: Usage,
    pub limits: BTreeMap<String, (Value, Value)>,
    pub assigned: BTreeMap<String, Value>,
    pub skipped: HashMap<String, Vec<String>>,
    pub walks: Vec<String>,
    /// Every assign and limit, in order (the differential vectors compare it).
    pub calls: Vec<Value>,
}

type Failing = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// Labels by path: ``assigned`` is every tree walk (path: project), ``skipped`` the
/// names each walk left out. A path has the label of its nearest walked ancestor, as a
/// directory made under an inheriting one does.
#[derive(Default)]
pub struct FakeXfs {
    pub probe: Mutex<Option<PathBuf>>,
    pub fail_next: Mutex<Option<String>>,
    pub trace_reads: std::sync::atomic::AtomicBool,
    pub state: Mutex<FakeState>,
    /// Optional predicate selecting paths whose `assign` walk fails with `EIO` ("I/O error").
    pub failing: Mutex<Option<Failing>>,
    /// The filesystem's ``(free, size)`` bytes; a queued answer goes first. The paths asked are kept.
    pub space: Mutex<(i128, i128)>,
    pub queue: Mutex<VecDeque<(i128, i128)>>,
    pub asked: Mutex<Vec<PathBuf>>,
    /// Every export image limit set: ``(path, block bytes, inodes)``.
    pub inner_limits: Mutex<Vec<(PathBuf, num_bigint::BigInt, num_bigint::BigInt)>>,
}

impl FakeXfs {
    fn check_failure(&self, operation: &str) -> Result<()> {
        let mut fail = self.fail_next.lock().unwrap();
        if fail.as_deref() == Some(operation) {
            *fail = None;
            self.state.lock().unwrap().calls.push(json!(["failed", operation]));
            return Err(Error::os(5,"I/O error"));
        }
        Ok(())
    }

    pub fn set_usage(&self, project: i64, bytes: i128, inodes: i128) {
        self.state.lock().unwrap().usage.insert(project.into(), Used { bytes:bytes.into(), inodes:inodes.into() });
    }

    pub fn limits(&self) -> BTreeMap<i64, (i128, i128)> {
        self.state.lock().unwrap().limits.iter().map(|(id,(b,i))| (id.parse().unwrap(),(b.to_string().parse().unwrap(), i.to_string().parse().unwrap()))).collect()
    }

    pub fn limit_of(&self, project: i64) -> (i128, i128) {
        *self.limits().get(&project).unwrap_or_else(|| panic!("no limit was set on {project}"))
    }

    pub fn assigned(&self) -> BTreeMap<String, i64> {
        self.state.lock().unwrap().assigned.iter().map(|(p,id)|(p.clone(),id.as_i64().unwrap())).collect()
    }

    pub fn skipped(&self, path: &Path) -> Vec<String> {
        self.state.lock().unwrap().skipped[&multiplet_disk::exports::text::fsdecode(path.as_os_str())].clone()
    }

    pub fn walks(&self) -> Vec<String> {
        self.state.lock().unwrap().walks.clone()
    }

    fn stored_label(&self, path:&Path) -> Option<Value> {
        if self.trace_reads.load(std::sync::atomic::Ordering::Relaxed) { self.state.lock().unwrap().calls.push(json!(["label_of",multiplet_disk::exports::text::fsdecode(path.as_os_str())])); }
        let state = self.state.lock().unwrap();
        path.ancestors().find_map(|candidate|state.assigned.get(&multiplet_disk::exports::text::fsdecode(candidate.as_os_str())).cloned())
    }

    pub fn clear_walks(&self) {
        self.state.lock().unwrap().walks.clear();
    }

    pub fn unassign(&self, path: &Path) {
        self.state.lock().unwrap().assigned.remove(&multiplet_disk::exports::text::fsdecode(path.as_os_str()));
    }

    pub fn fail_where(&self, failing: Option<Failing>) {
        *self.failing.lock().unwrap() = failing;
    }

    pub fn take_calls(&self) -> Vec<Value> {
        std::mem::take(&mut self.state.lock().unwrap().calls)
    }
}

impl Backend for FakeXfs {
    fn mount(&self) -> String {
        "/data/multiplet".into()
    }

    fn assign(&self, path: &Path, project: num_bigint::BigInt, skip: &[&str]) -> Result<()> {
        let project: Value = serde_json::from_str(&project.to_string()).unwrap();
        let text = multiplet_disk::exports::text::fsdecode(path.as_os_str());
        if let Some(failing) = self.failing.lock().unwrap().as_ref() {
            if failing(&text) {
                return Err(Error::os(5, "I/O error"));
            }
        }
        if let Some(path) = self.probe.lock().unwrap().as_ref() {
            use std::os::fd::AsRawFd;
            let file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
            // A concurrent test may fork while the lock descriptor is open. The child
            // closes its inherited descriptor on exec.
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
            while unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } < 0 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::EWOULDBLOCK) || std::time::Instant::now() >= deadline {
                    return Err(Error::from_io(&error, None));
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            assert_eq!(unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) }, 0);
            self.state.lock().unwrap().calls.push(json!(["unlocked", text]));
        }
        let mut state = self.state.lock().unwrap();
        state.assigned.insert(text.clone(), project.clone());
        state.skipped.insert(text.clone(), skip.iter().map(|s| s.to_string()).collect());
        state.walks.push(text.clone());
        state.calls.push(Value::Array(vec![json!("assign"), json!(text), project.clone(), json!(skip)]));
        Ok(())
    }

    fn limit(&self, project: num_bigint::BigInt, block_bytes: num_bigint::BigInt, inodes: num_bigint::BigInt) -> Result<()> {
        self.limit_amounts(&project, &serde_json::from_str(&block_bytes.to_string()).unwrap(), &serde_json::from_str(&inodes.to_string()).unwrap())
    }

    fn limit_amounts(&self, project: &num_bigint::BigInt, block_bytes: &disk_quota::Amount, inodes: &disk_quota::Amount) -> Result<()> {
        self.check_failure("limit")?;
        let mut state = self.state.lock().unwrap();
        let project: Value = serde_json::from_str(&project.to_string()).unwrap();
        let block_bytes = json!(block_bytes);
        let inodes = json!(inodes);
        state.limits.insert(project.to_string(), (block_bytes.clone(), inodes.clone()));
        state.calls.push(Value::Array(vec![json!("limit"), project.clone(), block_bytes.clone(), inodes.clone()]));
        Ok(())
    }

    fn report(&self) -> Result<Usage> {
        self.check_failure("report")?;
        if self.trace_reads.load(std::sync::atomic::Ordering::Relaxed) { self.state.lock().unwrap().calls.push(json!(["report"])); }
        Ok(self.state.lock().unwrap().usage.clone())
    }

    fn label_of(&self, path: &Path) -> Option<(num_bigint::BigInt, bool)> {
        self.stored_label(path).and_then(|id|id.to_string().parse().ok().map(|n|(n,true)))
    }

    fn project_of(&self, path: &Path) -> num_bigint::BigInt {
        if self.trace_reads.load(std::sync::atomic::Ordering::Relaxed) {
            self.state.lock().unwrap().calls.push(json!(["project_of", multiplet_disk::exports::text::fsdecode(path.as_os_str())]));
        }
        self.stored_label(path).map(|id| id.to_string().parse().unwrap()).unwrap_or_default()
    }

    fn space(&self, path: &Path) -> Result<(i128, i128)> {
        self.asked.lock().unwrap().push(path.to_path_buf());
        Ok(self.queue.lock().unwrap().pop_front().unwrap_or(*self.space.lock().unwrap()))
    }

    fn limit_export(&self, path: &Path, block_bytes: num_bigint::BigInt, inodes: num_bigint::BigInt) -> Result<bool> {
        self.inner_limits.lock().unwrap().push((path.into(), block_bytes, inodes));
        Ok(false)
    }
}

pub fn spec(vms: usize, quota: Value) -> Value {
    let mut out = json!({"vms": (0..vms).map(|i| json!({"id": format!("vm-{i}")})).collect::<Vec<_>>()});
    if quota.as_object().map(|q| !q.is_empty()).unwrap_or(false) {
        out["diskQuota"] = quota;
    }
    out
}

pub struct NodeOptions {
    pub free: i128,
    pub size: i128,
    pub options: String,
    pub settings: Value,
}

impl Default for NodeOptions {
    fn default() -> Self {
        NodeOptions { free: 100 * GIB, size: 200 * GIB, options: "rw,attr2,prjquota".into(), settings: json!({}) }
    }
}

/// A node root on a fake XFS with ``free``/``size`` bytes.
pub struct Node {
    pub temp: tempfile::TempDir,
    pub root: PathBuf,
    pub mountinfo: PathBuf,
    pub config: Value,
    pub xfs: Arc<FakeXfs>,
    pub now: Arc<Mutex<f64>>,
    pub quotas: Arc<Quotas>,
}

impl Node {
    pub fn new() -> Self {
        Self::with(NodeOptions::default())
    }

    pub fn settings(settings: Value) -> Self {
        Self::with(NodeOptions { settings, ..Default::default() })
    }

    pub fn sized(free: i128, size: i128, settings: Value) -> Self {
        Self::with(NodeOptions { free, size, settings, ..Default::default() })
    }

    pub fn with(options: NodeOptions) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("control/projects")).unwrap();
        let mountinfo = root.join("mountinfo");
        std::fs::write(&mountinfo, format!(
            "1 0 8:1 / / rw - ext4 /dev/sda1 rw\n2 1 8:17 / {} rw,relatime - xfs /dev/sdb1 {}\n", root.display(), options.options)).unwrap();
        // No journal allowance unless a test asks: the tenant limit's arithmetic alone.
        let mut quota = json!({"reserveMiB": 10240, "journalMiB": 0, "journalAgentMiB": 0});
        for (key, value) in options.settings.as_object().cloned().unwrap_or_default() {
            quota[key] = value;
        }
        let config = json!({"controlRoot": root.join("control").to_string_lossy(), "hostRoot": root.join("host").to_string_lossy(), "diskQuota": quota});
        multiplet_config::set_thread(multiplet_config::from_platform(&config).0); // diskQuota is the store's now
        let xfs = Arc::new(FakeXfs::default());
        *xfs.space.lock().unwrap() = (options.free, options.size);
        let now = Arc::new(Mutex::new(1000.0));
        let clock = now.clone();
        let quotas = Arc::new(Quotas::new(config.clone(), QuotaOptions {
            backend: Some(xfs.clone()),
            mountinfo: mountinfo.clone(),
            clock: Arc::new(move || disk_quota::Amount::from_float(*clock.lock().unwrap()).unwrap()),
            ..Default::default()
        }).unwrap());
        Node { temp, root, mountinfo, config, xfs, now, quotas }
    }

    pub fn work(&self, name: &str) -> PathBuf {
        let path = self.root.join("control/projects").join(name);
        for sub in ["runtime", "volumes/shared", "vms/vm-0", "agents"] {
            std::fs::create_dir_all(path.join(sub)).unwrap();
        }
        path
    }

    pub fn registry(&self) -> Value {
        serde_json::from_str(&std::fs::read_to_string(self.root.join("host/disk-quota/projects.json")).unwrap()).unwrap()
    }

    pub fn record(&self, uid: &str) -> Value {
        self.registry()["fleets"][uid].clone()
    }

    pub fn write_registry(&self, registry: &Value) {
        atomic_json(&self.root.join("host/disk-quota/projects.json"), registry).unwrap();
    }

    /// Its run data was released (coldstore tier archived): the next sweep releases
    /// its project, as an admission's does.
    pub fn release(&self, uid: &str) {
        atomic_json(&self.work(uid).join("runtime/run-storage.json"), &json!({"local": {"state": "released", "revision": 1}})).unwrap();
        let _lock = locked(&self.quotas.root.join("lock")).unwrap();
        let mut registry = self.quotas.registry().unwrap();
        self.quotas.sweep(&mut registry).unwrap();
        self.quotas.save(&registry).unwrap();
    }

    pub fn advance(&self, seconds: f64) {
        *self.now.lock().unwrap() += seconds;
    }

    pub fn set_free(&self, free: i128) {
        self.xfs.space.lock().unwrap().0 = free;
    }

    pub fn fleet_status(&self, uid: &str) -> Value {
        disk_quota::fleet_status(Some(&self.config), uid).unwrap().expect("a published view")
    }

    pub fn node_status(&self) -> Value {
        disk_quota::node_status(Some(&self.config)).unwrap().expect("a published node view")
    }
}

/// ``record["key"]`` as an i64.
pub fn id(record: &impl serde::Serialize, key: &str) -> i64 {
    json!(record)[key].as_i64().unwrap_or_else(|| panic!("{key} is not an id"))
}

/// Hold an exclusive flock on ``path`` (made if missing) until dropped, then unlocked: a
/// child another test thread forked meanwhile shares the lock until its exec, and a close
/// alone would leave it held by that child.
pub fn hold(path: &Path) -> Held {
    use std::os::fd::AsRawFd;
    let file = std::fs::OpenOptions::new().append(true).create(true).open(path).unwrap();
    assert_eq!(unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) }, 0);
    Held(file)
}

pub struct Held(std::fs::File);

impl Drop for Held {
    fn drop(&mut self) {
        unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&self.0), libc::LOCK_UN) };
    }
}

pub fn assert_error(result: Result<impl std::fmt::Debug>, capacity: bool, contains: &str) -> Error {
    let error = result.expect_err("an error");
    assert!(error.is_control(), "{error:?}");
    assert_eq!(error.is_capacity(), capacity, "{error:?}");
    assert!(error.to_string().contains(contains), "{error} does not contain {contains}");
    error
}

pub mod imagesys;

pub fn decode<T: serde::de::DeserializeOwned>(value: Value) -> T {
    serde_json::from_value(value).unwrap()
}
