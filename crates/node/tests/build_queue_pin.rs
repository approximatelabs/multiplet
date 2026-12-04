//! Pins what the build queue writes and sends, byte for byte: the host requests, the
//! builds rows, the events, the control outbox and the failures log of a full build
//! (setup, seeds, size, a non-ASCII owner), a minimal failing one, one whose seed is not
//! here and one already in the image store. Record with BUILD_QUEUE_RECORD=1.
use controller::store;
use node::env::NodeEnv;
use nodecore::host_socket::serve_connection;
use serde_json::{json, Value};
use std::{os::unix::net::UnixListener, sync::mpsc, thread};

const RECORDED: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/build_queue.txt");
const T0: f64 = 1_795_550_000.0;

fn tag(c: &str) -> String {
    format!("img-sha256-{}", c.repeat(64))
}

fn dump(env: &NodeEnv, out: &mut String) {
    store::connect(&env.store, |db| {
        let c = db.connection();
        for row in ::store::testing::rows(c, "SELECT tag,image,base,setup,seed,config,phase,error,workspace,submitted_by,operation_id IS NOT NULL,attempts,size_mib,created,updated FROM builds ORDER BY tag", [], |r| {
            Ok((0..15).map(|i| match r.get_ref(i).unwrap() {
                rusqlite::types::ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
                other => format!("{other:?}"),
            }).collect::<Vec<_>>().join(" | "))
        })? {
            out.push_str(&format!("row {row}\n"));
        }
        for row in ::store::testing::rows(c, "SELECT kind,body,at FROM events ORDER BY rowid", [], |r| {
            Ok(format!("{} {} {}", r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, f64>(2)?))
        })? {
            out.push_str(&format!("event {row}\n"));
        }
        for row in ::store::testing::rows(c, "SELECT scope,workspace,sequence,body FROM control_outbox ORDER BY scope", [], |r| {
            Ok(format!("{} {} {} {}", r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, String>(3)?))
        })? {
            out.push_str(&format!("outbox {row}\n"));
        }
        Ok(())
    })
    .unwrap();
}

#[test]
fn the_build_queue_writes_and_sends_what_it_did() {
    let root = tempfile::tempdir().unwrap();
    let listener = UnixListener::bind(root.path().join("control.sock")).unwrap();
    let platform = root.path().join("platform.json");
    driver::system::atomic_json(&platform, &json!({"hostRoot": root.path()})).unwrap();
    let state = root.path().join("state");
    let store = nodecore::storage::Store::new(&state, controller::orchestration::intents::SCHEMA).unwrap();
    store.set("backend", &json!({"kind": "command", "platform": platform, "timeout": 5})).unwrap();
    let mut env = NodeEnv::open(&state).unwrap();
    env.fixed_clock = Some(T0);

    let setup = b"#!/bin/sh\necho caf\xc3\xa9\n";
    let setup_sha = {
        use sha2::Digest;
        sha2::Sha256::digest(setup).iter().map(|b| format!("{b:02x}")).collect::<String>()
    };
    std::fs::create_dir_all(state.join("assets")).unwrap();
    std::fs::write(state.join("assets").join(&setup_sha), setup).unwrap();
    let here = "d".repeat(64);
    let missing = "e".repeat(64);
    std::fs::create_dir_all(state.join("datasets").join(&here)).unwrap();
    std::fs::write(state.join("datasets").join(format!("{here}.json")), r#"{"files":1,"bytes":3}"#).unwrap();
    let images = nodecore::imagestore::ImageStore::new(&state).unwrap();
    let stored = nodecore::imagestore::ImageRecord { base: Some("golden".into()), setup: None, config: json!({"k": "ü"}),
        built_by: Some("zoë".into()), at: Some(T0 - 50.0) };
    images.put(&tag("f"), &stored).unwrap();

    let full = tag("a");
    let seed = json!({"data": {"digest": here, "mount": "/data/x"}, "aa": {"digest": here, "mount": "/a"}}).to_string();
    let rows: Vec<(String, Option<String>, Option<String>, Option<String>, Option<i64>, &str, i64)> = vec![
        (full.clone(), Some(setup_sha.clone()), Some(seed), Some("renée@example.com".into()), Some(2048), r#"{"ü":1}"#, 0),
        (tag("b"), None, None, None, None, "{}", 2),
        (tag("c"), None, Some(json!({"v": {"digest": missing, "mount": "/v"}}).to_string()), Some("x".into()), Some(0), "{}", 0),
        (tag("e"), None, Some(json!({"données": {"digest": here, "mount": "/d"}}).to_string()), None, None, "{}", 0),
        (tag("f"), None, None, None, None, "{}", 0),
    ];
    store::connect(&env.store, |db| {
        for (n, (tag, setup, seed, by, size, config, attempts)) in rows.iter().enumerate() {
            ::store::testing::write(db.connection(),
                "INSERT INTO builds(tag,image,base,setup,seed,config,phase,workspace,submitted_by,attempts,size_mib,created,updated) \
                 VALUES (?,'image','golden',?,?,?,'queued',?,?,?,?,?,?)",
                rusqlite::params![tag, setup, seed, config, controller::orchestration::builds::workspace(tag), by, attempts, size, T0 - 100.0 + n as f64, T0 - 100.0])?;
        }
        // Two failures due again: one waiting for room, one transient.
        for (tag, error) in [(tag("1"), "capacity: placement does not fit"), (tag("2"), "Temporary failure in name resolution")] {
            ::store::testing::write(db.connection(),
                "INSERT INTO builds(tag,image,base,config,phase,error,workspace,attempts,created,updated) \
                 VALUES (?,'image','golden','{}','failed',?,?,1,?,?)",
                rusqlite::params![tag, error, controller::orchestration::builds::workspace(&tag), T0 - 200.0, T0 - 100_000.0])?;
        }
        Ok(())
    })
    .unwrap();

    let (sent, seen) = mpsc::channel::<Value>();
    let a = full.clone();
    thread::spawn(move || {
        let polls = std::cell::Cell::new(0);
        for stream in listener.incoming() {
            let sent = sent.clone();
            let a = a.clone();
            let _ = serve_connection(stream.unwrap(), &state, |_| unreachable!(), |request| {
                sent.send(request.clone()).unwrap();
                if request["operation"] == "capabilities" {
                    return Ok(json!({"capabilities": [], "execution_authority": {"version": 1}}));
                }
                let operation = request["operation_id"].clone();
                if request["fleet_uid"] != format!("build-{a}") {
                    return Ok(json!({"code": "provider_failure", "operation_id": operation,
                        "error": "setup.sh for image image failed; last output:\nligne 1 é\n/home/x/secret path\nintentional failure"}));
                }
                polls.set(polls.get() + 1);
                if polls.get() == 1 {
                    return Ok(json!({"status": "pending", "operation_id": operation}));
                }
                let receipt = json!({"version": 1, "operation_id": operation, "action": "build", "uid": request["fleet_uid"],
                    "input_digest": nodecore::control::plan_digest(request).unwrap(), "permission": request["permission"], "effect": {}, "at": 0});
                Ok(json!({"status": "stopped", "operation_id": operation, "execution_receipt": receipt}))
            });
        }
    });

    let mut text = String::new();
    for (n, at) in [T0, T0 + 5.0, T0 + 10.0].into_iter().enumerate() {
        env.fixed_clock = Some(at);
        let answer = env.builds_tick(at);
        text.push_str(&format!("tick {n}: {:?}\n", answer.err().map(|e| e.to_string())));
        for request in seen.try_iter() {
            text.push_str(&format!("request {}\n", kernel::json::canonical_text(&request).unwrap()));
        }
        dump(&env, &mut text);
    }
    for t in [full.clone(), tag("b")] {
        let log = env.store.root.join(controller::orchestration::builds::workspace(&t)).join("failures.log");
        text.push_str(&format!("failures.log {t}: {:?}\n", std::fs::read_to_string(log).ok()));
    }
    text.push_str(&format!("image {full}: {}\n", serde_json::to_string(&images.get(&full).unwrap()).unwrap()));
    let setup_staged = env.store.root.join(controller::orchestration::builds::workspace(&full)).join("inputs/image/setup.sh");
    text.push_str(&format!("staged setup: {:?}\n", std::fs::read(setup_staged).ok().map(|b| b == setup)));

    // Operation ids are random: each is named by its order of appearance (and so is the
    // fleet name made of its first 15 characters, and the digest that binds it).
    let mut ids: Vec<String> = vec![];
    for word in text.split(|c: char| !c.is_ascii_hexdigit()).filter(|w| w.len() == 32) {
        if !ids.iter().any(|i| i == word) {
            ids.push(word.to_owned());
        }
    }
    for (n, id) in ids.iter().enumerate() {
        text = text.replace(id, &format!("<op{n}>")).replace(&id[..15], &format!("<op{n}:15>"));
    }
    text = text.replace(&root.path().display().to_string(), "<root>");
    if std::env::var_os("BUILD_QUEUE_RECORD").is_some() {
        std::fs::write(RECORDED, &text).unwrap();
        return;
    }
    let recorded = std::fs::read_to_string(RECORDED).unwrap();
    for (n, (got, want)) in text.lines().zip(recorded.lines()).enumerate() {
        assert!(got == want, "line {n} differs:\n got  {got}\n want {want}");
    }
    assert_eq!(text.lines().count(), recorded.lines().count());
}
