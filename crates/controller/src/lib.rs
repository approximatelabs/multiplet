//! Node fleet controller. The host provides the store, clock, and peers.
//! No process is started on importing this crate.
pub mod controller;
pub mod effects;
pub mod orchestration;
pub mod target;
pub mod manifest;
pub mod node_state;
mod values;
pub use values::request;
mod images;
pub mod storage;
pub mod observe;
pub mod fleet;
pub mod publications;
pub mod projection;
pub mod admission;
pub use images::ImageStoreStatus;
pub mod refusals;
pub use controller::*;
/// The error types shared with memreclaim.
pub mod errkind {
    pub use driver::memreclaim::errors::*;
}
mod error;
mod fileio;
pub mod store;
pub use error::{Error, Result};
pub use serde_json::Value;
