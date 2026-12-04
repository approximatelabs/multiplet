//! The node's orchestration layer: the read models and effects the controller is given
//! (fleet views, the operation journal, image builds, capacity reservations, run folders).

pub use nodecore::intents;
pub mod builds;
pub mod operations;
pub mod projections;
pub mod reservations;
pub mod views;
