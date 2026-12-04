//! Jailed Firecracker microVM lifecycle: slots, disks, cgroups, the jail, and boot.
//!
//! Records are typed. `serde_json::Value` remains only for a permission document,
//! a Firecracker response body, and the extra keys a peer still reads.

pub mod cgroups;
pub mod config;
pub mod disks;
pub mod errors;
pub mod guest;
pub mod jail;
pub mod lifecycle;
pub mod model;
pub mod peers;
pub mod record;
pub mod records;
pub mod slots;
pub mod snapshot;
pub mod system;

pub mod vms {
    pub use crate::vms::cgroups::*;
    pub use crate::vms::config::*;
    pub use crate::vms::disks::*;
    pub use crate::vms::guest::*;
    pub use crate::vms::lifecycle::*;
    pub use crate::vms::peers::{burst_of, memory_limit_of, memory_shape_error, min_guarantee_mib, vcpu_of, vm_handle};
}

pub use errors::{boot_memory, firecracker, firecracker_status, io, is_timeout, os, recovery_class, stop_preempted, timed_out, unavailable, with_class, Error, Kind, Result};
pub use guest::{Client, SshResult, Stdin};
pub use peers::{Admission, Peers};
pub use model::{Address, FirecrackerConfig, PidIdentity, Platform, VmSpec, Volume};
