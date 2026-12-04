//! Authority fencing and mode-transition guards (join/unlink wait for admitted creates).

use nodecore::{dialin, lifecycle_authority as authority, storage::Store};

const INTENTS_SCHEMA: &str =
    "CREATE TABLE IF NOT EXISTS intent_heads(scope TEXT PRIMARY KEY, seq INTEGER NOT NULL, state TEXT NOT NULL);";
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::time::Duration;

struct PausedMove {
    contended: SyncSender<()>,
    committed: std::sync::Mutex<Receiver<()>>,
}

impl kernel::clock::Clock for PausedMove {
    fn monotonic(&self) -> f64 {
        0.0
    }
    fn sleep(&self, seconds: f64) {
        assert_eq!(seconds, 0.05);
        self.contended.send(()).unwrap();
        self.committed.lock().unwrap().recv_timeout(Duration::from_secs(5)).unwrap();
    }
}

fn exercise(movement: &str, fleet_name: &str) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let managed = movement == "unlink";
    let caller = if managed {
        std::fs::write(
            root.join("link.json"),
            r#"{"control_url":"https://control.invalid","lifecycle_authority":"control-plane"}"#,
        )
        .unwrap();
        authority::CONTROL_PLANE
    } else {
        authority::LOCAL
    };

    let db_path = root.join("control.sqlite");
    let _store = Store::new(root, INTENTS_SCHEMA).unwrap();

    let (start, admitted) = sync_channel(1);
    let (paused, waiting) = sync_channel(1);
    let (done, committed) = sync_channel(1);

    let err = std::thread::scope(|threads| {
        let mover = threads.spawn(move || {
            admitted.recv_timeout(Duration::from_secs(5)).unwrap();
            let clock = PausedMove {
                contended: paused,
                committed: committed.into(),
            };
            let _exclusive =
                authority::held(&clock, root, libc::LOCK_EX, Some(10.0), movement)
                    .unwrap();
            if managed {
                dialin::unlink_held(root).unwrap_err()
            } else {
                dialin::refuse_local_fleets(root).unwrap_err()
            }
        });

        let _shared = authority::admitted(root, caller, "submit", Some(fleet_name), None, None)
        .unwrap();
        start.send(()).unwrap();
        waiting.recv_timeout(Duration::from_secs(5)).unwrap();

        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "INSERT INTO fleets(name,uid,generation,prepared,created,updated,workspace) VALUES(?,?,1,1,1,1,?)",
            rusqlite::params![fleet_name, format!("{fleet_name}-uid"), format!("projects/{fleet_name}")],
        )
        .unwrap();
        // Running under the fold: its L1 head asks it running (nodecore::phases::not_stopped).
        conn.execute(
            "UPDATE fleets SET intent='{\"requested\":\"running\",\"effective\":\"running\",\"epoch\":1,\"constraints\":{}}' WHERE uid=?",
            [format!("{fleet_name}-uid")],
        )
        .unwrap();
        if managed {
            conn.execute(
                "INSERT INTO node_requests(request_id,fleet,kind,body_sha256,status,response,created,updated) VALUES('req-cp-run',?,'create','x','done','{}',1,1)",
                [fleet_name],
            )
            .unwrap();
        }
        drop(_shared);
        done.send(()).unwrap();
        mover.join().unwrap()
    });

    assert_eq!(err.kind, kernel::Kind::Control);
    assert!(err.to_string().contains(&format!("{movement} refused")));
    assert!(err.to_string().contains(fleet_name));
    assert_eq!(
        authority::mode(root).unwrap(),
        if managed { "control-plane" } else { "local" }
    );
    let owned: Vec<String> = authority::owned_names(&Store::open(root).unwrap())
        .unwrap();
    if managed {
        assert_eq!(owned, vec![fleet_name]);
    } else {
        assert!(owned.is_empty());
    }
}

#[test]
fn test_a_join_waits_for_an_admitted_local_create_and_then_refuses() {
    exercise("join", "local-run");
}

#[test]
fn test_an_unlink_waits_for_an_admitted_control_plane_create_and_then_refuses() {
    exercise("unlink", "cp-run");
}
