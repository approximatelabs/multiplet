//! The node's run views: one fleet's controller pieces node-core's viewing asks for, the
//! archive openers, and the node's viewer as node-core's Viewer.
use kernel::{Error, Result};
use nodecore::viewing::{BestMetric, Manifest};
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn other(e: impl std::fmt::Display) -> Error {
    Error::other(e.to_string())
}
fn api(e: crate::handlers::Error) -> Error {
    Error::other(e.message())
}
fn controller(e: controller::Error) -> Error {
    crate::env::to_driver(e).into()
}

/// One fleet (its record as the node API has it) over the node root; a controller is
/// opened per call.
pub struct ViewFleet {
    pub root: PathBuf,
    pub work: PathBuf,
    pub name: String,
}

impl ViewFleet {
    fn open(&self) -> Result<crate::api::Node> {
        crate::api::open(&self.root).map_err(api)
    }

}

impl nodecore::viewing::Fleet for ViewFleet {
    fn name(&self) -> &str {
        &self.name
    }
    fn workspace(&self) -> Result<PathBuf> {
        Ok(self.work.clone())
    }
    fn archive_root(&self) -> Result<Option<PathBuf>> {
        Ok(hostmisc::archive_job::settings(self.open()?.platform().map_err(api)?).map_err(other)?.root)
    }
    fn exports_readable(&self, roots: &[PathBuf]) -> Result<nodecore::run_storage::Reading> {
        let c = self.open()?;
        c.c.readable_exports(&self.work, roots).map_err(|e| controller(e.into()))
    }
    /// Guest-written files through the host service's socket.
    fn guest_files(&self) -> Result<Arc<dyn nodecore::guest_files::GuestCall + Send + Sync>> {
        Ok(Arc::new(self.open()?.guest_files(self.work.clone()).map_err(api)?))
    }
    /// The guard of the node's own internal addresses.
    fn exposure_guard(&self) -> Result<Arc<nodecore::exposure::Guard>> {
        nodecore::exposure::guard(&nodecore::exposure::STATE, self.open()?.platform().map_err(api)?, kernel::clock::monotonic())
    }
    /// The incident for a refused answer.
    fn report_exposure(&self, source: &str) -> Result<()> {
        if !nodecore::exposure::should_report(&nodecore::exposure::STATE, &self.name, source, kernel::clock::monotonic()) {
            return Ok(());
        }
        let c = self.open()?;
        let body = serde_json::json!({"source": source});
        c.c.event(&self.name, nodecore::exposure::INCIDENT, &body).map_err(controller)
    }
    fn tokenizer_dirs(&self) -> Result<Vec<PathBuf>> {
        Ok(hostmisc::archive_job::tokenizer_dirs(self.open()?.platform().map_err(api)?))
    }
}

/// The archive openers and the node's viewers.
pub struct NodeViews;
impl nodecore::viewing::Views for NodeViews {
    fn roots(&self, work: &Path) -> Result<Vec<PathBuf>> {
        multiplet_disk::exports::exportfs::roots(work).map_err(other)
    }
    fn manifest(&self, version: &Path) -> Result<Manifest> {
        let archive = multiplet_archive::reader::Archive::open_local(version).map_err(other)?;
        let manifest = archive.manifest().map_err(other);
        archive.close();
        let text = multiplet_spec::json::write(&manifest?, false, false, true);
        Ok(serde_json::from_str(&text)?)
    }
    fn archive_metric(&self, version: &Path, t0: f64) -> Result<Option<BestMetric>> {
        let archive = multiplet_archive::reader::Archive::open_local(version).map_err(other)?;
        let store = crate::viewer::metrics::MetricStore::from_archive(&archive);
        archive.close();
        let summary = store?.summary(t0);
        Ok(nodecore::viewing::best_metric(&summary))
    }
    /// What guests wrote (the exports) read through the host service, the rest directly.
    fn live_viewer(&self, path: &Path, dirs: Vec<PathBuf>, guest: Arc<dyn nodecore::guest_files::GuestCall + Send + Sync>,
                   work: &Path) -> Result<Arc<crate::viewer::Viewer>> {
        let tree = RunTree { guest, work: work.to_path_buf(), local: crate::files::LocalTree { root: work.to_path_buf() } };
        Ok(Arc::new(crate::viewer::Viewer::open_live(path, dirs, Some(Box::new(tree)))?))
    }
    fn viewer(&self, version: &Path) -> Result<Arc<crate::viewer::Viewer>> {
        Ok(Arc::new(crate::viewer::Viewer::open(version)?))
    }
    fn log(&self, line: &str) {
        eprintln!("{line}");
    }
}

/// A fleet's run folder for the live viewer: paths in its exports read through the host
/// service, the node's own records of the run directly.
pub struct RunTree {
    pub guest: Arc<dyn nodecore::guest_files::GuestCall + Send + Sync>,
    pub work: PathBuf,
    pub local: crate::files::LocalTree,
}

impl RunTree {
    fn with<T>(&self, f: impl FnOnce(&nodecore::guest_files::RunFiles) -> Result<T>) -> Result<T> {
        let files = nodecore::guest_files::Files::new(&*self.guest, &self.work);
        f(&nodecore::guest_files::RunFiles::new(&files, &self.local))
    }
}

impl nodecore::guest_files::FileTree for RunTree {
    fn listing(&self, dirs: &[driver::filetree::Dir], after: Option<&str>, limit: Option<usize>)
        -> Result<nodecore::guest_files::Listings> {
        self.with(|r| r.listing(dirs, after, limit))
    }
    fn stat(&self, parts: &[String]) -> Result<driver::filetree::Stat> {
        self.with(|r| r.stat(parts))
    }
    fn open(&self, paths: &[Vec<String>]) -> Result<Vec<Result<nodecore::guest_files::Opened>>> {
        self.with(|r| Ok(r.open(paths)?.into_iter().map(|o| o.unwrap_or_else(|| Err(Error::new(kernel::Kind::Io, "no answer")))).collect()))
    }
    fn open_file(&self, parts: &[String]) -> Result<nodecore::guest_files::Opened> {
        self.with(|r| r.open_file(parts))
    }
}
