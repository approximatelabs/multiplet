use super::*;


pub const CAPACITY_PHASES: &[Phase] = &[Phase::Running, Phase::Starting, Phase::Stopping, Phase::Building, Phase::Queued];
pub fn node_disk(c: &Node) -> Result<Value> {
    c.node_disk_status(c.platform()?)
}
// Accepted fleets that hold no reservation yet (building, or queued here): the
// control plane subtracts their demand from the free headroom above, so it
// places alongside them instead of waiting for this queue to empty.
pub fn h_capacity(c: &Node, p: &Params) -> JsonReply {
    params(p, &[])?;
    let fleets = c.list_phases(CAPACITY_PHASES, false)?;
    let fleets = fleets.into_iter().map(controller::fleet::Fleet::from_view).collect::<kernel::Result<Vec<_>>>()
        .map_err(|e| crate::api::from_controller(e.into()))?;
    let budget = c.c.capacity_status(&fleets, true).map_err(|e| crate::api::from_controller(e.into()))?;
    let free_cpu = available(&budget, |r| r.cpu);
    let free_memory = available(&budget, |r| r.memory_mib).trunc()?;
    let free_vms = available(&budget, |r| r.vms).trunc()?;
    // Unreleased network records, builds and orphaned leases included
    // (workspace_index.leases: an inotify-maintained count, not a scan per request).
    let used = nodecore::workspace_index::leases(c.store_root())
            .count()
            .map_err(|e| resources::Error::io(e.to_string()))?; // an inotify read failure is an IoError
    let max_slots = c.platform().ok()
        .and_then(|p| p.get("networkSlots").and_then(Value::as_u64))
        .map(|n| n as usize)
        .unwrap_or(NETWORK_SLOTS);
    let slots = max_slots.saturating_sub(used);
    let mut queue = vec![];
    for f in &fleets {
        if item(item(&f.spec, "spec")?, "state")? == "running"
            && matches!(f.phase, Phase::Building | Phase::Queued | Phase::Starting)
        {
            queue.push(f)
        }
    }
    // Subtract accepted demand that does not hold a reservation yet.
    let (mut cpu, mut mem, mut vms) = (0.0, 0_i64, 0_i64);
    let mut starting = 0;
    for f in &queue {
        if f.phase == Phase::Starting {
            starting += 1;
            continue;
        }
        let need = c.c.resources(&f.spec).map_err(crate::api::from_controller)?;
        cpu = round_n(cpu + numeric(&need["cpu"])?.to_f64(), 3);
        mem = mem.checked_add(numeric(&need["memoryMiB"])?.whole()?).ok_or_else(|| {
            resources::Error::other("integer out of range")
        })?;
        vms = vms.checked_add(numeric(&need["vms"])?.whole()?).ok_or_else(|| {
            resources::Error::other("integer out of range")
        })?;
    }
    let mut v = json!({"memory_mib":free_memory,"cpu":free_cpu,"vms":free_vms,"network_slots":slots,
        "queue_depth":queue.len(),"pending":{"cpu":cpu,"memory_mib":mem,"vms":vms},"starting":starting,"held":c.c.queue_hold().map_err(|e| crate::api::from_controller(e.into()))?,"admission_budget":{"capacity":budget.capacity,"committed":budget.committed,"over_by":budget.over_by,"over_budget":budget.over_budget}});
    let disk = node_disk(c)?;
    if nonempty_object(&disk) {
        v["disk"] = disk
    }
    Ok((200, v))
}
pub fn platform(c: &Node) -> Result<Value> {
    let backend = c.setting("backend")?;
    let path = get(or_empty(&backend), "platform")?;
    if !nonempty_text(path) {
        return Ok(Value::Null);
    }
    Ok(multiplet_config::bootstrap(serde_json::from_str(
        &c.read_text(&resources::system::path_value(path)?)?,
    ).map_err(json_error)?))
}
// The ``limits``-section rows as this node holds them: the registry's values, with a VM
// no wider than the CPUs the node gives fleets (its resource profile's workers): a wider
// VM would be accepted and its fleet wait in the queue as "never fits".
pub fn node_limits(config: &Value) -> Result<Value> {
    let mut limits = Value::Object(multiplet_spec::limit_registry::node_limits());
    let rc = or_empty(get(or_empty(config), "resourceContract")?);
    let w = get(rc, "workerCpus")?;
    if nonempty_array(w) {
        let n = array(w)?.len();
        let top = item(&limits, "max_vm_cpu")?;
        if ordered(&n.into(), top, "<")? {
            limits["max_vm_cpu"] = n.into()
        }
    }
    Ok(limits)
}
// Published fleet limits: this node's value of every registry row a node may set
// (multiplet_spec.limits.PUBLISHED). The ``limits``-section rows, its disk quota
// defaults and maxima, its per-fleet published-port cap (0 when it has no publish
// addresses) and what a fleet's own model endpoint may ask for.
pub fn limits(c: &Node) -> Result<Value> {
    let config = c.platform()?;
    let mut v = json!({});
    update_dict(&mut v, node_limits(config)?)?;
    update_dict(&mut v, c.disk_limits(config)?)?;
    update_dict(&mut v, c.port_limits(config)?)?;
    update_dict(&mut v, nodecore::model_endpoints::published_limits())?;
    Ok(v)
}
// The ``limits``-section rows alone (agents, VM size, lifetime): what the checks of
// an operation on an existing fleet read.
pub fn own_limits(c: &Node) -> Result<Value> {
    node_limits(c.platform()?)
}
pub fn burst_admission(c: &Node) -> Result<Value> {
    let config = c.platform()?;
    let cap = or_empty(get(or_empty(config), "capacity")?);
    let mem = get(cap, "memoryMiB")?;
    let pool = if nonzero_number(mem) { whole(mem)? } else { 0 };
    let (share, headroom, max_burst) = controller::orchestration::reservations::burst_admission(pool as f64)
        .map_err(|e| crate::api::api_error(e.into()))?;
    Ok(json!({"share": share, "headroom_mib": headroom, "max_burst_mib": max_burst}))
}
pub fn lifetime(c: &Node, value: &Value, label: &str) -> Result<Value> {
    let limits = own_limits(c)?;
    let top = item(&limits, "max_lifetime_s")?;
    if !positive_int(value) || !ordered(value, top, "<=")? {
        return Err(bad(format!(
            "{label} must be an integer between 1 and {}",
            display_value(top)
        )));
    }
    Ok(value.clone())
}
// ``{endpoint url: agents}`` of the fleets waiting to start here (queued or
// building, wanted running), by the managed SGLang endpoint their profiles use.
pub(super) fn queued_agents(c: &Node, config: &Value) -> Result<Value> {
    let mut urls = BTreeMap::new();
    let profiles = or_empty(get(config, "models")?);
    for (name, profile) in mapping(profiles)? {
        if !profile.is_object() {
            continue;
        }
        let raw = crate::api::raw_profile(profile)?;
        let model_error = |e: harness::errors::Error| Error::External(harness::errors::public_class(&e), e.message);
        if harness::modelbackend::kind_of(&raw).map_err(model_error)? == Some("sglang") {
            let url = harness::modelbackend::endpoint_url(&raw).map_err(model_error)?;
            if !url.is_empty() {
                urls.insert(name.as_str(), url.trim_end_matches('/').to_owned());
            }
        }
    }
    let mut queued = BTreeMap::<&str, u64>::new();
    for fleet in c.list_phases(&[Phase::Queued, Phase::Building], true)? {
        let spec = inner_spec(&fleet)?;
        if spec["state"] != "running" || spec["agents"].is_null() {
            continue;
        }
        let fallback = spec["model"]["profile"].as_str().unwrap_or("default");
        for agent in array(&spec["agents"])? {
            let profile = agent.get("model").map(Value::as_str).unwrap_or(Some(fallback));
            if let Some(url) = profile.and_then(|p| urls.get(p)).filter(|u| !u.is_empty()) {
                *queued.entry(url.as_str()).or_default() += 1;
            }
        }
    }
    serde_json::to_value(queued).map_err(json_error)
}

pub fn admission_report(c: &Node, config: &Value) -> Result<Value> {
    let endpoints = resources::admission::report(config, Some(&queued_agents(c, config)?), None)
        .map_err(crate::api::admission_error)?;
    Ok(json!({"at": kernel::clock::wall_time(), "endpoints": endpoints}))
}
// This node's share of each shared model server: per managed SGLang endpoint, its
// demand and the cap and cache share in effect.
pub fn h_admission(c: &Node, p: &Params) -> JsonReply {
    params(p, &[])?;
    let config = platform(c)?;
    Ok((
        200,
        if nonempty_object(&config) {
            admission_report(c, &config)?
        } else {
            json!({"at": kernel::clock::wall_time(), "endpoints": []})
        },
    ))
}
// ``POST /admission {"grants": [...]}``: the control plane's grants of shared model
// servers, applied by the endpoints' admission daemons within a
// second. Answers as GET /admission, after the grants are stored.
pub fn h_post_admission(c: &Node, p: &Params, b: &Value) -> JsonReply {
    params(p, &[])?;
    fields(b, &["grants"], &["grants"], "body")?;
    let config = platform(c)?;
    if !nonempty_object(&config) || !nonempty_text(get(&config, "controlRoot")?) {
        return Err(bad("this node has no managed model endpoints to grant"));
    }
    let urls = resources::admission::endpoint_urls(&config).map_err(crate::api::admission_error)?;
    let grants = b["grants"].as_array().ok_or_else(|| bad("grants must be a list"))?;
    let root = PathBuf::from(text(&config["controlRoot"])?);
    nodecore::model_grants::accept(&root, grants, Some(&urls), kernel::clock::wall_time()).map_err(|e| match e.kind {
        kernel::Kind::Invalid => bad(e.message),
        _ => crate::api::typed_api_error(e),
    })?;
    Ok((200, admission_report(c, &config)?))
}
// The node's health report (healthz::report): the healthz reasons as signals, the packing view.
pub fn h_health(c: &Node, p: &Params) -> JsonReply {
    params(p, &[])?;
    crate::healthz::report(&c.c.effects.store.root).map(|v| (200, v)).map_err(crate::api::api_error)
}
// The node's /metrics over the link, for a control plane that scrapes its nodes: the
// Prometheus text in a JSON envelope (the link carries JSON).
pub fn h_node_metrics(c: &Node, p: &Params) -> JsonReply {
    params(p, &[])?;
    crate::healthz::scrape(&c.c.effects.store.root);
    Ok((200, json!({"content_type": "text/plain; version=0.0.4", "text": kernel::metrics::render()})))
}
#[derive(Clone, Debug, PartialEq)]
pub struct ModelStatus {
    pub healthy: bool,
    pub detail: Option<String>,
}
pub type ModelHealth = BTreeMap<String, ModelStatus>;

#[derive(Deserialize)]
pub(super) struct AdvertisedModels {
    #[serde(default)]
    pub(super) models: Vec<AdvertisedModel>,
}
#[derive(Deserialize)]
pub(super) struct AdvertisedModel {
    pub(super) name: String,
    pub(super) model: Option<String>,
    pub(super) backend: Option<String>,
    #[serde(default)]
    pub(super) adapters: Vec<String>,
}

#[derive(Default)]
struct HealthCache {
    entries: std::collections::HashMap<std::ffi::OsString, (f64, ModelHealth)>,
    refreshing: std::collections::HashSet<std::ffi::OsString>,
}

static HEALTH: LazyLock<(Mutex<HealthCache>, std::sync::Condvar)> =
    LazyLock::new(|| (Mutex::new(HealthCache::default()), std::sync::Condvar::new()));

struct HealthRefreshGuard(std::ffi::OsString);
impl Drop for HealthRefreshGuard {
    fn drop(&mut self) {
        let (lock, cv) = &*HEALTH;
        lock.lock().unwrap_or_else(|p| p.into_inner()).refreshing.remove(&self.0);
        cv.notify_all();
    }
}

// ``{name: (healthy, detail)}`` for every named model this node provides (the
// driver's receipt), probed at the endpoint its platform ``models`` entry names. A fleet names these models only;
// the endpoints stay here (node/api/SPEC.md "Named models").
pub fn model_health(c: &Node) -> Result<ModelHealth> {
    let adv: AdvertisedModels =
        serde_json::from_value(c.advertised(Some(&json!({})))?).map_err(json_error)?;
    let offered: BTreeSet<_> = adv.models.into_iter().map(|m| m.name).collect();
    let root_key = c.root().as_os_str().to_owned();
    let ttl = multiplet_config::get().api.model_health_cache_s;
    let (lock, cv) = &*HEALTH;
    {
        let mut cache = lock.lock().unwrap();
        loop {
            if let Some((at, value)) = cache.entries.get(&root_key) {
                if kernel::clock::monotonic() - at < ttl && offered.iter().eq(value.keys()) {
                    return Ok(value.clone());
                }
            }
            if cache.refreshing.contains(&root_key) {
                cache = cv.wait(cache).unwrap();
                continue;
            }
            cache.refreshing.insert(root_key.clone());
            break;
        }
    }
    // Singleflight: probe TCP endpoints outside `HEALTH` lock; guard clears `refreshing` on error/panic.
    let _guard = HealthRefreshGuard(root_key.clone());
    let backend = c.setting("backend")?;
    let mut config = json!({});
    if let Some(path) = backend.get("platform").and_then(Value::as_str).filter(|p| !p.is_empty()) {
        match c.read_text(&PathBuf::from(resources::system::fsencode(path)?))
            .and_then(|s| serde_json::from_str(&s).map_err(json_error))
        {
            Ok(platform) => config = platform,
            Err(Error::Dependency(e)) if e.kind == Kind::Invalid || e.is(Kind::Io) => {}
            Err(e) => return Err(e),
        }
    }
    let mut value = ModelHealth::new();
    for name in offered {
        let (healthy, detail) = match config["models"].get(&name).filter(|v| v.is_object()) {
            Some(profile) => c.model_probe(profile)?,
            None => (true, None),
        };
        value.insert(name, ModelStatus { healthy, detail });
    }
    {
        let mut cache = lock.lock().unwrap();
        cache.entries.insert(root_key, (kernel::clock::monotonic(), value.clone()));
    }
    Ok(value)
}
pub(super) fn unavailable_profiles(c: &Node, profiles: &[String]) -> Result<Vec<(String, Option<String>)>> {
    let health = model_health(c)?;
    Ok(profiles.iter().filter_map(|name| match health.get(name) {
        None => Some((name.clone(), Some("not offered by this node".into()))),
        Some(status) if !status.healthy => Some((name.clone(), status.detail.clone())),
        _ => None,
    }).collect())
}
pub(super) fn omitted_public_lifetime(manifest: &Value) -> bool {
    manifest["apiVersion"] == "fleet/v1"
        && manifest["spec"].is_object()
        && manifest["spec"].get("lifetime").is_none()
}

// The normalized, limit-checked manifest a create would submit. Shared by
// create and validate so the two cannot drift. Without an override, keep the
// spec's lifetime or default a new fleet/v1 manifest to manual.
pub(super) fn create_doc(
    c: &Node,
    spec: &Value,
    id: &str,
    lifetime: &Value,
    limits: &Value,
) -> Result<Value> {
    let mut manifest = spec.clone();
    if !manifest.is_object() || !manifest["spec"].is_object() {
        return Err(bad("spec must be a fleet/v1alpha1 manifest object"));
    }
    let m = manifest
        .as_object_mut()
        .unwrap()
        .entry("metadata")
        .or_insert_with(|| json!({}));
    if !m.is_object() {
        return Err(bad("spec.metadata must be an object"));
    }
    if m.get("name").is_some_and(|n| n != id) {
        return Err(bad(
            "spec.metadata.name must be omitted; the node names the fleet by fleet_id",
        ));
    }
    m["name"] = id.into();
    let default_manual = omitted_public_lifetime(&manifest) && lifetime.is_null();
    let life = manifest["spec"]
        .as_object_mut()
        .unwrap()
        .entry("lifetime")
        .or_insert_with(|| {
            if default_manual {
                json!({"mode": multiplet_spec::v1::DEFAULT_LIFETIME_MODE})
            } else {
                json!({})
            }
        });
    if !life.is_object() {
        return Err(bad("spec.spec.lifetime must be an object"));
    }
    if !lifetime.is_null() {
        if life["mode"] == "manual" {
            return Err(bad("manual lifetime forbids lifetime_s"));
        }
        life["seconds"] = lifetime.clone()
    }
    let mut doc = nodecore::fleetfile::normalize(&manifest, true).map_err(crate::api::api_error)?;
    let metadata = std::mem::replace(&mut doc["metadata"], json!({}));
    let life = item(item(&doc, "spec")?, "lifetime")?;
    let default_limits;
    let limits = if nonempty_object(limits) {
        limits
    } else {
        default_limits = Value::Object(multiplet_spec::limit_registry::node_limits());
        &default_limits
    };
    let seconds = if get(life, "mode")? == "manual" {
        &Value::Null
    } else {
        item(life, "seconds")?
    };
    if let Some(e) = c.limit_errors(&doc, limits, seconds)?.first() {
        return Err(bad(e));
    }
    doc["metadata"] = metadata;
    Ok(doc)
}
// Placed here again while this node holds an unconfirmed copy of an epoch
// its control plane gave up on: the copy takes the new epoch.
//
// Checked on first apply only: a resent create replays its stored answer.
// The fleet's own model endpoints are checked when it starts.
pub fn h_create_fleet(
    c: &Node,
    p: &Params,
    b: &Value,
) -> JsonReply {
    params(p, &[])?;
    fields(
        b,
        &[
            "request_id",
            "fleet_id",
            "spec",
            "lifetime_s",
            "funded_seconds",
            "authority_version",
            "placement",
        ],
        &["request_id", "fleet_id", "spec"],
        "body",
    )?;
    let rid = uuid_field(b["request_id"].as_str(), "request_id")?;
    let id = uuid_field(b["fleet_id"].as_str(), "fleet_id")?;
    let one = json!(1);
    let version = b.get("authority_version").unwrap_or(&one);
    if !json_int(version) || version != &one {
        return Err(bad("authority_version must be 1"));
    }
    let explicit_lifetime = b.get("lifetime_s");
    let manual = b["spec"]["spec"]["lifetime"]["mode"] == "manual"
        || (explicit_lifetime.is_none() && omitted_public_lifetime(&b["spec"]));
    if manual && explicit_lifetime.is_some() {
        return Err(bad("manual lifetime forbids lifetime_s"));
    }
    let life = match explicit_lifetime {
        Some(seconds) => lifetime(c, seconds, "lifetime_s")?,
        None if manual => Value::Null,
        None => return Err(bad("finite create requires lifetime_s")),
    };
    let doc = create_doc(c, &b["spec"], &id, &life, &limits(c)?)?;
    let funding = &b["funded_seconds"];
    if !funding.is_null() && (!manual || !positive_int(funding)) {
        return Err(bad(
            "funded_seconds requires manual lifetime and positive integer seconds",
        ));
    }
    let epoch = &b["placement"];
    if !epoch.is_null() && !positive_int(epoch) {
        return Err(bad("placement must be a positive integer epoch"));
    }
    let (response, _) = idempotent(c, &rid, Some(&id), "create", b, || {
        let (phase, generation) = if c.fleet(&id)?.is_some() {
            let can_adopt = if epoch.is_null() {
                false
            } else if let Some(held) = c.c.placement(&id).map_err(crate::api::from_controller)? {
                !held.confirmed && Num::from_number(&held.epoch)? < numeric(epoch)?
            } else {
                false
            };
            if !can_adopt {
                return Err(api_error(Code::Conflict,
                    "fleet_id already exists",
                    ErrorDetails::Empty {},
                ));
            }
            c.command(
                "placement",
                &json!({"name":id,"placement":epoch,"action":"adopt"}),
            )?;
            let fleet = c.get(&id)?;
            (phase(c, &fleet)?, fleet.generation)
        } else {
            let spec = item(&doc, "spec")?;
            let mut profiles = Vec::new();
            for profile in multiplet_spec::fleet::profiles_of(spec) {
                let name = text(&profile)?;
                if spec["endpoints"].get(name).is_none() {
                    profiles.push(name.to_owned());
                }
            }
            let down = unavailable_profiles(c, &profiles)?;
            if !down.is_empty() {
                return Err(api_error(Code::ModelUnavailable,
                    down.iter()
                        .map(|(p, why)| {
                            format!("model {p} is not available on this node: {}", why.as_deref().unwrap_or("null"))
                        })
                        .collect::<Vec<_>>()
                        .join("; "),
                    ErrorDetails::Empty {},
                ));
            }
            let mut absent = vec![];
            for name in multiplet_spec::endpoints::secrets_of(spec) {
                if !nodecore::fleet_secrets::path(c.root(), &id, &name).is_file() {
                    absent.push(name)
                }
            }
            if !absent.is_empty() {
                return Err(bad(format!(
                    "the fleet names secrets this node was not given: {}",
                    absent.join(", ")
                )));
            }
            let request = controller::Submit::new(doc, funding.as_number().cloned(), epoch.as_number().cloned());
            let reply = c.c.submit(request).map_err(|e| crate::api::fleet_error(e.into()))?;
            let lifecycle = c.c.lifecycle(&reply, None).map_err(|e| crate::api::from_controller(e.into()))?;
            (lifecycle.phase.to_owned(), reply.generation)
        };
        Ok((
            json!({"fleet_id":id,"phase":phase,"operation_id":rid}),
            json!({"generation":generation}),
            RequestStatus::Recorded,
        ))
    })?;
    Ok((202, response))
}

pub fn node_id(c: &Node) -> Result<Value> {
    let fresh = multiplet_spec::ids::uuid7(None).map_err(|e| crate::api::api_error(driver::Error::from(e)))?;
    c.set_setting_once("node_id", &fresh)?;
    c.setting("node_id")
}
pub fn software_identity(build: &Value) -> Result<Value> {
    Ok(
        json!({"commit":get(build,"multiplet_commit")?,"runtime_sha256":get(build,"runtime_binary_sha256")?}),
    )
}
pub(super) fn project(v: &Value, keys: &[&str], missing: bool) -> Result<Value> {
    let mut out = Map::new();
    for k in keys {
        if let Some(value) = field(v, k)? {
            out.insert((*k).into(), value.clone());
        } else if missing {
            out.insert((*k).into(), Value::Null);
        }
    }
    Ok(Value::Object(out))
}
// Creates may carry a placement epoch, held until confirmed (placement fencing).
//
// Secrets a fleet's keyed endpoints name: PUT /fleets/{id}/secrets/{name} before its create.
//
// spec.volumes (every volume, shared included) when the backend mounts them.
pub fn h_info(c: &Node, p: &Params) -> JsonReply {
    params(p, &[])?;
    let build = c.read_json(crate::api::build_json_path())?;
    let adv = c.advertised(Some(&Value::Null))?;
    let offered = nodecore::apps::offered(&adv);
    let capabilities = controller::effects::Backend::capabilities(&c.c.effects).map_err(crate::api::from_controller)?;
    let has = |k: &str| capabilities.iter().any(|s| s == k);
    let mut apps = Vec::new();
    let named: BTreeMap<_, _> = mapping(&offered)?.iter().collect();
    for a in named.values() {
        apps.push(project(a, &["name", "machine", "description"], true)?)
    }
    let models = {
        let adv: AdvertisedModels =
            serde_json::from_value(c.advertised(Some(&json!({})))?).map_err(json_error)?;
        let profiles: Vec<_> = adv.models.iter().map(|m| m.name.clone()).collect();
        let down: BTreeMap<_, _> = unavailable_profiles(c, &profiles)?.into_iter().collect();
        let mut out = vec![];
        for m in adv.models {
            let problem = down.get(&m.name);
            let mut view = json!({"name": m.name, "model": m.model, "backend": m.backend, "healthy": problem.is_none()});
            if !m.adapters.is_empty() {
                view["adapters"] = json!(m.adapters);
            }
            if let Some(detail) = problem {
                view["detail"] = json!(detail);
            }
            out.push(view);
        }
        out
    };
    let mut v = json!({"node_id":node_id(c)?,"hostname":nodecore::failures::hostname(),"api_version":API_VERSION,"run_views":1,"software":software_identity(&build)?,
        "execution_authority":field(&c.advertised(Some(&json!({})))?,"execution_authority")?.cloned().unwrap_or_else(||json!({"version":1})),"backend":c.backend_name()?});
    let mut caps = Vec::new();
    for k in PUBLIC_CAPABILITIES {
        if has(k) {
            caps.push(*k)
        }
    }
    v["capabilities"] = json!(caps);
    v["limits"] = limits(c)?;
    v["lifetime_modes"] = json!(["finite", "manual"]);
    v["funding_leases"] = true.into();
    v["reservation_bounds"] = 1.into();
    if has("memory_burst") {
        v["burst_admission"] = burst_admission(c)?
    }
    v["placement_fencing"] = 1.into();
    v["model_endpoints"] = 1.into();
    v["secrets"] = 1.into();
    v["secrets_key"] = nodecore::fleet_secrets::public_key(c.root()).map(Value::String).map_err(crate::api::typed_api_error)?;
    v["datasets"] = 1.into();
    if has("volumes") {
        v["volumes"] = 1.into()
    }
    v["exports"] = json!({"volumes":1,"snapshot":1});
    v["resource_contract"] = field(&c.advertised(Some(&json!({})))?, "resource_contract")?
        .cloned()
        .unwrap_or_else(|| json!({"version":1,"mode":"managed","qualified":false}));
    if c.advertised(None)?.get("storage").is_some() {
        v["storage"] = item(&c.advertised(None)?, "storage")?.clone()
    }
    let disk = node_disk(c)?;
    if nonempty_object(&disk) {
        v["disk"] = disk
    }
    v["models"] = Value::Array(models);
    v["apps"] = Value::Array(apps);
    Ok((200, v))
}
// Agents lost on this node (incident.agent_lost: stopped short of their task, failed or
// stuck), newest first, with cause and evidence; ``fleet`` narrows it to one fleet.
pub fn h_losses(c: &Node, p: &Params) -> JsonReply {
    params(p, &["fleet", "limit"])?;
    let name = p
        .get("fleet")
        .map(|id| resolve_name(c, id))
        .transpose()?;
    let name = name.as_deref();
    let limit = int_param(p, "limit", 1000, 1, 1000)?;
    let found = c.c.connect(|db| controller::observe::losses(db, name, limit))
        .map_err(crate::api::from_controller)?;
    let found = serde_json::to_value(found).map_err(json_error)?;
    // The ids of the fleets the losses name, not of every fleet the node has.
    let mut ids = Map::new();
    for r in array(item(&found, "items")?)?.iter() {
        let Some(name) = r.get("fleet").and_then(Value::as_str) else { continue };
        if !ids.contains_key(name) {
            if let Some(fleet) = c.fleet(name)? {
                ids.insert(name.to_owned(), Value::from(fleet_id(&fleet.name, Some(&fleet.uid))?));
            }
        }
    }
    let mut items = Vec::new();
    for r in array(item(&found, "items")?)?.iter() {
        let mut record = mapping(r)?.clone();
        record.remove("fleet");
        let mut v = Value::Object(record);
        v["fleet_id"] = ids
            .get(text(item(r, "fleet")?)?)
            .cloned()
            .unwrap_or(Value::Null);
        v["at"] = json!(wire_timestamp(item(r, "at")?)?);
        let stopped = item(r, "stopped_at")?;
        v["stopped_at"] = if nonzero_number(stopped) {
            json!(wire_timestamp(stopped)?)
        } else {
            Value::Null
        };
        items.push(v)
    }
    Ok((
        200,
        json!({"items":items,"by_cause":item(&found,"by_cause")?}),
    ))
}
// Everything create would check, with no side effects: no DB writes, no
// asset-store writes, no build. Spec problems are ``200 {valid: false}``;
// only a malformed request body is a 4xx.
pub fn h_validate(c: &Node, p: &Params, b: &Value) -> JsonReply {
    params(p, &[])?;
    fields(b, &["spec", "lifetime_s", "assets"], &["spec"], "body")?;
    if b["spec"]["spec"]["lifetime"]["mode"] == "manual" && b.get("lifetime_s").is_some() {
        return Err(bad("manual lifetime forbids lifetime_s"));
    }
    let life = if b["lifetime_s"].is_null() {
        Value::Null
    } else {
        lifetime(c, &b["lifetime_s"], "lifetime_s")?
    };
    let (assets, mut errors) = nodecore::assets::decode_assets(&b["assets"]).map_err(|e| crate::api::api_error(e.into()))?.into_parts();
    let provided: BTreeSet<_> = assets.into_keys().collect();
    let mut warnings = vec![];
    let mut doc = None;
    let checked = (|| {
        let launch = doc.insert(create_doc(c, &b["spec"], &c.validate_uuid4()?, &life, &limits(c)?)?);
        c.c.validate_capabilities(launch).map_err(crate::api::from_controller)?;
        <crate::env::NodeEnv as controller::effects::Backend>::check_ports(&c.c.effects, &item(item(launch, "spec")?, "vms")?.to_string(), &c.platform()?.to_string()).map_err(crate::api::from_controller)
    })();
    match checked {
        Ok(()) => {}
        Err(e @ Error::FleetFailures { .. }) => return Err(e),
        Err(Error::Dependency(x)) if x.is(Kind::Unavailable) => return Err(x.into()),
        Err(e) if matches!(e, Error::Api(_)) || e.is_control() => errors.push(e.message().into()),
        Err(Error::Dependency(e)) if e.kind == Kind::Invalid =>
        {
            errors.push(format!("invalid spec: {}", e.message))
        }
        Err(e) => return Err(e),
    }
    let refs = multiplet_spec::inputs::asset_refs(doc.as_ref().unwrap_or(&b["spec"]));
    for (d, label, _) in &refs {
        if !digest_ok(d) {
            continue;
        }
        if !provided.contains(d)
            && !c.root().join("assets").join(d).is_file()
        {
            if b["assets"].get(d).is_some() {
                continue;
            }
            warnings.push(format!("{label} asset {d} was not provided and is not on the node: send it with the launch (or here, to have it checked)"))
        }
    }
    for k in &provided {
        if !refs.iter().any(|r| &r.0 == k) {
            warnings.push(format!("asset {k} is not referenced by the spec"))
        }
    }
    if let Some(doc) = &doc {
        let images = nodecore::imagestore::ImageStore::new(c.root()).map_err(|e| crate::api::api_error(e.into()))?;
        for (name, img) in item(item(&doc, "spec")?, "images")?
            .as_object()
            .ok_or_else(|| {
                resources::Error::other("images have no attribute 'items'")
            })?
        {
            let Some(tag) = get(img, "image")?.as_str().filter(|tag| !tag.is_empty()) else { continue };
            if images.has(tag).map_err(|e| crate::api::api_error(e.into()))? {
                continue;
            }
            let found = c.build_row(tag)?;
            if let Some(row) = found.as_ref() {
                if matches!(row.phase, BuildPhase::Evicted | BuildPhase::Built) {
                    errors.push(format!("images.{name}: image reference {}: the image was evicted from this node's image store after it went unused; submit the build again to rebuild it",tag))
                }
            } else {
                errors.push(format!(
                    "images.{name}: image reference {} is not built and has no pending build",
                    tag
                ))
            }
        }
    }
    let mut seen = HashSet::new();
    errors.retain(|v| seen.insert(v.clone()));
    seen.clear();
    warnings.retain(|v| seen.insert(v.clone()));
    let mut v = json!({"valid":errors.is_empty(),"errors":errors,"warnings":warnings});
    if let Some(doc) = doc {
        let mut need = c.c.resources(&doc).map_err(crate::api::from_controller)?;
        v["demand"] = json!({"cpu":need["cpu"].take(), "memory_mib":need["memoryMiB"].take(), "vms":need["vms"].take()})
    }
    Ok((200, v))
}
