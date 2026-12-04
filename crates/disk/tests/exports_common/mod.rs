//! What the tests share: a /proc and markers of their own, a cgroup tree in a temp
//! directory behind the node's `nfs::Host`, and the export module with private locks.
#![allow(dead_code)]

pub mod tree;

use multiplet_disk::exports::errors::{Error, Result};
use multiplet_disk::exports::unmounts::Unmounts;
use multiplet_disk::exports::{exportfs, nfs, sealed};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| item.to_string()).collect()
}

pub fn p(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

pub fn now() -> f64 {
    multiplet_kernel::clock::wall_time()
}

pub const UPTIME: f64 = 100_000.0;
pub const TICKS: f64 = 100.0;

/// A /proc: per task, `stat` (state, start time), `status` (its context switches) and
/// `stack`.
#[derive(Clone)]
pub struct FakeProc {
    pub root: PathBuf,
}

impl FakeProc {
    pub fn new(root: &Path) -> Self {
        std::fs::create_dir_all(root).unwrap();
        std::fs::write(root.join("uptime"), format!("{UPTIME} 0.0\n")).unwrap();
        FakeProc { root: root.to_path_buf() }
    }

    pub fn start_of(age: f64) -> i64 {
        ((UPTIME - age) * TICKS) as i64
    }

    pub fn task(&self, pid: i64, command: &str, state: &str, age: f64, stack: &str, switches: i64) {
        self.raw(pid, command, state, FakeProc::start_of(age), stack, switches)
    }

    pub fn raw(&self, pid: i64, command: &str, state: &str, start: i64, stack: &str, switches: i64) {
        let folder = self.root.join(pid.to_string());
        std::fs::create_dir_all(&folder).unwrap();
        self.stat(pid, command, state, start);
        self.switches(pid, command, switches);
        std::fs::write(folder.join("stack"), stack).unwrap();
    }

    /// Only the `stat` of a task: its command, state and start time.
    pub fn stat(&self, pid: i64, command: &str, state: &str, start: i64) {
        let zeros = vec!["0"; 18].join(" ");
        std::fs::write(self.root.join(pid.to_string()).join("stat"), format!("{pid} ({command}) {state} {zeros} {start} 0 0 0\n")).unwrap();
    }

    /// Only the `status` of a task: its voluntary context switches.
    pub fn switches(&self, pid: i64, command: &str, switches: i64) {
        std::fs::write(self.root.join(pid.to_string()).join("status"), format!("Name:\t{command}\nvoluntary_ctxt_switches:\t{switches}\nnonvoluntary_ctxt_switches:\t3\n")).unwrap();
    }

    /// Run `change` on another thread as soon as something has read `file` of task `pid`
    /// and closed it: between the two looks of an unmount guard that confirms what it saw.
    pub fn after_read(&self, pid: i64, file: &str, change: impl FnOnce() + Send + 'static) -> std::thread::JoinHandle<()> {
        let path = std::ffi::CString::new(p(&self.root.join(pid.to_string()).join(file))).unwrap();
        let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC) };
        assert!(fd >= 0 && unsafe { libc::inotify_add_watch(fd, path.as_ptr(), libc::IN_CLOSE_NOWRITE) } >= 0);
        std::thread::spawn(move || {
            let mut event = [0u8; 256];
            assert!(unsafe { libc::read(fd, event.as_mut_ptr().cast(), event.len()) } > 0);
            unsafe { libc::close(fd) };
            change();
        })
    }

    pub fn gone(&self, pid: i64) {
        std::fs::remove_dir_all(self.root.join(pid.to_string())).unwrap();
    }
}

/// A /proc and a markers directory of the test's own (never the node's), no
/// confirmation wait, no held clean look.
pub struct Scratch {
    pub dir: tempfile::TempDir,
    pub base: PathBuf,
    pub proc: FakeProc,
}

impl Scratch {
    pub fn new() -> (Scratch, Unmounts) {
        let dir = tempfile::Builder::new().prefix("mp-unmounts-").tempdir().unwrap();
        let base = dir.path().to_path_buf();
        let proc = FakeProc::new(&base.join("proc"));
        let mut guard = Unmounts::new();
        guard.proc = proc.root.clone();
        guard.markers = base.join("markers");
        guard.confirm_s = 0.0;
        guard.clean_s = 0.0;
        guard.drain_since = base.join("drain.json");
        guard.waits = base.join("waits.json");
        (Scratch { dir, base, proc }, guard)
    }
}

type Probe = Box<dyn Fn(&str, u16, f64) -> bool + Send + Sync>;
type Group = Box<dyn Fn(&str, &Value) -> Result<PathBuf> + Send + Sync>;

/// The node's side of `nfs::Host` over a cgroup tree in a directory of the test's.
pub struct FakeHost {
    pub root: PathBuf,
    pub nfs_cg: PathBuf,
    pub group: Option<Group>,
    pub probe: Probe,
    /// The launcher; the default only marks the command (`IN_GROUP <group> ...`).
    pub in_group: Option<Box<dyn Fn(&Path, Vec<String>) -> Vec<String> + Send + Sync>>,
}

impl FakeHost {
    pub fn new(cgroup_root: &Path) -> Self {
        FakeHost { root: cgroup_root.to_path_buf(), nfs_cg: cgroup_root.join("nfs"), group: None, probe: Box::new(|_, _, _| true), in_group: None }
    }
}

impl nfs::Host for FakeHost {
    fn vms_root(&self) -> PathBuf {
        self.root.clone()
    }
    fn nfs_cg(&self) -> PathBuf {
        self.nfs_cg.clone()
    }
    fn nfs_group(&self, uid: &str, config: &Value) -> Result<PathBuf> {
        match &self.group {
            Some(hook) => hook(uid, config),
            None => {
                let group = self.nfs_cg.join(uid);
                std::fs::create_dir_all(&group).map_err(|e| Error::from_io(&e, Some(&group)))?;
                Ok(group)
            }
        }
    }
    fn in_group(&self, group: &Path, argv: Vec<String>) -> Vec<String> {
        if let Some(hook) = &self.in_group {
            return hook(group, argv);
        }
        let mut out = vec!["IN_GROUP".to_string(), p(group)];
        out.extend(argv);
        out
    }
    fn probe(&self, address: &str, port: u16, timeout: f64) -> bool {
        (self.probe)(address, port, timeout)
    }
}

/// An `Nfs` over `host`, its export locks in `locks`.
pub fn nfs_with(host: FakeHost, locks: &Path) -> nfs::Nfs {
    let guard = Arc::new(Unmounts::new());
    let sealed = Arc::new(sealed::Sealed::new(guard.clone()));
    nfs::Nfs::new(Arc::new(host), sealed, Arc::new(real_exportfs(locks)), guard)
}

/// A host for the root-only tests that start a real server in a real cgroup: the
/// launcher is a shell that enters the group before exec, and "answers" is the node's
/// RPC NULL probe.
pub fn live_host(cgroup_root: &Path) -> FakeHost {
    let mut host = FakeHost::new(cgroup_root);
    host.in_group = Some(Box::new(|group, argv| {
        let mut command = strings(&["/bin/sh", "-c", "echo $$ > \"$0/cgroup.procs\" && exec \"$@\"", &p(group)]);
        command.extend(argv);
        command
    }));
    host.probe = Box::new(|address, port, timeout| accepts(address, port, timeout));
    host
}

pub fn accepts(address: &str, port: u16, timeout: f64) -> bool {
    hostmisc::storage_health::probe(address, port, timeout).ready
}

/// Run `argv`, which must succeed: its stdout.
pub fn sh(argv: &[&str]) -> String {
    let out = std::process::Command::new(argv[0]).args(&argv[1..]).output().unwrap_or_else(|e| panic!("{argv:?}: {e}"));
    assert!(out.status.success(), "{argv:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// The same with `check=False`: `(returncode ok, stdout, stderr)`.
pub fn sh_unchecked(argv: &[&str]) -> (bool, String, String) {
    match std::process::Command::new(argv[0]).args(&argv[1..]).output() {
        Ok(out) => (out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned()),
        Err(error) => (false, String::new(), error.to_string()),
    }
}

/// The module as the node runs it, its export locks in a directory of the test's own
/// (never the node's, which a live host service holds).
pub fn real_exportfs(locks: &Path) -> exportfs::Exportfs {
    let mut x = exportfs::Exportfs::new(Arc::new(Unmounts::default()));
    x.locks = locks.to_path_buf();
    x
}


/// All node and archive sources. Exclude Cargo build directories and tests.
pub fn production_sources() -> Vec<PathBuf> {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut dirs: Vec<_> = std::fs::read_dir(crates).unwrap().map(|c| c.unwrap().path().join("src")).filter(|p| p.is_dir()).collect();
    let mut files = Vec::new();
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() { dirs.push(path); }
            else if path.extension().is_some_and(|e| e == "rs") { files.push(path); }
        }
    }
    files
}



/// Re-execute just this test with the libc shim loaded before startup.
pub fn under_shim(setting: Option<&str>) -> bool {
    if std::env::var_os("EXPORTS_SHIM_CHILD").is_some() { return false; }
    static LIB: std::sync::OnceLock<(tempfile::TempDir,PathBuf)> = std::sync::OnceLock::new();
    let (_,lib) = LIB.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        let lib = dir.path().join("exports-faults.so");
        assert!(std::process::Command::new("cc").args(["-shared","-fPIC","-O2","tests/data/io_fault_inject.c","-ldl","-o"]).arg(&lib).status().unwrap().success());
        (dir,lib)
    });
    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact",std::thread::current().name().unwrap(),"--nocapture"])
        .env("EXPORTS_SHIM_CHILD","1").env("LD_PRELOAD",lib);
    if let Some(name) = setting { cmd.env(name,"1"); }
    assert!(cmd.status().unwrap().success());
    true
}

pub fn export_entries(
    cidr: &str,
    registry: Option<&Path>,
    vms: &[serde_json::Value],
    addresses: &serde_json::Value,
    volumes: &[serde_json::Value],
) -> multiplet_disk::exports::Result<Vec<multiplet_disk::exports::nfs::Entry>> {
    multiplet_disk::exports::nfs::exports(cidr, registry, &request(vms, addresses, volumes)?)
}

/// The typed export request of a fleet's VMs, addresses and volumes as JSON.
pub fn request(vms: &[serde_json::Value], addresses: &serde_json::Value, volumes: &[serde_json::Value]) -> multiplet_disk::exports::Result<multiplet_disk::exports::nfs::ExportRequest> {
    let invalid = |e: serde_json::Error| multiplet_disk::exports::Error::control(format!("Invalid NFS export: {e}"));
    let ids = vms.iter().map(|vm| vm["id"].as_str().map(str::to_owned).ok_or_else(|| multiplet_disk::exports::Error::control("a VM without an id"))).collect::<multiplet_disk::exports::Result<_>>()?;
    multiplet_disk::exports::nfs::ExportRequest::new(ids, serde_json::from_value(addresses.clone()).map_err(invalid)?, serde_json::from_value(volumes.to_vec().into()).map_err(invalid)?)
}

pub fn euid() -> u32 {
    unsafe { libc::geteuid() }
}

/// A stand-in for an unmounted image in `directory`: its file, with the marker where
/// this test may set it (as root, which alone sees it).
pub fn fake_image(directory: &Path) {
    let image = directory.join(exportfs::IMAGE);
    std::fs::write(&image, b"").unwrap();
    if euid() == 0 {
        let status = std::process::Command::new("setfattr").args(["-n", exportfs::MARK, "-v", "1"]).arg(&image).status();
        assert!(status.map(|s| s.success()).unwrap_or(false), "setfattr");
    }
}
