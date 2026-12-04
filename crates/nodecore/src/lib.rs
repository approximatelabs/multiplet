//! Core node services, projections, and runtime helpers.
pub use hostbase::doc;
pub use hostbase::{Error, JsonMap, Result, Value};
pub use hostbase::doc::{DocExt, DocMapExt};
// The control database is the store crate's; these are its modules under their old paths.
pub use store::{groupcommit, indexes, intents, phases, storage};
pub mod agent_overview;
pub mod agent_stops;
pub mod api;
pub mod apps;
pub mod archive_copy;
pub mod archives;
pub mod assets;
pub mod authority;
pub mod backends;
pub mod buildqueue;
pub mod coldstore;
pub mod control;
pub mod datasets;
pub mod deletion_fence;
pub mod erasure_check;
pub mod dialin;
pub use ::link::ed25519;
pub mod errors;
pub mod exposure;
pub mod failures;
pub mod fleet_secrets;
pub mod fleet_stats;
pub mod fleet_view;
pub mod fleetfile;
pub mod guest_files;
pub mod host_socket;
pub mod healthz;
pub mod image_validation;
pub mod imagestore;
pub mod inline_apps;
pub mod inspection;
pub mod lifecycle_authority;
pub use ::link;
pub mod memory_failures;
pub mod message_view;
pub mod model_endpoints;
pub mod model_grants;
pub mod model_stall;
pub mod presigned;
pub mod project;
pub mod recovery;
pub mod retention;
pub mod run_storage;
pub mod sealed;
pub mod telemetry;
pub mod transcript_media;
pub mod transfers;
pub mod utilization;
pub mod viewing;
pub mod vm_exec;
pub mod wake;
pub mod jobs;

mod fileio;

pub fn digest_hex(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}
pub(crate) fn statvfs(path: &std::path::Path) -> Result<libc::statvfs> {
    use std::os::unix::ffi::OsStrExt;
    let p = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| Error::value("embedded null byte"))?;
    let mut info = std::mem::MaybeUninit::uninit();
    if unsafe { libc::statvfs(p.as_ptr(), info.as_mut_ptr()) } < 0 {
        return Err(Error::last_os(Some(path)));
    }
    Ok(unsafe { info.assume_init() })
}

pub mod websocket;
pub mod workspace_index;
mod pool;
mod subprocess;
