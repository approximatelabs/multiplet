//! The fleet lifecycle words: states, phases, stop reasons and why a resume is refused.
//!
//! A fleet is `running` or `stopped`: that is its `state`, the only lifecycle words a
//! customer acts on. `stop` and `resume` are the only lifecycle verbs. Its `phase` is the
//! progress within the state, one row of `PHASES`. What a phase means is data here, not a
//! list written again where it is needed: the node, the control plane, the command and the
//! consoles read these columns, and external API clients read the same table generated as
//! TypeScript (`typescript()`, in `spec/generated/contract.ts`, which a test holds to this module).
//!
//! Columns: `state` (`running`: on its way to running, running, or waiting to run again;
//! `stopped`: a stop is under way or done); `holds` (the fleet holds, or is getting, its
//! machines on a node); `serves` (the fleet serves its agents; only these phases count as active usage);
//! `source` (who reports it: `node`, `control` for the control plane's word for a fleet no
//! node has yet, or `both`).
//!
//! Every stop records one of `STOP_REASONS`; a stopped fleet's view says whether `resume`
//! can continue it and, if not, one of `NOT_RESUMABLE`. A refused resume is always
//! `409 not_resumable` with `details.reason`. The node stores fewer phases than it reports;
//! `degraded` is how its API reports a running fleet with failed VMs.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Running,
    Stopped,
}

impl State {
    pub const fn as_str(self) -> &'static str {
        match self { Self::Running => "running", Self::Stopped => "stopped" }
    }
}

pub const STATES: [&str; 2] = [State::Running.as_str(), State::Stopped.as_str()];

#[derive(Clone, Copy, Debug)]
pub struct Phase {
    pub name: &'static str,
    pub state: State,
    pub holds: bool,
    pub serves: bool,
    pub source: &'static str,
    pub description: &'static str,
}

#[derive(Clone, Copy, Debug)]
pub struct StopReason {
    pub name: &'static str,
    pub description: &'static str,
    pub continues: &'static str,
}

pub const PHASES: &[Phase] = &[Phase{name:"creating",state:State::Running,holds:false,serves:false,source:"control",description:"The control plane has sent the fleet to a node and has no answer yet."},
Phase{name:"queued",state:State::Running,holds:true,serves:false,source:"both",description:"Waiting to start or start again: for room, a maintenance drain or a funding renewal (waiting_for)."},
Phase{name:"building",state:State::Running,holds:true,serves:false,source:"node",description:"Its images are being built or fetched."},
Phase{name:"starting",state:State::Running,holds:true,serves:true,source:"node",description:"Its VMs and agents are starting."},
Phase{name:"running",state:State::Running,holds:true,serves:true,source:"node",description:"Its agents run."},
Phase{name:"degraded",state:State::Running,holds:true,serves:true,source:"node",description:"Running with some VMs failed past recovery; the healthy ones keep working."},
Phase{name:"stopping",state:State::Stopped,holds:true,serves:false,source:"node",description:"A stop is under way: the VMs stop and the run is saved."},
Phase{name:"stopped",state:State::Stopped,holds:false,serves:false,source:"both",description:"Stopped, with a stop reason; resume continues it when it is resumable."}];

pub const STOP_REASONS: &[StopReason] = &[StopReason{name:"requested",description:"Its owner stopped it.",continues:"resume"},
StopReason{name:"operator",description:"An operator stopped it.",continues:"resume"},
StopReason{name:"lifetime",description:"Its lifetime ran out.",continues:"extend, then resume"},
StopReason{name:"credits",description:"The organization ran out of credits.",continues:"add credits, then resume"},
StopReason{name:"build_failed",description:"An image build failed.",continues:"resume, which builds again"},
StopReason{name:"start_failed",description:"Its start failed.",continues:"resume"},
StopReason{name:"placement_failed",description:"No node could take it.",continues:"resume, which queues it again"},
StopReason{name:"recovery_failed",description:"Its runtime or egress proxy could not be recovered.",continues:"resume, which tries one more recovery"},
StopReason{name:"disk_full",description:"The node ran short of disk.",continues:"resume, which waits for room"},
StopReason{name:"runtime_incompatible",description:"It could not be started on the current runtime, neither from its saved agents nor again from its files.",continues:"not by its owner: the operator installs a runtime that can run it"}];

pub const NOT_RESUMABLE: &[(&str, &str)] = &[
    ("lifetime_spent", "Its lifetime is spent: extend it first."),
    ("run_deleted", "Its saved run was deleted."),
    ("run_archived", "Its run was saved and its files have left this machine: mount the saved run into a new fleet as a dataset."),
    ("dataset_deleted", "A dataset version it is seeded from was deleted."),
    ("runtime_incompatible", "Its saved state cannot be continued on the current runtime."),
    ("nothing_to_resume", "It was cancelled before it ever ran."),
    ("not_this_authority", "It runs under another authority (a node operator, or the control plane)."),
];

/// Nothing more happens until someone acts: what `multiplet watch` stops at, and when a
/// run's live view is final.
pub const SETTLED: &[&str] = &["stopped"];

fn where_phase(test: impl Fn(&Phase) -> bool) -> Vec<&'static str> {
    PHASES.iter().filter(|r| test(r)).map(|r| r.name).collect()
}
pub fn holding() -> Vec<&'static str> { where_phase(|r| r.holds) }
pub fn billable() -> Vec<&'static str> { where_phase(|r| r.serves) }
pub fn running() -> Vec<&'static str> { where_phase(|r| r.state == State::Running) }
pub fn stopped() -> Vec<&'static str> { where_phase(|r| r.state == State::Stopped) }
pub fn node() -> Vec<&'static str> { where_phase(|r| matches!(r.source, "node" | "both")) }

pub fn phase(name: &str) -> Option<&'static Phase> {
    PHASES.iter().find(|r| r.name == name)
}

/// The state of `phase`, or None for a word that is not a phase.
pub fn state(phase_name: &str) -> Option<&'static str> {
    phase(phase_name).map(|r| r.state.as_str())
}

/// The tables as TypeScript: the phase part of `spec/generated/contract.ts` (`hosted::typescript`).
pub fn typescript() -> String {
    let text = |t: &str| format!("\"{}\"", t.replace('\\', "\\\\").replace('"', "\\\""));
    let array = |name: &str, values: Vec<&str>, doc: &str| {
        let items: Vec<_> = values.into_iter().map(text).collect();
        format!("/** {doc} */\nexport const {name}: readonly string[] = [{}];\n", items.join(", "))
    };
    let mut lines: Vec<String> = [
        "export type FleetState = \"running\" | \"stopped\";",
        "export interface PhaseRow { name: string; state: FleetState; holds: boolean; serves: boolean; source: \"node\" | \"control\" | \"both\"; description: string }",
        "",
        "export const PHASES: readonly PhaseRow[] = [",
    ]
    .map(String::from)
    .to_vec();
    for r in PHASES {
        lines.push(format!(
            "  {{ name: \"{}\", state: \"{}\", holds: {}, serves: {}, source: \"{}\", description: {} }},",
            r.name, r.state.as_str(), r.holds, r.serves, r.source, text(r.description)
        ));
    }
    lines.extend(["];".into(), String::new()]);
    lines.push(array("HOLDING_PHASES", holding(), "The fleet holds, or is getting, its machines on a node."));
    lines.push(array("BILLABLE_PHASES", billable(), "The fleet serves its agents. Only these count as active usage."));
    lines.push(array("RUNNING_PHASES", running(), "The phases of state running."));
    lines.push(array("STOPPED_PHASES", stopped(), "The phases of state stopped."));
    lines.push(array("SETTLED_PHASES", SETTLED.to_vec(), "Nothing more happens until someone acts."));
    lines.push("/** Every stop reason: what stopped the fleet, and what continues it. */".into());
    lines.push("export const STOP_REASONS: readonly { name: string; description: string; continues: string }[] = [".into());
    for r in STOP_REASONS {
        lines.push(format!("  {{ name: {}, description: {}, continues: {} }},", text(r.name), text(r.description), text(r.continues)));
    }
    lines.extend(["];".into(), String::new()]);
    lines.push("/** Why a resume is refused (409 not_resumable, details.reason). */".into());
    lines.push("export const NOT_RESUMABLE: Readonly<Record<string, string>> = {".into());
    for (name, message) in NOT_RESUMABLE {
        lines.push(format!("  {name}: {},", text(message)));
    }
    lines.extend(["};".into(), String::new()]);
    lines.push("/** The state of a phase, or null for a word that is not a phase. */\nexport function phaseState(phase: unknown): FleetState | null {\n  const row = PHASES.find((r) => r.name === phase);\n  return row ? row.state : null;\n}".into());
    lines.join("\n") + "\n"
}
