//! A fleet's folder after a process start: published again unless an earlier process
//! recorded it current (`fleets.projected_seq` and `projected_format`, written by the
//! full comparison that finds a settled fleet's folder unchanged) and its checkpoint is
//! there. The column NULL (a database upgraded to this release), another format (a
//! release that changes the folder), a journal row past it, or a folder without its
//! checkpoint (removed by hand): published again.
#[path = "support/many_fleets.rs"]
mod many_fleets;

use many_fleets::{build, controller, Fixture};

/// Passes until one publishes nothing: every folder published, then recorded current.
fn passes(x: &Fixture) {
    for _ in 0..10 {
        let io = many_fleets::measure(|| controller(&x.control).pass().unwrap());
        if io.opens < 60 {
            return;
        }
    }
    panic!("the passes never settled");
}

fn recorded(x: &Fixture, i: usize) -> (Option<i64>, Option<i64>) {
    x.db().query_row("SELECT projected_seq, projected_format FROM fleets WHERE name=?", [x.name(i)], |r| Ok((r.get(0)?, r.get(1)?))).unwrap()
}

fn policy(x: &Fixture, i: usize) -> std::path::PathBuf {
    x.control.join("projects").join(x.name(i)).join("policy.json")
}

#[test]
fn a_start_publishes_again_only_the_folders_not_recorded_current() {
    let x = build(5);
    passes(&x);
    passes(&x);
    for i in 0..5 {
        let (seq, format) = recorded(&x, i);
        assert!(seq.is_some(), "a settled fleet's folder is recorded current");
        assert_eq!(format, Some(nodecore::project::FOLDER_FORMAT));
    }
    // What would make each folder be published again, and one left as it was (4).
    let db = x.db();
    db.execute("UPDATE fleets SET projected_seq=NULL, projected_format=NULL WHERE name=?", [x.name(0)]).unwrap(); // upgraded
    db.execute("UPDATE fleets SET projected_format=projected_format-1 WHERE name=?", [x.name(1)]).unwrap(); // another format
    controller(&x.control).emit(Some(&x.name(2)), "fleet.note", &serde_json::json!({})).unwrap(); // the journal moved past it
    std::fs::remove_file(x.control.join("projects").join(x.name(3)).join(nodecore::retention::CHECKPOINT)).unwrap(); // removed by hand
    // A publication writes policy.json: each one removed shows whether it was published.
    for i in 0..5 {
        std::fs::remove_file(policy(&x, i)).unwrap();
    }
    controller::orchestration::projections::forget_all_published(&x.control);
    passes(&x);
    for i in 0..4 {
        assert!(policy(&x, i).is_file(), "fleet {i}'s folder is published again");
    }
    assert!(!policy(&x, 4).is_file(), "a folder recorded current is not published again");
    // After the next full comparison each is recorded current again.
    passes(&x);
    for i in 0..4 {
        assert_eq!(recorded(&x, i).1, Some(nodecore::project::FOLDER_FORMAT), "fleet {i}");
    }
}
