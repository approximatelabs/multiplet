use hostbase::doc::DocExt as _;
use nodecore::{
    phases::{self, *},
    storage::{Database, Store}, Result,
};
use std::collections::BTreeSet;

fn set<'a>(vals: impl IntoIterator<Item = &'a str>) -> BTreeSet<&'a str> {
    vals.into_iter().collect()
}

#[test]
fn test_phase_values_are_the_exact_wire_strings() {
    assert_eq!(
        set(Phase::ALL.iter().map(|p| p.as_str())),
        set(["building", "queued", "starting", "running", "stopping", "stopped"])
    );
}

#[test]
fn test_reported_phases_map_to_running_or_stopped() {
    let cases: &[(&str, &str, bool, Option<&str>, &str, &str)] = &[
        ("building", "running", false, None, "running", "building"),
        ("queued", "running", false, Some("memory"), "running", "queued"),
        ("starting", "running", false, None, "running", "starting"),
        ("running", "running", false, None, "running", "running"),
        ("running", "running", true, None, "running", "degraded"),
        ("stopping", "stopped", false, None, "stopped", "stopping"),
        ("stopped", "stopped", false, None, "stopped", "stopped"),
        // A stopped fleet whose requested state is running reports as queued (resuming).
        ("stopped", "running", false, None, "running", "queued"),
    ];
    let mut seen = BTreeSet::new();
    for &(node_phase, requested, degraded, waiting, want_state, want_phase) in cases {
        let (state, phase, shows_wait) =
            reported(Phase::parse(node_phase).unwrap(), requested == "stopped", degraded);
        assert_eq!(state, want_state);
        assert_eq!(phase, want_phase);
        if shows_wait && waiting.is_some() {
            assert_eq!(phase, "queued");
        }
        seen.insert(phase);
    }
    assert_eq!(
        seen,
        [
            "building",
            "degraded",
            "queued",
            "running",
            "starting",
            "stopped",
            "stopping"
        ]
        .into_iter()
        .collect()
    );
}

// ---------------------------------------------------------------- the record

/// The legal moves of a fleet's phase: the table the phase is proved to keep (core-verified).
fn legal(before: Phase, after: Phase) -> bool {
    use core_verified::fleet_phase::{allowed, Phase as P};
    allowed(P::parse(before.as_str()).unwrap(), P::parse(after.as_str()).unwrap())
}

struct Node {
    _dir: tempfile::TempDir,
    store: Store,
}
impl Node {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let heads = "CREATE TABLE IF NOT EXISTS intent_heads(scope TEXT PRIMARY KEY, seq INTEGER NOT NULL, state TEXT NOT NULL);";
        let store = Store::new(&dir.path().join("control"), heads).unwrap();
        Node { _dir: dir, store }
    }
    fn sql(&self, query: &str, args: &[&str]) {
        let args: Vec<rusqlite::types::Value> = args.iter().map(|a| a.to_string().into()).collect();
        self.store.connect(|db: &Database| db.execute(query, &args).map(|_| ())).unwrap();
    }
    fn create(&self, name: &str, requested: &str) {
        self.sql("INSERT INTO fleets(name,uid,generation,created,updated,workspace) VALUES(?,?,1,0,0,?)",
                 &[name, &format!("u{name}"), &format!("projects/{name}")]);
        self.head(name, requested, requested, &[]);
    }
    fn head(&self, name: &str, requested: &str, effective: &str, constraints: &[&str]) {
        let constraints = constraints.iter().map(|k| format!("\"{k}\":{{\"key\":\"{k}\"}}")).collect::<Vec<_>>().join(",");
        let state = format!("{{\"requested\":\"{requested}\",\"effective\":\"{effective}\",\"constraints\":{{{constraints}}}}}");
        self.sql("UPDATE fleets SET intent=?2 WHERE uid='u'||?1", &[name, &state]);
    }
    /// What the host holds and the fleet's job, as the controller records them.
    fn record(&self, name: &str, observed: &str, job: Option<&str>) {
        self.sql("UPDATE fleets SET observed=?,job=NULLIF(?,'') WHERE name=?", &[observed, job.unwrap_or(""), name]);
    }
    fn phase(&self, name: &str) -> Result<Phase> {
        let row = self.store.rows(&format!("SELECT name,{} AS phase FROM fleets f WHERE name=?", phases::sql("f")), &[name.to_string().into()])?;
        let row = row[0].as_dict();
        Ok(Phase::of(&row.item("name")?.str(), row.item("phase")?.as_str())?)
    }
}

/// The phase after each step, and every move legal.
fn walk(n: &Node, name: &str, steps: &[(&str, &dyn Fn(&Node))]) {
    let mut before = n.phase(name).unwrap();
    for (expected, step) in steps {
        step(n);
        let after = n.phase(name).unwrap();
        assert_eq!(after.as_str(), *expected, "{name}");
        assert!(after == before || legal(before, after), "{name}: illegal {before} -> {after}");
        before = after;
    }
}

#[test]
fn test_a_fleet_walks_build_queue_start_run_stop_and_resume() {
    let n = Node::new();
    n.create("f", "running");
    walk(&n, "f", &[
        ("building", &|_| ()),
        ("queued", &|n| n.sql("UPDATE fleets SET prepared=1 WHERE name='f'", &[])),
        ("starting", &|n| n.record("f", "held", Some("start"))),
        ("running", &|n| n.record("f", "live", None)),
        // the owner's stop, the controller's cleanup and its stop job
        ("stopping", &|n| n.head("f", "stopped", "stopped", &[])),
        ("stopping", &|n| n.head("f", "stopped", "stopped", &["cleanup-pending"])),
        ("stopping", &|n| n.record("f", "live", Some("stop"))),
        ("stopping", &|n| n.record("f", "stopped", None)),
        ("stopped", &|n| n.head("f", "stopped", "stopped", &[])),
        ("queued", &|n| n.head("f", "running", "running", &[])),
        ("starting", &|n| n.record("f", "held", Some("start"))),
    ]);
}

#[test]
fn test_a_start_back_in_the_queue_or_failed_holds_until_a_stop() {
    let n = Node::new();
    n.create("f", "running");
    n.sql("UPDATE fleets SET prepared=1 WHERE name='f'", &[]);
    walk(&n, "f", &[
        ("starting", &|n| n.record("f", "held", Some("start"))),
        // refused or no room: the host released what it held, so a stop is immediate
        ("queued", &|n| n.record("f", "stopped", None)),
        ("stopped", &|n| n.head("f", "stopped", "stopped", &[])),
        ("queued", &|n| n.head("f", "running", "running", &[])),
        // failed for good: L1 stops it, and what the start provisioned is held until a stop
        ("starting", &|n| n.record("f", "held", Some("start"))),
        ("stopping", &|n| { n.record("f", "held", None); n.head("f", "stopped", "stopped", &[]); }),
        ("queued", &|n| n.head("f", "running", "running", &[])),
        ("stopping", &|n| n.head("f", "stopped", "stopped", &["cleanup-pending"])),
        ("stopping", &|n| n.record("f", "stopped", None)),
        ("stopped", &|n| n.head("f", "stopped", "stopped", &[])),
    ]);
}

#[test]
fn test_a_withdrawn_stop_or_maintenance_leaves_a_running_fleet_running() {
    let n = Node::new();
    n.create("f", "running");
    n.sql("UPDATE fleets SET prepared=1 WHERE name='f'", &[]);
    n.record("f", "live", None);
    walk(&n, "f", &[
        ("stopping", &|n| n.head("f", "stopped", "stopped", &[])),
        ("running", &|n| n.head("f", "running", "running", &[])),
        ("stopping", &|n| n.head("f", "running", "stopped", &["maintenance"])),
        ("stopped", &|n| n.record("f", "stopped", None)),
        ("queued", &|n| n.head("f", "running", "running", &[])),
    ]);
    n.create("g", "running");
    walk(&n, "g", &[
        ("stopped", &|n| n.head("g", "stopped", "stopped", &[])),
        ("building", &|n| n.head("g", "running", "running", &[])),
    ]);
}

#[test]
fn test_a_record_without_a_phase_is_an_error() {
    let n = Node::new();
    n.sql("INSERT INTO fleets(name,uid,generation,created,updated,workspace) VALUES('x','ux',1,0,0,'projects/x')", &[]);
    // no L1 head: an error, never a guess
    assert_eq!(n.phase("x").unwrap_err().class, "ControlError");
    n.head("x", "running", "paused", &[]);
    assert_eq!(n.phase("x").unwrap_err().class, "ControlError");
    n.head("x", "running", "running", &[]);
    n.record("x", "mystery", None);
    assert_eq!(n.phase("x").unwrap_err().class, "ControlError");
    // and not_stopped keeps such a fleet (nothing of it is released on a guess)
    let kept = n.store.rows(&format!("SELECT name FROM fleets WHERE {}", phases::not_stopped("fleets")), &[]).unwrap();
    assert_eq!(kept.len(), 1);
}
