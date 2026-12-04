//! The node as the archive job and the owned launcher see it: the programs a pack runs,
//! the fleet's export images, and the authority gate's host.

use multiplet_disk::exports::{exportfs::Exportfs, unmounts::Unmounts};
use multiplet_kernel::{Error, Kind};
use multiplet_meter::execution_meter::{Meter, View};
use nodecore::authority;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub struct Node {
    /// The packer program (`archive_job`), started as `<packer> pack <job>`.
    pub packer: PathBuf,
    /// The launcher that starts a program in a cgroup (`<launcher> <group> <argv...>`).
    pub launcher: PathBuf,
    pub exportfs: Exportfs,
    pub unmounts: Arc<Unmounts>,
}

impl Node {
    /// The programs beside this executable.
    pub fn from_env() -> Self {
        let sibling = |name: &str| std::env::current_exe().map(|exe| exe.with_file_name(name)).unwrap_or_else(|_| name.into());
        Self::new(sibling("archive_job"), sibling("launcher"))
    }

    pub fn new(packer: impl Into<PathBuf>, launcher: impl Into<PathBuf>) -> Self {
        let unmounts = Arc::new(Unmounts::default());
        Self { packer: packer.into(), launcher: launcher.into(), exportfs: Exportfs::new(unmounts.clone()), unmounts }
    }
}

impl authority::Host for Node {
    fn request_pause(&self, work: &Path) -> nodecore::Result<()> {
        Ok(crate::runtime_control::request_pause(work)?)
    }
    fn meter_view(&self, work: &Path, live: bool) -> nodecore::Result<Option<multiplet_meter::usage::UsageView>> {
        Ok(Meter::new().view(work, View { live, ..Default::default() })?)
    }
}

pub(crate) fn export_error(e: multiplet_disk::exports::Error) -> Error {
    let message = e.to_string();
    match e {
        multiplet_disk::exports::Error::Os { errno, .. } => Error { errno: Some(errno), ..Error::new(Kind::Io, message) },
        multiplet_disk::exports::Error::Control(_) => Error::control(message),
        multiplet_disk::exports::Error::Unavailable(_) => Error::unavailable(message),
        multiplet_disk::exports::Error::Capacity(_) => Error::capacity(message),
        multiplet_disk::exports::Error::Timeout { .. } => Error::new(Kind::Timeout, message),
        multiplet_disk::exports::Error::Invalid(_) | multiplet_disk::exports::Error::Argument(_) => Error::invalid(message),
        _ => Error::other(message),
    }
}

#[cfg(test)]
#[path = "../tests/unit/error_kinds.rs"]
mod error_kinds;
