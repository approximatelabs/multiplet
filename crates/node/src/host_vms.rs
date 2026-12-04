//! Bind driver lifecycle requests to the jailed Firecracker implementation.

use driver::errors::Result;
use driver::seam::{BusyFn, Vms};
use driver::memreclaim::runtime::peers::Node;
use serde_json::Value;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use resources::vms::lifecycle::StartOptions;
use resources::vms::{cgroups, disks, guest, lifecycle};

pub struct HostVms<H = Node>(pub H);

impl Default for HostVms {
    fn default() -> Self {
        Self(Node)
    }
}


fn parse<T: serde::de::DeserializeOwned>(value: &Value) -> Result<T> {
    serde_json::from_value(value.clone()).map_err(|err| error(err.into()))
}

fn optional(permission: Option<&kernel::permission::Permission>) -> Value {
    permission.map_or(Value::Null, |p| serde_json::to_value(p).unwrap_or_default())
}

/// A VM's address as the vms crate takes it: its row of the fleet's network section.
fn vm_address(row: &network::network::Address) -> Result<resources::vms::Address> {
    parse(&driver::driver::untyped(row)?)
}

pub(crate) use driver::driver::vms_error as error;

impl<H: resources::vms::Peers> Vms for HostVms<H> {
    fn prepare_root(&self, control_cpus: Option<&[i64]>, reserve_mib: i64) -> Result<()> {
        cgroups::prepare_root(control_cpus, Some(reserve_mib)).map_err(error)
    }

    fn sweep_harness(&self, busy: BusyFn<'_>) -> Result<i64> {
        let failure = RefCell::new(None);
        let skip = |uid: &str| {
            failure.borrow().is_some()
                || busy(uid).unwrap_or_else(|err| {
                    // Keep every remaining group; the busy check's error is the sweep's.
                    *failure.borrow_mut() = Some(err);
                    true
                })
        };
        let removed = cgroups::sweep_harness(&self.0, &skip, multiplet_config::get().vm.cgroup_sweep_age_s, None);
        match failure.into_inner() {
            Some(err) => Err(err),
            None => removed.map_err(error),
        }
    }

    fn start(
        &self,
        uid: &str,
        work: &Path,
        vm: &resources::vms::VmSpec,
        address: &network::network::Address,
        config: &resources::vms::Platform,
        image: &Path,
        tap_prepared: Option<bool>,
        balloon_mib: Option<i64>,
        disk_model: Option<&str>,
        permission: Option<&kernel::permission::Permission>,
    ) -> Result<()> {
        let options = StartOptions {
            tap_prepared: tap_prepared.unwrap_or(false),
            balloon_mib,
            disk_model: disk_model.map(str::to_owned),
            permission: optional(permission),
        };
        lifecycle::start(&self.0, uid, work, vm, &vm_address(address)?, config, image, &options).map_err(error)?;
        Ok(())
    }

    fn ready(&self, work: &Path, vm: &resources::vms::VmSpec, address: &network::network::Address) -> Result<()> {
        lifecycle::ready(&self.0, work, vm, &vm_address(address)?, 90.0).map_err(error)?;
        Ok(())
    }

    fn settle_cpu(&self, uid: &str, vm: &resources::vms::VmSpec) -> Result<()> {
        cgroups::settle_cpu(&self.0, uid, vm).map_err(error)
    }

    fn ssh(
        &self,
        address: &network::network::Address,
        key: &Path,
        known_hosts: &Path,
        command: &str,
        timeout: f64,
        check: Option<bool>,
        permission: Option<&kernel::permission::Permission>,
        vm_id: Option<&str>,
    ) -> Result<String> {
        guest::ssh(&self.0, &vm_address(address)?, key, known_hosts, command, timeout, check.unwrap_or(true), &optional(permission), vm_id, None)
            .map_err(error)
    }

    fn stop(&self, work: &Path, vm_id: &str, address: &network::network::Address, mode: Option<&str>, operation_id: Option<&str>) -> Result<resources::vms::records::StopReport> {
        lifecycle::stop(&self.0, work, vm_id, &vm_address(address)?, mode.unwrap_or("sync"), &operation_id.map_or(Value::Null, Value::from)).map_err(error)
    }

    fn remove_fleet_cgroup(&self, uid: &str) -> Result<()> {
        cgroups::remove_fleet_cgroup(uid).map_err(error)?;
        Ok(())
    }

    fn services_group(&self, config: &resources::vms::Platform) -> Result<Option<PathBuf>> {
        cgroups::services_group(&self.0, config).map_err(error)
    }

    fn renew_guest_boot(&self, work: &Path, vms: &[String], config: &resources::vms::Platform) -> Result<()> {
        disks::renew_guest_boot(&self.0, work, vms, config).map_err(error)?;
        Ok(())
    }

    fn startup(&self, work: &Path, vm: &resources::vms::VmSpec, address: &network::network::Address, permission: Option<&kernel::permission::Permission>) -> Result<()> {
        guest::startup(&self.0, work, vm, &vm_address(address)?, &optional(permission)).map_err(error)?;
        Ok(())
    }

    fn prepare_disk(&self, work: &Path, vm: &resources::vms::VmSpec, address: &network::network::Address, image: &Path, config: &resources::vms::Platform) -> Result<()> {
        disks::prepare_disk(&self.0, work, vm, &vm_address(address)?, image, config, None).map_err(error)?;
        Ok(())
    }

    fn harness_found(&self, uid: &str) -> Result<(Option<PathBuf>, Option<PathBuf>)> {
        cgroups::harness_found(&self.0, uid).map_err(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_vm_errors_keep_their_recovery_class_and_message() {
        let text = "Command '['jailer']' timed out after 120 seconds";
        let result = error(resources::vms::timed_out(text));
        assert!(result.is_transient_fault());
        assert_eq!(result.to_string(), text);
        assert_eq!(result.kind(), kernel::Kind::Timeout);
        let stale = error(resources::vms::stop_preempted("start was superseded"));
        assert!(stale.is_preempted());
        let busy = error(resources::vms::os(libc::EBUSY, None));
        assert_eq!(busy.errno, Some(libc::EBUSY));
        assert!(busy.is_transient_fault());
    }
}
