//! L2, the node's append-only effects logs: the single canonical source of
//! physical execution, resource samples, model/tool calls, reservations,
//! lifecycle starts/stops, and Multiplet overhead. One log per fleet
//! (`fleets`), so that erasing a fleet is removing its directory.

pub mod capture;
pub mod fleets;
pub mod fold;
pub mod heartbeat;
pub mod ingest;
pub mod log;
pub mod schema;
