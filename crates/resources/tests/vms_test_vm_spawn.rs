//! spawn_in with real (unprivileged) child processes. Alone in this binary: it reaps
//! "any child".

use std::fs;
use std::sync::{Arc, Mutex};
use resources::vms::lifecycle::spawn_in;

#[test]
fn test_the_vmm_runs_only_after_its_record_and_group_move() {
    let dir = tempfile::tempdir().unwrap();
    let (group, out) = (dir.path().to_path_buf(), dir.path().join("out"));
    let argv: Vec<String> = ["sh", "-c", "echo ran"].map(String::from).to_vec();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let pid;
    {
        let log = fs::File::create(&out).unwrap();
        let mut process = spawn_in(&group, &argv, &log, &mut |pid| {
            seen.lock().unwrap().push(pid);
            Ok(())
        })
        .unwrap();
        assert_eq!(process.wait(Some(10.0)).unwrap(), Some(0));
        pid = process.pid();
    }
    assert_eq!(*seen.lock().unwrap(), vec![pid]);
    assert_eq!(fs::read_to_string(group.join("cgroup.procs")).unwrap(), pid.to_string());
    assert_eq!(fs::read_to_string(&out).unwrap(), "ran\n");
    // A caller that dies before the go: the VMM never starts.
    {
        let log = fs::File::create(&out).unwrap();
        let error = match spawn_in(&group.join("missing"), &argv, &log, &mut |_| Ok(())) {
            Err(error) => error,
            Ok(_) => panic!("spawn_in into a missing group succeeded"),
        };
        assert!(error.is_os(), "{error:?}");
    }
    // Wait until the shell that got no go has
    // ended (this process's only child left; spawn_in's own reaper may get to it first, and then
    // there is no child: ECHILD).
    let mut status = 0;
    let reaped = unsafe { libc::waitpid(-1, &mut status, 0) };
    assert!(reaped > 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD));
    assert_eq!(fs::read_to_string(&out).unwrap(), "");
}
