//! The node memory reclaimer: one tier (RECLAIM.md).
//!
//! Each VM keeps its guarantee and may burst to its limit while the node has room.
//! Every pass measures ([measure]), decides ([decide]: which balloons move, which VMs
//! are killed and restarted at their guarantee) and acts ([reclaimer]). [ledger]
//! records what happened per fleet; [wake] is the service loop.

pub mod decide;
pub mod deps;
pub mod firecracker;
pub mod hostops;
pub mod ledger;
pub mod measure;
pub mod notices;
pub mod runtime;
pub mod state;
pub mod errors;
pub mod reclaimer;
pub mod system;
pub mod views;
pub mod wake;

pub use deps::*;
pub use hostops::*;
pub use ledger::*;
pub use measure::*;
pub use notices::*;
pub use errors::{Error, Result};
/// The node's platform configuration (platform.json), as memreclaim reads it.
pub type Config = serde_json::Map<String, serde_json::Value>;
pub use reclaimer::*;
pub use views::*;
pub use wake::*;
