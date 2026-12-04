//! The one boundary of the reclaimer: what needs a jailed VMM or a real VM ([`Vmm`]).
//! Everything else (cgroup and proc files, records, the resource ledger, authority,
//! notices) is called directly; [`Paths`] names the files it measures.

use std::os::unix::net::UnixStream;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::memreclaim::errors::{Error, Result};

/// The cgroup and proc paths the reclaimer reads.
#[derive(Clone, Debug, PartialEq)]
pub struct Paths {
    pub cgroup_fs: PathBuf,
    /// multiplet.slice
    pub slice: PathBuf,
    /// multiplet-host.service
    pub root: PathBuf,
    /// The VM pool.
    pub cg: PathBuf,
    pub meminfo: PathBuf,
}

impl Default for Paths {
    fn default() -> Paths {
        Paths::under(Path::new("/sys/fs/cgroup"), PathBuf::from("/proc/meminfo"))
    }
}

impl Paths {
    /// The node's cgroup layout below ``cgroup_fs``.
    pub fn under(cgroup_fs: &Path, meminfo: PathBuf) -> Paths {
        let slice = cgroup_fs.join("multiplet.slice");
        let root = slice.join("multiplet-host.service");
        Paths { cg: root.join("vm-pool"), root, slice, cgroup_fs: cgroup_fs.to_path_buf(), meminfo }
    }
}

/// Demand keys with this prefix ask for pool grants back.
pub const GRANT_DEMAND: &str = "grants:";

/// Own the connected descriptor for the whole HTTP exchange. The jail crate
/// retains ownership of its nonblocking socket in its Connection.
#[derive(Debug)]
pub enum VmmSocket {
    Unix(UnixStream),
    Jailed(resources::vms::jail::Connection),
}
impl VmmSocket {
    pub(crate) fn close(self) -> Result<()> {
        use std::os::fd::IntoRawFd;
        let fd = match self {
            Self::Unix(socket) => socket.into_raw_fd(),
            Self::Jailed(connection) => {
                // jail::Connection owns a UnixStream and a Duration. Transfer its
                // only resource to close(2) so the caller observes the close error.
                let fd = connection.as_raw_fd();
                std::mem::forget(connection);
                fd
            }
        };
        if unsafe { libc::close(fd) } == 0 { Ok(()) }
        else {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::ECONNRESET) { Ok(()) } else { Err(Error::io(&e, None)) }
        }
    }
}
impl From<UnixStream> for VmmSocket {
    fn from(s: UnixStream) -> Self { Self::Unix(s) }
}
impl AsRawFd for VmmSocket {
    fn as_raw_fd(&self) -> RawFd {
        match self { Self::Unix(s) => s.as_raw_fd(), Self::Jailed(s) => s.as_raw_fd() }
    }
}
impl AsFd for VmmSocket {
    fn as_fd(&self) -> BorrowedFd<'_> {
        // Both variants own their fd for the duration of this borrow.
        unsafe { BorrowedFd::borrow_raw(self.as_raw_fd()) }
    }
}
impl std::io::Read for VmmSocket {
    fn read(&mut self, data: &mut [u8]) -> std::io::Result<usize> {
        (&*socket2::SockRef::from(&*self)).read(data)
    }
}
impl std::io::Write for VmmSocket {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        socket2::SockRef::from(&*self).send(data)
    }
    fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
}

/// What the reclaimer does to VMMs and VMs: the jailed API socket, and a restart.
pub trait Vmm: Send + Sync {
    /// A connected socket to a VMM's API socket. The jailed VMM owns its chroot: never
    /// follow a symlink it planted.
    fn connect(&self, sock: &Path, timeout: f64) -> Result<VmmSocket>;
    /// Stop the VM after syncing its disks.
    fn stop(&self, work: &Path, vm_id: &str, address: &resources::vms::Address) -> Result<resources::vms::records::StopReport>;
    /// Boot the VM from its disk with the balloon at ``balloon_mib``.
    #[allow(clippy::too_many_arguments)]
    fn start(
        &self,
        uid: &str,
        work: &Path,
        vm: &resources::vms::VmSpec,
        address: &resources::vms::Address,
        config: &crate::memreclaim::Config,
        image: &Path,
        balloon_mib: i64,
        permission: Option<&meter::authority::Permission>,
    ) -> Result<()>;
    fn ready(&self, work: &Path, vm: &resources::vms::VmSpec, address: &resources::vms::Address, timeout: f64) -> Result<()>;
    fn settle_cpu(&self, uid: &str, vm: &resources::vms::VmSpec) -> Result<()>;
}

/// What a reclaimer runs against.
#[derive(Clone)]
pub struct Env {
    pub vmm: Arc<dyn Vmm>,
    pub paths: Paths,
}
