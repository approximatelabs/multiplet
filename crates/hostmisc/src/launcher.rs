//! Enter a prepared cgroup and exec under the fleet's authority gate.
//! An owned launch fences parent death until it has published its identity.

use std::ffi::{OsStr, OsString};
use std::path::Path;

use multiplet_kernel::process::Identity;
use multiplet_kernel::{Error, Result};
use nodecore::{authority, control::Permission};
use serde::Deserialize;

/// The name of the environment variable that carries an owned launch's handoff.
pub const HANDOFF_ENV: &str = hostbase::records::OWNED_LAUNCH_ENV;

/// What the node hands an owned launch: the process that must still be its parent, where
/// the launched process records its identity, and the effect it is admitted under.
#[derive(Deserialize)]
struct Handoff {
    parent: Identity,
    permission: Permission,
    action: String,
    #[serde(default)]
    vm: Option<String>,
}

/// How the launcher ends without exec: an exit status, or an error (status 1).
#[derive(Debug)]
pub enum Stop {
    Exit(i32),
    Failed(Error),
}

impl From<Error> for Stop {
    fn from(error: Error) -> Self {
        Stop::Failed(error)
    }
}

impl std::fmt::Display for Stop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Stop::Exit(code) => write!(f, "exit status {code}"),
            Stop::Failed(error) => write!(f, "{error}"),
        }
    }
}

impl Stop {
    pub fn code(&self) -> i32 {
        match self {
            Stop::Exit(code) => *code,
            Stop::Failed(_) => 1,
        }
    }
}

fn os_error(context: &str) -> Error {
    let error = Error::last_os(None);
    Error { message: format!("{context}: {}", error.message), ..error }
}

/// PR_SET_PDEATHSIG: `signal` when the parent dies (0: none).
fn pdeathsig(signal: i32, context: &str) -> Result<()> {
    if unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, signal as libc::c_ulong, 0, 0, 0) } != 0 {
        return Err(os_error(context));
    }
    Ok(())
}

/// The CPUs a `cpuset.cpus.effective` text names (`0-3,8`).
pub fn cpu_ids(text: &str) -> Result<Vec<usize>> {
    let mut ids = std::collections::BTreeSet::new();
    let integer = |text: &str| text.trim().parse::<usize>().map_err(|_| Error::invalid(format!("invalid CPU index {text:?}")));
    for part in text.trim().split(',').filter(|part| !part.is_empty()) {
        let (first, last) = part.split_once('-').unwrap_or((part, part));
        let (first, last) = (integer(first)?, integer(last)?);
        if first <= last && last >= i32::MAX as usize {
            return Err(Error::invalid("CPU index is out of range"));
        }
        ids.extend(first..=last);
    }
    Ok(ids.into_iter().collect())
}

fn set_affinity(cpus: &[usize]) -> Result<()> {
    let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    for &cpu in cpus {
        if cpu >= libc::CPU_SETSIZE as usize {
            return Err(Error::invalid(format!("CPU {cpu} is beyond the affinity mask")));
        }
        unsafe { libc::CPU_SET(cpu, &mut set) };
    }
    if unsafe { libc::sched_setaffinity(0, std::mem::size_of_val(&set), &set) } != 0 {
        return Err(os_error("sched_setaffinity"));
    }
    Ok(())
}

/// Arm the parent-death fence, then check the parent is the one the handoff names. A parent
/// that is gone: exit 125.
fn check_handoff(handoff: &Handoff) -> std::result::Result<(), Stop> {
    // Before the ownership receipt commits, a dead parent must never leave a
    // delayed launcher that can later exec an untracked VMM/harness. Clear the
    // death signal only after the child's own durable identity is recorded.
    pdeathsig(libc::SIGKILL, "cannot arm launch parent-death fence")?;
    if i64::from(unsafe { libc::getppid() }) != handoff.parent.pid || !handoff.parent.alive() {
        return Err(Stop::Exit(125));
    }
    Ok(())
}

/// Join the cgroup `group`, take its CPUs, and (an owned launch) record this process's
/// identity in the record of the workspace its permission names (`harness.process`), then
/// clear the parent-death fence.
fn enter_group(group: &Path, handoff: Option<&Handoff>) -> Result<()> {
    if group != Path::new("-") {
        let procs = group.join("cgroup.procs");
        std::fs::write(&procs, std::process::id().to_string()).map_err(|e| Error::os(&e, Some(&procs)))?;
        let effective = group.join("cpuset.cpus.effective");
        if effective.exists() {
            let ids = cpu_ids(&multiplet_kernel::fs::read_text(&effective)?)?;
            if !ids.is_empty() {
                set_affinity(&ids)?;
            }
        }
    }
    if let Some(handoff) = handoff {
        let identity = Identity::of(i64::from(std::process::id()));
        resources::harness_record::update(Path::new(&handoff.permission.workspace), |held| held.process = identity)
            .map_err(|e| Error::control(e.to_string()))?;
        pdeathsig(0, "cannot complete launch ownership handoff")?;
    }
    Ok(())
}

/// The run's control socket when the command passes `--control PATH` (contract 9).
fn control_socket(argv: &[OsString]) -> Option<std::path::PathBuf> {
    argv.windows(2).find(|w| w[0] == "--control").map(|w| std::path::PathBuf::from(&w[1]))
}

/// Start the harness as this process's child (it dies with this process).
fn spawn_harness(program: &OsStr, args: &[OsString]) -> std::io::Result<std::process::Child> {
    use std::os::unix::process::CommandExt;
    let mut command = std::process::Command::new(program);
    command.args(args);
    unsafe {
        command.pre_exec(|| {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command.spawn()
}

/// Keep `<work>/agents/observed.json` (the run's status, read by the node's checks, the
/// console and the viewer) written from the run's status pushes while the harness runs; its
/// exit status (or signal) is this process's.
fn supervise(mut child: std::process::Child, socket: &Path) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    let work = socket.parent().and_then(Path::parent).map(Path::to_path_buf);
    if let Some(work) = work.clone() {
        let socket = socket.to_path_buf();
        std::thread::spawn(move || share(&socket, &work));
    }
    let observed = work.map(|work| work.join("agents/observed.json"));
    if let Some(observed) = observed {
        let socket = socket.to_path_buf();
        std::thread::spawn(move || mirror(&socket, &observed));
    }
    match child.wait() {
        Ok(status) => match status.signal() {
            // Die of the child's signal: whoever waits on this process sees what it would
            // have seen of the run itself (a kill, not an exit status).
            Some(signal) => unsafe {
                libc::signal(signal, libc::SIG_DFL);
                libc::raise(signal);
                128 + signal
            },
            None => status.code().unwrap_or(1),
        },
        Err(_) => 1,
    }
}

/// Keep the run's control socket usable by the workspace's owner (the node's unprivileged
/// service, which sets the run's model limit and closes it): the run makes it root's,
/// 0600. Checked every `SHARE_POLL_MS` for as long as the run lives (this thread dies with
/// the launcher), so a socket the run makes again is shared again. A failure is said once.
fn share(socket: &Path, work: &Path) {
    use multiplet_kernel::affordance_control::{share_with_owner, SHARE_POLL_MS};
    let mut said = false;
    loop {
        if let Err(e) = share_with_owner(socket, work) {
            if !said {
                eprintln!("launcher: cannot share the run's control socket {} with the workspace's owner: {e}", socket.display());
                said = true;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(SHARE_POLL_MS));
    }
}

/// Subscribe to the run's status and write each push to `observed` (atomically, the old
/// shape). The socket appears once the run has started: tried every 100 ms for 2 minutes.
fn mirror(socket: &Path, observed: &Path) {
    use multiplet_kernel::affordance_control::{Control, Status, Update};
    let write = |status: &Status| {
        let tmp = observed.with_extension("json.tmp");
        if let Ok(bytes) = serde_json::to_vec(status) {
            if std::fs::write(&tmp, bytes).is_ok() {
                let _ = std::fs::rename(&tmp, observed);
            }
        }
    };
    let mut control = None;
    for _ in 0..1200 {
        match Control::connect(socket, 30.0) {
            Ok(c) => { control = Some(c); break; }
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(100)),
        }
    }
    let Some(mut control) = control else { return };
    let mut last = None;
    if let Ok(Some(status)) = multiplet_kernel::affordance_control::observed(socket) {
        write(&status);
        last = Some(status);
    }
    if control.subscribe().is_err() {
        return;
    }
    loop {
        match control.update() {
            Ok(Some(Update::Status(status))) => {
                write(&status);
                last = Some(status);
            }
            Ok(Some(Update::Exit) | None) => break,
            Err(e) if e.message.contains("no answer in time") => {}
            Err(_) => break,
        }
    }
    if let Some(mut last) = last {
        last.quiescing = false;
        write(&last);
    }
}

/// The launch itself, under the authority gate: enter the group, then exec the command, or,
/// for a harness with a control socket, start it as a child and return it. The gate is
/// free again when this returns. `handoff` is the owned launch's (`HANDOFF_ENV`).
pub fn launch(authority: &dyn authority::Host, argv: &[OsString], handoff: Option<&OsStr>) -> std::result::Result<Option<std::process::Child>, Stop> {
    let handoff: Option<Handoff> = match handoff {
        None => None,
        Some(text) => serde_json::from_slice(text.as_encoded_bytes()).map_err(|e| Error::invalid(format!("invalid launch handoff: {e}")))?,
    };
    if let Some(handoff) = &handoff {
        check_handoff(handoff)?;
    }
    let (Some(group), Some(program)) = (argv.get(1), argv.get(2)) else {
        return Err(Error::invalid("usage: launcher <cgroup> <program> [args...]").into());
    };
    let enter = || -> std::result::Result<Option<std::process::Child>, Stop> {
        enter_group(Path::new(group), handoff.as_ref())?;
        if control_socket(&argv[2..]).is_some() {
            // Spawned under the authority gate, as the exec was; the gate is released when
            // this closure returns. Holding it while supervising would block later
            // effects of the fleet (including VM launches).
            return Ok(Some(spawn_harness(program, &argv[3..]).map_err(|e| Error::os(&e, Some(Path::new(program))))?));
        }
        use std::os::unix::process::CommandExt;
        let error = std::process::Command::new(program).args(&argv[3..]).exec();
        Err(Error::os(&error, Some(Path::new(program))).into())
    };
    let Some(handoff) = handoff.as_ref() else { return enter() };
    // The launcher meters one fleet and stays as the harness's parent, in its memory
    // cgroup: fold only that fleet's usage, not every fleet's on the node.
    let work = Path::new(&handoff.permission.workspace);
    let _ = multiplet_meter::execution_meter::scope_process_to(work);
    let scope = authority::Scope { vm: handoff.vm.clone(), ..Default::default() };
    let mut stopped = None;
    let admitted = authority::effect(authority, work, &handoff.action, Some(&handoff.permission), &scope, true, |_| {
        Ok(enter().map_err(|stop| stopped = Some(stop)).ok().flatten())
    });
    if let Some(stop) = stopped {
        return Err(stop);
    }
    Ok(admitted.map_err(Error::from)?)
}

/// The launcher program: `launch`, then supervise a harness started as a child until it
/// exits (its status is this process's).
pub fn run_os(authority: &dyn authority::Host, argv: &[OsString], handoff: Option<&OsStr>) -> std::result::Result<(), Stop> {
    if let (Some(child), Some(socket)) = (launch(authority, argv, handoff)?, control_socket(argv.get(2..).unwrap_or(&[]))) {
        std::process::exit(supervise(child, &socket));
    }
    Ok(())
}


#[cfg(test)]
mod mirror_tests {
    use super::*;

    /// Against a real contract-9 binary: AFFORDANCE_BIN=PATH AFFORDANCE_DEMO=DIR cargo test -- --ignored live_mirror
    #[test]
    #[ignore]
    fn live_mirror_writes_observed_and_returns_the_runs_exit() {
        let bin = std::env::var("AFFORDANCE_BIN").unwrap();
        let demo = std::env::var("AFFORDANCE_DEMO").unwrap();
        let work = tempfile::tempdir().unwrap();
        let run = work.path().join("agents");
        std::fs::create_dir_all(work.path().join("runtime")).unwrap();
        let status = std::process::Command::new("cp").args(["-r", &format!("{demo}/."), run.to_str().unwrap()]).status().unwrap();
        assert!(status.success());
        let socket = work.path().join("runtime/affordance.sock");
        let observed = run.join("observed.json");
        let closer = {
            let (socket, observed) = (socket.clone(), observed.clone());
            std::thread::spawn(move || {
                for _ in 0..300 {
                    if observed.exists() { break; }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                let seen: serde_json::Value = serde_json::from_slice(&std::fs::read(&observed).unwrap()).unwrap();
                assert!(seen["agents"].is_array() && seen["at"].is_number(), "{seen}");
                assert!(multiplet_kernel::affordance_control::close(&socket, 0).unwrap());
            })
        };
        std::env::set_current_dir(&run).unwrap();
        let args: Vec<OsString> = ["run", "--keep-running", "--control", socket.to_str().unwrap()].map(OsString::from).to_vec();
        let code = supervise(spawn_harness(OsStr::new(&bin), &args).unwrap(), &socket);
        closer.join().unwrap();
        let last: serde_json::Value = serde_json::from_slice(&std::fs::read(&observed).unwrap()).unwrap();
        eprintln!("exit {code}, last observed {last}");
        assert_eq!(code, 0);
    }
}
