use nodecore::storage::{LockMonitor, Store};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};

/// The writer-lock lines a scenario writes to stderr, run by `lock_scenario` in a child process.
fn logged(scenario: &str) -> Vec<String> {
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "lock_scenario", "--ignored", "--nocapture", "--test-threads=1"])
        .env("LOCK_SCENARIO", scenario)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{scenario}: {stderr}");
    let lines: Vec<String> = stderr
        .lines()
        .filter(|l| l.starts_with("writer lock:") || l.starts_with("sqlite transaction:"))
        .map(String::from)
        .collect();
    assert!(lines.iter().all(|l| l.contains("lock_latency.rs")), "{lines:?}");
    lines
}

#[test]
#[ignore]
fn lock_scenario() {
    let Ok(scenario) = std::env::var("LOCK_SCENARIO") else { return };
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path(), "").unwrap();
    match scenario.as_str() {
        "slow transaction" => {
            let monitor = LockMonitor::new(1., 0., false);
            store.connect_with(&monitor, |db| db.first("SELECT 1", &[]).map(|_| ())).unwrap();
        }
        "long hold" => {
            let monitor = LockMonitor::new(0., 1., false);
            store.locked_with(&monitor, || Ok(monitor.watchdog_tick())).unwrap();
        }
        "backoff" => {
            let monitor = LockMonitor::new(0.02, 1., false);
            store
                .locked_with(&monitor, || {
                    let begun = Instant::now();
                    while begun.elapsed() < Duration::from_millis(500) {
                        monitor.watchdog_tick();
                        std::thread::yield_now();
                    }
                    Ok(())
                })
                .unwrap();
        }
        "wait" => {
            let monitor = LockMonitor::new(0., 1., false);
            let (holding, held) = mpsc::channel();
            std::thread::scope(|s| {
                std::thread::Builder::new()
                    .name("Thread-1 (holder)".into())
                    .spawn_scoped(s, || {
                        store
                            .locked_with(&monitor, || {
                                holding.send(()).unwrap();
                                while monitor.waiting() == 0 {
                                    std::thread::yield_now();
                                }
                                Ok(())
                            })
                            .unwrap()
                    })
                    .unwrap();
                held.recv().unwrap();
                store.locked_with(&monitor, || Ok(())).unwrap();
            });
        }
        "short holds" => {
            let monitor = LockMonitor::new(1., 1., false);
            store.locked_with(&monitor, || Ok(())).unwrap();
            store.connect_with(&monitor, |db| db.first("SELECT 1", &[]).map(|_| ())).unwrap();
        }
        other => panic!("no scenario {other}"),
    }
}

#[test]
fn test_slow_transaction_is_named() {
    let log = logged("slow transaction");
    assert_eq!(log.len(), 1, "{log:?}");
    assert!(log[0].starts_with("sqlite transaction:") && log[0].contains(" took "));
}
#[test]
fn test_long_hold_is_named_while_held_and_on_release() {
    let log: Vec<_> = logged("long hold").into_iter().filter(|l| !l.contains(" waited ")).collect();
    assert_eq!(log.len(), 2, "{log:?}");
    assert!(log[0].contains("holding for") && log[0].contains("since"));
    assert!(log[1].contains(" held "));
}
#[test]
fn watchdog_backoff() {
    // A hold over 0.02s is named at 0.02s, 0.08s and 0.32s of a 0.5s hold: never more often.
    let log = logged("backoff");
    let holding = log.iter().filter(|l| l.contains("holding for")).count();
    assert!((1..=3).contains(&holding), "{log:?}");
    assert!(log.last().unwrap().contains(" held "));
}
#[test]
fn test_wait_names_the_waiter_site_and_the_last_holder() {
    let log = logged("wait");
    let waited: Vec<_> = log.iter().filter(|l| l.contains(" waited ") && l.contains("by Thread-1")).collect();
    assert_eq!(waited.len(), 1, "{log:?}");
    assert!(waited[0].contains("last held in this process by Thread-1 (holder) (pid "));
}
#[test]
fn test_short_holds_are_silent() {
    assert_eq!(logged("short holds"), Vec::<String>::new());
}

/// Whether the thread `tid` of this process is asleep (blocked), from /proc.
fn asleep(tid: i32) -> bool {
    let stat = std::fs::read_to_string(format!("/proc/self/task/{tid}/stat")).unwrap_or_default();
    stat.rsplit_once(") ").is_some_and(|(_, rest)| rest.starts_with('S'))
}

/// The rule: a reconciler that finds an ordinary request counted as waiting yields to it
/// (for up to LOCK_YIELD_S of its own wait), so the request takes the lock first.
#[test]
fn test_a_waiting_request_thread_goes_before_the_reconciler() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::new(temp.path(), "").unwrap();
    let monitor = LockMonitor::new(1., 1., false);
    let order = Mutex::new(vec![]);
    let reconciler = AtomicI32::new(0);
    std::thread::scope(|s| {
        let held = store.writer_with(&monitor).unwrap();
        let take = |name: &'static str| {
            let (store, monitor, order, reconciler) = (&store, &monitor, &order, &reconciler);
            std::thread::Builder::new()
                .name(name.into())
                .spawn_scoped(s, move || {
                    reconciler.store(unsafe { libc::gettid() }, Ordering::SeqCst);
                    store.locked_with(monitor, || Ok(order.lock().unwrap().push(name))).unwrap()
                })
                .unwrap()
        };
        take("request");
        while monitor.waiting() == 0 {
            std::thread::yield_now();
        }
        reconciler.store(0, Ordering::SeqCst);
        take("Thread-9 (reconcile)");
        // Release only once the reconciler is blocked waiting its turn.
        loop {
            let tid = reconciler.load(Ordering::SeqCst);
            if tid != 0 && asleep(tid) {
                break;
            }
            std::thread::yield_now();
        }
        // The request polls with a growing pause (up to 100ms) by now; a reconciler that did not
        // yield would take the lock in that pause. The outcome does not depend on this wait.
        std::thread::sleep(Duration::from_millis(200));
        held.release().unwrap();
    });
    assert_eq!(*order.lock().unwrap(), ["request", "Thread-9 (reconcile)"]);
}
