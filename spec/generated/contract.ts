// GENERATED from crates/spec (phases.rs, hosted.rs): do not edit.
// Regenerate: cargo run --quiet --locked -p multiplet-spec --bin export-spec -- typescript > spec/generated/contract.ts
// Copies elsewhere are byte for byte, checked against the product commit they pin.

// The fleet states, phases, stop reasons and resume refusals (crates/spec/src/phases.rs).
export type FleetState = "running" | "stopped";
export interface PhaseRow { name: string; state: FleetState; holds: boolean; serves: boolean; source: "node" | "control" | "both"; description: string }

export const PHASES: readonly PhaseRow[] = [
  { name: "creating", state: "running", holds: false, serves: false, source: "control", description: "The control plane has sent the fleet to a node and has no answer yet." },
  { name: "queued", state: "running", holds: true, serves: false, source: "both", description: "Waiting to start or start again: for room, a maintenance drain or a funding renewal (waiting_for)." },
  { name: "building", state: "running", holds: true, serves: false, source: "node", description: "Its images are being built or fetched." },
  { name: "starting", state: "running", holds: true, serves: true, source: "node", description: "Its VMs and agents are starting." },
  { name: "running", state: "running", holds: true, serves: true, source: "node", description: "Its agents run." },
  { name: "degraded", state: "running", holds: true, serves: true, source: "node", description: "Running with some VMs failed past recovery; the healthy ones keep working." },
  { name: "stopping", state: "stopped", holds: true, serves: false, source: "node", description: "A stop is under way: the VMs stop and the run is saved." },
  { name: "stopped", state: "stopped", holds: false, serves: false, source: "both", description: "Stopped, with a stop reason; resume continues it when it is resumable." },
];

/** The fleet holds, or is getting, its machines on a node. */
export const HOLDING_PHASES: readonly string[] = ["queued", "building", "starting", "running", "degraded", "stopping"];

/** The fleet serves its agents. Only these count as active usage. */
export const BILLABLE_PHASES: readonly string[] = ["starting", "running", "degraded"];

/** The phases of state running. */
export const RUNNING_PHASES: readonly string[] = ["creating", "queued", "building", "starting", "running", "degraded"];

/** The phases of state stopped. */
export const STOPPED_PHASES: readonly string[] = ["stopping", "stopped"];

/** Nothing more happens until someone acts. */
export const SETTLED_PHASES: readonly string[] = ["stopped"];

/** Every stop reason: what stopped the fleet, and what continues it. */
export const STOP_REASONS: readonly { name: string; description: string; continues: string }[] = [
  { name: "requested", description: "Its owner stopped it.", continues: "resume" },
  { name: "operator", description: "An operator stopped it.", continues: "resume" },
  { name: "lifetime", description: "Its lifetime ran out.", continues: "extend, then resume" },
  { name: "credits", description: "The organization ran out of credits.", continues: "add credits, then resume" },
  { name: "build_failed", description: "An image build failed.", continues: "resume, which builds again" },
  { name: "start_failed", description: "Its start failed.", continues: "resume" },
  { name: "placement_failed", description: "No node could take it.", continues: "resume, which queues it again" },
  { name: "recovery_failed", description: "Its runtime or egress proxy could not be recovered.", continues: "resume, which tries one more recovery" },
  { name: "disk_full", description: "The node ran short of disk.", continues: "resume, which waits for room" },
  { name: "runtime_incompatible", description: "It could not be started on the current runtime, neither from its saved agents nor again from its files.", continues: "not by its owner: the operator installs a runtime that can run it" },
];

/** Why a resume is refused (409 not_resumable, details.reason). */
export const NOT_RESUMABLE: Readonly<Record<string, string>> = {
  lifetime_spent: "Its lifetime is spent: extend it first.",
  run_deleted: "Its saved run was deleted.",
  run_archived: "Its run was saved and its files have left this machine: mount the saved run into a new fleet as a dataset.",
  dataset_deleted: "A dataset version it is seeded from was deleted.",
  runtime_incompatible: "Its saved state cannot be continued on the current runtime.",
  nothing_to_resume: "It was cancelled before it ever ran.",
  not_this_authority: "It runs under another authority (a node operator, or the control plane).",
};

/** The state of a phase, or null for a word that is not a phase. */
export function phaseState(phase: unknown): FleetState | null {
  const row = PHASES.find((r) => r.name === phase);
  return row ? row.state : null;
}

// Client contract constants exported for external API clients.
/** The pricing unit: one standard agent VM's CPUs (crates/spec/src/units.rs). */
export const STANDARD_CPU = 1;
/** The pricing unit: one standard agent VM's memory. */
export const STANDARD_MEMORY_MIB = 2048;
/** Default lifetime when a fleet omits one. */
export const DEFAULT_LIFETIME_S = 3600;
/** Maximum agents and VMs per fleet. */
export const MAX_COUNT = 10000;
/** The longest an image build's setup may run (limit max_build_setup_s). */
export const MAX_BUILD_SETUP_S = 14400;
/** Image builds one organization may have in flight (limit max_concurrent_builds). */
export const MAX_CONCURRENT_BUILDS = 4;
