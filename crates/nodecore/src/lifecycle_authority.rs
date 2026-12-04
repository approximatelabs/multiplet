//! Who may create and run fleets on this node: its lifecycle authority (api/SPEC.md
//! "Lifecycle authority").
//!
//! A node has exactly one authority for fleet lifecycle:
//!
//! - ``local``: the standalone node. The operator's CLI (``multiplet node
//!   --state``) and its loopback admin API (``--url``, ``/v1/commands``) create and run fleets.
//! - ``control-plane``: the managed node. Only the control plane it is linked to creates and
//!   runs fleets (over the node API, through its link), so every fleet belongs to an org and
//!   is funded, metered and audited there. Local callers keep read and ops commands only.
//!
//! The setting is the node's link state, ``<state>/link.json`` (written by ``multiplet node
//! join``, removed by ``multiplet node unlink``): no file, ``local``; a file, its
//! ``lifecycle_authority``, which can only be ``control-plane`` (a link file from before the
//! field is ``control-plane``). Nothing else decides it.
//!
//! Every command is classified once, in ``VERBS``; ``decide`` is the single decision, made for
//! the caller the transport names: the CLI and the admin API are ``local``
//! (``Controller.command(..., caller=LOCAL)``); the node API over the link is ``control-plane``
//! (``dialin.dialer``: a write is admitted before ``nodeapi.handle``). The node's own calls (its
//! reconciler, the node API's handlers after admission, tests that call ``nodeapi.handle``
//! in process) name no caller and are not checked.
//!
//! The decision and what it admits are one atomic step: a stop
//! or lifecycle command is judged and runs to its record holding the node's authority lock
//! shared (``admitted``), and ``join`` and ``unlink`` judge the node's fleets and write or move
//! the link file holding it exclusively (``changing``). A move therefore waits for every admitted
//! command to record (a local create admitted before a join is a local fleet the join then sees,
//! and refuses), and no command is judged against a mode that changes before it records. Reads
//! and ops verbs do not take it.
//!
//! One exception, ``STOP``: on a managed node a local caller may still stop a fleet the
//! control plane did not create (one submitted locally before this rule, or while the node was
//! local). Stopping it can only reduce unmetered work; resuming or extending it cannot. A
//! refused ``resume`` is also a NotResumable with reason ``not_this_authority``: a stopped
//! fleet of the other authority is never continued by this caller.

pub const LOCAL: &str = "local";

pub const CONTROL_PLANE: &str = "control-plane";

pub const LINK_FILE: &str = kernel::paths::LINK;

pub const LOCK_FILE: &str = "lifecycle-authority.lock";


/// What a command does, for the lifecycle authority.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Class {
    /// Reads: any caller, any mode.
    Read,
    /// Node operations (admission, maintenance, settings, safety): any caller.
    Ops,
    /// Stop: the authority; locally also a fleet the control plane did not create.
    Stop,
    /// Creates, runs or changes a fleet for its user: the authority only.
    Lifecycle,
}
use Class::{Lifecycle as LIFECYCLE, Ops as OPS, Read as READ, Stop as STOP};

pub const VERBS: &[(&str, Class)] = &[
    ("list", READ),
    ("get", READ),
    ("capabilities", READ),
    ("capacity", READ),
    ("incidents", READ),
    ("losses", READ),
    ("queue", READ),
    ("events", READ),
    ("operations", READ),
    ("summary", READ),
    ("builds", READ),
    ("build-get", READ),
    ("build-resolve", READ),
    ("tags", READ),
    ("overview", READ),
    ("health", READ),
    ("inspect", READ),
    ("hold", OPS),
    ("maintenance", OPS),
    ("maintenance-clear", OPS),
    ("authority-reconcile", OPS),
    ("tick", OPS),
    ("project", OPS),
    ("capacity-set", OPS),
    ("inference-sample", OPS),
    ("inference-policy", OPS),
    ("stop", STOP),
    ("submit", LIFECYCLE),
    ("apply", LIFECYCLE),
    ("fund", LIFECYCLE),
    ("placement", LIFECYCLE),
    ("message", LIFECYCLE),
    ("resume", LIFECYCLE),
    ("extend", LIFECYCLE),
    ("restart-harness", LIFECYCLE),
    ("retry", LIFECYCLE),
    ("prepare", LIFECYCLE),
    ("priority", LIFECYCLE),
    ("run-next", LIFECYCLE),
    ("build-submit", LIFECYCLE),
];

pub const CLI_ONLY: &[(&str, Class)] = &[
    ("validate", READ),
    ("search", READ),
    ("verify-deleted", READ),
    ("upload", OPS),
    ("serve", OPS),
    ("init", OPS),
    ("join", OPS),
    ("unlink", OPS),
    ("run", OPS),
];

use crate::storage::Store;
use kernel::{Error, Kind, Result};
use serde::{Deserialize, Serialize};
use std::{
    fs::OpenOptions,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

/// The node's link state, ``<state>/link.json`` (written by ``join``, moved aside by ``unlink``).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Link {
    #[serde(default)]
    pub control_url: String,
    #[serde(default)]
    pub node_id: String,
    #[serde(default)]
    pub key_file: PathBuf,
    /// Absent in link files from before the field: ``control-plane``.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle_authority: Option<String>,
}

pub fn link_path(root: &Path) -> PathBuf {
    kernel::fs::normalize(root.join(LINK_FILE))
}

/// The link file, or None for a standalone node.
pub fn link(root: &Path) -> Result<Option<Link>> {
    kernel::fs::read(&link_path(root))
}

/// The node's lifecycle authority: ``local`` without a link file, else ``control-plane``.
pub fn mode(root: &Path) -> Result<&'static str> {
    let Some(link) = link(root)? else { return Ok(LOCAL) };
    match link.lifecycle_authority.as_deref() {
        None | Some(CONTROL_PLANE) => Ok(CONTROL_PLANE),
        Some(other) => Err(Error::control(format!(
            "{}: lifecycle_authority must be 'control-plane' on a linked node (a linked node's fleets belong to its control plane); found '{other}'",
            link_path(root).display()
        ))),
    }
}

pub fn classify(verb: &str) -> Option<Class> {
    VERBS.iter().chain(CLI_ONLY).find(|(k, _)| *k == verb).map(|(_, class)| *class)
}


/// The fleets that are not stopped, oldest first.
pub(crate) fn not_stopped(store: &Store) -> Result<Vec<String>> {
    Ok(store.connect(|db| Ok(::store::fleets::select(db, ::store::fleets::Which::NotStopped)?.into_iter().map(|fleet| fleet.name).collect()))?)
}

/// The fleets the control plane created (a create request recorded for them).
pub fn owned_names(store: &Store) -> Result<Vec<String>> {
    Ok(store.connect(|db| Ok(::store::requests::created_fleets(db)?))?)
}

pub fn owned(store: &Store, name: &str) -> Result<bool> {
    Ok(store.connect(|db| Ok(::store::requests::creates(db, name)?))?)
}

/// The fleets not stopped that the control plane did not create, oldest first.
pub fn unowned_open(store: &Store) -> Result<Vec<String>> {
    let owners = owned_names(store)?;
    let open = not_stopped(store)?;
    Ok(open.into_iter().filter(|n| !owners.contains(n)).collect())
}

/// The node's authority lock, held shared (``LOCK_SH``) or exclusively; with `wait_s`, given
/// up after that long (a move waiting for admitted commands).
pub fn held(clock: &dyn kernel::clock::Clock, root: &Path, operation: i32, wait_s: Option<f64>, verb: &str) -> Result<kernel::fs::Locked> {
    let path = root.join(LOCK_FILE);
    let file = OpenOptions::new().read(true).open(&path);
    let file = match file {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => OpenOptions::new().append(true).create(true).mode(0o644).open(&path),
        other => other,
    }
    .map_err(|e| Error::os(&e, Some(&path)))?;
    let Some(wait_s) = wait_s else {
        kernel::fs::flock_within(&file, &path, operation, multiplet_config::lock_wait())?;
        return Ok(kernel::fs::Locked::held(file));
    };
    let deadline = clock.monotonic() + wait_s;
    loop {
        match kernel::fs::flock(&file, operation | libc::LOCK_NB) {
            Ok(()) => return Ok(kernel::fs::Locked::held(file)),
            Err(e) if e.is_blocking() && clock.monotonic() <= deadline => clock.sleep(0.05),
            Err(e) if e.is_blocking() => {
                return Err(Error::control(format!(
                    "{verb} refused: fleet commands admitted under the current lifecycle authority were still running after {wait_s} s; try again"
                )))
            }
            Err(e) => return Err(e),
        }
    }
}

/// Decide, then hold the authority shared for a stop or lifecycle command until it has
/// recorded (drop the file). Reads and ops hold nothing.
pub fn admitted(root: &Path, caller: &str, verb: &str, name: Option<&str>, class: Option<Class>, store: Option<&Store>) -> Result<Option<kernel::fs::Locked>> {
    let class = class.or_else(|| classify(verb));
    let held = match class {
        Some(STOP | LIFECYCLE) => Some(held(&kernel::clock::SystemClock, root, libc::LOCK_SH, None, verb)?),
        _ => None,
    };
    decide(root, caller, verb, name, class, store)?;
    Ok(held)
}

/// The authority held exclusively while ``join`` or ``unlink`` moves it.
pub fn changing(root: &Path, verb: &str) -> Result<kernel::fs::Locked> {
    held(&kernel::clock::SystemClock, root, libc::LOCK_EX, Some(multiplet_config::get().controller.lifecycle_move_wait_s), verb)
}

/// Whether `error` is this module's refusal (403 ``not_authority`` at the API).
pub fn is_refusal(error: &Error) -> bool {
    error.kind == Kind::NotAuthority || (error.kind == Kind::NotResumable && error.cause.as_deref() == Some("not_this_authority"))
}

/// The single decision: may `caller` run `verb` (on fleet `name`)?
pub fn decide(root: &Path, caller: &str, verb: &str, name: Option<&str>, class: Option<Class>, store: Option<&Store>) -> Result<()> {
    let Some(class) = class.or_else(|| classify(verb)) else {
        return Err(Error::new(Kind::NotAuthority, format!("{verb} is not classified for lifecycle authority; refused")));
    };
    if matches!(class, READ | OPS) {
        return Ok(());
    }
    let current = mode(root).map_err(|e| match e.kind {
        Kind::Control | Kind::Io | Kind::Invalid => Error::new(Kind::NotAuthority, format!("{verb} refused: {e}")),
        _ => e,
    })?;
    if caller == current {
        return Ok(());
    }
    if let (STOP, LOCAL, Some(name), Some(store)) = (class, caller, name, store) {
        if !owned(store, name)? {
            return Ok(());
        }
    }
    let message = refusal(root, caller, verb, current)?;
    Err(if verb == "resume" {
        Error::not_resumable(message, "not_this_authority")
    } else {
        Error::new(Kind::NotAuthority, message)
    })
}

pub fn refusal(root: &Path, caller: &str, verb: &str, current: &str) -> Result<String> {
    if current == CONTROL_PLANE && caller == LOCAL {
        let control_url = link(root)?.map(|l| l.control_url).filter(|u| !u.is_empty());
        let url = control_url.as_deref().unwrap_or("its control plane");
        let login_url = control_url.as_deref().unwrap_or("<control-plane-url>");
        return Ok(format!(concat!("{} refused: this node is managed. Its fleet lifecycle authority is the control plane",
        " ({}; {}), so fleets are created and run only through the API, in an org:",
        " `multiplet login {}` with an org's token, then `multiplet run FILE`",
        " (or POST /v1/fleets). Locally this node takes read and ops commands only (overview, get,",
        " events, operations, hold, maintenance, ...); `stop` also stops a fleet the control",
        " plane did not create. See node/api/SPEC.md \"Lifecycle authority\"."), verb, url, link_path(root).display(), login_url));
    }
    let location = if current == LOCAL { format!("no {LINK_FILE}") } else { link_path(root).display().to_string() };
    Ok(format!("{verb} refused: this node's fleet lifecycle authority is {current} ({location}); a {caller} caller may only read it"))
}

/// The authority as ``overview`` and the health report carry it: ``{mode, control_url?, unowned_fleets?}``.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Status {
    pub mode: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub control_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unowned_fleets: Option<Vec<String>>,
}

pub fn status(store: &Store) -> Result<Status> {
    let current = match mode(&store.root) {
        Err(e) if matches!(e.kind, Kind::Control | Kind::Io | Kind::Invalid) => {
            return Ok(Status { mode: "invalid", error: Some(e.to_string()), control_url: None, unowned_fleets: None })
        }
        r => r?,
    };
    if current != CONTROL_PLANE {
        return Ok(Status { mode: current, error: None, control_url: None, unowned_fleets: None });
    }
    Ok(Status {
        mode: current,
        error: None,
        control_url: link(&store.root)?.map(|l| l.control_url).filter(|u| !u.is_empty()),
        unowned_fleets: Some(unowned_open(store)?),
    })
}
