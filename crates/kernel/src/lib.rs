//! What every Multiplet crate shares instead of keeping its own copy: one error type
//! (`error`), one clock (`clock`), the file primitives and the durable atomic writer
//! (`fs`), canonical JSON (`json`), lenient readers for persisted state (`lenient`), process
//! identity and owned signals (`process`), the node's metrics (`metrics`), and where an
//! Affordance run keeps its instances' files (`run_layout`).

pub mod affordance_control;
pub mod clock;
pub mod error;
pub mod exposure;
#[cfg(feature = "fetch")]
pub mod fetch;
pub mod filetree;
pub mod fleet_fence;
pub mod fleet_record;
pub mod fs;
#[cfg(feature = "http")]
pub mod http;
pub mod json;
pub mod lenient;
pub mod metrics;
pub mod paths;
pub mod permission;
pub mod process;
pub mod run_layout;
pub mod target;
pub mod visibility;

pub use error::{Error, Kind, Result};
pub use visibility::{OperatorApiText, OperatorRouteCap, OperatorText, PublicText, ScrubWitness};
