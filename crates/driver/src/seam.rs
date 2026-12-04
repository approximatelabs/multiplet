//! Production effect traits of the host driver: one trait per privileged host subsystem
//! (`Network`, `Vms`, `Harness`, `Egress`, `Storage`, `Exportfs`, `Nfs`, `Os`, `Process`).
//!
//! Test-only recording fakes (`Recorder`, `FakeProcess`, `Deps::recorded`) live in
//! `testing` and are compiled only under `#[cfg(any(test, feature = "testing"))]`.

#[cfg(any(test, feature = "testing"))]
pub use testing::*;

use crate::errors::{Error, Result};
use crate::system::ProcessIdentity;
use kernel::permission::Permission;
use kernel::process::Identity;
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub use hostbase::sync::Event;

pub type BusyFn<'a> = &'a (dyn Fn(&str) -> Result<bool> + Sync);
pub type StageFn<'a> = &'a (dyn Fn(&str) -> Result<()> + Sync);
pub type ProgressFn<'a> = &'a (dyn Fn(&str, &[(&str, i64)]) -> Result<()> + Sync);

/// Host networking, TAP preparation, and published host port reservations.
pub trait Network: Send + Sync {
    /// Complete each VM's network setup (including WireGuard exit) from `network::record`.
    fn setup(
        &self,
        uid: &str,
        work: &Path,
        vms: &[network::policy::Vm],
        publish: Option<&network::ports::Policy>,
    ) -> Result<()>;
    /// Tear down every link/rule recorded for `work`, then release its slot.
    fn teardown(&self, uid: &str, work: &Path, progress: Option<ProgressFn<'_>>) -> Result<()>;
    fn retire(&self, uid: &str, work: &Path, active_ids: &BTreeSet<String>) -> Result<()>;
    fn taps(&self, addresses: &[network::network::Address]) -> Result<()>;
    /// Claim the VMs' published host ports (iptables DNAT, bind probes).
    fn reserve_ports(
        &self,
        vms: &[network::policy::Vm],
        allocations: &[network::ports::Allocation],
        previous: Option<&network::ports::Allocation>,
        rules: &network::ports::Policy,
        uid: &str,
        live: &BTreeSet<String>,
    ) -> Result<()>;
}

/// Firecracker VMs, cgroups, disks, and guest SSH.
pub trait Vms: Send + Sync {
    fn prepare_root(&self, control_cpus: Option<&[i64]>, reserve_mib: i64) -> Result<()>;
    fn sweep_harness(&self, busy: BusyFn<'_>) -> Result<i64>;
    #[allow(clippy::too_many_arguments)]
    fn start(
        &self,
        uid: &str,
        work: &Path,
        vm: &resources::vms::VmSpec,
        address: &network::network::Address,
        config: &resources::vms::Platform,
        image: &Path,
        tap_prepared: Option<bool>,
        balloon_mib: Option<i64>,
        disk_model: Option<&str>,
        permission: Option<&Permission>,
    ) -> Result<()>;
    fn ready(
        &self,
        work: &Path,
        vm: &resources::vms::VmSpec,
        address: &network::network::Address,
    ) -> Result<()>;
    fn settle_cpu(&self, uid: &str, vm: &resources::vms::VmSpec) -> Result<()>;
    #[allow(clippy::too_many_arguments)]
    fn ssh(
        &self,
        address: &network::network::Address,
        key: &Path,
        known_hosts: &Path,
        command: &str,
        timeout: f64,
        check: Option<bool>,
        permission: Option<&Permission>,
        vm_id: Option<&str>,
    ) -> Result<String>;
    fn stop(
        &self,
        work: &Path,
        vm_id: &str,
        address: &network::network::Address,
        mode: Option<&str>,
        operation_id: Option<&str>,
    ) -> Result<resources::vms::records::StopReport>;
    fn remove_fleet_cgroup(&self, uid: &str) -> Result<()>;
    fn services_group(&self, config: &resources::vms::Platform) -> Result<Option<PathBuf>>;
    fn renew_guest_boot(
        &self,
        work: &Path,
        vms: &[String],
        config: &resources::vms::Platform,
    ) -> Result<()>;
    fn startup(
        &self,
        work: &Path,
        vm: &resources::vms::VmSpec,
        address: &network::network::Address,
        permission: Option<&Permission>,
    ) -> Result<()>;
    fn prepare_disk(
        &self,
        work: &Path,
        vm: &resources::vms::VmSpec,
        address: &network::network::Address,
        image: &Path,
        config: &resources::vms::Platform,
    ) -> Result<()>;
    /// The fleet's harness group and slot, where they exist.
    fn harness_found(&self, uid: &str) -> Result<(Option<PathBuf>, Option<PathBuf>)>;
}

/// Agent harness lifecycle and model-cache admission.
pub trait Harness: Send + Sync {
    fn message(
        &self,
        work: &Path,
        operation: &str,
        targets: &[String],
        payload: &Value,
    ) -> Result<()>;
    #[allow(clippy::too_many_arguments)]
    fn start(
        &self,
        uid: &str,
        work: &Path,
        spec: &harness::doc::Fleet,
        addresses: &network::network::AddressMap,
        config: &Value,
        abandon: Option<&Event>,
        stage: StageFn<'_>,
        selected_config: Option<&Value>,
        permission: Option<&Permission>,
    ) -> Result<()>;
    fn cache_admit(
        &self,
        uid: &str,
        work: &Path,
        spec: &harness::doc::Fleet,
        config: &Value,
    ) -> Result<Vec<PathBuf>>;
    fn record_memory(&self, work: &Path, group: &Path) -> Result<()>;
    fn pause(&self, work: &Path, request_id: Option<&str>) -> Result<()>;
    fn configuration_preflight(
        &self,
        spec: &harness::doc::Fleet,
        config: &Value,
        work: &Path,
    ) -> Result<()>;
    fn settle_burst(&self, uid: &str, work: &Path, config: &Value) -> Result<()>;
}

/// What the egress proxy is started with.
pub struct ProxyStart<'a> {
    pub confdir: &'a Path,
    pub port: i64,
    pub record_dir: &'a Path,
    pub fleet: &'a str,
    pub capture_content: bool,
    pub log_path: &'a Path,
    pub source_ip: Option<&'a str>,
    pub policy: &'a Path,
    pub group: Option<&'a Path>,
    pub skip_ca: bool,
}

/// Starts the fleet's egress proxy process (a separate program); answers its pid. The
/// policy, certificate authority and port are the network crate's, called directly.
pub trait Egress: Send + Sync {
    fn start_proxy(&self, start: &ProxyStart<'_>) -> Result<i64>;
}

/// The node's shared storage and its runner of the fleets' archive, release and restore
/// jobs: the host's installed NFS server, and state the service holds (the runner it wakes).
pub trait Storage: Send + Sync {
    /// The shared storage's readiness record (`ready`, `detail`, ...).
    fn health_status(&self) -> Result<Value>;
    /// Why a start of the fleet waits on its run data (a restore, its last stop's
    /// snapshot), or `None` when ready to start.
    fn before_start(&self, work: &Path, config: &Value) -> Result<Option<String>>;
    /// A change of the fleet's storage record (`stopped`, `start`, `delete`,
    /// `verified` of `archive`) or its `status`: the record and, for a start, why it waits.
    fn storage(&self, action: &str, work: &Path, fleet: &str, archive: Option<u64>) -> Result<Value>;
}

/// Per-fleet export images (`multiplet_disk::exports::exportfs`).
pub trait Exportfs: Send + Sync {
    fn settle_all(&self, work: &Path) -> Result<()>;
    fn thaw(&self, work: &Path) -> Result<()>;
    fn mounted(&self, path: &Path) -> Result<bool>;
    fn ours(&self, image: &Path) -> Result<bool>;
    fn limit(&self, path: &Path, block_bytes: i64, inodes: i64) -> Result<()>;
    fn ensure(&self, path: &Path, read_only: Option<bool>, adopt: Option<bool>) -> Result<bool>;
    fn let_go(&self, work: &Path) -> Result<bool>;
    fn mount_workspace(&self, work: &Path) -> Result<usize>;
    fn exports(&self, work: &Path) -> Result<Vec<String>>;
    fn unavailable(&self, path: &Path) -> Result<Option<String>>;
    fn mounted_images(&self, root: &Path) -> Result<usize>;
    fn release(&self, path: &Path) -> Result<bool>;
    /// `statvfs(path).f_flag & ST_RDONLY != 0`.
    fn read_only(&self, path: &Path) -> Result<bool>;
}

/// The fleet's file server (`multiplet_disk::exports::nfs::Nfs`): it mounts its state tmpfs
/// and starts in the fleet's NFS cgroup, which needs root.
pub trait Nfs: Send + Sync {
    fn serve(
        &self,
        uid: &str,
        work: &Path,
        slot: u32,
        request: &multiplet_disk::exports::nfs::ExportRequest,
        config: &Value,
        registry: Option<&Path>,
    ) -> Result<()>;
    fn stop(&self, uid: &str, work: &Path) -> Result<()>;
}

/// A child the driver started.
pub trait Process: Send {
    fn pid(&self) -> i64;
    fn poll(&mut self) -> Option<i32>;
}

/// The operating system boundary of the host driver (clocks, processes, signals, subprocesses).
pub trait Os: Send + Sync {
    fn spawn_harness(&self, job: Box<dyn FnOnce() + Send>) -> Result<Box<dyn FnOnce() + Send>> {
        let thread = std::thread::Builder::new()
            .name("harness-start".into())
            .spawn(job)
            .map_err(|_| Error::new("Runtime", "can't start new thread"))?;
        Ok(Box::new(move || {
            let _ = thread.join();
        }))
    }
    fn time(&self) -> f64;
    fn monotonic(&self) -> f64;
    fn setup_monotonic(&self) -> f64 {
        self.monotonic()
    }
    fn setup_sleep(&self, seconds: f64) {
        self.sleep(seconds)
    }
    fn sleep(&self, seconds: f64);
    fn time_ns(&self) -> i128;
    fn alive(&self, identity: Option<&Identity>) -> bool;
    fn process_identity(&self, pid: i64) -> Option<ProcessIdentity>;
    fn signal_owned(&self, identity: &Identity, signum: i32) -> Result<bool>;
    fn run(&self, argv: &[std::ffi::OsString], timeout: f64) -> Result<String>;
    fn getpid(&self) -> i64;
    fn geteuid(&self) -> u32;
    fn waitpid_nohang(&self, pid: i64) -> Result<()>;
    fn which(&self, name: &str) -> Option<String>;
    fn popen(
        &self,
        argv: &[std::ffi::OsString],
        stdout: Option<&std::fs::File>,
        stderr: &std::fs::File,
    ) -> Result<Box<dyn Process>>;
    fn launcher(&self) -> Vec<String>;
    fn connection_log(&self) -> Vec<String>;
    fn worker_command(&self, launcher: &Path, config: &Path, job: &Path) -> Vec<std::ffi::OsString> {
        [launcher, config, Path::new("--work"), job]
            .map(|p| p.as_os_str().to_owned())
            .into()
    }
    fn stderr(&self, line: &str);
    fn print_exc(&self, error: &Error);
}

/// Production effect handles passed into [`Deps::live`].
#[derive(Clone)]
pub struct LiveDeps {
    pub os: Arc<dyn Os>,
    pub network: Arc<dyn Network>,
    pub images: Arc<multiplet_disk::images::Images>,
    pub vms: Arc<dyn Vms>,
    pub harness: Arc<dyn Harness>,
    pub egress: Arc<dyn Egress>,
    pub storage: Arc<dyn Storage>,
    pub quotas: Arc<multiplet_disk::disk_quota::Quotas>,
    pub exportfs: Arc<dyn Exportfs>,
    pub nfs: Arc<dyn Nfs>,
    pub unmounts: Arc<multiplet_disk::exports::unmounts::Unmounts>,
    pub ledger: Arc<dyn nodecore::memory_failures::Ledger + Send + Sync>,
}

/// Every effect handle of the driver.
#[derive(Clone)]
pub struct Deps {
    pub os: Arc<dyn Os>,
    pub network: Arc<dyn Network>,
    /// The fleet images (base copies, the image store, keys); its `Sys` does what only
    /// root can (a loop mount, its unmount, e2fsprogs confined).
    pub images: Arc<multiplet_disk::images::Images>,
    pub vms: Arc<dyn Vms>,
    pub harness: Arc<dyn Harness>,
    pub egress: Arc<dyn Egress>,
    pub storage: Arc<dyn Storage>,
    /// The disk quotas (crate `disk`); its backend (xfs_quota, project labels) is the boundary.
    pub quotas: Arc<multiplet_disk::disk_quota::Quotas>,
    pub exportfs: Arc<dyn Exportfs>,
    pub nfs: Arc<dyn Nfs>,
    /// The node's unmount guard (stuck unmounts, a writeback drain), shared with exports.
    pub unmounts: Arc<multiplet_disk::exports::unmounts::Unmounts>,
    pub ledger: Arc<dyn nodecore::memory_failures::Ledger + Send + Sync>,
    /// Test-only method hooks (never compiled into production binaries).
    #[cfg(any(test, feature = "testing"))]
    pub hooks: Option<Arc<Recorder>>,
}

impl Deps {
    /// Construct production driver dependencies with no test hooks.
    pub fn live(live: LiveDeps) -> Self {
        Self {
            os: live.os,
            network: live.network,
            images: live.images,
            vms: live.vms,
            harness: live.harness,
            egress: live.egress,
            storage: live.storage,
            quotas: live.quotas,
            exportfs: live.exportfs,
            nfs: live.nfs,
            unmounts: live.unmounts,
            ledger: live.ledger,
            #[cfg(any(test, feature = "testing"))]
            hooks: None,
        }
    }
}

#[cfg(any(test, feature = "testing"))]
mod testing {
    // Test-only recording fakes for every host driver effect trait (`Recorder`, `FakeProcess`,
    // `Deps::recorded`). Compiled only under `#[cfg(any(test, feature = "testing"))]`.

    use super::{
        BusyFn, Deps, Egress, Event, Exportfs, Harness, Network, Nfs, Os, Process, ProgressFn,
        ProxyStart, StageFn, Storage, Vms,
    };
    use crate::errors::{Error, Result};
    use crate::system::{self, ProcessIdentity};
    use kernel::permission::Permission;
    use kernel::process::Identity;
    use serde::Deserialize as _;
    use serde_json::Value;
    use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    /// One argument of a recorded seam call: a JSON value, or a callback/event.
    pub enum Arg<'a> {
        Json(Value),
        Busy(BusyFn<'a>),
        Stage(StageFn<'a>),
        Progress(ProgressFn<'a>),
        Event(&'a Event),
    }

    impl Arg<'_> {
        /// What the call record holds for it.
        pub fn recorded(&self) -> Value {
            match self {
                Arg::Json(value) => value.clone(),
                Arg::Busy(_) | Arg::Stage(_) | Arg::Progress(_) => Value::String("<callable>".into()),
                Arg::Event(_) => Value::String("<event>".into()),
            }
        }
    }

    pub trait ToArg {
        fn to_arg(&self) -> Option<Arg<'_>>;
    }

    /// A typed argument is recorded as its JSON.
    macro_rules! serde_arg {
        ($($t:ty),*) => { $( impl ToArg for $t { fn to_arg(&self) -> Option<Arg<'_>> { serde_json::to_value(self).ok().map(Arg::Json) } } )* };
    }

    impl ToArg for &Value {
        fn to_arg(&self) -> Option<Arg<'_>> {
            Some(Arg::Json((*self).clone()))
        }
    }
    impl ToArg for &Permission {
        fn to_arg(&self) -> Option<Arg<'_>> {
            Some(Arg::Json(serde_json::to_value(self).unwrap_or_default()))
        }
    }
    serde_arg!(
        bool,
        i64,
        u32,
        u64,
        usize,
        f64,
        String,
        &str,
        &[String],
        &[i64],
        &BTreeSet<String>,
        &BTreeMap<String, crate::observe::UtilizationRow>,
        &harness::doc::Fleet,
        &resources::vms::Platform,
        &resources::vms::VmSpec,
        &network::network::Address,
        &[network::network::Address],
        &[network::policy::Vm],
        &[network::ports::Allocation],
        &network::ports::Allocation,
        &network::ports::Policy,
        &network::network::AddressMap,
        &multiplet_disk::exports::nfs::ExportRequest
    );
    impl ToArg for &Path {
        fn to_arg(&self) -> Option<Arg<'_>> {
            Some(Arg::Json(crate::system::lexical(self).to_string_lossy().as_ref().into()))
        }
    }
    impl ToArg for &[PathBuf] {
        fn to_arg(&self) -> Option<Arg<'_>> {
            Some(Arg::Json(Value::Array(
                self.iter()
                    .map(|p| p.to_string_lossy().as_ref().into())
                    .collect(),
            )))
        }
    }
    impl<'b> ToArg for BusyFn<'b> {
        fn to_arg(&self) -> Option<Arg<'_>> {
            Some(Arg::Busy(*self))
        }
    }
    impl<'b> ToArg for StageFn<'b> {
        fn to_arg(&self) -> Option<Arg<'_>> {
            Some(Arg::Stage(*self))
        }
    }
    impl<'b> ToArg for ProgressFn<'b> {
        fn to_arg(&self) -> Option<Arg<'_>> {
            Some(Arg::Progress(*self))
        }
    }
    impl ToArg for &Event {
        fn to_arg(&self) -> Option<Arg<'_>> {
            Some(Arg::Event(self))
        }
    }
    impl<T: ToArg> ToArg for Option<T> {
        fn to_arg(&self) -> Option<Arg<'_>> {
            self.as_ref().and_then(|value| value.to_arg())
        }
    }

    trait FromRet: Sized {
        fn from_ret(value: Value) -> Result<Self>;
    }
    impl FromRet for Value {
        fn from_ret(value: Value) -> Result<Value> {
            Ok(value)
        }
    }
    impl FromRet for String {
        fn from_ret(value: Value) -> Result<Self> {
            match value {
                Value::String(s) => Ok(s),
                Value::Null => Ok(String::new()),
                other => Err(Error::type_error(format!(
                    "expected string data, got {}",
                    spec::json::type_name(&other)
                ))),
            }
        }
    }
    impl FromRet for Option<String> {
        fn from_ret(value: Value) -> Result<Self> {
            match value {
                Value::Null => Ok(None),
                Value::String(s) => Ok(Some(s)),
                other => Err(Error::type_error(format!(
                    "expected optional str, found {}",
                    spec::json::type_name(&other)
                ))),
            }
        }
    }
    impl FromRet for Vec<String> {
        fn from_ret(value: Value) -> Result<Self> {
            crate::driver::typed(value)
        }
    }
    impl FromRet for i64 {
        fn from_ret(value: Value) -> Result<Self> {
            value
                .as_number()
                .and_then(kernel::lenient::whole)
                .ok_or_else(|| Error::type_error(format!("expected an integer, found {value}")))
        }
    }
    impl FromRet for usize {
        fn from_ret(value: Value) -> Result<Self> {
            let n = i64::from_ret(value)?;
            usize::try_from(n).map_err(|_| Error::value(format!("expected non-negative count, found {n}")))
        }
    }
    impl FromRet for () {
        fn from_ret(_: Value) -> Result<()> {
            Ok(())
        }
    }
    impl FromRet for bool {
        fn from_ret(value: Value) -> Result<bool> {
            Ok(crate::truthy(Some(&value)))
        }
    }
    impl FromRet for resources::vms::records::StopReport {
        fn from_ret(value: Value) -> Result<Self> {
            crate::driver::typed(value)
        }
    }
    impl FromRet for PathBuf {
        fn from_ret(value: Value) -> Result<PathBuf> {
            match value {
                Value::String(s) => Ok(PathBuf::from(s)),
                other => Err(Error::type_error(format!(
                    "expected path or string, got {}",
                    spec::json::type_name(&other)
                ))),
            }
        }
    }
    impl FromRet for Vec<PathBuf> {
        fn from_ret(value: Value) -> Result<Vec<PathBuf>> {
            match value {
                Value::Array(items) => items.into_iter().map(PathBuf::from_ret).collect(),
                other => Err(Error::type_error(format!("expected a list of paths, found {other}"))),
            }
        }
    }
    impl FromRet for Option<PathBuf> {
        fn from_ret(value: Value) -> Result<Option<PathBuf>> {
            match value {
                Value::Null => Ok(None),
                other => PathBuf::from_ret(other).map(Some),
            }
        }
    }
    impl FromRet for (Option<PathBuf>, Option<PathBuf>) {
        fn from_ret(value: Value) -> Result<Self> {
            match value {
                Value::Array(pair) if pair.len() == 2 => {
                    let mut pair = pair.into_iter();
                    Ok((
                        Option::<PathBuf>::from_ret(pair.next().unwrap())?,
                        Option::<PathBuf>::from_ret(pair.next().unwrap())?,
                    ))
                }
                other => Err(Error::type_error(format!("expected a pair of paths, found {other}"))),
            }
        }
    }

    /// One recorded call.
    pub struct Call<'a> {
        pub name: &'static str,
        pub args: Vec<(&'static str, Arg<'a>)>,
    }

    impl Call<'_> {
        pub fn record(&self) -> Value {
            self.args
                .iter()
                .map(|(name, arg)| (name.to_string(), arg.recorded()))
                .collect()
        }
        pub fn arg(&self, name: &str) -> Option<&Arg<'_>> {
            self.args.iter().find(|(n, _)| *n == name).map(|(_, a)| a)
        }
        pub fn get(&self, name: &str) -> Value {
            match self.arg(name) {
                Some(Arg::Json(value)) => value.clone(),
                _ => Value::Null,
            }
        }
        pub fn str(&self, name: &str) -> String {
            match self.get(name) {
                Value::String(s) => s,
                other => other.to_string(),
            }
        }
        pub fn path(&self, name: &str) -> PathBuf {
            PathBuf::from(self.str(name))
        }
        pub fn stage(&self, name: &str) -> Option<StageFn<'_>> {
            if let Some(Arg::Stage(f)) = self.arg(name) {
                Some(*f)
            } else {
                None
            }
        }
        pub fn busy(&self, name: &str) -> Option<BusyFn<'_>> {
            if let Some(Arg::Busy(f)) = self.arg(name) {
                Some(*f)
            } else {
                None
            }
        }
        pub fn progress(&self, name: &str) -> Option<ProgressFn<'_>> {
            if let Some(Arg::Progress(f)) = self.arg(name) {
                Some(*f)
            } else {
                None
            }
        }
        pub fn event(&self, name: &str) -> Option<&Event> {
            if let Some(Arg::Event(e)) = self.arg(name) {
                Some(*e)
            } else {
                None
            }
        }
    }

    pub type Handler = Arc<dyn for<'a, 'b> Fn(&'a Call<'b>) -> Result<Value> + Send + Sync>;

    /// The fake of every seam: records each call and answers it from the registered handler,
    /// scripted answer queue, or fallback handler.
    #[derive(Default)]
    pub struct Recorder {
        handlers: Mutex<HashMap<String, Handler>>,
        scripted: Mutex<HashMap<String, VecDeque<Result<Value>>>>,
        fallback: Mutex<Option<Handler>>,
        calls: Mutex<Vec<(String, Value)>>,
        quiet: Mutex<BTreeSet<String>>,
    }

    impl Recorder {
        pub fn new() -> Arc<Recorder> {
            Arc::new(Recorder::default())
        }

        pub fn on(
            &self,
            name: &str,
            handler: impl for<'a, 'b> Fn(&'a Call<'b>) -> Result<Value> + Send + Sync + 'static,
        ) {
            self.handlers
                .lock()
                .unwrap()
                .insert(name.to_string(), Arc::new(handler));
        }
        pub fn returns(&self, name: &str, value: Value) {
            self.on(name, move |_| Ok(value.clone()))
        }
        pub fn raises(&self, name: &str, error: Error) {
            self.on(name, move |_| Err(error.clone()))
        }
        pub fn script(&self, name: &str, answers: Vec<Result<Value>>) {
            self.scripted
                .lock()
                .unwrap()
                .insert(name.to_string(), answers.into());
        }
        pub fn otherwise(
            &self,
            handler: impl for<'a, 'b> Fn(&'a Call<'b>) -> Result<Value> + Send + Sync + 'static,
        ) {
            *self.fallback.lock().unwrap() = Some(Arc::new(handler));
        }
        pub fn quiet(&self, name: &str) {
            self.quiet.lock().unwrap().insert(name.to_string());
        }
        pub fn forget(&self, name: &str) {
            self.handlers.lock().unwrap().remove(name);
            self.scripted.lock().unwrap().remove(name);
        }
        pub fn has(&self, name: &str) -> bool {
            self.handlers.lock().unwrap().contains_key(name)
                || self
                    .scripted
                    .lock()
                    .unwrap()
                    .get(name)
                    .is_some_and(|q| !q.is_empty())
        }

        fn recorded_identity(&self, pid: i64) -> Option<Value> {
            self.dispatch(Call {
                name: "pid_identity",
                args: vec![("pid", Arg::Json(pid.into()))],
            })
            .ok()
            .filter(|value| !value.is_null())
        }

        pub fn calls(&self) -> Vec<(String, Value)> {
            self.calls.lock().unwrap().clone()
        }
        pub fn names(&self) -> Vec<String> {
            self.calls().into_iter().map(|(name, _)| name).collect()
        }
        pub fn calls_of(&self, name: &str) -> Vec<Value> {
            self.calls()
                .into_iter()
                .filter(|(n, _)| n == name)
                .map(|(_, args)| args)
                .collect()
        }
        pub fn count(&self, name: &str) -> usize {
            self.calls_of(name).len()
        }
        pub fn clear(&self) {
            self.calls.lock().unwrap().clear()
        }
        pub fn note(&self, name: &str, value: Value) {
            self.calls.lock().unwrap().push((name.to_string(), value))
        }

        pub fn dispatch(&self, call: Call<'_>) -> Result<Value> {
            if !self.quiet.lock().unwrap().contains(call.name) {
                self.note(call.name, call.record());
            }
            if let Some(answer) = self
                .scripted
                .lock()
                .unwrap()
                .get_mut(call.name)
                .and_then(|queue| queue.pop_front())
            {
                return answer;
            }
            let handler = self.handlers.lock().unwrap().get(call.name).cloned();
            if let Some(handler) = handler {
                return handler(&call);
            }
            let fallback = self.fallback.lock().unwrap().clone();
            match fallback {
                Some(handler) => handler(&call),
                None => panic!("seam call without a fake: {} {}", call.name, call.record()),
            }
        }
    }

    macro_rules! record_impl {
        ($tr:ident { $( $name:literal fn $f:ident ( $($a:ident : $t:ty),* ) -> $r:ty ; )* }) => {
            impl $tr for Recorder {
                $( fn $f(&self, $($a: $t),*) -> Result<$r> {
                    #[allow(unused_mut)]
                    let mut args: Vec<(&'static str, Arg<'_>)> = Vec::new();
                    $( if let Some(arg) = ToArg::to_arg(&$a) { args.push((stringify!($a), arg)); } )*
                    FromRet::from_ret(self.dispatch(Call { name: $name, args })?)
                } )*
            }
        };
    }

    record_impl! {
        Network {
            "network.setup" fn setup(uid: &str, work: &Path, vms: &[network::policy::Vm], publish: Option<&network::ports::Policy>) -> ();
            "network.teardown" fn teardown(uid: &str, work: &Path, progress: Option<ProgressFn<'_>>) -> ();
            "network.retire" fn retire(uid: &str, work: &Path, active_ids: &BTreeSet<String>) -> ();
            "network.taps" fn taps(addresses: &[network::network::Address]) -> ();
            "ports.reserve" fn reserve_ports(vms: &[network::policy::Vm], allocations: &[network::ports::Allocation], previous: Option<&network::ports::Allocation>, rules: &network::ports::Policy, uid: &str, live: &BTreeSet<String>) -> ();
        }
    }

    record_impl! {
        Vms {
            "vms.prepare_root" fn prepare_root(control_cpus: Option<&[i64]>, reserve_mib: i64) -> ();
            "vms.sweep_harness" fn sweep_harness(busy: BusyFn<'_>) -> i64;
            "vms.start" fn start(uid: &str, work: &Path, vm: &resources::vms::VmSpec, address: &network::network::Address, config: &resources::vms::Platform, image: &Path, tap_prepared: Option<bool>, balloon_mib: Option<i64>, disk_model: Option<&str>, permission: Option<&Permission>) -> ();
            "vms.ready" fn ready(work: &Path, vm: &resources::vms::VmSpec, address: &network::network::Address) -> ();
            "vms.settle_cpu" fn settle_cpu(uid: &str, vm: &resources::vms::VmSpec) -> ();
            "vms.ssh" fn ssh(address: &network::network::Address, key: &Path, known_hosts: &Path, command: &str, timeout: f64, check: Option<bool>, permission: Option<&Permission>, vm_id: Option<&str>) -> String;
            "vms.stop" fn stop(work: &Path, vm_id: &str, address: &network::network::Address, mode: Option<&str>, operation_id: Option<&str>) -> resources::vms::records::StopReport;
            "vms.remove_fleet_cgroup" fn remove_fleet_cgroup(uid: &str) -> ();
            "vms.services_group" fn services_group(config: &resources::vms::Platform) -> Option<PathBuf>;
            "vms.renew_guest_boot" fn renew_guest_boot(work: &Path, vms: &[String], config: &resources::vms::Platform) -> ();
            "vms.startup" fn startup(work: &Path, vm: &resources::vms::VmSpec, address: &network::network::Address, permission: Option<&Permission>) -> ();
            "vms.prepare_disk" fn prepare_disk(work: &Path, vm: &resources::vms::VmSpec, address: &network::network::Address, image: &Path, config: &resources::vms::Platform) -> ();
            "vms.harness_found" fn harness_found(uid: &str) -> (Option<PathBuf>, Option<PathBuf>);
        }
    }

    record_impl! {
        Harness {
            "harness.message" fn message(work: &Path, operation: &str, targets: &[String], payload: &Value) -> ();
            "harness.start" fn start(uid: &str, work: &Path, spec: &harness::doc::Fleet, addresses: &network::network::AddressMap, config: &Value, abandon: Option<&Event>, stage: StageFn<'_>, selected_config: Option<&Value>, permission: Option<&Permission>) -> ();
            "harness.cache_admit" fn cache_admit(uid: &str, work: &Path, spec: &harness::doc::Fleet, config: &Value) -> Vec<PathBuf>;
            "harness.record_memory" fn record_memory(work: &Path, group: &Path) -> ();
            "harness.pause" fn pause(work: &Path, request_id: Option<&str>) -> ();
            "harness.configuration_preflight" fn configuration_preflight(spec: &harness::doc::Fleet, config: &Value, work: &Path) -> ();
            "harness.settle_burst" fn settle_burst(uid: &str, work: &Path, config: &Value) -> ();
        }
    }

    impl Egress for Recorder {
        fn start_proxy(&self, start: &ProxyStart<'_>) -> Result<i64> {
            let args = vec![
                ("confdir", Arg::Json(start.confdir.to_string_lossy().as_ref().into())),
                ("port", Arg::Json(start.port.into())),
                ("fleet", Arg::Json(start.fleet.into())),
                ("capture_content", Arg::Json(start.capture_content.into())),
                ("policy", Arg::Json(start.policy.to_string_lossy().as_ref().into())),
            ];
            FromRet::from_ret(self.dispatch(Call { name: "egress.start_proxy", args })?)
        }
    }

    record_impl! {
        Storage {
            "storage_health.status" fn health_status() -> Value;
            "run_storage.before_start" fn before_start(work: &Path, config: &Value) -> Option<String>;
            "run_storage.request" fn storage(action: &str, work: &Path, fleet: &str, archive: Option<u64>) -> Value;
        }
    }

    record_impl! {
        Exportfs {
            "exportfs.settle_all" fn settle_all(work: &Path) -> ();
            "exportfs.thaw" fn thaw(work: &Path) -> ();
            "exportfs.mounted" fn mounted(path: &Path) -> bool;
            "exportfs._ours" fn ours(image: &Path) -> bool;
            "exportfs.limit" fn limit(path: &Path, block_bytes: i64, inodes: i64) -> ();
            "exportfs.ensure" fn ensure(path: &Path, read_only: Option<bool>, adopt: Option<bool>) -> bool;
            "exportfs.let_go" fn let_go(work: &Path) -> bool;
            "exportfs.mount_workspace" fn mount_workspace(work: &Path) -> usize;
            "exportfs.exports" fn exports(work: &Path) -> Vec<String>;
            "exportfs.unavailable" fn unavailable(path: &Path) -> Option<String>;
            "exportfs.mounted_images" fn mounted_images(root: &Path) -> usize;
            "exportfs.release" fn release(path: &Path) -> bool;
            "exportfs.read_only" fn read_only(path: &Path) -> bool;
        }
    }

    record_impl! {
        Nfs {
            "nfs.serve" fn serve(uid: &str, work: &Path, slot: u32, request: &multiplet_disk::exports::nfs::ExportRequest, config: &Value, registry: Option<&Path>) -> ();
            "nfs.stop" fn stop(uid: &str, work: &Path) -> ();
        }
    }

    impl nodecore::memory_failures::Ledger for Recorder {
        fn ledger_append(&self, work: &Path, entry: Value) -> kernel::Result<()> {
            let args = vec![
                ("work", Arg::Json(work.to_string_lossy().as_ref().into())),
                ("entry", Arg::Json(entry)),
            ];
            self.dispatch(Call { name: "ledger.append", args })
                .map(drop)
                .map_err(kernel::Error::from)
        }
    }

    impl Deps {
        /// Every seam answered by `recorder`.
        pub fn recorded(recorder: &Arc<Recorder>) -> Deps {
            Deps {
                os: recorder.clone(),
                network: recorder.clone(),
                images: Arc::new(multiplet_disk::images::Images::default()),
                vms: recorder.clone(),
                harness: recorder.clone(),
                egress: recorder.clone(),
                storage: recorder.clone(),
                quotas: Arc::new(unavailable_quotas()),
                exportfs: recorder.clone(),
                nfs: recorder.clone(),
                unmounts: Arc::default(),
                ledger: recorder.clone(),
                hooks: Some(recorder.clone()),
            }
        }
    }

    fn unavailable_quotas() -> multiplet_disk::disk_quota::Quotas {
        let nowhere = serde_json::json!({"hostRoot": "/nonexistent", "controlRoot": "/nonexistent"});
        let options = multiplet_disk::disk_quota::QuotaOptions {
            mountinfo: "/nonexistent/mountinfo".into(),
            ..Default::default()
        };
        multiplet_disk::disk_quota::Quotas::new(nowhere, options).expect("both roots are named")
    }

    /// A fake child of `Recorder::popen`.
    pub struct FakeProcess {
        pub pid: i64,
        pub polls: VecDeque<Option<i32>>,
        pub last: Option<i32>,
    }

    impl Process for FakeProcess {
        fn pid(&self) -> i64 {
            self.pid
        }
        fn poll(&mut self) -> Option<i32> {
            match self.polls.pop_front() {
                Some(answer) => {
                    self.last = answer;
                    answer
                }
                None => self.last,
            }
        }
    }

    fn clock_reading(value: Value) -> Option<f64> {
        value
            .as_bool()
            .map(|b| f64::from(u8::from(b)))
            .or_else(|| value.as_number()?.as_str().parse().ok())
    }

    fn recorded_seconds(seconds: f64) -> Value {
        if seconds.fract() == 0.0 && seconds.abs() < 1e15 {
            (seconds as i64).into()
        } else {
            seconds.into()
        }
    }

    impl Os for Recorder {
        fn spawn_harness(&self, job: Box<dyn FnOnce() + Send>) -> Result<Box<dyn FnOnce() + Send>> {
            crate::driver::RealOs::default().spawn_harness(job)
        }
        fn time(&self) -> f64 {
            if self.has("wall_clock") {
                return self
                    .dispatch(Call { name: "wall_clock", args: vec![] })
                    .ok()
                    .and_then(clock_reading)
                    .unwrap_or(0.0);
            }
            crate::driver::RealOs::default().time()
        }
        fn setup_monotonic(&self) -> f64 {
            if self.has("setup.monotonic") {
                self.dispatch(Call { name: "setup.monotonic", args: vec![] })
                    .ok()
                    .and_then(clock_reading)
                    .unwrap_or_else(|| crate::driver::RealOs::default().monotonic())
            } else {
                crate::driver::RealOs::default().monotonic()
            }
        }
        fn setup_sleep(&self, seconds: f64) {
            if self.has("setup.sleep") {
                self.dispatch(Call {
                    name: "setup.sleep",
                    args: vec![("seconds", Arg::Json(recorded_seconds(seconds)))],
                })
                .unwrap();
            }
        }
        fn monotonic(&self) -> f64 {
            if self.has("monotonic_clock") {
                return self
                    .dispatch(Call { name: "monotonic_clock", args: vec![] })
                    .ok()
                    .and_then(clock_reading)
                    .unwrap_or(0.0);
            }
            crate::driver::RealOs::default().monotonic()
        }
        fn sleep(&self, seconds: f64) {
            if self.has("sleep") {
                let _ = self.dispatch(Call {
                    name: "sleep",
                    args: vec![("seconds", Arg::Json(recorded_seconds(seconds)))],
                });
            }
        }
        fn time_ns(&self) -> i128 {
            if self.has("wall_clock_ns") {
                return match self.dispatch(Call { name: "wall_clock_ns", args: vec![] }) {
                    Ok(value) => value
                        .as_bool()
                        .map(i128::from)
                        .or_else(|| value.as_number()?.as_i128())
                        .unwrap_or(0),
                    _ => 0,
                };
            }
            crate::driver::RealOs::default().time_ns()
        }
        fn alive(&self, identity: Option<&Identity>) -> bool {
            if self.has("alive") {
                return self
                    .dispatch(Call {
                        name: "alive",
                        args: vec![("identity", Arg::Json(serde_json::to_value(identity).unwrap_or_default()))],
                    })
                    .map(|v| crate::truthy(Some(&v)))
                    .unwrap_or(false);
            }
            let Some(identity) = identity else { return false };
            if self.has("pid_identity") {
                let current = self
                    .recorded_identity(identity.pid)
                    .and_then(|current| Identity::deserialize(&current).ok());
                return current.is_some_and(|current| identity.matches(&current));
            }
            identity.alive()
        }
        fn process_identity(&self, pid: i64) -> Option<ProcessIdentity> {
            if self.has("pid_identity") {
                let value = self.recorded_identity(pid)?;
                return serde_json::from_value(value).ok();
            }
            system::process_identity(pid)
        }
        fn signal_owned(&self, identity: &Identity, signum: i32) -> Result<bool> {
            self.dispatch(Call {
                name: "signal_owned",
                args: vec![
                    ("identity", Arg::Json(serde_json::to_value(identity).unwrap_or_default())),
                    ("signum", Arg::Json(signum.into())),
                ],
            })
            .map(|v| crate::truthy(Some(&v)))
        }
        fn run(&self, argv: &[std::ffi::OsString], timeout: f64) -> Result<String> {
            if self.has("run") {
                return self
                    .dispatch(Call {
                        name: "run",
                        args: vec![
                            (
                                "argv",
                                Arg::Json(Value::Array(
                                    argv.iter()
                                        .map(|a| Path::new(a).to_string_lossy().as_ref().into())
                                        .collect(),
                                )),
                            ),
                            ("timeout", Arg::Json(recorded_seconds(timeout))),
                        ],
                    })
                    .map(|v| v.as_str().map(str::to_owned).unwrap_or_else(|| v.to_string()));
            }
            Ok(crate::system::run_os(
                argv,
                &crate::system::RunOptions { timeout: Some(timeout), ..Default::default() },
            )?)
        }
        fn getpid(&self) -> i64 {
            std::process::id() as i64
        }
        fn geteuid(&self) -> u32 {
            if self.has("effective_uid") {
                return self
                    .dispatch(Call { name: "effective_uid", args: vec![] })
                    .ok()
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0) as u32;
            }
            unsafe { libc::geteuid() }
        }
        fn waitpid_nohang(&self, pid: i64) -> Result<()> {
            if self.has("waitpid") {
                return self
                    .dispatch(Call { name: "waitpid", args: vec![("pid", Arg::Json(pid.into()))] })
                    .map(|_| ());
            }
            crate::driver::RealOs::default().waitpid_nohang(pid)
        }
        fn which(&self, name: &str) -> Option<String> {
            if self.has("find_executable") {
                return match self.dispatch(Call {
                    name: "find_executable",
                    args: vec![("cmd", Arg::Json(Value::String(name.into())))],
                }) {
                    Ok(Value::String(path)) => Some(path),
                    _ => None,
                };
            }
            crate::driver::RealOs::default().which(name)
        }
        fn popen(
            &self,
            argv: &[std::ffi::OsString],
            stdout: Option<&std::fs::File>,
            _stderr: &std::fs::File,
        ) -> Result<Box<dyn Process>> {
            let mut args = vec![(
                "args",
                Arg::Json(Value::Array(
                    argv.iter()
                        .map(|arg| Path::new(arg).to_string_lossy().as_ref().into())
                        .collect(),
                )),
            )];
            args.push((
                "stdout",
                Arg::Json(Value::String(if stdout.is_some() { "<file>" } else { "DEVNULL" }.into())),
            ));
            let answer = self.dispatch(Call { name: "process.spawn", args })?;
            let (pid, polls) = match &answer {
                Value::Object(d) => (
                    d.get("pid").and_then(|p| p.as_i64()).unwrap_or(0),
                    d.get("polls")
                        .and_then(|p| p.as_array())
                        .map(|l| l.iter().map(|v| v.as_i64().map(|c| c as i32)).collect())
                        .unwrap_or_default(),
                ),
                other => (other.as_i64().unwrap_or(0), VecDeque::new()),
            };
            Ok(Box::new(FakeProcess { pid, polls, last: None }))
        }
        fn launcher(&self) -> Vec<String> {
            vec!["<host>".into(), "<host>/launcher".into()]
        }
        fn connection_log(&self) -> Vec<String> {
            vec!["<host>".into(), "<host>/connection_log".into()]
        }
        fn worker_command(&self, launcher: &Path, config: &Path, job: &Path) -> Vec<std::ffi::OsString> {
            [Path::new("<host>"), launcher, config, Path::new("--work"), job]
                .map(|p| p.as_os_str().to_owned())
                .into()
        }
        fn stderr(&self, line: &str) {
            self.note("stderr", Value::String(line.to_string()));
        }
        fn print_exc(&self, error: &Error) {
            self.note("log_error", Value::String(error.repr()));
        }
    }

    #[cfg(test)]
    mod argument_contract {
        use super::*;
        use std::os::unix::ffi::OsStringExt;

        #[test]
        fn unencodable_permission_stays_present_as_null() {
            let permission = Permission {
                workspace: std::ffi::OsString::from_vec(vec![0xff]).into(),
                ..Default::default()
            };
            let value = (&permission).to_arg().unwrap().recorded();
            assert_eq!(value, Value::Null);
        }

        #[test]
        fn opaque_recorder_values_preserve_reserved_json_keys() {
            let value = serde_json::json!({"$serde_json::private::Number":"not a number","another":1});
            assert_eq!((&value).to_arg().unwrap().recorded(), value);
            assert_eq!(
                (&[PathBuf::from("a/./b")][..]).to_arg().unwrap().recorded(),
                serde_json::json!(["a/./b"])
            );
        }
    }
}
