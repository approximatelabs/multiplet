//! The service loop, and a balloon move as the VMM receives it.

mod memreclaim_common;

use std::sync::{Arc, Mutex};

use memreclaim_common::*;
use driver::memreclaim::*;

// Starting the service binds the config store for the whole process.
static SERVICE_LOOP_TEST: Mutex<()> = Mutex::new(());

#[test]
fn run_forever_takes_the_lock_and_makes_a_pass_per_wake_up() {
    let _service = lock(&SERVICE_LOOP_TEST);
    let tmp = Tmp::new();
    let env = env(tmp.path(), Arc::default());
    write(&tmp.path().join("meminfo"), &format!("MemAvailable: {} kB\n", 50000 * 1024));
    let config = tmp.path().join("platform.json");
    let host = tmp.path().join("host");
    let control = tmp.path().join("control");
    let store = multiplet_config::store::Store::of_node(&control);
    store.set(&[("reclaim.interval_s", serde_json::json!(1))], "test", "").unwrap();
    write(&config, &serde_json::json!({"hostRoot": host, "controlRoot": control}).to_string());
    let mut passes = 0;
    run_while(&config, env.clone(), &mut || {
        passes += 1;
        if passes == 1 {
            // A separate open of the same lock must fail while the loop holds it.
            let error = run_while(&config, env.clone(), &mut || panic!("second loop acquired lock")).unwrap_err();
            assert_eq!(error.errno, Some(libc::EWOULDBLOCK));
        }
        passes <= 2
    })
    .unwrap();

    let state = read_json(&host.join("memreclaim/state.json"));
    assert_eq!(state["short_mib"], serde_json::json!(0.0));
    // The lock is released on exit.
    run_while(&config, env.clone(), &mut || false).unwrap();

    // A disabled loop still waits without writing state.
    let disabled_host = tmp.path().join("off");
    let disabled = tmp.path().join("disabled.json");
    store.set(&[("reclaim.enabled", serde_json::json!(false))], "test", "").unwrap();
    write(&disabled, &serde_json::json!({"hostRoot": disabled_host, "controlRoot": control}).to_string());
    let mut once = true;
    run_while(&disabled, env, &mut || std::mem::take(&mut once)).unwrap();
    assert!(!disabled_host.join("memreclaim/state.json").exists());
}

#[test]
fn a_failed_pass_does_not_end_the_loop() {
    let _service = lock(&SERVICE_LOOP_TEST);
    let tmp = Tmp::new();
    let env = env(tmp.path(), Arc::default()); // no meminfo: every pass fails
    let control = tmp.path().join("control");
    multiplet_config::store::Store::of_node(&control).set(&[("reclaim.interval_s", serde_json::json!(1))], "test", "").unwrap();
    let config = tmp.path().join("platform.json");
    write(&config, &serde_json::json!({"hostRoot": tmp.path().join("host"), "controlRoot": control}).to_string());
    let mut passes = 0;
    run_while(&config, env, &mut || {
        passes += 1;
        passes <= 2
    })
    .unwrap();
    assert_eq!(passes, 3);
    assert!(!tmp.path().join("host/memreclaim/state.json").exists());
}

/// An unmanaged fleet's balloon move is one PATCH on the VMM's API socket.
#[test]
fn a_balloon_move_is_one_request_to_the_vmm() {
    let tmp = Tmp::new();
    let socket = tmp.path().join("api.sock");
    let vmm = guest(&socket);
    let mut v = VMView::new("u1", "vm-0", 256, 1024);
    v.work = Some(tmp.path().join("projects/f"));
    v.socket = Some(socket);
    set_balloon(&env(tmp.path(), Arc::default()), &v, 128).unwrap();
    assert_eq!(*lock(&vmm.requests), [r#"PATCH /balloon {"amount_mib":128}"#]);
}
