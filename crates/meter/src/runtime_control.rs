//! Pausing a fleet's run: Multiplet's record of the request (`agents/control/pause.json`,
//! read by the node's own checks) and the run's close (contract 9, its control socket).

use std::path::Path;


use crate::errors::{Error, Result};
use multiplet_kernel::fs::{atomic_json, read};

/// Caller holds authority.gate. Running calls get `harness.close_grace_s` to finish, then the
/// run cancels them and exits. A run that is not running has nothing to close.
pub fn request_pause(work: &Path) -> Result<()> {
    let path = work.join("agents/control/pause.json");
    match read::<std::collections::BTreeMap<String, serde::de::IgnoredAny>>(&path) {
        Ok(Some(fields)) if fields.is_empty() => {}
        Ok(_) => atomic_json(&path, &std::collections::BTreeMap::<String, ()>::new())?,
        Err(error) if !error.is_os() => atomic_json(&path, &std::collections::BTreeMap::<String, ()>::new())?,
        Err(error) => return Err(error),
    }
    // The run's launcher shares its socket with the workspace's owner (the node's service),
    // so the controller publishing a stop closes the run itself.
    let socket = work.join(multiplet_kernel::affordance_control::SOCKET);
    match multiplet_kernel::affordance_control::close(&socket, (multiplet_config::get().harness.close_grace_s * 1000.0) as u64) {
        Ok(_) => Ok(()),
        // A run whose launcher never shared its socket (one started before the node's service
        // was given it): the node cannot ask it to close. The stop goes on all the same; the
        // host ends the run when it stops the fleet's machines.
        Err(e) if matches!(e.errno, Some(libc::EACCES | libc::EPERM)) => {
            eprintln!("stop: the run at {} cannot be asked to close ({}); the host's stop ends it", socket.display(), e.message);
            Ok(())
        }
        Err(e) => Err(Error::control(format!("closing the run at {}: {}", socket.display(), e.message))),
    }
}

#[cfg(test)]
mod unshared_socket {
    use std::os::unix::fs::PermissionsExt as _;

    /// A stop must not fail because the node may not open the run's socket.
    #[test]
    fn a_stop_goes_on_when_the_runs_socket_is_not_shared() {
        // root may open any socket, so the case cannot be made as root
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join(multiplet_kernel::affordance_control::SOCKET);
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0)).unwrap();
        super::request_pause(dir.path()).unwrap();
        assert!(dir.path().join("agents/control/pause.json").exists());
    }

    /// A repeated stop finds the drain request already published and leaves it as it is.
    #[test]
    fn repeated_stops_publish_the_same_drain_request() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("agents/control/pause.json");
        std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
        std::fs::write(&marker, r#"{"mode":"fast"}"#).unwrap();
        super::request_pause(dir.path()).unwrap();
        let published = std::time::UNIX_EPOCH + std::time::Duration::from_millis(1000500);
        std::fs::File::open(&marker).unwrap().set_modified(published).unwrap();
        super::request_pause(dir.path()).unwrap();
        let written: serde_json::Value = serde_json::from_slice(&std::fs::read(&marker).unwrap()).unwrap();
        assert_eq!(written, serde_json::json!({}));
        assert_eq!(std::fs::metadata(&marker).unwrap().modified().unwrap(), published);
    }
}
