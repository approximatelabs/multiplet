//! A fleet's requests while other fleets on the node change, on a real node state
//! (`support/state.rs`) with the host service standing in on its socket: a create and its
//! placement while another fleet's stop is held at the host and a third fleet is deleted,
//! two creates at once, a read of a fleet while it stops, and the list of 40 fleets.
//!
//! The tests assert order and independence (the request completes while the other
//! fleet's stop is still held at a gate the test controls) and what each request commits
//! to the database (its commits and bytes, read from the write-ahead log). The measured
//! times are printed (`--nocapture`), never asserted: this machine's load is not the node's.
#[path = "support/lane.rs"]
mod lane;
#[path = "support/state.rs"]
mod state;
use serde_json::{json, Value};
use state::{serial, TestNode};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Host stops wait here while the test holds it closed.
#[derive(Default)]
struct Gate {
    state: Mutex<(bool, usize)>, // (closed, stops held)
    changed: Condvar,
}
impl Gate {
    fn close(&self) {
        self.state.lock().unwrap().0 = true;
    }
    fn open(&self) {
        self.state.lock().unwrap().0 = false;
        self.changed.notify_all();
    }
    fn closed(&self) -> bool {
        self.state.lock().unwrap().0
    }
    /// A host stop: held while the gate is closed.
    fn pass(&self) {
        let mut s = self.state.lock().unwrap();
        s.1 += 1;
        self.changed.notify_all();
        while s.0 {
            s = self.changed.wait(s).unwrap();
        }
        s.1 -= 1;
    }
    /// Until a host stop is held at the gate.
    fn held(&self) {
        let deadline = Instant::now() + Duration::from_secs(120);
        let mut s = self.state.lock().unwrap();
        while s.1 == 0 {
            assert!(Instant::now() < deadline, "no stop reached the host");
            s = self.changed.wait_timeout(s, Duration::from_millis(50)).unwrap().0;
        }
    }
}

/// A node whose host holds stops at `gate` and deletes a fleet's folder when asked.
fn node(gate: &Arc<Gate>) -> TestNode {
    node_holding(gate, "stop")
}

/// `node` whose host holds the host operation `held` (`stop`, `start`) at `gate`.
fn node_holding(gate: &Arc<Gate>, held: &'static str) -> TestNode {
    host_holding(gate, held, true)
}

/// `node_holding` whose host beats the meter's heartbeat (`heartbeat`) or does not.
fn host_holding(gate: &Arc<Gate>, held: &'static str, heartbeat: bool) -> TestNode {
    let gate = gate.clone();
    let node = TestNode::with_platform(json!({"capacity": {"cpu": 2048, "memoryMiB": 2097152, "vms": 2048}}));
    let control = node.root.clone();
    let answer = move |request: &Value| {
        match (request["operation"].as_str(), request["action"].as_str()) {
            (Some(operation), _) if operation == held => {
                gate.pass();
                None
            }
            (Some("storage"), Some("forget")) => {
                let work = control.join("projects").join(request["fleet"].as_str().unwrap());
                Some(if request["dry_run"] == true {
                    node::forget::files(&work).map(|(files, bytes)| json!({"uid": request["uid"], "files": files, "bytes": bytes,
                        "records": {}, "record_bytes": 0, "former": []}))
                } else {
                    node::forget::remove(&work).map(|_| {
                        let _ = multiplet_meter::effects::fleets::erase(&control, request["fleet"].as_str().unwrap(), false);
                        json!({"forgotten": true, "former": []})
                    })
                })
            }
            (Some("storage"), Some("verify-forget")) => Some(Ok(json!({"clean": true, "remaining": []}))),
            _ => None,
        }
    };
    if heartbeat { node.with_fleet_host_answering(answer) } else { node.with_fleet_host_without_heartbeat(answer) }
}

fn fleet_id(n: u8) -> String {
    format!("0190aaaa-0000-7000-8000-0000000000{n:02x}")
}

fn rid(kind: u8, n: u8) -> String {
    format!("0190bbbb-0000-7000-8000-00000000{kind:02x}{n:02x}")
}

fn ms(s: f64) -> String {
    format!("{:.0} ms", s * 1e3)
}

/// What a request committed to the node's database: its commits and the bytes they wrote.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Committed {
    commits: usize,
    bytes: usize,
    /// The bytes of the largest of them.
    largest: usize,
    seconds: f64,
}

/// `f` timed, with the commits it made: the write-ahead log is emptied first, then its
/// frames are read back (each frame one page; a commit's last frame names the database size).
fn committed<T>(node: &TestNode, f: impl FnOnce() -> T) -> (T, Committed) {
    let db = rusqlite::Connection::open(node.root.join("control.sqlite")).unwrap();
    db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(())).unwrap();
    let started = Instant::now();
    let out = f();
    let seconds = started.elapsed().as_secs_f64();
    let wal = std::fs::read(node.root.join("control.sqlite-wal")).unwrap_or_default();
    let (mut commits, mut bytes, mut largest, mut open) = (0, 0, 0, 0);
    if wal.len() >= 32 {
        let word = |at: usize| u32::from_be_bytes(wal[at..at + 4].try_into().unwrap());
        let (page, salts) = (word(8) as usize, (word(16), word(20)));
        let mut at = 32;
        while at + 24 + page <= wal.len() && (word(at + 8), word(at + 12)) == salts {
            bytes += page;
            open += page;
            if word(at + 4) != 0 {
                commits += 1;
                largest = largest.max(open);
                open = 0;
            }
            at += 24 + page;
        }
    }
    (out, Committed { commits, bytes, largest, seconds })
}

fn print(what: &str, c: Committed) {
    println!("{what}: {}, {} commits, {} KB (the largest {} KB)", ms(c.seconds), c.commits, c.bytes / 1024, c.largest / 1024);
}

fn create_body(n: u8, agents: u64) -> Value {
    json!({"request_id": rid(1, n), "fleet_id": fleet_id(n), "lifetime_s": 600, "spec": state::fleet_file(agents), "placement": 1})
}

/// `POST /fleets` with placement epoch 1, then `POST /fleets/{id}/placement`.
fn create_placed(node: &TestNode, n: u8, agents: u64) -> (Committed, Committed) {
    let ((status, v), create) = committed(node, || node.post("/fleets", &create_body(n, agents)));
    assert_eq!(status, 202, "{v}");
    let ((status, v), placement) = committed(node, || node.post(&format!("/fleets/{}/placement", fleet_id(n)), &json!({"placement": 1})));
    assert_eq!(status, 200, "{v}");
    (create, placement)
}

fn stop(node: &TestNode, n: u8) {
    let body = json!({"op": "stop", "args": {"reason": "requested"}, "request_id": rid(2, n)});
    let (status, v) = node.post(&format!("/fleets/{}/operations", fleet_id(n)), &body);
    assert!(status == 200 || status == 202, "{v}");
}

fn delete(node: &TestNode, n: u8) -> (u16, Value) {
    let path = format!("/fleets/{}", fleet_id(n));
    let (status, v, _) = node.send("DELETE", &path, "dry_run=1", None);
    assert_eq!(status, 200, "{v}");
    let (status, v, _) = node.send("DELETE", &path, "", None);
    (status, v)
}

fn phase(node: &TestNode, n: u8) -> Value {
    node.get(&format!("/fleets/{}", fleet_id(n))).1["phase"].clone()
}

/// The node's reconciler turn on a thread named as the node's lifecycle thread.
fn reconciler<'s>(scope: &'s std::thread::Scope<'s, '_>, node: &'s TestNode) -> std::thread::ScopedJoinHandle<'s, ()> {
    std::thread::Builder::new().name("Thread (lifecycle)".into()).spawn_scoped(scope, move || node.tick()).unwrap()
}

#[test]
fn a_create_and_its_placement_complete_while_another_fleets_stop_and_a_delete_are_in_flight() {
    let _turn = serial();
    let gate = Arc::new(Gate::default());
    let node = node(&gate);
    // A runs; C ran and stopped (to be deleted).
    for n in [1, 3] {
        node.create_fleet(n, 1);
        node.run(&fleet_id(n));
    }
    stop(&node, 3);
    node.tick();
    assert_eq!(phase(&node, 3), "stopped");
    let (create, placement) = create_placed(&node, 9, 1);
    print("quiet: POST /fleets", create);
    print("quiet: POST /fleets/{id}/placement", placement);

    gate.close();
    stop(&node, 1);
    std::thread::scope(|s| {
        let lane = reconciler(s, &node);
        gate.held();
        // (Commits are counted on a quiet node: here the log holds every request's.)
        let deleting = s.spawn(|| delete(&node, 3));
        let started = Instant::now();
        assert_eq!(node.post("/fleets", &create_body(2, 1)).0, 202);
        let created = started.elapsed().as_secs_f64();
        assert_eq!(node.post(&format!("/fleets/{}/placement", fleet_id(2)), &json!({"placement": 1})).0, 200);
        let placed = started.elapsed().as_secs_f64() - created;
        assert!(gate.closed(), "the create waited for the other fleet's stop");
        println!("another fleet stopping, one deleting: POST /fleets {}, POST /fleets/{{id}}/placement {}", ms(created), ms(placed));
        let (status, v) = deleting.join().unwrap();
        assert_eq!((status, &v["error"]["code"]), (409, &json!("verification_pending")), "{v}");
        gate.open();
        lane.join().unwrap();
    });
    let (status, v) = lane::after_lane(&node.root, || delete(&node, 3));
    assert_eq!(status, 200, "{v}");
}

#[test]
fn two_creates_at_once_do_not_wait_for_each_other() {
    let _turn = serial();
    let gate = Arc::new(Gate::default());
    let node = node(&gate);
    create_placed(&node, 9, 1); // the node's first create (caches, indexes) out of the way
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|s| {
        for n in [1, 2] {
            let (node, barrier) = (&node, &barrier);
            s.spawn(move || {
                barrier.wait();
                let started = Instant::now();
                let body = create_body(n, 1);
                assert_eq!(node.post("/fleets", &body).0, 202);
                let created = started.elapsed().as_secs_f64();
                assert_eq!(node.post(&format!("/fleets/{}/placement", fleet_id(n)), &json!({"placement": 1})).0, 200);
                println!("create {n} of two at once: POST /fleets {}, with its placement {}", ms(created), ms(started.elapsed().as_secs_f64()));
            });
        }
    });
}

#[test]
fn a_fleet_is_read_while_it_stops_and_a_read_commits_nothing() {
    let _turn = serial();
    let gate = Arc::new(Gate::default());
    let node = node(&gate);
    node.create_fleet(1, 1);
    node.run(&fleet_id(1));
    let read = || node.get(&format!("/fleets/{}", fleet_id(1)));
    let (_, quiet) = committed(&node, read);
    print("quiet: GET /fleets/{id}", quiet);
    gate.close();
    stop(&node, 1);
    std::thread::scope(|s| {
        let lane = reconciler(s, &node);
        gate.held();
        let ((status, v), stopping) = committed(&node, read);
        assert_eq!(status, 200, "{v}");
        assert!(gate.closed(), "the read waited for the fleet's stop");
        print("while it stops: GET /fleets/{id}", stopping);
        assert_eq!((quiet.commits, stopping.commits), (0, 0));
        gate.open();
        lane.join().unwrap();
    });
}

#[test]
fn a_list_of_forty_fleets_commits_nothing() {
    let _turn = serial();
    let gate = Arc::new(Gate::default());
    let node = node(&gate);
    for n in 1..=40 {
        node.create_fleet(n, 1);
    }
    let ((status, v), list) = committed(&node, || node.get("/fleets"));
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["items"].as_array().map(Vec::len), Some(40), "{v}");
    print("GET /fleets with 40 fleets", list);
    assert_eq!(list.commits, 0);
}

/// What each lifecycle request of a 512-agent fleet commits.
#[test]
fn what_a_large_fleets_create_placement_stop_and_delete_commit() {
    let _turn = serial();
    let gate = Arc::new(Gate::default());
    let node = node(&gate);
    let (create, placement) = create_placed(&node, 1, 512);
    print("512 agents: POST /fleets", create);
    print("512 agents: POST /fleets/{id}/placement", placement);
    node.run(&fleet_id(1));
    let (_, stop_request) = committed(&node, || stop(&node, 1));
    print("512 agents: POST stop", stop_request);
    let (_, stopping) = committed(&node, || node.tick());
    print("512 agents: the stop's reconciler turn", stopping);
    assert_eq!(phase(&node, 1), "stopped");
    // The fleets row names its revision instead of carrying the 85 KB document, so an
    // update of it (status, generation, times) writes the row's page and an index's, not
    // the document again. The stop wrote 1,056 KB in 15 commits, its largest 268 KB, when
    // each of its three updates of the row rewrote the document.
    let db = rusqlite::Connection::open(node.root.join("control.sqlite")).unwrap();
    assert_eq!(db.query_row("SELECT count(*) FROM pragma_table_info('fleets') WHERE name='spec'", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
    let (_, update) = committed(&node, || {
        db.execute("UPDATE fleets SET updated=updated+1,status_note='noted',error='noted' WHERE name=?", [fleet_id(1)]).unwrap()
    });
    assert!(update.commits == 1 && update.bytes <= 8 * 1024, "an update of the fleets row: {update:?}");
    let stop_bytes = stop_request.bytes + stopping.bytes;
    assert!(stop_request.largest <= 96 * 1024 && stopping.largest <= 128 * 1024 && stop_bytes <= 480 * 1024,
            "the stop: {stop_request:?}, its turn: {stopping:?}");
    let ((status, v), deleted) = committed(&node, || delete(&node, 1));
    assert_eq!((status, &v["error"]["code"]), (409, &json!("verification_pending")), "{v}");
    print("512 agents: DELETE (its dry run, then the delete)", deleted);
    // The erasure runs on the lane (its commits are not counted: the verification truncates the WAL).
    let (status, v) = lane::after_lane(&node.root, || delete(&node, 1));
    assert_eq!(status, 200, "{v}");
    // Each request is a handful of commits: one per transaction, not one per statement.
    let counts = [create, placement, stop_request, stopping, deleted].map(|c| c.commits);
    assert!(counts[0] <= 4 && counts[1] <= 2 && counts[2] <= 5 && counts[3] <= 7 && counts[4] <= 1, "create, placement, stop, its turn, delete: {counts:?}");
}

/// What `f` opened under `dir` (the files and directories of its tree, each directory
/// watched), as inotify reports the opens: `f`'s result and their number.
fn opened_under<T>(dir: &std::path::Path, f: impl FnOnce() -> T) -> (T, usize) {
    use std::os::unix::ffi::OsStrExt;
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    assert!(fd >= 0, "inotify: {}", std::io::Error::last_os_error());
    // Every directory first, then the watches: the walk's own opens are not counted.
    let (mut dirs, mut next) = (vec![], vec![dir.to_path_buf()]);
    while let Some(d) = next.pop() {
        next.extend(std::fs::read_dir(&d).unwrap().flatten().filter(|e| e.file_type().unwrap().is_dir()).map(|e| e.path()));
        dirs.push(d);
    }
    for d in &dirs {
        let path = std::ffi::CString::new(d.as_os_str().as_bytes()).unwrap();
        assert!(unsafe { libc::inotify_add_watch(fd, path.as_ptr(), libc::IN_OPEN) } >= 0, "watch {}", d.display());
    }
    let out = f();
    let (mut opens, mut buffer) = (0, vec![0u8; 1 << 16]);
    loop {
        let n = unsafe { libc::read(fd, buffer.as_mut_ptr().cast(), buffer.len()) };
        if n <= 0 {
            break;
        }
        let mut at = 0;
        while at < n as usize {
            let event = unsafe { std::ptr::read_unaligned(buffer[at..].as_ptr().cast::<libc::inotify_event>()) };
            opens += usize::from(event.mask & libc::IN_OPEN != 0);
            at += std::mem::size_of::<libc::inotify_event>() + event.len as usize;
        }
    }
    unsafe { libc::close(fd) };
    (out, opens)
}

/// The store's writer lock, taken by the test (as another process would hold it).
fn writer_lock(node: &TestNode) -> std::fs::File {
    use std::os::fd::AsRawFd;
    let file = std::fs::OpenOptions::new().append(true).create(true).open(node.root.join("writer.lock")).unwrap();
    assert_eq!(unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0, "the start holds the writer lock at the host");
    file
}

/// The opens under a fleet's folder a read of it may make: its own records, none per VM.
const READ_OPENS: usize = 16;

/// `GET /fleets/{id}` of fleet `n` while the test holds the store's writer lock: it
/// completes without it (a read takes no write lock), commits nothing and opens at most
/// `READ_OPENS` files and directories under the fleet's folder, however many VMs it has.
fn read_without_the_writer(node: &TestNode, n: u8) -> Committed {
    let held = writer_lock(node);
    let work = node.root.join("projects").join(fleet_id(n));
    let (sent, answered) = std::sync::mpsc::channel();
    let (((status, v), read), opens) = std::thread::scope(|s| {
        s.spawn(|| sent.send(opened_under(&work, || committed(node, || node.get(&format!("/fleets/{}", fleet_id(n)))))).unwrap());
        answered.recv_timeout(Duration::from_secs(120)).expect("the read waited for the store's writer lock")
    });
    drop(held);
    assert_eq!(status, 200, "{v}");
    assert_eq!(read.commits, 0, "the read committed");
    assert!(opens <= READ_OPENS, "the read opened {opens} files under the fleet's folder");
    read
}

/// A read of a 512-agent fleet while each of its start's host calls is held, and of
/// another fleet meanwhile: neither waits for the start nor for the writer lock.
#[test]
fn a_large_fleet_and_another_are_read_during_each_phase_of_its_start() {
    let _turn = serial();
    for held in ["build", "storage", "start", "observe"] {
        let gate = Arc::new(Gate::default());
        let node = node_holding(&gate, held);
        node.create_fleet(2, 1);
        node.run(&fleet_id(2));
        create_placed(&node, 1, 512);
        // The host's folder of each VM (a real start makes them).
        for vm in 0..512 {
            std::fs::create_dir_all(node.root.join("projects").join(fleet_id(1)).join("vms").join(format!("vm-{vm:03}"))).unwrap();
        }
        let quiet = read_without_the_writer(&node, 2);
        gate.close();
        std::thread::scope(|s| {
            let lane = reconciler(s, &node);
            gate.held();
            let large = read_without_the_writer(&node, 1);
            let other = read_without_the_writer(&node, 2);
            assert!(gate.closed(), "the read waited for the start");
            print(&format!("{held} held: GET of the starting 512-agent fleet"), large);
            print(&format!("{held} held: GET of another fleet (quiet {})", ms(quiet.seconds)), other);
            gate.open();
            lane.join().unwrap();
        });
    }
}


/// `fleets` more fleets metered on the node, as the host meters a start (`Meter::update`
/// with each fleet's permission): their effects logs under `effects/fleets`.
fn meter_fleets(node: &TestNode, fleets: u32) {
    let start = node.requests.lock().unwrap().iter().find(|r| r["operation"] == "start").cloned().expect("a start to copy");
    let spec = &start["spec"]["spec"];
    for n in 0..fleets {
        let work = node.root.join("projects").join(format!("0190cccc-0000-7000-8000-{n:012x}"));
        std::fs::create_dir_all(&work).unwrap();
        let mut permission = start["permission"].clone();
        permission["workspace"] = json!(work);
        permission["uid"] = json!(format!("{n:032x}"));
        let update = json!({"running": true, "permission": permission, "ready": true, "spec": spec, "vms": spec["vms"], "agents": spec["agents"]});
        let update = multiplet_meter::execution_meter::Update::from_json(update).unwrap();
        multiplet_meter::execution_meter::Meter::new().update(&work, update).unwrap();
    }
}


/// The threads of this process waiting to open a pipe nobody writes.
fn waiting_on_a_pipe() -> usize {
    std::fs::read_dir("/proc/self/task").unwrap().flatten()
        .filter(|t| std::fs::read_to_string(t.path().join("wchan")).is_ok_and(|w| w == "wait_for_partner"))
        .count()
}

/// A read of one fleet folds that fleet's meter only. With 2,000 more fleets metered on
/// the node, another fleet's log made a pipe nobody writes, and two folds held reading it
/// (the node's whole fold, as the host's heartbeat sweeps it after a restart, and a read
/// of that fleet), a read of a third fleet completes and opens no more than a handful of
/// files under the node's effects logs. The host beats no heartbeat of its own: a beat
/// appends to every running fleet's log, so it would open the pipe as its writer and let
/// the held read through whenever it reached that log; the test runs the heartbeat's
/// whole fold itself.
#[test]
fn a_read_of_one_fleet_folds_its_own_meter_only() {
    let _turn = serial();
    let gate = Arc::new(Gate::default());
    let node = host_holding(&gate, "never", false);
    for n in [2, 3] {
        node.create_fleet(n, 1);
        node.run(&fleet_id(n));
    }
    meter_fleets(&node, 2000);
    let log = multiplet_meter::effects::fleets::log_of(&node.root, &fleet_id(3));
    let kept = log.with_extension("kept");
    std::fs::rename(&log, &kept).unwrap();
    let path = std::ffi::CString::new(log.as_os_str().as_encoded_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    // The folds start again (as after a restart): the heartbeat's whole fold sweeps every log.
    multiplet_meter::execution_meter::clear_cache(&node.root);
    let release = || drop(std::fs::OpenOptions::new().write(true).open(&log).unwrap());
    std::thread::scope(|s| {
        let swept = s.spawn(|| multiplet_meter::execution_meter::projection(&node.root).map(drop));
        let held = s.spawn(|| node.get(&format!("/fleets/{}", fleet_id(3))));
        let deadline = Instant::now() + Duration::from_secs(120);
        while waiting_on_a_pipe() < 2 {
            assert!(!held.is_finished() && !swept.is_finished() && Instant::now() < deadline, "the folds did not reach fleet 3's log");
            std::thread::yield_now();
        }
        let (sent, answered) = std::sync::mpsc::channel();
        let effects = node.root.join("effects");
        let node = &node;
        s.spawn(move || sent.send(opened_under(&effects, || node.get(&format!("/fleets/{}", fleet_id(2))))).unwrap());
        let Ok(((status, v), opens)) = answered.recv_timeout(Duration::from_secs(120)) else {
            release();
            panic!("the read of fleet 2 waited for another fleet's fold");
        };
        assert_eq!(status, 200, "{v}");
        println!("GET /fleets/{{id}} with 2,002 metered fleets: {opens} opens under effects/");
        assert!(opens <= 8, "a read of one fleet opened {opens} files of the node's effects logs");
        assert!(!held.is_finished() && !swept.is_finished(), "the read of fleet 3 or the node's fold did not wait");
        release();
        let _ = held.join().unwrap();
        let _ = swept.join().unwrap();
    });
    std::fs::remove_file(&log).unwrap();
    std::fs::rename(&kept, &log).unwrap();
}
