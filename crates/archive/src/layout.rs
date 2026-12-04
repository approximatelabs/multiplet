//! Where a run version keeps what the archive adds to a run folder, the
//! reserved folder ``.multiplet/`` at its root.

pub const RESERVED: &str = ".multiplet";
/// Search, calls and metrics.
pub const INDEX: &str = ".multiplet/index.sqlite";
/// Run, agents, vms, tokenizers, models, totals, unreadable.
pub const RUN: &str = ".multiplet/run.json";
/// Rewritten records' tokens, reduced replies' node sizes.
pub const RESTORE: &str = ".multiplet/restore.json";
/// Owners of the run folder's folders, its empty folders.
pub const OWNERS: &str = ".multiplet/owners.json";
/// The run summary a person or an agent reads first.
pub const SUMMARY: &str = ".multiplet/ARCHIVE.md";
/// One decoded record per model call, per agent.
pub const CALLS: &str = ".multiplet/derived/calls";
/// The fleet map.
pub const MAP: &str = ".multiplet/derived/map";
/// Every tokenizer the agents used.
pub const TOKENIZERS: &str = ".multiplet/tokenizers";

/// Each VM's changed files, ``<VMS>/<vm>/files/`` (older packed runs kept
/// them at ``vms/<vm>/files/``).
pub const VMS: &str = ".multiplet/vms";

/// A VM's changed files in the version.
pub fn vm_files(vm: &str) -> String {
    format!("{VMS}/{vm}/files")
}

/// A VM's disk in the version.
pub fn disk(vm: &str) -> String {
    format!("{RESERVED}/disks/{vm}.sparse.zst")
}

/// Whether a version path is the archive's, not the run folder's.
pub fn reserved(path: &str) -> bool {
    path == RESERVED || path.starts_with(".multiplet/")
}
