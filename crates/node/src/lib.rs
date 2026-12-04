//! The runnable node: the fleet controller (crates/controller) with its
//! environment implemented on the node's real storage, meter and fleet views.

pub mod env;
pub mod serve;
pub mod public;
pub mod builds;
pub mod healthz;
pub mod api;
pub mod fleet_api;
pub mod handlers;
pub mod exposure;
pub mod link;
pub mod init;
pub mod hold;
pub mod config_cmd;
pub mod files;
pub use multiplet_viewer::outbox_read;
pub mod datasets;
pub mod forget;
pub use multiplet_viewer::viewer;
pub mod viewing;
pub mod host_network;
pub mod host_vms;
pub mod host_guest;
pub mod host_harness;
pub mod host_mounts;
pub mod host_observe;
pub mod host_coldstore;
mod host_egress;
pub mod host_service;
pub mod host_sleep;
pub mod host_forget;
