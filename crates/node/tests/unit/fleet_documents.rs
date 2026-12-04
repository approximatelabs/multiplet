use super::*;

const FLEET: &str = "0190aaaa-0000-7000-8000-000000000001";

fn fixture(agents: Value) -> (tempfile::TempDir, Node, FleetView) {
    let dir = tempfile::tempdir().unwrap();
    nodecore::storage::Store::create(dir.path()).unwrap();
    let node = crate::api::open(dir.path()).unwrap();
    let db = rusqlite::Connection::open(dir.path().join("control.sqlite")).unwrap();
    let document = json!({"spec":{"state":"stopped","lifetime":{"mode":"finite","seconds":600},
        "agents":agents,"vms":[],"images":{},"volumes":{}}});
    let intent = json!({"effective":"stopped","requested":"stopped","epoch":1,"constraints":{}}).to_string();
    db.execute(
        "INSERT INTO fleets(name,uid,generation,created,updated,workspace,intent) VALUES(?1,?2,1,0,0,?3,?4)",
        rusqlite::params![FLEET, FLEET.replace('-', ""), format!("projects/{FLEET}"), intent],
    ).unwrap();
    db.execute(
        "INSERT INTO revisions(fleet,generation,spec,at) VALUES(?1,1,?2,0)",
        rusqlite::params![FLEET, document.to_string()],
    ).unwrap();
    drop(db);
    let fleet = node.get(FLEET).unwrap();
    (dir, node, fleet)
}

#[test]
fn controller_fleet_errors_retain_the_invalid_field_and_position() {
    let (_dir, node, mut fleet) = fixture(json!([]));
    for lifetime in ["unlimited", "finite"] {
        fleet.lifetime_mode = lifetime.into();
        fleet.control = (lifetime == "finite").then(|| serde_json::from_value(json!({"constraints":[{"latched":42}]})).unwrap());
        let wire = serde_json::to_value(&fleet).unwrap();
        let text = driver::doc::try_dumps(&wire).unwrap();
        let expected = kernel::Error::invalid(format!("a fleet view: {}", serde_json::from_str::<controller::fleet::Fleet>(&text).unwrap_err()));
        let expected = crate::api::from_controller(expected.into());
        assert_eq!(crate::api::from_controller(node.c.datasets_wanted(&fleet).unwrap_err()), expected);
        assert_eq!(never_ran(&node, &fleet).unwrap_err(), expected);
    }
}

#[test]
fn a_missing_volume_document_has_no_writable_volume() {
    let (_dir, node, mut fleet) = fixture(json!([]));
    for spec in [Value::Null, json!({}), json!({"spec":null})] {
        fleet.spec = spec;
        assert_eq!(volume(&node, &fleet, None, &mut StepTimer::default()).err(), Some(not_found("the fleet has no writable volume")));
        assert_eq!(volume(&node, &fleet, Some("data"), &mut StepTimer::default()).err(), Some(not_found("the fleet has no volume data")));
    }
}

#[test]
fn a_retirement_receipt_preserves_its_operation_id() {
    let (dir, node, mut fleet) = fixture(json!([]));
    let db = rusqlite::Connection::open(dir.path().join("control.sqlite")).unwrap();
    db.execute("INSERT INTO operations(id,fingerprint,fleet,kind,payload,status,created,updated) VALUES('a','a',?1,'start','{}','running',0,0)", [FLEET]).unwrap();
    db.execute("INSERT INTO operations(id,fingerprint,fleet,kind,payload,status,created,updated) VALUES('b','b',?1,'start','{}','done',0,1e999)", [FLEET]).unwrap();
    fleet.control = Some(serde_json::from_value(json!({"requested":"stopped","effective":"stopped"})).unwrap());
    let receipt = json!({"operation_id":12345,"effect":{"retirement_verified":true},"at":1,
        "permission":{"epoch":1,"uid":fleet.uid,"workspace":dir.path().join(&fleet.workspace)}});
    node.c.effects.store.set(&format!("host-retirement:{}",fleet.uid), &json!({"receipt":receipt})).unwrap();
    let evidence = serde_json::to_value(execution_evidence(&node, &fleet).unwrap()).unwrap();
    assert_eq!(evidence["retired"], true);
    assert_eq!(evidence["retirement_receipt"], 12345);
}

#[test]
fn a_done_stops_open_result_is_readable_without_proving_retirement() {
    let (dir, node, mut fleet) = fixture(json!([]));
    fleet.control = Some(serde_json::from_value(json!({"requested":"stopped","effective":"stopped"})).unwrap());
    let db = rusqlite::Connection::open(dir.path().join("control.sqlite")).unwrap();
    db.execute("INSERT INTO operations(id,fingerprint,fleet,kind,payload,status,created,updated) VALUES('s','s',?1,'stop','{}','done',0,0)", [FLEET]).unwrap();
    for result in [json!({"host_retirement":true}), json!(null), json!(7), json!([]),
        json!({"status":"stopped","retirement_verified":true,"execution_receipt":false}),
        json!({"status":"stopped","retirement_verified":true,"execution_receipt":{"permission":"opaque"}})] {
        db.execute("UPDATE operations SET result=?1 WHERE id='s'", [result.to_string()]).unwrap();
        let evidence = execution_evidence(&node, &fleet).unwrap();
        assert!(!evidence.retired);
        assert_eq!(evidence.retirement_receipt, None);
        assert!(public_result(&result).is_ok());
    }
}

#[test]
fn fleet_summaries_require_their_own_index_fields() {
    let (_dir, node, mut fleet) = fixture(json!([]));
    let counts = Counts { agents: 0, vms: 0, models: vec![] };
    assert_eq!(console_summary(&node, fleet.clone(), counts).unwrap_err(), resources::Error::invalid("missing field \"maintenance\"").into());
    fleet.stored = None;
    assert_eq!(summary(&node, &fleet).unwrap_err(), resources::Error::invalid("missing field \"observed_generation\"").into());
}

#[test]
fn messages_check_the_agent_array_and_ids_before_decoding_agents() {
    for (agents, message) in [(Value::Null, "expected a JSON array"),
                             (json!([{"id":123},{}]), "missing field \"id\"")] {
        let (_dir, node, _) = fixture(agents);
        assert_eq!(h_messages(&node, &Params::new(), FLEET).unwrap_err(), resources::Error::invalid(message).into());
    }
}

#[test]
fn an_invalid_default_model_is_reported_before_an_invalid_agent_app() {
    let (dir, node, fleet) = fixture(json!([{"id":"a","app":42}]));
    let mut doc = fleet.spec;
    doc["spec"]["model"] = Value::Null;
    let db = rusqlite::Connection::open(dir.path().join("control.sqlite")).unwrap();
    db.execute("UPDATE revisions SET spec=?1 WHERE fleet=?2", rusqlite::params![doc.to_string(), FLEET]).unwrap();
    assert_eq!(h_agents(&node, &Params::new(), FLEET).unwrap_err(), resources::Error::invalid("expected a JSON object").into());
}

#[test]
fn fleet_utilization_defaults_absent_vm_ids_and_non_array_lists() {
    let (_dir, node, mut fleet) = fixture(json!([]));
    for vms in [Value::Null, json!([{"memoryMiB":512}]), json!([{"id":1,"memoryMiB":512}])] {
        fleet.spec["spec"]["vms"] = vms;
        assert_eq!(fleet_utilization(&node, &fleet, 300, 1.0).unwrap(), Value::Null);
    }
    fleet.spec["spec"]["vms"] = json!([{}]);
    assert_eq!(fleet_utilization(&node, &fleet, 300, 1.0).unwrap_err(), resources::Error::invalid("missing field \"memoryMiB\"").into());
}

#[test]
fn vm_pages_use_all_quota_ids_and_the_last_quota_for_a_repeated_id() {
    let (dir, node, fleet) = fixture(json!([]));
    let db = rusqlite::Connection::open(dir.path().join("control.sqlite")).unwrap();
    let mut doc = fleet.spec;
    let vm = json!({"id":"v","image":"golden","network":{},"memoryMiB":512,"vcpu":1});
    let write = |doc: &Value| db.execute("UPDATE revisions SET spec=?1 WHERE fleet=?2",
        rusqlite::params![doc.to_string(), FLEET]).unwrap();
    doc["spec"]["vms"] = json!([vm,{}]);
    write(&doc);
    let page = Params::from_iter([("limit".into(),"1".into())]);
    assert_eq!(h_vms(&node, &page, FLEET).unwrap_err(), resources::Error::invalid("missing field \"id\"").into());
    doc["spec"]["vms"] = json!([vm,vm]);
    doc["spec"]["vms"][1]["cpuQuota"] = 2.into();
    write(&doc);
    db.execute("UPDATE fleets SET observed='live', intent=?1 WHERE name=?2", rusqlite::params![
        json!({"effective":"running","requested":"running","epoch":1,"constraints":{}}).to_string(),FLEET]).unwrap();
    let work = dir.path().join(&fleet.workspace);
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(work.join("health.json"), json!({"at":node.time(),"vms":[{"id":"v","cpu_quota_utilization_pct":50}]}).to_string()).unwrap();
    let (_, view) = h_vms(&node, &page, FLEET).unwrap();
    assert_eq!(view["items"][0]["cpu"], 1);
    assert_eq!(view["items"][0]["used"]["cpu"], 1.0);
    db.execute("UPDATE fleets SET recovery=?1 WHERE name=?2", rusqlite::params![
        json!({"vm:v":{"kind":"vm","vm":"v"}}).to_string(), FLEET]).unwrap();
    assert_eq!(h_vms(&node, &page, FLEET).unwrap_err(), resources::Error::invalid("missing field \"status\"").into());
}

#[test]
fn an_unrepresentable_health_timestamp_keeps_the_file_decode_error() {
    let (dir, node, mut fleet) = fixture(json!([]));
    fleet.phase = Phase::Running;
    let work = dir.path().join(&fleet.workspace);
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(work.join("health.json"), br#"{"at":1e400,"vms":[{"id":"v"}]}"#).unwrap();
    assert_eq!(fresh_vms(&node, &fleet).err(), Some(Error::External("InvalidValue", "expected value at line 1 column 7".into())));
}

#[test]
fn stage_times_report_the_first_error_in_chronological_order() {
    let (dir, node, fleet) = fixture(json!([]));
    let db = rusqlite::Connection::open(dir.path().join("control.sqlite")).unwrap();
    for (times, bad_value) in [(json!({"submitted":"bad","first":null}), Value::Null),
                               (json!({"alpha":"z","beta":"a"}), json!("a"))] {
        db.execute("UPDATE fleets SET stages=?1 WHERE name=?2", rusqlite::params![times.to_string(), FLEET]).unwrap();
        assert_eq!(stages(&node, &fleet).err(), Some(resources::Error::invalid(format!("expected a number, got {bad_value}")).into()));
    }
}

#[test]
fn outbox_errors_carry_the_original_retry_detail() {
    use crate::outbox_read::{OutboxError, OutboxFailure};
    for value in [json!("5"), json!(0.5), json!(false), json!({"after":3})] {
        let err = outbox_error(OutboxFailure::Outbox(OutboxError {
            code: "rate_limited".into(), message: "wait".into(), retry_after_s: value.clone(),
        }));
        let Error::Api(err) = err else { panic!("expected API error") };
        assert_eq!(json!(err.details), json!({"retry_after_s":value}));
    }
}

#[test]
fn numbers_outside_the_float_range_keep_their_validation_error() {
    let huge: Value = serde_json::from_str("1e400").unwrap();
    assert!(num(&huge).is_none());
    let expected = resources::Error::invalid(format!("expected a number, got {huge}"));
    assert_eq!(anchored_build_view(&json!({"tag":"image","queued_at":huge})).unwrap_err(), expected.clone().into());
    let (_dir, node, fleet) = fixture(json!([]));
    let target: OperationTarget = serde_json::from_value(json!({"generation":huge})).unwrap();
    assert_eq!(operation_state(&node, "extend", &fleet.name, &target).err(), Some(expected.into()));
}

#[test]
fn a_supplied_build_timestamp_is_never_replaced_by_the_current_clock() {
    use controller::effects::FleetBuilds;
    let (dir, node, _) = fixture(json!([]));
    let supplied = f64::INFINITY;
    let images = json!({"sample":{"base":"golden"}});
    let (inputs, config) = controller::orchestration::builds::build_inputs(&node.c.store, &json!({}), images.as_object().unwrap(), &Default::default()).unwrap();
    let input = inputs.into_iter().next().unwrap();
    node.c.connect(|db| Ok(input.queue(db, &config, None, supplied)?)).unwrap();
    let row = node.build_row(&input.tag).unwrap().unwrap();
    assert_eq!(row.created, f64::INFINITY);
    let db = rusqlite::Connection::open(dir.path().join("control.sqlite")).unwrap();
    db.execute("UPDATE builds SET phase='failed', updated=1 WHERE tag=?1", [&input.tag]).unwrap();
    assert!(node.c.connect(|db| node.c.effects.requeue(db, &input.tag, None, supplied)).unwrap());
    assert_eq!(node.build_row(&input.tag).unwrap().unwrap().updated, f64::INFINITY);
}

#[test]
fn image_lookup_checks_the_spec_object_before_its_images_field() {
    let (_dir, node, _) = fixture(json!([]));
    for (value, message) in [(Value::Null, "expected a JSON object"), (json!({}), "missing field \"images\"")] {
        assert_eq!(node.resolve_tags(&value).unwrap_err(), resources::Error::invalid(message).into());
    }
}

#[test]
fn nonfinite_native_timestamps_are_null_in_api_responses() {
    for at in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        assert_eq!(iso(Some(at)).unwrap(), None);
    }
    assert!(iso(Some(f64::MAX)).is_err());
    let (dir, node, _fleet) = fixture(json!([]));
    let db = rusqlite::Connection::open(dir.path().join("control.sqlite")).unwrap();
    db.execute("INSERT INTO events(fleet,kind,at,body) VALUES(?1,'sample',1e999,'{}')", [FLEET]).unwrap();
    let (_, events) = h_events(&node, &Params::new(), FLEET).unwrap();
    let at = events["items"].as_array().unwrap().iter().find(|e| e["kind"] == "sample").unwrap().get("at");
    assert_eq!(at, Some(&Value::Null));
}

#[test]
fn the_last_build_attempt_is_an_exact_integer_after_i64_max() {
    let (dir, node, mut fleet) = fixture(json!([]));
    fleet.spec["spec"]["images"] = json!({"image":{"image":"sample"}});
    let db = rusqlite::Connection::open(dir.path().join("control.sqlite")).unwrap();
    db.execute("INSERT INTO builds(tag,image,base,config,phase,workspace,created,updated,attempts) VALUES('sample','image','golden','{}','queued','work',0,0,?1)", [i64::MAX]).unwrap();
    let timing = image_build_timing(&node, &fleet).unwrap();
    assert_eq!(timing["attempts"].to_string(), "9223372036854775808");
}

#[test]
fn partial_observations_keep_neighboring_agents_and_opaque_counts() {
    let (dir, node, fleet) = fixture(json!([{"id":"a1"},{"id":"a2"}]));
    let work = dir.path().join(&fleet.workspace).join("agents");
    std::fs::create_dir_all(&work).unwrap();
    for at in [json!(node.time()), json!("bad")] {
        let observed = json!({"at":at,"agents":[{"id":"a1","state":"model","turns":"5"},{"id":"a2","state":"idle","turns":2}]});
        std::fs::write(work.join("observed.json"), observed.to_string()).unwrap();
        let (_, view) = h_agents(&node, &Params::from_iter([("light".into(),"1".into())]), FLEET).unwrap();
        assert_eq!(view["summary"]["observed"], 2);
        assert_eq!(view["items"][0]["turns"], "5");
        assert_eq!(view["items"][1]["turns"], 2);
        if at.is_string() { assert_eq!(view["summary"]["stale"], true); }
    }
}

#[test]
fn a_recorded_request_replays_without_reading_its_target() {
    let (dir, node, _) = fixture(json!([]));
    let db = rusqlite::Connection::open(dir.path().join("control.sqlite")).unwrap();
    db.execute("INSERT INTO node_requests(request_id,fleet,kind,body_sha256,status,response,target,created,updated) VALUES('r',?1,'message','digest','future','{\"ok\":1}','not json',0,0)", [FLEET]).unwrap();
    let row = node.request("r").unwrap().unwrap();
    assert!(matches!(&row.status, RequestStatus::Other(word) if word == "future"));
    let Claim::Replay(response) = idempotent_claim(&node, "r", Some(FLEET), "message", "digest", None).unwrap() else { panic!("expected replay") };
    assert_eq!(response, json!({"ok":1}));
    assert_eq!(idempotent_wait(&node, "r", Some(FLEET), "message", "digest").unwrap(), Some(response));
    assert!(request_target(&row).is_err());
}

#[test]
fn vm_reservations_keep_numeric_defaults_and_the_first_invalid_field() {
    let shape = reserved(&json!({"memoryMiB":512.0,"vcpu":2.0,"cpuQuota":1.5})).unwrap();
    assert_eq!((shape.vcpu, shape.quota, shape.cpu_limit, shape.memory, shape.memory_limit), (2,1.5,2.0,512,512));
    for (vm, expected) in [
        (json!({"vcpu":"bad"}), "missing field \"memoryMiB\""),
        (json!({"vcpu":2.5,"memoryMiB":"bad"}), "expected an integer, found 2.5"),
        (json!({"memoryMiB":2.5}), "expected an integer, found 2.5"),
    ] {
        assert_eq!(reserved(&vm).unwrap_err().message(), expected);
    }
}

#[test]
fn queued_agents_count_shared_endpoints_once_per_agent() {
    let (dir, node, fleet) = fixture(json!([{"id":"a"},{"id":"b","model":"alternate"},{"id":"c","model":"unknown"}]));
    let db = rusqlite::Connection::open(dir.path().join("control.sqlite")).unwrap();
    let mut doc = fleet.spec;
    doc["spec"]["state"] = "running".into();
    db.execute("UPDATE revisions SET spec=?1 WHERE fleet=?2", rusqlite::params![doc.to_string(), FLEET]).unwrap();
    db.execute("UPDATE fleets SET prepared=1, intent=?1 WHERE name=?2", rusqlite::params![
        json!({"effective":"running","requested":"running","epoch":1,"constraints":{}}).to_string(), FLEET]).unwrap();
    let config = json!({"models":{"default":{"mode":"local-sglang","url":"https://shared/"},
                                 "alternate":{"mode":"local-sglang","url":"https://shared"}}});
    assert_eq!(queued_agents(&node, &config).unwrap(), json!({"https://shared":2}));
}

#[test]
fn an_out_of_range_observation_timestamp_leaves_the_rate_history_intact() {
    let sample = |at, tokens| ModelActivity::read(json!({"at":at,"agents":[{"generated_tokens":tokens}]})).unwrap()
        .output_rate("huge-timestamp-test", 60).unwrap();
    assert_eq!(sample(json!(100), 0), None);
    assert_eq!(sample(serde_json::from_str("1e400").unwrap(), 500), None);
    assert_eq!(sample(json!(102), 8), Some(4.0));
}

#[test]
fn build_elapsed_time_uses_only_present_timestamps() {
    let (dir, node, mut fleet) = fixture(json!([]));
    fleet.spec["spec"]["images"] = json!({"image":{"image":"sample"}});
    let db = rusqlite::Connection::open(dir.path().join("control.sqlite")).unwrap();
    db.execute("INSERT INTO builds(tag,image,base,config,phase,workspace,created,updated) VALUES('sample','image','golden','{}','failed','work',1e999,20)", []).unwrap();
    db.execute("INSERT INTO events(kind,at,body) VALUES('build.started',1e999,'{\"tag\":\"sample\"}')", []).unwrap();
    let last = image_build_timing(&node, &fleet).unwrap();
    assert_eq!(last.get("elapsed_seconds"), Some(&Value::Null));
    db.execute("UPDATE builds SET created=10 WHERE tag='sample'", []).unwrap();
    let last = image_build_timing(&node, &fleet).unwrap();
    assert_eq!(last["started_at"], "1970-01-01T00:00:10Z");
    assert_eq!(last["elapsed_seconds"], 10.0);
}

#[test]
fn operation_and_stage_durations_require_both_timestamps() {
    let (dir, node, mut fleet) = fixture(json!([]));
    let db = rusqlite::Connection::open(dir.path().join("control.sqlite")).unwrap();
    db.execute("INSERT INTO operations(id,fingerprint,fleet,kind,payload,status,created,updated) VALUES('op','op',?1,'build','{}','retry',10,1e999)", [FLEET]).unwrap();
    let invalid = resources::Error::invalid("expected a number, got null");
    assert_eq!(timings(&node, &fleet).unwrap_err(), invalid.clone().into());
    db.execute("UPDATE operations SET created=1e300 WHERE id='op'", []).unwrap();
    assert_eq!(timings(&node, &fleet).unwrap_err(), iso(Some(1e300)).unwrap_err());
    db.execute("UPDATE fleets SET stages='{\"ready\":10}' WHERE name=?1", [FLEET]).unwrap();
    fleet.created = f64::INFINITY;
    assert_eq!(stages(&node, &fleet).err(), Some(invalid.into()));
}

#[test]
fn matching_operation_keys_validate_time_before_generation() {
    let (dir, node, fleet) = fixture(json!([]));
    let db = rusqlite::Connection::open(dir.path().join("control.sqlite")).unwrap();
    db.execute("INSERT INTO operations(id,fingerprint,fleet,kind,payload,status,created,updated,request_key) VALUES('op','op',?1,'start','{}','done',1e999,0,'unrelated')", [FLEET]).unwrap();
    assert!(keyed_operations(&node, &fleet, "converge", Num::I(1)).unwrap().is_empty());
    db.execute("UPDATE operations SET request_key=?1 WHERE id='op'", [format!("converge:{}:bad", fleet.uid)]).unwrap();
    assert_eq!(keyed_operations(&node, &fleet, "converge", Num::I(1)).unwrap_err(),
        resources::Error::invalid("invalid type: null, expected a JSON number").into());
}
