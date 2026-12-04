//! Native cold-storage workers share the host's export targets and [`hostmisc::storage_runner::StorageRunner`].

use driver::errors::Result;
use driver::seam::Storage;
use hostmisc::storage_runner::StorageRunner;
use multiplet_disk::exports::exportfs::Exportfs;
use nodecore::coldstore::VolumeImages;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub struct HostColdStore {
    volumes: Arc<Exportfs>,
}

impl HostColdStore {
    pub fn new(volumes: Arc<Exportfs>) -> Self {
        Self { volumes }
    }
}

pub struct HostStorage {
    runner: Arc<StorageRunner<HostColdStore>>,
}

impl HostStorage {
    pub fn new(volumes: Arc<Exportfs>, archive: Arc<hostmisc::node::Node>) -> Self {
        let cold = Arc::new(HostColdStore::new(volumes));
        Self {
            runner: Arc::new(StorageRunner::new(cold, archive, true)),
        }
    }

    pub fn set_platform(&self, platform: PathBuf) {
        self.runner.set_platform(platform);
    }

    pub fn run(self: &Arc<Self>, platform: PathBuf, control_root: PathBuf) -> Result<()> {
        self.runner.run(platform, control_root, "storage")
    }
}

impl Storage for HostStorage {
    fn health_status(&self) -> Result<Value> {
        Ok(serde_json::to_value(self.runner.health_status()).map_err(kernel::Error::from)?)
    }

    fn before_start(&self, work: &Path, config_json: &Value) -> Result<Option<String>> {
        self.runner.before_start(work, config_json)
    }

    fn storage(&self, action: &str, work: &Path, fleet: &str, archive: Option<u64>) -> Result<Value> {
        let reply = self.runner.handle_action(action, work, fleet, archive)?;
        Ok(serde_json::to_value(reply).map_err(kernel::Error::from)?)
    }
}

impl VolumeImages for HostColdStore {
    fn mount_workspace(&self, work: &Path) -> Result<()> {
        self.volumes
            .mount_workspace(work)
            .map(drop)
            .map_err(crate::host_mounts::export_error)
    }

    fn unavailable(&self, path: &Path) -> Result<Option<String>> {
        self.volumes.unavailable(path).map_err(crate::host_mounts::export_error)
    }

    fn release_image(&self, path: &Path) -> Result<()> {
        self.volumes
            .release(path)
            .map(drop)
            .map_err(crate::host_mounts::export_error)
    }
}
