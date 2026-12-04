//! The collector of finished host jobs (`nodecore::jobs`): an older host that refuses
//! `await` is asked once and never again, and a thousand pending jobs cost one thread and
//! one host connection, all woken when they end.
use hostbase::doc::Value;
use hostbase::doc::DocExt as _;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// A host on `socket`, each connection on a thread of its own, answering with `answer`;
/// the connections open now and the requests seen.
fn host(socket: &Path, answer: impl Fn(&Value) -> Value + Send + Sync + 'static) -> (Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let listener = std::os::unix::net::UnixListener::bind(socket).unwrap();
    let (open, seen, answer) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)), Arc::new(answer));
    let (o, s) = (open.clone(), seen.clone());
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let (open, seen, answer) = (o.clone(), s.clone(), answer.clone());
            open.fetch_add(1, SeqCst);
            std::thread::spawn(move || {
                let _ = nodecore::host_socket::serve_connection(client.unwrap(), Path::new("/nonexistent"), |_| unreachable!(), |request| {
                    seen.fetch_add(1, SeqCst);
                    Ok(answer(request))
                });
                open.fetch_sub(1, SeqCst);
            });
        }
    });
    (open, seen)
}

fn threads() -> usize {
    std::fs::read_dir("/proc/self/task").unwrap().count()
}

#[test]
fn an_older_host_that_refuses_await_is_asked_once() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("control.sock");
    let (_, seen) = host(&socket, |_| serde_json::json!({"error" : "invalid driver protocol"}));
    for i in 0..50 {
        nodecore::jobs::watch(&socket, dir.path(), &format!("op-{i}"), &format!("fleet-{i}"));
    }
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(seen.load(SeqCst), 1, "asked once, then never again");
    assert_eq!(nodecore::jobs::watching(&socket), None);
    nodecore::jobs::watch(&socket, dir.path(), "op-late", "fleet-late");
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(seen.load(SeqCst), 1);
    assert!(nodecore::wake::take_fleets(dir.path()).is_empty(), "nothing is woken: the full pass collects");
}

#[test]
fn a_thousand_pending_jobs_use_one_thread_and_one_connection() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("control.sock");
    let ended: Arc<(Mutex<Vec<String>>, Condvar)> = Arc::default();
    let log = ended.clone();
    let before = threads();
    let (open, seen) = host(&socket, move |request| {
        let (ids, landed) = &*log;
        let after = request.item("after").unwrap().number().unwrap();
        let ids = ids.lock().unwrap();
        if after < 0.0 {
            return serde_json::json!({"ended" : Value::list(), "next" : ids.len() as i64});
        }
        let wait = Duration::from_secs_f64(request.item("wait_s").unwrap().number().unwrap());
        let (ids, _) = landed.wait_timeout_while(ids, wait, |ids| ids.len() <= after as usize).unwrap();
        let fresh: Vec<Value> = ids[after as usize..].iter().map(|id| Value::String(id.as_str().into())).collect();
        serde_json::json!({"ended" : Value::Array(fresh), "next" : ids.len() as i64})
    });
    let jobs = 1000;
    for i in 0..jobs {
        nodecore::jobs::watch(&socket, dir.path(), &format!("op-{i}"), &format!("fleet-{i}"));
    }
    std::thread::sleep(Duration::from_millis(500));
    let (threads_now, connections, requests) = (threads() - before, open.load(SeqCst), seen.load(SeqCst));
    println!("{jobs} pending jobs: {threads_now} threads added (collector and host), {connections} host connection(s), {requests} requests");
    assert_eq!(nodecore::jobs::watching(&socket), Some(jobs));
    assert!(threads_now <= 6 && connections <= 1 && requests <= 3, "{threads_now} threads, {connections} connections, {requests} requests");
    // every job ends at once: every fleet is woken, in one or two answers
    let started = Instant::now();
    ended.0.lock().unwrap().extend((0..jobs).map(|i| format!("op-{i}")));
    ended.1.notify_all();
    let mut woken = std::collections::BTreeSet::new();
    while woken.len() < jobs {
        assert!(started.elapsed() < Duration::from_secs(10), "{} of {jobs} woken", woken.len());
        woken.extend(nodecore::wake::take_fleets(dir.path()));
        std::thread::sleep(Duration::from_millis(5));
    }
    println!("all {jobs} fleets woken {:.1} ms after their jobs ended", started.elapsed().as_secs_f64() * 1e3);
    assert_eq!(nodecore::jobs::watching(&socket), Some(0));
}
