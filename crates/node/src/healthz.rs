//! The node's cheap health (docs/health.md). `/healthz`: whether this node's service can
//! work and, if not, why, in constant time (no per-fleet read). `/metrics`: the gauges read
//! at scrape time. `/health` (admin), `/node/v1/health` (link) and the `health` verb: the
//! healthz reasons as signals, beside the packing view the control plane's operator page
//! draws and the lifecycle authority, computed on request.
use crate::env::{to_driver as from_controller, NodeEnv};
use driver::errors::{Error, Result};
use nodecore::healthz::{Healthz, Reason, Severity};
use nodecore::phases::{Phase, RESERVED};
use nodecore::fleet_view::FleetView;
use serde::Serialize;
use serde_json::{json, Value};
use std::path::Path;

fn now() -> f64 {
    kernel::clock::wall_time()
}

/// Every check, in the order reported (the ids of the signals they replace).
pub const CHECKED: [&str; 9] = ["database", "service.host", "memory.reclaimer", "model.unreachable", "model.platform_refusal", "config.refused", "storage.image_store", "effects_log.damaged", "effects_log.torn_tail"];

fn critical(check: &'static str, key: Option<String>, detail: String) -> Reason {
    Reason { check, key, severity: Severity::Critical, detail }
}

/// `/healthz`: the node's own services and dependencies, each a constant-time look.
pub fn check(root: &Path) -> Healthz {
    let mut reasons = vec![];
    let problems = multiplet_config::problems();
    if !problems.is_empty() {
        let detail = format!("{} configuration value(s) read as their default: {}", problems.len(), problems.join("; "));
        reasons.push(Reason { check: "config.refused", key: None, severity: Severity::Warning, detail });
    }
    let env = match NodeEnv::open(root).map_err(from_controller).and_then(|env| database(&env).map(|()| env)) {
        Ok(env) => env,
        Err(e) => {
            reasons.push(critical("database", None, format!("the node database cannot be read: {e}")));
            return Healthz { reasons };
        }
    };
    if let Err(e) = env.host_socket().map_err(from_controller).and_then(|socket| {
        std::os::unix::net::UnixStream::connect(&socket).map(drop).map_err(|e| Error::new("IoError", format!("{}: {e}", socket.display())))
    }) {
        reasons.push(critical("service.host", None, format!("the host service does not answer: {e}")));
    }
    reasons.extend(reclaimer(&env));
    reasons.extend(models(root));
    reasons.extend(refusals(&env));
    reasons.extend(recorded());
    Healthz { reasons }
}

/// A read of the node database (a writer holding it longer than a second is a fault too).
fn database(env: &NodeEnv) -> Result<()> {
    env.store.connect(|db| db.answers()).map_err(Into::into)
}

/// The memory reclaimer, while it is on: its last pass (`memreclaim/state.json`).
fn reclaimer(env: &NodeEnv) -> Option<Reason> {
    let platform = env.platform_config().ok()?;
    let host_root = platform.get("hostRoot")?.as_str().filter(|r| !r.is_empty())?;
    let settings = driver::memreclaim::views::settings().ok().filter(|s| s.enabled)?;
    let state = Path::new(host_root).join("memreclaim/state.json");
    let at = std::fs::read_to_string(&state).ok().and_then(|text| serde_json::from_str::<Value>(&text).ok()?.get("at")?.as_f64());
    stale_reclaimer(at, settings.interval_s, now(), &state)
}

/// The reclaimer whose last pass (`at`) is older than three intervals, and at least
/// reclaim.health_stale_min_s, or that has written none.
fn stale_reclaimer(at: Option<f64>, interval_s: f64, now: f64, state: &Path) -> Option<Reason> {
    let stale = (3.0 * interval_s).max(multiplet_config::get().reclaim.health_stale_min_s);
    let detail = match at {
        Some(at) if now - at <= stale => return None,
        Some(at) => format!("the memory reclaimer's last pass was {:.0} s ago (over {stale:.0} s); VMs that burst are not reclaimed", now - at),
        None => format!("the memory reclaimer is on but has written no pass ({})", state.display()),
    };
    Some(critical("memory.reclaimer", None, detail))
}

/// A named model whose endpoint does not answer. The node's `default` model down stops
/// most fleets: critical. Any other named endpoint down only keeps fleets that ask for it
/// waiting (placement reads the same probe), so the node itself is not critical for it.
fn unreachable_model(name: String, detail: &str) -> Reason {
    let severity = if name == "default" { Severity::Critical } else { Severity::Warning };
    let detail = format!("model {name}: its endpoint does not answer ({detail})");
    Reason { check: "model.unreachable", key: Some(name), severity, detail }
}

/// The named models this node offers whose endpoint does not accept a connection: the
/// probe placement reads (`info.models[].healthy`), cached for 10 s.
fn models(root: &Path) -> Vec<Reason> {
    let health = crate::api::open(root).and_then(|c| crate::handlers::model_health(&c));
    match health {
        Ok(models) => models.into_iter().filter(|(_, m)| !m.healthy)
            .map(|(name, m)| unreachable_model(name, m.detail.as_deref().unwrap_or("no detail"))).collect(),
        Err(e) => vec![critical("model.unreachable", None, format!("the models cannot be probed: {}", e.message()))],
    }
}

/// Platform model profiles whose provider refuses this node (`provider_answers`); the
/// incident event that opened each is a fleet event.
fn refusals(env: &NodeEnv) -> Vec<Reason> {
    let open = env.store.connect(|db| Ok(::store::providers::open(db)?)).unwrap_or_default();
    open.into_iter().map(|incident| {
        let detail = format!("platform model profile {} refused by its provider (HTTP {})", incident.profile, incident.status);
        critical("model.platform_refusal", Some(incident.profile), detail)
    }).collect()
}

/// Warnings this process has recorded as metrics where they happened: the image store over
/// budget with every image held (its last eviction pass), and effects-log bytes moved to a
/// quarantine file since the service started.
fn recorded() -> Vec<Reason> {
    use kernel::metrics::{EFFECTS_QUARANTINED, IMAGE_STORE_BYTES, IMAGE_STORE_FULL, IMAGE_STORE_LIMIT};
    let warning = |check, detail| Reason { check, key: None, severity: Severity::Warning, detail };
    let mut out = vec![];
    if IMAGE_STORE_FULL.value(&[]) == Some(1.0) {
        let gb = |m: &'static kernel::metrics::Metric| m.value(&[]).unwrap_or(0.0) / 1e9;
        out.push(warning("storage.image_store", format!("the image store holds {:.1} GB, over its budget of {:.1} GB, and every image is held: stop fleets that are done or raise images.store_bytes", gb(&IMAGE_STORE_BYTES), gb(&IMAGE_STORE_LIMIT))));
    }
    for (reason, check) in [("damaged", "effects_log.damaged"), ("torn", "effects_log.torn_tail")] {
        if let Some(n) = EFFECTS_QUARANTINED.value(&[reason]).filter(|n| *n > 0.0) {
            out.push(warning(check, format!("{n} effects log record(s) {reason} since the service started; see the log's .quarantine file")));
        }
    }
    out
}

/// The gauges read when `/metrics` is scraped: the node database's size and free pages,
/// the stopped fleets (a count of an index of the fleets, once a scrape) and the VM
/// slice's memory against its cap.
pub fn scrape(root: &Path) {
    use kernel::metrics::{DATABASE_BYTES, DATABASE_FREE, SLICE_MEMORY, SLICE_MEMORY_MAX};
    let path = root.join("control.sqlite");
    if let Ok(info) = path.metadata() {
        DATABASE_BYTES.set(&[], info.len() as f64);
        if let Ok(db) = nodecore::storage::Database::open(&path, false, 1.0, false) {
            if let Ok(free) = db.free_bytes() {
                DATABASE_FREE.set(&[], free as f64);
            }
            // The stopped fleets: every fleet but those the controller's last pass counted
            // in another phase (it counts only the fleets that are not settled).
            use nodecore::phases::Phase;
            if let Ok(total) = ::store::fleets::count(&db) {
                let active: f64 = Phase::ALL.iter().filter(|p| **p != Phase::Stopped).filter_map(|p| kernel::metrics::FLEETS.value(&[p.as_str()])).sum();
                kernel::metrics::FLEETS.set(&[Phase::Stopped.as_str()], (total as f64 - active).max(0.0));
            }
        }
    }
    let number = |file: &str| std::fs::read_to_string(resources::vms::cgroups::slice().join(file)).ok()?.trim().parse::<f64>().ok();
    if let Some(bytes) = number("memory.current") {
        SLICE_MEMORY.set(&[], bytes);
    }
    if let Some(bytes) = number("memory.max") {
        SLICE_MEMORY_MAX.set(&[], bytes);
    }
}

/// The report `/health`, `/node/v1/health` and the `health` verb answer: the healthz
/// reasons as signals (`id`, `key`, `severity`, `summary`), the packing view and the
/// lifecycle authority (node/api/SPEC.md "Health").
pub fn report(root: &Path) -> Result<Value> {
    let mut out = signals(&check(root));
    if let Ok(env) = NodeEnv::open(root) {
        out["packing"] = packing(&env)?;
        out["lifecycle_authority"] = serde_json::to_value(nodecore::lifecycle_authority::status(&env.store)?).map_err(|e| Error::value(e.to_string()))?;
    }
    Ok(out)
}

/// The healthz reasons as the report's signals, counts and worst severity.
fn signals(healthz: &Healthz) -> Value {
    let count = |s: Severity| healthz.reasons.iter().filter(|r| r.severity == s).count();
    let (critical, warning, info) = (count(Severity::Critical), count(Severity::Warning), count(Severity::Info));
    let status = if critical > 0 { "critical" } else if warning > 0 { "warning" } else { "ok" };
    let signals: Vec<Value> = healthz.reasons.iter().map(|r| json!({
        "id": r.check, "key": r.key.clone().unwrap_or_default(), "severity": r.severity,
        "summary": r.detail, "source": "healthz",
    })).collect();
    json!({
        "scope": "node", "status": status, "at": now(),
        "counts": {"critical": critical, "warning": warning, "info": info},
        "signals": signals, "checked": CHECKED, "coverage": {},
        "process": {"started_at": started_at()},
    })
}

fn started_at() -> f64 {
    static STARTED: std::sync::LazyLock<f64> = std::sync::LazyLock::new(now);
    *STARTED
}

/// One active fleet as the operator's packing view draws it.
#[derive(Serialize)]
struct Block {
    name: String,
    phase: Phase,
    vms: Value,
    cpu: Value,
    memory_mib: Value,
    resident_mib: Option<i64>,
    disk_mib: Option<i64>,
    disk_limit_mib: Value,
    disk_tenant_mib: Option<i64>,
    disk_overhead_mib: Option<i64>,
    agents: Option<usize>,
    in_model: Option<usize>,
    network: (),
}

/// A fleet waiting to start, with how long and why.
#[derive(Serialize)]
struct Waiting {
    name: String,
    phase: Phase,
    waited_s: f64,
    reason: Option<String>,
}

fn mib(bytes: Option<&Value>) -> Option<i64> {
    bytes?.as_f64().map(|b| (b / f64::from(1 << 20)).round() as i64)
}

/// Capacity and commitment by dimension, the active fleets as blocks and the waiting
/// fleets: one read of the fleets that are not stopped, never of every fleet.
fn packing(env: &NodeEnv) -> Result<Value> {
    let reservations = env.reservations()?;
    let capacity = crate::env::values::of(&reservations.capacity()?).map_err(from_controller)?;
    let views = env.views();
    let active = views.list_in(&RESERVED, true)?;
    let active = active.into_iter().map(controller::fleet::Fleet::from_view).collect::<kernel::Result<Vec<_>>>()?;
    let held: Vec<_> = active.iter().map(controller::node_state::reservation_for).collect();
    let committed = crate::env::values::of(&reservations.occupied(&held)?).map_err(from_controller)?;
    let mut out = json!({});
    for (key, source) in [("vms", "vms"), ("cpu", "cpu"), ("memory_mib", "memoryMiB")] {
        out[key] = json!({"capacity": capacity[source], "committed": committed[source]});
    }
    let platform = env.platform_config().map_err(from_controller)?;
    let (blocks, loads): (Vec<Block>, Vec<Load>) = active.iter().map(|f| block(env, platform, f)).collect::<Result<Vec<_>>>()?.into_iter().unzip();
    let waiting = views.list_in(&[Phase::Building, Phase::Queued, Phase::Starting], true)?;
    let queue = waiting.iter().map(|f| wait(env, f)).collect::<Result<Vec<_>>>()?;
    out["queue_depth"] = queue.len().into();
    out["running_fleets"] = active.iter().filter(|f| f.phase == Phase::Running).count().into();
    out["fleets"] = serde_json::to_value(blocks).map_err(|e| Error::value(e.to_string()))?;
    out["queue"] = serde_json::to_value(queue).map_err(|e| Error::value(e.to_string()))?;
    out["model"] = serde_json::to_value(models_view(platform, &loads, now())).map_err(|e| Error::value(e.to_string()))?;
    let disk = multiplet_disk::disk_quota::node_status(Some(platform)).map_err(|e| from_controller(crate::env::disk_error(e)))?;
    if let Some(d) = disk {
        out["disk_mib"] = json!({"capacity": d["size_mib"], "committed": d["committed_mib"], "used": d["used_mib"],
                                 "tenant": d["tenant_mib"], "overhead": d["overhead_mib"]});
    }
    Ok(out)
}

/// What one active fleet asks of its model: its harness's own count of calls in flight and
/// waiting (`agents/observed.json`, read once for its block).
struct Load {
    model: String,
    active: f64,
    queued: f64,
}

/// One model as the operator's throughput strip draws it.
#[derive(Debug, PartialEq, Serialize)]
struct ModelView {
    /// Output tokens per second since the previous read (`multiplet_model_output_tokens_total`).
    tokens_per_s: Option<f64>,
    /// platform.json `health.models.<name>.rated_generation_tokens_per_s`, the rate the operator says it sustains.
    rated: Option<f64>,
    /// Calls in flight and waiting, summed over the fleets that use it.
    running: f64,
    queued: f64,
    /// The model server's KV cache use: not read by the node.
    token_usage: Option<f64>,
}

/// Every model this node offers (platform `models`) or an active fleet uses.
fn models_view(platform: &Value, loads: &[Load], now: f64) -> std::collections::BTreeMap<String, ModelView> {
    let mut names: std::collections::BTreeSet<String> = platform["models"].as_object().into_iter().flatten().map(|(k, _)| k.clone()).collect();
    names.extend(loads.iter().map(|l| l.model.clone()));
    names.into_iter().map(|name| {
        let mine = loads.iter().filter(|l| l.model == name);
        let (running, queued) = mine.fold((0.0, 0.0), |(r, q), l| (r + l.active, q + l.queued));
        let rated = platform["health"]["models"][&name]["rated_generation_tokens_per_s"].as_f64();
        let view = ModelView { tokens_per_s: token_rate(&name, now), rated, running, queued, token_usage: None };
        (name, view)
    }).collect()
}

/// The model's output-token rate between this read and the previous one at least 1 s
/// before (the last rate in between); none until two reads.
fn token_rate(model: &str, now: f64) -> Option<f64> {
    static LAST: std::sync::Mutex<std::collections::BTreeMap<String, (f64, f64, Option<f64>)>> = std::sync::Mutex::new(std::collections::BTreeMap::new());
    let tokens = kernel::metrics::MODEL_OUTPUT_TOKENS.value(&[model]).unwrap_or(0.0);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    match last.get(model).copied() {
        Some((at, _, rate)) if now - at < 1.0 => rate,
        Some((at, before, _)) => {
            let rate = Some(((tokens - before).max(0.0) / (now - at) * 10.0).round() / 10.0);
            last.insert(model.into(), (now, tokens, rate));
            rate
        }
        None => {
            last.insert(model.into(), (now, tokens, None));
            None
        }
    }
}

fn block(env: &NodeEnv, platform: &Value, f: &controller::fleet::Fleet) -> Result<(Block, Load)> {
    let need = controller::node_state::demand(&f.spec, platform).unwrap_or_default();
    let work = env.store.root.join(&f.workspace);
    let resident = nodecore::utilization::read(&work, 60.0).last().filter(|s| now() - s.at < 120.0)
        .map(|s| s.v.values().filter_map(|row| row.get(4).copied().flatten()).sum::<f64>().round() as i64);
    let disk = multiplet_disk::disk_quota::fleet_status(Some(platform), &f.uid).map_err(|e| from_controller(crate::env::disk_error(e)))?;
    let overhead = disk.as_ref().and_then(|d| d.get("overhead")).filter(|o| o.is_object());
    let footprint = multiplet_disk::disk_quota::footprint_bytes(disk.as_ref()).map_err(|e| from_controller(crate::env::disk_error(e)))?;
    let observed = std::fs::read_to_string(work.join("agents/observed.json")).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok());
    let agents: Option<Vec<&Value>> = observed.as_ref().and_then(|o| o.get("agents")?.as_array()).map(|a| a.iter().filter(|a| a.is_object()).collect());
    let in_model = agents.as_ref().map(|a| a.iter().filter(|a| nodecore::fleet_stats::canonical(a["state"].as_str().unwrap_or_default()) == "in_model").count());
    let declared = f.spec["spec"]["agents"].as_array().map(Vec::len);
    let calls = |key| observed.as_ref().and_then(|o| o[key].as_f64()).unwrap_or(0.0);
    let model = f.spec["spec"]["model"]["profile"].as_str().unwrap_or("default").to_owned();
    let load = Load { model, active: calls("model_active"), queued: calls("model_queued") };
    let block = Block {
        name: f.name.clone(),
        phase: f.phase,
        vms: need["vms"].clone(),
        cpu: need["cpu"].clone(),
        memory_mib: need["memoryMiB"].clone(),
        resident_mib: resident,
        disk_mib: mib(footprint.as_ref()),
        disk_limit_mib: disk.as_ref().map_or(Value::Null, |d| d["limit_mib"].clone()),
        disk_tenant_mib: overhead.and(mib(disk.as_ref().and_then(|d| d.get("used_bytes")))),
        disk_overhead_mib: overhead.and_then(|o| mib(o.get("bytes"))),
        agents: agents.as_ref().map(Vec::len).or(declared),
        in_model,
        network: (),
    };
    Ok((block, load))
}

/// Since when a fleet waits: its last `built` or `admitted` stage (one keyed read), else its
/// last update; why: the reason recorded on the fleet.
fn wait(env: &NodeEnv, f: &FleetView) -> Result<Waiting> {
    let stage = env.store.connect(|db| Ok(::store::events::stage_at(db, &f.name, &["built", "admitted"])?))?;
    let since = stage.or_else(|| f.stored.as_ref().map(|stored| stored.updated)).unwrap_or_else(now);
    Ok(Waiting { name: f.name.clone(), phase: f.phase, waited_s: ((now() - since) * 10.0).round() / 10.0, reason: f.error.clone() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reclaimer_is_stale_after_three_intervals_and_at_least_thirty_seconds() {
        let state = Path::new("/host/memreclaim/state.json");
        assert_eq!(stale_reclaimer(Some(990.0), 2.0, 1000.0, state), None);
        assert_eq!(stale_reclaimer(Some(965.0), 2.0, 1000.0, state).unwrap().check, "memory.reclaimer");
        assert_eq!(stale_reclaimer(Some(965.0), 20.0, 1000.0, state), None);
        let never = stale_reclaimer(None, 2.0, 1000.0, state).unwrap();
        assert_eq!(never.severity, Severity::Critical);
        assert!(never.detail.contains("/host/memreclaim/state.json"), "{}", never.detail);
    }

    /// Only the default model's endpoint makes the node critical when it is down.
    #[test]
    fn an_unreachable_model_is_critical_only_when_it_is_the_default() {
        assert!(matches!(unreachable_model("default".into(), "refused").severity, Severity::Critical));
        let spare = unreachable_model("spare".into(), "refused");
        assert!(matches!(spare.severity, Severity::Warning));
        assert_eq!((spare.check, spare.key.as_deref()), ("model.unreachable", Some("spare")));
        assert_eq!(signals(&Healthz { reasons: vec![spare] })["status"], "warning");
    }

    /// The shape the control plane's health fold and the release gate read.
    #[test]
    fn reasons_are_served_as_signals() {
        let ok = signals(&Healthz::default());
        assert_eq!((ok["status"].as_str(), ok["signals"].as_array().map(Vec::len)), (Some("ok"), Some(0)));
        let down = Healthz { reasons: vec![
            critical("model.unreachable", Some("default".into()), "model default: its endpoint does not answer".into()),
            Reason { check: "config.refused", key: None, severity: Severity::Warning, detail: "1 configuration value".into() },
        ] };
        let report = signals(&down);
        assert_eq!(report["status"], "critical");
        assert_eq!(report["counts"], json!({"critical": 1, "warning": 1, "info": 0}));
        assert_eq!(report["signals"][0], json!({"id": "model.unreachable", "key": "default", "severity": "critical",
                                                "summary": "model default: its endpoint does not answer", "source": "healthz"}));
        assert_eq!(report["signals"][1]["key"], "");
        assert_eq!(report["checked"].as_array().unwrap().len(), CHECKED.len());
    }

    /// The operator's throughput strip: every offered or used model, its harnesses' calls in
    /// flight and waiting, its rating, and the output-token rate between reads.
    #[test]
    fn models_are_drawn_from_the_harnesses_and_the_token_counter() {
        let platform = json!({"models": {"strip-a": {}, "strip-idle": {}}, "health": {"models": {"strip-a": {"rated_generation_tokens_per_s": 4000}}}});
        let loads = [Load { model: "strip-a".into(), active: 3.0, queued: 1.0 }, Load { model: "strip-a".into(), active: 2.0, queued: 0.0 },
                     Load { model: "strip-b".into(), active: 1.0, queued: 4.0 }];
        kernel::metrics::MODEL_OUTPUT_TOKENS.add(&["strip-a"], 1000.0);
        let first = models_view(&platform, &loads, 100.0);
        assert_eq!(first.keys().collect::<Vec<_>>(), ["strip-a", "strip-b", "strip-idle"]);
        assert_eq!(first["strip-a"], ModelView { tokens_per_s: None, rated: Some(4000.0), running: 5.0, queued: 1.0, token_usage: None });
        assert_eq!((first["strip-b"].running, first["strip-b"].queued, first["strip-b"].rated), (1.0, 4.0, None));
        kernel::metrics::MODEL_OUTPUT_TOKENS.add(&["strip-a"], 5000.0);
        assert_eq!(models_view(&platform, &loads, 110.0)["strip-a"].tokens_per_s, Some(500.0));
        assert_eq!(models_view(&platform, &loads, 110.5)["strip-a"].tokens_per_s, Some(500.0));
        assert_eq!(models_view(&platform, &loads, 120.0)["strip-a"].tokens_per_s, Some(0.0));
    }

    #[test]
    fn warnings_recorded_as_metrics_are_reasons() {
        kernel::metrics::IMAGE_STORE_FULL.set(&[], 1.0);
        kernel::metrics::EFFECTS_QUARANTINED.inc(&["torn"]);
        let checks: Vec<_> = recorded().into_iter().map(|r| (r.check, r.severity)).collect();
        assert!(checks.contains(&("storage.image_store", Severity::Warning)), "{checks:?}");
        assert!(checks.contains(&("effects_log.torn_tail", Severity::Warning)), "{checks:?}");
        kernel::metrics::IMAGE_STORE_FULL.set(&[], 0.0);
    }

    #[test]
    fn a_node_without_a_readable_database_is_down() {
        let dir = tempfile::tempdir().unwrap();
        let healthz = check(dir.path());
        assert_eq!((healthz.status(), healthz.http_status()), ("down", 503));
        assert!(healthz.reasons.iter().any(|r| r.check == "database"), "{healthz:?}");
    }
}
