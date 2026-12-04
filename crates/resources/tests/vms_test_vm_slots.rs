//! Slot pools on temp directories, across threads and real processes.

#[path = "vms_common/mod.rs"] mod common;

#[path="vms_common/child.rs"]
mod child;
use child::{readable,wait_exit,wait_ready};
use common::*;
use std::fs;
use std::io::{ Read, Seek, SeekFrom, Write};
use std::os::unix::io::{AsRawFd};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};
use resources::vms::slots;

/// The three counters the fleet processes share:
/// [active, peak, done] in a file, changed under an flock.
fn counters(path: &Path, change: impl FnOnce(&mut [i32; 3])) -> [i32; 3] {
    let mut file = fs::OpenOptions::new().read(true).write(true).open(path).unwrap();
    assert_eq!(unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) }, 0);
    let mut raw = [0u8; 12];
    file.read_exact(&mut raw).unwrap();
    let mut values = [0i32; 3];
    for (i, value) in values.iter_mut().enumerate() {
        *value = i32::from_le_bytes(raw[i * 4..i * 4 + 4].try_into().unwrap());
    }
    change(&mut values);
    file.seek(SeekFrom::Start(0)).unwrap();
    file.write_all(&values.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>()).unwrap();
    values
}

fn helper(name: &str, env: &[(&str, &Path)]) -> Child {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", name, "--ignored", "--nocapture", "--test-threads=1"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    for (key, value) in env {
        command.env(key, value);
    }
    command.spawn().unwrap()
}

/// _concurrent_fleet(root, counters, counter_lock, ready, go)
#[test]
#[ignore = "helper: a fleet process of test_bounds_multiple_threads_across_fleet_processes"]
fn helper_concurrent_fleet() {
    let (Ok(root), Ok(shared)) = (std::env::var("VMS_TEST_SLOT_ROOT"), std::env::var("VMS_TEST_SLOT_COUNTERS")) else { return };
    let (root, shared) = (Path::new(&root), Path::new(&shared));
    let go = Arc::new(std::sync::Barrier::new(5));
    std::thread::scope(|scope| {
        for _ in 0..4 {
            let go = go.clone();
            scope.spawn(move || {
                go.wait();
                let _slot = slots::operation(root, 2, 5.0).unwrap();
                let state = counters(shared, |c| {
                    c[0] += 1;
                    c[1] = c[1].max(c[0]);
                });
                // Make the peak observable even if all contenders lose the first
                // admission race and sleep longer than the fixture's 40 ms hold.
                if state[2] == 0 {
                    let mut overlap = fs::OpenOptions::new().read(true).write(true)
                        .open(shared.with_file_name("overlap")).unwrap();
                    if state[0] == 1 {
                        readable(overlap.as_raw_fd(), Instant::now() + Duration::from_secs(5));
                        overlap.read_exact(&mut [0u8]).unwrap();
                    } else if state[0] == 2 {
                        overlap.write_all(b"2").unwrap();
                    }
                }
                std::thread::sleep(Duration::from_secs_f64(0.04));
                counters(shared, |c| {
                    c[0] -= 1;
                    c[2] += 1;
                });
            });
        }
        println!("ready");
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).unwrap(); // go.wait(5)
        go.wait();
    });
}

/// _hold_until_killed(root, ready)
#[test]
#[ignore = "helper: the process killed by test_process_death_releases_slot_without_cleanup"]
fn helper_hold_until_killed() {
    let Ok(root) = std::env::var("VMS_TEST_SLOT_HOLD") else { return };
    let _slot = slots::operation(Path::new(&root), 1, multiplet_config::get().vm.slot_wait_s).unwrap();
    println!("ready");
    std::thread::sleep(Duration::from_secs(60)); // killed long before
}

#[test]
fn test_bounds_multiple_threads_across_fleet_processes() {
    let dir = tempdir();
    let directory = resolved(&dir);
    let shared = directory.join("counters");
    fs::write(&shared, [0u8; 12]).unwrap();
    use std::os::unix::ffi::OsStrExt;
    let fifo = std::ffi::CString::new(directory.join("overlap").as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe {libc::mkfifo(fifo.as_ptr(),0o600)},0);
    // Keep the FIFO alive if the signalling worker is scheduled first.
    let _overlap = fs::OpenOptions::new().read(true).write(true).open(directory.join("overlap")).unwrap();
    let root = directory.join("pool");
    let mut processes: Vec<Child> = (0..3).map(|_| helper("helper_concurrent_fleet", &[("VMS_TEST_SLOT_ROOT", &root), ("VMS_TEST_SLOT_COUNTERS", &shared)])).collect();
    let checked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        for child in &mut processes { wait_ready(child); }
        for process in processes.iter_mut() {
            process.stdin.take().unwrap().write_all(b"go\n").unwrap();
        }
        for process in processes.iter_mut() {
            assert!(wait_exit(process,10).success());
        }
        assert_eq!(counters(&shared, |_| {}), [0, 2, 12]);
    }));
    for process in processes.iter_mut() {
        let _ = process.kill();
        let _ = process.try_wait().unwrap().unwrap_or_else(||wait_exit(process,5));
    }
    checked.unwrap();
}

#[test]
fn test_process_death_releases_slot_without_cleanup() {
    let dir = tempdir();
    let directory = resolved(&dir);
    let mut process = helper("helper_hold_until_killed", &[("VMS_TEST_SLOT_HOLD", &directory)]);
    wait_ready(&mut process);
    process.kill().unwrap(); // our own child, by its handle
    wait_exit(&mut process,5);
    let slot = slots::operation(&directory, 1, 1.0).unwrap();
    assert_eq!(slot.lease.index, 0);
}

#[test]
fn test_timeout_sleeps_and_exception_releases_slot() {
    let dir = tempdir();
    let directory = resolved(&dir);
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _held = slots::operation(&directory, 1, multiplet_config::get().vm.slot_wait_s).unwrap();
        let begun = Instant::now();
        let error = match slots::operation(&directory, 1, 0.15) {
            Err(error) => error,
            Ok(_) => panic!("acquired a full pool"),
        };
        assert_eq!(class_of(&error), "ControlError");
        assert!(error.message.contains("waiting for a host VM-operation slot"), "{error}");
        assert!(begun.elapsed().as_secs_f64() >= 0.14);
        panic!("caller failed")
    }));
    assert_eq!(outcome.unwrap_err().downcast_ref::<&str>(), Some(&"caller failed"));
    slots::operation(&directory, 1, 1.0).unwrap();
}

#[test]
fn test_queue_delay_is_recorded_separately() {
    let dir = tempdir();
    let directory = resolved(&dir);
    let value = std::thread::scope(|scope| {
        let begun = Arc::new(std::sync::Barrier::new(2));
        let held = slots::operation(&directory, 1, multiplet_config::get().vm.slot_wait_s).unwrap();
        let (started, directory) = (begun.clone(), &directory);
        let queued = scope.spawn(move || {
            started.wait();
            serde_json::to_value(slots::operation(directory, 1, 2.0).unwrap().lease.record()).unwrap()
        });
        begun.wait();
        std::thread::sleep(Duration::from_secs_f64(0.15));
        drop(held);
        queued.join().unwrap()
    });
    assert!(value["wait_seconds"].as_f64().unwrap() >= 0.1);
    assert_eq!(value["limit"], 1);
}

#[test]
fn test_mismatched_limits_fail_closed() {
    let dir = tempdir();
    let directory = resolved(&dir);
    drop(slots::operation(&directory, 1, multiplet_config::get().vm.slot_wait_s).unwrap());
    let error = match slots::operation(&directory, 2, multiplet_config::get().vm.slot_wait_s) {
        Err(error) => error,
        Ok(_) => panic!("inconsistent limits accepted"),
    };
    assert_eq!(class_of(&error), "ControlError");
    assert!(error.message.contains("slot limit disagrees"), "{error}");
}

