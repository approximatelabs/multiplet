//! Scale: a node holding thousands of stopped fleets costs almost nothing while idle, and
//! per-request work does not grow with the number of fleets the node has ever had.
//!
//! Each test runs the node's real periodic work or hot reads against two node states
//! (`support/many_fleets.rs`): the same two running fleets beside `SMALL` or `LARGE`
//! stopped, settled ones. A pass that looks at every fleet costs about ten times more on
//! the large node; one that looks at what may change costs the same. The cost is the
//! process's CPU time, the least of several runs.
#[path = "support/many_fleets.rs"]
mod many_fleets;

use many_fleets::{controller, cost, fixtures, Fixture};

const SMALL: usize = 500;
const LARGE: usize = 5000;
/// The most the large node may cost, as a multiple of the small one's cost.
const RATIO: f64 = 3.0;
/// Below this much more CPU time on the large node, a ratio is noise.
const NOISE_S: f64 = 0.001;
const RUNS: usize = 5;

/// `op`'s cost on both nodes, and a failure (named `what`) when it grows with the fleets.
fn bounded(failures: &mut Vec<String>, small: &Fixture, large: &Fixture, what: &str, mut op: impl FnMut(&Fixture)) {
    let (s, l) = (cost(RUNS, || op(small)), cost(RUNS, || op(large)));
    let line = format!("{what}: {:.3} ms with {} fleets, {:.3} ms with {}", s * 1e3, small.n, l * 1e3, large.n);
    eprintln!("{line}");
    if l > s * RATIO && l - s > NOISE_S {
        failures.push(line);
    }
}

fn check(failures: Vec<String>) {
    assert!(failures.is_empty(), "grows with the number of stopped fleets:\n{}", failures.join("\n"));
}



/// The controller's periodic work (`Controller::pass` and the lifecycle lane's turn,
/// step by step), and opening the node, which every request and pass does.
#[test]
fn the_controller_passes_do_not_grow_with_stopped_fleets() {
    let turn = fixtures(SMALL, LARGE);
    let (small, large) = (turn.small, turn.large);
    let mut failures = vec![];
    let f = &mut failures;
    bounded(f, small, large, "open the node", |x| drop(node::env::NodeEnv::open(&x.control).unwrap()));
    bounded(f, small, large, "publications retried", |x| node::env::controller(node::env::NodeEnv::open(&x.control).unwrap()).retry_pending_publications().unwrap());
    bounded(f, small, large, "accounting", |x| controller(&x.control).step_accounting(kernel::clock::wall_time()).unwrap());
    bounded(f, small, large, "storage (recent stops)", |x| {
        x.db().execute("DELETE FROM settings WHERE key='recent_stops_at'", []).unwrap();
        controller(&x.control).reconcile_recent_stops(kernel::clock::wall_time()).unwrap();
    });
    bounded(f, small, large, "observation", |x| controller(&x.control).step_observation(kernel::clock::wall_time()).unwrap());
    bounded(f, small, large, "lifecycle lane", |x| {
        controller(&x.control).lane(nodecore::wake::Woken { fleets: Default::default(), all: true }, &mut kernel::clock::wall_time()).unwrap();
    });
    check(failures);
}

/// The projection of each fleet's journal to its folder, the last step of every pass,
/// once every fleet has been published (a restart publishes each once). Smaller nodes:
/// publishing is the slow part in a debug build.
#[test]
fn the_folder_projection_does_not_grow_with_stopped_fleets() {
    let turn = fixtures(SMALL / 10, SMALL);
    let (small, large) = (turn.small, turn.large);
    for x in [small, large] {
        let c = node::env::controller(node::env::NodeEnv::open(&x.control).unwrap());
        // A pass ends early only when its budget (one second) runs out.
        for _ in 0..100 {
            let at = std::time::Instant::now();
            c.backfill_projections(|name, e| panic!("{name}: {e}")).unwrap();
            if at.elapsed().as_secs_f64() < 0.5 {
                break;
            }
        }
        c.backfill_projections(|name, e| panic!("{name}: {e}")).unwrap();
    }
    let mut failures = vec![];
    bounded(&mut failures, small, large, "folder projection", |x| {
        node::env::controller(node::env::NodeEnv::open(&x.control).unwrap()).backfill_projections(|name, e| panic!("{name}: {e}")).unwrap();
    });
    check(failures);
}

/// The usage fold read again (`execution_meter::projection`), and what reads it for one
/// fleet: its usage, and whether it is stopped for good (every storage call asks).
#[test]
fn usage_reads_after_the_first_do_not_grow_with_stopped_fleets() {
    let turn = fixtures(SMALL, LARGE);
    let (small, large) = (turn.small, turn.large);
    let mut failures = vec![];
    let f = &mut failures;
    let work = |x: &Fixture| x.control.join("projects").join(x.name(x.n / 2));
    bounded(f, small, large, "usage fold", |x| drop(multiplet_meter::execution_meter::projection(&x.control).unwrap()));
    bounded(f, small, large, "one fleet's usage", |x| {
        multiplet_meter::execution_meter::Meter::new().view(&work(x), Default::default()).unwrap().unwrap();
    });
    bounded(f, small, large, "stopped for good", |x| {
        assert!(multiplet_meter::authority::stopped_since(&work(x)).unwrap().is_some());
    });
    // A read a second later, when the fold used to look at every fleet's log: once each,
    // since the wait is the cost of the measurement.
    let later = |x: &Fixture| {
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let at = many_fleets::cpu_s();
        drop(multiplet_meter::execution_meter::projection(&x.control).unwrap());
        many_fleets::cpu_s() - at
    };
    let (s, l) = (later(small), later(large));
    let line = format!("usage fold a second later: {:.3} ms with {} fleets, {:.3} ms with {}", s * 1e3, small.n, l * 1e3, large.n);
    eprintln!("{line}");
    if l > s * RATIO && l - s > NOISE_S {
        f.push(line);
    }
    check(failures);
}

/// The host service's periodic work that runs without root: its storage runner (each kind
/// of due job, and a fleet's stop compared with its record), its usage heartbeat and its
/// job retention.
#[test]
fn the_host_passes_do_not_grow_with_stopped_fleets() {
    use nodecore::run_storage::{self, Kind};
    let turn = fixtures(SMALL, LARGE);
    let (small, large) = (turn.small, turn.large);
    let mut failures = vec![];
    let f = &mut failures;
    for kind in [Kind::Archive, Kind::Release] {
        bounded(f, small, large, &format!("storage runner ({kind:?})"), |x| {
            let ran = run_storage::run_due(&x.control, kind, kernel::clock::wall_time(), false, &Default::default(), |_, _| unreachable!("nothing is due")).unwrap();
            assert_eq!(ran, 0);
        });
    }
    bounded(f, small, large, "a fleet's stop and its record", |x| {
        let work = x.control.join("projects").join(x.name(x.n / 2));
        run_storage::Fleet::new(&x.control, &work, "").reconcile(multiplet_meter::authority::stopped_since(&work).unwrap()).unwrap();
    });
    bounded(f, small, large, "usage heartbeat", |x| {
        multiplet_meter::effects::heartbeat::Recorder::new(&x.control, false).beat().unwrap();
    });
    bounded(f, small, large, "job retention", |x| {
        let host = x.control.parent().unwrap().join("host");
        hostmisc::job_retention::collect(&host, None, 3600.0, &|_| ()).unwrap();
    });
    check(failures);
}

/// The node API's hot reads: a fleet, its storage, a page of the list (all fleets, and
/// only the active ones, and the console index), the agents it lost, and one fleet's usage.
#[test]
fn node_api_reads_do_not_grow_with_stopped_fleets() {
    let turn = fixtures(SMALL, LARGE);
    let (small, large) = (turn.small, turn.large);
    let mut failures = vec![];
    let f = &mut failures;
    let get = |x: &Fixture, path: &str, query: &str| {
        let (status, _, body) = node::api::handle(&x.control, "GET", path, query, &[], "").unwrap();
        assert_eq!(status, 200, "{path}: {}", String::from_utf8_lossy(&body));
    };
    bounded(f, small, large, "GET /fleets/{id}", |x| get(x, &format!("/node/v1/fleets/{}", x.fleet_id(x.n / 2)), ""));
    bounded(f, small, large, "GET /fleets/{id}/storage", |x| get(x, &format!("/node/v1/fleets/{}/storage", x.fleet_id(x.n / 2)), ""));
    bounded(f, small, large, "GET /fleets?limit=20", |x| get(x, "/node/v1/fleets", "limit=20"));
    bounded(f, small, large, "GET /fleets?active=1", |x| get(x, "/node/v1/fleets", "active=1&limit=20"));
    bounded(f, small, large, "GET /fleets?view=console", |x| get(x, "/node/v1/fleets", "view=console&limit=20"));
    bounded(f, small, large, "GET /losses", |x| get(x, "/node/v1/losses", ""));
    bounded(f, small, large, "GET /usage?fleet_id=", |x| get(x, "/node/v1/usage", &format!("fleet_id={}", x.name(x.n / 2))));
    check(failures);
}

/// The fixture is what the tests above say: the large node's fleets are stopped and
/// settled, its rows and files are each fleet's own. Its build time is said, not
/// asserted: most of it is waiting for the disk.
#[test]
fn the_fixture_holds_stopped_settled_fleets() {
    let turn = fixtures(SMALL, LARGE);
    let x = turn.large;
    eprintln!("{} fleets built in {:.1} s", x.n, x.built_in.as_secs_f64());
    let db = x.db();
    let count = |sql: &str| -> i64 { db.query_row(sql, [], |r| r.get(0)).unwrap() };
    assert_eq!(count("SELECT count(*) FROM fleets") as usize, x.n + many_fleets::LIVE.len());
    assert_eq!(count("SELECT count(DISTINCT uid) FROM fleets") as usize, x.n + many_fleets::LIVE.len());
    let unsettled = format!("SELECT name FROM fleets f WHERE NOT {}", nodecore::phases::settled_sql("f", &format!("{:.3}", kernel::clock::wall_time())));
    let names: Vec<String> = db.prepare(&unsettled).unwrap().query_map([], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect();
    assert_eq!(names, many_fleets::LIVE);
    let c = controller(&x.control);
    let fleet = c.fleet(&x.name(x.n - 1)).unwrap();
    assert_eq!(fleet.phase, nodecore::phases::Phase::Stopped);
    let work = x.control.join("projects").join(x.name(x.n - 1));
    assert_eq!(nodecore::run_storage::read(&work).unwrap().local, nodecore::run_storage::Local::Released { revision: 1 });
    let usage = multiplet_meter::execution_meter::Meter::new().view(&work, Default::default()).unwrap().unwrap();
    assert!(!usage.running && usage.active_seconds > 0.0);
}

/// The most an idle step may open, read calls and bytes on the large node beyond what
/// it does on the small one: a B-tree level more in the node's database, no more.
const OPENS_MORE: u64 = 2;
const READS_MORE: u64 = 16;
const BYTES_MORE: u64 = 64 << 10;
/// The most an idle step may open and read on either node: the node's own files (its
/// database, configuration, platform file, the usage fold's node log and list of moved
/// logs) and the few unsettled fleets' (two here).
const MAX_OPENS: u64 = 60;
const MAX_BYTES: u64 = 1 << 20;

/// `op`'s opens and reads on both nodes (the least of three runs of each, after one to
/// warm it; `setup` before each run, not counted), and a failure (named `what`) when
/// they grow with the stopped fleets.
fn idle(failures: &mut Vec<String>, small: &Fixture, large: &Fixture, what: &str, max_opens: u64, setup: impl Fn(&Fixture), op: impl Fn(&Fixture)) {
    use many_fleets::{measure, Io};
    let least = |x: &Fixture| {
        setup(x);
        op(x);
        (0..3).map(|_| { setup(x); measure(|| op(x)) }).fold(Io { opens: u64::MAX, reads: u64::MAX, bytes: u64::MAX }, |a, b| Io {
            opens: a.opens.min(b.opens), reads: a.reads.min(b.reads), bytes: a.bytes.min(b.bytes),
        })
    };
    let (s, l) = (least(small), least(large));
    let line = format!("{what}: {} opens, {} reads, {} bytes with {} fleets; {} opens, {} reads, {} bytes with {}",
        s.opens, s.reads, s.bytes, small.n, l.opens, l.reads, l.bytes, large.n);
    eprintln!("{line}");
    if l.opens > s.opens + OPENS_MORE || l.reads > s.reads + READS_MORE || l.bytes > s.bytes + BYTES_MORE || l.opens.max(s.opens) > max_opens || l.bytes.max(s.bytes) > MAX_BYTES {
        failures.push(line);
    }
}

/// The controller's passes after a start, to the first that opens what an idle pass does
/// (each publishes at least one folder, so within a pass per fleet), and their opens.
fn settle(x: &Fixture) -> u64 {
    let mut opens = 0;
    // As the lifecycle thread of a process that just started: its first turn looks at every fleet.
    let mut swept = 0.0;
    for _ in 0..=x.n {
        controller(&x.control).lane(nodecore::wake::Woken { fleets: Default::default(), all: true }, &mut swept).unwrap();
        let io = many_fleets::measure(|| controller(&x.control).pass().unwrap());
        opens += io.opens;
        if io.opens < MAX_OPENS {
            return opens;
        }
    }
    panic!("{} fleets: the passes after a start never settled", x.n);
}

/// A process starting on the node (a restart, a release swap) remembers no folder as
/// published. It publishes again only the folders an earlier process did not record
/// current (`fleets.projected_seq`, written by the full comparison that finds a settled
/// fleet's folder unchanged): its passes open the same with 500 or 5,000 stopped fleets,
/// where they republished every folder (3,543 opens with 500, 35,111 with 5,000).
#[test]
fn a_process_start_opens_the_same_with_500_or_5000_stopped_fleets() {
    let turn = fixtures(SMALL, LARGE);
    let (small, large) = (turn.small, turn.large);
    for x in [small, large] {
        settle(x);
    }
    let mut failures = vec![];
    let mut opens = vec![];
    for x in [small, large] {
        controller::orchestration::projections::forget_all_published(&x.control);
        opens.push(settle(x));
    }
    let line = format!("passes after a start: {} opens with {} fleets; {} opens with {}", opens[0], small.n, opens[1], large.n);
    eprintln!("{line}");
    if opens[1] > opens[0] + OPENS_MORE || opens[0].max(opens[1]) > MAX_OPENS {
        failures.push(line);
    }
    let after: Vec<u64> = [small, large].iter()
        .map(|x| (0..3).map(|_| many_fleets::measure(|| controller(&x.control).pass().unwrap()).opens).min().unwrap()).collect();
    let line = format!("the pass after the start: {} opens with {} fleets; {} opens with {}", after[0], small.n, after[1], large.n);
    eprintln!("{line}");
    if after[1] > after[0] + OPENS_MORE || after[0].max(after[1]) > MAX_OPENS {
        failures.push(line);
    }
    check(failures);
}

/// A served node's idle second, counted in files opened and bytes read rather than CPU
/// time: the controller's full pass and the lifecycle lane's turn after it, each
/// periodic step of the pass forced due in turn (the overhead growth check, retention's
/// look, the secrets check, the recent stops), the
/// usage fold read again, and the health reads. Each opens the node's files and the
/// unsettled fleets', never a file per stopped fleet: with 500 or 5,000 stopped fleets
/// the counts are the same.
#[test]
fn an_idle_node_opens_and_reads_the_same_with_500_or_5000_stopped_fleets() {
    let turn = fixtures(SMALL, LARGE);
    let (small, large) = (turn.small, turn.large);
    let pass = |x: &Fixture| controller(&x.control).pass().unwrap();
    let lane = |x: &Fixture| controller(&x.control).lane(nodecore::wake::Woken { fleets: Default::default(), all: true }, &mut kernel::clock::wall_time()).unwrap();
    // What a node does once after its start (folding every usage log, publishing every
    // fleet's folder, a second of it per pass) is done first, to its end however long
    // the machine takes: what a start costs is `a_process_start_opens_the_same_with_500_or_5000_stopped_fleets`'s measure.
    for x in [small, large] {
        settle(x);
    }
    let none = |_: &Fixture| ();
    let due = |key: &'static str| move |x: &Fixture| {
        let _ = x.db().execute("DELETE FROM settings WHERE key=?", [key]).unwrap();
    };
    let mut failures = vec![];
    let f = &mut failures;
    idle(f, small, large, "controller pass", MAX_OPENS, none, pass);
    idle(f, small, large, "lifecycle lane", MAX_OPENS, none, lane);
    idle(f, small, large, "pass with the overhead growth check", MAX_OPENS, due(controller::controller::OVERHEAD_CHECKED), pass);
    // A look examines `retention::WINDOW` fleets (their storage records, a few files
    // each), however many the node has.
    idle(f, small, large, "pass with retention's look", MAX_OPENS + 6 * nodecore::retention::WINDOW as u64, due(nodecore::retention::CHECKED), pass);
    idle(f, small, large, "pass with the secrets check", MAX_OPENS, due("secrets_checked_at"), pass);
    idle(f, small, large, "pass with the recent stops", MAX_OPENS, due("recent_stops_at"), pass);
    // The usage fold read again: every view of every fleet does, so on an idle node it
    // opens nothing (one `stat` of its list of moved logs).
    let fold = |x: &Fixture| drop(multiplet_meter::execution_meter::projection(&x.control).unwrap());
    idle(f, small, large, "usage fold read again", MAX_OPENS, none, fold);
    let again = many_fleets::measure(|| fold(large));
    if again.opens > 0 {
        f.push(format!("the usage fold read again opened {} files", again.opens));
    }
    idle(f, small, large, "healthz", MAX_OPENS, none, |x| drop(node::healthz::check(&x.control)));
    // The overview (an operator's, and a release's, look at the node) lists every fleet
    // from the database, which grows with them: it opens no file per stopped fleet.
    let overview = |x: &Fixture| {
        let c = node::env::controller(node::env::NodeEnv::open(&x.control).unwrap());
        (0..3).map(|_| many_fleets::measure(|| drop(node::env::command(&c, "overview", None, None).unwrap())).opens).min().unwrap()
    };
    let (s, l) = (overview(small), overview(large));
    let line = format!("overview: {s} opens with {} fleets; {l} opens with {}", small.n, large.n);
    eprintln!("{line}");
    if l > s + OPENS_MORE || l.max(s) > MAX_OPENS {
        f.push(line);
    }
    check(failures);
}

/// The lifecycle lane's full sweep (every `controller::controller::FULL_SWEEP_S`, and the
/// first turn of a process), the safety net for a fleet changed without being woken: it
/// looks at every fleet that may have work (`nodecore::phases::swept`), found in the
/// database, and at no settled stopped fleet. With 500 or 5,000 stopped fleets the first
/// sweep of a process opens a bounded few files (`MAX_OPENS`: two nodes' first sweeps are
/// not compared with each other, because what this test process has already read for each
/// node depends on the tests that ran before), and every later sweep opens and reads the same.
#[test]
fn the_lanes_full_sweep_opens_the_same_with_500_or_5000_stopped_fleets() {
    let turn = fixtures(SMALL, LARGE);
    let (small, large) = (turn.small, turn.large);
    let lane = |x: &Fixture, swept: f64| many_fleets::measure(|| {
        controller(&x.control).lane(nodecore::wake::Woken { fleets: Default::default(), all: true }, &mut { swept }).unwrap()
    });
    let mut failures = vec![];
    let mut compare = |n: usize, s: many_fleets::Io, l: many_fleets::Io, steady: bool| {
        let line = format!("full sweep {n}: {} opens, {} reads, {} bytes with {} fleets; {} opens, {} reads, {} bytes with {}",
            s.opens, s.reads, s.bytes, small.n, l.opens, l.reads, l.bytes, large.n);
        eprintln!("{line}");
        // `steady`: both nodes in the same state, so their costs are compared as well as bounded.
        if l.opens.max(s.opens) > MAX_OPENS
            || steady && (l.opens > s.opens + OPENS_MORE || l.reads > s.reads + READS_MORE || l.bytes > s.bytes + BYTES_MORE) {
            failures.push(line);
        }
    };
    // The first sweep of a process: its lane's first turn (a sweep is due: it never swept).
    let first = (lane(small, 0.0), lane(large, 0.0));
    compare(1, first.0, first.1, false);
    for x in [small, large] {
        settle(x);
    }
    for n in 2..=3 {
        // On a node serving its lane: a turn, then the sweep due at the next.
        let sweep = |x: &Fixture| {
            lane(x, kernel::clock::wall_time());
            lane(x, 0.0)
        };
        let (s, l) = (sweep(small), sweep(large));
        compare(n, s, l, true);
    }
    check(failures);
}
