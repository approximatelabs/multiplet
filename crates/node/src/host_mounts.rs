//! The driver's export images, sealed NFS server, and image operations.

use driver::errors::{Error, Result};
use driver::seam::{Exportfs, Nfs};
use multiplet_disk::exports::{exportfs, nfs, sealed, unmounts};
use serde_json::Value;
use std::ffi::CString;
use std::mem::MaybeUninit;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub struct HostMounts {
    pub images: Arc<exportfs::Exportfs>,
    nfs: nfs::Nfs,
    pub unmounts: Arc<unmounts::Unmounts>,
}

impl HostMounts {
    pub fn new(launcher: String, sealed_entry: String) -> Self {
        let unmounts = Arc::new(unmounts::Unmounts::new());
        let images = Arc::new(exportfs::Exportfs::new(unmounts.clone()));
        let sealed = Arc::new(sealed::Sealed::new(unmounts.clone()));
        let host = Arc::new(NfsHost {
            launcher,
            vms: crate::host_vms::HostVms::default(),
        });
        let mut nfs = nfs::Nfs::new(host, sealed, images.clone(), unmounts.clone());
        nfs.sealed_entry = vec![sealed_entry];
        Self {
            images,
            nfs,
            unmounts,
        }
    }

    /// The service starts: release the mounts no running fleet uses and nobody holds.
    pub fn release_unheld(&self, control_root: &Path) -> Result<()> {
        let held = |work: &Path| !nodecore::run_storage::unheld(work, None).unwrap_or(false);
        self.images.release_unheld(control_root, &held).map_err(export_error)?;
        Ok(())
    }
}

pub(crate) use driver::host::export_error;

impl Exportfs for HostMounts {
    fn settle_all(&self, work: &Path) -> Result<()> {
        self.images.settle_all(work).map_err(export_error)
    }

    fn thaw(&self, work: &Path) -> Result<()> {
        self.images.thaw(work).map_err(export_error)
    }

    fn mounted(&self, path: &Path) -> Result<bool> {
        self.images.mounted(path).map_err(export_error)
    }

    fn ours(&self, image: &Path) -> Result<bool> {
        self.images.ours(image).map_err(export_error)
    }

    fn limit(&self, path: &Path, block_bytes: i64, inodes: i64) -> Result<()> {
        self.images
            .limit(path, block_bytes, inodes)
            .map_err(export_error)?;
        Ok(())
    }

    fn ensure(&self, path: &Path, read_only: Option<bool>, adopt: Option<bool>) -> Result<bool> {
        self.images
            .ensure(path, read_only.unwrap_or(false), adopt.unwrap_or(true))
            .map_err(export_error)
    }

    fn let_go(&self, work: &Path) -> Result<bool> {
        let held = !nodecore::run_storage::unheld(work, None)?;
        self.images.let_go(work, held).map_err(export_error)
    }

    fn mount_workspace(&self, work: &Path) -> Result<usize> {
        self.images.mount_workspace(work).map_err(export_error)
    }

    fn exports(&self, work: &Path) -> Result<Vec<String>> {
        let paths = exportfs::exports(work).map_err(export_error)?;
        Ok(paths.iter().map(|p| p.to_string_lossy().into_owned()).collect())
    }

    fn unavailable(&self, path: &Path) -> Result<Option<String>> {
        self.images
            .unavailable(&driver::system::lexical(path))
            .map_err(export_error)
    }

    fn mounted_images(&self, root: &Path) -> Result<usize> {
        self.images
            .mounted_images(&driver::system::lexical(root))
            .map_err(export_error)
    }

    fn release(&self, path: &Path) -> Result<bool> {
        self.images.release(path).map_err(export_error)
    }

    fn read_only(&self, path: &Path) -> Result<bool> {
        let name = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| Error::value("embedded null byte"))?;
        let mut stats = MaybeUninit::<libc::statvfs>::uninit();
        // SAFETY: name is NUL terminated and stats has space for a statvfs result.
        if unsafe { libc::statvfs(name.as_ptr(), stats.as_mut_ptr()) } != 0 {
            return Err(Error::last_os(Some(path)));
        }
        Ok(unsafe { stats.assume_init() }.f_flag & libc::ST_RDONLY != 0)
    }
}

struct NfsHost {
    launcher: String,
    vms: crate::host_vms::HostVms,
}

impl nfs::Host for NfsHost {
    fn vms_root(&self) -> PathBuf {
        resources::vms::cgroups::root()
    }

    fn nfs_cg(&self) -> PathBuf {
        resources::vms::cgroups::nfs_cg()
    }

    fn nfs_group(&self, uid: &str, config: &Value) -> multiplet_disk::exports::Result<PathBuf> {
        let platform = resources::vms::Platform::parse(config).map_err(vms_export)?;
        resources::vms::cgroups::nfs_group(&self.vms.0, uid, &platform).map_err(vms_export)
    }

    fn in_group(&self, group: &Path, argv: Vec<String>) -> Vec<String> {
        [self.launcher.clone(), driver::system::path_str(group)]
            .into_iter()
            .chain(argv)
            .collect()
    }

    fn probe(&self, address: &str, port: u16, timeout: f64) -> bool {
        hostmisc::storage_health::probe(address, port, timeout).ready
    }
}

fn vms_export(err: resources::vms::Error) -> multiplet_disk::exports::Error {
    if let Some(errno) = err.errno {
        return multiplet_disk::exports::Error::from_errno(errno, None);
    }
    if resources::vms::recovery_class(&err) == "Unavailable" {
        return multiplet_disk::exports::Error::unavailable(err.message);
    }
    if err.is_control() {
        return multiplet_disk::exports::Error::control(err.message);
    }
    multiplet_disk::exports::Error::Fault(multiplet_disk::exports::errors::Fault::Runtime, err.message)
}


impl Nfs for HostMounts {
    fn serve(
        &self,
        uid: &str,
        work: &Path,
        slot: u32,
        request: &multiplet_disk::exports::nfs::ExportRequest,
        config: &Value,
        registry: Option<&Path>,
    ) -> Result<()> {
        self.nfs
            .serve(uid, work, slot, request, config, registry)
            .map_err(export_error)?;
        Ok(())
    }

    fn stop(&self, uid: &str, work: &Path) -> Result<()> {
        self.nfs.stop(uid, work, false).map_err(export_error)
    }
}

pub(crate) fn disk_error(err: multiplet_disk::Error) -> Error {
    let mut out = Error::from_rendered(err.class(), err.to_string());
    out.errno = err.errno();
    out
}
