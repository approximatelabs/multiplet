//! L2 effects log usage meter & US-23 / SR-01 / SR-04 accounting tests.
//!
//! One append-only record (L2 effects log) drives every usage counter:
//! active/billable/Multiplet time, model calls (model, input/cached/output tokens,
//! latency), tool calls, batched per-VM CPU & RAM samples, reservations held/released,
//! starts/stops with cause, and Multiplet overhead spans.

mod common;

use common::{almost, j, number, typed, World};
use multiplet_meter::effects::ingest;
use multiplet_meter::effects::log::EffectsLog;
use multiplet_meter::effects::schema::{
    Effect, ModelCall, Reserved, VmResourceSample,
};
use multiplet_meter::effects::{fleets, fold};
use multiplet_meter::authority::Permission;
use multiplet_meter::execution_meter::{self, Update, View};
use multiplet_meter::usage::UsageView;
use std::path::PathBuf;

const VM: &str = r#"{"id": "a", "cpuQuota": 1, "memoryMiB": 2048}"#;
const SPEC: &str = r#"{"vms": [{"id": "a", "cpuQuota": 1, "memoryMiB": 2048}], "agents": [{"id": "x", "vm": "a"}]}"#;

struct Meter {
    world: World,
    work: PathBuf,
    grant: Permission,
}

fn set_up() -> Meter {
    let mut world = World::new(true);
    let work = world.work("f");
    let grant = world.grant("f", "u1");
    Meter { world, work, grant }
}

impl Meter {
    fn start(&mut self, ready: bool) {
        let spec = j(SPEC);
        self.world
            .meter
            .update(
                &self.work,
                Update {
                    spec: Some(typed(&spec)),
                    running: Some(true),
                    permission: Some(self.grant.clone()),
                    ready,
                    ..Update::default()
                },
            )
            .unwrap();
    }
    fn stop(&mut self) {
        self.world
            .meter
            .update(
                &self.work,
                Update {
                    running: Some(false),
                    permission: Some(self.grant.clone()),
                    ..Update::default()
                },
            )
            .unwrap();
    }
    fn update(&mut self, args: Update) {
        self.world
            .meter
            .update(
                &self.work,
                Update {
                    permission: Some(self.grant.clone()),
                    ..args
                },
            )
            .unwrap();
    }
    fn view(&mut self) -> UsageView {
        self.world.view("f")
    }
}

#[test]
fn test_a_run_counts_from_start_to_exit() {
    let mut m = set_up();
    m.start(true);
    m.world.advance(30.0);
    m.stop();
    m.world.advance(100.0);
    let v = m.view();
    almost(30.0, number(&v, "active_seconds"), 6);
    almost(30.0, number(&v, "billable_seconds"), 6);
    assert_eq!(v.quality, "exact");
    assert!(!v.running);
}

#[test]
fn test_a_reboot_closes_the_run_and_the_next_start_counts_only_this_boot() {
    let mut m = set_up();
    m.start(true);
    m.world.advance(20.0);
    m.update(Update {
        vms: vec![typed(&j(VM))],
        ..Update::default()
    });
    m.world.advance(40.0);
    m.world.set_boot("boot-2");
    m.world.advance(500.0);
    let v = m.view();
    assert!(!v.running);
    assert!(number(&v, "active_seconds") <= 60.0);
    let before = number(&v, "active_seconds");
    m.start(true);
    m.world.advance(10.0);
    almost(before + 10.0, number(&m.view(), "active_seconds"), 6);
}

#[test]
fn test_a_start_cancelled_before_launch_counts_nothing() {
    let mut m = set_up();
    let receipt = m
        .world
        .meter
        .update_receipted(&m.work, Update { vms: vec![typed(&j(VM))], permission: Some(m.grant.clone()), ..Update::default() })
        .unwrap();
    m.world.advance(25.0);
    assert!(m.world.meter.retract(&m.work, &receipt).unwrap());
    m.world.advance(25.0);
    assert_eq!(0.0, number(&m.view(), "active_seconds"));
}

#[test]
fn test_an_exited_vm_stops_counting() {
    let mut m = set_up();
    m.start(true);
    m.world.advance(5.0);
    m.world
        .meter
        .exited(&m.work, &["a".to_string()], true)
        .unwrap();
    m.world.advance(50.0);
    let v = m.view();
    almost(5.0, number(&v, "active_seconds"), 6);
    assert!(!v.running);
}

#[test]
fn test_multiplet_time_is_never_billed() {
    let mut m = set_up();
    let spec = j(SPEC);
    m.update(Update {
        vms: vec![typed(&j(VM))],
        ..Update::default()
    });
    m.world.advance(40.0);
    m.update(Update {
        agents: Some(typed(&spec["agents"])),
        ..Update::default()
    });
    m.world.advance(20.0);
    almost(0.0, number(&m.view(), "billable_seconds"), 6);
    m.start(true);
    m.world.advance(100.0);
    m.update(Update {
        agents: Some(vec![]),
        ..Update::default()
    });
    m.world.advance(15.0);
    m.stop();
    let v = m.view();
    almost(175.0, number(&v, "active_seconds"), 6);
    almost(100.0, number(&v, "billable_seconds"), 6);
    almost(75.0, number(&v, "multiplet_seconds"), 6);
}

#[test]
fn test_a_start_that_never_completes_is_never_billed() {
    let mut m = set_up();
    m.start(false);
    m.world.advance(300.0);
    m.stop();
    let v = m.view();
    almost(300.0, number(&v, "active_seconds"), 6);
    assert_eq!(0.0, number(&v, "billable_seconds"));
}

#[test]
fn test_nothing_past_the_allowance_is_billed() {
    let mut m = set_up();
    m.world
        .write_authority("f", &j(r#"{"budget": {"ceiling_seconds": 30}}"#));
    m.start(true);
    m.world.advance(50.0);
    let v = m.view();
    almost(30.0, number(&v, "billable_seconds"), 6);
    almost(20.0, number(&v, "multiplet_seconds"), 6);
    m.world.meter.not_ready(&m.work).unwrap();
    m.world.advance(100.0);
    let v = m.view();
    almost(30.0, number(&v, "billable_seconds"), 6);
    almost(120.0, number(&v, "multiplet_seconds"), 6);
}

fn write(path: &std::path::Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn accounting(m: &Meter, agent: Option<&str>) -> serde_json::Value {
    m.world.meter.usage_report(&m.work, Some("u1"), agent).unwrap().expect("a report")
}

fn ingest(m: &Meter, final_: bool) -> usize {
    ingest::ingest_workspace(&m.world.root, &m.work, final_).unwrap()
}

#[test]
fn test_us23_accounting_from_captures_traces_and_samples() {
    let mut m = set_up();
    let log = EffectsLog::for_path(&fleets::log_of(&m.world.root, "f"), true);
    log.append(&[Effect::Reserved(Reserved { uid: "u1".into(), generation: 1.into(), slot: Some(0.into()), cpu: 1.0,
        memory_mib: 2048.into(), vms: 1.into(), work: Some(m.work.to_string_lossy().into_owned()) })]).unwrap();
    m.start(false);
    m.world.advance(4.0);
    m.start(true);
    // The start ended now and took 5 s: 4 s of it inside the Multiplet window.
    ingest::record_lifecycle(&m.world.root, &m.work, "start", "start", Some("op1".into()), 5_000_000_000,
        vec![("reservation".into(), 1_000_000_000), ("harness".into(), 4_000_000_000)]).unwrap();
    write(&m.work.join("runtime/models.json"), r#"{"agents":{"x":"default","y":"mine"},"fleet_profile":"default"}"#);
    let req = m.work.join("requests/x");
    write(&req.join("r1.request.json"), r#"{"at":1,"data":{"body":{"model":"provider/secret-model"}}}"#);
    write(&req.join("r1.response.json"), r#"{"agent":"x","data":{"seconds":1.5,"result":{"Ok":[200,"{\"model\":\"provider/secret-model\",\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":10,\"prompt_tokens_details\":{\"cached_tokens\":40}}}"]}}}"#);
    write(&req.join("r2.response.json"), r#"{"agent":"x","data":{"seconds":0.5,"result":{"Ok":[200,"data: {\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":3}}\n\ndata: [DONE]\n"]}}}"#);
    write(&req.join("r3.response.json"), r#"{"agent":"x","data":{"seconds":0.2,"result":{"Err":"error sending request for url (https://internal-provider.example/v1): timeout"}}}"#);
    // A stream: the usage is in its last event.
    for (n, ev) in [r#"{"meta_info":{"prompt_tokens":50}}"#, r#"{"meta_info":{"prompt_tokens":50,"completion_tokens":9,"cached_tokens":20}}"#].iter().enumerate() {
        write(&req.join(format!("s1.event-{n}.json")), &format!(r#"{{"agent":"x","data":{ev}}}"#));
    }
    write(&req.join("s1.response.json"), r#"{"agent":"x","data":{"seconds":2.0,"result":{"Ok":null},"finish_reason":{"type":"stop"}}}"#);
    // Another agent reusing a request id is another call.
    write(&m.work.join("requests/y/r1.response.json"), r#"{"agent":"y","data":{"seconds":1.0,"result":{"Ok":[200,{"usage":{"prompt_tokens":5,"completion_tokens":1}}]}}}"#);
    write(&m.work.join("agents/x/trace.jsonl"), "{\"t\":\"render\",\"render_ms\":2.0}\n{\"t\":\"tool\",\"tool\":\"shell\",\"ms\":250,\"status\":\"ok\"}\n{\"t\":\"tool\",\"tool\":\"shell\",\"ms\":50,\"timed_out\":true}\n{\"t\":\"tool\",\"tool\":\"shell\",\"ms\":");
    assert_eq!(ingest(&m, false), 1, "the trace's complete lines; the captures wait to settle");
    assert_eq!(ingest(&m, true), 5);
    assert_eq!(ingest(&m, true), 0, "idempotent");
    // A placeholder is not a call; once complete (rewritten) it is.
    write(&req.join("r9.response.json"), r#"{"agent":"x"}"#);
    assert_eq!(ingest(&m, false) + ingest(&m, true), 0);
    std::thread::sleep(std::time::Duration::from_millis(10));
    write(&req.join("r9.response.json"), r#"{"agent":"x","data":{"seconds":1.0,"result":{"Ok":[200,{"usage":{"prompt_tokens":1000,"completion_tokens":100}}]}}}"#);
    let mut more = std::fs::OpenOptions::new().append(true).open(m.work.join("agents/x/trace.jsonl")).unwrap();
    std::io::Write::write_all(&mut more, b"10,\"status\":\"error\"}\n").unwrap();
    assert_eq!(ingest(&m, true), 2);
    // A racing writer's duplicate records change nothing.
    let before = fold::encode(&execution_meter::projection(&m.world.root).unwrap().snapshot());
    let dup = ModelCall { fleet: "projects/f".into(), agent: "x".into(), request_id: "r1".into(), mark_ns: 1, model: "default".into(), usage: true, input_tokens: 9, ..Default::default() };
    log.append(&[Effect::ModelCall(dup)]).unwrap();
    let p = execution_meter::projection(&m.world.root).unwrap().snapshot();
    assert_eq!(p.ignored, 1.into());
    assert_eq!(p.works, serde_json::from_slice::<fold::Projection>(&before).unwrap().works);

    let samples = |cpu: u64, rss: u64| Effect::ResourceSampleBatch { samples: vec![
        VmResourceSample { fleet: "projects/f".into(), vm: "a".into(), cpu_usage_ns: Some(cpu), memory_rss_bytes: Some(rss << 20), memory_limit_bytes: Some(2048 << 20), guaranteed_mib: Some(1024), granted_mib: Some(2048), ..VmResourceSample::new("", "") },
        VmResourceSample { fleet: "projects/f".into(), vm: "b".into(), cpu_usage_ns: Some(cpu / 2), memory_rss_bytes: Some(rss << 20), memory_limit_bytes: None, guaranteed_mib: None, granted_mib: None, ..VmResourceSample::new("", "") },
    ], ticks: Vec::new() };
    log.append(&[samples(1_000_000_000, 100)]).unwrap();
    m.world.advance(10.0);
    log.append(&[samples(6_000_000_000, 300)]).unwrap();
    m.world.advance(6.0);
    m.stop();

    let a = accounting(&m, None);
    let combined = ["latency_ms_max","model_calls","model_calls_without_usage","input_tokens","cached_tokens",
                    "cache_write_tokens","output_tokens","model_errors","latency_ms_mean","model_seconds"];
    for summary in [&a, &a["agents"]["y"]] {
        assert_eq!(summary.as_object().unwrap().keys().take(combined.len()).map(String::as_str).collect::<Vec<_>>(), combined);
    }
    assert_eq!(a["models"]["mine"].as_object().unwrap().keys().map(String::as_str).collect::<Vec<_>>(),
               ["calls","calls_without_usage","errors","input_tokens","cached_tokens","cache_write_tokens",
                "output_tokens","seconds","latency_ms_mean","latency_ms_max"]);
    assert_eq!(a["models"]["mine"]["seconds"].to_string(), "1.0");
    let text = a.to_string();
    assert!(!text.contains("secret-model") && !text.contains("internal-provider"), "{text}");
    assert_eq!(a["model_calls"], 6);
    assert_eq!(a["model_errors"], 1);
    assert_eq!(a["input_tokens"], 100 + 7 + 50 + 1000 + 5);
    assert_eq!(a["cached_tokens"], 40 + 20);
    assert_eq!(a["output_tokens"], 10 + 3 + 9 + 100 + 1);
    assert_eq!(a["models"]["default"]["calls"], 5);
    assert_eq!(a["models"]["mine"]["calls"], 1);
    assert_eq!(a["agents"]["y"]["model_calls"], 1);
    assert_eq!(a["tool_calls"], 3);
    assert_eq!(a["tool_timeouts"], 1);
    assert_eq!(a["tool_failures"], 1);
    almost(0.31, a["tool_seconds"].as_f64().unwrap(), 6);
    almost(6.0 + 3.0, a["cpu_seconds"].as_f64().unwrap(), 6);
    assert_eq!(a["memory_mib_max"], 600.0, "fleet memory is the sum over its VMs");
    assert_eq!(a["vms"]["a"]["memory_mib_max"], 300.0);
    assert_eq!(a["reservation"]["memory_mib"], 2048);
    almost(4.0, a["multiplet_seconds"].as_f64().unwrap(), 6);
    almost(4.0, a["traced_window_seconds"].as_f64().unwrap(), 6);
    almost(0.0, a["untraced_seconds"].as_f64().unwrap(), 6);
    almost(1.0 + 0.002, a["agent_overhead_seconds"].as_f64().unwrap(), 6);
    assert_eq!(a["overhead_by_kind"]["start.harness"]["seconds"], 4.0);
    assert_eq!(a["lifecycle"][0]["kind"], "start");
    assert_eq!(accounting(&m, Some("y"))["model_calls"], 1);

    // SR-01: the cache is a cache, from 0 or from the middle of the log.
    let path = fleets::log_of(&m.world.root, "f");
    let all = fold::encode(&fold::replay(&path).unwrap());
    let mut folder = fold::Folder::new(&path, None).unwrap();
    let frames: Vec<_> = multiplet_meter::effects::log::read(&path, 0).collect::<Result<_, _>>().unwrap();
    let cut = frames[frames.len() / 2].1;
    let mut half = fold::Projection::default();
    let mut start = 0;
    for (frame, end) in &frames {
        if start >= cut { break; }
        fold::apply(&mut half, frame, *end, start);
        start = *end;
    }
    let cache = fleets::dir(&m.world.root, "f").join("fold.json");
    std::fs::write(&cache, fold::encode(&half)).unwrap();
    let mut resumed = fold::Folder::new(&path, Some(&cache)).unwrap();
    assert_eq!(resumed.projection.snapshot().offset, half.offset, "the mid-log cache is used");
    assert_eq!(fold::encode(&resumed.catch_up().unwrap().snapshot()), all);
    assert_eq!(fold::encode(&folder.catch_up().unwrap().snapshot()), all);
    std::fs::remove_file(&cache).unwrap();
    execution_meter::clear_cache(&m.world.root);
    assert_eq!(accounting(&m, None), a);
}

#[test]
fn test_crash_and_reboot_closes_are_recorded() {
    let mut m = set_up();
    m.start(true);
    m.world.advance(5.0);
    m.world.meter.exited(&m.work, &["a".to_string()], true).unwrap();
    m.start(true);
    m.world.advance(5.0);
    m.world.set_boot("boot-2");
    m.start(true);
    let a = accounting(&m, None);
    assert_eq!(a["lifecycle_counts"]["vm_exit:crashed"], 1);
    assert_eq!(a["lifecycle_counts"]["harness_exit:crashed"], 1);
    assert_eq!(a["lifecycle_counts"]["stop:reboot"], 1);
}

#[test]
fn test_view_works_without_legacy_json_meter() {
    let mut m = set_up();
    m.start(true);
    m.world.advance(12.0);
    m.stop();
    let v = m
        .world
        .meter
        .view(&m.work, View { uid: Some("u1"), ..View::default() })
        .unwrap()
        .unwrap();
    assert_eq!(v.epoch.as_deref(), Some("u:u1"));
    almost(12.0, number(&v, "billable_seconds"), 6);
}

#[test]
fn test_slept_drops_compute_billing_to_zero_and_woke_resumes() {
    let mut m = set_up();
    m.start(true);
    // 10s awake with 1 VM ("a") + 1 agent ("ag") -> 10.0 billable unit-seconds.
    m.world.advance(10.0);
    m.world.meter.slept(&m.work, &["a".to_string()]).unwrap();
    // 100s sleeping -> MUST accrue 0.0 billable unit-seconds!
    m.world.advance(100.0);
    let while_sleeping = m.world.meter.view(&m.work, View { uid: Some("u1"), ..View::default() }).unwrap().unwrap();
    almost(10.0, number(&while_sleeping, "billable_seconds"), 5);
    almost(10.0, number(&while_sleeping, "billable_unit_seconds"), 5);
    // Wake VM "a" + agent "ag" -> resumes billing cleanly for next 15s!
    let vm = execution_meter::VmShape { id: "a".into(), vcpu: Some(1.into()), cpu_quota: None, memory_mib: 2048 };
    let ag = vec![execution_meter::AgentShape { id: "ag".into(), vm: Some("a".into()) }];
    m.world.meter.woke(&m.work, &vm, &ag, None).unwrap();
    m.world.advance(15.0);
    m.stop();
    let final_v = m.world.meter.view(&m.work, View { uid: Some("u1"), ..View::default() }).unwrap().unwrap();
    almost(25.0, number(&final_v, "billable_seconds"), 5);
    almost(25.0, number(&final_v, "billable_unit_seconds"), 5);
}

#[test]
fn test_mixed_sleeping_fleet_reports_exact_per_resource_seconds() {
    let mut m = set_up();
    let spec = j(
        r#"{"vms": [{"id": "a", "cpuQuota": 1, "memoryMiB": 2048}, {"id": "b", "cpuQuota": 1, "memoryMiB": 2048}], "agents": [{"id": "ag-a", "vm": "a"}, {"id": "ag-b", "vm": "b"}]}"#,
    );
    m.world
        .meter
        .update(
            &m.work,
            Update {
                spec: Some(typed(&spec)),
                running: Some(true),
                permission: Some(m.grant.clone()),
                ready: true,
                ..Update::default()
            },
        )
        .unwrap();
    // 10s with BOTH VMs awake -> 20 cpu-s, 40 GiB-s.
    m.world.advance(10.0);
    // Sleep VM "b" while VM "a" keeps working for 20s -> +20 cpu-s, +40 GiB-s (NOT +40/+80!).
    m.world.meter.slept(&m.work, &["b".to_string()]).unwrap();
    m.world.advance(20.0);
    m.stop();
    let acc = m.world.meter.usage_report(&m.work, Some("u1"), None).unwrap().unwrap();
    almost(30.0, acc["billable_seconds"].as_f64().unwrap(), 5);
    almost(40.0, acc["billable_cpu_seconds"].as_f64().unwrap(), 5);
    almost(80.0, acc["billable_memory_gib_seconds"].as_f64().unwrap(), 5);
    almost(0.0, acc["billable_unbound_agent_seconds"].as_f64().unwrap(), 5);
}
