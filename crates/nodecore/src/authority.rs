//! Local execution gate shared by controller publication and every host actuator.
//!
//! The gate covers admission of an effect, never guest waits or kernel reclaim.
//! Every execution requires a current host-owned permission. A late receipt is evidence even when its permission is now revoked.
//!
//! Where it lives: a fleet's authority state (the published snapshot
//! ``execution-authority.json`` and its gate ``execution-authority.lock``) is
//! Multiplet's, not the fleet's, so it is kept outside the fleet's workspace: ``<controlRoot>/fleet-control/NAME`` for the workspace
//! ``<controlRoot>/projects/NAME`` (``home``). The workspace is the fleet's XFS project
//! (disk_quota); a fleet that filled its quota would make every write of its authority fail
//! with ENOSPC, and with it the node-wide ``maintenance`` and ``maintenance-clear``,
//! preventing its stop from ever being published.
//!
//! The one control write left in the workspace is the runtime's own pause request
//! (``agents/control/pause.json``, stock Affordance's interface). Publication asks for it
//! ahead of the stop; the host's stop grants the fleet its stop headroom first and then
//! requests it again (driver ``stop``: ``disk_stop`` before ``harness.pause``), so a
//! full workspace defers that request to the host instead of failing the publication.

pub use meter::authority::{HOME, LOCK, NAME};


use crate::control::{self, Permission, Snapshot};
use crate::{intents::Requested, Error, Result};
use hostbase::system;
pub use meter::usage::UsageView;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

/// Operations imported from the host driver. Publication takes the same flock as admission.
pub trait Host: Send + Sync {
    fn read_snapshot(&self, work: &Path) -> Result<Option<Snapshot>> {
        read(work)
    }
    fn mkdir_workspace(&self, work: &Path) -> Result<()> {
        Ok(kernel::fs::mkdirs(work)?)
    }
    fn request_pause(&self, work: &Path) -> Result<()>;
    fn meter_view(&self, work: &Path, live: bool) -> Result<Option<UsageView>>;
    fn time(&self) -> Result<f64> {
        Ok(kernel::clock::wall_time())
    }
    fn gate(&self, work: &Path, wait: bool) -> Result<Box<dyn GateGuard>> {
        Ok(Box::new(gate(work, wait)?))
    }
    fn gate_shared(&self, work: &Path, wait: bool) -> Result<Box<dyn GateGuard>> {
        Ok(Box::new(gate_shared(work, wait)?))
    }
    fn check(&self, work: &Path, action: &str, permission: Option<&Permission>, scope: &Scope) -> Result<Option<Snapshot>> {
        _check(self, work, action, permission, scope)
    }
}
pub trait GateGuard {
    fn exit(self: Box<Self>) -> Result<()> {
        Ok(())
    }
}
impl GateGuard for kernel::fs::Locked {
    fn exit(self: Box<Self>) -> Result<()> {
        Ok(self.finish()?)
    }
}
pub(crate) fn under_gate<T>(
    guard: Box<dyn GateGuard>,
    body: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let value = body();
    guard.exit()?;
    value
}
impl GateGuard for () {}
/// What an effect touches beyond its fleet: one VM, one agent; `now` for the allowance.
pub use meter::authority::Scope;

// Keep the final path component even when it is "..", which Path::file_name omits.
fn name(work: &Path) -> &std::ffi::OsStr {
    work.components()
        .next_back()
        .map(|c| c.as_os_str())
        .unwrap_or_default()
}
pub fn home(work: &Path) -> Result<PathBuf> {
    let work = system::lexical(work);
    let parent = work.parent().unwrap_or(&work);
    let above = parent.parent().unwrap_or(parent);
    match name(parent).to_str() {
        Some("projects") => Ok(above.join(HOME).join(name(&work))),
        Some("preparations") => Ok(home(above)?.join("preparations").join(name(&work))),
        _ => Err(Error::with_args(
            "ControlError",
            vec![format!("{} is not a workspace (<controlRoot>/projects/NAME)", work.to_string_lossy()).into()],
        )),
    }
}
pub fn path(work: &Path) -> Result<PathBuf> {
    Ok(home(work)?.join(NAME))
}
pub fn _home(work: &Path) -> Result<PathBuf> {
    let dir = home(work)?;
    if dir.is_dir() {
        return Ok(dir);
    }
    let root = dir
        .ancestors()
        .skip(1)
        .find(|p| name(p) == HOME)
        .unwrap()
        .parent()
        .unwrap();
    let missing: Vec<_> = dir
        .ancestors()
        .take_while(|p| *p != root)
        .filter(|p| !p.exists())
        .collect();
    kernel::fs::mkdirs(&dir)?;
    if unsafe { libc::geteuid() } == 0 {
        let root = if root.as_os_str().is_empty() {
            Path::new(".")
        } else {
            root
        };
        let owner = fs::metadata(root).map_err(|e| Error::io(e, Some(root)))?;
        for p in missing {
            std::os::unix::fs::chown(p, Some(owner.uid()), Some(owner.gid()))
                .map_err(|e| Error::io(e, Some(p)))?;
        }
    }
    Ok(dir)
}
/// The fleet's execution authority gate: its deletion fence (a writer), then the gate
/// lock; released in the reverse order.
pub struct Gate {
    lock: kernel::fs::Locked,
    fence: Option<kernel::fs::Locked>,
}
impl GateGuard for Gate {
    fn exit(self: Box<Self>) -> Result<()> {
        let Gate { lock, fence } = *self;
        let closed = lock.finish();
        drop(fence);
        Ok(closed?)
    }
}
pub fn gate(work: &Path, wait: bool) -> Result<Gate> {
    gate_with_mode(work, wait, libc::LOCK_EX)
}

/// Shared execution-authority gate (`LOCK_SH`): admits concurrent read-only checks
/// (such as `vm_exec` spawning SSH commands) without serializing them against each other,
/// while still fencing strictly against exclusive authority publication (`LOCK_EX`).
pub fn gate_shared(work: &Path, wait: bool) -> Result<Gate> {
    gate_with_mode(work, wait, libc::LOCK_SH)
}

fn gate_with_mode(work: &Path, wait: bool, mode: libc::c_int) -> Result<Gate> {
    use std::os::unix::fs::OpenOptionsExt;
    let fence = crate::deletion_fence::writer_held(work)?;
    let path = kernel::fs::local_lock_path(&_home(work)?.join(LOCK))?;
    // Open read+append so `LOCK_SH` succeeds on Linux NFS (which requires FMODE_READ for LOCK_SH)
    // as well as local filesystems.
    let lock = fs::OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .mode(0o666)
        .open(&path)
        .map_err(|e| Error::io(e, Some(&path)))?;
    let acquired = if wait {
        kernel::fs::flock_within(&lock, &path, mode, multiplet_config::lock_wait())
    } else {
        kernel::fs::flock(&lock, mode | libc::LOCK_NB)
    };
    match acquired {
        Err(e) if e.is_blocking() => Err(Error::new(
            "Busy",
            format!("the execution authority gate of {} is held", work.display()),
        )),
        result => {
            result?;
            Ok(Gate { lock: kernel::fs::Locked::held(lock), fence })
        }
    }
}

pub fn projection(document: &Value) -> Result<Snapshot> {
    let snapshot = Snapshot::deserialize(document)
        .map_err(|e| Error::control(format!("invalid execution authority projection: {e}")))?;
    snapshot.validate()?;
    Ok(snapshot)
}
/// The published snapshot, validated; none when nothing was published.
pub fn read(work: &Path) -> Result<Option<Snapshot>> {
    system::read(&path(work)?)?.as_ref().map(projection).transpose()
}
/// Clear a build snapshot's `owner` when it is `owner` (the fleet that submitted the build
/// is forgotten), keeping the rest of the published document as it is. The caller holds the gate.
pub fn disown(work: &Path, owner: &str) -> Result<()> {
    let file = path(work)?;
    let Some(mut document) = system::read(&file)? else { return Ok(()) };
    projection(&document)?;
    if document.get("owner").and_then(Value::as_str) == Some(owner) {
        document["owner"] = Value::Null;
        crate::storage::atomic_json(&file, &document)?;
    }
    Ok(())
}
/// The published snapshot holds the fleet stopped (its ``effective``): what a privileged
/// launch worker checks before it starts anything. No snapshot: nothing asked a stop.
pub fn stop_requested(work: &Path) -> Result<bool> {
    Ok(read(work)?.is_some_and(|s| s.effective == Requested::Stopped))
}
/// Publish an outbox body (its JSON text) as the fleet's snapshot; the sequence the fence
/// acknowledges. The file is the body itself in the stored encoding, fields the snapshot
/// does not read (a build's `owner`, `operation_id`) included.
pub fn publish(host: &dyn Host, body: &str) -> Result<i64> {
    let document: Value = hostbase::doc::loads(body)?;
    let snapshot = projection(&document)?;
    let work = Path::new(&snapshot.workspace);
    // The workspace is the controller's: published for, it exists and is the
    // controller's own, created under the fleet's gate (and so its deletion fence).
    under_gate(host.gate(work, true)?, || {
        host.mkdir_workspace(work)?;
        let file = path(work)?;
        let old = system::read(&file)?.map(|old| projection(&old).map(|s| (s.sequence, old))).transpose()?;
        match old {
            Some((sequence, _)) if sequence > snapshot.sequence => return Ok(sequence),
            Some((sequence, old)) if sequence == snapshot.sequence => {
                if old != document {
                    return Err(Error::control("authority sequence reused for changed input"));
                }
            }
            _ => crate::storage::atomic_json(&file, &document)?,
        }
        let stopping = runtime_should_stop(&snapshot, work);
        if stopping {
            request_runtime_pause(host, work)?;
        }
        Ok(fence_ack(&snapshot, stopping))
    })
}

pub const QUOTA_ERRNOS: &[i32] = &[libc::ENOSPC, libc::EDQUOT];
fn request_runtime_pause(host: &dyn Host, work: &Path) -> Result<()> {
    match host.request_pause(work) {
        Err(e) if e.is_os() && e.errno.is_some_and(|n| QUOTA_ERRNOS.contains(&n)) => {
            eprintln!(
                "authority: {}: workspace full, the host stop could not request a checkpoint: {e}",
                work.display()
            );
            Ok(())
        }
        other => other,
    }
}
/// The fleet's record's `harness`; empty when it cannot be read.
fn harness(work: &Path) -> resources::harness_record::Harness {
    resources::harness_record::read(work).unwrap_or_default()
}
/// A managed harness launched under an earlier epoch than the snapshot's must stop.
fn runtime_should_stop(snapshot: &Snapshot, work: &Path) -> bool {
    let granted = harness(work).permission;
    snapshot.effective != Requested::Running
        || (snapshot.mode == "managed" && granted.is_some_and(|p| p.epoch as i64 != snapshot.epoch as i64))
}
/// The sequence a publication acknowledges: none (0) while a stopping runtime still runs.
fn fence_ack(snapshot: &Snapshot, stopping: bool) -> i64 {
    let work = Path::new(&snapshot.workspace);
    let running = || harness(work).process.is_some_and(|p| p.alive());
    if stopping && running() { 0 } else { snapshot.sequence }
}
pub fn _exhausted<H: Host + ?Sized>(host: &H, work: &Path, snapshot: &Snapshot, now: Option<f64>) -> Result<bool> {
    let budget = &snapshot.budget;
    let Some(measured) = host.meter_view(work, true)? else {
        let Some(deadline) = budget.deadline else { return Ok(false) };
        let clock = match now { Some(now) => now, None => host.time()? };
        return Ok(clock >= deadline);
    };
    Ok(budget.ceiling_seconds.is_some_and(|ceiling| measured.billable_seconds >= ceiling))
}
/// Whether an effect may run: the one decision (meter::authority::decide) over what `host`
/// reads. The snapshot, or none for a cleanup of a fleet that has none.
pub fn _check<H: Host + ?Sized>(
    host: &H,
    work: &Path,
    action: &str,
    permission: Option<&Permission>,
    scope: &Scope,
) -> Result<Option<Snapshot>> {
    /// The decision refused or failed, or the host could not read the allowance.
    enum Failure {
        Decision(meter::errors::Error),
        Host(Error),
    }
    impl From<meter::errors::Error> for Failure {
        fn from(e: meter::errors::Error) -> Self {
            Failure::Decision(e)
        }
    }
    let snap = host.read_snapshot(work)?;
    let allowance = |snap: &Snapshot| _exhausted(host, work, snap, scope.now).map_err(Failure::Host);
    match meter::authority::decide(snap.as_ref(), work, action, permission, scope, allowance) {
        Ok(()) => Ok(snap),
        Err(Failure::Decision(e)) => Err(e.into()),
        Err(Failure::Host(e)) => Err(e),
    }
}
/// Why the published allowance no longer admits work: `authorization_exhausted`, or none.
pub fn revoked(host: &dyn Host, work: &Path, now: Option<f64>) -> Result<Option<&'static str>> {
    let Some(snap) = host.read_snapshot(work)? else { return Ok(None) };
    Ok(_exhausted(host, work, &snap, now)?.then_some("authorization_exhausted"))
}
fn root<'a>(work: &'a Path, p: Option<&'a Permission>) -> &'a Path {
    p.map_or(work, |p| Path::new(&p.workspace))
}
pub fn effect<T>(
    host: &dyn Host,
    work: &Path,
    action: &str,
    p: Option<&Permission>,
    scope: &Scope,
    wait: bool,
    run: impl FnOnce(Option<Snapshot>) -> Result<T>,
) -> Result<T> {
    let root = root(work, p);
    let guard = if action == "exec" {
        host.gate_shared(root, wait)?
    } else {
        host.gate(root, wait)?
    };
    under_gate(guard, || run(host.check(root, action, p, scope)?))
}

/// Hold the native gate across an effect owned by another service adapter.
pub fn checked_gate(work: &Path, action: &str, permission: Option<&Permission>, scope: &Scope, wait: bool) -> Result<Gate> {
    let work = root(work, permission);
    let held = gate(work, wait)?;
    _check(&NodeHost, work, action, permission, scope)?;
    Ok(held)
}
pub fn check(host: &dyn Host, work: &Path, action: &str, p: Option<&Permission>, scope: &Scope) -> Result<Option<Snapshot>> {
    host.check(root(work, p), action, p, scope)
}

/// The fields of an operation request a receipt binds.
#[derive(Deserialize)]
struct Operation {
    operation_id: String,
    operation: String,
    fleet_uid: String,
    #[serde(default)]
    permission: Value,
}
/// What a receipt must repeat of its operation.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Binding {
    version: i64,
    operation_id: String,
    action: String,
    uid: String,
    input_digest: String,
}
/// The evidence of an executed effect: its operation's binding, the permission it ran
/// under (as the request carried it), what it did and when.
#[derive(Debug, Serialize)]
pub struct Receipt {
    #[serde(flatten)]
    binding: Binding,
    permission: Value,
    effect: Map<String, Value>,
    at: f64,
}
fn binding(request: &Value) -> Result<(Binding, Value)> {
    let op = Operation::deserialize(request).map_err(|e| Error::value(format!("operation request: {e}")))?;
    let binding = Binding {
        version: control::VERSION,
        operation_id: op.operation_id,
        action: op.operation,
        uid: op.fleet_uid,
        input_digest: control::plan_digest(request)?,
    };
    Ok((binding, op.permission))
}
/// The receipt of `request` (the operation as the driver sent it) having produced `effect`.
pub fn receipt(host: &dyn Host, request: &Value, effect: &Map<String, Value>) -> Result<Receipt> {
    let (binding, permission) = binding(request)?;
    Ok(Receipt { binding, permission, effect: effect.clone(), at: host.time()? })
}
pub fn validate_receipt(request: &Value, receipt: &Value) -> Result<()> {
    let (expected, _) = binding(request)?;
    if Binding::deserialize(receipt).ok() != Some(expected) {
        return Err(Error::control("effect receipt does not match frozen operation"));
    }
    Ok(())
}

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Condvar, LazyLock, Mutex},
    time::Duration,
};
type Job = Box<dyn FnOnce() -> Result<()> + Send>;
struct Reply {
    state: Mutex<JobState>,
    done: Condvar,
}
enum JobState {
    Waiting,
    Started,
    Abandoned,
    Done(std::thread::Result<Result<()>>),
}
struct Ticket {
    job: Job,
    reply: Arc<Reply>,
}
#[derive(Default)]
struct Turn {
    queue: VecDeque<Ticket>,
    leading: Option<Arc<()>>,
}
/// The admission queue of each workspace, by its spelling: two spellings that open the
/// same flock can still have separate leader queues.
static TURNS: LazyLock<Mutex<HashMap<PathBuf, Turn>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
impl Reply {
    fn complete(&self, value: std::thread::Result<Result<()>>) {
        *self.state.lock().unwrap() = JobState::Done(value);
        self.done.notify_all()
    }
    fn wait(&self, timeout: Duration) -> Result<()> {
        let (mut state, timeout_result) = self
            .done
            .wait_timeout_while(self.state.lock().unwrap(), timeout, |state| {
                !matches!(state, JobState::Done(_))
            })
            .unwrap();
        if timeout_result.timed_out() && matches!(*state, JobState::Waiting) {
            *state = JobState::Abandoned;
            return Err(Error::control(format!(
                "execution authority gate: no turn within {} s",
                timeout.as_secs()
            )));
        }
        while !matches!(*state, JobState::Done(_)) {
            state = self.done.wait(state).unwrap();
        }
        let JobState::Done(result) = std::mem::replace(&mut *state, JobState::Abandoned) else {
            unreachable!()
        };
        drop(state);
        match result {
            Ok(value) => value,
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }
}
// Every leadership tenure gets its own token. A previous leader must never clear
// the queue of the leader that followed it.
struct Tenure<'a> {
    key: &'a Path,
    token: &'a Arc<()>,
}
impl Drop for Tenure<'_> {
    fn drop(&mut self) {
        let mut turns = TURNS.lock().unwrap();
        let turn = turns.get_mut(self.key).unwrap();
        if turn
            .leading
            .as_ref()
            .is_some_and(|t| Arc::ptr_eq(t, self.token))
        {
            turn.leading = None;
            let failed = std::mem::take(&mut turn.queue);
            drop(turns);
            for ticket in failed {
                ticket.reply.complete(Ok(Err(Error::control(
                    "execution authority gate unavailable",
                ))));
            }
        }
    }
}
fn _lead(host: &dyn Host, key: &Path, token: &Arc<()>) -> Result<()> {
    let _tenure = Tenure { key, token };
    let guard = host.gate(key, true)?;
    loop {
        let mut turns = TURNS.lock().unwrap();
        let turn = turns.get_mut(key).unwrap();
        let pending = std::mem::take(&mut turn.queue);
        if pending.is_empty() {
            turn.leading = None;
            drop(turns);
            return guard.exit();
        }
        drop(turns);
        for ticket in pending {
            let mut state = ticket.reply.state.lock().unwrap();
            if matches!(*state, JobState::Abandoned) {
                continue;
            }
            *state = JobState::Started;
            drop(state);
            ticket
                .reply
                .complete(std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                    ticket.job,
                )));
        }
    }
}
/// Run `run` with the checked snapshot in the workspace's next gate turn: queued effects
/// share one turn, each checked on its own.
pub fn admit<T: Send + 'static>(
    host: Arc<dyn Host>,
    work: &Path,
    action: &str,
    permission: Option<Permission>,
    run: impl FnOnce(Option<Snapshot>) -> Result<T> + Send + 'static,
    scope: Scope,
) -> Result<T> {
    let key = root(work, permission.as_ref()).to_path_buf();
    let out = Arc::new(Mutex::new(None));
    let job: Job = {
        let (h, key, out, action) = (host.clone(), key.clone(), out.clone(), action.to_string());
        Box::new(move || {
            let value = run(h.check(&key, &action, permission.as_ref(), &scope)?)?;
            *out.lock().unwrap() = Some(value);
            Ok(())
        })
    };
    let reply = Arc::new(Reply {
        state: Mutex::new(JobState::Waiting),
        done: Condvar::new(),
    });
    let mut turns = TURNS.lock().unwrap();
    let turn = turns.entry(key.clone()).or_default();
    turn.queue.push_back(Ticket {
        job,
        reply: reply.clone(),
    });
    let leader = if turn.leading.is_none() {
        let token = Arc::new(());
        turn.leading = Some(token.clone());
        Some(token)
    } else {
        None
    };
    drop(turns);
    if let Some(token) = leader {
        _lead(&*host, &key, &token)?
    }
    reply.wait(Duration::from_secs(multiplet_config::get().controller.effect_admit_wait_s))?;
    let value = out.lock().unwrap().take();
    Ok(value.expect("a completed admission left its value"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            mpsc,
        },
        thread,
        time::Instant,
    };
    #[derive(Default)]
    struct Counting {
        fail: AtomicBool,
        turns: AtomicUsize,
        checked: Mutex<Vec<Option<String>>>,
        first_exit: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
    }
    struct PausedExit(Gate, mpsc::Sender<()>, mpsc::Receiver<()>);
    impl GateGuard for PausedExit {
        fn exit(self: Box<Self>) -> Result<()> {
            let PausedExit(file, left, resume) = *self;
            Box::new(file).exit()?;
            left.send(()).unwrap();
            resume.recv_timeout(Duration::from_secs(5)).unwrap();
            Ok(())
        }
    }
    impl Host for Counting {
        fn request_pause(&self, _: &Path) -> Result<()> {
            unreachable!()
        }
        fn meter_view(&self, _: &Path, _: bool) -> Result<Option<UsageView>> {
            unreachable!()
        }
        fn gate(&self, root: &Path, wait: bool) -> Result<Box<dyn GateGuard>> {
            if self.fail.load(Ordering::SeqCst) {
                return Err(Error::os_plain("no lock"));
            }
            let guard = gate(root, wait)?;
            self.turns.fetch_add(1, Ordering::SeqCst);
            if let Some((left, resume)) = self.first_exit.lock().unwrap().take() {
                return Ok(Box::new(PausedExit(guard, left, resume)));
            }
            Ok(Box::new(guard))
        }
        fn check(&self, _: &Path, _: &str, _: Option<&Permission>, scope: &Scope) -> Result<Option<Snapshot>> {
            self.checked.lock().unwrap().push(scope.vm.clone());
            if scope.vm.as_deref() == Some("revoked") {
                return Err(Error::stop_preempted("VM membership was revoked"));
            }
            Ok(None)
        }
    }
    #[test]
    fn test_queued_effects_run_in_one_gate_turn_and_are_each_checked() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("projects/f");
        let host = Arc::new(Counting::default());
        let (started, entered) = mpsc::channel();
        let (release, released) = mpsc::channel();
        thread::scope(|s| {
            let leader = s.spawn(|| {
                admit(
                    host.clone(),
                    &work,
                    "start",
                    None,
                    move |_| {
                        started.send(()).unwrap();
                        released.recv().unwrap();
                        Ok("vm-0")
                    },
                    Scope {
                        vm: Some("vm-0".into()),
                        ..Default::default()
                    },
                )
            });
            entered.recv_timeout(Duration::from_secs(5)).unwrap();
            let others: Vec<_> = ["vm-1", "revoked", "vm-2"]
                .into_iter()
                .map(|vm| {
                    let h = host.clone();
                    let w = &work;
                    s.spawn(move || {
                        admit(
                            h,
                            w,
                            "start",
                            None,
                            move |_| Ok(vm),
                            Scope {
                                vm: Some(vm.into()),
                                ..Default::default()
                            },
                        )
                    })
                })
                .collect();
            let deadline = Instant::now() + Duration::from_secs(5);
            while TURNS.lock().unwrap()[&work]
                .queue
                .len()
                != 3
            {
                if Instant::now() > deadline {
                    drop(release);
                    panic!("followers did not queue")
                }
                thread::yield_now()
            }
            release.send(()).unwrap();
            assert_eq!(leader.join().unwrap().unwrap(), "vm-0");
            for (vm, result) in ["vm-1", "revoked", "vm-2"].into_iter().zip(others) {
                let result = result.join().unwrap();
                if vm == "revoked" {
                    assert!(result.unwrap_err().is_preempted())
                } else {
                    assert_eq!(result.unwrap(), vm)
                }
            }
        });
        assert_eq!(host.turns.load(Ordering::SeqCst), 1);
        let mut checked: Vec<_> = host.checked.lock().unwrap().iter().flatten().cloned().collect();
        checked.sort();
        assert_eq!(checked, ["revoked", "vm-0", "vm-1", "vm-2"]);
    }
    #[test]
    fn test_a_finished_leader_never_fails_the_next_leaders_queue() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("projects/f");
        let host = Arc::new(Counting::default());
        let (left, a_unlocked) = mpsc::channel();
        let (resume_a, resume) = mpsc::channel();
        *host.first_exit.lock().unwrap() = Some((left, resume));
        let (running, b_running) = mpsc::channel();
        let (release_b, release) = mpsc::channel();
        let submit = |run: Box<dyn FnOnce(Option<Snapshot>) -> Result<&'static str> + Send>| {
            admit(
                host.clone(),
                &work,
                "inspect",
                None,
                run,
                Scope::default(),
            )
        };
        thread::scope(|s| {
            let a = s.spawn(|| submit(Box::new(|_| Ok("a"))));
            a_unlocked.recv_timeout(Duration::from_secs(5)).unwrap();
            let b = s.spawn(|| {
                submit(Box::new(move |_| {
                    running.send(()).unwrap();
                    release.recv_timeout(Duration::from_secs(5)).unwrap();
                    Ok("b")
                }))
            });
            b_running.recv_timeout(Duration::from_secs(5)).unwrap();
            let c = s.spawn(|| submit(Box::new(|_| Ok("c"))));
            let key = work.clone();
            let until = Instant::now() + Duration::from_secs(5);
            while TURNS.lock().unwrap()[&key].queue.is_empty() {
                assert!(Instant::now() < until, "C did not enter B's queue");
                thread::yield_now();
            }
            resume_a.send(()).unwrap();
            assert_eq!(a.join().unwrap().unwrap(), "a");
            release_b.send(()).unwrap();
            assert_eq!(b.join().unwrap().unwrap(), "b");
            assert_eq!(c.join().unwrap().unwrap(), "c");
        });
    }
    #[test]
    fn test_a_waiter_does_not_wait_forever() {
        assert!(multiplet_config::get().controller.effect_admit_wait_s > 0);
        let reply = Reply {
            state: Mutex::new(JobState::Waiting),
            done: Condvar::new(),
        };
        assert_eq!(
            reply.wait(Duration::ZERO).unwrap_err().to_string(),
            "execution authority gate: no turn within 0 s"
        );
        assert!(matches!(*reply.state.lock().unwrap(), JobState::Abandoned));
    }
    #[test]
    fn callback_unwinds_on_its_submitter_and_leaves_the_next_turn_available() {
        
        let dir = tempfile::tempdir().unwrap();
        let work = dir
            .path()
            .join("projects")
            .join("f");
        let host = Arc::new(Counting::default());
        let fail = std::panic::catch_unwind(|| {
            admit(
                host.clone(),
                &work,
                "inspect",
                None,
                |_| -> Result<()> { std::panic::panic_any(145_u32) },
                Scope::default(),
            )
        });
        assert_eq!(*fail.unwrap_err().downcast::<u32>().unwrap(), 145);
        assert_eq!(
            admit(
                host,
                &work,
                "inspect",
                None,
                |_| Ok(5),
                Scope::default()
            )
            .unwrap(),
            5
        );
        assert!(work
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join(HOME)
            .join(work.file_name().unwrap())
            .join(LOCK)
            .is_file());
    }
    #[test]
    fn test_a_failed_gate_fails_every_queued_effect() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("projects/f");
        let host = Arc::new(Counting::default());
        host.fail.store(true, Ordering::SeqCst);
        assert!(admit(
            host.clone(),
            &work,
            "start",
            None,
            |_| Ok(1),
            Scope::default()
        )
        .unwrap_err()
        .is_os());
        host.fail.store(false, Ordering::SeqCst);
        assert_eq!(
            admit(
                host,
                &work,
                "start",
                None,
                |_| Ok(3),
                Scope::default()
            )
            .unwrap(),
            3
        );
    }

    #[test]
    fn test_gate_shared_allows_concurrent_readers_and_blocks_exclusive_writer() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("projects/f");
        std::fs::create_dir_all(&work).unwrap();
        let r1 = gate_shared(&work, false).unwrap();
        let r2 = gate_shared(&work, false).unwrap();
        // Exclusive writer must see Busy while any shared reader holds the gate.
        let err = gate(&work, false).err().expect("exclusive gate must block on shared readers");
        assert_eq!(err.class, "Busy");
        Box::new(r1).exit().unwrap();
        let err2 = gate(&work, false).err().expect("exclusive gate must block on remaining reader");
        assert_eq!(err2.class, "Busy");
        Box::new(r2).exit().unwrap();
        // Once all readers exit, exclusive writer acquires immediately and blocks readers.
        let w = gate(&work, false).unwrap();
        let r_err = gate_shared(&work, false).err().expect("shared reader must block on exclusive writer");
        assert_eq!(r_err.class, "Busy");
        Box::new(w).exit().unwrap();
        let r3 = gate_shared(&work, false).unwrap();
        Box::new(r3).exit().unwrap();
    }
}


/// The executor's native host.
pub struct NodeHost;
fn meter_error(e: meter::errors::Error) -> Error {
    let mut error = Error::new(e.class(), e.message);
    error.errno = e.errno;
    if let Some(cause) = e.cause {
        error.attrs.set("cause", cause.into())
    }
    error
}
impl Host for NodeHost {
    fn request_pause(&self, work: &Path) -> Result<()> {
        meter::runtime_control::request_pause(work).map_err(meter_error)
    }
    fn meter_view(&self, work: &Path, live: bool) -> Result<Option<UsageView>> {
        use meter::execution_meter::{Meter, View};
        static METER: LazyLock<Meter> = LazyLock::new(Meter::new);
        METER.view(work, View { live, ..Default::default() }).map_err(meter_error)
    }
}

