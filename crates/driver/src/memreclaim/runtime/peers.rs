//! Peers reached by the reclaimer's calls to the VM lifecycle.
use super::*;
use nodecore::authority;
use resources::{enforce, placement};
use serde_json::Value;
use resources::vms::Result as VmResult;

/// The node itself as the VM layer's peers (guest boot, taps, shaping, cgroups).
#[derive(Clone, Copy)]
pub struct Node;
pub(super) fn scope(vm: Option<&str>) -> authority::Scope {
    authority::Scope {
        vm: vm.map(str::to_owned),
        ..Default::default()
    }
}
fn meter() -> meter::execution_meter::Meter {
    meter::execution_meter::Meter::new()
}
fn meter_error(e: meter::errors::Error) -> nodecore::Error {
    let mut err = nodecore::Error::new(e.class(), e.message);
    err.errno = e.errno;
    err
}
impl authority::Host for Node {
    fn request_pause(&self, work: &Path) -> nodecore::Result<()> {
        meter::runtime_control::request_pause(work).map_err(meter_error)
    }
    fn meter_view(&self, work: &Path, live: bool) -> nodecore::Result<Option<meter::usage::UsageView>> {
        meter().view(work, meter::execution_meter::View { live, ..Default::default() }).map_err(meter_error)
    }
    fn time(&self) -> nodecore::Result<f64> {
        Ok(crate::memreclaim::system::now())
    }
}
fn vm_error(class: &str, message: String) -> resources::vms::Error {
    match class {
        "ControlError" => resources::vms::Error::control(message),
        "Unavailable" => resources::vms::unavailable(message),
        "StopPreempted" => resources::vms::stop_preempted(message),
        "InvalidValue" => resources::vms::Error::invalid(message),
        "BootMemory" => resources::vms::boot_memory(message),
        "Capacity" => resources::vms::with_class("Capacity", resources::vms::Error::control(message)),
        "CommandTimeout" => resources::vms::timed_out(message),
        _ => resources::vms::with_class(class, resources::vms::Error::other(message)),
    }
}
/// The permission a VM operation carries, typed at this edge.
fn permission_of(value: &Value) -> VmResult<Option<nodecore::control::Permission>> {
    nodecore::control::Permission::of(value).map_err(|e| vm_core_error(e.into()))
}
fn vm_os(errno: i32, message: String) -> resources::vms::Error {
    resources::vms::Error { kind: resources::vms::Kind::Io, message, errno: Some(errno), cause: None, details: None, mib: None }
}
fn vm_core_error(e: nodecore::Error) -> resources::vms::Error {
    if let Some(errno) = e.errno {
        let message = e.args.get(1).map(|m| m.as_str().map_or_else(|| m.to_string(), str::to_owned)).unwrap_or_else(|| e.to_string());
        return vm_os(errno, message);
    }
    vm_error(&e.class, e.to_string())
}
fn vm_resource_error(e: resources::Error) -> resources::vms::Error {
    vm_error(super::resource::resource_class(e.kind), e.message)
}
fn vm_disk_error(e: multiplet_disk::errors::Error) -> resources::vms::Error {
    vm_error(e.class(), e.to_string())
}
fn vm_network_error(e: network::Error) -> resources::vms::Error {
    if let network::Error::Os { errno, strerror, .. } = e.underlying() {
        return vm_os(*errno, strerror.clone());
    }
    vm_error(network::error::network_class(&e), e.to_string())
}
fn network_address(address: &resources::vms::Address) -> VmResult<network::network::Address> {
    let ip = |s: &str| s.parse().map_err(|e: std::net::AddrParseError| resources::vms::Error::invalid(e.to_string()));
    Ok(network::network::Address {
        ip: Some(ip(&address.ip)?), gateway: Some(ip(&address.gateway)?),
        mac: Some(address.mac.clone()), tap: Some(address.tap.clone()),
        share: address.share.as_ref().map(PathBuf::from), ..Default::default()
    })
}

fn json_of<T: serde::Serialize + ?Sized>(value: &T) -> VmResult<Value> {
    serde_json::to_value(value).map_err(resources::vms::Error::from)
}
impl resources::vms::Peers for Node {
    fn guest_features(&self, image: &Path) -> std::collections::BTreeSet<String> {
        multiplet_disk::images::Images::default().guest_features(image)
    }
    fn renew_guest_boot(&self, image: &Path, config: &resources::vms::Platform) -> VmResult<bool> {
        multiplet_disk::images::Images::default()
            .renew_guest_boot(image, &json_of(config)?)
            .map_err(vm_disk_error)
    }
    fn tap_ready(&self, address: &resources::vms::Address) -> VmResult<bool> {
        network::network::tap_ready(&network_address(address)?).map_err(vm_network_error)
    }
    fn tap(&self, address: &resources::vms::Address) -> VmResult<()> {
        network::network::tap(&network_address(address)?).map_err(vm_network_error)
    }
    fn shape(&self, address: &resources::vms::Address, net: &resources::vms::model::VmNetwork) -> VmResult<()> {
        let capture = serde::Deserialize::deserialize(serde::de::value::StrDeserializer::<serde_json::Error>::new(&net.capture))
            .map_err(|e| resources::vms::Error::invalid(e.to_string()))?;
        let net = network::policy::VmNetwork {
            internet: net.internet,
            capture: Some(capture),
            capture_content: net.capture_content,
            bandwidth_mbps: net.bandwidth_mbps,
            upload_mbps: net.upload_mbps,
            ..Default::default()
        };
        network::network::shape(&network_address(address)?, &net)
            .map_err(vm_network_error)
    }
    fn authority_check(
        &self,
        work: &Path,
        action: &str,
        permission: &Value,
        vm: Option<&str>,
    ) -> VmResult<()> {
        authority::check(self, work, action, permission_of(permission)?.as_ref(), &scope(vm))
            .map(|_| ())
            .map_err(vm_core_error)
    }
    fn authority_effect(
        &self,
        work: &Path,
        action: &str,
        permission: &Value,
        vm: Option<&str>,
        body: &mut dyn FnMut() -> VmResult<()>,
    ) -> VmResult<()> {
        authority::effect(
            self,
            work,
            action,
            permission_of(permission)?.as_ref(),
            &scope(vm),
            true,
            |_| Ok(body()),
        )
        .map_err(vm_core_error)?
    }
    fn authority_admit(
        &self,
        work: &Path,
        action: &str,
        permission: &Value,
        vm: Option<&str>,
        run: resources::vms::Admission,
    ) -> VmResult<()> {
        let error = Arc::new(std::sync::Mutex::new(None));
        let callback_error = error.clone();
        let result = authority::admit(
            Arc::new(Node),
            work,
            action,
            permission_of(permission)?,
            move |snapshot| {
                // The VM layer reads the snapshot as JSON.
                let snapshot = serde_json::to_value(&snapshot).map_err(|e| nodecore::Error::value(e.to_string()))?;
                match run(&snapshot) {
                    Ok(()) => Ok(()),
                    Err(e) => {
                        let sent = nodecore::Error::new(resources::vms::recovery_class(&e), e.message.clone());
                        *callback_error.lock().unwrap() = Some(e);
                        Err(sent)
                    }
                }
            },
            scope(vm),
        );
        result.map(|_| ()).map_err(|e| {
            error
                .lock()
                .unwrap()
                .take()
                .unwrap_or_else(|| vm_core_error(e))
        })
    }
    fn execution_meter_ensure(&self, work: &Path, vm: &resources::vms::VmSpec, permission: &Value) -> VmResult<()> {
        let invalid = |e: serde_json::Error| vm_error("InvalidValue", e.to_string());
        let shape: meter::execution_meter::VmShape = serde_json::from_value(json_of(vm)?).map_err(invalid)?;
        let permission: meter::authority::Permission = serde::Deserialize::deserialize(permission).map_err(invalid)?;
        meter().ensure(work, &shape, &permission).map_err(|e| vm_error(e.class(), e.message))
    }
    fn stop_requested(&self, work: &Path) -> VmResult<bool> {
        nodecore::authority::stop_requested(work).map_err(vm_core_error)
    }
    fn inherit_off(&self, path: &Path) -> VmResult<bool> {
        multiplet_disk::disk_quota::inherit_off(path).map_err(vm_disk_error)
    }
    fn enforce_guest(&self, group: &Path, vm: &resources::vms::VmSpec, booting: bool) -> VmResult<PathBuf> {
        enforce::guest(group, &json_of(vm)?, booting).map_err(vm_resource_error)
    }
    fn enforce_cpu(&self, group: &Path, vm: &resources::vms::VmSpec) -> VmResult<()> {
        enforce::cpu(group, &json_of(vm)?, false).map_err(vm_resource_error)
    }
    fn safe_memory_cap(&self, group: &Path, amount_mib: i64) -> VmResult<()> {
        enforce::safe_memory_cap(group, amount_mib).map_err(vm_resource_error)
    }
    fn harness_place(&self, root: &Path, uid: &str) -> VmResult<(PathBuf, PathBuf)> {
        enforce::harness_place(root, uid).map_err(vm_resource_error)
    }
    fn harness(&self, root: &Path, uid: &str) -> VmResult<(Option<PathBuf>, Option<PathBuf>)> {
        Ok(resources::observe::harness(root, uid))
    }
    fn release_harness(&self, root: &Path, uid: &str) -> VmResult<bool> {
        enforce::release_harness(root, uid).map_err(vm_resource_error)
    }
    fn profile(&self, config: &resources::vms::Platform) -> VmResult<resources::vms::peers::Profile> {
        let profile = resources::model::Profile::from_config(&json_of(config)?)
            .map_err(vm_resource_error)?;
        Ok(resources::vms::peers::Profile {
            enabled: profile.enabled,
            harness_cpus: profile.harness_cpus.iter().map(|cpu| i64::from(*cpu)).collect(),
        })
    }
    fn root_cpuset(&self) -> VmResult<(Vec<i64>, Vec<i64>)> {
        let nodes = placement::topology(
            Path::new(placement::NODE_ROOT),
            Path::new(placement::EFFECTIVE_CPUS),
        )
        .map_err(vm_resource_error)?;
        let pools = placement::cpu_pools(&nodes, 4, Path::new(placement::CPU_ROOT))
            .map_err(vm_resource_error)?;
        let id = |v: &Value| -> VmResult<i64> {
            v.as_i64()
                .or_else(|| v.as_u64().and_then(|n| i64::try_from(n).ok()))
                .or_else(|| v.as_f64().filter(|n| n.fract() == 0.0 && *n >= i64::MIN as f64 && *n < i64::MAX as f64).map(|n| n as i64))
                .ok_or_else(|| resources::vms::Error::invalid("expected a CPU identifier"))
        };
        Ok((
            pools["workers"]
                .as_array()
                .unwrap()
                .iter()
                .map(id)
                .collect::<VmResult<_>>()?,
            nodes
                .iter()
                .map(|n| id(&n["id"]))
                .collect::<VmResult<_>>()?,
        ))
    }
}
