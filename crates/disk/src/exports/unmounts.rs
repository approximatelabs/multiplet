//! Every unmount goes through `Unmounts::unmount`.
//!
//! The last unmount of a filesystem waits for cgroup writeback. A switch that never
//! finishes leaves that wait, and every later unmount on the machine, asleep until
//! reboot. This guard therefore fails closed:
//!
//! - an unmount starts only when a caller asks (a release, a removal, a stop, or the
//!   idle image pass);
//! - a stuck unmount blocks every new one. Stuck means a live marker older than
//!   `stuck_s`, a marker that cannot be read (it is kept), or a task asleep in an
//!   unmount path for longer than `stuck_s` with no context switch between looks.
//!   The error is `Unavailable` and names the task. Health reports the same set;
//! - a writeback drain blocks the same way: an inode-switch worker seen on both of
//!   two looks `confirm_s` apart. A task in `cgroup_writeback_umount` during a drain
//!   is waiting, not stuck, and its age counts from the drain's end;
//! - each unmount runs in a child. The caller stops waiting at `timeout_s`; the child
//!   keeps its marker. Image mounts are never detached lazily.
//!
//! A task counts only when it is still there on the second look. A look that found
//! nothing holds for `clean_s`. Markers are read every time.

use crate::exports::errors::{Error, Result};
use crate::exports::paths;
use crate::exports::system;
use serde::{Deserialize, Serialize};
use serde_json::{Number, Value};
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;

pub const MARKERS: &str = "/run/multiplet/unmounts"; // root's: one record per unmount in progress (gone at a reboot)
pub const PROC: &str = "/proc";
pub const KERNEL: &str = "umount"; // cgroup_writeback_umount, path_umount, ksys_umount, __x64_sys_umount...
pub const ADVICE: &str = "do not restart node services; the kernel's writeback is stuck; reboot in a window";
/// A writeback drain (module doc): the workqueue whose workers run inode switches,
/// and the functions of a drain in a worker's kernel stack.
pub const DRAIN_QUEUE: &str = "inode_switch_wbs";
pub const DRAIN_KERNEL: [&str; 2] = ["inode_switch_wbs_work_fn", "cleanup_offline_cgwb"];
pub const DRAIN_REASON: &str = "the kernel is draining a removed cgroup's writeback; any unmount now would wait for it";
pub const DRAIN_SINCE: &str = "/run/multiplet/writeback-drain.json"; // root's: when the current drain was first seen
/// Root's: {"<pid>:<start ticks>": {"first": when first seen asleep in an unmount path,
/// "switches": its context switches then}}, rewritten by each look (gone at a reboot).
pub const WAITS: &str = "/run/multiplet/unmount-waits.json";
pub const WAIT_FUNCTION: &str = "cgroup_writeback_umount"; // where an unmount waits for a drain

fn kernel(name: &str) -> bool {
    name.contains(KERNEL)
}

fn drain_kernel(name: &str) -> bool {
    DRAIN_KERNEL.iter().any(|function| name.contains(function))
}

/// A deadline in seconds. `Unlimited` waits without one. The message of an unmount
/// past its deadline names the deadline.
#[derive(Debug, Clone, PartialEq)]
pub enum Seconds {
    Int(i64),
    Float(f64),
    Unlimited,
}

impl From<f64> for Seconds { fn from(n: f64) -> Self { Self::Float(n) } }
impl From<i64> for Seconds { fn from(n: i64) -> Self { Self::Int(n) } }

impl Seconds {
    fn value(&self) -> Option<f64> {
        match self {
            Seconds::Int(n) => Some(*n as f64),
            Seconds::Float(f) => Some(*f),
            Seconds::Unlimited => None,
        }
    }
}

impl fmt::Display for Seconds {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Seconds::Unlimited => f.write_str("unlimited"),
            Seconds::Int(n) => write!(f, "{n}"),
            Seconds::Float(x) => write!(f, "{x}"),
        }
    }
}

/// The child process of one unmount, its streams captured.
pub struct Child(Option<std::process::Child>);

impl Drop for Child {
    fn drop(&mut self) {
        if let Some(child) = self.0.take() { system::release_child(child); }
    }
}

impl Child {
    pub fn pid(&self) -> i64 {
        self.0.as_ref().unwrap().id() as i64
    }
    /// `(stdout, stderr, returncode)`, or None past the deadline.
    pub fn communicate(&mut self, timeout: Option<f64>) -> Result<Option<(String, String, i32)>> {
        system::communicate(self.0.as_mut().unwrap(), timeout)
    }
    pub fn kill(&mut self) -> Result<()> {
        system::kill_child(self.0.as_mut().unwrap())
    }
    /// Its return code once it has exited.
    pub fn poll(&mut self) -> Option<i32> {
        system::poll_child(self.0.as_mut().unwrap()).ok().flatten().map(system::returncode)
    }
}

/// Start the child of one unmount, its streams captured.
pub fn spawn<T: AsRef<std::ffi::OsStr>>(argv: &[T]) -> Result<Child> {
    system::validate_argv(argv)?;
    system::collect_children();
    let mut cmd = system::command(argv[0].as_ref());
    let child = system::exec_command(cmd
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped()), true).and_then(std::process::Command::spawn)
        .map_err(|e| Error::from_io(&e, Some(Path::new(argv[0].as_ref()))))?;
    Ok(Child(Some(child)))
}

#[derive(PartialEq, Eq)]
enum ProcessState { Running, Uninterruptible, Zombie, Other(String) }

impl ProcessState {
    fn code(&self) -> &str {
        match self {
            Self::Running => "R",
            Self::Uninterruptible => "D",
            Self::Zombie => "Z",
            Self::Other(code) => code,
        }
    }
}

/// A task of `_scan`: asleep in state D with an unmount function in its kernel stack.
#[derive(Debug, Clone, PartialEq)]
pub struct Scanned {
    pub pid: i64,
    pub command: String,
    pub function: String,
    pub start: u64,
    pub switches: Option<u128>,
}

/// A stuck (or waiting) unmount as `look` reports it: ``{pid, command, seconds, function,
/// target?}`` (``target``: one the node started).
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct Task {
    pub pid: i64,
    pub command: String,
    pub seconds: Number,
    pub function: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

/// A kernel worker in a writeback drain: ``{pid, command, function}``.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct Worker {
    pub pid: i64,
    pub command: String,
    pub function: String,
}

/// ``{seconds, workers, waiting}``.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct Drain {
    pub seconds: Number,
    pub workers: Vec<Worker>,
    pub waiting: Vec<Task>,
}

/// What `look` returns: ``{"stuck": [...], "drain": None or {...}}``.
#[derive(Debug, Clone, PartialEq, Default, Deserialize, Serialize)]
pub struct Look {
    pub stuck: Vec<Task>,
    pub drain: Option<Drain>,
}

impl Look {
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).expect("unmount state serializes")
    }
}

#[derive(Deserialize, Serialize)]
struct Marker {
    #[serde(deserialize_with = "multiplet_kernel::lenient::int")]
    pid: i64,
    #[serde(deserialize_with = "whole_u64")]
    start: u64,
    #[serde(default, deserialize_with = "read_target")]
    target: Option<String>,
    // Missing or null means "just written". Anything else that is not a finite
    // time fails the decode, and an unreadable marker blocks new unmounts.
    #[serde(default, deserialize_with = "read_stamp")]
    at: Option<f64>,
}

#[derive(Deserialize, Serialize)]
struct DrainSince {
    #[serde(deserialize_with = "read_time")]
    since: Option<f64>,
}

#[derive(Clone, PartialEq, Deserialize, Serialize)]
struct Wait {
    #[serde(default, deserialize_with = "read_time")]
    first: Option<f64>,
    #[serde(default, deserialize_with = "opt_u128")]
    switches: Option<u128>,
}

fn whole_u64<'de, D: serde::Deserializer<'de>>(de: D) -> std::result::Result<u64, D::Error> {
    u64::try_from(multiplet_kernel::lenient::int(de)?).map_err(serde::de::Error::custom)
}

fn read_time<'de, D: serde::Deserializer<'de>>(de: D) -> std::result::Result<Option<f64>, D::Error> {
    let value = Value::deserialize(de)?;
    Ok(parse_time(&value))
}

/// A finite timestamp, or null. Any other JSON is refused.
fn read_stamp<'de, D: serde::Deserializer<'de>>(de: D) -> std::result::Result<Option<f64>, D::Error> {
    match Value::deserialize(de)? {
        Value::Null => Ok(None),
        other => parse_time(&other)
            .map(Some)
            .ok_or_else(|| serde::de::Error::custom("invalid unmount marker timestamp")),
    }
}

fn parse_time(value: &Value) -> Option<f64> {
    value.as_f64().or_else(|| value.as_str()?.trim().parse().ok()).filter(|value| value.is_finite())
}

fn opt_u128<'de, D: serde::Deserializer<'de>>(de: D) -> std::result::Result<Option<u128>, D::Error> {
    match multiplet_kernel::lenient::opt_int(de)? {
        None => Ok(None),
        Some(value) => u128::try_from(value).map(Some).map_err(serde::de::Error::custom),
    }
}

fn read_target<'de, D: serde::Deserializer<'de>>(de: D) -> std::result::Result<Option<String>, D::Error> {
    Ok(match Value::deserialize(de)? {
        Value::Null => None,
        Value::String(target) => Some(target),
        other => Some(other.to_string()),
    })
}

/// Options for [`Unmounts::unmount`].
#[derive(Debug, Clone, PartialEq)]
pub struct Options {
    pub lazy: bool,
    pub command: Option<Vec<std::ffi::OsString>>,
    pub timeout: Seconds,
}

impl Default for Options {
    fn default() -> Self {
        Options { lazy: false, command: None, timeout: Seconds::Int(multiplet_config::get().volumes.unmount_timeout_s as i64) }
    }
}

impl Options {
    pub fn lazy() -> Self {
        Options { lazy: true, ..Options::default() }
    }
    pub fn command<T: Into<std::ffi::OsString>>(argv: Vec<T>) -> Self {
        Options { command: Some(argv.into_iter().map(Into::into).collect()), ..Options::default() }
    }
    /// Whether the call passed no keyword at all (`unmount(path)`).
    pub fn plain(&self) -> bool {
        *self == Options::default()
    }
}

/// The guard: its limits and paths (fields, so a test points them at a directory of its
/// own) and its two pieces of process state.
pub struct Unmounts {
    pub stuck_s: f64,
    pub confirm_s: f64,
    pub clean_s: f64,
    pub markers: PathBuf,
    pub proc: PathBuf,
    pub drain_since: PathBuf,
    pub waits: PathBuf,
    left: Mutex<Vec<Child>>, // children past their deadline: never waited for, reaped once they exit
    clean: Mutex<Option<f64>>,        // monotonic() of the last look at every task that found none
}

impl Default for Unmounts {
    fn default() -> Self {
        Unmounts::new()
    }
}

impl Unmounts {
    pub fn new() -> Self {
        Unmounts {
            stuck_s: multiplet_config::get().volumes.unmount_stuck_s,
            confirm_s: multiplet_config::get().volumes.unmount_confirm_s,
            clean_s: multiplet_config::get().volumes.unmount_clean_s,
            markers: PathBuf::from(MARKERS),
            proc: PathBuf::from(PROC),
            drain_since: PathBuf::from(DRAIN_SINCE),
            waits: PathBuf::from(WAITS),
            left: Mutex::new(Vec::new()),
            clean: Mutex::new(None),
        }
    }

    /// ``(state, start ticks, command)`` of a process; None when it is gone
    /// or its record cannot be read (the IoError, InvalidValue or OutOfBounds every caller
    /// catches).
    fn task(&self, pid: &str) -> Option<(ProcessState, u64, String)> {
        let raw = system::read_text(&self.proc.join(pid).join("stat")).ok()?;
        let mut fields = paths::stat_fields(&raw);
        let state = match fields.next()? {
            "R" => ProcessState::Running,
            "D" => ProcessState::Uninterruptible,
            "Z" => ProcessState::Zombie,
            code => ProcessState::Other(code.into()),
        };
        let start = fields.nth(18)?.parse().ok()?;
        let open = raw.find('(').map(|at| at + 1).unwrap_or(0);
        let close = raw.rfind(')').unwrap_or(raw.char_indices().next_back().map_or(0, |(i,_)| i));
        let command = raw.get(open..close).unwrap_or("").to_string();
        Some((state, start, command))
    }

    fn stack_names(&self, pid: &str, blank: bool) -> Result<Vec<String>> {
        let text = match system::read_text(&self.proc.join(pid).join("stack")) {
            Ok(text) => text,
            Err(e) if e.is_os() => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        Ok(
            text.lines()
                .filter(|line| blank || !line.trim().is_empty())
                .map(|line| {
                    let after = line.split_once("] ").map(|(_, rest)| rest).unwrap_or(line);
                    after.split('+').next().unwrap_or("").trim().to_string()
                })
                .collect(),
        )
    }

    /// The unmount function in a task's kernel stack, else its innermost
    /// function; None when the stack cannot be read (root only).
    pub fn function(&self, pid: &str) -> Result<Option<String>> {
        let names = self.stack_names(pid, false)?;
        Ok(names.iter().find(|name| kernel(name)).or(names.first()).cloned())
    }

    /// The drain a kernel worker is in (module doc),
    /// else None: a drain function in its kernel stack, or state `R` on the inode-switch
    /// workqueue. A worker's name carries the workqueue of the work it runs now after a
    /// `+`.
    fn draining(&self, pid: &str, state: &ProcessState, command: &str) -> Result<Option<String>> {
        if !command.starts_with("kworker/") || !command.contains('+') {
            return Ok(None);
        }
        // Unreadable: not root, or running on another CPU (an empty stack).
        let names = self.stack_names(pid, true)?;
        if let Some(function) = names.into_iter().find(|name| drain_kernel(name)) {
            return Ok(Some(function));
        }
        let queue = command.split_once('+').map(|(_, queue)| queue).unwrap_or("");
        Ok((*state == ProcessState::Running && queue == DRAIN_QUEUE).then(|| format!("{DRAIN_QUEUE}, running")))
    }

    /// A task's context switches so far (voluntary and not): unchanged
    /// between two looks, it never ran in between. None when unreadable.
    pub fn switches(&self, pid: &str) -> Option<u128> {
        let text = system::read_text(&self.proc.join(pid).join("status")).ok()?;
        let mut total = 0u128;
        for line in text.lines() {
            if line.starts_with("voluntary_ctxt_switches:") || line.starts_with("nonvoluntary_ctxt_switches:") {
                total = total.checked_add(line.split_whitespace().nth(1)?.parse().ok()?)?;
            }
        }
        Some(total)
    }

    /// The tasks asleep in state D with an unmount function in their kernel
    /// stack (`start` and `switches` tell the same sleep in a later look), and the kernel
    /// workers in a writeback drain (`draining`). Both in the order /proc lists them.
    pub fn scan(&self) -> Result<(Vec<Scanned>, Vec<Worker>)> {
        let (mut found, mut drain) = (indexmap::IndexMap::new(), indexmap::IndexMap::new());
        let names = names(&self.proc);
        let names = names.iter().filter_map(|name| name.to_str()).filter(|name| !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit()));
        for name in names {
            let Some((state, start, command)) = self.task(&name) else { continue };
            if let Some(function) = self.draining(name, &state, &command)? {
                let Ok(pid) = name.parse::<i64>() else { continue };
                drain.insert(pid, Worker { pid, command, function });
                continue;
            }
            if state != ProcessState::Uninterruptible {
                continue;
            }
            if let Some(function) = self.function(&name)? {
                if kernel(&function) {
                    let Ok(pid) = name.parse::<i64>() else { continue };
                    found.insert(pid, Scanned { pid, command, function, start, switches: self.switches(name) });
                }
            }
        }
        Ok((found.into_values().collect(), drain.into_values().collect()))
    }

    /// Write `record` to the root-owned `path` whole (None: remove
    /// it). Best effort.
    fn save(&self, path: &Path, record: Option<&impl Serialize>) {
        let Some(record) = record else {
            let _ = std::fs::remove_file(path);
            return;
        };
        let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        if system::private_dir(parent).is_err() {
            return;
        }
        let _ = system::atomic_json(path, record);
    }

    /// When the drain seen now began (`drain_since`, kept across
    /// processes and gone at a reboot); forgotten once a look finds none. Best effort:
    /// unwritable, it is now.
    fn since(&self, stamp: f64, draining: bool) -> Option<f64> {
        if !draining {
            let _ = std::fs::remove_file(&self.drain_since);
            return None;
        }
        if let Some(since) = system::read_record::<DrainSince>(&self.drain_since).ok().flatten().and_then(|r| r.since) {
            return Some(since);
        }
        self.save(&self.drain_since, Some(&DrainSince { since: Some(stamp) }));
        Some(stamp)
    }

    /// Track uninterrupted time in an unmount path using the process identity
    /// and context switches. Drain waiters start over on every look.
    fn asleep(&self, stamp: f64, tasks: &[Scanned], restart: &[i64]) -> BTreeMap<i64, f64> {
        let before = system::read_record::<BTreeMap<String, Value>>(&self.waits).ok().flatten().unwrap_or_default();
        let before: BTreeMap<String, Wait> = before.into_iter().filter_map(|(key, value)| {
            serde_json::from_value(value).ok().map(|wait| (key, wait))
        }).collect();
        let mut after = BTreeMap::new();
        let mut seconds = BTreeMap::new();
        for task in tasks {
            let key = format!("{}:{}", task.pid, task.start);
            let switches = task.switches;
            let first = before.get(&key)
                .filter(|seen| switches.is_some() && seen.switches == switches && !restart.contains(&task.pid))
                .and_then(|seen| seen.first)
                .filter(|&first| first < stamp)
                .unwrap_or(stamp);
            after.insert(key, Wait { first: Some(first), switches });
            seconds.insert(task.pid, stamp - first);
        }
        if after != before {
            self.save(&self.waits, (!after.is_empty()).then_some(&after));
        }
        seconds
    }

    /// Drop finished unmount helper children from the tracked list.
    fn reap(&self) {
        let mut left = self.left.lock().unwrap();
        left.retain_mut(|child| child.poll().is_none());
    }

    /// The unmounts the node started that run for more than `stuck_s`;
    /// the markers of those that ended are removed.
    fn marked(&self, stamp: f64) -> Result<Vec<Task>> {
        self.reap();
        let mut found = BTreeMap::new();
        let names = names(&self.markers);
        for name in names {
            if !name.as_encoded_bytes().ends_with(b".json") {
                continue; // one being written
            }
            let path = self.markers.join(&name);
            // A marker that cannot be read may still belong to an unmount stuck in
            // the kernel. Keep the file and refuse every later unmount.
            let record = match system::read_record::<Marker>(&path) {
                Ok(Some(record)) => record,
                Ok(None) => continue,
                Err(_) => {
                    let pid = marker_identity(&name);
                    found.insert(pid, Task {
                        pid,
                        command: "unmount".into(),
                        seconds: rounded(self.stuck_s + 1.0)?,
                        function: "unreadable marker".into(),
                        target: Some(path.display().to_string()),
                    });
                    continue;
                }
            };
            let live = self.task(&record.pid.to_string()).filter(|task| task.0 != ProcessState::Zombie && task.1 == record.start);
            let Some((state, _, command)) = live else {
                let _ = std::fs::remove_file(&path);
                continue;
            };
            let at = record.at.filter(|at| *at != 0.0).unwrap_or(stamp);
            let seconds = stamp - at;
            if seconds > self.stuck_s {
                let function = self.function(&record.pid.to_string())?
                    .filter(|f| !f.is_empty()).unwrap_or_else(|| format!("state {}", state.code()));
                found.insert(record.pid, Task {
                    pid: record.pid, command, seconds: rounded(seconds)?, function,
                    target: Some(record.target.unwrap_or_else(|| "None".into())),
                });
            }
        }
        Ok(found.into_values().collect())
    }

    /// Inspect what would make an unmount hang now: the unmounts stuck in the
    /// kernel (`target`: one the node started) and a writeback drain in progress
    /// (`seconds`: since it was first seen; `waiting`: the unmounts waiting for it in
    /// `WAIT_FUNCTION`, which end with it). Reads /proc (the kernel stacks as root); never
    /// writes but to remove the markers of unmounts that ended and to note when a drain
    /// began (`drain_since`) and when each task was first seen asleep in an unmount path
    /// (`waits`).
    pub fn look(&self, now: Option<f64>) -> Result<Look> {
        let stamp = now.unwrap_or_else(multiplet_kernel::clock::wall_time);
        let held = { *self.clean.lock().unwrap() };
        let (scanned, draining, since, asleep);
        if held.map(|at| multiplet_kernel::clock::monotonic() - at < self.clean_s).unwrap_or(false) {
            (scanned, draining, since, asleep) = (Vec::new(), Vec::new(), None, BTreeMap::new());
        } else {
            let (mut first, mut workers) = self.scan()?;
            if (!first.is_empty() || !workers.is_empty()) && self.confirm_s != 0.0 {
                std::thread::sleep(std::time::Duration::from_secs_f64(self.confirm_s.max(0.0)));
                let (again, still) = self.scan()?;
                first = first
                    .iter()
                    .filter_map(|was| again.iter().find(|t| t.pid == was.pid && t.start == was.start && t.switches == was.switches))
                    .cloned()
                    .collect();
                workers = workers.iter().filter_map(|was| still.iter().find(|w| w.pid == was.pid)).cloned().collect();
            }
            *self.clean.lock().unwrap() = if first.is_empty() && workers.is_empty() { Some(multiplet_kernel::clock::monotonic()) } else { None };
            since = self.since(stamp, !workers.is_empty());
            let waiters: Vec<_> =
                first.iter().filter(|task| !workers.is_empty() && task.function == WAIT_FUNCTION).map(|task| task.pid).collect();
            asleep = self.asleep(stamp, &first, &waiters);
            (scanned, draining) = (first, workers);
        }
        let mut tasks: Vec<Task> = scanned
            .iter()
            .map(|task| {
                let seconds = rounded(asleep[&task.pid])?;
                Ok(Task { pid: task.pid, command: task.command.clone(), seconds, function: task.function.clone(), target: None })
            })
            .collect::<Result<_>>()?;
        // An unmount the node started that runs past stuck_s, by its marker; one the scan
        // sees asleep in an unmount path by how long it has slept there (from a drain's end).
        for mut task in self.marked(stamp)? {
            if let Some(seen) = tasks.iter_mut().find(|t| t.pid == task.pid) {
                task.seconds = seen.seconds.clone();
                *seen = task;
            } else { tasks.push(task); }
        }
        let (mut found, mut waiting) = (Vec::new(), Vec::new());
        for task in tasks {
            if !draining.is_empty() && task.function == WAIT_FUNCTION {
                waiting.push(task);
            } else if asleep.get(&task.pid).is_none_or(|seconds| *seconds > self.stuck_s) {
                found.push(task); // a marker's age was weighed by marked()
            }
        }

        let drain = if draining.is_empty() { None } else {
            let mut workers = draining.clone();
            workers.sort_by_key(|worker| worker.pid);
            let seconds = rounded(stamp - since.unwrap())?;
            waiting.sort_by_key(|task| task.pid);
            Some(Drain { seconds, workers, waiting })
        };
        found.sort_by_key(|task| task.pid);
        Ok(Look { stuck: found, drain })
    }

    /// Return the unmounts currently stuck in the kernel (see [`Self::look`]).
    pub fn stuck(&self, now: Option<f64>) -> Result<Vec<Task>> {
        Ok(self.look(now)?.stuck)
    }

    /// Unavailable while an unmount is stuck or a writeback drain runs
    /// (`look`): no unmount may start.
    pub fn check(&self) -> Result<()> {
        let found = self.look(None)?;
        let message = if !found.stuck.is_empty() {
            describe(&found.stuck) + " (no other unmount starts: it would hang as well)"
        } else if let Some(drain) = &found.drain {
            describe_drain(drain) + ": the unmount is deferred; try again once it ends"
        } else {
            return Ok(());
        };
        eprintln!("unmounts: {message}");
        Err(Error::Unavailable(message))
    }

    /// The marker of the unmount in process `pid`. Best effort:
    /// without it the scan still sees a hung child by its kernel stack.
    fn mark(&self, pid: i64, target: &str) {
        let Some((_, start, _)) = self.task(&pid.to_string()) else { return };
        if system::private_dir(&self.markers).is_err() {
            return;
        }
        let record = Marker { pid, start, target: Some(target.into()), at: Some(multiplet_kernel::clock::wall_time()) };
        let _ = system::atomic_json(&self.markers.join(format!("{pid}.json")), &record);
    }

    /// The command of an unmount: `command or ["umount", *(["--lazy"] if lazy else []), target]`.
    pub fn argv(target: &Path, options: &Options) -> Vec<std::ffi::OsString> {
        match &options.command {
            Some(command) if !command.is_empty() => command.clone(),
            _ => {
                let mut argv = vec!["umount".into()];
                if options.lazy {
                    argv.push("--lazy".into());
                }
                argv.push(target.into());
                argv
            }
        }
    }

    /// Unmount `target`: `umount` (`lazy`: `umount --lazy`, only for the node's own tmpfs,
    /// never an image), or `options.command` for a custom unmount (such as an archive
    /// snapshot in its own mount namespace). Refuses while an unmount is stuck (`check`);
    /// runs in a child with `options.timeout` and its marker. Returns `ControlError` on
    /// failure (`umount failed (32): ... target is busy`), or `Unavailable` when refused or
    /// past its deadline (leaving the child killed for the next check to detect).
    pub fn unmount(&self, target: &Path, options: &Options) -> Result<String> {
        self.check()?;
        let argv = Unmounts::argv(target, options);
        let target = paths::display_path(target);
        let mut child = spawn(&argv)?;
        let pid = child.pid();
        self.mark(pid, &target);
        let Some((out, err, code)) = child.communicate(options.timeout.value())? else {
            child.kill()?;
            self.left.lock().unwrap().push(child);
            let message = format!(
                "the unmount of {target} did not finish in {} s; it is left (pid {pid}), and no other unmount starts while it runs: if it stays, {ADVICE}",
                options.timeout
            );
            eprintln!("unmounts: {message}");
            return Err(Error::Unavailable(message));
        };
        let _ = std::fs::remove_file(self.markers.join(format!("{pid}.json")));
        if code != 0 {
            return Err(Error::control(format!(
                "{} failed ({}): {} {}",
                crate::exports::text::fsdecode(&argv[0]),
                code,
                paths::tail(&err, 1500),
                paths::tail(&out, 500)
            )));
        }
        Ok(out)
    }
}

/// The entry names of `path`; none when it cannot be listed.
fn names(path: &Path) -> Vec<std::ffi::OsString> {
    std::fs::read_dir(path).and_then(|dir| dir.map(|entry| entry.map(|e| e.file_name())).collect()).unwrap_or_default()
}

/// The pid named by a marker file, or a stable negative id when the name is not a pid.
fn marker_identity(name: &std::ffi::OsStr) -> i64 {
    let text = name.to_string_lossy();
    let stem = text.strip_suffix(".json").unwrap_or(&text);
    if let Ok(pid) = stem.parse::<i64>() {
        if pid > 0 {
            return pid;
        }
    }
    let mut hash = 0xcbf29ce484222325u64;
    for byte in stem.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    -i64::try_from(hash & i64::MAX as u64).unwrap_or(1)
}

/// The age shown for a stuck task, as a JSON integer.
fn rounded(n: f64) -> Result<serde_json::Number> {
    if n.is_nan() { return Err(Error::Invalid("cannot convert float NaN to integer".into())); }
    if n.is_infinite() { return Err(Error::Fault(crate::exports::errors::Fault::Overflow, "cannot convert float infinity to integer".into())); }
    let n = n.round_ties_even();
    Ok(if n == 0.0 { 0.into() } else { format!("{n:.0}").parse().unwrap() })
}

fn unmounting(target: &Option<String>) -> String {
    match target {
        Some(target) if !target.is_empty() => format!(", unmounting {target}"),
        _ => String::new(),
    }
}

/// One line naming each stuck task, with the advice.
pub fn describe(tasks: &[Task]) -> String {
    let named: Vec<String> = tasks
        .iter()
        .map(|t| format!("pid {} ({}) for {} s in {}{}", t.pid, t.command, t.seconds, t.function, unmounting(&t.target)))
        .collect();
    format!("an unmount is stuck in the kernel: {}: {ADVICE}", named.join("; "))
}

/// One line naming a writeback drain's workers, how long it has
/// lasted and the unmounts waiting for it.
pub fn describe_drain(drain: &Drain) -> String {
    let named: Vec<String> = drain.workers.iter().map(|w| format!("pid {} ({}) in {}", w.pid, w.command, w.function)).collect();
    let waiting: Vec<String> = drain.waiting.iter().map(|t| format!("pid {} ({}){}", t.pid, t.command, unmounting(&t.target))).collect();
    let mut line = format!("{DRAIN_REASON} (for {} s: {})", drain.seconds, named.join("; "));
    if !waiting.is_empty() {
        line += &format!("; unmounts waiting for it, which will end when it does: {}", waiting.join("; "));
    }
    line
}

#[cfg(test)]
mod timestamp_tests {
    #[test]
    fn invalid_timestamp_values_and_invalid_json_are_distinct() {
        assert!(super::read_time(&mut serde_json::Deserializer::from_str("broken")).is_err());
        assert_eq!(super::read_time(&mut serde_json::Deserializer::from_str("[]")).unwrap(), None);
        assert_eq!(super::read_stamp(&mut serde_json::Deserializer::from_str(r#""2.5""#)).unwrap(), Some(2.5));
    }
}
