//! A fleet's phase as a pure function of its lifecycle record, and the public words it reports.
//!
//! The record has one writer per field (SR-01): the fleet's L1 head (`effective` and the
//! `cleanup-pending` constraint), what the host holds of the fleet (`observed`: nothing,
//! a start's resources, or a live runtime), the fleet's one lifecycle job (`start` or
//! `stop`, at most one), and whether its images are prepared. The node's SQL
//! (`nodecore::phases::sql`) reads the record and calls `phase`, so the function that runs
//! is this one.
//!
//! Proved under Verus (the `proofs` block below), in plain words:
//!
//! 1. **Total, and never a guess.** `phase` gives an error exactly when a field is missing
//!    or unknown. Records the writers can produce always have a phase.
//! 2. **Every move is legal.** Starting from a new fleet, after any sequence of writer
//!    steps (`Event`, each allowed only when its writer would take it), every change of
//!    the phase is a pair in `allowed`.
//! 3. **Stop wins over start.** A stop in L1 (effective stopped) or a pending cleanup is
//!    `stopping` or `stopped` whatever the job says. In the public view, a requested stop
//!    always reads `state: stopped`, and only a requested stop does.
//! 4. **No running again without a resume.** From a fleet stopped in L1, any sequence of
//!    writer steps without a `Resume` keeps the phase `stopping` or `stopped`.
//! 5. **Nothing held is dropped.** A fleet is `stopped` only when the host holds nothing
//!    of it: only a completed stop, or the host's own release, clears `observed`.

#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

/// The six phases (the node's internal phase; the public words are `PublicPhase`).
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Phase {
    Building,
    Queued,
    Starting,
    Running,
    Stopping,
    Stopped,
}

/// The L1 head's `effective` state. `Unknown` is any other value the head might hold.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Effective {
    Running,
    Stopped,
    Unknown,
}

/// The L1 head's `requested` state (the owner's or operator's word), for the public view.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Requested {
    Running,
    Stopped,
}

/// What the host holds of the fleet: nothing, what a start provisioned (it may hold a
/// slot, cgroups, network, until a stop completes), or a live runtime.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Observed {
    Stopped,
    Held,
    Live,
    Unknown,
}

/// The fleet's one lifecycle job.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Job {
    Start,
    Stop,
    Unknown,
}

/// The fleet's L1 head, as the phase reads it.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Head {
    pub effective: Effective,
    pub cleanup_pending: bool,
}

/// The fleet's lifecycle record.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Record {
    pub head: Option<Head>,
    pub observed: Observed,
    pub job: Option<Job>,
    pub prepared: bool,
}

/// Why a record has no phase. Never a phase.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PhaseError {
    NoHead,
    Unknown,
}

/// The two public states (US-11).
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PublicState {
    Running,
    Stopped,
}

/// The public phase words (`multiplet_spec.phases`).
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PublicPhase {
    Building,
    Queued,
    Starting,
    Running,
    Degraded,
    Stopping,
    Stopped,
}

/// The public view of a fleet: its state, its phase, and whether `waiting_for` is shown.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Reported {
    pub state: PublicState,
    pub phase: PublicPhase,
    pub shows_waiting_for: bool,
}


/// The fleet's phase, a function of its record. A record that is missing or unknown is an error.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(r => ensures r == spec_phase(f)))]
pub fn phase(f: Record) -> Result<Phase, PhaseError> {
    let h = match f.head {
        None => return Err(PhaseError::NoHead),
        Some(h) => h,
    };
    if matches!(h.effective, Effective::Unknown) || matches!(f.observed, Observed::Unknown) || matches!(f.job, Some(Job::Unknown)) {
        return Err(PhaseError::Unknown);
    }
    if h.cleanup_pending {
        return Ok(Phase::Stopping);
    }
    if let Effective::Stopped = h.effective {
        return Ok(if let Observed::Stopped = f.observed { Phase::Stopped } else { Phase::Stopping });
    }
    if let Observed::Live = f.observed {
        return Ok(Phase::Running);
    }
    if let Some(Job::Start) = f.job {
        return Ok(Phase::Starting);
    }
    Ok(if f.prepared { Phase::Queued } else { Phase::Building })
}

/// The legal changes of the phase (20 pairs).
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(r => ensures r == spec_allowed(from, to)))]
pub fn allowed(from: Phase, to: Phase) -> bool {
    use Phase::*;
    match from {
        Building => matches!(to, Queued | Starting | Stopped),
        Queued => matches!(to, Starting | Running | Stopping | Stopped),
        Starting => matches!(to, Running | Stopping | Stopped | Queued),
        Running => matches!(to, Starting | Stopping | Queued),
        Stopping => matches!(to, Stopped | Running | Queued),
        Stopped => matches!(to, Building | Starting | Queued),
    }
}

/// The public view of a phase (US-11). A requested stop wins over everything.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(r => ensures r == spec_reported(phase, requested, degraded)))]
pub fn reported(phase: Phase, requested: Requested, degraded: bool) -> Reported {
    if let Requested::Stopped = requested {
        let phase = if let Phase::Stopped = phase { PublicPhase::Stopped } else { PublicPhase::Stopping };
        return Reported { state: PublicState::Stopped, phase, shows_waiting_for: false };
    }
    let phase = match phase {
        Phase::Stopping | Phase::Stopped | Phase::Queued => {
            return Reported { state: PublicState::Running, phase: PublicPhase::Queued, shows_waiting_for: true };
        }
        Phase::Running => if degraded { PublicPhase::Degraded } else { PublicPhase::Running },
        Phase::Building => PublicPhase::Building,
        Phase::Starting => PublicPhase::Starting,
    };
    Reported { state: PublicState::Running, phase, shows_waiting_for: false }
}

// Wire words. Plain mappings, outside the proofs; nodecore's tests pin them.
#[cfg_attr(verus_keep_ghost, verifier::external)]
impl Phase {
    pub const ALL: [Phase; 6] =
        [Phase::Building, Phase::Queued, Phase::Starting, Phase::Running, Phase::Stopping, Phase::Stopped];

    pub fn as_str(self) -> &'static str {
        match self {
            Phase::Building => "building",
            Phase::Queued => "queued",
            Phase::Starting => "starting",
            Phase::Running => "running",
            Phase::Stopping => "stopping",
            Phase::Stopped => "stopped",
        }
    }

    pub fn parse(word: &str) -> Option<Phase> {
        Phase::ALL.into_iter().find(|p| p.as_str() == word)
    }
}

#[cfg_attr(verus_keep_ghost, verifier::external)]
impl PublicState {
    pub fn as_str(self) -> &'static str {
        match self {
            PublicState::Running => "running",
            PublicState::Stopped => "stopped",
        }
    }
}

#[cfg_attr(verus_keep_ghost, verifier::external)]
impl PublicPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            PublicPhase::Building => "building",
            PublicPhase::Queued => "queued",
            PublicPhase::Starting => "starting",
            PublicPhase::Running => "running",
            PublicPhase::Degraded => "degraded",
            PublicPhase::Stopping => "stopping",
            PublicPhase::Stopped => "stopped",
        }
    }
}


#[cfg(verus_keep_ghost)]
verus! {

// ------------------------------------------------------------------ specification

pub open spec fn known(f: Record) -> bool {
    &&& f.head matches Some(h) && h.effective != Effective::Unknown
    &&& f.observed != Observed::Unknown
    &&& f.job != Some(Job::Unknown)
}

pub open spec fn spec_phase(f: Record) -> Result<Phase, PhaseError> {
    match f.head {
        None => Err(PhaseError::NoHead),
        Some(h) => if !known(f) {
            Err(PhaseError::Unknown)
        } else if h.cleanup_pending {
            Ok(Phase::Stopping)
        } else if h.effective == Effective::Stopped {
            Ok(if f.observed == Observed::Stopped { Phase::Stopped } else { Phase::Stopping })
        } else if f.observed == Observed::Live {
            Ok(Phase::Running)
        } else if f.job == Some(Job::Start) {
            Ok(Phase::Starting)
        } else {
            Ok(if f.prepared { Phase::Queued } else { Phase::Building })
        },
    }
}


/// `allowed`, 20 pairs.
pub open spec fn spec_allowed(from: Phase, to: Phase) -> bool {
    match from {
        Phase::Building => to == Phase::Queued || to == Phase::Starting || to == Phase::Stopped,
        Phase::Queued => to == Phase::Starting || to == Phase::Running || to == Phase::Stopping || to == Phase::Stopped,
        Phase::Starting => to == Phase::Running || to == Phase::Stopping || to == Phase::Stopped || to == Phase::Queued,
        Phase::Running => to == Phase::Starting || to == Phase::Stopping || to == Phase::Queued,
        Phase::Stopping => to == Phase::Stopped || to == Phase::Running || to == Phase::Queued,
        Phase::Stopped => to == Phase::Building || to == Phase::Starting || to == Phase::Queued,
    }
}

pub open spec fn spec_reported(phase: Phase, requested: Requested, degraded: bool) -> Reported {
    if requested == Requested::Stopped {
        Reported {
            state: PublicState::Stopped,
            phase: if phase == Phase::Stopped { PublicPhase::Stopped } else { PublicPhase::Stopping },
            shows_waiting_for: false,
        }
    } else {
        match phase {
            Phase::Stopping | Phase::Stopped | Phase::Queued =>
                Reported { state: PublicState::Running, phase: PublicPhase::Queued, shows_waiting_for: true },
            Phase::Running => Reported {
                state: PublicState::Running,
                phase: if degraded { PublicPhase::Degraded } else { PublicPhase::Running },
                shows_waiting_for: false,
            },
            Phase::Building => Reported { state: PublicState::Running, phase: PublicPhase::Building, shows_waiting_for: false },
            Phase::Starting => Reported { state: PublicState::Running, phase: PublicPhase::Starting, shows_waiting_for: false },
        }
    }
}

// ------------------------------------------------------------------ the writers

/// One step of one writer, with the condition under which it takes it.
pub enum Event {
    /// The image store prepared the fleet's images.
    ImagesPrepared,
    /// The image store evicted the images of a stopped fleet.
    ImagesEvicted,
    /// Admission queues the start job of a queued fleet: the host may hold what it provisions.
    Admit,
    /// The start job is done: the runtime is up.
    StartDone,
    /// The start job ended without a runtime: failed or returned to the queue; `released`
    /// when the host released what it held (a refusal, no room, a retired runtime).
    StartEnded { released: bool },
    /// The controller queues the stop job of a fleet stopped in L1 whose host holds something.
    StopQueued,
    /// The stop job is done: the host holds nothing.
    StopDone,
    /// The controller holds a stopping fleet with `cleanup-pending`.
    CleanupBegin,
    /// The stop is done: `cleanup-pending` is cleared.
    CleanupEnd,
    /// An L1 stop (requested, a passing hold or the controller's own): a new epoch, so the
    /// start job of the old one is no longer the fleet's job.
    Stop,
    /// An L1 run intent: a new epoch.
    Resume,
}

pub open spec fn head_of(f: Record) -> Head { f.head->Some_0 }
pub open spec fn stopped_in_l1(f: Record) -> bool { head_of(f).effective == Effective::Stopped }
pub open spec fn is_phase(f: Record, p: Phase) -> bool { spec_phase(f) == Ok::<Phase, PhaseError>(p) }

/// Whether the writer of `e` takes that step in state `f`.
pub open spec fn enabled(f: Record, e: Event) -> bool {
    match e {
        Event::ImagesPrepared => !f.prepared,
        Event::ImagesEvicted => f.prepared && is_phase(f, Phase::Stopped),
        Event::Admit => !stopped_in_l1(f) && f.prepared && is_phase(f, Phase::Queued),
        Event::StartDone | Event::StartEnded { .. } => f.job == Some(Job::Start),
        Event::StopQueued => stopped_in_l1(f) && f.observed != Observed::Stopped,
        Event::StopDone => f.job == Some(Job::Stop),
        Event::CleanupBegin => stopped_in_l1(f) && is_phase(f, Phase::Stopping),
        Event::CleanupEnd => head_of(f).cleanup_pending && f.observed == Observed::Stopped,
        Event::Stop | Event::Resume => true,
    }
}

/// A new epoch: a start job of the old one is no longer the fleet's job.
pub open spec fn new_epoch(job: Option<Job>) -> Option<Job> {
    if job == Some(Job::Start) { None } else { job }
}

pub open spec fn with_effective(f: Record, effective: Effective) -> Record {
    Record { head: Some(Head { effective, ..head_of(f) }), job: new_epoch(f.job), ..f }
}

/// The record after the writer of `e` records its step.
pub open spec fn apply(f: Record, e: Event) -> Record {
    match e {
        Event::ImagesPrepared => Record { prepared: true, ..f },
        Event::ImagesEvicted => Record { prepared: false, ..f },
        Event::Admit => Record { job: Some(Job::Start), observed: Observed::Held, ..f },
        Event::StartDone => Record { job: None, observed: Observed::Live, ..f },
        Event::StartEnded { released } =>
            Record { job: None, observed: if released { Observed::Stopped } else { f.observed }, ..f },
        Event::StopQueued => Record { job: Some(Job::Stop), ..f },
        Event::StopDone => Record { job: None, observed: Observed::Stopped, ..f },
        Event::CleanupBegin => Record { head: Some(Head { cleanup_pending: true, ..head_of(f) }), ..f },
        Event::CleanupEnd => Record { head: Some(Head { cleanup_pending: false, ..head_of(f) }), ..f },
        Event::Stop => with_effective(f, Effective::Stopped),
        Event::Resume => with_effective(f, Effective::Running),
    }
}

/// A new fleet: effective running, nothing held, no job, images not yet prepared.
pub open spec fn init() -> Record {
    Record {
        head: Some(Head { effective: Effective::Running, cleanup_pending: false }),
        observed: Observed::Stopped,
        job: None,
        prepared: false,
    }
}

pub open spec fn run(f: Record, evs: Seq<Event>) -> Record
    decreases evs.len()
{
    if evs.len() == 0 { f } else { run(apply(f, evs[0]), evs.drop_first()) }
}

pub open spec fn valid(f: Record, evs: Seq<Event>) -> bool
    decreases evs.len()
{
    evs.len() == 0 || (enabled(f, evs[0]) && valid(apply(f, evs[0]), evs.drop_first()))
}

pub open spec fn legal_step(f: Record, g: Record) -> bool {
    spec_phase(f) is Ok && spec_phase(g) is Ok
        && (spec_phase(f) != spec_phase(g) ==> spec_allowed(spec_phase(f)->Ok_0, spec_phase(g)->Ok_0))
}

pub open spec fn legal_run(f: Record, evs: Seq<Event>) -> bool
    decreases evs.len()
{
    evs.len() == 0 || (legal_step(f, apply(f, evs[0])) && legal_run(apply(f, evs[0]), evs.drop_first()))
}

/// The inductive invariant of the writers' records.
pub open spec fn inv(f: Record) -> bool {
    &&& known(f)
    &&& f.job == Some(Job::Start) ==> !stopped_in_l1(f) && !head_of(f).cleanup_pending && f.observed == Observed::Held
    &&& f.job == Some(Job::Stop) ==> f.observed != Observed::Stopped
    &&& !f.prepared ==> f.observed == Observed::Stopped && !head_of(f).cleanup_pending
}

// ------------------------------------------------------------------ 1. total, never a guess

pub proof fn phase_errs_exactly_on_unknown_records(f: Record)
    ensures spec_phase(f) is Err <==> !known(f),
{
}

pub proof fn writers_records_always_have_a_phase(evs: Seq<Event>)
    requires valid(init(), evs),
    ensures spec_phase(run(init(), evs)) is Ok,
{
    reachable_runs(init(), evs);
}

// ------------------------------------------------------------------ 2. every move is legal

pub proof fn every_step_is_legal(f: Record, e: Event)
    requires inv(f), enabled(f, e),
    ensures inv(apply(f, e)), legal_step(f, apply(f, e)),
{
}

pub proof fn reachable_runs(f: Record, evs: Seq<Event>)
    requires inv(f), valid(f, evs),
    ensures inv(run(f, evs)), legal_run(f, evs),
    decreases evs.len(),
{
    if evs.len() > 0 {
        every_step_is_legal(f, evs[0]);
        reachable_runs(apply(f, evs[0]), evs.drop_first());
    }
}

pub proof fn every_move_from_a_new_fleet_is_legal(evs: Seq<Event>)
    requires valid(init(), evs),
    ensures inv(run(init(), evs)), legal_run(init(), evs),
{
    reachable_runs(init(), evs);
}

// ------------------------------------------------------------------ 3. stop wins over start

pub open spec fn stop_phase(f: Record) -> bool { is_phase(f, Phase::Stopping) || is_phase(f, Phase::Stopped) }

pub proof fn stop_wins(f: Record)
    requires known(f), stopped_in_l1(f) || head_of(f).cleanup_pending,
    ensures stop_phase(f),
{
}

pub proof fn stop_wins_in_public_state(phase: Phase, requested: Requested, degraded: bool)
    ensures
        (spec_reported(phase, requested, degraded).state == PublicState::Stopped) <==> (requested == Requested::Stopped),
        spec_reported(phase, requested, degraded).phase == PublicPhase::Stopped
            ==> requested == Requested::Stopped && phase == Phase::Stopped,
{
}

// ------------------------------------------------------------------ 4. no running again without a resume

pub open spec fn no_resume(evs: Seq<Event>) -> bool {
    forall|i: int| 0 <= i < evs.len() ==> !(evs[i] is Resume)
}

pub proof fn stopped_stays_stopped_without_resume(f: Record, evs: Seq<Event>)
    requires inv(f), stopped_in_l1(f), valid(f, evs), no_resume(evs),
    ensures stopped_in_l1(run(f, evs)), stop_phase(run(f, evs)),
    decreases evs.len(),
{
    if evs.len() > 0 {
        every_step_is_legal(f, evs[0]);
        let rest = evs.drop_first();
        assert forall|i: int| 0 <= i < rest.len() implies !(rest[i] is Resume) by { assert(rest[i] == evs[i + 1]); }
        stopped_stays_stopped_without_resume(apply(f, evs[0]), rest);
    }
}

// ------------------------------------------------------------------ 5. nothing held is dropped

/// A fleet is stopped only when the host holds nothing of it.
pub proof fn stopped_only_when_nothing_is_held(f: Record)
    requires is_phase(f, Phase::Stopped),
    ensures f.observed == Observed::Stopped,
{
}

} // verus!
