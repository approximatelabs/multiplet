//! Backend-neutral fleet execution seam (`ExecutionTarget`).
//!
//! Separates the fleet lifecycle controller from any specific execution substrate
//! (local Firecracker host, remote cloud sandbox provider, or Kubernetes cluster).
//!
//! Existing Firecracker host implementations plug in through [`FirecrackerTarget`] with
//! zero overhead; future sandbox / Kubernetes targets implement [`ExecutionTarget`]
//! directly without depending on Firecracker or Linux host internals.

use crate::effects::{Backend, ColdStore, DriverError, Exports, OperationDriver};
use crate::storage::{StorageAction, StorageAnswer};
use crate::Result;
use hostbase::hostops::{Capabilities, Observation, Observe, Operation, OperationResult};
pub use kernel::target::{EgressMode, TargetCapabilities, TargetKind};
use std::collections::BTreeMap;
use std::path::Path;

/// Cohesive execution substrate boundary for running, observing, and persisting fleets.
pub trait ExecutionTarget: Send + Sync {
    /// Execution backend kind (Firecracker host, cloud sandbox, Kubernetes, etc.).
    fn kind(&self) -> TargetKind;

    /// Backend-neutral capabilities advertised by this target.
    fn target_capabilities(&self) -> Result<TargetCapabilities>;

    /// Full advertised capabilities receipt used for fleet spec validation.
    fn advertised(&self) -> Result<Capabilities>;

    /// Observe live runtime health, issues, and resource metrics for a fleet.
    fn observe(&self, request: &Observe) -> Result<Observation>;

    /// Execute a frozen fleet lifecycle operation (start, stop, reconcile, recover, etc.).
    fn execute(&self, request: &Operation) -> std::result::Result<OperationResult, DriverError>;

    /// Register interest in an asynchronous host/remote job so the controller wakes on completion.
    fn watch(&self, _request: &Operation, _fleet: &str) {}

    /// Coordinate run-data storage transitions (archive, release, restore, status).
    fn storage(&self, action: StorageAction, work: &Path, key: &str) -> kernel::Result<StorageAnswer>;

    /// Make a stopped fleet's writable volumes readable for inspection/export.
    fn mount_exports(&self, work: &Path) -> kernel::Result<BTreeMap<String, String>>;

    /// Release a reader's hold on mounted export volumes.
    fn release_exports(&self, work: &Path) -> Box<dyn FnOnce() + Send>;

    /// Whether a stopped fleet's export directory is currently unmounted/unavailable.
    fn export_unavailable(&self, _path: &Path) -> Result<bool> {
        Ok(false)
    }

    /// Whether a specific VM process is currently alive on the host substrate.
    fn vm_alive(&self, _work: &Path, _vm_id: &str) -> Result<bool> {
        Ok(false)
    }

    /// Optional WireGuard egress report emitted on start (local host WireGuard targets only).
    fn wireguard_report(&self, _work: &Path) -> Option<crate::effects::WireguardReport> {
        None
    }

    /// Validate spec disk/quota limits against the target's storage policy.
    fn check_disk_limits(&self, _spec_json: &str, _platform_json: &str) -> Result<()> {
        Ok(())
    }

    /// Typed storage-growth notice when a fleet crosses a host disk-overhead threshold.
    fn fleet_disk_growth(
        &self,
        _platform_json: &str,
        _fleet: &str,
        _uid: &str,
    ) -> Result<Option<crate::effects::DiskGrowthNotice>> {
        Ok(None)
    }

    /// Total byte footprint reported by host disk-quota accounting.
    fn fleet_disk_footprint(&self, _platform_json: &str, _uid: &str) -> Result<Option<i128>> {
        Ok(None)
    }

    /// Validate VM published ports against the target's port policy.
    fn check_ports(&self, _vms_json: &str, _platform_json: &str) -> Result<()> {
        Ok(())
    }
}

/// Zero-overhead adapter exposing any existing local Firecracker host effects stack
/// (`Backend + OperationDriver + ColdStore + Exports`) as an [`ExecutionTarget`].
pub struct FirecrackerTarget<'a, T>(pub &'a T);

impl<T> ExecutionTarget for FirecrackerTarget<'_, T>
where
    T: Backend + OperationDriver + ColdStore + Exports + Send + Sync,
{
    fn kind(&self) -> TargetKind {
        self.0.target_kind()
    }

    fn target_capabilities(&self) -> Result<TargetCapabilities> {
        self.0.target_capabilities()
    }

    fn advertised(&self) -> Result<Capabilities> {
        self.0.advertised()
    }

    fn observe(&self, request: &Observe) -> Result<Observation> {
        serde_json::from_value(self.0.observe(request)?)
            .map_err(|e| crate::Error::value(e.to_string()))
    }

    fn execute(&self, request: &Operation) -> std::result::Result<OperationResult, DriverError> {
        self.0.call(request)
    }

    fn watch(&self, request: &Operation, fleet: &str) {
        self.0.watch(request, fleet)
    }

    fn storage(&self, action: StorageAction, work: &Path, key: &str) -> kernel::Result<StorageAnswer> {
        self.0.storage(action, work, key)
    }

    fn mount_exports(&self, work: &Path) -> kernel::Result<BTreeMap<String, String>> {
        self.0.mount_exports(work)
    }

    fn release_exports(&self, work: &Path) -> Box<dyn FnOnce() + Send> {
        self.0.let_go(work)
    }

    fn export_unavailable(&self, path: &Path) -> Result<bool> {
        self.0.export_unavailable(path)
    }

    fn vm_alive(&self, work: &Path, vm_id: &str) -> Result<bool> {
        self.0.vm_alive(work, vm_id)
    }

    fn wireguard_report(&self, work: &Path) -> Option<crate::effects::WireguardReport> {
        self.0.wireguard_report(work)
    }

    fn check_disk_limits(&self, spec_json: &str, platform_json: &str) -> Result<()> {
        self.0.check_disk_limits(spec_json, platform_json)
    }

    fn fleet_disk_growth(
        &self,
        platform_json: &str,
        fleet: &str,
        uid: &str,
    ) -> Result<Option<crate::effects::DiskGrowthNotice>> {
        self.0.fleet_disk_growth(platform_json, fleet, uid)
    }

    fn fleet_disk_footprint(&self, platform_json: &str, uid: &str) -> Result<Option<i128>> {
        self.0.fleet_disk_footprint(platform_json, uid)
    }

    fn check_ports(&self, vms_json: &str, platform_json: &str) -> Result<()> {
        self.0.check_ports(vms_json, platform_json)
    }
}

impl<E> crate::Controller<E>
where
    E: Backend + OperationDriver + ColdStore + Exports + Send + Sync,
{
    /// View this controller's execution substrate through the backend-neutral
    /// [`ExecutionTarget`] seam (see `docs/execution-target.md`).
    pub fn target(&self) -> FirecrackerTarget<'_, E> {
        FirecrackerTarget(&self.effects)
    }

    /// Backend-neutral capabilities advertised by the active execution target.
    pub fn target_capabilities(&self) -> Result<TargetCapabilities> {
        self.target().target_capabilities()
    }
}

/// Adapter that lets any [`ExecutionTarget`] implementation (cloud sandbox,
/// Kubernetes cluster, remote worker pool, or custom test target) drive a full
/// [`crate::Controller`] directly without Firecracker or Linux host traits.
pub struct TargetAdapter<T: ExecutionTarget>(pub T);

impl<T: ExecutionTarget> TargetAdapter<T> {
    pub fn inner(&self) -> &T {
        &self.0
    }
}

impl<T: ExecutionTarget> Backend for TargetAdapter<T> {
    fn name(&self) -> Result<String> {
        Ok(self.0.kind().as_str().to_owned())
    }
    fn capabilities(&self) -> Result<Vec<String>> {
        Ok(self.0.target_capabilities()?.capabilities)
    }
    fn target_kind(&self) -> TargetKind {
        self.0.kind()
    }
    fn target_capabilities(&self) -> Result<TargetCapabilities> {
        self.0.target_capabilities()
    }
    fn advertised(&self) -> Result<Capabilities> {
        self.0.advertised()
    }
    fn observe(&self, request: &Observe) -> Result<crate::Value> {
        serde_json::to_value(self.0.observe(request)?)
            .map_err(|e| crate::Error::value(e.to_string()))
    }
    fn vm_alive(&self, work: &Path, vm_id: &str) -> Result<bool> {
        self.0.vm_alive(work, vm_id)
    }
    fn wireguard_report(&self, work: &Path) -> Option<crate::effects::WireguardReport> {
        self.0.wireguard_report(work)
    }
    fn check_disk_limits(&self, spec_json: &str, platform_json: &str) -> Result<()> {
        self.0.check_disk_limits(spec_json, platform_json)
    }
    fn fleet_disk_growth(
        &self,
        platform_json: &str,
        fleet: &str,
        uid: &str,
    ) -> Result<Option<crate::effects::DiskGrowthNotice>> {
        self.0.fleet_disk_growth(platform_json, fleet, uid)
    }
    fn fleet_disk_footprint(&self, platform_json: &str, uid: &str) -> Result<Option<i128>> {
        self.0.fleet_disk_footprint(platform_json, uid)
    }
    fn check_ports(&self, vms_json: &str, platform_json: &str) -> Result<()> {
        self.0.check_ports(vms_json, platform_json)
    }
}

impl<T: ExecutionTarget> OperationDriver for TargetAdapter<T> {
    fn call(&self, request: &Operation) -> std::result::Result<OperationResult, DriverError> {
        self.0.execute(request)
    }
    fn watch(&self, request: &Operation, fleet: &str) {
        self.0.watch(request, fleet)
    }
}

impl<T: ExecutionTarget> ColdStore for TargetAdapter<T> {
    fn storage(&self, action: StorageAction, work: &Path, key: &str) -> kernel::Result<StorageAnswer> {
        self.0.storage(action, work, key)
    }
}

impl<T: ExecutionTarget> Exports for TargetAdapter<T> {
    fn mount_exports(&self, work: &Path) -> kernel::Result<BTreeMap<String, String>> {
        self.0.mount_exports(work)
    }
    fn let_go(&self, work: &Path) -> Box<dyn FnOnce() + Send> {
        self.0.release_exports(work)
    }
    fn export_unavailable(&self, path: &Path) -> Result<bool> {
        self.0.export_unavailable(path)
    }
}

impl<T: ExecutionTarget> crate::Controller<TargetAdapter<T>> {
    /// Construct a [`crate::Controller`] backed directly by a backend-neutral
    /// [`ExecutionTarget`] (cloud sandbox, Kubernetes, or custom provider).
    pub fn over_target(store: nodecore::storage::Store, target: T) -> Self {
        Self::new(store, TargetAdapter(target))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct SandboxStub {
        kind: TargetKind,
        calls: AtomicUsize,
        storage_calls: AtomicUsize,
    }

    impl SandboxStub {
        fn new(kind: TargetKind) -> Self {
            Self { kind, calls: AtomicUsize::new(0), storage_calls: AtomicUsize::new(0) }
        }
    }

    impl ExecutionTarget for SandboxStub {
        fn kind(&self) -> TargetKind {
            self.kind.clone()
        }
        fn target_capabilities(&self) -> Result<TargetCapabilities> {
            let caps = vec!["sandbox.v1".into(), "cold_stop".into()];
            Ok(match &self.kind {
                TargetKind::Kubernetes => TargetCapabilities::kubernetes(caps),
                _ => TargetCapabilities::sandbox(caps),
            })
        }
        fn advertised(&self) -> Result<Capabilities> {
            serde_json::from_value(serde_json::json!({"capabilities": ["sandbox.v1", "cold_stop"]}))
                .map_err(|e| crate::Error::value(e.to_string()))
        }
        fn observe(&self, _request: &Observe) -> Result<Observation> {
            serde_json::from_value(serde_json::json!({"observed_at": 1.0, "machines": []}))
                .map_err(|e| crate::Error::value(e.to_string()))
        }
        fn execute(&self, _request: &Operation) -> std::result::Result<OperationResult, DriverError> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            Ok(OperationResult::default())
        }
        fn storage(&self, _action: StorageAction, _work: &Path, _key: &str) -> kernel::Result<StorageAnswer> {
            self.storage_calls.fetch_add(1, Ordering::Relaxed);
            Ok(StorageAnswer { wait: None })
        }
        fn mount_exports(&self, _work: &Path) -> kernel::Result<BTreeMap<String, String>> {
            Ok(BTreeMap::new())
        }
        fn release_exports(&self, _work: &Path) -> Box<dyn FnOnce() + Send> {
            Box::new(|| {})
        }
    }

    #[test]
    fn non_firecracker_sandbox_implements_execution_target_cleanly() {
        let target: Box<dyn ExecutionTarget> = Box::new(SandboxStub::new(TargetKind::Sandbox));
        assert_eq!(target.kind(), TargetKind::Sandbox);
        let caps = target.target_capabilities().unwrap();
        assert_eq!(caps.kind, TargetKind::Sandbox);
        assert_eq!(caps.egress, EgressMode::ProviderNative);
        assert!(!caps.supports_burst_memory);
        assert_eq!(caps.capabilities, vec!["sandbox.v1", "cold_stop"]);
        assert!(target.mount_exports(Path::new("/tmp")).unwrap().is_empty());
    }

    #[test]
    fn controller_over_target_drives_sandbox_and_kubernetes_end_to_end() {
        for (kind, expected_name) in [(TargetKind::Sandbox, "sandbox"), (TargetKind::Kubernetes, "kubernetes")] {
            let tmp = tempfile::tempdir().unwrap();
            let store = nodecore::storage::Store::open(tmp.path()).unwrap();
            let ctrl = crate::Controller::over_target(store, SandboxStub::new(kind.clone()));

            let caps = ctrl.target_capabilities().unwrap();
            assert_eq!(caps.kind, kind);
            assert_eq!(caps.egress, EgressMode::ProviderNative);
            assert!(!caps.supports_burst_memory);

            let doc = ctrl.capabilities().unwrap();
            assert_eq!(doc["backend"], expected_name);
            assert_eq!(doc["capabilities"], serde_json::json!(["cold_stop", "sandbox.v1"]));

            let ans = ctrl.storage_on(StorageAction::Start, "demo", tmp.path(), "k1").unwrap();
            assert_eq!(ans.wait, None);
            assert_eq!(ctrl.effects.inner().storage_calls.load(Ordering::Relaxed), 1);

            let work = tmp.path().join("work");
            std::fs::create_dir_all(&work).unwrap();
            let _reading = ctrl.readable_exports(&work, &[]).unwrap();
        }
    }
}
