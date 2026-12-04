//! Connect the privileged driver's networking and published-port calls to the native lowering.

use driver::errors::{Error, Result};
use driver::seam::{Network, ProgressFn};
use network::effects::Progress;
use network::network as net;
use network::ports;

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Mutex;

/// The host's network: its kernel, through the network crate.
pub struct HostNetwork;

impl HostNetwork {
    pub fn forget_ports(&self, uid: &str) -> Result<()> {
        ports::remove(uid, None).map_err(Error::from)
    }
}

fn check_start(work: &Path) -> network::Result<()> {
    let owner = kernel::fleet_fence::workspace(work);
    if driver::driver::explicit_stop_requested(owner.as_deref().unwrap_or(work)).map_err(|e| match e.errno {
        Some(n) => network::Error::from_io(&std::io::Error::from_raw_os_error(n), e.filename.as_ref().and_then(|v| v.as_str()).map(Path::new)),
        None => network::Error::control(e.to_string()),
    })? {
        return Err(network::Error::StopPreempted);
    }
    Ok(())
}

impl Network for HostNetwork {
    fn setup(&self, uid: &str, work: &Path, vms: &[network::policy::Vm], publish: Option<&ports::Policy>) -> Result<()> {
        network::record::setup(work, uid, vms, publish, &|vms| {
            network::wireguard::await_room(vms, &|| check_start(work))
        }).map(drop).map_err(Error::from)
    }

    fn teardown(&self, uid: &str, work: &Path, progress: Option<ProgressFn<'_>>) -> Result<()> {
        let progress_error = Mutex::new(None);
        let notify = |stage: &str, counts: &[(&str, i64)]| {
            if let Some(callback) = progress {
                if let Err(err) = callback(stage, counts) {
                    let message = err.to_string();
                    *progress_error.lock().unwrap() = Some(err);
                    return Err(network::Error::Runtime(message));
                }
            }
            Ok(())
        };
        let result = network::record::teardown(work, uid, progress.map(|_| &notify as Progress<'_>));
        match progress_error.into_inner().unwrap() {
            Some(err) => Err(err),
            None => result.map_err(Error::from),
        }
    }

    fn retire(&self, uid: &str, work: &Path, active_ids: &BTreeSet<String>) -> Result<()> {
        network::record::retire(work, uid, &active_ids.iter().cloned().collect::<Vec<_>>()).map_err(Error::from)
    }

    fn taps(&self, addresses: &[net::Address]) -> Result<()> {
        net::taps(addresses).map_err(Error::from)
    }

    fn reserve_ports(
        &self,
        vms: &[network::policy::Vm],
        allocations: &[ports::Allocation],
        previous: Option<&ports::Allocation>,
        rules: &ports::Policy,
        uid: &str,
        live: &BTreeSet<String>,
    ) -> Result<()> {
        let live = live.iter().cloned().collect::<Vec<_>>();
        ports::reserve(
            vms,
            allocations,
            previous,
            Some(rules),
            Some(uid),
            &live,
        )
        .map_err(Error::from)
    }
}


#[cfg(test)]
mod tests {
    use driver::driver::typed;
    use super::*;
    use driver::driver::untyped;
    use serde_json::Value;

    #[test]
    fn address_allocation_retains_ports_across_rebase_and_policy_lowering() {
        // The refusal comes before any command: nothing here needs the kernel.
        let uid = "1234567890";
        let vms = serde_json::from_str::<Value>(r#"[{"id":"vm1","network":{"ports":[{"hostIP":"192.0.2.10","hostPort":25567,"guestPort":25565,"protocol":"tcp"}]}}]"#).unwrap();
        let map = net::address_map("1234567890", 128, &typed::<Vec<_>>(&vms).unwrap(), None).unwrap();
        let mut moved = net::rebase(&map, 129).unwrap();
        net::apply_network(&mut moved, false, true);
        let (addresses, isolated) = (untyped(&map).unwrap(), untyped(&moved).unwrap());
        let (vm, before) = (&isolated["vm1"], &addresses["vm1"]);
        assert!(vm["ip"].is_string() && before["ip"].is_string());
        assert_ne!(vm["ip"], before["ip"]);
        assert!(!vm["ports"].is_null());
        assert_eq!(vm["ports"], before["ports"]);
        assert_eq!(vm["share"], "vms/vm1");
        assert_eq!(vm["isolated"], true);
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("projects/f");
        network::record::hold(&work, "1234567890", 129, moved.clone()).unwrap();
        let refusal = HostNetwork.setup(uid, &work, &typed::<Vec<_>>(&vms).unwrap(), None).unwrap_err();
        assert!(refusal.is_control());
    }

    #[test]
    fn stopping_the_build_cancels_its_image_preparation() {
        let root = tempfile::tempdir().unwrap();
        let build = root.path().join("projects/build");
        let prep = build.join("preparations/image");
        let path = nodecore::authority::path(&build).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        assert!(check_start(&prep).is_ok());
        let snapshot = serde_json::json!({
            "version": 1, "mode": "managed", "uid": "build", "workspace": build,
            "epoch": 1, "generation": 1, "sequence": 1, "constraints": [],
            "requested": "stopped", "effective": "stopped"
        });
        std::fs::write(&path, serde_json::to_vec(&snapshot).unwrap()).unwrap();
        for work in [&prep, &build] {
            assert_eq!(Error::from(check_start(work).unwrap_err()).kind(), kernel::Kind::Preempted);
        }
    }
}
