use rusqlite::Connection;
use serde_json::{json, Value};
use std::path::Path;
use tempfile::TempDir;
use nodecore::{dialin, lifecycle_authority as authority, link::{Request, Response}, storage::Store};
type CoreResult<T> = kernel::Result<T>;
use std::sync::{mpsc, Mutex};
use std::time::Duration;

fn json_value(v: &impl serde::Serialize) -> Value {
    serde_json::to_value(v).unwrap()
}

fn managed_link() -> Value {
    json!({
        "control_url": "https://cp.example",
        "key_file": "/k",
        "lifecycle_authority": "control-plane",
        "node_id": "n1"
    })
}

fn record_create(root: &Path, name: &str, owned: bool) {
    let mut db = Connection::open(root.join("control.sqlite")).unwrap();
    let tx = db.transaction().unwrap();
    // A fleet building: its L1 head running, its images not prepared (nodecore::phases).
    tx.execute("INSERT INTO fleets(name,uid,generation,created,updated) VALUES(?1,?1,1,1,1)", [name]).unwrap();
    tx.execute("UPDATE fleets SET intent='{\"requested\":\"running\",\"effective\":\"running\",\"epoch\":1,\"constraints\":{}}' WHERE uid=?1", [name]).unwrap();
    if owned {
        tx.execute(
            "INSERT INTO node_requests(request_id,fleet,kind,body_sha256,status,response,created,updated) VALUES(?1,?1,'create','x','done','{}',1,1)",
            [name],
        )
        .unwrap();
    }
    tx.commit().unwrap();
}

fn write_link(root: &Path, link: &Value) {
    std::fs::write(root.join("link.json"), link.to_string()).unwrap();
}

fn init_node() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    Store::new(dir.path(), "
        CREATE TABLE IF NOT EXISTS intents(seq INTEGER PRIMARY KEY AUTOINCREMENT, request_id TEXT UNIQUE,
            scope TEXT NOT NULL, body TEXT NOT NULL, at REAL NOT NULL, follows TEXT);
        CREATE INDEX IF NOT EXISTS intents_by_scope ON intents(scope, seq);
        CREATE TABLE IF NOT EXISTS intent_heads(scope TEXT PRIMARY KEY, seq INTEGER NOT NULL, state TEXT NOT NULL);
    ").unwrap();
    dir
}

struct Api<F>(F);
impl<F: Fn(&Path) + Sync + Send> dialin::NodeApi for Api<F> {
    fn prefix(&self) -> &str {
        node::handlers::PREFIX
    }
    fn handle(&self, root: &Path, _: &Request) -> CoreResult<Response> {
        (self.0)(root);
        Ok(Response { status: 202, headers: vec![], body: b"{}".to_vec() })
    }
}

fn post_fleets(root: &Path, api: &dyn dialin::NodeApi) -> (u16, Value) {
    let request = Request { method: "POST".into(), path: "/fleets".into(), body: Some(b"{}".to_vec()), content_type: "application/json".into(), ..Default::default() };
    let answer = dialin::request(api, root, &request).unwrap();
    (answer.status, serde_json::from_slice(&answer.body).unwrap())
}

#[test]
fn test_managed_authority_refuses_local_submit_and_reports_unowned_fleets() {
    let dir = init_node();
    let root = dir.path();
    let store = Store::open(root).unwrap();
    write_link(root, &managed_link());
    record_create(root, "backdoor", false);
    record_create(root, "owned", true);
    let Err(err) = authority::admitted(root, "local", "submit", None, None, Some(&store)) else { panic!("allowed a local submit on a managed node") };
    assert!(authority::is_refusal(&err));
    assert!(err.to_string().contains("control plane"));
    let authority = json_value(&authority::status(&store).unwrap());
    assert_eq!(authority["mode"], "control-plane");
    assert_eq!(authority["unowned_fleets"], json!(["backdoor"]));
}

#[test]
fn test_the_control_plane_writes_over_the_link() {
    let dir = init_node();
    let root = dir.path();
    write_link(root, &managed_link());
    record_create(root, "owned", true);
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let (status, _) = post_fleets(
        root,
        &Api(|_: &Path| {
            calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }),
    );
    assert_eq!(status, 202);
    assert_eq!(calls.into_inner(), 1);
}

#[test]
fn test_unlink_refuses_while_control_plane_fleets_run_and_blocks_later_link_writes() {
    let dir = init_node();
    let root = dir.path();

    // Unlink fails when already standalone
    let err = dialin::unlink(&root).unwrap_err();
    assert!(err.to_string().contains("not linked"));

    // Link node with a running control-plane fleet -> unlink refused
    record_create(root, "owned", true);
    write_link(root, &managed_link());
    let err = dialin::unlink(&root).unwrap_err();
    assert!(err.to_string().contains("unlink refused"));
    assert!(err.to_string().contains("owned"));

    // Stop the fleet -> unlink succeeds and archives previous link.json
    let db = Connection::open(root.join("control.sqlite")).unwrap();
    db.execute("UPDATE fleets SET intent=json_set(intent,'$.requested','stopped','$.effective','stopped') WHERE uid='owned'", [])
        .unwrap();
    let result = json_value(&dialin::unlink(root).unwrap());
    assert_eq!(result["lifecycle_authority"], "local");
    assert!(Path::new(result["previous_link"].as_str().unwrap()).is_file());
    // Kept as link.json.unlinked-YYYYMMDDTHHMMSSZ (UTC, now).
    let kept = Path::new(result["previous_link"].as_str().unwrap()).file_name().unwrap().to_str().unwrap().to_owned();
    let stamp = kept.strip_prefix("link.json.unlinked-").unwrap();
    assert!(stamp.len() == 16 && stamp.as_bytes()[8] == b'T' && stamp.ends_with('Z'), "{kept}");
    assert!(stamp.chars().filter(char::is_ascii_digit).count() == 14, "{kept}");
    assert_eq!(authority::mode(root).unwrap(), "local");

    // Local submit now succeeds, while control-plane write is rejected with 403 not_authority
    let store = Store::open(root).unwrap();
    assert!(authority::admitted(root, "local", "submit", None, None, Some(&store)).is_ok());
    let (status, body) = post_fleets(
        root,
        &Api(|_: &Path| panic!("standalone node admitted a linked write")),
    );
    assert_eq!(status, 403);
    assert_eq!(body["error"]["code"], "not_authority");
}

struct WaitForCommit {
    blocked: mpsc::Sender<()>,
    committed: Mutex<mpsc::Receiver<()>>,
}
impl kernel::clock::Clock for WaitForCommit {
    fn monotonic(&self) -> f64 {
        0.0
    }
    fn sleep(&self, seconds: f64) {
        assert_eq!(seconds, 0.05);
        self.blocked.send(()).unwrap();
        self.committed.lock().unwrap().recv_timeout(Duration::from_secs(5)).unwrap();
    }
}

#[test]
fn test_an_unlink_waits_for_an_admitted_control_plane_create_and_then_refuses() {
    let dir = init_node();
    let root = dir.path();
    write_link(root, &managed_link());
    let (admit, admitted) = mpsc::channel();
    let (blocked, contended) = mpsc::channel();
    let (done, committed) = mpsc::channel();
    let contended = Mutex::new(contended);
    std::thread::scope(|s| {
        let mover = s.spawn(move || {
            admitted.recv_timeout(Duration::from_secs(5)).unwrap();
            let wait = WaitForCommit { blocked, committed: committed.into() };
            let _guard =
                authority::held(&wait, root, libc::LOCK_EX, Some(10.0), "unlink").unwrap();
            let err = dialin::unlink_held(root).unwrap_err();
            assert!(err.to_string().contains("unlink refused"));
            assert!(err.to_string().contains("cp-run"));
        });
        let (status, _) = post_fleets(
            root,
            &Api(|root: &Path| {
                admit.send(()).unwrap();
                contended
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
                record_create(root, "cp-run", true);
            }),
        );
        assert_eq!(status, 202);
        done.send(()).unwrap();
        mover.join().unwrap();
    });
    assert_eq!(authority::mode(root).unwrap(), "control-plane");
}
