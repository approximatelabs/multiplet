//! Standalone image-build queue state machine.
//!
//! Image build is a FIRST-CLASS lifecycle decoupled from fleet launch. A ``(base,
//! setup, config)`` triple -- or a direct content tag -- resolves to exactly one
//! content-addressed tag (imagestore.image_tag), and that tag is built AT MOST ONCE
//! regardless of how many fleets or ``build-submit`` calls ask for it (pay the build
//! cost once, launch many fleets from one image).
//!
//! This module is the typed vocabulary of that lifecycle, mirroring :mod:`phases` for
//! fleets: a :class:`BuildPhase` enum, a :class:`BuildEvent` enum, and a pure
//! transition table. The controller owns the SQL (the ``builds`` table, keyed by
//! content tag so concurrent demand for a tag shares one row) and the driver call;
//! only the state machine lives here, so the legal build transitions are discoverable
//! in a single place, as an explicit, typed state machine.

use kernel::{Error, Result};
use serde::{Deserialize, Serialize};

/// What the host's build operations (driver `Host.build`, `prepare`, `trim_build`,
/// `cleanup_build`) record of a build workspace: the `build` section of its fleet record.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct Build {
    /// The operation building here. A build under a new one retires this one's setup VMs first.
    pub operation_id: Option<String>,
    /// The operation whose staged inputs were trimmed, and how it ended: run again, it answers so.
    pub trimmed: Option<Trimmed>,
    /// The operation whose setup VMs the host retired (and verified gone).
    pub retired: Option<String>,
}
impl kernel::fleet_record::Section for Build {
    const KEY: &'static str = "build";
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Trimmed {
    pub operation_id: String,
    pub built: bool,
    /// The failure the attempt ended with, as its error's own JSON text (passed back unread).
    pub error: Option<String>,
}

/// Every value stored in `builds.phase` (the queue is the store's; so is its phase).
pub use store::builds::BuildPhase;

/// The durable facts the build-queue reconciler observes about a build.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuildEvent {
    /// The driver accepted the build op; it is still running.
    Dispatched,
    /// The tag was published to the store.
    Completed,
    /// The driver build op failed.
    Failed,
    /// A failed or evicted build was queued again.
    Resubmitted,
    /// The image store evicted the built image.
    Evicted,
}

pub const TRANSITIONS: &[(BuildPhase, BuildEvent, BuildPhase)] = &[
    (BuildPhase::Queued, BuildEvent::Dispatched, BuildPhase::Building),
    // A host that answers a build at once takes a queued build to built without a
    // visible building step; a build VM passes through building.
    (BuildPhase::Queued, BuildEvent::Completed, BuildPhase::Built),
    (BuildPhase::Building, BuildEvent::Completed, BuildPhase::Built),
    (BuildPhase::Queued, BuildEvent::Failed, BuildPhase::Failed),
    (BuildPhase::Building, BuildEvent::Failed, BuildPhase::Failed),
    (BuildPhase::Failed, BuildEvent::Resubmitted, BuildPhase::Queued),
    (BuildPhase::Built, BuildEvent::Evicted, BuildPhase::Evicted),
    (BuildPhase::Evicted, BuildEvent::Resubmitted, BuildPhase::Queued),
];

pub fn transition(phase: BuildPhase, event: BuildEvent) -> Result<BuildPhase> {
    TRANSITIONS.iter().find(|(p, e, _)| *p == phase && *e == event).map(|(_, _, to)| *to)
        .ok_or_else(|| Error::conflict(format!("no legal build transition from '{}' on '{event:?}'", phase.as_str())))
}

/// The placement packer reports that current reservations leave too little
/// room. This is also the reason stored on existing failed build rows.
pub fn waiting_for_placement(error: Option<&str>) -> bool {
    error.is_some_and(|reason| {
        let reason = reason.strip_prefix("capacity: ").unwrap_or(reason);
        reason == "placement does not fit" || reason.starts_with("placement does not fit:")
    })
}

/// When a failed build is tried again: soon while placement waits for room; after a
/// doubling backoff while a transient failure has attempts left; else never (None).
pub fn redrive_at(
    failures: &crate::failures::Failures,
    error: Option<&str>,
    attempts: i64,
    failed_at: f64,
) -> Option<f64> {
    if waiting_for_placement(error) {
        return Some(failed_at + multiplet_config::get().images.build_redrive_backoff_s as f64);
    }
    let described = failures.describe(error.filter(|e| !e.is_empty())?);
    let limit = if described.class == crate::failures::Class::Capacity {
        multiplet_config::get().images.build_redrive_attempts as i64
    } else {
        multiplet_config::get().images.build_infra_redrive_attempts as i64
    };
    (described.transient && attempts < limit)
        .then(|| failed_at + multiplet_config::get().images.build_redrive_backoff_s as f64 * 2f64.powf(attempts as f64))
}
