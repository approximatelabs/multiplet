//! A fleet's volumes prepared before its first start, pinned byte for byte with a real
//! dataset cache in the node's directory: each answer, the events it records
//! (`volumes.waiting`, `volumes.prepared`), what it stores and the directories it makes;
//! the versions a build waits for, and the versions a fleet wants sent.
#[path = "support/store.rs"]
mod store;
#[path = "support/node.rs"]
mod node;
#[path = "support/quiet.rs"]
mod quiet;
use ::controller::Controller;
use node::{node, Node};
use serde_json::{json, Value};
use std::path::Path;

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

/// Version `digest` in the cache: its files and its record.
fn cached(root: &Path, digest: &str, files: &[(&str, &str)]) {
    let dir = root.join("datasets").join(digest);
    for (name, text) in files {
        let path = dir.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    std::fs::create_dir_all(&dir).unwrap();
    let bytes: usize = files.iter().map(|(_, t)| t.len()).sum();
    std::fs::write(root.join("datasets").join(format!("{digest}.json")), json!({"files": files.len(), "bytes": bytes}).to_string()).unwrap();
}

/// Version `digest`'s pull failed.
fn failed(root: &Path, digest: &str) {
    let pulls = root.join("datasets").join(".pulls");
    std::fs::create_dir_all(&pulls).unwrap();
    let record = json!({"manifest": {"url": "http://192.0.2.1/m", "size": 1}, "blobs": [], "state": "failed", "error": "the source refused", "requested_at": 1.0, "failed_at": 1.0});
    std::fs::write(pulls.join(format!("{digest}.json")), record.to_string()).unwrap();
}

/// A one-VM fleet `f` (in `state`) with `volumes`.
fn manifest(state: &str, volumes: Value) -> Value {
    json!({"apiVersion": "fleet/v1alpha1", "kind": "Fleet", "metadata": {"name": "f"}, "spec": {
        "command": "test", "state": state, "lifetime": {"seconds": 3600}, "volumes": volumes,
        "images": {"worker": {"image": format!("img-sha256-{}", "0".repeat(64))}},
        "vms": [{"id": "w0", "image": "worker", "memoryMiB": 512, "vcpu": 1}], "diskQuota": {"diskMiB": 1024},
        "agents": [{"id": "a0", "vm": "w0"}]}})
}

fn seed(digest: &str) -> Value {
    json!({"dataset": "d", "digest": digest})
}

fn rows(c: &Controller<Node>, sql: &str) -> Vec<String> {
    c.connect(|db| {
        let mut rows = db.connection().prepare(sql).unwrap();
        Ok(rows.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect())
    })
    .unwrap()
}

/// What the store holds apart from the fleet's document, and the files under `work`.
fn stored(c: &Controller<Node>, work: &Path) -> Vec<String> {
    let mut out = vec![];
    for sql in [
        "SELECT 'event '||coalesce(fleet,'-')||' '||kind||' '||body FROM events ORDER BY seq",
        "SELECT 'intent '||scope||' '||body FROM intents ORDER BY seq",
        "SELECT 'head fleet:'||uid||' '||intent FROM fleets WHERE intent IS NOT NULL UNION ALL SELECT 'head '||scope||' '||state FROM intent_heads ORDER BY 1",
        "SELECT 'setting '||key||' '||value FROM (SELECT key,value FROM settings UNION ALL SELECT 'recovery:'||uid,recovery FROM fleets WHERE recovery IS NOT NULL UNION ALL SELECT 'start_cancels:'||uid,start_cancels FROM fleets WHERE start_cancels IS NOT NULL UNION ALL SELECT 'stages:'||name,stages FROM fleets WHERE stages IS NOT NULL UNION ALL SELECT 'placement:'||name,placement FROM fleets WHERE placement IS NOT NULL) ORDER BY key",
    ] {
        out.extend(rows(c, sql));
    }
    let mut files: Vec<String> = walk(work).into_iter().map(|p| format!("file {}", p.strip_prefix(work).unwrap().display())).collect();
    files.sort();
    out.extend(files);
    out
}

fn walk(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut out = vec![];
    for entry in std::fs::read_dir(dir).into_iter().flatten().map(Result::unwrap) {
        out.push(entry.path());
        if entry.file_type().unwrap().is_dir() {
            out.extend(walk(&entry.path()));
        }
    }
    out
}

fn answer<T: serde::Serialize>(answer: controller::Result<T>) -> String {
    match answer {
        Ok(answer) => serde_json::to_string(&answer).unwrap(),
        Err(e) => format!("{} {}", e.class, e.text),
    }
}

fn scrub(c: &Controller<Node>, text: &str) -> String {
    let mut text = text.replace(&c.root().display().to_string(), "DIR");
    for uid in rows(c, "SELECT uid FROM fleets") {
        text = text.replace(&uid, "UID");
    }
    let text = regex::Regex::new(r"1[0-9]{9}(\.[0-9]+)?").unwrap().replace_all(&text, "NOW");
    // Whether a copy is a reflink is the temporary directory's file system.
    regex::Regex::new(r#""reflink":(true|false)"#).unwrap().replace_all(&text, r#""reflink":R"#).into_owned()
}

/// Fleet `f` with `volumes` submitted (`state`), the cache made by `cache`, then each
/// call's answer and, when it changed them, the store and the fleet's files.
fn outcome(state: &str, volumes: Value, cache: impl FnOnce(&Path, &Path), calls: &[&dyn Fn(&Controller<Node>, &Path) -> String]) -> String {
    let dir = tempfile::tempdir().unwrap();
    let c = node(dir.path());
    let a = c.command("submit", Some(&json!({"manifest": manifest(state, volumes)})), None);
    assert!(a.is_ok(), "{:?}", a.err().map(|e| e.error.text));
    let work = dir.path().join("projects").join("f");
    cache(dir.path(), &work);
    let mut out = vec![];
    for call in calls {
        let before = stored(&c, &work);
        out.push(call(&c, &work));
        let after = stored(&c, &work);
        if after == before {
            out.push("unchanged".into());
        } else {
            out.extend(after);
        }
    }
    scrub(&c, &out.join("\n"))
}

fn prepare(c: &Controller<Node>, work: &Path) -> String {
    answer(c.prepare_volumes(&c.fleet("f").unwrap(), work))
}
fn wanted(c: &Controller<Node>, _: &Path) -> String {
    answer(c.datasets_wanted(&c.view("f").unwrap()))
}
fn build_waits(c: &Controller<Node>, _: &Path) -> String {
    let seeds: Vec<(String, String, String)> = [A, B].iter().map(|d| ("build seed v".into(), "v".into(), d.to_string())).collect();
    answer(c.wait_for_versions(&seeds, "build t"))
}

fn scenarios() -> Vec<(&'static str, String)> {
    let none = |_: &Path, _: &Path| ();
    let a = |root: &Path, _: &Path| cached(root, A, &[("x.txt", "hello"), ("sub/y.txt", "world!")]);
    let both = |root: &Path, w: &Path| {
        a(root, w);
        cached(root, B, &[("z", "zz")]);
    };
    let rw = || json!({"v": {"mount": "/v", "seed": seed(A)}});
    vec![
        ("no volumes", outcome("stopped", json!({}), none, &[&prepare])),
        ("an empty volume", outcome("stopped", json!({"v": {"mount": "/v"}}), none, &[&prepare, &prepare])),
        ("a seeded volume", outcome("stopped", rw(), a, &[&prepare, &prepare])),
        ("a read-only seeded volume", outcome("stopped", json!({"v": {"mount": "/v", "readOnly": true, "seed": seed(A)}}), a, &[&prepare])),
        ("a private seeded volume", outcome("stopped", json!({"v": {"mount": "/v", "scope": "vm", "seed": seed(A)}}), a, &[&prepare])),
        ("a private volume whose version has vms", outcome("stopped", json!({"v": {"mount": "/v", "scope": "vm", "seed": seed(A)}}),
            |root, _| cached(root, A, &[("vms/x", "1")]), &[&prepare])),
        ("several volumes", outcome("stopped", json!({"v": {"mount": "/v", "seed": seed(A)}, "w": {"mount": "/w", "seed": seed(B)}, "e": {"mount": "/e"}, "r": {"mount": "/r", "readOnly": true, "seed": seed(B)}}), both, &[&prepare])),
        ("a volume already made", outcome("stopped", rw(), |root, w| { a(root, w); std::fs::create_dir_all(w.join("volumes").join("v")).unwrap(); }, &[&prepare])),
        ("a version not here", outcome("stopped", rw(), none, &[&prepare, &prepare, &wanted])),
        ("a version not here, then here", outcome("stopped", rw(), none, &[&prepare, &|c: &Controller<Node>, w: &Path| { cached(c.root(), A, &[("x", "1")]); prepare(c, w) }])),
        ("a version whose pull failed", outcome("stopped", rw(), |root, _| failed(root, A), &[&prepare, &wanted])),
        ("two versions, one here", outcome("stopped", json!({"v": {"mount": "/v", "seed": seed(A)}, "w": {"mount": "/w", "seed": seed(B)}}), a, &[&prepare])),
        ("copies over the disk quota", outcome("stopped", rw(), |root, _| { cached(root, A, &[("big", "x")]); std::fs::write(root.join("datasets").join(format!("{A}.json")), r#"{"files": 1, "bytes": 2147483648}"#).unwrap() }, &[&prepare])),
        ("a running fleet wants its versions", outcome("running", json!({"v": {"mount": "/v", "seed": seed(A)}, "w": {"mount": "/w", "seed": seed(B)}}), a, &[&wanted])),
        ("a stopped fleet wants none", outcome("stopped", rw(), none, &[&wanted])),
        ("a build waits for its versions", outcome("stopped", json!({}), none, &[&build_waits])),
        ("a build's versions here", outcome("stopped", json!({}), both, &[&build_waits])),
        ("a build's version failed", outcome("stopped", json!({}), |root, w| { a(root, w); failed(root, B) }, &[&build_waits])),
    ]
}

/// Recorded on the code before the dataset cache was called directly.
const PINS: &[(&str, &str)] = &[
    ("no volumes", r#"null
unchanged"#),
    ("an empty volume", r#"null
event f spec.changed {"generation":1}
event f control.changed {"constraints":[],"effective":"stopped","epoch":1,"requested":"stopped","sequence":1}
event f volumes.prepared {"volumes":{"v":{"bytes":0,"files":0}}}
intent fleet:UID [{"t":"create","name":"f","generation":1,"requested":"stopped","lifetime_s":3600.0}]
head fleet:UID {"name":"f","generation":1,"requested":"stopped","stop_reason":"requested","stopped_at":NOW,"lifetime_s":3600.0,"ceiling_s":null,"constraints":{},"effective":"stopped","flips":0,"epoch_seq":0,"seq":1,"epoch":1}
setting backend {"platform":"DIR/platform.json"}
file agents
file agents/control
file agents/control/pause.json
file volumes
file volumes/v
null
unchanged"#),
    ("a seeded volume", r#"null
event f spec.changed {"generation":1}
event f control.changed {"constraints":[],"effective":"stopped","epoch":1,"requested":"stopped","sequence":1}
event f volumes.prepared {"volumes":{"v":{"bytes":11,"dataset":"d@latest","digest":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","files":2,"reflink":R}}}
intent fleet:UID [{"t":"create","name":"f","generation":1,"requested":"stopped","lifetime_s":3600.0}]
head fleet:UID {"name":"f","generation":1,"requested":"stopped","stop_reason":"requested","stopped_at":NOW,"lifetime_s":3600.0,"ceiling_s":null,"constraints":{},"effective":"stopped","flips":0,"epoch_seq":0,"seq":1,"epoch":1}
setting backend {"platform":"DIR/platform.json"}
file agents
file agents/control
file agents/control/pause.json
file volumes
file volumes/v
file volumes/v/sub
file volumes/v/sub/y.txt
file volumes/v/x.txt
null
unchanged"#),
    ("a read-only seeded volume", r#"null
unchanged"#),
    ("a private seeded volume", r#"null
event f spec.changed {"generation":1}
event f control.changed {"constraints":[],"effective":"stopped","epoch":1,"requested":"stopped","sequence":1}
event f volumes.prepared {"volumes":{"v":{"bytes":11,"dataset":"d@latest","digest":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","files":2,"reflink":R}}}
intent fleet:UID [{"t":"create","name":"f","generation":1,"requested":"stopped","lifetime_s":3600.0}]
head fleet:UID {"name":"f","generation":1,"requested":"stopped","stop_reason":"requested","stopped_at":NOW,"lifetime_s":3600.0,"ceiling_s":null,"constraints":{},"effective":"stopped","flips":0,"epoch_seq":0,"seq":1,"epoch":1}
setting backend {"platform":"DIR/platform.json"}
file agents
file agents/control
file agents/control/pause.json
file volumes
file volumes/v
file volumes/v/sub
file volumes/v/sub/y.txt
file volumes/v/x.txt"#),
    ("a private volume whose version has vms", r#"ControlError volumes.v.seed: dataset d@latest (aaaaaaaaaaaa) has a top-level vms entry, which scope vm reserves for each VM's directory
event f spec.changed {"generation":1}
event f control.changed {"constraints":[],"effective":"stopped","epoch":1,"requested":"stopped","sequence":1}
event f control.changed {"constraints":[{"cause":"build_failed","clear_authority":"build","created_at":NOW,"key":"build-failed","latched":true,"owner":"build","reason":"volumes.v.seed: dataset d@latest (aaaaaaaaaaaa) has a top-level vms entry, which scope vm reserves for each VM's directory","request_id":null,"scope":"fleet","version":1}],"effective":"stopped","epoch":1,"requested":"stopped","sequence":2}
intent fleet:UID [{"t":"create","name":"f","generation":1,"requested":"stopped","lifetime_s":3600.0}]
intent fleet:UID [{"t":"constraint_set","key":"build-failed","owner":"build","cause":"build_failed","scope":"fleet","latched":true,"reason":"volumes.v.seed: dataset d@latest (aaaaaaaaaaaa) has a top-level vms entry, which scope vm reserves for each VM's directory","created_at":null,"request_id":null}]
head fleet:UID {"name":"f","generation":1,"requested":"stopped","stop_reason":"requested","stopped_at":NOW,"lifetime_s":3600.0,"ceiling_s":null,"constraints":{"build-failed":{"t":"constraint_set","key":"build-failed","owner":"build","cause":"build_failed","scope":"fleet","latched":true,"reason":"volumes.v.seed: dataset d@latest (aaaaaaaaaaaa) has a top-level vms entry, which scope vm reserves for each VM's directory","created_at":NOW,"request_id":null}},"effective":"stopped","flips":0,"epoch_seq":0,"seq":2,"epoch":1}
setting backend {"platform":"DIR/platform.json"}
file agents
file agents/control
file agents/control/pause.json"#),
    ("several volumes", r#"null
event f spec.changed {"generation":1}
event f control.changed {"constraints":[],"effective":"stopped","epoch":1,"requested":"stopped","sequence":1}
event f volumes.prepared {"volumes":{"e":{"bytes":0,"files":0},"v":{"bytes":11,"dataset":"d@latest","digest":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","files":2,"reflink":R},"w":{"bytes":2,"dataset":"d@latest","digest":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","files":1,"reflink":R}}}
intent fleet:UID [{"t":"create","name":"f","generation":1,"requested":"stopped","lifetime_s":3600.0}]
head fleet:UID {"name":"f","generation":1,"requested":"stopped","stop_reason":"requested","stopped_at":NOW,"lifetime_s":3600.0,"ceiling_s":null,"constraints":{},"effective":"stopped","flips":0,"epoch_seq":0,"seq":1,"epoch":1}
setting backend {"platform":"DIR/platform.json"}
file agents
file agents/control
file agents/control/pause.json
file volumes
file volumes/e
file volumes/v
file volumes/v/sub
file volumes/v/sub/y.txt
file volumes/v/x.txt
file volumes/w
file volumes/w/z"#),
    ("a volume already made", r#"null
unchanged"#),
    ("a version not here", r#"Pending the fleet's volumes are waiting on dataset d@latest (aaaaaaaaaaaa) (the control plane has not asked this node to pull it)
event f spec.changed {"generation":1}
event f control.changed {"constraints":[],"effective":"stopped","epoch":1,"requested":"stopped","sequence":1}
event f volumes.waiting {"digests":["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"]}
intent fleet:UID [{"t":"create","name":"f","generation":1,"requested":"stopped","lifetime_s":3600.0}]
head fleet:UID {"name":"f","generation":1,"requested":"stopped","stop_reason":"requested","stopped_at":NOW,"lifetime_s":3600.0,"ceiling_s":null,"constraints":{},"effective":"stopped","flips":0,"epoch_seq":0,"seq":1,"epoch":1}
setting backend {"platform":"DIR/platform.json"}
file agents
file agents/control
file agents/control/pause.json
Pending the fleet's volumes are waiting on dataset d@latest (aaaaaaaaaaaa) (the control plane has not asked this node to pull it)
unchanged
[]
unchanged"#),
    ("a version not here, then here", r#"Pending the fleet's volumes are waiting on dataset d@latest (aaaaaaaaaaaa) (the control plane has not asked this node to pull it)
event f spec.changed {"generation":1}
event f control.changed {"constraints":[],"effective":"stopped","epoch":1,"requested":"stopped","sequence":1}
event f volumes.waiting {"digests":["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"]}
intent fleet:UID [{"t":"create","name":"f","generation":1,"requested":"stopped","lifetime_s":3600.0}]
head fleet:UID {"name":"f","generation":1,"requested":"stopped","stop_reason":"requested","stopped_at":NOW,"lifetime_s":3600.0,"ceiling_s":null,"constraints":{},"effective":"stopped","flips":0,"epoch_seq":0,"seq":1,"epoch":1}
setting backend {"platform":"DIR/platform.json"}
file agents
file agents/control
file agents/control/pause.json
null
event f spec.changed {"generation":1}
event f control.changed {"constraints":[],"effective":"stopped","epoch":1,"requested":"stopped","sequence":1}
event f volumes.waiting {"digests":["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"]}
event f volumes.prepared {"volumes":{"v":{"bytes":1,"dataset":"d@latest","digest":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","files":1,"reflink":R}}}
intent fleet:UID [{"t":"create","name":"f","generation":1,"requested":"stopped","lifetime_s":3600.0}]
head fleet:UID {"name":"f","generation":1,"requested":"stopped","stop_reason":"requested","stopped_at":NOW,"lifetime_s":3600.0,"ceiling_s":null,"constraints":{},"effective":"stopped","flips":0,"epoch_seq":0,"seq":1,"epoch":1}
setting backend {"platform":"DIR/platform.json"}
file agents
file agents/control
file agents/control/pause.json
file volumes
file volumes/v
file volumes/v/x"#),
    ("a version whose pull failed", r#"ControlError volumes.v: dataset d@latest (aaaaaaaaaaaa) could not be pulled: the source refused
unchanged
[]
unchanged"#),
    ("two versions, one here", r#"Pending the fleet's volumes are waiting on dataset d@latest (bbbbbbbbbbbb) (the control plane has not asked this node to pull it)
event f spec.changed {"generation":1}
event f control.changed {"constraints":[],"effective":"stopped","epoch":1,"requested":"stopped","sequence":1}
event f volumes.waiting {"digests":["bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"]}
intent fleet:UID [{"t":"create","name":"f","generation":1,"requested":"stopped","lifetime_s":3600.0}]
head fleet:UID {"name":"f","generation":1,"requested":"stopped","stop_reason":"requested","stopped_at":NOW,"lifetime_s":3600.0,"ceiling_s":null,"constraints":{},"effective":"stopped","flips":0,"epoch_seq":0,"seq":1,"epoch":1}
setting backend {"platform":"DIR/platform.json"}
file agents
file agents/control
file agents/control/pause.json"#),
    ("copies over the disk quota", r#"ControlError storage.v.seed: the dataset (2,147,483,648 bytes, 1 files) does not fit the fleet's disk quota of 1,024 MiB (1,073,741,824 bytes): raise storage.quota.diskMiB, or mount the dataset read-only in a volume of its own (a read-only volume is not copied)
event f spec.changed {"generation":1}
event f control.changed {"constraints":[],"effective":"stopped","epoch":1,"requested":"stopped","sequence":1}
event f control.changed {"constraints":[{"cause":"build_failed","clear_authority":"build","created_at":NOW,"key":"build-failed","latched":true,"owner":"build","reason":"storage.v.seed: the dataset (2,147,483,648 bytes, 1 files) does not fit the fleet's disk quota of 1,024 MiB (1,073,741,824 bytes): raise storage.quota.diskMiB, or mount the dataset read-only in a volume of its own (a read-only volume is not copied)","request_id":null,"scope":"fleet","version":1}],"effective":"stopped","epoch":1,"requested":"stopped","sequence":2}
intent fleet:UID [{"t":"create","name":"f","generation":1,"requested":"stopped","lifetime_s":3600.0}]
intent fleet:UID [{"t":"constraint_set","key":"build-failed","owner":"build","cause":"build_failed","scope":"fleet","latched":true,"reason":"storage.v.seed: the dataset (2,147,483,648 bytes, 1 files) does not fit the fleet's disk quota of 1,024 MiB (1,073,741,824 bytes): raise storage.quota.diskMiB, or mount the dataset read-only in a volume of its own (a read-only volume is not copied)","created_at":null,"request_id":null}]
head fleet:UID {"name":"f","generation":1,"requested":"stopped","stop_reason":"requested","stopped_at":NOW,"lifetime_s":3600.0,"ceiling_s":null,"constraints":{"build-failed":{"t":"constraint_set","key":"build-failed","owner":"build","cause":"build_failed","scope":"fleet","latched":true,"reason":"storage.v.seed: the dataset (2,147,483,648 bytes, 1 files) does not fit the fleet's disk quota of 1,024 MiB (1,073,741,824 bytes): raise storage.quota.diskMiB, or mount the dataset read-only in a volume of its own (a read-only volume is not copied)","created_at":NOW,"request_id":null}},"effective":"stopped","flips":0,"epoch_seq":0,"seq":2,"epoch":1}
setting backend {"platform":"DIR/platform.json"}
file agents
file agents/control
file agents/control/pause.json"#),
    ("a running fleet wants its versions", r#"["bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"]
unchanged"#),
    ("a stopped fleet wants none", r#"[]
unchanged"#),
    ("a build waits for its versions", r#"Pending build t waiting on dataset v (aaaaaaaaaaaa) (the control plane has not asked this node to pull it); dataset v (bbbbbbbbbbbb) (the control plane has not asked this node to pull it)
unchanged"#),
    ("a build's versions here", r#"null
unchanged"#),
    ("a build's version failed", r#"ControlError build seed v: dataset v (bbbbbbbbbbbb) could not be pulled: the source refused
unchanged"#),
];

#[test]
fn volumes_answer_and_store_as_pinned() {
    let got = scenarios();
    if std::env::var_os("PIN_PRINT").is_some() {
        for (name, out) in &got {
            println!("    ({name:?}, r#\"{out}\"#),");
        }
    }
    assert_eq!(got.len(), PINS.len());
    for ((name, out), (pinned, want)) in got.iter().zip(PINS) {
        assert_eq!(name, pinned);
        assert_eq!(out, want, "{name}");
    }
}

#[test]
fn tags_answer_as_pinned() {
    let dir = tempfile::tempdir().unwrap();
    let c = node(dir.path());
    let images = nodecore::imagestore::ImageStore::new(dir.path()).unwrap();
    for tag in [format!("img-sha256-{}", "2".repeat(64)), format!("img-sha256-{}", "1".repeat(64))] {
        let record = nodecore::imagestore::ImageRecord { base: Some("golden".into()), config: json!({"k": 1}), built_by: Some("x".into()), at: Some(5.0), ..Default::default() };
        images.put(&tag, &record).unwrap();
    }
    let tags = serde_json::to_string(&c.command("tags", None, None).unwrap()).unwrap();
    assert_eq!(tags, r#"[{"tag":"img-sha256-1111111111111111111111111111111111111111111111111111111111111111","metadata":{"base":"golden","setup":null,"config":{"k":1},"built_by":"x","at":5.0}},{"tag":"img-sha256-2222222222222222222222222222222222222222222222222222222222222222","metadata":{"base":"golden","setup":null,"config":{"k":1},"built_by":"x","at":5.0}}]"#);
}

/// The dataset versions the cache keeps: a running fleet's seeded volume and the seeds of
/// queued and building builds, each once, in order; a failed build's seed is not kept.
#[test]
fn dataset_pins_are_as_pinned() {
    let dir = tempfile::tempdir().unwrap();
    let c = node(dir.path());
    let doc = manifest("running", json!({"v": {"mount": "/v", "seed": seed(B)}}));
    c.connect(|db| {
        let sql = db.connection();
        quiet::fleet(sql, dir.path(), "f", "running", "live", &doc);
        for (tag, phase, digest) in [("t1", "queued", A), ("t2", "building", B), ("t3", "failed", "cccc")] {
            let seed = json!({"v": {"digest": digest, "mount": "/v"}}).to_string();
            sql.execute("INSERT INTO builds(tag,image,base,config,phase,workspace,submitted_by,created,updated,seed) VALUES(?1,'worker','golden','{}',?2,'work','build-submit',0,0,?3)",
                        [tag, phase, seed.as_str()]).unwrap();
        }
        Ok(())
    })
    .unwrap();
    let pins = serde_json::to_string(&c.dataset_pins().unwrap()).unwrap();
    // Recorded on the code where the pins were a list of dynamic values.
    assert_eq!(pins, format!(r#"["{A}","{B}"]"#));
}
