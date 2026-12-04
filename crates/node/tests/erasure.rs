//! Behavioural tests for deletion fence ordering, deletion leaks (US-14), and end-to-end
//! canary erasure across node + public API state and host roots.
use driver::doc::DocExt as _;
use nodecore::{deletion_fence, erasure_check};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

#[path = "../../nodecore/tests/support/fake_host.rs"]
mod fake_host;
#[path = "support/lane.rs"]
mod lane;

/// A DELETE of `fleet`: VerificationPending at once, the receipt after the lane's turn.
fn deleted(control: &Path, c: &controller::Controller<node::env::NodeEnv>, fleet: &str) -> Value {
    let pending = node::forget::Forget { c }.forget(fleet, false, false, &[]).unwrap_err();
    assert_eq!(pending.class, "VerificationPending", "{pending}");
    lane::after_lane(control, || node::forget::Forget { c }.forget(fleet, false, false, &[])).unwrap()
}

fn serve_host(control: PathBuf, host: PathBuf) {
    let socket = host.join("control.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    std::thread::spawn(move || {
        for client in listener.incoming().flatten() {
            let control = control.clone();
            let host = host.clone();
            std::thread::spawn(move || {
            let _ = nodecore::host_socket::serve_connection(client, &control.clone(), |_| unreachable!(), move |request| {
                let op = request.item("operation")?.str();
                if op == "capabilities" {
                    return Ok(fake_host::advertised(&[
                        "start", "stop", "reconcile", "recover", "message", "messages",
                        "observe", "cold_stop", "build", "volumes", "connection_logging",
                        "network_isolation", "setup_internet", "vm_startup", "agent_apps",
                    ]));
                }
                if op == "datasets" {
                    return Ok(serde_json::json!({ "changed" : false }));
                }
                if op == "storage" && host.join("real-eraser").exists() {
                    if let Some(answer) = real_eraser(&control, &request) {
                        // A writer that outlives the host's erasure, once (`late_packer`).
                        let late = host.join("late-writer");
                        if request.item("action")?.str() == "forget" && !request.item("dry_run")?.truthy() && late.exists() {
                            let argv: Vec<String> = serde_json::from_slice(&std::fs::read(&late).unwrap()).unwrap();
                            std::fs::remove_file(&late).unwrap();
                            let _ = std::process::Command::new(&argv[0]).args(&argv[1..]).output().unwrap();
                        }
                        return answer;
                    }
                }
                if op == "storage" {
                    let action = request.item("action")?.str();
                    let fleet = request.item("fleet")?.str();
                    let uid = request.item("uid")?.str();
                    let archive = control.join("run-archives");
                    if action == "forget" {
                        let dry = request.item("dry_run")?.truthy();
                        let work = control.join("projects").join(&fleet);
                        if dry {
                            let (files, bytes) = node::forget::files(&work)?;
                            return Ok(serde_json::json!({
                                "uid" : uid.as_str(),
                                "files" : files,
                                "bytes" : bytes,
                                "records" : Value::dict(),
                                "record_bytes" : 0,
                                "former" : if host.join("former").exists() { Value::Array(vec![Value::from(format!("jobs/{fleet}-réessai"))]) } else { Value::list() },
                            }));
                        }
                        if host.join("refuse").exists() {
                            return Ok(serde_json::json!({ "forgotten" : false }));
                        }
                        if !matches!(deletion_fence::status(&work)?.as_slice(), b"F" | b"V") {
                            return Err(driver::errors::Error::control("fleet deletion has not fenced its writers"));
                        }
                        node::forget::remove(&work)?;
                        node::forget::remove(&archive.join(&fleet))?;
                        // Erase host-side job files belonging to this fleet.
                        let work_str = work.display().to_string();
                        if let Ok(entries) = std::fs::read_dir(host.join("jobs")) {
                            for e in entries.flatten() {
                                if let Ok(txt) = std::fs::read_to_string(e.path().join("request.json")) {
                                    if txt.contains(&work_str) || (!uid.is_empty() && txt.contains(&uid)) {
                                        node::forget::remove(&e.path())?;
                                    }
                                }
                            }
                        }
                        let _ = multiplet_meter::effects::fleets::erase(&control, &fleet, false);
                        return Ok(serde_json::json!({ "forgotten" : true, "former" : Value::list() }));
                    }
                    if action == "verify-forget" {
                        // As the host service checks (host_forget::Eraser::verify).
                        let former: Vec<String> = match request.find("former")? {
                            Some(Value::Array(paths)) => paths.iter().map(|p| p.str()).collect(),
                            _ => vec![],
                        };
                        if host.join("pending").exists() {
                            return Ok(serde_json::json!({ "pending" : true, "reason" : "réindexation en cours" }));
                        }
                        if !erasure_check::truncate_wal(&host.join("resources.sqlite"))? {
                            return Ok(serde_json::json!({ "pending" : true, "reason" : "ledger WAL" }));
                        }
                        let mut remains = erasure_check::absent(std::iter::once(archive.join(&fleet)).chain(erasure_check::host_staging(&host, &former)?));
                        remains.extend(erasure_check::host_rows(&host, &uid)?);
                        let remaining = remains.iter().map(|r| serde_json::json!({ "path" : r.path.as_path(), "reason" : r.reason.as_str() })).collect();
                        return Ok(serde_json::json!({ "clean" : remains.is_empty(), "remaining" : Value::Array(remaining) }));
                    }
                }
                fake_host::call(request)
            });
            });
        }
    });
}

fn setup_node() -> (tempfile::TempDir, PathBuf, PathBuf) {
    setup_node_at(tempfile::tempdir().unwrap())
}

fn setup_node_at(dir: tempfile::TempDir) -> (tempfile::TempDir, PathBuf, PathBuf) {
    let control = dir.path().join("control");
    let host = dir.path().join("host");
    std::fs::create_dir_all(&host).unwrap();
    let platform = dir.path().join("platform.json");
    std::fs::write(
        &platform,
        json!({
            "hostRoot": host,
            "controlRoot": control,
            "capacity": {"cpu": 8, "memoryMiB": 16384, "vms": 8}
        })
        .to_string(),
    )
    .unwrap();
    let store = nodecore::storage::Store::new(&control, controller::orchestration::intents::SCHEMA).unwrap();
    store
        .set("backend", &serde_json::json!({"kind" : "command", "platform" : platform.as_path()}))
        .unwrap();
    store
        .set("capacity", &driver::doc::loads(r#"{"cpu": 8, "memoryMiB": 16384, "vms": 8}"#).unwrap())
        .unwrap();
    serve_host(control.clone(), host.clone());
    (dir, control, host)
}

fn create_stopped_fleet(control: &Path, fleet: &str, uid: &str, spec: &Value) {
    let work = control.join("projects").join(fleet);
    std::fs::create_dir_all(&work).unwrap();
    let store = nodecore::storage::Store::new(control, controller::orchestration::intents::SCHEMA).unwrap();
    store
        .connect(|db| {
            db.execute(
                "INSERT INTO fleets(name,uid,generation,observed_generation,active_seconds,prepared,created,updated,workspace) \
                 VALUES(?,?,1,1,0,1,100,100,?)",
                &[
                    rusqlite::types::Value::Text(fleet.into()),
                    rusqlite::types::Value::Text(uid.into()),
                    rusqlite::types::Value::Text(format!("projects/{fleet}")),
                ],
            )?;
            db.execute(
                "INSERT OR REPLACE INTO revisions(fleet,generation,spec,at) VALUES(?,1,?,100)",
                &[rusqlite::types::Value::Text(fleet.into()), rusqlite::types::Value::Text(spec.to_string())],
            )?;
            let head = json!({
                "requested": "stopped",
                "effective": "stopped",
                "seq": 1,
                "epoch": 1,
                "stopped_at": 101.0,
                "stop_reason": "requested",
                "constraints": {}
            });
            db.execute(
                "UPDATE fleets SET intent=?2 WHERE uid=?1",
                &[
                    rusqlite::types::Value::Text(uid.to_string()),
                    rusqlite::types::Value::Text(head.to_string()),
                ],
            )?;
            Ok(())
        })
        .unwrap();
}

fn minimal_spec(fleet: &str) -> Value {
    json!({
        "apiVersion": "fleet/v1",
        "kind": "Fleet",
        "metadata": {"name": fleet},
        "spec": {
            "command": "Wait.",
            "lifetime": {"seconds": 600},
            "images": {"worker": {"base": "golden"}},
            "vms": [{"id": "vm-0", "image": "worker", "vcpu": 1, "memoryMiB": 512}],
            "agents": [{"id": "a", "vm": "vm-0"}]
        }
    })
}

#[test]
fn a_drained_running_fleet_can_be_erased() {
    let (_dir, control, host) = setup_node();
    multiplet_config::set_thread(multiplet_config::config_with(json!({"storage.admission_watermark_pct": 100.0})));
    let fleet = "0190aaaa-0000-7000-8000-00000000a010";
    let manifest = driver::doc::loads(&json!({
        "apiVersion": "fleet/v1alpha1", "kind": "Fleet", "metadata": {"name": fleet, "labels": {}},
        "spec": {"command": "Wait.", "state": "running", "lifetime": {"seconds": 600}, "priority": 0,
                 "images": {"worker": {"base": "golden"}},
                 "vms": [{"id": "vm-0", "image": "worker", "vcpu": 1, "memoryMiB": 512}],
                 "agents": [{"id": "a", "vm": "vm-0"}]}
    }).to_string()).unwrap();
    let c = node::env::controller(node::env::NodeEnv::open(&control).unwrap());
    let command = |action: &str, payload: Value| c.command(action, Some(&payload), Some("local")).unwrap();
    command("submit", serde_json::json!({"manifest" : manifest}));
    let reach = |phase: &str| {
        for _ in 0..10 {
            if c.fleet(fleet).unwrap().phase.as_str() == phase { return; }
            command("tick", Value::dict());
        }
        panic!("fleet never reached {phase}: {:?}", c.fleet(fleet).unwrap());
    };
    reach("running");
    let drain = command("maintenance", Value::dict());
    assert_eq!(drain.item("stop_requested").unwrap(), &Value::str_list(&[fleet]));
    reach("stopped");
    command("stop", serde_json::json!({"name" : fleet, "reason" : "requested"}));

    deleted(&control, &c, fleet);
    let audit = erasure_check::audit(&control, &host, &control.join("run-archives"), fleet, "", None).unwrap();
    assert!(audit.clean, "{:?}", audit);
}

#[test]
fn a_failed_delete_commit_does_not_brick_a_live_fleet() {
    let (_dir, control, _host) = setup_node();
    let fleet = "0190aaaa-0000-7000-8000-00000000a001";
    let uid = "11111111111111111111111111111111";
    let work = control.join("projects").join(fleet);
    create_stopped_fleet(&control, fleet, uid, &minimal_spec(fleet));

    // Abort the delete SQLite transaction before commit (same effect as a crash before commit).
    let store = nodecore::storage::Store::new(&control, controller::orchestration::intents::SCHEMA).unwrap();
    store
        .connect(|db| {
            db.executescript(
                "CREATE TRIGGER fail_delete BEFORE DELETE ON fleets \
                 BEGIN SELECT RAISE(ABORT, 'simulated crash before commit'); END;",
            )
        })
        .unwrap();

    let env = node::env::NodeEnv::open(&control).unwrap();
    let c = node::env::controller(env);
    let err = node::forget::Forget { c: &c }.forget(fleet, false, false, &[]).unwrap_err();
    assert!(err.to_string().contains("simulated crash before commit"), "{err}");

    // The fleet is still live in SQLite and its writer fence must NOT have been closed.
    store
        .connect(|db| db.executescript("DROP TRIGGER fail_delete;"))
        .unwrap();
    assert!(
        !store
            .rows("SELECT 1 FROM fleets WHERE name=?", &[rusqlite::types::Value::Text(fleet.into())])
            .unwrap()
            .is_empty(),
        "live fleet row must survive an aborted delete commit"
    );
    assert!(
        !deletion_fence::closed(&work).unwrap(),
        "writer fence must stay open when the delete commit did not happen"
    );
    assert_eq!(
        deletion_fence::writer(&work, || Ok::<_, nodecore::Error>(42)).unwrap(),
        42,
        "writers must not be fenced after an aborted delete commit"
    );
}

#[test]
fn a_crash_after_delete_commit_before_fence_seal_resumes_cleanly() {
    use sha2::{Digest, Sha256};
    let (_dir, control, host) = setup_node();
    let fleet = "0190aaaa-0000-7000-8000-00000000a002";
    let uid = "22222222222222222222222222222222";
    let work = control.join("projects").join(fleet);
    create_stopped_fleet(&control, fleet, uid, &minimal_spec(fleet));

    // Simulate a crash right after SQLite committed the deletion job and BEFORE the fence was sealed.
    let key = format!("forget:{:x}", Sha256::digest(fleet.as_bytes()));
    let job = json!({
        "uid": uid,
        "builds": [],
        "host_paths": [],
        "versions": [],
        "paths": [],
        "receipt": {"files": 0, "bytes": 0, "records": {}, "record_bytes": 0}
    });
    let store = nodecore::storage::Store::new(&control, controller::orchestration::intents::SCHEMA).unwrap();
    store
        .connect(|db| {
            db.execute("DELETE FROM fleets WHERE name=?", &[rusqlite::types::Value::Text(fleet.into())])?;
            db.execute(
                "INSERT OR REPLACE INTO settings VALUES(?,?)",
                &[
                    rusqlite::types::Value::Text(key.clone()),
                    rusqlite::types::Value::Text(job.to_string()),
                ],
            )?;
            Ok(())
        })
        .unwrap();
    assert!(!deletion_fence::closed(&work).unwrap());

    // Retrying forget seals the fence, finishes erasure, and verifies clean.
    let env = node::env::NodeEnv::open(&control).unwrap();
    let c = node::env::controller(env);
    deleted(&control, &c, fleet);

    assert_eq!(deletion_fence::status(&work).unwrap(), b"V");
    let audit = erasure_check::audit(&control, &host, &control.join("run-archives"), fleet, uid, None).unwrap();
    assert!(audit.clean, "{:?}", audit);
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}

#[test]
fn provider_affected_rows_are_erased_on_delete() {
    let (_dir, control, host) = setup_node();
    let fleet = "0190aaaa-0000-7000-8000-00000000b001";
    let uid = "33333333333333333333333333333333";
    create_stopped_fleet(&control, fleet, uid, &minimal_spec(fleet));

    let store = nodecore::storage::Store::new(&control, controller::orchestration::intents::SCHEMA).unwrap();
    store
        .connect(|db| {
            db.execute(
                "INSERT INTO provider_affected(profile, fleet, agent, last_seen) VALUES('default', ?, 'a', 120.0)",
                &[rusqlite::types::Value::Text(fleet.into())],
            )?;
            Ok(())
        })
        .unwrap();

    let env = node::env::NodeEnv::open(&control).unwrap();
    let c = node::env::controller(env);
    deleted(&control, &c, fleet);

    let left = store
        .rows("SELECT 1 FROM provider_affected WHERE fleet=?", &[rusqlite::types::Value::Text(fleet.into())])
        .unwrap();
    assert!(left.is_empty(), "provider_affected row must be deleted");
    let audit = erasure_check::audit(&control, &host, &control.join("run-archives"), fleet, uid, None).unwrap();
    assert!(audit.clean, "{:?}", audit);
}

#[test]
fn assets_are_refcounted_erased_on_last_reference_and_verified() {
    let (_dir, control, host) = setup_node();
    let fleet_a = "0190aaaa-0000-7000-8000-00000000b002";
    let uid_a = "44444444444444444444444444444444";
    let fleet_b = "0190aaaa-0000-7000-8000-00000000b003";
    let uid_b = "55555555555555555555555555555555";

    let canary_unique = "CANARY-ASSET-UNIQUE-9f8e7d";
    let unique_bytes = format!("#!/bin/sh\necho {canary_unique}\n").into_bytes();
    let shared_bytes = b"#!/bin/sh\necho shared-setup\n".to_vec();
    let queued_bytes = b"#!/bin/sh\necho queued-build-setup\n".to_vec();
    let unique_sha = sha256_hex(&unique_bytes);
    let shared_sha = sha256_hex(&shared_bytes);
    let queued_sha = sha256_hex(&queued_bytes);

    let assets_dir = control.join("assets");
    std::fs::create_dir_all(&assets_dir).unwrap();
    std::fs::write(assets_dir.join(&unique_sha), &unique_bytes).unwrap();
    std::fs::write(assets_dir.join(&shared_sha), &shared_bytes).unwrap();
    std::fs::write(assets_dir.join(&queued_sha), &queued_bytes).unwrap();

    let mut spec_a = minimal_spec(fleet_a);
    spec_a["spec"]["images"]["worker"]["setup"] = json!({"asset": unique_sha});
    spec_a["spec"]["vms"][0]["startup"] = json!({"asset": shared_sha});
    let mut spec_b = minimal_spec(fleet_b);
    spec_b["spec"]["vms"][0]["startup"] = json!({"asset": shared_sha});

    create_stopped_fleet(&control, fleet_a, uid_a, &spec_a);
    create_stopped_fleet(&control, fleet_b, uid_b, &spec_b);

    // The current revision no longer names these assets.
    let previous_bytes = b"older revision setup";
    let previous_sha = sha256_hex(previous_bytes);
    std::fs::write(assets_dir.join(&previous_sha), previous_bytes).unwrap();
    let mut rev_a = spec_a.clone();
    rev_a["spec"]["images"]["worker"]["setup"] = json!({"asset": previous_sha});
    let rev_b = spec_b.clone();
    let db = rusqlite::Connection::open(control.join("control.sqlite")).unwrap();
    for (fleet, revision) in [(fleet_a, rev_a), (fleet_b, rev_b)] {
        db.execute("INSERT INTO revisions VALUES(?,0,?,0)", [fleet, &revision.to_string()]).unwrap();
    }
    spec_b["spec"]["vms"][0].as_object_mut().unwrap().remove("startup");
    db.execute("UPDATE revisions SET spec=? WHERE fleet=? AND generation=(SELECT generation FROM fleets WHERE name=revisions.fleet)", [&spec_b.to_string(), fleet_b]).unwrap();
    drop(db);

    // Completed build of fleet_a (must NOT pin unique_sha after fleet_a is deleted)
    // and an active queued build by build-submit (MUST pin queued_sha).
    let store = nodecore::storage::Store::new(&control, controller::orchestration::intents::SCHEMA).unwrap();
    store
        .connect(|db| {
            db.execute(
                "INSERT INTO builds(tag,image,base,setup,config,phase,workspace,submitted_by,created,updated) \
                 VALUES('img-a','worker','golden',?,'{}','built','_build-a',?,100,100)",
                &[
                    rusqlite::types::Value::Text(unique_sha.clone()),
                    rusqlite::types::Value::Text(fleet_a.into()),
                ],
            )?;
            db.execute(
                "INSERT INTO builds(tag,image,base,setup,config,phase,workspace,submitted_by,created,updated) \
                 VALUES('img-q','worker','golden',?,'{}','queued','_build-q','build-submit',100,100)",
                &[rusqlite::types::Value::Text(queued_sha.clone())],
            )?;
            Ok(())
        })
        .unwrap();

    let env = node::env::NodeEnv::open(&control).unwrap();
    let c = node::env::controller(env);
    deleted(&control, &c, fleet_a);

    assert!(!assets_dir.join(&previous_sha).exists(), "former-revision assets must be erased");
    assert!(!assets_dir.join(&unique_sha).exists(), "unreferenced asset must be erased on last reference");
    assert!(assets_dir.join(&shared_sha).is_file(), "shared asset must stay while fleet_b references it");
    assert!(assets_dir.join(&queued_sha).is_file(), "asset of queued build must stay");

    let clean = erasure_check::audit(&control, &host, &control.join("run-archives"), fleet_a, uid_a, Some(canary_unique)).unwrap();
    assert!(clean.clean, "{:?}", clean);

    // Planting the deleted asset back is found by the audit's marker search.
    std::fs::write(assets_dir.join(&unique_sha), &unique_bytes).unwrap();
    let dirty = erasure_check::audit(&control, &host, &control.join("run-archives"), fleet_a, uid_a, Some(canary_unique)).unwrap();
    assert!(!dirty.clean, "re-planted asset must be caught: {:?}", dirty);
    std::fs::remove_file(assets_dir.join(&unique_sha)).unwrap();

    // Deleting fleet_b drops the last reference to shared_sha.
    deleted(&control, &c, fleet_b);
    assert!(!assets_dir.join(&shared_sha).exists(), "shared asset must be erased once last fleet is deleted");
    assert!(assets_dir.join(&queued_sha).is_file(), "queued build asset still kept");
}

#[test]
fn public_sqlite_and_exports_json_are_erased_and_verified() {
    use nodecore::api::PublicRequest;
    use std::io::Read;

    let (_dir, control, host) = setup_node();
    let fleet = "0190aaaa-0000-7000-8000-00000000b004";
    let uid = "66666666666666666666666666666666";
    let canary_name = "canary-display-name-7c6b5a";
    let canary_export = "canary-export-meta-4d3c2b";
    let export_id = "0190aaaa-0000-7000-8000-00000000e004";

    create_stopped_fleet(&control, fleet, uid, &minimal_spec(fleet));

    // Populate public.sqlite (fleet display_name, export row, export JSON cache).
    let pub_store = node::public::store::Store::open(&control).unwrap();
    pub_store
        .add_fleet(&node::public::store::Fleet {
            fleet_id: fleet.into(),
            display_name: canary_name.into(),
            request_id: "0190aaaa-0000-7000-8000-00000000r004".into(),
            created_at: 100.0,
        })
        .unwrap();
    pub_store
        .add_export(export_id, fleet, "0190aaaa-0000-7000-8000-00000000r005", Some("some-ds"), None)
        .unwrap();
    let export_json = control.join("public/exports").join(format!("{export_id}.json"));
    std::fs::create_dir_all(export_json.parent().unwrap()).unwrap();
    std::fs::write(&export_json, json!({"export_id": export_id, "fleet_id": fleet, "note": canary_export}).to_string()).unwrap();
    drop(pub_store);

    // An interrupted unlink must leave the export row available for a retry.
    let checking = export_json.with_extension("verifying");
    std::fs::create_dir(&checking).unwrap();
    let target = format!("/cp/v1/fleets/{fleet}");
    let (status, body) = public_call(&control, "DELETE", &target, vec![], true);
    assert_eq!((status, &body["state"]), (202, &json!("deleting")), "{body}");
    let (status, body) = lane::after_lane(&control, || public_call(&control, "DELETE", &target, vec![], true));
    // The lane's erasure stopped at the export; the request says why.
    assert_eq!((status, &body["state"]), (202, &json!("deleting")), "{body}");
    assert!(body["reason"].as_str().unwrap().contains(".verifying: Is a directory"), "{body}");
    assert_eq!(node::public::store::Store::open(&control).unwrap().exports_of(fleet).unwrap(), [export_id]);
    std::fs::remove_dir(&checking).unwrap();

    // Delete via the public API DELETE /cp/v1/fleets/{id}.
    let mut reply = lane::after_lane(&control, || node::public::handle(
        &control,
        PublicRequest {
            method: "DELETE".into(),
            target: format!("/cp/v1/fleets/{fleet}"),
            headers: vec![],
            body: vec![],
            origin: "http://127.0.0.1:8118".into(),
            authorized: true,
        },
    ));
    let mut body = vec![];
    reply.body.read_to_end(&mut body).unwrap();
    assert_eq!(reply.status, 200, "{}", String::from_utf8_lossy(&body));

    // Export JSON cache must be unlinked.
    assert!(!export_json.exists(), "public/exports/<id>.json must be unlinked on delete");

    // Neither canary may appear in control.sqlite or its WAL.
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let p = control.join(format!("control.sqlite{suffix}"));
        if let Ok(bytes) = std::fs::read(&p) {
            assert!(
                !bytes.windows(canary_name.len()).any(|w| w == canary_name.as_bytes()),
                "display_name canary leaked in {}",
                p.display()
            );
            assert!(
                !bytes.windows(canary_export.len()).any(|w| w == canary_export.as_bytes()),
                "export canary leaked in {}",
                p.display()
            );
        }
    }

    // The audit finds no row of the fleet in control.sqlite and no marker under the roots (the tombstone stays).
    let clean = erasure_check::audit(&control, &host, &control.join("run-archives"), fleet, uid, Some(canary_name)).unwrap();
    assert!(clean.clean, "{:?}", clean);

    // Planting a residual row in control.sqlite's public_fleets (non-tombstone table) is found by the audit.
    let conn = rusqlite::Connection::open(control.join("control.sqlite")).unwrap();
    conn.execute(
        "INSERT INTO public_fleets(fleet_id, display_name, request_id, created_at) VALUES(?, ?, 'req-leak', 1.0)",
        [fleet, canary_name],
    )
    .unwrap();
    drop(conn);
    let dirty = erasure_check::audit(&control, &host, &control.join("run-archives"), fleet, uid, Some(canary_name)).unwrap();
    assert!(!dirty.clean, "residual row in public_fleets must fail audit: {:?}", dirty);

    // And GET /cp/v1/fleets/{fleet} returns 404 deleted once the planted row is removed.
    let conn = rusqlite::Connection::open(control.join("control.sqlite")).unwrap();
    conn.execute("DELETE FROM public_fleets WHERE fleet_id=?", [fleet]).unwrap();
    drop(conn);
    let mut get_reply = node::public::handle(
        &control,
        PublicRequest {
            method: "GET".into(),
            target: format!("/cp/v1/fleets/{fleet}"),
            headers: vec![],
            body: vec![],
            origin: "http://127.0.0.1:8118".into(),
            authorized: true,
        },
    );
    let mut get_body = vec![];
    get_reply.body.read_to_end(&mut get_body).unwrap();
    assert_eq!(get_reply.status, 404, "{}", String::from_utf8_lossy(&get_body));
    assert!(String::from_utf8_lossy(&get_body).contains("deleted"));
}

fn find_canary_hits(root: &Path, canary: &[u8]) -> Vec<PathBuf> {
    let mut hits = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
            if path
                .file_name()
                .is_some_and(|n| n.as_encoded_bytes().windows(canary.len()).any(|w| w == canary))
            {
                hits.push(path.clone());
            }
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                if let Ok(bytes) = std::fs::read(&path) {
                    if bytes.windows(canary.len()).any(|w| w == canary) {
                        hits.push(path);
                    }
                }
            }
        }
    }
    hits.sort();
    hits.dedup();
    hits
}

fn public_call(root: &Path, method: &str, target: &str, body: Vec<u8>, authorized: bool) -> (u16, Value) {
    use nodecore::api::PublicRequest;
    use std::io::Read;
    let mut reply = node::public::handle(
        root,
        PublicRequest {
            method: method.into(),
            target: target.into(),
            headers: vec![],
            body,
            origin: "http://127.0.0.1:8118".into(),
            authorized,
        },
    );
    let mut data = vec![];
    reply.body.read_to_end(&mut data).unwrap();
    (reply.status, serde_json::from_slice(&data).unwrap_or(Value::Null))
}

#[test]
#[ignore = "61 GB logical SQLite benchmark, with about 1.8 GB of real records"]
fn delete_1000_fleets_on_large_node_shape() {
    use std::fs::OpenOptions;
    use std::os::unix::fs::FileExt;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    let scratch = std::env::var_os("CARGO_TARGET_DIR").expect("set CARGO_TARGET_DIR to scratch storage");
    let id = |i| format!("0190aaaa-0000-7000-8000-{i:012x}");
    // Store caches connections by thread. Exit the seeding thread before editing
    // the offline fixture so there's no serving connection or WAL index left open.
    let (_dir, control, host) = std::thread::spawn(move || {
        let (dir, control, host) = setup_node_at(tempfile::tempdir_in(scratch).unwrap());
        let store = nodecore::storage::Store::new(&control, controller::orchestration::intents::SCHEMA).unwrap();
        store.connect(|db| {
        db.executescript(r#"
            BEGIN;
            WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<3493)
            INSERT INTO fleets(name,uid,generation,observed_generation,prepared,created,updated,workspace)
            SELECT printf('0190aaaa-0000-7000-8000-%012x',i), printf('%08x%024x',(i*2654435761)&4294967295,i), 1, 1, 1, 100, 100,
                printf('projects/0190aaaa-0000-7000-8000-%012x',i) FROM n;
            WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<3493)
            INSERT OR REPLACE INTO revisions(fleet,generation,spec,at)
            SELECT printf('0190aaaa-0000-7000-8000-%012x',i), 1, '{"spec":{"lifetime":{"seconds":600},"agents":[],"vms":[]}}', 100 FROM n;
            UPDATE fleets SET intent=
                '{"requested":"stopped","effective":"stopped","seq":1,"epoch":1,"stopped_at":101,"stop_reason":"requested","constraints":{}}';
            WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<220)
            INSERT INTO project_changes(fleet,stream,record)
                SELECT name,'operations',json_object('fleet',name,'result',hex(zeroblob(880)),
                    'canary',CASE WHEN seq<=1000 THEN 'bulk-erasure-13e610a1' END) FROM fleets,n;
            COMMIT;
            PRAGMA wal_checkpoint(TRUNCATE);
        "#)
        }).unwrap();
        let public = node::public::store::Store::open(&control).unwrap();
        for i in 1..=3493 {
            public.add_fleet(&node::public::store::Fleet {
                fleet_id: id(i), display_name: format!("fleet-{i}"), request_id: format!("request-{i}"), created_at: 100.0,
            }).unwrap();
        }
        (dir, control, host)
    }).join().unwrap();
    let path = control.join("control.sqlite");

    // Add real SQLite freelist trunks with sparse, zero-filled freelist leaves. This
    // matches a large node's B-tree/freelist shape without writing ~59 GB of empty pages.
    let file = OpenOptions::new().read(true).write(true).open(&path).unwrap();
    let mut header = [0; 100];
    file.read_exact_at(&mut header, 0).unwrap();
    let get = |i| u32::from_be_bytes(header[i..i + 4].try_into().unwrap());
    assert_eq!(&header[16..18], &4096u16.to_be_bytes());
    let (old_pages, mut head, mut free) = (get(28), get(32), get(36));
    let pages = 61_000_000_000u64.div_ceil(4096) as u32;
    assert!(old_pages > 262_145 && old_pages < pages);
    file.set_len(u64::from(pages) * 4096).unwrap();
    for start in (old_pages + 1..=pages).step_by(1019) {
        let end = (start + 1018).min(pages);
        let mut trunk = [0; 4096];
        for (slot, n) in trunk.chunks_exact_mut(4).zip([head, end - start].into_iter().chain(start + 1..=end)) {
            slot.copy_from_slice(&n.to_be_bytes());
        }
        file.write_all_at(&trunk, u64::from(start - 1) * 4096).unwrap();
        head = start;
        free += end - start + 1;
    }
    for (offset, value) in [(28, pages), (32, head), (36, free)] {
        file.write_all_at(&value.to_be_bytes(), offset).unwrap();
    }
    file.sync_all().unwrap();
    drop(file);
    let db = rusqlite::Connection::open(&path).unwrap();
    let scalar = |sql| db.query_row(sql, [], |r| r.get::<_, u32>(0)).unwrap_or_else(|err| panic!("{sql}: {err}"));
    assert_eq!(scalar("PRAGMA page_count"), pages);
    assert_eq!(scalar("PRAGMA freelist_count"), free);
    assert_eq!(scalar("SELECT count(*) FROM fleets"), 3493);
    drop(db);
    eprintln!("seeded {} bytes, {pages} pages, {free} free ({:.2}%)", u64::from(pages) * 4096, 100. * f64::from(free) / f64::from(pages));

    let start = Instant::now();
    let next = AtomicUsize::new(1);
    std::thread::scope(|scope| {
        for _ in 0..16 {
            scope.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i > 1000 { break; }
                let target = format!("/cp/v1/fleets/{}", id(i));
                loop {
                    let (status, body) = public_call(&control, "DELETE", &target, vec![], true);
                    if status == 200 {
                        assert_eq!(body["complete"], true);
                        break;
                    }
                    assert_eq!(status, 202, "{i}: {body}");
                    assert!(start.elapsed() < Duration::from_secs(120), "{i}: {body}");
                    std::thread::sleep(Duration::from_millis(25));
                }
            });
        }
    });
    let elapsed = start.elapsed();
    eprintln!("deleted 1,000 fleets in {:.3}s", elapsed.as_secs_f64());
    assert!(elapsed < Duration::from_secs(120));
    let db = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(db.query_row("SELECT count(*) FROM fleets", [], |r| r.get::<_, i64>(0)).unwrap(), 2493);
    assert_eq!(db.query_row("SELECT count(*) FROM project_changes", [], |r| r.get::<_, i64>(0)).unwrap(), 2493 * 220);
    drop(db);
    for i in [1, 500, 1000] {
        assert_eq!(public_call(&control, "GET", &format!("/cp/v1/fleets/{}", id(i)), vec![], true).1["error"]["code"], "deleted");
    }
    let audit_at = Instant::now();
    let report = erasure_check::audit(&control, &host, &control.join("run-archives"), &id(1), "", Some("bulk-erasure-13e610a1")).unwrap();
    assert!(report.clean, "{:?}", report);
    eprintln!("independent raw canary audit in {:.3}s", audit_at.elapsed().as_secs_f64());
}

#[test]
fn end_to_end_canary_erasure_across_state_and_host_roots() {
    use base64::Engine;
    use nodecore::api::Host as _;

    let (dir, control, host) = setup_node();
    let canary = "CANARY-US14-E2E-7e6d5c4b3a2918";
    let work_inputs = dir.path().join("inputs");
    std::fs::create_dir_all(&work_inputs).unwrap();

    // 1. Prompt file containing the canary.
    let prompt_file = work_inputs.join("prompt.txt");
    std::fs::write(&prompt_file, format!("Investigate {canary} carefully.")).unwrap();
    let prompt_text = std::fs::read_to_string(&prompt_file).unwrap();

    // 2. Setup script (inline asset -> <state>/assets/<sha256>) and uploaded startup script
    //    (large-asset upload path -> <state>/public/blobs/<sha> -> <state>/assets/<sha>).
    let setup_bytes = format!("#!/bin/sh\necho setup-{canary}\n").into_bytes();
    let setup_sha = sha256_hex(&setup_bytes);
    let startup_bytes = format!("#!/bin/sh\necho startup-{canary}\n").into_bytes();
    let startup_sha = sha256_hex(&startup_bytes);

    let (st, up) = public_call(
        &control,
        "POST",
        "/cp/v1/uploads",
        json!({"sha256": startup_sha, "size": startup_bytes.len()}).to_string().into_bytes(),
        true,
    );
    assert_eq!(st, 201, "{up}");
    let part_target = up["urls"][0]["url"]
        .as_str()
        .unwrap()
        .strip_prefix("http://127.0.0.1:8118")
        .unwrap()
        .to_string();
    assert_eq!(public_call(&control, "PUT", &part_target, startup_bytes.clone(), false).0, 200);
    let (st, done) = public_call(
        &control,
        "POST",
        &format!("/cp/v1/uploads/{}/complete", up["upload_id"].as_str().unwrap()),
        b"{}".to_vec(),
        true,
    );
    assert_eq!((st, done["state"].as_str()), (200, Some("verified")), "{done}");

    // 3. Dataset upload containing the canary, pushed through /cp/v1/uploads + /cp/v1/datasets.
    let ds_dir = work_inputs.join("dataset");
    std::fs::create_dir_all(&ds_dir).unwrap();
    let ds_payload = format!("dataset payload {canary}\n").into_bytes();
    std::fs::write(ds_dir.join("secret.txt"), &ds_payload).unwrap();
    let ds_file = ds_dir.join("secret.txt");
    use multiplet_spec::datasets as fmt;
    let rows = vec![fmt::PlanFile { path: "secret.txt".into(), source: ds_file.clone(), size: ds_payload.len() as u64, mode: 0o644 }];
    let mut hashes = std::collections::HashMap::new();
    hashes.insert("secret.txt".to_string(), fmt::hash_file(&ds_file, ds_payload.len()).unwrap());
    let mut read_seg = |full: &std::path::Path, o: u64, l: u64| -> multiplet_spec::Result<Vec<u8>> {
        let data = std::fs::read(full).unwrap();
        let (o, l) = (o as usize, l as usize);
        Ok(data[o..(o + l).min(data.len())].to_vec())
    };
    let planned = fmt::plan(&rows, &hashes, &mut fmt::PackCache::new(), &mut read_seg).unwrap();
    let manifest: Value = planned.manifest.clone();
    let sources = planned.sources;
    let ds_name = format!("ds-{}", canary.to_ascii_lowercase());
    assert_eq!(public_call(&control, "POST", "/cp/v1/datasets", json!({"name": ds_name}).to_string().into_bytes(), true).0, 200);
    let (st, pushed) = public_call(
        &control,
        "POST",
        &format!("/cp/v1/datasets/{ds_name}/versions"),
        json!({"manifest": manifest}).to_string().into_bytes(),
        true,
    );
    assert_eq!(st, 200, "{pushed}");
    let ds_digest = pushed["digest"].as_str().unwrap().to_string();
    for blob in pushed["missing"].as_array().unwrap() {
        let (sha, size) = (blob["sha256"].as_str().unwrap(), blob["size"].as_i64().unwrap());
        let (_, bup) = public_call(&control, "POST", "/cp/v1/uploads", json!({"sha256": sha, "size": size}).to_string().into_bytes(), true);
        let data = fmt::read_segments(&sources[sha], 0, size as u64, &mut read_seg).unwrap();
        for part in bup["urls"].as_array().unwrap() {
            let target = part["url"].as_str().unwrap().strip_prefix("http://127.0.0.1:8118").unwrap().to_string();
            let (o, l) = (part["offset"].as_u64().unwrap() as usize, part["length"].as_u64().unwrap() as usize);
            assert_eq!(public_call(&control, "PUT", &target, data[o..o + l].to_vec(), false).0, 200);
        }
        assert_eq!(
            public_call(&control, "POST", &format!("/cp/v1/uploads/{}/complete", bup["upload_id"].as_str().unwrap()), b"{}".to_vec(), true).0,
            200
        );
    }
    let (st, comp) = public_call(
        &control,
        "POST",
        &format!("/cp/v1/datasets/{ds_name}/versions/{ds_digest}/complete"),
        b"{}".to_vec(),
        true,
    );
    assert_eq!(st, 200, "{comp}");

    // 4. Create the fleet via POST /cp/v1/fleets with canary in display_name, prompt, setup script,
    //    startup script (uploaded blob -> pulled asset), and seeded dataset.
    let display_name = format!("fleet-{canary}");
    let spec = json!({
        "apiVersion": "fleet/v1",
        "kind": "Fleet",
        "metadata": {"name": display_name},
        "spec": {
            "command": prompt_text,
            "lifetime": {"seconds": 600},
            "model": {"url": "https://models.example/v1", "model": "m-1", "context": 32768},
            "images": {"worker": {"setup": {"asset": setup_sha}}},
            "storage": {"shared": {"seed": {"dataset": format!("{ds_name}@latest")}}},
            "agents": [{"name": "a", "prompt": prompt_text, "vm": {"image": "worker", "memoryMiB": 512, "startup": {"asset": startup_sha}}}]
        }
    });
    // Use the same submission path as a previously staged upload. The node's
    // pull is idempotent, so seed its private copy without opening an HTTP listener.
    std::fs::create_dir_all(control.join("assets")).unwrap();
    std::fs::write(control.join("assets").join(&startup_sha), &startup_bytes).unwrap();
    let assets_payload = json!({
        setup_sha: base64::engine::general_purpose::STANDARD.encode(&setup_bytes),
    });
    let (st, created) = public_call(
        &control,
        "POST",
        "/cp/v1/fleets",
        json!({
            "request_id": "0190aaaa-0000-7000-8000-00000000f100",
            "display_name": display_name,
            "spec": spec,
            "assets": assets_payload
        })
        .to_string()
        .into_bytes(),
        true,
    );
    assert_eq!(st, 202, "{created}");
    let fleet = created["fleet_id"].as_str().unwrap().to_string();

    // Look up the fleet's UID and settle its build row so stop/delete proceed without a build VM.
    let store = nodecore::storage::Store::new(&control, controller::orchestration::intents::SCHEMA).unwrap();
    let uid = match store
        .rows("SELECT uid FROM fleets WHERE name=?", &[rusqlite::types::Value::Text(fleet.clone())])
        .unwrap()[0]
        .get("uid")
        .unwrap()
    {
        rusqlite::types::Value::Text(u) => u.clone(),
        other => panic!("unexpected uid {other:?}"),
    };
    store
        .connect(|db| {
            db.execute("UPDATE builds SET phase='built' WHERE submitted_by=?", &[rusqlite::types::Value::Text(fleet.clone())])?;
            db.execute(
                "INSERT INTO provider_affected(profile, fleet, agent, last_seen) VALUES('default', ?, 'a', 150.0)",
                &[rusqlite::types::Value::Text(fleet.clone())],
            )?;
            Ok(())
        })
        .unwrap();

    // Populate node dataset cache, workspace files, export bundle + public export JSON + fleet export dataset,
    // and host-side job/scope files containing the canary.
    let ds_cache = control.join("datasets").join(&ds_digest);
    std::fs::create_dir_all(&ds_cache).unwrap();
    std::fs::write(ds_cache.join("secret.txt"), &ds_payload).unwrap();
    std::fs::write(control.join("datasets").join(format!("{ds_digest}.json")), json!({"digest": ds_digest, "files": 1, "bytes": 1, "note": canary}).to_string()).unwrap();

    let work = control.join("projects").join(&fleet);
    std::fs::create_dir_all(work.join("agents/a")).unwrap();
    std::fs::write(work.join("agents/a/transcript.txt"), format!("agent saw {canary}\n")).unwrap();

    let export_id = "0190aaaa-0000-7000-8000-00000000e100";
    let export_dir = control.join("exports").join(export_id);
    std::fs::create_dir_all(&export_dir).unwrap();
    std::fs::write(export_dir.join("export.json"), json!({"fleet": fleet, "state": "packed", "note": canary}).to_string()).unwrap();
    std::fs::write(export_dir.join("bundle.tar"), format!("tar content {canary}")).unwrap();
    let pub_store = node::public::store::Store::open(&control).unwrap();
    pub_store
        .add_export(export_id, &fleet, "0190aaaa-0000-7000-8000-00000000r100", Some(&format!("fleet-{fleet}.shared")), None)
        .unwrap();
    pub_store.add_dataset(&format!("fleet-{fleet}.shared")).unwrap();
    let export_blob = format!("exported volume {canary}").into_bytes();
    let export_blob_sha = sha256_hex(&export_blob);
    std::fs::write(pub_store.blob_path(&export_blob_sha), &export_blob).unwrap();
    let export_manifest = format!(r#"{{"note":"{canary}"}}"#).into_bytes();
    let export_manifest_sha = sha256_hex(&export_manifest);
    std::fs::write(pub_store.blob_path(&export_manifest_sha), &export_manifest).unwrap();
    pub_store
        .add_version(&node::public::store::Version {
            name: format!("fleet-{fleet}.shared"),
            digest: export_manifest_sha.clone(),
            state: node::public::store::VersionState::Complete,
            files: 1,
            bytes: export_blob.len() as i64,
            blobs: vec![(export_blob_sha.clone(), export_blob.len() as i64)],
            source_json: Some(json!({"fleet": fleet, "export_id": export_id}).to_string()),
            created_at: 100.0,
            completed_at: Some(100.0),
        })
        .unwrap();
    pub_store.claim([export_blob_sha.as_str(), export_manifest_sha.as_str()]).unwrap();
    drop(pub_store);
    let pub_export_json = control.join("public/exports").join(format!("{export_id}.json"));
    std::fs::create_dir_all(pub_export_json.parent().unwrap()).unwrap();
    std::fs::write(&pub_export_json, json!({"export_id": export_id, "fleet_id": fleet, "canary": canary}).to_string()).unwrap();

    // Its usage records (in its own effects log): private text in a call's error, and the
    // totals billing needs after it is gone.
    use multiplet_meter::effects::schema::{Effect, ModelCall};
    multiplet_meter::effects::ingest::append(&control, &[Effect::ModelCall(ModelCall {
        fleet: format!("projects/{fleet}"), agent: "a".into(), request_id: "r1".into(), mark_ns: 1, model: "m-1".into(), usage: true,
        input_tokens: 1234, output_tokens: 56, error: Some(format!("upstream echoed {canary}")), ..ModelCall::default()
    })]).unwrap();
    assert!(!find_canary_hits(&multiplet_meter::effects::fleets::dir(&control, &fleet), canary.as_bytes()).is_empty());

    let host_job = host.join("jobs/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    std::fs::create_dir_all(&host_job).unwrap();
    std::fs::write(host_job.join("request.json"), json!({"workspace": work, "fleet_uid": uid, "note": canary}).to_string()).unwrap();

    // Sanity check: the canary exists in many places before deletion.
    let pre_hits = find_canary_hits(&control, canary.as_bytes()).len() + find_canary_hits(&host, canary.as_bytes()).len();
    assert!(pre_hits >= 8, "expected canary across state and host roots before delete, found {pre_hits}");

    // 5. Stop the fleet, delete the fleet, and delete the standalone uploaded dataset.
    let (st, stop_v) = public_call(
        &control,
        "POST",
        &format!("/cp/v1/fleets/{fleet}/operations"),
        json!({"request_id": "0190aaaa-0000-7000-8000-00000000f101", "op": "stop"}).to_string().into_bytes(),
        true,
    );
    assert!(st == 200 || st == 202, "{st} {stop_v}");
    for _ in 0..20 {
        if public_call(&control, "GET", &format!("/cp/v1/fleets/{fleet}"), vec![], true).1["state"] == "stopped" {
            break;
        }
        let c = node::serve::NodeHost.controller(&control).unwrap();
        c.command("tick", &serde_json::json!({}), "local").unwrap();
    }
    assert_eq!(public_call(&control, "GET", &format!("/cp/v1/fleets/{fleet}"), vec![], true).1["state"], "stopped");

    let (st, del_v) = public_call(&control, "DELETE", &format!("/cp/v1/fleets/{fleet}"), vec![], true);
    assert_eq!((st, &del_v["state"]), (202, &json!("deleting")), "{del_v}");
    let (st, del_v) = lane::after_lane(&control, || public_call(&control, "DELETE", &format!("/cp/v1/fleets/{fleet}"), vec![], true));
    assert_eq!(st, 200, "{del_v}");
    assert_eq!(del_v["state"], "deleted");

    let (st, ds_del) = public_call(&control, "DELETE", &format!("/cp/v1/datasets/{ds_name}"), vec![], true);
    assert_eq!(st, 200, "{ds_del}");

    // 6. Assert the canary appears NOWHERE under state or host roots (files AND SQLite pages).
    let state_leaks = find_canary_hits(&control, canary.as_bytes());
    let host_leaks = find_canary_hits(&host, canary.as_bytes());
    assert!(state_leaks.is_empty(), "canary leaked under state root: {state_leaks:?}");
    assert!(host_leaks.is_empty(), "canary leaked under host root: {host_leaks:?}");

    // The content-free totals stay (US-14, US-23).
    let retained = multiplet_meter::effects::fleets::retained(&control).unwrap();
    let totals = retained.iter().find(|r| r.fleet == fleet).expect("the deleted fleet's totals are kept");
    assert_eq!((totals.model_calls, totals.input_tokens, totals.output_tokens), (1, 1234, 56));

    let audit = erasure_check::audit(&control, &host, &control.join("run-archives"), &fleet, &uid, Some(canary)).unwrap();
    assert!(audit.clean, "{:?}", audit);
    let (st, gone) = public_call(&control, "GET", &format!("/cp/v1/fleets/{fleet}"), vec![], true);
    assert_eq!(st, 404, "{gone}");
    assert_eq!(gone["error"]["code"], "deleted");
}

#[test]
fn deleting_a_fleet_preserves_an_independent_upload_of_its_asset() {
    let (_dir, control, _) = setup_node();
    let fleet = "0190aaaa-0000-7000-8000-00000000b005";
    let bytes = b"another caller's asset";
    let sha = sha256_hex(bytes);
    let mut spec = minimal_spec(fleet);
    spec["spec"]["images"]["worker"]["setup"] = json!({"asset": sha});
    create_stopped_fleet(&control, fleet, "77777777777777777777777777777777", &spec);
    let public = node::public::store::Store::open(&control).unwrap();
    std::fs::create_dir_all(control.join("assets")).unwrap();
    std::fs::write(control.join("assets").join(&sha), bytes).unwrap();
    std::fs::write(public.blob_path(&sha), bytes).unwrap();
    let (status, upload) = public_call(
        &control, "POST", "/cp/v1/uploads",
        json!({"sha256": sha, "size": bytes.len()}).to_string().into_bytes(), true,
    );
    assert_eq!(status, 201);
    let target = format!("/cp/v1/uploads/{}", upload["upload_id"].as_str().unwrap());

    let c = node::env::controller(node::env::NodeEnv::open(&control).unwrap());
    deleted(&control, &c, fleet);

    assert_eq!(public_call(&control, "GET", &target, vec![], true).1["state"], "verified");
    assert_eq!(std::fs::read(public.blob_path(&sha)).unwrap(), bytes);
}

#[test]
fn fleet_asset_cleanup_waits_for_an_in_progress_publication() {
    let (_dir, control, _) = setup_node();
    let old = "0190aaaa-0000-7000-8000-00000000b006";
    let new = "0190aaaa-0000-7000-8000-00000000b007";
    let bytes = b"shared submission input";
    let sha = sha256_hex(bytes);
    let spec = |fleet| {
        let mut doc = minimal_spec(fleet);
        doc["spec"]["images"]["worker"]["setup"] = json!({"asset": sha});
        doc
    };
    create_stopped_fleet(&control, old, "77777777777777777777777777777776", &spec(old));
    let staging = driver::system::locked(&control.join("assets.lock")).unwrap();
    let assets = control.join("assets");
    std::fs::create_dir(&assets).unwrap();
    std::fs::write(assets.join(&sha), bytes).unwrap();

    let c = node::env::controller(node::env::NodeEnv::open(&control).unwrap());
    let forget = node::forget::Forget { c: &c };
    let pending = forget.forget(old, false, false, &[]).unwrap_err();
    assert_eq!(pending.class, "VerificationPending");
    // The lane's erasure waits for the publication; the next request says why.
    let pending = lane::after_lane(&control, || forget.forget(old, false, false, &[])).unwrap_err();
    assert_eq!(pending.class, "VerificationPending");
    assert!(pending.to_string().contains("asset publication is in progress"), "{pending}");
    create_stopped_fleet(&control, new, "77777777777777777777777777777777", &spec(new));
    drop(staging);

    lane::after_lane(&control, || forget.forget(old, false, false, &[])).unwrap();
    assert_eq!(std::fs::read(assets.join(sha)).unwrap(), bytes);
}

/// The answers and stored work lists of forget, pinned byte for byte
/// (`tests/data/forget.txt`; `PIN_RECORD=1` rewrites it).
#[test]
fn forget_answers_and_stored_jobs_are_pinned() {
    use sha2::{Digest, Sha256};
    const T0: f64 = 1_795_550_000.0;
    let (dir, control, host) = setup_node();
    let shown = |text: String| text.replace(&dir.path().display().to_string(), "<dir>");
    let stored = |fleet: &str| -> String {
        let key = format!("forget:{:x}", Sha256::digest(fleet.as_bytes()));
        let db = rusqlite::Connection::open(control.join("control.sqlite")).unwrap();
        let row: Option<String> = db.query_row("SELECT value FROM settings WHERE key=?", [&key], |r| r.get(0)).ok();
        shown(row.unwrap_or_else(|| "none".into()))
    };
    let with_assets = "0190aaaa-0000-7000-8000-00000000c001";
    let without = "0190aaaa-0000-7000-8000-00000000c002";
    let running = "0190aaaa-0000-7000-8000-00000000c003";
    let older = "0190aaaa-0000-7000-8000-00000000c004";
    let missing = "0190aaaa-0000-7000-8000-00000000c005";
    let setup = b"#!/bin/sh\necho r\xc3\xa9glage\n";
    let setup_sha = sha256_hex(setup);
    std::fs::create_dir_all(control.join("assets")).unwrap();
    std::fs::write(control.join("assets").join(&setup_sha), setup).unwrap();
    let mut spec = minimal_spec(with_assets);
    spec["spec"]["images"]["worker"]["setup"] = json!({"asset": setup_sha});
    create_stopped_fleet(&control, with_assets, "c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1", &spec);
    create_stopped_fleet(&control, without, "c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2", &minimal_spec(without));
    create_stopped_fleet(&control, running, "c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3", &minimal_spec(running));
    create_stopped_fleet(&control, older, "c4c4c4c4c4c4c4c4c4c4c4c4c4c4c4c4", &minimal_spec(older));
    std::fs::write(control.join("projects").join(with_assets).join("données.txt"), "crème brûlée").unwrap();
    std::fs::create_dir_all(control.join("secrets").join(older)).unwrap();
    std::fs::write(control.join("secrets").join(older).join("clé"), "secret").unwrap();
    let db = rusqlite::Connection::open(control.join("control.sqlite")).unwrap();
    db.execute("INSERT INTO builds(tag,image,base,setup,config,phase,workspace,submitted_by,created,updated) \
                VALUES('img-c1','worker','golden',?1,'{}','built','_build-c1',?2,?3,?3)", rusqlite::params![setup_sha, with_assets, T0]).unwrap();
    db.execute("INSERT INTO events(fleet,kind,body,at) VALUES(?,'note','{\"texte\":\"été\"}',?)", rusqlite::params![without, T0]).unwrap();
    db.execute("UPDATE fleets SET intent=json_set(intent,'$.effective','running','$.requested','running') WHERE uid='c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3'", []).unwrap();
    // An older work list: paths as plain strings, no asset list.
    let key = format!("forget:{:x}", Sha256::digest(older.as_bytes()));
    let job = json!({"uid": "c4c4c4c4c4c4c4c4c4c4c4c4c4c4c4c4", "builds": [], "host_paths": [], "versions": [],
                     "paths": [format!("secrets/{older}")], "receipt": {"files": 1, "bytes": 6, "records": {"fleets": 1}, "record_bytes": 9}});
    db.execute("DELETE FROM fleets WHERE name=?", [older]).unwrap();
    db.execute("INSERT INTO settings VALUES(?,?)", [&key, &job.to_string()]).unwrap();
    drop(db);
    let mut env = node::env::NodeEnv::open(&control).unwrap();
    env.fixed_clock = Some(T0);
    let c = node::env::controller(env);
    let forget = node::forget::Forget { c: &c };
    let mut lines = vec![];
    let mut call = |label: &str, fleet: &str, dry: bool, ack: bool| {
        let answer = match forget.forget(fleet, dry, ack, &[]) {
            // As the API answers it (sorted keys; the CLI prints the same value unsorted).
            Ok(value) => driver::doc::encode(&value).unwrap(),
            Err(err) => format!("error {err}"),
        };
        lines.push(shown(format!("{label} {answer}")));
        lines.push(format!("{label} stored {}", stored(fleet)));
    };
    call("assets dry", with_assets, true, false);
    call("plain dry", without, true, false);
    call("running dry", running, true, false);
    call("running", running, false, false);
    call("missing dry", missing, true, false);
    call("missing ack", missing, false, true);
    std::fs::write(host.join("former"), "").unwrap();
    std::fs::write(host.join("refuse"), "").unwrap();
    // The DELETE commits the work list and answers pending; the lane erases (`turn`).
    let turn = || lane::after_lane(&control, || ());
    call("assets refused", with_assets, false, false);
    turn();
    call("assets refused after lane", with_assets, false, false);
    std::fs::remove_file(host.join("refuse")).unwrap();
    std::fs::write(host.join("pending"), "").unwrap();
    turn();
    call("assets pending", with_assets, false, false);
    call("assets dry verifying", with_assets, true, false);
    std::fs::remove_file(host.join("pending")).unwrap();
    turn();
    call("assets", with_assets, false, false);
    call("assets again", with_assets, false, false);
    call("assets ack", with_assets, false, true);
    call("assets after ack", with_assets, false, false);
    call("plain", without, false, false);
    {
        // While the lane erases it holds the fleet's lock: a request answers at once.
        let _erasing = controller::orchestration::projections::fleet_lock(&control, without).unwrap();
        call("plain while erasing", without, false, false);
        call("plain dry while erasing", without, true, false);
    }
    turn();
    call("plain after lane", without, false, false);
    call("plain again", without, false, false);
    call("older", older, false, false);
    turn();
    call("older after lane", older, false, false);
    lines.push(format!("older secrets left {}", control.join("secrets").join(older).exists()));
    lines.push(format!("asset left {}", control.join("assets").join(&setup_sha).exists()));
    let got = lines.join("\n") + "\n";
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/forget.txt");
    if std::env::var_os("PIN_RECORD").is_some() {
        std::fs::write(&path, &got).unwrap();
    }
    assert_eq!(got, std::fs::read_to_string(&path).unwrap());
}

/// The work list a DELETE committed, at each stage the lane leaves it in (committed with
/// the fleet's uid; verifying), is finished by an erasure run inline: `multiplet-node
/// forget --yes` (as the previous release's DELETE finished such a stored job inline).
#[test]
fn the_inline_forget_finishes_a_work_list_at_each_stage() {
    use sha2::{Digest, Sha256};
    let (_dir, control, host) = setup_node();
    let committed = "0190aaaa-0000-7000-8000-00000000d001";
    let verifying = "0190aaaa-0000-7000-8000-00000000d002";
    create_stopped_fleet(&control, committed, "d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1", &minimal_spec(committed));
    create_stopped_fleet(&control, verifying, "d2d2d2d2d2d2d2d2d2d2d2d2d2d2d2d2", &minimal_spec(verifying));
    let c = node::env::controller(node::env::NodeEnv::open(&control).unwrap());
    let forget = node::forget::Forget { c: &c };
    let stored = |fleet: &str| -> serde_json::Value {
        let key = format!("forget:{:x}", Sha256::digest(fleet.as_bytes()));
        let db = rusqlite::Connection::open(control.join("control.sqlite")).unwrap();
        db.query_row("SELECT value FROM settings WHERE key=?", [&key], |r| r.get::<_, String>(0)).ok()
            .map_or(Value::Null, |v| serde_json::from_str(&v).unwrap())
    };
    // The host's check is pending: the lane takes the first to verifying.
    std::fs::write(host.join("pending"), "").unwrap();
    assert_eq!(forget.forget(verifying, false, false, &[]).unwrap_err().class, "VerificationPending");
    lane::after_lane(&control, || ());
    assert_eq!(stored(verifying)["verifying"], true);
    // The host refuses the cleanup: the second stays committed, with its uid.
    std::fs::write(host.join("refuse"), "").unwrap();
    assert_eq!(forget.forget(committed, false, false, &[]).unwrap_err().class, "VerificationPending");
    lane::after_lane(&control, || ());
    let job = stored(committed);
    assert!(job["uid"].is_string() && job.get("verifying").is_none() && job["error"].is_string(), "{job}");
    assert_eq!(stored(verifying)["verifying"], true);
    std::fs::remove_file(host.join("refuse")).unwrap();
    std::fs::remove_file(host.join("pending")).unwrap();
    for fleet in [committed, verifying] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_multiplet-node"))
            .args(["--state", control.to_str().unwrap(), "forget", fleet, "--yes"]).output().unwrap();
        assert!(out.status.success(), "{fleet}: {}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(deletion_fence::status(&control.join("projects").join(fleet)).unwrap(), b"V");
        assert_eq!(stored(fleet), Value::Null, "acknowledged");
    }
}

/// The host service's answer to a storage request as `host_service` assembles it: the
/// real eraser (`host_forget::Eraser`) over a host whose storage is the real run storage
/// (`HostStorage`); only what needs root (exports, the file server, the network) is
/// recorded. The node's platform config names the roots (`setup_node_at`).
fn real_eraser(control: &Path, request: &Value) -> Option<driver::errors::Result<Value>> {
    use std::sync::Arc;
    let config: Value = serde_json::from_slice(&std::fs::read(control.parent().unwrap().join("platform.json")).unwrap()).unwrap();
    let mounts = Arc::new(node::host_mounts::HostMounts::new("/bin/false".into(), "/nonexistent/sealed".into()));
    let options = multiplet_disk::disk_quota::QuotaOptions { mountinfo: "/nonexistent/mountinfo".into(), ..Default::default() };
    let quotas = Arc::new(multiplet_disk::disk_quota::Quotas::new(config.clone(), options).unwrap());
    let eraser = node::host_forget::Eraser { mounts: mounts.clone(), network: Arc::new(node::host_network::HostNetwork), quotas };
    let rec = driver::seam::Recorder::new();
    for name in ["exportfs.release", "nfs.stop", "network.teardown"] {
        rec.returns(name, Value::Null);
    }
    let mut deps = driver::seam::Deps::recorded(&rec);
    let storage = node::host_coldstore::HostStorage::new(mounts.images.clone(), Arc::new(packer_node()));
    // The service names its platform config at its start (`HostStorage::run`).
    storage.set_platform(control.parent().unwrap().join("platform.json"));
    deps.storage = Arc::new(storage);
    eraser.serve(request, move || driver::host::Host::new(config, deps))
}

/// Everything under `root` that names `fleet`: a path, a file's bytes, or (in a SQLite
/// database, read by row so that a row kept on purpose is told apart) a row of a table,
/// as `<file>#<table>`.
fn naming(root: &Path, fleet: &str) -> Vec<String> {
    let mut found = vec![];
    let mut stack = vec![root.to_path_buf()];
    let shown = |p: &Path| p.strip_prefix(root).unwrap().display().to_string();
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path).unwrap();
            if path.file_name().unwrap().to_string_lossy().contains(fleet) {
                found.push(shown(&path));
            }
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() && path.extension().is_some_and(|e| e == "sqlite") {
                let db = rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
                let tables: Vec<String> = db.prepare("SELECT name FROM sqlite_master WHERE type='table'").unwrap()
                    .query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
                for table in tables {
                    let sql = format!("SELECT count(*) FROM \"{table}\" AS t WHERE instr(CAST(json_array(t.*) AS TEXT), ?1) > 0");
                    let rows = db.query_row(&sql, [fleet], |r| r.get::<_, i64>(0)).unwrap_or_else(|_| {
                        // A table json_array(t.*) cannot read: every column, one by one.
                        let columns: Vec<String> = db.prepare(&format!("SELECT name FROM pragma_table_info('{table}')")).unwrap()
                            .query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
                        let any = columns.iter().map(|c| format!("instr(CAST(\"{c}\" AS TEXT), ?1) > 0")).collect::<Vec<_>>().join(" OR ");
                        db.query_row(&format!("SELECT count(*) FROM \"{table}\" WHERE {any}"), [fleet], |r| r.get(0)).unwrap()
                    });
                    if rows > 0 {
                        found.push(format!("{}#{table}", shown(&path)));
                    }
                }
            } else if meta.is_file() && std::fs::read(&path).unwrap().windows(fleet.len()).any(|w| w == fleet.as_bytes()) {
                found.push(shown(&path));
            }
        }
    }
    found.sort();
    found.dedup();
    found
}

/// A deletion as a node runs it, with the host service's real eraser: a fleet created and
/// stopped through the public API, given one of each thing a fleet leaves on the machine
/// that a test without root can make, each made by its production writer at the roots a
/// node uses (the state root `<tmp>`, its control root `<tmp>/control`, the host root
/// `<tmp>/host`); then the DELETE (answered at once, erased on the lane). Afterwards nothing
/// under the state root names the fleet but what the design keeps (listed below).
#[test]
fn a_deletion_as_production_runs_it_leaves_nothing_of_the_fleet_on_the_machine() {
    let (dir, control, host) = setup_node();
    std::fs::write(host.join("real-eraser"), "").unwrap();
    let state = dir.path().to_path_buf();
    let spec = json!({
        "apiVersion": "fleet/v1", "kind": "Fleet", "metadata": {"name": "erased-as-production"},
        "spec": {"command": "Wait.", "lifetime": {"seconds": 600}, "model": {"url": "https://models.example/v1", "model": "m-1", "context": 32768}, "images": {"worker": {}},
                 "agents": [{"name": "a", "prompt": "Wait.", "vm": {"image": "worker", "memoryMiB": 512}}]}
    });
    let body = json!({"request_id": "0190aaaa-0000-7000-8000-00000000f200", "spec": spec}).to_string().into_bytes();
    let (st, created) = public_call(&control, "POST", "/cp/v1/fleets", body, true);
    assert_eq!(st, 202, "{created}");
    let fleet = created["fleet_id"].as_str().unwrap().to_string();
    let store = nodecore::storage::Store::new(&control, controller::orchestration::intents::SCHEMA).unwrap();
    store.connect(|db| db.execute("UPDATE builds SET phase='built' WHERE submitted_by=?", &[rusqlite::types::Value::Text(fleet.clone())])).unwrap();
    let body = json!({"request_id": "0190aaaa-0000-7000-8000-00000000f201", "op": "stop"}).to_string().into_bytes();
    let (st, stop) = public_call(&control, "POST", &format!("/cp/v1/fleets/{fleet}/operations"), body, true);
    assert!(st == 200 || st == 202, "{st} {stop}");
    for _ in 0..20 {
        if public_call(&control, "GET", &format!("/cp/v1/fleets/{fleet}"), vec![], true).1["state"] == "stopped" {
            break;
        }
        use nodecore::api::Host as _;
        node::serve::NodeHost.controller(&control).unwrap().command("tick", &json!({}), "local").unwrap();
    }
    assert_eq!(public_call(&control, "GET", &format!("/cp/v1/fleets/{fleet}"), vec![], true).1["state"], "stopped");
    let work = control.join("projects").join(&fleet);
    assert!(work.is_dir(), "the node made the run folder");

    // Its usage records (the node's effects writer).
    use multiplet_meter::effects::schema::{Effect, ModelCall};
    multiplet_meter::effects::ingest::append(&control, &[Effect::ModelCall(ModelCall {
        fleet: format!("projects/{fleet}"), agent: "a".into(), request_id: "r1".into(), mark_ns: 1, model: "m-1".into(), usage: true,
        input_tokens: 3, output_tokens: 4, ..ModelCall::default()
    })]).unwrap();
    // A delivered secret (the node's handler writes it so).
    nodecore::fleet_secrets::put(&control, &fleet, "token", "s3cret").unwrap();
    // Its stop recorded by the host's run storage: the record in the run folder and the due
    // entry under the state root (the control root's parent).
    let storage_root = kernel::paths::NodePaths::of_control(&control).unwrap().state().to_owned();
    assert_eq!(storage_root, state);
    let record = nodecore::run_storage::Fleet::new(&storage_root, &work, &fleet);
    record.update(|r| r.stopped(1000.0)).unwrap();
    assert!(state.join(nodecore::run_storage::DUE).join(&fleet).is_file());
    // A saved version of it, packed and sealed by the packer (archive root: the default).
    let out = control.join("run-archives").join(&fleet).join("1");
    // Its folder made as the job's service makes it before it starts the packer (`started_unwatched`).
    std::fs::create_dir_all(out.parent().unwrap()).unwrap();
    hostmisc::archive_job::pack_and_seal(&hostmisc::archive_job::Job {
        work: work.clone(), out: out.clone(), project: None, disks: false, tokenizers: vec![],
        node_root: Some(state.clone()), workers: 1, storage_job: None,
    }).unwrap();
    let before = naming(&state, &fleet);
    for expected in [format!("control/projects/{fleet}"), format!("control/run-archives/{fleet}"), format!("control/secrets/{fleet}"),
                     format!("control/effects/fleets/{fleet}"), format!("storage-jobs/{fleet}")] {
        assert!(before.contains(&expected), "{expected} missing before the deletion: {before:#?}");
    }

    let (st, v) = public_call(&control, "DELETE", &format!("/cp/v1/fleets/{fleet}"), vec![], true);
    assert_eq!((st, &v["state"]), (202, &json!("deleting")), "{v}");
    let (st, v) = lane::after_lane(&control, || public_call(&control, "DELETE", &format!("/cp/v1/fleets/{fleet}"), vec![], true));
    assert_eq!((st, &v["state"]), (200, &json!("deleted")), "{v}");
    assert_eq!(deletion_fence::status(&work).unwrap(), b"V".to_vec(), "the fence stays sealed");
    // A storage worker that settles late (it let go of its hold, the host erased): no run
    // folder and no due entry come back.
    record.update(|r| r.stopped(2000.0)).unwrap();
    assert!(!work.exists() && !state.join(nodecore::run_storage::DUE).join(&fleet).exists());

    // Kept on purpose: the public API's tombstone (a GET answers "deleted"); the
    // content-free usage totals billing needs (US-14, US-23); and the node's list of moved
    // usage logs, which names the fleet's id (only) until it is started again at its size
    // limit (meter `fleets::moved`). The fence (`project-locks/<sha>.writers`, sealed)
    // stays too, but by a digest: it does not name the fleet.
    let kept = ["control/control.sqlite#deleted", "control/effects/retained.jsonl", "control/effects/fleets.moved"].map(String::from);
    let left: Vec<String> = naming(&state, &fleet).into_iter().filter(|p| !kept.contains(p)).collect();
    assert_eq!(left, Vec::<String>::new(), "the deletion left these naming the fleet");
}

/// What `naming` finds of `name` under `state` but what a deletion keeps on purpose (the
/// public API's tombstone, the content-free usage totals, the meter's list of moved usage
/// logs: see `a_deletion_as_production_runs_it_leaves_nothing_of_the_fleet_on_the_machine`).
fn left_naming(state: &Path, name: &str) -> Vec<String> {
    let kept = ["control/control.sqlite#deleted", "control/effects/retained.jsonl", "control/effects/fleets.moved"];
    naming(state, name).into_iter().filter(|p| !kept.contains(&p.as_str())).collect()
}

/// A fleet from before fleets were named by UUID (a DNS label; the control plane knows it
/// by the UUID of its uid): the record of a copy of its saved version (the node's upload
/// route) and a fetched copy (`coldstore::fetch`, named as the restore route names it) are
/// named by that UUID, not by the fleet's name. Its deletion leaves neither.
#[test]
fn a_legacy_fleets_copy_records_and_fetched_copies_go_with_it() {
    let (dir, control, host) = setup_node();
    std::fs::write(host.join("real-eraser"), "").unwrap();
    let state = dir.path().to_path_buf();
    let (fleet, uid, id) = ("legacy-copies", "0190aaaa00007000800000000000f300", "0190aaaa-0000-7000-8000-00000000f300");
    create_stopped_fleet(&control, fleet, uid, &minimal_spec(fleet));
    let work = control.join("projects").join(fleet);
    // A real recorded run in its run folder.
    let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/../kernel/tests/data/contract9-run/.");
    assert!(std::process::Command::new("cp").arg("-r").arg(fixture).arg(&work).status().unwrap().success());
    // A saved version, packed and sealed by the packer, in the folder its service makes.
    let out = control.join("run-archives").join(fleet).join("1");
    std::fs::create_dir_all(out.parent().unwrap()).unwrap();
    hostmisc::archive_job::pack_and_seal(&hostmisc::archive_job::Job {
        work: work.clone(), out, project: None, disks: false, tokenizers: vec![],
        node_root: Some(state.clone()), workers: 1, storage_job: None,
    }).unwrap();
    // Its copy to the object store, through the node's route (no file to send: the record only).
    let (status, _, body) = node::api::handle(&control, "POST", &format!("/node/v1/fleets/{id}/archives/1/upload"), "", br#"{"files": []}"#, "application/json").unwrap();
    assert_eq!(status, 202, "{}", String::from_utf8_lossy(&body));
    while nodecore::archive_copy::copying(&control, id) {
        std::thread::yield_now();
    }
    // A fetched copy of it, as a release that could still restore a fleet left one: the
    // staging folder and its record under the control root, by the fleet's key.
    let key = node::handlers::fleet_id(fleet, Some(uid)).unwrap();
    let staged = control.join("archive-restores").join(&key);
    std::fs::create_dir_all(staged.join("1")).unwrap();
    std::fs::copy(control.join("run-archives").join(fleet).join("1/manifest.json"), staged.join("1/manifest.json")).unwrap();
    std::fs::write(staged.join("1.json"), br#"{"state":"fetched","source":1,"bytes":1,"total":1}"#).unwrap();
    let before = naming(&state, id);
    for expected in [format!("control/archive-copies/{id}-1.json"), format!("control/archive-restores/{id}")] {
        assert!(before.contains(&expected), "{expected} missing before the deletion: {before:#?}");
    }

    let c = node::env::controller(node::env::NodeEnv::open(&control).unwrap());
    deleted(&control, &c, fleet);
    let left: Vec<String> = left_naming(&state, fleet).into_iter().chain(left_naming(&state, id)).collect();
    assert_eq!(left, Vec::<String>::new(), "the deletion left these naming the fleet");
}

/// An object store holding `body`: the URL of a server that answers one GET with it.
#[allow(dead_code)]
fn serve_once(body: Vec<u8>) -> String {
    use std::io::{BufRead, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://127.0.0.1:{}/manifest.json", listener.local_addr().unwrap().port());
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 && line != "\r\n" {
            line.clear();
        }
        let _ = stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).as_bytes());
        let _ = stream.write_all(&body);
    });
    url
}

/// A legacy fleet's deletion a release before this one began (its work list stored, its
/// copies named by the fleet's name, so not listed) is completed by this one: its copies,
/// named by its UUID, go too.
#[test]
fn a_legacy_fleets_deletion_begun_by_an_earlier_release_takes_its_copies() {
    use sha2::{Digest, Sha256};
    let (dir, control, host) = setup_node();
    std::fs::write(host.join("real-eraser"), "").unwrap();
    let state = dir.path().to_path_buf();
    let (fleet, uid, id) = ("legacy-begun", "0190aaaa00007000800000000000f301", "0190aaaa-0000-7000-8000-00000000f301");
    create_stopped_fleet(&control, fleet, uid, &minimal_spec(fleet));
    let work = control.join("projects").join(fleet);
    let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/../kernel/tests/data/contract9-run/.");
    assert!(std::process::Command::new("cp").arg("-r").arg(fixture).arg(&work).status().unwrap().success());
    let out = control.join("run-archives").join(fleet).join("1");
    std::fs::create_dir_all(out.parent().unwrap()).unwrap();
    hostmisc::archive_job::pack_and_seal(&hostmisc::archive_job::Job {
        work: work.clone(), out, project: None, disks: false, tokenizers: vec![],
        node_root: Some(state.clone()), workers: 1, storage_job: None,
    }).unwrap();
    let (status, _, body) = node::api::handle(&control, "POST", &format!("/node/v1/fleets/{id}/archives/1/upload"), "", br#"{"files": []}"#, "application/json").unwrap();
    assert_eq!(status, 202, "{}", String::from_utf8_lossy(&body));
    while nodecore::archive_copy::copying(&control, id) {
        std::thread::yield_now();
    }
    assert!(naming(&state, id).contains(&format!("control/archive-copies/{id}-1.json")));
    // The work list as the earlier release committed it: the fleet's row gone with it.
    let key = format!("forget:{:x}", Sha256::digest(fleet.as_bytes()));
    let job = json!({"uid": uid, "builds": [], "assets": [], "host_paths": [], "versions": [], "fleet": fleet,
                     "paths": [["secrets/", ""], ["archive-restores/", ""]],
                     "receipt": {"files": 1, "bytes": 6, "records": {"fleets": 1}, "record_bytes": 9}});
    let db = rusqlite::Connection::open(control.join("control.sqlite")).unwrap();
    db.execute("DELETE FROM fleets WHERE name=?", [fleet]).unwrap();
    db.execute("INSERT INTO settings VALUES(?,?)", [&key, &job.to_string()]).unwrap();
    drop(db);

    let c = node::env::controller(node::env::NodeEnv::open(&control).unwrap());
    let pending = node::forget::Forget { c: &c }.forget(fleet, false, false, &[]).unwrap_err();
    assert_eq!(pending.class, "VerificationPending", "{pending}");
    lane::after_lane(&control, || node::forget::Forget { c: &c }.forget(fleet, false, false, &[])).unwrap();
    let left: Vec<String> = left_naming(&state, fleet).into_iter().chain(left_naming(&state, id)).collect();
    assert_eq!(left, Vec::<String>::new(), "the deletion left these naming the fleet");
}

/// The packer as the host service starts it (`archive_job`), no launcher.
fn packer_node() -> hostmisc::node::Node {
    hostmisc::node::Node::new(env!("CARGO_BIN_EXE_node_archive_job"), "/bin/false")
}

/// A stopped fleet with a real recorded run, its stop told to the host's run storage (the
/// record in its run folder, the due entry under the state root): its storage record.
fn recorded_stop(control: &Path, fleet: &str, uid: &str) -> nodecore::run_storage::Fleet {
    create_stopped_fleet(control, fleet, uid, &minimal_spec(fleet));
    let work = control.join("projects").join(fleet);
    let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/../kernel/tests/data/contract9-run/.");
    assert!(std::process::Command::new("cp").arg("-r").arg(fixture).arg(&work).status().unwrap().success());
    let record = nodecore::run_storage::Fleet::new(kernel::paths::NodePaths::of_control(control).unwrap().state(), &work, fleet);
    record.update(|r| r.stopped(1000.0)).unwrap();
    record
}

/// A pack the host service started for the fleet's stop (named in its record) and is still
/// running, held at its gate (its input open, as `started_unwatched` leaves it): the
/// deletion ends it before the fleet's archive folder goes, so nothing of the pack can
/// write there after the erasure. A packer the deletion left would make the folder again
/// with its first write after it (`kernel::fs::atomic_write` makes the parents: its
/// failure record, its seal) and the check after the erasure would fail for ever.
#[test]
fn a_deletion_ends_the_fleets_running_pack_before_its_archive_folder_goes() {
    let (dir, control, host) = setup_node();
    std::fs::write(host.join("real-eraser"), "").unwrap();
    let state = dir.path().to_path_buf();
    let fleet = "0190aaaa-0000-7000-8000-00000000f310";
    let record = recorded_stop(&control, fleet, "0190aaaa00007000800000000000f310");
    let attempt = record.update(|r| r.begin(nodecore::run_storage::Kind::Archive, 1e12, false)).unwrap().expect("an archive is due");
    let config: Value = serde_json::from_slice(&std::fs::read(state.join("platform.json")).unwrap()).unwrap();
    let mut packer = hostmisc::archive_job::started_unwatched(&packer_node(), &record, &attempt, &config).unwrap();
    assert!(packer.try_wait().unwrap().is_none(), "the packer waits at its gate");

    let c = node::env::controller(node::env::NodeEnv::open(&control).unwrap());
    deleted(&control, &c, fleet);
    let ended = packer.try_wait().unwrap();
    drop(packer.stdin.take());
    let _ = packer.wait();
    assert!(ended.is_some(), "the fleet's packer outlived the erasure of its archive folder");
    assert_eq!(left_naming(&state, fleet), Vec::<String>::new(), "the deletion left these naming the fleet");
}

/// A fleet whose save is parked (its packs failed for good) with the snapshot of its stop
/// still beside its archive (taken by the pack's service, `archive_job::snapshot`): its
/// deletion leaves nothing and fails nothing.
#[test]
fn a_fleet_whose_save_is_parked_with_its_snapshot_left_is_deleted() {
    use nodecore::run_storage::{Kind, Outcome};
    let (dir, control, host) = setup_node();
    std::fs::write(host.join("real-eraser"), "").unwrap();
    let state = dir.path().to_path_buf();
    let fleet = "0190aaaa-0000-7000-8000-00000000f320";
    let record = recorded_stop(&control, fleet, "0190aaaa00007000800000000000f320");
    let mut job = 0;
    for _ in 0..2 {
        let attempt = record.update(|r| r.begin(Kind::Archive, 1e12, true)).unwrap().expect("an archive is due");
        job = attempt.id;
        record.update(|r| r.finish(&attempt, Outcome::Failed { permanent: true, reason: "DataError: unreadable".into() }, 1e12)).unwrap();
    }
    assert!(record.read().unwrap().job.is_some_and(|j| j.parked), "the save is parked");
    let snapshot_of = control.join("run-archives").join(fleet).join(format!("job-{job}"));
    std::fs::create_dir_all(snapshot_of.parent().unwrap()).unwrap();
    let taken = hostmisc::archive_job::snapshot(&packer_node(), &record.work, &snapshot_of, hostmisc::archive_job::Snapshot::Copy).unwrap();
    assert!(taken.is_some_and(|p| p.is_dir()), "the snapshot is taken");

    let c = node::env::controller(node::env::NodeEnv::open(&control).unwrap());
    deleted(&control, &c, fleet);
    assert_eq!(left_naming(&state, fleet), Vec::<String>::new(), "the deletion left these naming the fleet");
}

/// The fleet's due entry in the host's storage record sits under the state root (the
/// control root's parent, where `run_storage` writes it), not under the control root: a
/// host that left it (here the test's host, which erases the run folder and the archive
/// but not the storage record) fails the check after the erasure, which names it.
#[test]
fn a_due_storage_entry_left_behind_fails_the_check_after_the_erasure() {
    let (dir, control, _host) = setup_node();
    let fleet = "0190aaaa-0000-7000-8000-00000000f330";
    let record = recorded_stop(&control, fleet, "0190aaaa00007000800000000000f330");
    assert!(dir.path().join(nodecore::run_storage::DUE).join(fleet).is_file());
    drop(record);
    let c = node::env::controller(node::env::NodeEnv::open(&control).unwrap());
    let pending = node::forget::Forget { c: &c }.forget(fleet, false, false, &[]).unwrap_err();
    assert_eq!(pending.class, "VerificationPending", "{pending}");
    let failed = lane::after_lane(&control, || node::forget::Forget { c: &c }.forget(fleet, false, false, &[])).unwrap_err();
    assert!(failed.to_string().contains("storage-jobs (former path still present)"), "{failed}");
}

/// A writer of what the host erases that outlives the host's erasure, once: the packer
/// (`archive_job pack <job>`, storage job unnamed) run to its end right after the host's
/// erasure answers, as `serve_host` runs `<host>/late-writer`.
fn late_packer(host: &Path, work: &Path, out: &Path) {
    let job = json!({"work": work, "out": out, "project": null, "disks": false, "tokenizers": [], "node_root": null, "workers": 1, "storage_job": null});
    std::fs::write(host.join("late-writer"), json!([env!("CARGO_BIN_EXE_node_archive_job"), "pack", job.to_string()]).to_string()).unwrap();
}

/// A late writer makes the fleet's run folder again after the host erased it (its
/// heartbeat): the check finds what the host erases, the lane asks the host to erase once
/// more, and the deletion completes.
#[test]
fn a_run_folder_made_again_after_the_hosts_erasure_is_erased_once_more() {
    let (dir, control, host) = setup_node();
    std::fs::write(host.join("real-eraser"), "").unwrap();
    let state = dir.path().to_path_buf();
    let fleet = "0190aaaa-0000-7000-8000-00000000f340";
    recorded_stop(&control, fleet, "0190aaaa00007000800000000000f340");
    // Its version and its account of the failure go elsewhere (not under the node).
    let elsewhere = tempfile::tempdir().unwrap();
    late_packer(&host, &control.join("projects").join(fleet), &elsewhere.path().join("1"));
    let c = node::env::controller(node::env::NodeEnv::open(&control).unwrap());
    deleted(&control, &c, fleet);
    assert!(!host.join("late-writer").exists(), "the late writer ran");
    assert_eq!(left_naming(&state, fleet), Vec::<String>::new(), "the deletion left these naming the fleet");
}

/// The same for the fleet's archive folder (the packer's account of its failure, beside
/// the version it was to write).
#[test]
fn an_archive_folder_made_again_after_the_hosts_erasure_is_erased_once_more() {
    let (dir, control, host) = setup_node();
    std::fs::write(host.join("real-eraser"), "").unwrap();
    let state = dir.path().to_path_buf();
    let fleet = "0190aaaa-0000-7000-8000-00000000f341";
    recorded_stop(&control, fleet, "0190aaaa00007000800000000000f341");
    let elsewhere = tempfile::tempdir().unwrap();
    late_packer(&host, elsewhere.path(), &control.join("run-archives").join(fleet).join("1"));
    let c = node::env::controller(node::env::NodeEnv::open(&control).unwrap());
    deleted(&control, &c, fleet);
    assert!(!host.join("late-writer").exists(), "the late writer ran");
    assert_eq!(left_naming(&state, fleet), Vec::<String>::new(), "the deletion left these naming the fleet");
}
