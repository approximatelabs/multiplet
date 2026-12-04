//! One userspace NFS server (NFS-Ganesha) per fleet, serving its volumes and /fleet,
//! sealed: it sees nothing but what its fleet's guests may reach.
//!
//! The host kernel's nfsd served every fleet from one in-kernel state machine, and a
//! wedge of it (a leaked delegation callback blocking every stop, export flush and
//! unmount until a reboot) took every fleet with it. A fleet's server is an ordinary
//! process: it can be killed and restarted, and a failure is that fleet's alone.
//!
//! - Address: `10.<slot>.0.1` (`network.nfs_address`) on the fleet's gateway
//!   device, the only address the server binds and the only one guests may reach on
//!   port 2049. Ganesha binds one address, so not every group gateway.
//! - Sealed (sealed; exportfs): the server resolves file handles without
//!   confining them to the exported directory, and follows a lookup across a mount
//!   boundary into any filesystem it knows. So every export is a filesystem of its own
//!   (an export image; with a private volume each VM's own), and each (re)start of the
//!   server enters a new mount namespace holding only: a read-only root with the
//!   server's program files (no /proc, /dev, /sys or D-Bus socket); `/conf`, the
//!   fleet's configuration, read-only; `/var`, its state; and the exports, one mount
//!   each under `/conf/x` at its pseudo path (`mounts`), the registry and read-only
//!   volumes remounted read-only by the kernel whatever the server decides. Its
//!   filesystem table (`mtab`) lists the exports alone, so nothing but them is
//!   reachable, and an export is reachable only by the clients of its CLIENT list
//!   (Ganesha checks both on every handle). It also gets a hostname of its own.
//!   `serve` refuses a source that is not an export image.
//! - Exports, rendered from the fleet's volumes (`exports`, `sealed_entries`,
//!   `render`; node/api/SPEC.md "Volumes"). Every volume is exported the same way: a
//!   volume of scope `fleet` to the fleet's /16 at pseudo path `/volumes/<name>`, a
//!   read-only one being the node's cached dataset version itself (`Access_Type = RO`
//!   with root squashed, on a read-only mount, so a guest's root cannot write through
//!   it), a writable one the fleet's `volumes/<name>`; a volume of scope `vm`
//!   (private) as one export per VM, `volumes/<name>/vms/<id>` to that VM alone at
//!   `/volumes/<name>/<id>`. The registry is exported read-only at `/fleet`, or, in
//!   a fleet with a private volume, each VM's `fleet/vms/<id>` to that VM alone at
//!   `/fleet/<id>`. Pseudo paths name no host path, and a VM's own exports sit right
//!   under a pseudo directory, which shows a client only the exports it may mount: a VM
//!   does not learn the others' ids. `volumes.json` in the state directory lists the
//!   volumes (name, mount, read-only, scope), and each VM's boot arguments carry that
//!   list for agent-boot to mount (vms.firecracker_config).
//! - The mounts of a namespace are fixed for the life of one server process. A change
//!   of the exports' settings alone is a SIGHUP; a change of the mounts (a private
//!   volume's VMs come or go, each with its own images; the registry appears) ends the
//!   server process, and the supervisor starts it again, with grace, in a namespace made
//!   from the new plan: the fleet's guests wait out the grace period (about 15 s with
//!   every client reclaiming), as after a crash.
//! - Settings that differ from Ganesha's defaults: NFSv4.1/4.2 only, no delegations
//!   (the kernel server's wedges each leaked one), RPC_Max_Connections 10000 (the
//!   default 1024 refused guest 1,025 into a reconnect storm), no attribute cache (the
//!   host writes the registry and the volumes beside the guests), NLM, RQUOTA and UDP
//!   off.
//! - Process: a shell supervisor, outside the namespace, runs the sealed entry and runs
//!   it again when the server exits; guests on their hard mounts wait and resume once
//!   the grace period ends (~15 s). The first run of a server started with no fleet VM
//!   alive is graceless (no client to wait for); every restart, and a start under
//!   running VMs, keeps the clients' opens and locks through the grace period. Both run
//!   in the fleet's own cgroup `vms.NFS_CG/<uid>` (CPU and task limits; memory is capped
//!   for every fleet's server together in `vms.NFS_CG`, which the state tmpfs is charged
//!   to: vms.nfs_group says why a fleet's group has no memory controller). Logs go to
//!   the journal (`journalctl -t multiplet-nfs-<uid12>`), never into the fleet's quota.
//!   Without a D-Bus socket and a Kerberos keytab the server logs complaints about both
//!   at start and runs; nothing uses either.
//! - State: `<workspace>/network/nfs` holds what only the host reads and writes:
//!   `supervisor.json`, `volumes.json`, `plan.json` (the mounts) and `stop`. In
//!   it, two tmpfs: `conf` (both configs, the static table of the exports the server
//!   reads as /etc/mtab, the exports' mount points), which the host writes and the server
//!   sees read-only; and `var` (the pid file, the recovery directory with the client
//!   records for the grace period, `tmp`), which the server writes. Neither is in the
//!   server's table, so no guest reaches them; the host takes nothing from `var` all
//!   the same. The server process is found by its membership of the fleet's cgroup
//!   (`server_pid`), never by the pid file.
//! - Stop (a fleet stop, a failed build): after the fleet's VMs are gone. SIGTERM to the
//!   members of the fleet's own group, then `cgroup.kill` of that group alone;
//!   bounded. Then the two tmpfs are unmounted (unmounts) and only then the empty group
//!   removed. The export images stay mounted until their directory is removed or the fleet's run data
//!   is released (exportfs). Never a PID or process-group kill: a
//!   record `{"pid": 1}` that reaches `killpg(1)` is `kill(-1)`.
//! - Requires multiplet-host's delegated cgroup tree (`vms.ROOT`): without it
//!   `serve` refuses. There is no unmanaged mode.
//!
//! Files written in a writable volume land in the fleet's XFS project: the image they are
//! in is a file of the fleet's directory, which carries the project's inherit flag, and
//! inside the image the same limits apply (exportfs).

use crate::exports::errors::{Error, Result};
use crate::exports::exportfs::Exportfs;
use crate::exports::paths;
use crate::exports::sealed::{self, Sealed};
use crate::exports::system;
use multiplet_kernel::process::Identity;
use crate::exports::unmounts::{Options, Unmounts};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

/// The Ganesha this node is qualified with: Ubuntu 24.04's 4.3 (the release preflight checks it). Newer
/// builds do not remove the contended-lock stall: FSAL_VFS never offers lock-available
/// callbacks (operations.md, Shared storage).
pub const VERSION: &str = "4.3";
pub const PORT: u16 = 2049;
pub const RPC_MAX_CONNECTIONS: u32 = 10000; // Ganesha's maximum
/// Export IDs: an export's ID is part of every file handle, so it is stable for the life
/// of a VM. The registry is REGISTRY_EXPORT; volume k (0..16, in name order) of scope
/// fleet is VOLUME_EXPORT + k, the top of the 16-bit export id space. In a fleet with
/// private volumes (P of them), VM index i has private volume j at 1 + i * P + j (below
/// PRIVATE_REGISTRY) and its registry at PRIVATE_REGISTRY + i (below VOLUME_EXPORT).
pub const REGISTRY_EXPORT: i64 = 1;
pub const PRIVATE_REGISTRY: i64 = 32768;
/// `LIMITS["max_volumes_per_fleet"].default` (multiplet_spec.limit_registry): the
/// grammar's bound: one number.
pub const MAX_VOLUMES: i64 = 17;
pub const VOLUME_EXPORT: i64 = 65536 - MAX_VOLUMES;
pub const VOLUMES: &str = "volumes.json";
pub const SUPERVISOR: &str = "supervisor.json";
pub const SERVER: &str = "ganesha.nfsd"; // the server's process name, as the kernel reports it
/// The two tmpfs of a fleet's server (module doc), in MiB: memory only as far as used.
pub const CONF_MIB: u32 = 64;
pub const VAR_MIB: u32 = 64;
/// Runs the sealed entry ($3...) whenever the server exits until `stop` exists. The
/// first run uses the config $1, every restart $2: a server started with no fleet VM
/// alive has no client to wait for (Graceless), one restarted under running guests
/// keeps their locks and opens through the grace period.
pub const SUPERVISE: &str = r#"conf=$1
again=$2
shift 2
while [ ! -e stop ]; do
  "$@" "$conf"
  rc=$?
  conf=$again
  [ -e stop ] && break
  echo "multiplet-nfs: the file server exited ($rc); restarting" >&2
  sleep 1
done
"#;

/// One export of a fleet: `(export id, path, clients, read-only, pseudo path)`.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub id: i64,
    /// Lexically normalized path string.
    pub path: String,
    pub clients: String,
    pub read_only: bool,
    pub pseudo: String,
}

/// One mount of the server: `(host directory, place inside, read-only)`.
pub type Mount = (String, String, bool);

/// Return the NFS state directory under a fleet workspace.
pub fn state_dir(work: &Path) -> PathBuf {
    paths::path(work).join("network").join("nfs")
}

/// Build the short identifier tag for a fleet's NFS server.
pub fn tag(uid: &str) -> String {
    format!("multiplet-nfs-{}", paths::head(uid, 12))
}

/// A volume's NFSv4 pseudo path: what a guest mounts, never a host path.
pub fn pseudo(name: &str) -> String {
    format!("/volumes/{name}")
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    #[default]
    Fleet,
    Vm,
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct VolumeMount {
    pub name: String,
    #[serde(default = "default_mount", deserialize_with = "mount_or_default")]
    pub mount: String,
    #[serde(rename = "readOnly")]
    pub read_only: bool,
    #[serde(default, deserialize_with = "multiplet_kernel::lenient::or_default")]
    pub scope: Scope,
}

fn default_mount() -> String {
    "fleet".into()
}

fn mount_or_default<'de, D: serde::Deserializer<'de>>(de: D) -> std::result::Result<String, D::Error> {
    Ok(Option::<String>::deserialize(de)?.unwrap_or_else(default_mount))
}

fn opt_index<'de, D: serde::Deserializer<'de>>(de: D) -> std::result::Result<Option<u64>, D::Error> {
    match multiplet_kernel::lenient::opt_int(de)? {
        None => Ok(None),
        Some(value) => u64::try_from(value).map(Some).map_err(serde::de::Error::custom),
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Volume {
    pub path: String,
    #[serde(flatten)]
    pub mount: VolumeMount,
}

/// A VM's place on the fleet network, as its exports need it.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Address {
    #[serde(default, deserialize_with = "opt_index")]
    pub index: Option<u64>,
    pub ip: Option<String>,
    pub share: Option<String>,
}

/// The input to the NFS export plan: the fleet's VMs (by id), their addresses, its volumes.
#[derive(Debug, Serialize)]
pub struct ExportRequest {
    vms: Vec<String>,
    addresses: HashMap<String, Address>,
    volumes: Vec<Volume>,
}

impl ExportRequest {
    pub fn new(vms: Vec<String>, addresses: HashMap<String, Address>, volumes: Vec<Volume>) -> Result<Self> {
        if volumes.len() as i64 > MAX_VOLUMES {
            return Err(Error::control(format!("a fleet has at most {MAX_VOLUMES} volumes")));
        }
        Ok(Self { vms, addresses, volumes })
    }
}

/// Each shared volume, followed by each VM's private volumes and registry.
/// The registry is exported only where its directory exists.
pub fn exports(cidr: &str, registry: Option<&Path>, request: &ExportRequest) -> Result<Vec<Entry>> {
    let ExportRequest { vms, addresses, volumes } = request;
    let registry = registry.map(|path| crate::exports::text::fsdecode(system::lexical_path(path).as_os_str()));
    let mut result = Vec::new();
    for (k, volume) in volumes.iter().enumerate() {
        if volume.mount.scope == Scope::Fleet {
            result.push(Entry {
                id: VOLUME_EXPORT + k as i64,
                path: paths::path_str(&volume.path),
                clients: cidr.into(),
                read_only: volume.mount.read_only,
                pseudo: pseudo(&volume.mount.name),
            });
        }
    }
    let mut private = Vec::new();
    for vm in vms {
        let address = addresses.get(vm)
            .ok_or_else(|| Error::control(format!("Missing NFS address for VM {vm:?}")))?;
        if let Some(share) = &address.share {
            let index = address.index.ok_or_else(|| Error::control("invalid NFS VM index"))?;
            let ip = address.ip.as_deref().ok_or_else(|| Error::control("missing NFS VM client address"))?;
            private.push((index, share, ip));
        }
    }
    private.sort_by_key(|&(index, _, _)| index);
    if private.is_empty() {
        if let Some(registry) = &registry {
            if Path::new(&crate::exports::text::fsencode(registry)?).is_dir() {
                result.insert(0, Entry { id: REGISTRY_EXPORT, path: registry.clone(), clients: cidr.into(), read_only: true, pseudo: "/fleet".into() });
            }
        }
        return Ok(result);
    }
    let mine: Vec<_> = volumes.iter().filter(|v| v.mount.scope == Scope::Vm).collect();
    let per = mine.len().max(1) as u64;
    let max_vms = ((PRIVATE_REGISTRY as u64 - 1) / per).min((VOLUME_EXPORT - PRIVATE_REGISTRY) as u64);
    for (index, share, clients) in private {
        if index >= max_vms {
            return Err(Error::control(format!(
                "a fleet with {} private volumes supports {max_vms} VMs", mine.len()
            )));
        }
        let vm = paths::basename(share);
        for (j, volume) in mine.iter().enumerate() {
            result.push(Entry {
                id: (index * per + 1 + j as u64) as i64,
                path: paths::path_join(&volume.path, share),
                clients: clients.into(),
                read_only: false,
                pseudo: format!("{}/{vm}", pseudo(&volume.mount.name)),
            });
        }
        if let Some(registry) = &registry {
            let own = paths::path_join(registry, share);
            if Path::new(&crate::exports::text::fsencode(&own)?).is_dir() {
                result.push(Entry {
                    id: index as i64 + PRIVATE_REGISTRY,
                    path: own,
                    clients: clients.into(),
                    read_only: true,
                    pseudo: format!("/fleet/{vm}"),
                });
            }
        }
    }
    Ok(result)
}

/// The mounts of the fleet's server besides its root, `/conf` and
/// `/var`: one per export of `entries` (`exports`), each export a filesystem of its own
/// (exportfs), placed at its pseudo path under `/conf/x`. A host directory two exports
/// share (one dataset version in two read-only volumes) is mounted once. Pure.
pub fn mounts(entries: &[Entry]) -> Vec<Mount> {
    let mut plan: Vec<Mount> = Vec::new();
    for entry in entries {
        if !plan.iter().any(|(source, _, _)| *source == entry.path) {
            plan.push((entry.path.clone(), paths::path_join(sealed::EXPORTS, entry.pseudo.trim_start_matches('/')), entry.read_only));
        }
    }
    plan
}

/// `exports`' entries as the sealed server reads them:
/// each path is its own mount of the plan. An export that is not a mount of the plan is
/// refused. Pure.
pub fn sealed_entries(entries: &[Entry], plan: &[Mount]) -> Result<Vec<Entry>> {
    entries
        .iter()
        .map(|entry| {
            // A later mount of the same source wins.
            match plan.iter().rev().find(|(source, _, _)| *source == entry.path) {
                Some((_, target, _)) => Ok(Entry { path: paths::path_str(target), ..entry.clone() }),
                None => Err(Error::control(format!("export {} is not one of the server's mounts", entry.path))),
            }
        })
        .collect()
}

/// The server's filesystem table (/etc/mtab inside): the exports'
/// filesystems and nothing else, with neutral device names. Ganesha follows a LOOKUP
/// across a mount boundary into any filesystem of its table, so its root, `/conf` and
/// `/var` (where the exports' mount points are) are left out: unknown to it, they are
/// out of reach, and no export's files are reachable from another's. Pure.
pub fn mtab(plan: &[Mount]) -> String {
    plan.iter()
        .enumerate()
        .map(|(index, (_, target, read_only))| format!("export{index} {target} xfs {} 0 0\n", if *read_only { "ro" } else { "rw" }))
        .collect()
}

/// Serialize the mount plan as JSON.
pub fn plan_json(plan: &[Mount]) -> String {
    serde_json::to_string(plan).expect("NFS mount tuples serialize to JSON")
}

/// `render` with the port and connection limit given.
pub fn render_with(port: u16, rpc_max_connections: u32, uid: &str, address: &str, recovery: &str, entries: &[Entry], graceless: bool) -> String {
    let mut blocks = format!(
        r#"NFS_CORE_PARAM {{
  Protocols = 4; NFS_Port = {port}; Bind_addr = {address};
  Enable_NLM = false; Enable_RQUOTA = false; Enable_UDP = false;
  RPC_Max_Connections = {rpc_max_connections};
  Dbus_Name_Prefix = mp{prefix}; Clustered = false;
  Plugins_Dir = "{plugins}";
}}
NFS_KRB5 {{ Active_krb5 = false; }}
NFSv4 {{
  Delegations = false; Minor_Versions = 1, 2;
  RecoveryBackend = fs; RecoveryRoot = "{recovery}";
  Grace_Period = {grace}; Lease_Lifetime = {lease}; Graceless = {graceless};
  Allow_Numeric_Owners = true; Only_Numeric_Owners = true;
}}
LOG {{ Default_Log_Level = EVENT; }}
"#,
        prefix = paths::head(uid, 10),
        grace = multiplet_config::get().volumes.nfs_grace_s,
        lease = multiplet_config::get().volumes.nfs_lease_s,
        plugins = sealed::plugins_dir(),
    );
    for entry in entries {
        let access = if entry.read_only { "RO" } else { "RW" };
        let squash = if entry.read_only { "Root_Squash" } else { "No_Root_Squash" };
        blocks += &format!(
            r#"EXPORT {{
  Export_Id = {id}; Path = "{path}"; Pseudo = "{name}";
  Protocols = 4; Transports = TCP; SecType = sys; Access_Type = None;
  Squash = {squash}; Delegations = None; Attr_Expiration_Time = 0;
  FSAL {{ Name = VFS; }}
  CLIENT {{ Clients = {clients}; Access_Type = {access}; }}
}}
"#,
            id = entry.id,
            path = entry.path,
            name = entry.pseudo,
            clients = entry.clients,
        );
    }
    blocks
}

/// Render `ganesha.conf` for one fleet. Pure; unit-tested.
pub fn render(uid: &str, address: &str, recovery: &str, entries: &[Entry], graceless: bool) -> String {
    render_with(PORT, RPC_MAX_CONNECTIONS, uid, address, recovery, entries, graceless)
}

/// Write `text` to `path` if it differs; True when it changed.
fn replace_if_changed(
    path: &Path,
    text: &str,
    equivalent: impl FnOnce(&str) -> bool,
) -> Result<bool> {
    match system::read_text(path) {
        Ok(current) if equivalent(&current) => return Ok(false),
        Ok(_) => {}
        Err(error) if error.is_not_found() => {}
        Err(error) => return Err(error),
    }
    system::atomic_write(path, text.as_bytes(), std::fs::File::sync_all)
        .map_err(|error| Error::from_io(&error, Some(path)))?;
    Ok(true)
}

fn replace(path: &Path, text: &str) -> Result<bool> {
    replace_if_changed(path, text, |current| current == text)
}

fn replace_plan(path: &Path, plan: &[Mount]) -> Result<bool> {
    replace_if_changed(path, &plan_json(plan), |current| {
        serde_json::from_str::<Vec<Mount>>(current).is_ok_and(|old| old == plan)
    })
}

fn unlink_missing_ok(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(Error::from_io(&error, Some(path))),
        _ => Ok(()),
    }
}

fn mkdirs(path: &Path) -> Result<()> {
    paths::mkdirs(path)
}

/// The supervisor process this module starts.
pub struct Supervisor(Option<std::process::Child>);

impl Drop for Supervisor {
    fn drop(&mut self) {
        if let Some(child) = self.0.take() { system::release_child(child); }
    }
}

impl Supervisor {
    pub fn pid(&self) -> i64 {
        self.0.as_ref().unwrap().id() as i64
    }
    /// Its return code once it has exited.
    pub fn poll(&mut self) -> Option<i32> {
        system::poll_child(self.0.as_mut().unwrap()).ok().flatten().map(system::returncode)
    }
}

/// What the server's lifecycle needs of the crates this one cannot depend on: the
/// node's cgroup tree and NFS groups (vms), its launcher, and the RPC probe.
pub trait Host: Send + Sync {
    /// multiplet-host's delegated cgroup tree.
    fn vms_root(&self) -> PathBuf;
    /// The parent of the fleets' NFS server groups.
    fn nfs_cg(&self) -> PathBuf;
    /// The fleet's NFS server group, created with its CPU and task limits.
    fn nfs_group(&self, uid: &str, config: &Value) -> Result<PathBuf>;
    /// `argv` started in the cgroup `group` (the launcher enters it before exec).
    fn in_group(&self, group: &Path, argv: Vec<String>) -> Vec<String>;
    /// Whether an RPC NULL to `address:port` is answered within `timeout`.
    fn probe(&self, address: &str, port: u16, timeout: f64) -> bool;
}

/// Reap `pid` if this process started it and it has exited (a pid that is not our child
/// is passed over).
fn reap(pid: i64) -> Result<()> {
    let mut status = 0;
    if unsafe { libc::waitpid(system::c_pid(pid)?, &mut status, libc::WNOHANG) } < 0 {
        let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        if errno != libc::ECHILD {
            return Err(Error::from_errno(errno, None));
        }
    }
    Ok(())
}

/// Start the supervisor: `argv` in `cwd` with a fixed PATH, no standard streams, in a
/// new session.
pub fn spawn(argv: &[String], cwd: &Path) -> Result<Supervisor> {
    use std::os::unix::ffi::OsStrExt;
    const SETSID_ERROR: i32 = 0x10000;
    const CHDIR_ERROR: i32 = 0x20000;
    let encoded = argv.iter().map(|arg| crate::exports::text::fsencode(arg)).collect::<Result<Vec<_>>>()?;
    if encoded.iter().any(|arg| arg.as_bytes().contains(&0)) {
        return Err(Error::Invalid("embedded null byte".into()));
    }
    let directory = std::ffi::CString::new(cwd.as_os_str().as_bytes()).map_err(|_| Error::Invalid("embedded null byte".into()))?;
    let mut command = system::command(&encoded[0]);
    command
        .args(&encoded[1..])
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    unsafe {
        command.pre_exec(move || {
            // Carry the failing operation on Command's errno pipe so chdir errors report
            // cwd, setsid errors report no path, and exec errors report argv[0].
            if libc::chdir(directory.as_ptr()) < 0 {
                return Err(std::io::Error::from_raw_os_error(CHDIR_ERROR | std::io::Error::last_os_error().raw_os_error().unwrap()));
            }
            if libc::setsid() < 0 {
                return Err(std::io::Error::from_raw_os_error(SETSID_ERROR | std::io::Error::last_os_error().raw_os_error().unwrap()));
            }
            Ok(())
        });
    }
    system::collect_children();
    let child = system::exec_command(&mut command, false).and_then(std::process::Command::spawn).map_err(|e| match e.raw_os_error() {
        Some(n) if n & CHDIR_ERROR != 0 => Error::from_errno(n & 0xffff, None).with_path_object(cwd),
        Some(n) if n & SETSID_ERROR != 0 => Error::from_errno(n & 0xffff, None),
        _ => Error::from_io(&e, Some(Path::new(&encoded[0]))),
    })?;
    Ok(Supervisor(Some(child)))
}

pub struct Nfs {
    pub port: u16,
    pub rpc_max_connections: u32,
    pub stop_timeout_s: f64,
    pub kill_timeout_s: f64,
    /// `/proc`: where a member's process name is read (`server_pid`).
    pub proc: PathBuf,
    /// The command of the sealed entry before its two arguments: the program
    /// `multiplet-nfs-sealed` beside this one.
    pub sealed_entry: Vec<String>,
    pub host: Arc<dyn Host>,
    pub sealed: Arc<Sealed>,
    pub exportfs: Arc<Exportfs>,
    pub unmounts: Arc<Unmounts>,
}

/// Where the sealed entry is installed: beside the running program.
pub fn sealed_program() -> String {
    let beside = std::env::current_exe().ok().and_then(|exe| exe.parent().map(|dir| dir.join("multiplet-nfs-sealed")));
    beside.map(|path| paths::display_path(&path)).unwrap_or_else(|| "multiplet-nfs-sealed".into())
}

impl Nfs {
    pub fn new(host: Arc<dyn Host>, sealed: Arc<Sealed>, exportfs: Arc<Exportfs>, unmounts: Arc<Unmounts>) -> Self {
        Nfs {
            port: PORT,
            rpc_max_connections: RPC_MAX_CONNECTIONS,
            stop_timeout_s: multiplet_config::get().volumes.nfs_stop_timeout_s,
            kill_timeout_s: multiplet_config::get().volumes.nfs_kill_timeout_s,
            proc: PathBuf::from("/proc"),
            sealed_entry: vec![sealed_program()],
            host,
            sealed,
            exportfs,
            unmounts,
        }
    }

    /// The command the supervisor runs for every (re)start of the server,
    /// with the config's name appended: the sealed entry.
    pub fn entry(&self, state: &Path) -> Vec<String> {
        let mut argv = self.sealed_entry.clone();
        argv.push(crate::exports::text::fsdecode(state.as_os_str()));
        argv
    }

    /// `render` with this instance's port and connection limit.
    pub fn render(&self, uid: &str, address: &str, recovery: &str, entries: &[Entry], graceless: bool) -> String {
        render_with(self.port, self.rpc_max_connections, uid, address, recovery, entries, graceless)
    }

    /// `[{name, mount, readOnly, scope}]`: the volumes the fleet's
    /// server exports (its `volumes.json`), for each VM's boot arguments; `[]` for a
    /// fleet without.
    pub fn volume_mounts(work: &Path) -> Result<Vec<VolumeMount>> {
        Ok(system::read_record(&state_dir(work).join(VOLUMES))?.unwrap_or_default())
    }

    /// `NFS_CG/<uid>`, checked: the delegated tree exists, and
    /// the path resolves to a direct child of NFS_CG. The NFS server is stopped by
    /// `cgroup.kill` on this group, so anything else (a missing tree, a uid with a slash
    /// or `..`, a symlink out) is refused. There is no fallback: without the tree, no NFS
    /// server runs.
    pub fn group_path(&self, uid: &str) -> Result<PathBuf> {
        let (root, nfs_cg) = (self.host.vms_root(), self.host.nfs_cg());
        if !root.is_dir() {
            return Err(Error::control(format!(
                "each fleet's NFS server runs in multiplet-host's delegated cgroup tree, and {} does not exist: reinstall the node (install.sh) and run under multiplet-host.service (node/docs/operations.md, Shared storage)",
                paths::display_path(&root)
            )));
        }
        if uid.is_empty() || !uid.chars().all(|c| c.is_ascii() && (c.is_ascii_alphanumeric() || c == '-' || c == '_')) {
            return Err(Error::control(format!("invalid fleet uid {} for an NFS server group", paths::quote(uid))));
        }
        let base = paths::realpath(&nfs_cg);
        let group = paths::realpath(&nfs_cg.join(uid));
        let real_root = paths::realpath(&root);
        if group.parent() != Some(base.as_path()) || !base.starts_with(&real_root) || base == real_root {
            return Err(Error::control(format!("NFS server group {} is not directly under {}", paths::display_path(&group), paths::display_path(&base))));
        }
        Ok(group)
    }

    /// PIDs reported by the kernel in the fleet's delegated cgroup.
    pub fn members(&self, group: &Path) -> Result<Vec<i64>> {
        let procs = paths::path(group).join("cgroup.procs");
        match system::read_text(&procs) {
            Ok(listed) => listed.split_whitespace().map(|p| p.parse().map_err(|e| Error::Invalid(format!("invalid cgroup PID: {e}")))).collect(),
            Err(error) if error.is_not_found() => Ok(Vec::new()),
            Err(error) => Err(error),
        }
    }

    /// The PID of the server process in the fleet's NFS cgroup
    /// `group`, or None: a member whose process name is the server's. Never the pid file,
    /// which the server writes where a guest may reach it. Only ever signalled through
    /// `signal_member` (membership checked again by PID descriptor).
    pub fn server_pid(&self, group: &Path) -> Result<Option<i64>> {
        for pid in self.members(group)? {
            let raw = match system::read_text(&self.proc.join(pid.to_string()).join("stat")) {
                Ok(s) => s, Err(e) if e.is_os() => continue, Err(e) => return Err(e),
            };
            let open = raw.find('(').map(|at| at + 1).unwrap_or(0);
            let close = raw.rfind(')').unwrap_or(raw.len().saturating_sub(1));
            if raw.get(open..close) == Some(SERVER) {
                return Ok(Some(pid));
            }
        }
        Ok(None)
    }

    /// A tmpfs of at most `mib` MiB on `path`, root's alone.
    fn tmpfs(&self, path: &Path, mib: u32) -> Result<()> {
        let flags = sealed::MS_NOSUID | sealed::MS_NODEV | sealed::MS_NOEXEC;
        sealed::mount_paths(Some(Path::new("tmpfs")), path, Some("tmpfs"), flags, Some(&format!("size={mib}m,mode=700")))
    }

    /// Whether one of the server's tmpfs is mounted on `path`.
    pub fn held(&self, path: &Path) -> Result<bool> {
        paths::check_path(path,"lstat")?;
        Ok(sealed::mount_point(path))
    }

    fn unmount(&self, path: &Path, options: &Options) -> Result<String> {
        self.unmounts.unmount(path, options)
    }

    /// Unmount one of the server's tmpfs (unmounts); detached if something
    /// still holds it, so a stop never waits on a reader of it. Refused during a
    /// writeback drain like any unmount: a tmpfs has no cgroup writeback, but the
    /// kernel's `cgroup_writeback_umount` (Ubuntu 6.8, fs/fs-writeback.c) does not look
    /// at the superblock, it waits for every inode switch in flight on the machine.
    pub fn drop_state(&self, path: &Path) -> Result<()> {
        match self.unmount(path, &Options::default()) {
            Ok(_) => Ok(()),
            Err(error) if error.is_control() && error.to_string().contains("busy") => self.unmount(path, &Options::lazy()).map(|_| ()),
            Err(error) => Err(error),
        }
    }

    /// Write what the server of `plan` and
    /// `entries` starts from: the two tmpfs (mounted if they are not), the mount points,
    /// the mount table, the plan and both configs. Returns `(the exports changed, the
    /// mounts changed)`.
    pub fn stage(&self, uid: &str, state: &Path, address: &str, entries: &[Entry], plan: &[Mount]) -> Result<(bool, bool)> {
        let state = &paths::path(state);
        let (conf, var) = (state.join("conf"), state.join("var"));
        for (path, mib) in [(&conf, CONF_MIB), (&var, VAR_MIB)] {
            if !self.held(path)? {
                mkdirs(path)?;
                self.tmpfs(path, mib)?;
            }
        }
        for name in [paths::basename(sealed::RECOVERY).as_str(), "tmp", "run/ganesha"] {
            mkdirs(&var.join(name))?;
        }
        for (_, target, _) in plan {
            if paths::path_str(target).starts_with("//") {
                return Err(Error::Invalid(format!("{} is not in the subpath of {}", paths::quote(target), paths::quote(sealed::CONF))));
            }
            let encoded = crate::exports::text::fsencode(&paths::path_str(target))?;
            let inside = Path::new(&encoded)
                .strip_prefix(sealed::CONF)
                .map_err(|_| {
                    Error::Invalid(format!(
                            "{} is not in the subpath of {}",
                            paths::quote(target),
                            paths::quote(sealed::CONF)
                        ),
                    )
                })?;
            mkdirs(&conf.join(inside))?;
        }
        let mut replanned = replace_plan(&state.join(sealed::PLAN), plan)?;
        replanned |= replace(&conf.join("mtab"), &mtab(plan))?;
        let inside = sealed_entries(entries, plan)?;
        let mut changed = false;
        for (name, graceless) in [("ganesha.conf", false), ("fresh.conf", true)] {
            changed |= replace(&conf.join(name), &self.render(uid, address, sealed::RECOVERY, &inside, graceless))?;
        }
        Ok((changed, replanned))
    }

    /// Poll `address` until it accepts connections, `deadline` expires, or `gone` returns true.
    fn listening(&self, address: &str, deadline: f64, gone: &mut dyn FnMut() -> bool) -> bool {
        while !self.host.probe(address, self.port, 0.5) {
            if multiplet_kernel::clock::monotonic() >= deadline || gone() {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_secs_f64(0.2));
        }
        true
    }

    /// The supervisor's command before `in_group`: the journal stream, the shell loop,
    /// the first run's config, the restarts', and the sealed entry.
    pub fn supervisor_argv(&self, uid: &str, state: &Path, first: &str) -> Vec<String> {
        let mut argv: Vec<String> =
            ["systemd-cat", "-t", &tag(uid), "/bin/sh", "-c", SUPERVISE, "supervise", first, "ganesha.conf"].iter().map(|a| a.to_string()).collect();
        argv.extend(self.entry(state));
        argv
    }

    /// Start the fleet's server, or bring a running one's exports up to date (`SIGHUP`; a
    /// change of its mounts restarts the server process). Returns once it answers on its
    /// address. Requires `multiplet-host`'s delegated cgroup tree (`group_path`); refuses
    /// without it, and refuses an export that is not an export image. `request`: the
    /// fleet's VMs, their addresses and its volumes in name order; `registry`: its
    /// registry directory (`work/fleet`), or `None` (a build).
    pub fn serve(
        &self,
        uid: impl Into<Value>,
        work: &Path,
        slot: u32,
        request: &ExportRequest,
        config: &Value,
        registry: Option<&Path>,
    ) -> Result<Identity> {
        let raw_uid = uid.into();
        let uid = raw_uid.as_str().ok_or_else(|| Error::control(format!("invalid fleet uid {raw_uid} for an NFS server group")))?;
        let group = self.group_path(uid)?;
        let state = state_dir(work);
        let address = system::nfs_address(slot);
        let entries = exports(&format!("10.{slot}.0.0/16"), registry, request)?;
        let plan = mounts(&entries);
        for (source, _, _) in &plan {
            let encoded = crate::exports::text::fsencode(source)?;
            if !self.exportfs.mounted(Path::new(&encoded))? {
                return Err(Error::control(format!("{source} is not a mounted export image: it is not served")));
            }
        }
        let identity = system::read_identity(&state.join(SUPERVISOR))?;
        let running = identity.as_ref().is_some_and(Identity::alive)
            && system::cgroup_of(identity.as_ref().unwrap().pid)?.as_deref() == Some(group.as_path())
            && self.held(&state.join("conf"))?;
        // A VM still running (a recovery, a resize) holds opens and locks to reclaim.
        let mut live_vms = false;
        for vm in &request.vms {
            if multiplet_kernel::fleet_record::read_vm::<VmMonitor>(work, vm).map_err(|e| Error::control(e.to_string()))?.process.is_some_and(|monitor| monitor.alive()) {
                live_vms = true;
                break;
            }
        }
        if !running {
            // Anything left of an earlier incarnation. With no VM of the fleet running,
            // every recorded client is gone and a grace period would only hold the new
            // guests' first opens: the state tmpfs goes too.
            self.stop(uid, work, live_vms)?;
        }
        mkdirs(&state)?;
        if !request.volumes.is_empty() {
            system::atomic_json(&state.join(VOLUMES), &request.volumes.iter().map(|volume| &volume.mount).collect::<Vec<_>>())?;
        } else {
            unlink_missing_ok(&state.join(VOLUMES))?;
        }
        let (changed, replanned) = self.stage(uid, &state, &address, &entries, &plan)?;
        if running {
            let identity = identity.expect("running supervisor has an identity");
            if let Some(pid) = self.server_pid(&group)?.filter(|pid| *pid != 0) {
                if replanned {
                    // New mounts need a new namespace: the supervisor starts the server again.
                    system::signal_member(pid, &group, libc::SIGTERM)?;
                    let deadline = multiplet_kernel::clock::monotonic() + multiplet_config::get().volumes.nfs_listen_timeout_s;
                    while self.server_pid(&group)? == Some(pid) && multiplet_kernel::clock::monotonic() < deadline {
                        std::thread::sleep(std::time::Duration::from_secs_f64(0.1));
                    }
                    if !self.listening(&address, deadline, &mut || false) {
                        return Err(Error::control(format!(
                            "NFS server for fleet {uid} did not answer on {address}:{} after its mounts changed; see journalctl -t {}",
                            self.port,
                            tag(uid)
                        )));
                    }
                } else if changed {
                    system::signal_member(pid, &group, libc::SIGHUP)?; // Ganesha re-reads its exports
                }
            }
            return Ok(identity);
        }
        // The program root, built here if it is not: a failure is this start's error.
        self.sealed.root(None)?;
        let group = self.host.nfs_group(uid, config)?;
        unlink_missing_ok(&state.join("stop"))?;
        let first = if !live_vms { "fresh.conf" } else { "ganesha.conf" };
        let mut process = spawn(&self.host.in_group(&group, self.supervisor_argv(uid, &state, first)), &state)?;
        let Some(identity) = Identity::of(process.pid()) else {
            return Err(Error::control(format!("NFS server supervisor for fleet {uid} exited at launch")));
        };
        system::atomic_json(&state.join(SUPERVISOR), &identity)?; // the identity alone: alive() compares every key
        let listen_s = multiplet_config::get().volumes.nfs_listen_timeout_s;
        let deadline = multiplet_kernel::clock::monotonic() + listen_s;
        if !self.listening(&address, deadline, &mut || process.poll().is_some()) {
            let exited = process.poll();
            self.stop(uid, work, false)?;
            let how = match exited {
                None => format!("within {listen_s} s"),
                Some(status) => format!("(its supervisor exited at once, status {status})"),
            };
            return Err(Error::control(format!(
                "NFS server for fleet {uid} did not answer on {address}:{} {how}; see journalctl -t {}",
                self.port,
                tag(uid)
            )));
        }
        Ok(identity)
    }

    /// Poll `gone` until it returns `true` or `timeout` seconds elapse.
    fn wait(&self, gone: &mut dyn FnMut() -> Result<bool>, timeout: f64) -> Result<bool> {
        let deadline = multiplet_kernel::clock::monotonic() + timeout;
        while !gone()? {
            if multiplet_kernel::clock::monotonic() >= deadline {
                return Ok(false);
            }
            std::thread::sleep(std::time::Duration::from_secs_f64(0.1));
        }
        Ok(true)
    }

    /// Stop the fleet's server and supervisor, bounded: SIGTERM to each member of the
    /// fleet's own NFS group (by PID descriptor, membership checked), then `cgroup.kill`
    /// on that group alone. Fails if a process survives both. The group is derived from
    /// `uid` and checked to be directly under `vms.NFS_CG` (never taken from a record);
    /// every process this module starts runs there from exec, so there is nothing to stop
    /// outside it. Then the server's two tmpfs are unmounted (unless `keep_state` is set,
    /// for a server about to start again under running VMs, whose recovery records are in
    /// one), and last the empty group is removed. Nothing to stop is not an error.
    pub fn stop(&self, uid: impl Into<Value>, work: &Path, keep_state: bool) -> Result<()> {
        let state = state_dir(work);
        if state.is_dir() {
            // The supervisor loop must not restart the server.
            let stop = state.join("stop");
            use std::os::unix::ffi::OsStrExt;
            let name = std::ffi::CString::new(stop.as_os_str().as_bytes()).map_err(|_| Error::Invalid("embedded null byte".into()))?;
            if unsafe { libc::utimensat(libc::AT_FDCWD, name.as_ptr(), std::ptr::null(), 0) } != 0 {
                std::fs::OpenOptions::new().write(true).create(true).truncate(false).open(&stop).map_err(|e| Error::from_io(&e, Some(&stop)))?;
            }
        }
        if !self.host.vms_root().is_dir() {
            // serve() refuses without the tree, so no server of this node can be running.
            return Ok(());
        }
        let uid = uid.into();
        let group = self.group_path(uid.as_str().ok_or_else(|| Error::control(format!("invalid fleet uid {uid} for an NFS server group")))?)?;
        if group.is_dir() {
            let members = self.members(&group)?;
            if members.contains(&std::process::id().into()) || members.contains(&unsafe { libc::getpgrp() }.into()) {
                return Err(Error::control(format!("refusing to stop NFS group {}: it contains this process", paths::display_path(&group))));
            }
            for member in &members {
                system::signal_member(*member, &group, libc::SIGTERM)?;
            }
            let mut gone = || Ok(self.members(&group)?.is_empty());
            if !self.wait(&mut gone, self.stop_timeout_s)? {
                system::write(&group.join("cgroup.kill"), "1")?;
                if !self.wait(&mut gone, self.kill_timeout_s)? {
                    let left: Vec<String> = self.members(&group)?.iter().map(ToString::to_string).collect();
                    return Err(Error::control(format!(
                        "NFS server processes [{}] survived SIGKILL in {}; retain the allocation and inspect host cleanup",
                        left.join(", "),
                        paths::display_path(&group)
                    )));
                }
            }
        }
        if state.is_dir() {
            let record = system::read_record::<Value>(&state.join(SUPERVISOR))?;
            let pid = record.as_ref().and_then(|record| record.get("pid")).and_then(Value::as_number);
            unlink_missing_ok(&state.join(SUPERVISOR))?;
            if let Some(pid) = pid.filter(|n| n.as_str().bytes().all(|b| b.is_ascii_digit())) {
                let pid = pid.as_str().parse::<i64>().map_err(|_| system::pid_overflow())?;
                if pid > 1 {
                    system::c_pid(pid)?;
                    reap(pid)?;
                }
            }
            if !keep_state {
                for path in [state.join("var"), state.join("conf")] {
                    if self.held(&path)? {
                        self.drop_state(&path)?;
                    }
                }
            }
        }
        if group.is_dir() {
            if let Err(error) = std::fs::remove_dir(&group) {
                eprintln!("cannot remove NFS cgroup {}: {error}", paths::display_path(&group));
            }
        }
        Ok(())
    }
}

pub use crate::exports::sealed::{GANESHA, plugins_dir};

/// What this crate reads of a VM's record: the VM monitor that may be running. The record is
/// the VM crate's (`resources::vms::record::Vm`, section `vm`); this crate reads the one field it needs
/// through the kernel crate, so that nothing built on the exports depends on the VM crate.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct VmMonitor {
    process: Option<multiplet_kernel::process::Identity>,
}

impl multiplet_kernel::fleet_record::Section for VmMonitor {
    const KEY: &'static str = "vm";
}
