//! Crash-safe host-wide admission for short VM operations.
//!
//! Every fleet shares one pool, including image preparation. The kernel releases
//! these flocks when the worker exits. Never remove the lock files while a host
//! worker can still be running. Stop does not take a slot.

use std::fs::{self, File};
use std::path::Path;

use crate::vms::errors::{Error, Result};
use crate::vms::records::HostOperation;

pub const SLOT_ROOT: &str = "/run/multiplet-vm-slots";

#[derive(Debug, Clone, PartialEq)]
pub struct Lease {
    pub index: i64,
    pub limit: i64,
    pub wait_seconds: f64,
}

impl Lease {
    pub fn record(&self) -> HostOperation {
        HostOperation { slot: self.index, limit: self.limit, wait_seconds: self.wait_seconds }
    }
}

/// The slot stays locked until this is dropped. It is not inherited by VMMs.
pub struct Slot {
    pub lease: Lease,
    holder: Option<File>,
}

impl Slot {
    pub fn with<T>(mut self, body: impl FnOnce(&Lease) -> Result<T>) -> Result<T> {
        let result = body(&self.lease);
        if let Some(file) = self.holder.take() {
            multiplet_kernel::fs::close_file(file)?;
        }
        result
    }
}

/// One slot of the host pool, for any short VM operation.
pub fn host_operation() -> Result<Slot> {
    let vm = &multiplet_config::get().vm;
    operation(Path::new(SLOT_ROOT), vm.host_operation_slots as i64, vm.slot_wait_s)
}

pub fn disk_operation() -> Result<Slot> {
    let vm = &multiplet_config::get().vm;
    operation(&Path::new(SLOT_ROOT).join("disks"), vm.disk_operation_slots as i64, vm.slot_wait_s)
}

/// First 16 hex chars of sha256(resolved path). The path's own bytes, including
/// a non-UTF-8 name.
pub fn source_key(source: &Path) -> Result<String> {
    let resolved = multiplet_kernel::fs::resolve(source)?;
    let digest = crate::vms::jail::sha256_hex(resolved.as_os_str().as_encoded_bytes());
    Ok(digest[..16].to_owned())
}

pub fn source_operation(source: &Path) -> Result<Slot> {
    let vm = &multiplet_config::get().vm;
    operation(&Path::new(SLOT_ROOT).join("sources").join(source_key(source)?), vm.source_operation_slots as i64, vm.source_wait_s)
}

fn try_lock(handle: &File) -> Result<bool> {
    match multiplet_kernel::fs::flock(handle, libc::LOCK_EX | libc::LOCK_NB) {
        Ok(()) => Ok(true),
        Err(error) if error.errno.is_some_and(|errno| errno == libc::EWOULDBLOCK || errno == libc::EAGAIN || errno == libc::EINPROGRESS || errno == libc::EALREADY) => Ok(false),
        Err(error) => Err(error),
    }
}

fn seconds_text(value: f64) -> String {
    if value.is_finite() && value.fract() == 0.0 && value.abs() < 1e15 {
        format!("{}", value as i64)
    } else {
        let text = format!("{value:.6}");
        text.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

/// Reserve one of `limit` slots under `root` (the host pool is [`SLOT_ROOT`], `vm.host_operation_slots`).
///
/// The admission lock is so only one waiter scans the pool. Concurrent workers
/// that disagree on the limit fail closed. Acquisition has a deadline.
pub fn operation(root: &Path, limit: i64, timeout: f64) -> Result<Slot> {
    let root = if root.as_os_str().is_empty() { Path::new(".") } else { root };
    if limit < 1 {
        return Err(Error::invalid("VM operation slot limit must be a positive integer"));
    }
    if timeout <= 0.0 {
        return Err(Error::invalid("VM operation slot timeout must be positive"));
    }
    let begun = multiplet_kernel::clock::monotonic();
    let deadline = begun + timeout;
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().recursive(true).mode(0o700).create(root).map_err(|e| Error::os(&e, Some(&root)))?;
    }

    let wait = || -> Result<()> {
        let remaining = deadline - multiplet_kernel::clock::monotonic();
        if remaining <= 0.0 {
            return Err(Error::control(format!(
                "Timed out after {}s waiting for a host VM-operation slot (limit {limit})",
                seconds_text(timeout)
            )));
        }
        std::thread::sleep(std::time::Duration::from_secs_f64(multiplet_config::get().vm.slot_poll_s.min(remaining)));
        Ok(())
    };

    let mut holder: Option<File> = None;
    let mut index = 0i64;
    let admission = multiplet_kernel::fs::open_append(&root.join("admission.lock"))?;
    let scan = (|| -> Result<()> {
        while !try_lock(&admission)? {
            wait()?;
        }
        let settings = root.join("limit");
        let text = limit.to_string();
        if !settings.exists() {
            fs::write(&settings, &text).map_err(|e| Error::os(&e, Some(&settings)))?;
        }
        let stored = multiplet_kernel::fs::read_text(&settings)?;
        if stored != text {
            return Err(Error::control(format!("Host VM-operation slot limit disagrees with {}", multiplet_kernel::fs::path_text(&settings))));
        }
        while holder.is_none() {
            if multiplet_kernel::clock::monotonic() >= deadline {
                wait()?;
            }
            index = 0;
            while index < limit {
                let handle = multiplet_kernel::fs::open_append(&root.join(format!("{index:04}.lock")))?;
                match try_lock(&handle) {
                    Ok(true) => {
                        holder = Some(handle);
                        break;
                    }
                    Ok(false) => multiplet_kernel::fs::close_file(handle)?,
                    Err(error) => return multiplet_kernel::fs::close_file(handle).and(Err(error)),
                }
                index += 1;
            }
            if holder.is_none() {
                wait()?;
            }
        }
        Ok(())
    })();
    if let Err(error) = multiplet_kernel::fs::close_file(admission).and(scan) {
        if let Some(file) = holder.take() {
            multiplet_kernel::fs::close_file(file)?;
        }
        return Err(error);
    }
    Ok(Slot { lease: Lease { index, limit, wait_seconds: multiplet_kernel::clock::monotonic() - begun }, holder })
}
