//! What the harness needs of the node: where its programs are, the harness pool, and
//! the one effect a test cannot make (the harness's egress firewall rules). Everything
//! else is called directly: the OS, and the resource, authority, meter and release
//! crates (the adapters at the bottom of this file).

use crate::doc::{Fleet, InlineApp, NodeConfig, Pins, ProcessId, ResolvedModel};
use crate::errors::{self, Error, Kind, Result};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The node's programs the harness starts.
#[derive(Clone, Debug, Default)]
pub struct Programs {
    pub launcher: PathBuf,
    pub vm_exec: PathBuf,
    pub outbox: PathBuf,
    pub image_worker: PathBuf,
    /// The node's package (its build.json, unless a release is installed).
    pub package: PathBuf,
    pub release: Option<PathBuf>,
}

/// The harness's egress rules: privileged firewall changes.
pub trait Egress: Send + Sync {
    fn apply(&self, uid: &str, group: &Path, addresses: &network::network::AddressMap, config: &NodeConfig, spec: &Fleet) -> Result<()>;
}

/// The node's firewall, through the network crate.
pub struct Firewall;

impl Egress for Firewall {
    fn apply(&self, uid: &str, group: &Path, addresses: &network::network::AddressMap, config: &NodeConfig, spec: &Fleet) -> Result<()> {
        use network::policy::{FleetEndpoints, HarnessPlatform};
        use serde::de::value::MapDeserializer;
        use serde::Deserialize;

        let mut platform = HarnessPlatform::default();
        if !config.models.is_empty() {
            platform.models = match config.rest.get("models") {
                Some(models) => Option::deserialize(models)?,
                None => Some(indexmap::IndexMap::deserialize(MapDeserializer::new(
                    config.models.iter().map(|(name, value)| (name.as_str(), value)),
                ))?),
            };
        }
        for (key, value) in &config.rest {
            match key.as_str() {
                "modelEndpoints" => platform.model_endpoints = Option::deserialize(value)?,
                "models" if config.models.is_empty() => platform.models = Option::deserialize(value)?,
                _ => {}
            }
        }
        let endpoints: FleetEndpoints = serde_json::from_value(serde_json::json!({ "endpoints": &spec.endpoints }))?;
        network::harness_egress::apply(uid, group, Some(addresses), &platform, &endpoints)
            .map(drop)
            .map_err(|e| Error::control(e.to_string()))
    }
}

/// The node as the harness sees it.
#[derive(Clone)]
pub struct Host {
    pub programs: Programs,
    /// The harness pool (multiplet-host.service/harness).
    pub harness_cg: PathBuf,
    /// Where the kernel's tunables are (/proc/sys).
    pub proc_sys: PathBuf,
    pub egress: Arc<dyn Egress>,
    /// When `false`, the host runs inside an externally isolated runtime (e.g. a container
    /// pod) and skips Linux cgroup management, `/proc/sys` tuning, and `launcher` wrapping.
    pub managed_cgroups: bool,
}

impl Host {
    /// The node's: its cgroup layout, /proc/sys and firewall.
    pub fn node(programs: Programs) -> Host {
        let egress = Arc::new(Firewall);
        Host {
            programs,
            harness_cg: resources::host::Host::default().harness_cg,
            proc_sys: PathBuf::from("/proc/sys"),
            egress,
            managed_cgroups: true,
        }
    }

    /// A container/remote-substrate host that skips cgroups, `/proc/sys` tuning, and `launcher`.
    pub fn unmanaged(programs: Programs, egress: Arc<dyn Egress>) -> Host {
        Host {
            programs,
            harness_cg: PathBuf::new(),
            proc_sys: PathBuf::new(),
            egress,
            managed_cgroups: false,
        }
    }

    pub fn launcher_command(&self) -> Vec<String> { vec![self.programs.launcher.to_string_lossy().into_owned()] }
    pub fn vm_exec_command(&self) -> Vec<String> { vec![self.programs.vm_exec.to_string_lossy().into_owned()] }
    pub fn outbox_command(&self) -> Vec<String> { vec![self.programs.outbox.to_string_lossy().into_owned()] }

    /// The fleet's harness group, made in the harness pool.
    pub fn harness_group(&self, uid: &str) -> Result<PathBuf> {
        if !self.managed_cgroups {
            return Ok(PathBuf::new());
        }
        crate::system::mkdir_parents(&self.harness_cg)?;
        crate::system::write(&self.harness_cg.join("cgroup.subtree_control"), "+cpu +memory +pids")?;
        Ok(resources::enforce::harness_place(&self.harness_cg, uid).map_err(resource_error)?.0)
    }


}

static ACTIVE: std::sync::Mutex<Vec<std::process::Child>> = std::sync::Mutex::new(Vec::new());

pub struct Child(Option<std::process::Child>);

impl Drop for Child {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            if matches!(child.try_wait(), Ok(None)) {
                ACTIVE.lock().unwrap().push(child);
            }
        }
    }
}

impl Child {
    pub fn pid(&self) -> i64 { self.0.as_ref().unwrap().id() as i64 }
    /// The return code once it exited. Negative means killed by that signal.
    pub fn poll(&mut self) -> Option<i64> {
        use std::os::unix::process::ExitStatusExt;
        match self.0.as_mut().unwrap().try_wait() {
            Ok(Some(status)) => Some(match status.code() {
                Some(code) => code as i64,
                None => -(status.signal().unwrap_or(0) as i64),
            }),
            Err(error) if error.raw_os_error() == Some(libc::ECHILD) => Some(0),
            _ => None,
        }
    }
}

unsafe fn cloexec_open_fds() -> std::io::Result<()> {
    let dir = libc::open(c"/proc/self/fd".as_ptr(), libc::O_DIRECTORY | libc::O_RDONLY | libc::O_CLOEXEC);
    if dir < 0 { return Err(std::io::Error::last_os_error()); }
    let mut buf = [0u8; 4096];
    let result = (|| {
        loop {
            let count = libc::syscall(libc::SYS_getdents64, dir, buf.as_mut_ptr(), buf.len());
            if count < 0 { return Err(std::io::Error::last_os_error()); }
            if count == 0 { return Ok(()); }
            let mut offset = 0;
            while offset < count as usize {
                let len = u16::from_ne_bytes([buf[offset + 16], buf[offset + 17]]) as usize;
                let name = &buf[offset + 19..offset + len];
                let fd = name.iter().take_while(|&&byte| byte != 0).try_fold(0i32, |value, &byte| {
                    byte.is_ascii_digit().then(|| value * 10 + i32::from(byte - b'0'))
                });
                if let Some(fd) = fd.filter(|&fd| fd >= 3 && fd != dir) {
                    if libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                offset += len;
            }
        }
    })();
    libc::close(dir);
    result
}

struct ExecStrings {
    _storage: Vec<std::ffi::CString>,
    pointers: Vec<*const libc::c_char>,
}
unsafe impl Send for ExecStrings {}
unsafe impl Sync for ExecStrings {}
impl ExecStrings {
    fn new(storage: Vec<std::ffi::CString>) -> Self {
        let pointers = storage.iter().map(|item| item.as_ptr()).chain([std::ptr::null()]).collect();
        Self { _storage: storage, pointers }
    }
    fn as_ptr(&self) -> *const *const libc::c_char { self.pointers.as_ptr() }
}


/// The node's environment, which the harness inherits.
pub fn environment() -> Vec<(OsString, OsString)> {
    std::env::vars_os().collect()
}

/// Launch `argv` with `env`, stdin discarded, stdout and stderr on `log`, in a new session.
pub fn launch(argv: &[OsString], env: &[(OsString, OsString)], log: &std::fs::File) -> Result<Child> {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::process::CommandExt;
    ACTIVE.lock().unwrap().retain_mut(|child| matches!(child.try_wait(), Ok(None)));
    let program = argv.first().ok_or_else(|| Error::invalid("a command needs a program"))?;
    if argv.iter().any(|item| item.as_encoded_bytes().contains(&0)) {
        return Err(Error::invalid("embedded null byte"));
    }
    for (key, value) in env {
        if key.as_encoded_bytes().contains(&b'=') { return Err(Error::invalid("illegal environment variable name")); }
        if key.as_encoded_bytes().contains(&0) || value.as_encoded_bytes().contains(&0) {
            return Err(Error::invalid("embedded null byte"));
        }
    }
    use std::ffi::CString;
    let executable = program.as_bytes();
    let search = env.iter().find(|(key, _)| key == "PATH").map_or(b"/bin:/usr/bin".as_slice(), |(_, value)| value.as_bytes());
    let candidates = if executable.contains(&b'/') {
        vec![CString::new(executable).unwrap()]
    } else {
        search.split(|byte| *byte == b':').map(|dir| {
            let mut path = dir.to_vec();
            if !path.is_empty() && !path.ends_with(b"/") { path.push(b'/'); }
            path.extend_from_slice(executable);
            CString::new(path).unwrap()
        }).collect()
    };
    let args: Vec<_> = argv.iter().map(|arg| CString::new(arg.as_bytes()).unwrap()).collect();
    let environment: Vec<_> = env.iter().map(|(key, value)| {
        let mut pair = key.as_bytes().to_vec();
        pair.push(b'=');
        pair.extend_from_slice(value.as_bytes());
        CString::new(pair).unwrap()
    }).collect();
    let args = ExecStrings::new(args);
    let environment = ExecStrings::new(environment);
    let mut command = std::process::Command::new(program);
    command.args(&argv[1..]).env_clear().envs(env.iter().cloned()).stdin(std::process::Stdio::null());
    let saved = if log.as_raw_fd() == 0 { Some(log.try_clone().map_err(|error| Error::os(&error, None))?) } else { None };
    let fd = saved.as_ref().unwrap_or(log).as_raw_fd();
    unsafe {
        command.pre_exec(move || {
            let setup = || -> std::io::Result<()> {
                for dest in [libc::STDOUT_FILENO, libc::STDERR_FILENO] {
                    let result = if fd == dest { libc::fcntl(fd, libc::F_SETFD, 0) } else { libc::dup2(fd, dest) };
                    if result < 0 { return Err(std::io::Error::last_os_error()); }
                }
                for signal in [libc::SIGPIPE, libc::SIGXFSZ] {
                    if libc::signal(signal, libc::SIG_DFL) == libc::SIG_ERR { return Err(std::io::Error::last_os_error()); }
                }
                if libc::setsid() < 0 { return Err(std::io::Error::last_os_error()); }
                if libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, libc::CLOSE_RANGE_CLOEXEC) != 0 {
                    cloexec_open_fds()?;
                }
                Ok(())
            };
            setup().map_err(|error| std::io::Error::from_raw_os_error(-error.raw_os_error().unwrap_or(libc::EIO)))?;
            let mut first = None;
            let mut last = libc::ENOENT;
            for path in &candidates {
                libc::execve(path.as_ptr(), args.as_ptr(), environment.as_ptr());
                last = std::io::Error::last_os_error().raw_os_error().unwrap();
                if !matches!(last, libc::ENOENT | libc::ENOTDIR) && first.is_none() { first = Some(last); }
            }
            Err(std::io::Error::from_raw_os_error(first.unwrap_or(last)))
        });
    }
    let child = command.spawn().map_err(|error| match error.raw_os_error() {
        Some(code) if code < 0 => Error::os(&std::io::Error::from_raw_os_error(-code), None),
        _ => Error::os(&error, Some(Path::new(program))),
    })?;
    Ok(Child(Some(child)))
}


// ---- The calls into sibling crates, typed for the harness. -------------------------

/// What an authority gate holds; dropped when it is released.
pub type Guard = nodecore::authority::Gate;

pub(crate) fn resource_error(e: resources::Error) -> Error {
    use resources::Kind as R;
    let mut error = match e.kind {
        R::Capacity | R::AwaitingReclaim | R::ReclaimNeeded => errors::capacity(e.message),
        R::Io | R::NotFound | R::WouldBlock | R::Denied => Error::new(Kind::Io, e.message),
        R::Invalid => Error::invalid(e.message),
        R::Other => Error::other(e.message),
        _ => Error::control(e.message),
    };
    error.errno = e.errno;
    error
}

/// An authority, image or inline-app error (the shared class-named error).
pub fn core_error(e: hostbase::errors::Error) -> Error {
    let message = e.to_string();
    let kind = e.kind();
    let mut error = if kind == Kind::NotResumable && e.class != "ResumeNotAuthority" {
        errors::not_resumable(message)
    } else if kind == Kind::Capacity {
        errors::capacity(message)
    } else if kind == Kind::Unsupported {
        errors::unsupported(message)
    } else if matches!(e.class.as_str(), "Runtime" | "RecursionLimit" | "NotImplemented") {
        Error::other(message)
    } else if e.is_os() {
        Error::new(Kind::Io, message)
    } else if e.is_value() || matches!(e.class.as_str(), "InvalidType" | "MissingKey") {
        Error::invalid(message)
    } else if e.is_control() {
        Error::control(message)
    } else {
        Error::other(message)
    };
    error.errno = e.errno;
    if error.cause.is_none() {
        if let Some(reason) = e.attrs.get("reason").and_then(Value::as_str) {
            if matches!(reason, errors::CAUSE_RUNTIME | errors::CAUSE_CAPACITY | errors::CAUSE_UNSUPPORTED) {
                error.cause = Some(reason.to_owned());
            }
        }
    }
    error
}

pub(crate) fn whole(value: &Value, what: &str) -> Result<i64> {
    value.as_number().and_then(kernel::lenient::whole).ok_or_else(|| Error::invalid(format!("{what} is not an integer: {value}")))
}

pub fn profile(config: &NodeConfig) -> Result<resources::model::Profile> {
    resources::model::Profile::from_config(&serde_json::to_value(config)?).map_err(resource_error)
}

pub fn admission_cap(config: &NodeConfig, model: &ResolvedModel) -> Result<i64> {
    whole(&resources::admission::cap(&serde_json::to_value(config)?, Some(&serde_json::to_value(model)?)).map_err(resource_error)?, "admission cap")
}

pub fn admission_place_ranks(
    ids: &[String], ranks: i64, prior: &BTreeMap<String, i64>, load: Option<&[i64]>, seed: &str, weights: Option<&BTreeMap<String, i64>>,
) -> Result<BTreeMap<String, i64>> {
    let prior = Value::Object(prior.iter().map(|(key, value)| (key.clone(), Value::from(*value))).collect());
    let load: Option<Vec<Value>> = load.map(|items| items.iter().copied().map(Value::from).collect());
    let weights = weights.map(|items| Value::Object(items.iter().map(|(key, value)| (key.clone(), Value::from(*value))).collect()));
    let placed = resources::admission::place_ranks(ids, ranks, Some(&prior), load.as_deref(), seed, weights.as_ref()).map_err(resource_error)?;
    placed.into_iter().map(|(key, value)| Ok((key, whole(&value, "placed rank")?))).collect()
}

pub fn admission_rank_load(config: &NodeConfig, model: &ResolvedModel, work: Option<&Path>) -> Result<Option<Vec<i64>>> {
    let load = resources::admission::rank_load(&serde_json::to_value(config)?, &serde_json::to_value(model)?, work).map_err(resource_error)?;
    load.map(|values| values.iter().map(|value| whole(value, "rank load")).collect()).transpose()
}

pub fn admission_endpoint_root(config: &NodeConfig, model: &ResolvedModel) -> Result<Option<PathBuf>> {
    resources::admission::endpoint_root(&serde_json::to_value(config)?, &serde_json::to_value(model)?).map_err(resource_error)
}

pub fn admission_unregister(work: &Path, identity: Option<&ProcessId>) -> Result<()> {
    let identity = identity.map(serde_json::to_value).transpose()?;
    resources::admission::unregister(work, identity.as_ref()).map_err(resource_error)
}

pub fn authority_check(work: &Path, action: &str, permission: Option<&kernel::permission::Permission>) -> Result<()> {
    nodecore::authority::check(&nodecore::authority::NodeHost, work, action, permission, &Default::default())
        .map(drop)
        .map_err(core_error)
}

pub fn authority_effect(work: &Path, action: &str, permission: Option<&kernel::permission::Permission>) -> Result<Guard> {
    nodecore::authority::checked_gate(work, action, permission, &Default::default(), true).map_err(core_error)
}

pub fn authority_gate(work: &Path) -> Result<Guard> {
    nodecore::authority::gate(work, true).map_err(core_error)
}

pub fn authority_exit(guard: Guard) -> Result<()> {
    nodecore::authority::GateGuard::exit(Box::new(guard)).map_err(core_error)
}

/// What the execution meter counts of the fleet's agents.
pub(crate) fn execution_meter_update(work: &Path, agents: &[crate::doc::SpecAgent], permission: Option<&kernel::permission::Permission>) -> Result<()> {
    let meter_error = |e: multiplet_meter::errors::Error| Error::other(format!("{}: {}", e.class(), e.message));
    let update = multiplet_meter::execution_meter::Update {
        agents: Some(agents.iter().map(|agent| multiplet_meter::execution_meter::AgentShape {
            id: agent.id.clone(), vm: agent.vm.clone(),
        }).collect()),
        permission: permission.cloned(),
        ..Default::default()
    };
    multiplet_meter::execution_meter::Meter::new().update(work, update).map(drop).map_err(meter_error)
}

pub fn release_pinned(release: &Path, pins: &Pins, continuation: bool) -> Result<PathBuf> {
    hostmisc::runtime_release::pinned(release, pins.release.as_deref(), continuation)
}

pub fn release_on(config: &NodeConfig, release: &Path) -> Result<NodeConfig> {
    let mut config = config.clone();
    let views = config.apps.values_mut().filter_map(|app| match app.get_mut("view")? {
        Value::String(view) => Some(view), _ => None,
    });
    hostmisc::runtime_release::on(release, &mut config.harness_binary, config.app_view.iter_mut().chain(views))?;
    Ok(config)
}

/// The grant the control plane holds for the endpoint at `url`, now.
pub fn grants_current(control_root: &Path, url: &str, now: f64) -> Result<Option<crate::doc::Grant>> {
    let root = Value::String(control_root.to_string_lossy().into_owned());
    match resources::runtime::grants_current(&root, &Value::String(url.to_owned()), Some(now)).map_err(resource_error)? {
        None => Ok(None),
        Some(grant) => serde_json::from_value(grant).map_err(|error| Error::invalid(error.to_string())),
    }
}

/// An inline app's view, materialized in the fleet's workspace.
pub fn materialize(work: Option<&Path>, app: &InlineApp, config: &NodeConfig) -> Result<String> {
    let work = work.ok_or_else(|| Error::control("an inline application needs a fleet workspace"))?;
    let mut value = serde_json::to_value(app)?;
    // Drop empty defaults so the materializer sees the manifest it was given.
    if let Some(obj) = value.as_object_mut() {
        if obj.get("view").is_some_and(Value::is_null) { obj.remove("view"); }
        if obj.get("entry").and_then(Value::as_str) == Some("") { obj.remove("entry"); }
        if obj.get("machine").and_then(Value::as_str) == Some("") { obj.remove("machine"); }
        if obj.get("props").and_then(Value::as_object).is_some_and(Map::is_empty) { obj.remove("props"); }
    }
    let view = config.app_view.as_deref().ok_or_else(|| kernel::Error::invalid("a view path is text"));
    view.and_then(|view| crate::runtime_inputs::views_root(Path::new(view)))
        .and_then(|library| nodecore::inline_apps::materialize(work, &value, &library))
        .map(|path| path.to_string_lossy().into_owned())
        .map_err(|e| core_error(e.into()))
}

