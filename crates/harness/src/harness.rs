//! Deployment and the start, pause, and clone lifecycle of one fleet's harness.

use crate::doc::{self, Affordance, AppRef, DeployedAgent, Fleet, HarnessSettings, ModelsFile, NodeConfig, Obj, Pins, ProcessId, ResolvedModel, ShellBinding, SummaryProps, Vm};
use crate::errors::{self, Error, Kind, Result};
use crate::host::Host;
use crate::model_cache;
use crate::modelbackend::{self, RawProfile};
use crate::spec::{self, DEFAULT_APP};
use crate::{apps, runtime_inputs, system};
use network::network::AddressMap;
use serde::Deserialize;
use serde_json::Value;
use indexmap::IndexMap;
use nodecore::agent_stops::ObservedAgent;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt;
use resources::harness_record;
use std::path::{Path, PathBuf};

fn grouped(number: i64) -> String {
    let negative = number < 0;
    let text = number.unsigned_abs().to_string();
    let mut out = String::new();
    for (index, byte) in text.bytes().rev().enumerate() {
        if index > 0 && index % 3 == 0 { out.push(','); }
        out.push(byte as char);
    }
    let body: String = out.chars().rev().collect();
    if negative { format!("-{body}") } else { body }
}

fn flag(map: &Obj, key: &str) -> bool {
    map.get(key).is_some_and(multiplet_spec::json::truthy)
}

fn read_value(path: &Path) -> Result<Value> {
    Ok(system::read_json(path)?.unwrap_or(Value::Null))
}

/// The fleet's record's `harness`.
fn section(work: &Path) -> Result<harness_record::Harness> {
    harness_record::read(work).map_err(crate::host::resource_error)
}

/// Change the fleet's record's `harness` (under the fleet's lifecycle lock, which every
/// caller of the start, pause and stop holds).
fn record(work: &Path, change: impl FnOnce(&mut harness_record::Harness)) -> Result<()> {
    harness_record::update(work, change).map_err(crate::host::resource_error)
}

/// The channel registry's agent id. It is never one of the fleet's own agents.
pub fn channel_hub(agent_ids: &[String]) -> String {
    let mut hub = "multiplet-channels".to_string();
    while agent_ids.contains(&hub) { hub.push_str("-hub"); }
    hub
}

/// `agents/control` belongs to the workspace owner, so the control API can publish
/// there without root while this side creates `agents/` as root.
pub fn control_directory(work: &Path) -> Result<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let work = system::normalized_path(work);
    system::check_path(&work, "stat")?;
    let owner = std::fs::metadata(&work).map_err(|error| Error::os(&error, Some(&work)))?;
    let control = work.join("agents/control");
    for path in [control.clone(), control.join("inbox")] {
        system::mkdir_parents(&path)?;
        if unsafe { libc::geteuid() } == 0 { std::os::unix::fs::chown(&path, Some(owner.uid()), Some(owner.gid())).map_err(|error| Error::os(&error, Some(&path)))?; }
    }
    Ok(control)
}

/// Write one control-inbox message, once. A repeat of the same operation is a no-op.
pub fn message(work: &Path, operation: &str, targets: &[String], payload: &Value) -> Result<()> {
    if operation.contains('/') || operation.contains('\0') {
        return Err(Error::invalid("operation id must be a file name"));
    }
    // Contract 9: one `message` event per target over the run's control socket, keyed by
    // the operation, so a repeat is journaled but not taken again. A run must be running
    // to take it (contract 8 kept a mailbox file for the next start).
    let socket = work.join(CONTROL_SOCKET);
    for target in targets {
        kernel::affordance_control::post(&socket, target, "message", payload, Some(operation)).map_err(|error| {
            if kernel::affordance_control::not_running(&error) {
                Error::control("the fleet's run is not running: the message was not delivered".to_owned())
            } else {
                Error::control(format!("message to {target}: {}", error.message))
            }
        })?;
    }
    Ok(())
}

pub use crate::modelbackend::summary_props;

/// Fold props from `apps.session.config.fold`, checked against the profile fold beneath it.
fn check_fold(fleet: &Value, profile_fold: Option<&Value>) -> Result<()> {
    let problems = multiplet_spec::session::effective_fold_problems(&[profile_fold, Some(fleet)]);
    if !problems.is_empty() {
        return Err(Error::control(format!(
            "apps.session.config.fold over the model's fold and the session defaults: {}",
            problems.join("; ")
        )));
    }
    Ok(())
}

/// A raw model profile. The fleet profile is the default. One this node does not serve is refused.
fn profile_of(spec: &Fleet, config: &NodeConfig, name: &str) -> Result<RawProfile> {
    let name = if name.is_empty() { &spec.model.profile } else { name };
    match config.models.get(name).filter(|profile| !profile.is_null()) {
        Some(profile) => modelbackend::parse_profile(profile),
        None => Err(Error::control(format!("model {name} is not served by this node"))),
    }
}

/// The harness command after its binary. `run_command` writes `affordance.run.json` with
/// every `$` doubled, because `affordance run` interpolates `${VAR}`.
pub fn launch_command(config: &NodeConfig, root: &Path, applied: &Affordance) -> Result<Vec<String>> {
    let binary = config.harness_binary.clone().filter(|text| !text.is_empty()).ok_or_else(|| Error::invalid("harnessBinary is required"))?;
    if crate::runtime_inputs::supports_feature(config, "run_command")? {
        doc::write_run_config(&root.join("affordance.run.json"), applied)?;
        return Ok(vec![binary, "run".into(), system::joined(root, "affordance.run.json"), "--keep-running".into()]);
    }
    Ok(vec![binary, system::joined(root, "affordance.json")])
}

/// The runtime binding name of an agent on `profile`. The fleet profile is the default
/// binding (no name) and its adapters are `adapter-<alias>`.
pub fn binding_name(spec: &Fleet, profile: &str, adapter: Option<&str>) -> Option<String> {
    let adapter = adapter.filter(|alias| !alias.is_empty());
    if profile == spec.model.profile {
        return adapter.map(|alias| format!("adapter-{alias}"));
    }
    let mut name = format!("profile:{profile}");
    if let Some(alias) = adapter { name.push_str(&format!(":adapter-{alias}")); }
    Some(name)
}

/// Every model profile a fleet uses, resolved and checked once. The fleet's own profile is first.
struct Profile {
    raw: RawProfile,
    model: ResolvedModel,
    settings: HarnessSettings,
    summary: SummaryProps,
    adapters: BTreeMap<String, String>,
    agents: usize,
}

struct Profiles(IndexMap<String, Profile>);

impl Profiles {
    fn profile(&self, name: &str) -> Result<&Profile> {
        self.0.get(name).ok_or_else(|| Error::invalid(format!("model profile {name} is not used by this fleet")))
    }

    fn new(spec: &Fleet, config: &NodeConfig, fold: &Value) -> Result<Self> {
        let mut groups = IndexMap::new();
        groups.insert(spec.model.profile.as_str(), Vec::new());
        for agent in &spec.agents {
            groups.entry(spec::profile_name(spec, agent)).or_default().push(agent);
        }
        let mut profiles = IndexMap::new();
        for (name, agents) in groups {
            let raw = profile_of(spec, config, name)?;
            let settings = modelbackend::profile_settings(&raw, config)?;
            let mut model = modelbackend::resolve(&raw)?;
            modelbackend::present(&mut model, &settings, raw.context_tokens);
            let adapters = modelbackend::adapter_bindings(&raw, &agents)?;
            check_model_configuration(config, &model, !adapters.is_empty())?;
            let summary = modelbackend::summary_props(config, Some(&raw))?;
            check_fold(fold, raw.fold.as_ref())?;
            profiles.insert(name.to_owned(), Profile { raw, model, settings, summary, adapters, agents: agents.len() });
        }
        if profiles.len() > 1 {
            let mut managed = Vec::new();
            for profile in profiles.values() {
                let model = &profile.model;
                if !modelbackend::is_sglang(model) { continue; }
                let url = model.url.clone().unwrap_or_default().trim_end_matches('/').to_owned();
                if !managed.contains(&url) { managed.push(url); }
            }
            if managed.len() > 1 {
                return Err(Error::control(
                    "a hybrid fleet can use at most one managed SGLang endpoint; its other models must be hosted (openai-chat, anthropic, responses), vllm or mock",
                ));
            }
        }
        Ok(Self(profiles))
    }

    /// The model gate before admission assigns a share. A hybrid fleet sums each profile's cap.
    pub fn initial_inflight(&self, config: &NodeConfig, model_threads: i64, count: usize) -> Result<i64> {
        if self.0.len() == 1 {
            let cap = crate::host::admission_cap(config, &self.0[0].model)?;
            return Ok(model_threads.min(count.max(1) as i64).min(cap));
        }
        let mut total = 0i64;
        for profile in self.0.values() {
            if profile.agents == 0 { continue; }
            let cap = crate::host::admission_cap(config, &profile.model)?;
            total += (profile.agents as i64).min(cap);
        }
        Ok(model_threads.min(total.max(1)))
    }

    fn bindings(&self, spec: &Fleet) -> Result<Obj> {
        let mut out = Obj::new();
        for (index, (name, profile)) in self.0.iter().enumerate() {
            let tokenizer = &profile.settings.tokenizer;
            if index != 0 {
                let key = binding_name(spec, name, None).ok_or_else(|| Error::invalid("a named profile needs a binding"))?;
                out.insert(key, binding_value(&profile.model, tokenizer, None)?);
            }
            for (alias, registered) in &profile.adapters {
                let key = binding_name(spec, name, Some(alias)).expect("an alias is present");
                out.insert(key, binding_value(&profile.model, tokenizer, Some(registered))?);
            }
        }
        Ok(out)
    }

    /// `runtime/models.json`: which profile each binding and agent uses. Names the model and
    /// the tokenizer file, never a secret path.
    pub fn record(&self, spec: &Fleet) -> Result<ModelsFile> {
        let mut bindings = Obj::new();
        bindings.insert("default".into(), spec.model.profile.clone().into());
        let mut profiles = Obj::new();
        for (name, profile) in &self.0 {
            if let Some(key) = binding_name(spec, name, None) {
                bindings.insert(key, name.clone().into());
            }
            for alias in profile.adapters.keys() {
                if let Some(key) = binding_name(spec, name, Some(alias)) {
                    bindings.insert(key, name.clone().into());
                }
            }
            let tokenizer = Path::new(&profile.settings.tokenizer).file_name().unwrap_or_default().to_string_lossy().into_owned();
            let mut entry = serde_json::json!({
                "name": modelbackend::display_name(&profile.raw)?, "backend": profile.raw.mode, "tokenizer": tokenizer,
                "max_new": profile.settings.max_new, "agents": profile.agents,
            });
            if let Some(prices) = &profile.raw.prices { entry["prices"] = prices.clone(); }
            profiles.insert(name.clone(), entry);
        }
        let agents = spec.agents.iter().map(|agent| (agent.id.clone(), spec::profile_name(spec, agent).into())).collect();
        Ok(ModelsFile { fleet_profile: spec.model.profile.clone(), profiles, bindings, agents })
    }
}

fn binding_value(model: &ResolvedModel, tokenizer: &str, lora: Option<&str>) -> Result<Value> {
    let mut binding = serde_json::to_value(model)?;
    let fields = binding.as_object_mut().ok_or_else(|| Error::invalid("resolved model must be an object"))?;
    fields.insert("tokenizer".into(), tokenizer.into());
    if let Some(lora) = lora {
        let options = fields.entry("provider_options").or_insert_with(|| Value::Object(Obj::new()));
        let options = options.as_object_mut().ok_or_else(|| Error::invalid("provider options must be an object"))?;
        options.insert("lora_path".into(), lora.into());
    }
    Ok(binding)
}

fn address_ip(addresses: &AddressMap, vm: &str) -> Result<std::net::Ipv4Addr> {
    addresses.get(vm).and_then(|address| address.ip)
        .ok_or_else(|| Error::invalid(format!("no address for VM {vm}")))
}

/// Where an agent's shell runs. `target` and `known_hosts` are null when it has no VM.
pub fn binding(work: &Path, ip: Option<std::net::Ipv4Addr>) -> Result<ShellBinding> {
    let (target, known_hosts) = match ip {
        Some(ip) => {
            let known = system::path_str(&system::normalized_path(&work.join("keys").join(format!("known_hosts.{ip}"))));
            (Some(format!("agent@{ip}")), Some(known))
        }
        None => (None, None),
    };
    Ok(ShellBinding { target, key: system::joined(work, "keys/id_ed25519"), known_hosts, vm_id: None, permission: None })
}

fn vm_by_id<'a>(vms: &'a [Vm], id: Option<&str>) -> Option<&'a Vm> {
    id.and_then(|id| vms.iter().find(|vm| vm.id == id))
}

/// Point every agent's shell at its spec VM while the harness is running.
/// `runtime/bindings.json` is the command executor's input, rendered here and at the start and
/// never read back by us; an executor of an earlier release reads it too (a fleet that kept
/// running across a release swap), so its bytes are pinned by a test.
fn rebind(work: &Path, spec: &Fleet, addresses: &AddressMap, permission: &Value, granted: Option<&kernel::permission::Permission>) -> Result<()> {
    let mut bindings = IndexMap::new();
    for agent in &spec.agents {
        let vm = vm_by_id(&spec.vms, agent.vm.as_deref());
        let mut shell = binding(work, vm.map(|vm| address_ip(addresses, &vm.id)).transpose()?)?;
        shell.vm_id = agent.vm.clone();
        shell.permission = Some(permission.clone());
        bindings.insert(agent.id.clone(), shell);
    }
    let effect = crate::host::authority_effect(work, "reconcile", granted)?;
    let result = (|| {
        system::atomic_json(&work.join("runtime/bindings.json"), &bindings)?;
        crate::host::execution_meter_update(work, &spec.agents, granted)
    })();
    crate::host::authority_exit(effect).and(result)
}

pub fn check_model_configuration(config: &NodeConfig, model: &ResolvedModel, has_adapters: bool) -> Result<()> {
    let native = matches!(model.kind.as_str(), "sglang" | "completions") && model.key_file.as_deref().is_some_and(|path| !path.is_empty());
    let hosted = modelbackend::HOSTED_KINDS.contains(&model.kind.as_str());
    let options = model.provider_options.as_ref().is_some_and(|options| !options.is_empty());
    if (has_adapters || options || native || hosted) && !crate::runtime_inputs::supports_provider_options(config)? {
        return Err(Error::control("current runtime build is missing provider options"));
    }
    if let Some(feature) = modelbackend::runtime_feature(&model.kind) {
        if !crate::runtime_inputs::supports_feature(config, feature)? {
            return Err(Error::control(format!(
                "current runtime build is missing the {} model binding (runtime feature {feature})",
                model.kind
            )));
        }
    }
    modelbackend::check_credential_source(model, &|path| crate::modelbackend::real_stat(path))
}

pub const CAPTURE_ENV: [&str; 3] = ["MULTIPLET_REQUEST_DIR", "AFFORDANCE_CAPTURE_DIR", "AFF_CAPTURE_DIR"];
pub const ADDRESS_GUARD: &str = "runtime/address-guard.json";
/// The run's control socket (Affordance contract 9: close, events, status, model limit).
pub const CONTROL_SOCKET: &str = kernel::affordance_control::SOCKET;
/// Affordance contract 9 marks a run it can restore with this file in its directory.
pub const RUN_RECORD: &str = "run.json";

fn any_child_has(directory: &Path, name: &str) -> Result<bool> {
    system::check_path(directory, "scandir")?;
    let Ok(entries) = std::fs::read_dir(directory) else { return Ok(false) };
    Ok(entries.flatten().any(|entry| entry.path().join(name).symlink_metadata().is_ok()))
}

/// Mark a fleet that has never run, so an internal address in what its tenant is shown is a leak.
/// It has run when its record names a launched harness (`pins`, written at every launch), or
/// its agents left journals or a run record. Written once; packed with the run, it is the
/// run's artifact, read by the node and the viewer for live and archived runs alike.
pub fn mark_address_guard(work: &Path) -> Result<()> {
    let marker = work.join(ADDRESS_GUARD);
    if marker.exists()
        || section(work)?.pins.is_some()
        || any_child_has(&work.join("agents"), "journal.jsonl")?
        || work.join("agents").join(RUN_RECORD).is_file()
    {
        return Ok(());
    }
    system::atomic_json(&marker, &doc::AddressGuard { at: crate::system::wall_time() })
}

/// What a fleet's journals were last replayed against: the binary, the views tree, and the
/// model bindings with each agent's token budgets.
pub fn runtime_identity(config: &NodeConfig, applied: &Affordance) -> Result<String> {
    let mut hash = Sha256::new();
    if let Some(binary) = config.harness_binary.as_deref().filter(|text| !text.is_empty()) {
        hash.update(system::read_file_hash(Path::new(binary))?);
    }
    if let Some(app_view) = config.app_view.as_deref().filter(|text| !text.is_empty()) {
        let app = match runtime_inputs::views_root(Path::new(app_view)) {
            Ok(root) => root,
            Err(error) if error.kind == Kind::Invalid => Path::new(app_view).parent().unwrap_or(Path::new(".")).to_owned(),
            Err(error) => return Err(error),
        };
        let app = system::normalized_path(&app);
        for path in system::files_under(&app)? {
            let relative = path.strip_prefix(&app).unwrap_or(&path);
            hash.update(relative.as_os_str().as_bytes());
            hash.update([0]);
            hash.update(system::read_bytes(&path)?);
        }
    }
    let models = (!applied.models.is_empty()).then_some(&applied.models);
    let agents: Vec<_> = applied.agents.iter().map(|agent| (&agent.id, agent.max_new, agent.max_prompt)).collect();
    let record = serde_json::json!({
        "model": applied.model,
        "models": models,
        "tokenizer": applied.app.tokenizer,
        "agents": agents,
    });
    hash.update(doc::sorted_text(&record)?.as_bytes());
    Ok(hash.finalize().iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Refuse to continue a fleet whose journals were written on another runtime.
pub fn check_current(work: &Path, identity: &str, continuation: bool) -> Result<()> {
    if !continuation { return Ok(()); }
    let pinned = section(work)?.pins.map(|pins| pins.identity).unwrap_or_default();
    if pinned != identity {
        return Err(errors::not_resumable(
            "this fleet's agent journals were written by another version of Multiplet's agent runtime, which cannot replay them",
        ));
    }
    Ok(())
}

/// What an agent's data-parallel rank belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EndpointKey { pub url: String, pub ranks: i64 }

fn rank_endpoint(model: &ResolvedModel) -> EndpointKey {
    EndpointKey {
        url: model.url.clone().unwrap_or_default().trim_end_matches('/').to_owned(),
        ranks: model.ranks.unwrap_or(1).max(1),
    }
}

pub fn prior_ranks(work: &Path, key: &EndpointKey) -> Result<BTreeMap<String, i64>> {
    let Some(previous) = system::read_json::<Affordance>(&work.join("runtime/affordance.json"))? else { return Ok(BTreeMap::new()) };
    let mut prior = BTreeMap::new();
    let mut matches = BTreeMap::from([("default", rank_endpoint(&previous.model) == *key)]);
    for agent in &previous.agents {
        let Some(rank) = agent.rank else { continue };
        let name = agent.model.as_ref().and_then(Value::as_str).unwrap_or("default");
        let matched = match matches.entry(name) {
            std::collections::btree_map::Entry::Occupied(entry) => *entry.get(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                let binding = previous.models.get(name).map(ResolvedModel::deserialize).transpose()?;
                *entry.insert(binding.is_some_and(|model| rank_endpoint(&model) == *key))
            }
        };
        if matched { prior.insert(agent.id.clone(), rank); }
    }
    Ok(prior)
}

pub struct Placer { key: EndpointKey, prior: BTreeMap<String, i64>, seed: String }

pub fn placer(work: &Path, key: &EndpointKey) -> Result<Placer> {
    let seed = system::resolve(work)?.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    Ok(Placer { key: key.clone(), prior: prior_ranks(work, key)?, seed })
}

impl Placer {
    pub fn place(&self, ids: &[String], load: Option<&[i64]>, weights: Option<&BTreeMap<String, i64>>) -> Result<BTreeMap<String, i64>> {
        if self.key.ranks < 2 { return Ok(ids.iter().map(|id| (id.clone(), 0)).collect()); }
        crate::host::admission_place_ranks(ids, self.key.ranks, &self.prior, load, &self.seed, weights)
    }
}

struct EndpointAgents { key: EndpointKey, model: ResolvedModel, ids: Vec<String> }

fn place_agents(work: &Path, config: &NodeConfig, agents: &mut [DeployedAgent], endpoints: &[EndpointAgents]) -> Result<()> {
    let mut placed = BTreeMap::new();
    for endpoint in endpoints {
        let settings = model_cache::settings(config, Some(&endpoint.model))?.unwrap_or_default();
        let mut weights = BTreeMap::new();
        for id in &endpoint.ids {
            let agent = agents.iter().find(|agent| agent.id == *id).ok_or_else(|| Error::invalid(format!("no agent {id}")))?;
            weights.insert(id.clone(), model_cache::expected(agent.props.get("c_hi").and_then(Value::as_f64), agent.max_prompt, settings.context_fraction));
        }
        let plan = placer(work, &endpoint.key)?;
        let load = crate::host::admission_rank_load(config, &endpoint.model, Some(work))?;
        placed.extend(plan.place(&endpoint.ids, load.as_deref(), Some(&weights))?);
    }
    for agent in agents.iter_mut() {
        if let Some(rank) = placed.get(&agent.id) { agent.rank = Some(*rank); }
    }
    Ok(())
}

pub type CacheDemand = Vec<(EndpointKey, ResolvedModel, Vec<(String, i64)>)>;

/// Expected KV tokens of the fleet's agents on managed SGLang endpoints, before configure writes.
pub fn cache_demand(spec: &Fleet, config: &NodeConfig) -> Result<CacheDemand> {
    let fold = multiplet_spec::session::fold_of(&spec::session_input(spec));
    let mut resolved: BTreeMap<String, Option<(ResolvedModel, model_cache::Settings, HarnessSettings)>> = BTreeMap::new();
    let mut out = CacheDemand::new();
    for agent in &spec.agents {
        let name = spec::profile_name(spec, agent);
        if !resolved.contains_key(name) {
            let raw = config.models.get(name);
            let attempt = (|| -> Result<Option<(ResolvedModel, model_cache::Settings, HarnessSettings)>> {
                let Some(raw) = raw.filter(|raw| raw.is_object()) else { return Ok(None) };
                let profile = modelbackend::parse_profile(raw)?;
                let model = modelbackend::resolve(&profile)?;
                let Some(settings) = model_cache::settings(config, Some(&model))? else { return Ok(None) };
                Ok(Some((model, settings, modelbackend::profile_settings(&profile, config)?)))
            })();
            let entry = match attempt {
                Ok(entry) => entry,
                Err(error) if matches!(error.kind, Kind::Control | Kind::Refused | Kind::Stale | Kind::Busy |
                    Kind::Conflict | Kind::Unsupported | Kind::NotResumable | Kind::NotAuthority | Kind::Capacity |
                    Kind::Unavailable | Kind::Pending | Kind::Preempted | Kind::ProviderFailure) => None,
                Err(error) => return Err(error),
            };
            resolved.insert(name.to_owned(), entry);
        }
        let Some((model, settings, harness)) = resolved.get(name).and_then(Option::as_ref) else { continue };
        let app = spec::app_name(agent);
        let c_hi = if app == DEFAULT_APP && fold.contains_key("c_hi") { fold.get("c_hi") } else { harness.props.get("c_hi") };
        let key = rank_endpoint(model);
        let need = model_cache::expected(c_hi.and_then(Value::as_f64), harness.max_prompt, settings.context_fraction);
        if let Some(slot) = out.iter().position(|(found, _, _)| *found == key) {
            out[slot].2.push((agent.id.clone(), need));
        } else {
            out.push((key, model.clone(), vec![(agent.id.clone(), need)]));
        }
    }
    Ok(out)
}

/// Reserve the fleet's model-cache charge. A fleet that cannot fit returns a capacity error.
pub fn cache_admit(uid: &str, work: &Path, spec: &Fleet, config: &NodeConfig) -> Result<Vec<PathBuf>> {
    if config.host_root.as_deref().is_none_or(str::is_empty) || spec.agents.is_empty() { return Ok(Vec::new()); }
    let mut roots = Vec::new();
    for (key, model, agents) in cache_demand(spec, config)? {
        // A server that answers its status endpoints but does not generate refuses the start
        // here, naming it; a busy one is only noted (model_cache::serving).
        match model_cache::serving(&model)? {
            model_cache::Serving::Answered => {}
            model_cache::Serving::Busy { rank, running } => eprintln!("{}", &serde_json::json!({"at": crate::system::wall_time(), "reason": "model-server-busy", "url": model.url, "rank": rank, "running": running, "fleet": uid}).to_string()),
            model_cache::Serving::Unknown(error) => eprintln!("{}", &serde_json::json!({"at": crate::system::wall_time(), "reason": "model-server-unprobed", "url": model.url, "error": error, "fleet": uid}).to_string()),
        }
        let root = crate::host::admission_endpoint_root(config, &model)?.ok_or_else(|| Error::invalid("managed endpoint has no root"))?;
        let plan = placer(work, &key)?;
        let place = |ids: &[String], load: &[i64], weights: Option<&BTreeMap<String, i64>>| {
            plan.place(ids, Some(load), weights)
        };
        let members_of = |members: &Value, now: f64| resources::admission::live_members(members, now).map_err(crate::host::resource_error);
        let platform = serde_json::to_value(config)?;
        let binding = serde_json::to_value(&model)?;
        let cached = std::cell::OnceCell::new();
        let estimate = |member: &Value| {
            let lookup = cached.get_or_init(|| resources::admission::member_estimate(&platform, &binding));
            let lookup = lookup.as_ref().map_err(|e| crate::host::resource_error(e.clone()))?;
            Ok(serde_json::from_value(lookup(member).map_err(crate::host::resource_error)?)?)
        };
        if model_cache::admit(uid, work, config, &root, &model, &agents, &place, &members_of, None, None, Some(&estimate))?.is_some() {
            roots.push(root);
        }
    }
    Ok(roots)
}

pub fn cache_release(uid: &str, roots: &[PathBuf]) -> Result<()> {
    for root in roots { model_cache::release(root, uid)?; }
    Ok(())
}

fn library_of(app_view: &str) -> Result<Option<String>> {
    match runtime_inputs::views_root(Path::new(app_view)) {
        Ok(root) => Ok(Some(system::path_str(&root))),
        Err(error) if error.kind == Kind::Invalid => Ok(None),
        Err(error) => Err(error),
    }
}

pub fn runtime_config_bytes() -> i64 {
    multiplet_config::get().limits.max_runtime_config_bytes as i64
}

struct ConfigBudget { bytes: i64, agents: usize, limit: i64 }

impl ConfigBudget {
    fn add(&mut self, entry: &DeployedAgent) -> Result<()> {
        self.bytes += doc::compact_chars(entry)?;
        if self.bytes > self.limit {
            return Err(Error::control(format!(
                "this fleet's agent runtime configuration would be more than {} bytes (limit max_runtime_config_bytes): each of its \
                 {} agents gets its own copy of the fleet's command, its prompt and its app's config; shorten them, or put long \
                 material in a file in a volume's seed and point the command at it",
                grouped(self.limit), grouped(self.agents as i64)
            )));
        }
        Ok(())
    }
}

struct Widths { workers: i64, model_threads: i64, exec_threads: i64 }

fn pool_size(value: Option<&Value>, default: i64) -> Result<i64> {
    let Some(value) = value else { return Ok(default) };
    match value.as_i64() {
        Some(number) if number >= 1 => Ok(number),
        _ => Err(Error::control("harnessRuntime pool sizes must be positive integers")),
    }
}

#[derive(serde::Serialize)]
struct Environment<'a> {
    agent: &'a str,
    home_vm: Option<&'a str>,
    guest_vcpus: Option<&'a serde_json::Number>,
    cpu_quota: Option<&'a serde_json::Number>,
    #[serde(rename = "memoryMiB")]
    memory: Option<&'a serde_json::Number>,
    agents_on_home: &'a [&'a str],
    #[serde(skip_serializing_if = "Option::is_none")]
    fleet_agents: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fleet_vms: Option<usize>,
    #[serde(rename = "memoryLimitMiB", skip_serializing_if = "Option::is_none")]
    limit: Option<&'a serde_json::Number>,
    #[serde(skip_serializing_if = "Option::is_none")]
    memory_note: Option<String>,
}

/// Write the harness deployment. A configuration over the byte budget is refused before anything is written.
pub fn configure(host: &Host, work: &Path, spec: &Fleet, addresses: &AddressMap, config: &NodeConfig, cpus: Option<&[i64]>) -> Result<Affordance> {
    let input = spec::session_input(spec);
    let fold = Value::Object(multiplet_spec::session::fold_of(&input));
    let profiles = Profiles::new(spec, config, &fold)?;
    let network = multiplet_spec::fleet::network_of(&input);
    let messaging = flag(&network, "messaging");
    let channel_block = multiplet_spec::session::channels_of(&input);
    let default_channels = multiplet_spec::channels::defaults();
    let custom_channels = messaging && default_channels.as_object() != Some(&channel_block);
    let agent_ids: Vec<String> = spec.agents.iter().map(|agent| agent.id.clone()).collect();
    let starting = multiplet_spec::channels::memberships(&agent_ids, &channel_block).map_err(errors::spec_error)?;
    let configs = multiplet_spec::fleet::app_configs_of(&input);
    let inline = multiplet_spec::fleet::inline_apps_of(&input);
    let tools = multiplet_spec::fleet::tools_of(&input);
    let offered = apps::for_fleet(Some(work), &inline, config)?;
    let n_agents = spec.agents.len();
    let mut home_agents: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for agent in &spec.agents {
        if let Some(vm) = agent.vm.as_deref() { home_agents.entry(vm).or_default().push(&agent.id); }
    }
    let (fleet_intro, vm_intro) = if n_agents == 0 { Default::default() }
        else { spec::session_intro(n_agents, messaging, &spec.volumes)? };
    let mut budget = ConfigBudget { bytes: 0, agents: n_agents, limit: runtime_config_bytes() };
    let mut bindings = IndexMap::new();
    let mut agents = Vec::new();
    let mut endpoints: Vec<EndpointAgents> = Vec::new();
    let waits = multiplet_config::get().harness.clone();
    for (index, agent) in spec.agents.iter().enumerate() {
        let vm = vm_by_id(&spec.vms, agent.vm.as_deref());
        let has_vm = vm.is_some();
        let name = spec::profile_name(spec, agent);
        let profile = profiles.profile(name)?;
        let settings = &profile.settings;
        let own = &profile.model;
        let ranks = own.ranks.unwrap_or(1).max(1);
        let key = rank_endpoint(own);
        if let Some(slot) = endpoints.iter().position(|endpoint| endpoint.key == key) {
            endpoints[slot].ids.push(agent.id.clone());
        } else {
            endpoints.push(EndpointAgents { key, model: own.clone(), ids: vec![agent.id.clone()] });
        }
        let app_name = spec::app_name(agent);
        let Some(app) = offered.get(app_name) else {
            return Err(Error::control(format!("agent {}: app {app_name} is not offered by this node", agent.id)));
        };
        let is_session = app_name == DEFAULT_APP;
        let is_inline = inline.contains_key(app_name);
        let publishes = is_session && !is_inline && flag(&tools, "publish");
        bindings.insert(agent.id.clone(), binding(work, vm.map(|vm| address_ip(addresses, &vm.id)).transpose()?)?);
        let limit = vm.and_then(|v| v.memory_limit_mib.as_ref());
        let memory = vm.map(|v| &v.memory_mib);
        let env = Environment {
            agent: &agent.id, home_vm: agent.vm.as_deref(),
            guest_vcpus: vm.map(|v| &v.vcpu), cpu_quota: vm.and_then(|v| v.cpu_quota.as_ref()),
            memory, limit,
            agents_on_home: vm.and_then(|vm| home_agents.get(vm.id.as_str())).map(Vec::as_slice).unwrap_or_default(),
            fleet_agents: messaging.then_some(n_agents), fleet_vms: messaging.then_some(spec.vms.len()),
            memory_note: limit.map(|limit| format!(
                "memoryMiB ({}) is guaranteed. The VM has {} MiB; RAM above the guarantee can be taken back when the host needs \
                 it (processes over it may be stopped, or the VM restarted from its disk). You will get a message if that happens.",
                memory.map(ToString::to_string).unwrap_or_default(), limit
            )),
        };
        let max_prompt = settings.max_prompt.filter(|limit| *limit != 0);
        let mut props = Obj::new();
        props.insert("id".into(), Value::from(agent.id.clone()));
        props.insert("n_agents".into(), Value::from(n_agents as i64));
        props.insert("home_vm".into(), agent.vm.clone().into());
        if let Some(limit) = max_prompt { props.insert("limit".into(), Value::from(limit)); }
        props.insert("task".into(), Value::from(spec::task_prompt(&spec.command, &env, agent.prompt.as_deref())?));
        props.insert("summary".into(), serde_json::to_value(&profile.summary)?);
        props.insert("capped_wait_s".into(), Value::from(waits.capped_wait_s as i64));
        props.insert("event_wait_s".into(), waits.event_wait_s.map(|seconds| Value::from(seconds as i64)).unwrap_or(Value::Null));
        if !messaging { props.insert("messaging".into(), Value::from(false)); }
        if agent.start == Some(crate::doc::AgentStart::Idle) { props.insert("start_idle".into(), true.into()); }
        props.insert("fleet_intro".into(), fleet_intro.as_str().into());
        props.insert("vm_intro".into(), vm_intro.as_str().into());
        if custom_channels {
            let joined = starting.iter().find(|(id, _)| id == &agent.id).map(|(_, names)| names.clone()).unwrap_or_default();
            let mut block = Obj::new();
            block.insert("enabled".into(), channel_block.get("enabled").cloned().unwrap_or(Value::Null));
            block.insert("join".into(), Value::Array(joined.into_iter().map(Value::from).collect()));
            if channel_block.get("allow") != default_channels.get("allow") {
                block.insert("allow".into(), channel_block.get("allow").cloned().unwrap_or(Value::Null));
            }
            props.insert("channels".into(), Value::Object(block));
        }
        for (key, value) in &settings.props { props.insert(key.clone(), value.clone()); }
        if publishes { props.insert("outbox".into(), Value::from(true)); }
        if is_session && modelbackend::is_sglang(own) {
            if own.template.as_deref() == Some("deepseek_v41") { props.insert("images".into(), true.into()); }
        }
        for (key, value) in &app.props { props.insert(key.clone(), value.clone()); }
        if is_session { for (key, value) in fold.as_object().into_iter().flatten() { props.insert(key.clone(), value.clone()); } }
        if !is_session {
            if let Some(app_config) = configs.get(app_name) { props.insert("config".into(), app_config.clone()); }
        }
        props.insert("id".into(), Value::from(agent.id.clone()));
        props.insert("n_agents".into(), Value::from(n_agents as i64));
        props.insert("home_vm".into(), agent.vm.clone().into());
        let mut machines = Vec::new();
        if has_vm { machines.push("exec".into()); }
        if publishes { machines.push("outbox".into()); }
        let mut capabilities = Vec::new();
        if messaging { capabilities.push("send".into()); }
        capabilities.push("store.*".into());
        let entry = DeployedAgent {
            id: agent.id.clone(),
            model: binding_name(spec, name, agent.adapter.as_deref()).map(Value::from),
            index: Some(index as i64),
            rank: Some((index as i64) % ranks),
            seed: Some(index as i64 + 1),
            max_new: Some(settings.max_new),
            max_prompt,
            props,
            machines,
            app: (!is_session || is_inline).then(|| app.view.clone()),
            entry: (!is_session || is_inline).then(|| app.entry.clone()),
            capabilities,
            dedicated_worker: None,
        };
        budget.add(&entry)?;
        agents.push(entry);
    }
    place_agents(work, config, &mut agents, &endpoints)?;
    for agent in &agents {
        let Some(limit) = agent.max_prompt.filter(|limit| *limit > 0) else { continue };
        let c_hi = agent.props.get("c_hi").and_then(Value::as_f64).unwrap_or(0.0);
        if c_hi > limit as f64 {
            let printed = if c_hi.fract() == 0.0 { format!("{}", c_hi as i64) } else { c_hi.to_string() };
            return Err(Error::control(format!(
                "agent {}: fold c_hi ({printed}) must not exceed the model's contextTokens - maxNewTokens ({limit})",
                agent.id
            )));
        }
    }
    let app_view = config.app_view.clone().filter(|text| !text.is_empty()).ok_or_else(|| Error::invalid("appView is required"))?;
    let hub_view = runtime_inputs::with_name(Path::new(&app_view), "channels.tsx")?;
    if messaging && flag(&channel_block, "enabled") && !agents.is_empty() && hub_view.is_file() {
        let hub = channel_hub(&agents.iter().map(|agent| agent.id.clone()).collect::<Vec<_>>());
        let session_ids: Vec<&str> = spec.agents.iter().filter(|agent| spec::app_name(agent) == DEFAULT_APP).map(|agent| agent.id.as_str()).collect();
        for agent in agents.iter_mut() {
            if session_ids.contains(&agent.id.as_str()) { agent.props.insert("channel_hub".into(), Value::from(hub.clone())); }
        }
        let mut props = Obj::new();
        if !flag(&channel_block, "fullFleetChannel") { props.insert("fullFleetChannel".into(), Value::from(false)); }
        let session_memberships: Vec<_> = starting.into_iter().filter(|(id, _)| session_ids.contains(&id.as_str())).collect();
        props.insert("members".into(), Value::Object(multiplet_spec::channels::by_channel(&session_memberships)));
        if channel_block.get("allow") != default_channels.get("allow") {
            props.insert("allow".into(), channel_block.get("allow").cloned().unwrap_or(Value::Null));
        }
        let entry = DeployedAgent {
            id: hub,
            model: Some(Value::Null),
            index: None, rank: None, seed: None, max_new: None, max_prompt: None,
            props,
            machines: Vec::new(),
            app: Some(system::path_str(&hub_view)),
            entry: Some("Hub".into()),
            capabilities: vec!["send".into()],
            dedicated_worker: crate::runtime_inputs::supports_feature(config, "dedicated_worker")?.then_some(true),
        };
        budget.add(&entry)?;
        agents.push(entry);
    }
    let runtime = work.join("runtime");
    system::mkdir_parents(&runtime)?;
    system::atomic_json(&runtime.join("bindings.json"), &bindings)?;
    let count = agents.len();
    let widths = Widths {
        workers: pool_size(config.harness_runtime.get("workers"), default_workers(count, config, cpus.map(<[i64]>::len))? as i64)?,
        model_threads: pool_size(config.harness_runtime.get("modelThreads"), count.max(1) as i64)?,
        exec_threads: pool_size(config.harness_runtime.get("execThreads"), count.max(1) as i64)?,
    };
    let mut machines = Obj::new();
    let mut exec_argv = host.vm_exec_command();
    exec_argv.push(system::joined(&runtime, "bindings.json"));
    let mut outbox_argv = host.outbox_command();
    outbox_argv.push(system::joined(work, "outbox"));
    let mut volumes: Vec<_> = spec.volumes.iter().filter(|(_, v)| !v.read_only).collect();
    volumes.sort_by_key(|(name, _)| *name);
    for (name, volume) in volumes {
        if volume.mount.is_empty() {
            return Err(Error::invalid(format!("volume {name} has no mount")));
        }
        outbox_argv.push(volume.mount.clone());
    }
    machines.insert("exec".into(), serde_json::json!({"kind": "command", "argv": exec_argv}));
    machines.insert("outbox".into(), serde_json::json!({"kind": "command", "argv": outbox_argv}));
    let named = profiles.bindings(spec)?;
    let usable = match cpus.filter(|cpus| !cpus.is_empty()) {
        Some(cpus) => cpus.len() as i64,
        None => effective_host_cpus(config) as i64,
    };
    let applied = Affordance {
        library: library_of(&app_view)?,
        app: AppRef { view: app_view, entry: "Main".into(), tokenizer: profiles.0[0].settings.tokenizer.clone() },
        model: profiles.0[0].model.clone(),
        models: named,
        machines,
        agents,
        dir: system::joined(work, "agents"),
        workers: widths.workers,
        model_threads: widths.model_threads,
        exec_threads: widths.exec_threads,
        model_inflight: profiles.initial_inflight(config, widths.model_threads, count)?,
        max_wall_s: 30 * 86400,
        call_timeout_s: 5400,
        replay: "strict".into(),
        restore_concurrency: usable.min(64).max(1),
    };
    system::atomic_json(&runtime.join("models.json"), &profiles.record(spec)?)?;
    // The start's deployment: written once per start, here and, before the launch only, again
    // with the in-flight limit admission assigned; nothing rewrites it while the harness runs
    // (admission changes that limit in agents/model_inflight and over the control socket).
    // The runtime reads it (or affordance.run.json, rendered from the same value at the
    // launch), and so may we: prior ranks, prompt limits, rank token load, the release trees a
    // running harness uses and the viewer's guard read what this start configured, which no
    // other file states.
    system::atomic_json(&runtime.join("affordance.json"), &applied)?;
    Ok(applied)
}

pub const HARNESS_CPU_WEIGHT: i64 = 10000;
pub const HOST_SYSCTLS: [(&str, &str); 1] = [("net/ipv4/tcp_slow_start_after_idle", "0")];

pub fn tune_host_network(proc: &Path) -> Result<Vec<String>> {
    let mut changed = Vec::new();
    for (key, value) in HOST_SYSCTLS {
        let path = proc.join(key);
        let outcome = (|| -> Result<bool> {
            if system::read_text(&path)?.trim() != value {
                crate::system::write(&path, value)?;
                return Ok(true);
            }
            Ok(false)
        })();
        match outcome {
            Ok(true) => changed.push(key.to_owned()),
            Ok(false) => {}
            Err(error) if error.kind == Kind::Io => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(changed)
}

fn ceil_mib(bytes: i64) -> i64 {
    let unit = 1024 * 1024;
    if bytes <= 0 { 0 } else { (bytes + unit - 1) / unit }
}

pub fn record_memory(work: &Path, group: &Path) -> Result<Option<i64>> {
    let text = match system::read_text(&group.join("memory.stat")) {
        Ok(text) => text,
        Err(error) if matches!(error.kind, Kind::Io | Kind::Invalid) => return Ok(None),
        Err(error) => return Err(error),
    };
    let Some(bytes) = text.lines().find_map(|line| {
        let rest = line.strip_prefix("anon ")?;
        rest.split_whitespace().next()?.parse::<i64>().ok()
    }) else { return Ok(None) };
    if bytes == 0 { return Ok(None); }
    let mib = ceil_mib(bytes);
    let memory = harness_record::Memory { anon_mib: mib, at: Some(crate::system::wall_time()) };
    record(work, |held| held.memory = Some(memory))?;
    Ok(Some(mib))
}

pub fn measured_mib(work: &Path) -> Result<i64> {
    Ok(section(work)?.memory.map_or(0, |memory| memory.anon_mib.max(0)))
}

pub fn limit_group(group: &Path, reserved_mib: i64, cpu_reserved: Option<f64>) -> Result<()> {
    let verified = cpu_reserved.is_some();
    let write = |name: &str, value: String| -> Result<()> {
        let path = group.join(name);
        if verified { resources::enforce::write_verified(&path, &value).map_err(crate::host::resource_error) } else { crate::system::write(&path, &value) }
    };
    let bytes = |mib: i64| (mib as i128 * 1024 * 1024).to_string();
    write("memory.min", bytes(reserved_mib))?;
    let cap = resources::enforce::harness_max_mib(group, reserved_mib).map_err(crate::host::resource_error)?;
    resources::enforce::lower_cap(group, cap).map_err(crate::host::resource_error)?;
    write("memory.max", bytes(cap))?;
    write("memory.swap.max", "0".into())?;
    write("memory.oom.group", "1".into())?;
    match cpu_reserved {
        None => crate::system::write(&group.join("cpu.weight"), &HARNESS_CPU_WEIGHT.to_string()),
        Some(cpu) => write("cpu.weight", resources::model::cpu_weight(&Value::from(cpu)).map_err(crate::host::resource_error)?.to_string()),
    }
}

pub fn configuration_preflight(spec: &Fleet, config: &NodeConfig, work: Option<&Path>) -> Result<()> {
    let input = spec::session_input(spec);
    Profiles::new(spec, config, &Value::Object(multiplet_spec::session::fold_of(&input)))?;
    let inline = multiplet_spec::fleet::inline_apps_of(&input);
    let offered = apps::for_fleet(work, &inline, config)?;
    apps::check_offered(spec, &offered, &multiplet_spec::fleet::app_configs_of(&input))?;
    for agent in &spec.agents {
        let name = spec::app_name(agent);
        let Some(app) = offered.get(name) else {
            return Err(Error::control(format!("agent {}: app {name} is not offered by this node", agent.id)));
        };
        if !Path::new(&app.view).is_file() {
            return Err(Error::control(format!("candidate app {name} view is missing")));
        }
    }
    Ok(())
}

pub const SLOW_START_S: f64 = 30.0;

/// Parse a Linux cgroup v2 `cpu.max` file (`"<quota_us> <period_us>"` or `"max <period_us>"`)
/// and return the ceiling number of whole CPUs permitted by the quota, if bounded.
pub fn cgroup_cpu_quota_ceil(path: &Path) -> Option<usize> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut parts = text.split_whitespace();
    let quota = parts.next()?.parse::<u64>().ok()?;
    let period = parts.next()?.parse::<u64>().ok()?;
    if quota == 0 || period == 0 {
        return None;
    }
    Some(((quota + period - 1) / period).max(1) as usize)
}

fn effective_host_cpus(config: &NodeConfig) -> usize {
    let affinity = crate::system::sched_getaffinity()
        .ok()
        .map(|set| {
            set.into_iter()
                .filter(|cpu| !config.inference_cpus.contains(cpu))
                .collect::<std::collections::BTreeSet<_>>()
                .len()
        })
        .unwrap_or(0);
    let quota = cgroup_cpu_quota_ceil(Path::new("/sys/fs/cgroup/cpu.max"));
    match (affinity, quota) {
        (0, Some(q)) => q.max(1),
        (0, None) => crate::system::cpu_count().unwrap_or(1).max(1) as usize,
        (a, Some(q)) => a.min(q).max(1),
        (a, None) => a.max(1),
    }
}

pub fn default_workers(count: usize, config: &NodeConfig, cpus: Option<usize>) -> Result<usize> {
    let usable = match cpus {
        Some(count) => count.max(1),
        None => {
            let affinity = crate::system::sched_getaffinity()?
                .into_iter()
                .filter(|cpu| !config.inference_cpus.contains(cpu))
                .collect::<std::collections::BTreeSet<_>>()
                .len();
            let quota = cgroup_cpu_quota_ceil(Path::new("/sys/fs/cgroup/cpu.max"));
            match (affinity, quota) {
                (0, Some(q)) => q.max(1),
                (0, None) => 1,
                (a, Some(q)) => a.min(q).max(1),
                (a, None) => a.max(1),
            }
        }
    };
    Ok(count.min(multiplet_config::get().harness.max_default_workers as usize).min(usable).max(1))
}

pub fn start_cpus(config: &NodeConfig, contract: Option<i64>) -> Result<Option<Vec<i64>>> {
    if !crate::host::profile(config)?.enabled { return Ok(None); }
    if contract != Some(1) { return Ok(None); }
    Ok(Some(resources::enforce::burst_cpus(&crate::host::profile(config)?).into_iter().map(i64::from).collect::<Vec<i64>>()))
}

pub fn cpu_burst<T>(host: &Host, uid: &str, work: &Path, config: &NodeConfig, contract: Option<i64>, body: impl FnOnce() -> Result<T>) -> Result<T> {
    if !host.managed_cgroups || start_cpus(config, contract)?.is_none() { return body(); }
    let lock = Path::new(config.host_root.as_deref().unwrap_or("")).join("resource-apply.lock");
    let outcome = (|| -> Result<T> {
        system::with_lock(&lock, || {
            let burst = harness_record::Burst { process: ProcessId::of(std::process::id() as i64), at: crate::system::wall_time() };
            record(work, |held| held.burst = Some(burst))?;
            resources::enforce::burst_harness(&host.harness_cg.clone(), uid, &crate::host::profile(config)?).map_err(crate::host::resource_error)
        })?;
        body()
    })();
    let settled = system::with_lock(&lock, || {
        resources::enforce::settle_harness(&host.harness_cg.clone(), uid, &crate::host::profile(config)?).map_err(crate::host::resource_error)?;
        record(work, |held| held.burst = None)
    });
    settled?;
    outcome
}

pub fn settle_burst(host: &Host, uid: &str, work: &Path, config: &NodeConfig) -> Result<bool> {
    if !host.managed_cgroups { return Ok(false); }
    let enabled = crate::host::profile(config)?.enabled;
    let root = host.harness_cg.clone();
    let Some(group) = resources::observe::try_harness(&root, uid).map_err(crate::host::resource_error)?.1.filter(|_| enabled) else { return Ok(false) };
    if resources::enforce::bursting(work.to_str()) { return Ok(false); }
    let steady = crate::host::profile(config)?.harness_cpus.into_iter().map(i64::from).collect::<Vec<i64>>();
    let wide = |path: PathBuf| -> Result<Vec<i64>> {
        Ok(system::cpus(&system::read_text(&path)?)?.into_iter().filter(|cpu| !steady.contains(cpu)).collect())
    };
    let (requested_wide, root_wide) = match (|| -> Result<_> { Ok((wide(group.join("cpuset.cpus"))?, wide(root.join("cpuset.cpus"))?)) })() {
        Ok(found) => found,
        Err(error) if error.kind == Kind::Io => return Ok(false),
        Err(error) => return Err(error),
    };
    if requested_wide.is_empty() {
        let mut orphan = !root_wide.is_empty();
        if orphan {
            let entries = std::fs::read_dir(&root).map_err(|error| Error::os(&error, Some(&root)))?;
            for entry in entries.flatten() {
                if entry.path().is_dir() && !wide(entry.path().join("cpuset.cpus"))?.is_empty() { orphan = false; break; }
            }
        }
        if !orphan { return Ok(false); }
    }
    let host_root = config.host_root.as_deref().unwrap_or("");
    system::with_lock(&Path::new(host_root).join("resource-apply.lock"), || {
        if resources::enforce::bursting(work.to_str()) { return Ok(false); }
        resources::enforce::settle_harness(&root, uid, &crate::host::profile(config)?).map_err(crate::host::resource_error)?;
        record(work, |held| held.burst = None)?;
        Ok(true)
    })
}

pub const TERMINAL_STATES: [&str; 2] = ["stopped", "failed"];

/// A torn or malformed runtime observation contributes no agent samples.
pub fn read_observation(path: &Path) -> Result<Vec<ObservedAgent>> {
    let Some(Value::Object(mut record)) = system::read_unsynced(path)? else { return Ok(Vec::new()) };
    let Some(Value::Array(rows)) = record.remove("agents") else { return Ok(Vec::new()) };
    Ok(rows.into_iter().filter(Value::is_object).filter_map(|row| serde_json::from_value(row).ok()).collect())
}

pub fn terminal_agents(agents: &[ObservedAgent]) -> Vec<String> {
    let mut out = indexmap::IndexSet::new();
    for agent in agents {
        if agent.state.as_deref().is_some_and(|state| TERMINAL_STATES.contains(&state)) {
            if let Some(id) = &agent.id { out.insert(id.clone()); }
        }
    }
    out.into_iter().collect()
}

/// `--interleave=` for integer NUMA node ids, sorted numerically.
fn interleave_argument(nodes: &[i64]) -> String {
    let mut ids = nodes.to_vec();
    ids.sort_unstable();
    ids.dedup();
    format!("--interleave={}", ids.iter().map(i64::to_string).collect::<Vec<_>>().join(","))
}

pub fn start_exit_error(returncode: Option<i64>, log_tail: &str) -> Error {
    let how = match returncode {
        Some(code) if code < 0 => format!("was killed by signal {} (out of memory, or killed on the host)", -code),
        Some(code) => format!("exited with status {code}"),
        None => "exited without a status".into(),
    };
    Error::control(format!("the agent runtime {how} during its start: {log_tail}"))
}

pub const RUN_LOCK: &str = "agents/runtime.lock";
pub const RUN_DIRECTORY_IN_USE: &str = "the run directory is in use by another runtime";

fn inside_tree(found: &str, root: &Path) -> bool {
    let mut parent = system::pparent(found);
    let mut at = found.to_owned();
    while parent != at {
        if Path::new(&parent) == root { return true; }
        at = parent;
        parent = system::pparent(&at);
    }
    false
}

pub fn running_runtime(host: &Host, work: &Path, uid: &str) -> Result<Option<ProcessId>> {
    use std::os::unix::fs::MetadataExt;
    let lock = system::normalized_path(&work.join(RUN_LOCK));
    system::check_path(&lock, "stat")?;
    let Ok(metadata) = std::fs::metadata(&lock) else { return Ok(None) };
    let inode = metadata.ino();
    let locks = match system::read_text(Path::new("/proc/locks")) {
        Ok(text) => text,
        Err(error) if error.kind == Kind::Io => return Ok(None),
        Err(error) => return Err(error),
    };
    let harness_cg = system::normalized_path(&host.harness_cg.clone());
    for line in locks.split(['\n', '\r']) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 6 || fields.contains(&"->") { continue; }
        let Ok(pid) = fields[4].parse::<i64>() else { continue };
        let Some(held) = fields[5].rsplit_once(':').and_then(|(_, ino)| ino.parse::<u64>().ok()) else { continue };
        if held != inode { continue; }
        let text = match system::read_text(Path::new(&format!("/proc/{pid}/cgroup"))) {
            Ok(text) => text,
            Err(error) if matches!(error.kind, Kind::Io | Kind::Invalid) => continue,
            Err(error) => return Err(error),
        };
        let Some((_, group)) = text.split_once("::") else { continue };
        let found = system::pnorm(&format!("/sys/fs/cgroup{}", group.trim()));
        if system::pname(&found) == uid && inside_tree(&found, &harness_cg) {
            return Ok(ProcessId::of(pid));
        }
    }
    Ok(None)
}

pub fn restore_settled(agents: &[ObservedAgent], agent_ids: &[String], terminal_before: &[String]) -> Option<Vec<String>> {
    let by_id: BTreeMap<_, _> = agents.iter().filter_map(|agent| Some((agent.id.as_deref()?, agent))).collect();
    let mut failed = Vec::new();
    for id in agent_ids {
        if terminal_before.iter().any(|prior| prior == id) { continue; }
        let agent = by_id.get(id.as_str())?;
        let activity = agent.last_activity_ms.unwrap_or(0.0);
        let state = agent.state.as_deref();
        let terminal = state.is_some_and(|state| TERMINAL_STATES.contains(&state));
        if activity <= 0.0 && !terminal { return None; }
        if state == Some("failed") { failed.push(id.clone()); }
    }
    Some(failed)
}

pub fn restore_deadline(spec: &Fleet) -> f64 {
    crate::system::monotonic() + (30.0 + spec.agents.len() as f64 * 1.2).max(120.0)
}

pub struct Runtime {
    pub config: NodeConfig,
    pub applied: Affordance,
    pub pins: String,
    pub release: Option<PathBuf>,
}

#[allow(clippy::too_many_arguments)]
fn runtime_for(host: &Host, work: &Path, spec: &Fleet, addresses: &AddressMap, selected: &NodeConfig, host_config: &NodeConfig, contract: Option<i64>, permission: Option<&Value>, continuation: bool) -> Result<Runtime> {
    let mut config = selected.clone();
    let mut release = host.programs.release.clone();
    if let Some(own) = &release {
        let pins = section(work)?.pins.unwrap_or(Pins { identity: String::new(), release: None, at: 0.0 });
        let pinned = crate::host::release_pinned(own, &pins, continuation)?;
        config = crate::host::release_on(&config, &pinned)?;
        release = Some(pinned);
    }
    let root_path = host_config.host_root.as_deref().filter(|text| !text.is_empty()).map(Path::new);
    config = crate::runtime_inputs::installed_views(&config, root_path)?;
    configuration_preflight(spec, &config, Some(work))?;
    if permission.is_some() && !crate::runtime_inputs::supports_execution_authority(&config)? {
        return Err(errors::not_resumable("this node's command executor cannot enforce host execution permissions"));
    }
    let cpus = start_cpus(host_config, contract)?;
    let applied = configure(host, work, spec, addresses, &config, cpus.as_deref())?;
    let pins = runtime_identity(&config, &applied)?;
    check_current(work, &pins, continuation)?;
    Ok(Runtime { config, applied, pins, release })
}

fn children_with(directory: &Path, name: &str) -> Result<Vec<PathBuf>> {
    system::check_path(directory, "scandir")?;
    let Ok(entries) = std::fs::read_dir(directory) else { return Ok(Vec::new()) };
    let mut found: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).filter(|path| path.join(name).symlink_metadata().is_ok()).collect();
    found.sort_by(|left, right| left.components().cmp(right.components()));
    Ok(found)
}

pub fn from_files(work: &Path) -> Result<()> {
    let name = format!("journals-before-{}", crate::system::wall_time_ns());
    let aside = work.join("runtime").join(&name);
    let agents = work.join("agents");
    let mut moved: Vec<std::path::PathBuf> = children_with(&agents, "agent.json")?;
    for name in [RUN_RECORD, "instances"] {
        if agents.join(name).exists() { moved.push(agents.join(name)); }
    }
    for path in moved {
        system::mkdir_parents(&aside)?;
        system::rename_paths(&path, &aside.join(path.file_name().unwrap_or_default()))?;
    }
    eprintln!("{}", &format!(
        "harness: {}: its journals cannot be replayed on this node's runtime; its agents start again from its files (journals kept in runtime/{name})",
        system::stderr_name(work)
    ));
    Ok(())
}

fn log_tail(path: &Path) -> String {
    let bytes = system::read_bytes(path).unwrap_or_default();
    let text = String::from_utf8_lossy(&bytes);
    text.chars().rev().take(2000).collect::<String>().chars().rev().collect()
}

fn remember(pid: i64) -> ProcessId {
    ProcessId::of(pid).unwrap_or(ProcessId { pid, start_ticks: String::new(), boot_id: None })
}

#[allow(clippy::too_many_arguments)]
pub fn start(host: &Host, uid: &str, work: &Path, spec: &Fleet, addresses: &Value, config: &NodeConfig, resume: bool, selected_config: Option<&NodeConfig>, permission: Option<&Value>, abandon: Option<&dyn Fn() -> bool>, stage: Option<&dyn Fn(&str) -> Result<()>>) -> Result<ProcessId> {
    let activate = |config: &NodeConfig, applied: &Affordance, identity: &ProcessId| {
        resources::admission::activate(uid, work, &serde_json::to_value(config)?, &serde_json::to_value(applied)?,
            Some(&serde_json::to_value(identity)?), permission).map_err(crate::host::resource_error)
    };
    let root = work.join("runtime");
    let granted = permission.map(kernel::permission::Permission::of).transpose()?.flatten();
    crate::host::authority_check(work, "harness", granted.as_ref())?;
    let held = section(work)?;
    let mut identity = held.process;
    if !crate::system::alive(identity.as_ref()) {
        if let Some(running) = running_runtime(host, work, uid)? {
            record(work, |held| held.process = Some(running.clone()))?;
            identity = Some(running);
        }
    }
    let live = crate::system::alive(identity.as_ref());
    if let Some(permission) = permission.filter(|_| live) {
        let same = held.permission.as_ref().is_some_and(|prior| permission.get("epoch") == Some(&Value::from(prior.epoch)));
        if !same {
            let epoch = permission.get("epoch").map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_owned)).unwrap_or_default();
            pause(host, work, Some(&format!("revoke-{epoch}")))?;
            identity = None;
        }
    }
    let live = identity.as_ref().filter(|_| crate::system::alive(identity.as_ref()));
    if live.is_none() {
        match nodecore::image_validation::native_preflight(&host.programs.image_worker) {
            Ok(_) => {}
            Err(error) if error.kind == Kind::Other => return Err(Error::control(error.message)),
            Err(error) => return Err(error),
        }
    }
    let addresses = Option::<AddressMap>::deserialize(addresses)?.unwrap_or_default();
    if let Some(identity) = live {
        host.egress.apply(uid, &host.harness_group(uid)?, &addresses, config, spec)?;
        if let Some(permission) = permission { rebind(work, spec, &addresses, permission, granted.as_ref())?; }
        let applied: Affordance = system::read_json(&root.join("affordance.json"))?.ok_or_else(|| Error::invalid("running harness has no affordance"))?;
        activate(config, &applied, identity)?;
        return Ok(identity.clone());
    }
    let directory = work.join("agents");
    // Affordance contract 9 marks a run it can restore with run.json. A directory of an
    // earlier contract (agents' own subdirectories, no run.json) is moved aside first:
    // a contract-9 run started there would start fresh beside its files.
    let mut continuation = resume && directory.join(RUN_RECORD).is_file();
    if !continuation && !children_with(&directory, "agent.json")?.is_empty() {
        from_files(work)?;
    }
    let host_config = config;
    let placement = kernel::fleet_record::read::<resources::placement::Placement>(work)?.plan;
    let contract = placement.as_ref().and_then(|plan| plan.resource_contract);
    let selected = crate::runtime_inputs::resolve(selected_config.unwrap_or(config))?;
    let Runtime { config, mut applied, pins, release } = loop {
        match runtime_for(host, work, spec, &addresses, &selected, host_config, contract, permission, continuation) {
            Ok(runtime) => break runtime,
            Err(error) if errors::is_not_resumable(&error) => {
                if !continuation { return Err(error); }
                from_files(work)?;
                continuation = false;
            }
            Err(error) => return Err(error),
        }
    };
    if let Some(permission) = permission { rebind(work, spec, &addresses, permission, granted.as_ref())?; }
    system::mkdir_parents(&directory)?;
    control_directory(work)?;
    crate::outbox::ensure(&work.join("outbox"))?;
    let observed_path = directory.join("observed.json");
    let terminal_before = if continuation {
        match read_observation(&observed_path) {
            Ok(agents) => terminal_agents(&agents),
            Err(error) if matches!(error.kind, Kind::Io | Kind::Invalid) => Vec::new(),
            Err(error) => return Err(error),
        }
    } else { Vec::new() };
    if observed_path.exists() {
        system::rename_paths(&observed_path, &directory.join(format!("observed-before-{}.json", crate::system::wall_time_ns())))?;
    }
    let group = host.harness_group(uid)?;
    host.egress.apply(uid, &group, &addresses, host_config, spec)?;
    let mib = match &placement {
        Some(plan) if plan.harness_memory_mib >= 0.0 && plan.harness_memory_mib.is_finite() => plan.harness_memory_mib,
        Some(_) => return Err(Error::control("allocation is missing its current harness reservation")),
        None => resources::placement::harness_memory_mib(spec.agents.len() as i64, &serde_json::to_value(&config)?)
            .map_err(crate::host::resource_error)? as f64,
    };
    if mib.fract() != 0.0 { return Err(Error::invalid(format!("harness reservation is not whole MiB: {mib}"))); }
    if host.managed_cgroups {
        let slot = resources::observe::harness_slot(&host.harness_cg, &group);
        let reserved_cpu = placement.as_ref().filter(|_| contract == Some(1)).and_then(|plan| plan.harness_cpu);
        limit_group(&slot, mib as i64, reserved_cpu)?;
        tune_host_network(&host.proc_sys)?;
    }
    cpu_burst(host, uid, work, host_config, contract, || {
        let requests = system::normalized_path(&work.join("requests")).into_os_string();
        let mut env = crate::host::environment();
        for name in CAPTURE_ENV {
            if let Some(slot) = env.iter_mut().find(|(key, _)| key == name) { slot.1.clone_from(&requests); }
            else { env.push((name.into(), requests.clone())); }
        }
        let memory_nodes = placement.as_ref().and_then(|plan| plan.harness_memory_nodes.as_deref()).unwrap_or_default();
        let prepared = resources::admission::prepare(uid, work, &serde_json::to_value(&config)?,
            &serde_json::to_value(&applied)?, None, permission).map_err(crate::host::resource_error)?;
        if let Some(inflight) = prepared {
            let assigned = crate::host::whole(&inflight, "prepared inflight")?;
            applied.model_inflight = assigned;
            system::atomic_json(&root.join("affordance.json"), &applied)?;
        }
        mark_address_guard(work)?;
        // Releases before this one wrote a file per launch under runtime/incarnations (root, here);
        // nothing reads them. Removed at the fleet's next start, by root as they were made.
        // Delete these lines once no workspace has the directory.
        let launches = root.join("incarnations");
        match std::fs::remove_dir_all(&launches) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(errors::io(&error, &launches)),
            _ => {}
        }
        let log_path = root.join("harness.log");
        let log = std::fs::OpenOptions::new().append(true).create(true).open(&log_path).map_err(|error| Error::os(&error, Some(&log_path)))?;
        let launched = (|| -> Result<crate::host::Child> {
            let effect = crate::host::authority_effect(work, "harness", granted.as_ref())?;
            let result = (|| {
                system::unlink_missing_ok(&directory.join("control/pause.json"))?;
                system::unlink_missing_ok(&directory.join("checkpoint.json"))?;
                if let Some(permission) = permission {
                    let handoff = serde_json::json!({
                        "parent": ProcessId::of(std::process::id() as i64),
                        "permission": permission,
                        "action": "harness",
                        "vm": Value::Null,
                    });
                    env.push((LAUNCH_ENV.into(), handoff.to_string().into()));
                }
                let mut argv = host.launcher_command();
                if host.managed_cgroups {
                    argv.push(system::path_str(&system::normalized_path(&group)));
                    if !memory_nodes.is_empty() {
                        argv.push("numactl".into());
                        argv.push(interleave_argument(memory_nodes));
                    }
                } else {
                    argv.push("-".into());
                }
                argv.extend(launch_command(&config, &root, &applied)?);
                argv.push("--control".into());
                argv.push(system::joined(work, CONTROL_SOCKET));
                if continuation { argv.push("--restore".into()); }
                let os_argv: Vec<OsString> = argv.iter().map(|item| item.into()).collect();
                let process = crate::host::launch(&os_argv, &env, &log)?;
                let started = remember(process.pid());
                record(work, |held| {
                    held.process = Some(started.clone());
                    held.checkpoint = Some(harness_record::Checkpoint { process: Some(started), ..Default::default() });
                    held.permission = granted;
                })?;
                Ok(process)
            })();
            crate::host::authority_exit(effect).and(result)
        })();
        if launched.as_ref().err().is_some_and(|error| error.kind == Kind::Io) {
            crate::host::admission_unregister(work, None)?;
        }
        let mut process = system::close_file(log).and(launched)?;
        if host.managed_cgroups {
            crate::system::set_oom_score(process.pid(), OOM_SCORE_HARNESS);
        }
        let launched_at = crate::system::monotonic();
        if let Some(stage) = stage { stage("harness_launched")?; }
        let identity = remember(process.pid());
        let release_name = release.as_ref().and_then(|path| path.file_name().map(|name| name.to_string_lossy().into_owned()));
        let pinned = Pins { identity: pins.clone(), release: release_name, at: crate::system::wall_time() };
        record(work, |held| held.pins = Some(pinned))?;
        activate(&config, &applied, &identity)?;
        let deadline = restore_deadline(spec);
        let ids: Vec<String> = applied.agents.iter().map(|agent| agent.id.clone()).collect();
        while crate::system::monotonic() < deadline {
            if abandon.is_some_and(|is_set| is_set()) {
                return Err(Error::control("harness start abandoned: the start failed while the harness restored its agents"));
            }
            if !crate::system::alive(Some(&identity)) {
                crate::host::admission_unregister(work, Some(&identity))?;
                let tail = log_tail(&root.join("harness.log"));
                if tail.contains(RUN_DIRECTORY_IN_USE) {
                    if let Some(running) = running_runtime(host, work, uid)? {
                        record(work, |held| held.process = Some(running.clone()))?;
                        activate(&config, &applied, &running)?;
                        return Ok(running);
                    }
                }
                return Err(start_exit_error(process.poll(), &tail));
            }
            let observed = read_observation(&directory.join("observed.json"))?;
            if restore_settled(&observed, &ids, &terminal_before).is_some() {
                let restored = crate::system::monotonic() - launched_at;
                if restored > SLOW_START_S {
                    eprintln!("{}", &format!(
                        "harness: slow start of {}: {} agents {} in {restored:.1} s (budget {SLOW_START_S:.0} s)",
                        system::stderr_name(work), ids.len(), if continuation { "restored" } else { "started" }
                    ));
                }
                return Ok(identity);
            }
            std::thread::sleep(std::time::Duration::from_secs_f64(0.2));
        }
        Err(Error::control("harness did not initialize every agent within the start budget"))
    })
}

/// Prepared deployment state for launching a fleet's Affordance harness in an isolated remote
/// container/pod rather than a local child process.
pub struct PreparedRemote {
    pub config: NodeConfig,
    pub applied: Affordance,
    pub continuation: bool,
    pub terminal_before: Vec<String>,
    pub agent_ids: Vec<String>,
}

/// Update `runtime/bindings.json` and execution-meter agent membership for an already-running
/// remote harness without restarting it.
pub fn rebind_remote(work: &Path, spec: &Fleet, addresses: &Value, permission: Option<&Value>) -> Result<()> {
    let addresses = Option::<AddressMap>::deserialize(addresses)?.unwrap_or_default();
    let granted = permission.map(kernel::permission::Permission::of).transpose()?.flatten();
    if let Some(permission) = permission {
        rebind(work, spec, &addresses, permission, granted.as_ref())?;
    }
    Ok(())
}

/// Prepare all workspace files (`runtime/affordance.json`, `runtime/bindings.json`,
/// `runtime/models.json`, `agents/control`, `outbox`, `requests`, pins, and `observed.json`
/// rotation) for a remote harness pod, sizing worker threads to `pod_cpus`.
#[allow(clippy::too_many_arguments)]
pub fn prepare_remote(
    host: &Host,
    work: &Path,
    spec: &Fleet,
    addresses: &Value,
    config: &NodeConfig,
    resume: bool,
    permission: Option<&Value>,
    pod_cpus: usize,
) -> Result<PreparedRemote> {
    let granted = permission.map(kernel::permission::Permission::of).transpose()?.flatten();
    crate::host::authority_check(work, "harness", granted.as_ref())?;
    let addresses = Option::<AddressMap>::deserialize(addresses)?.unwrap_or_default();
    let directory = work.join("agents");
    let mut continuation = resume && directory.join(RUN_RECORD).is_file();
    if !continuation && (directory.join(RUN_RECORD).exists() || !children_with(&directory, "agent.json")?.is_empty()) {
        from_files(work)?;
    }
    let selected = crate::runtime_inputs::resolve(config)?;
    let cpus: Vec<i64> = (0..pod_cpus.max(1) as i64).collect();
    let (resolved_cfg, applied, pins, release) = loop {
        let mut cfg = selected.clone();
        let mut rel = host.programs.release.clone();
        let res = (|| -> Result<(NodeConfig, Affordance, String, Option<PathBuf>)> {
            if let Some(own) = &rel {
                let stored_pins = section(work)?.pins.unwrap_or(Pins { identity: String::new(), release: None, at: 0.0 });
                let pinned = crate::host::release_pinned(own, &stored_pins, continuation)?;
                cfg = crate::host::release_on(&cfg, &pinned)?;
                rel = Some(pinned);
            }
            // Remote harness pods mount only the fleet workspace (never hostRoot), so keep
            // the immutable container-baked view paths instead of copying into hostRoot/app-views.
            configuration_preflight(spec, &cfg, Some(work))?;
            if permission.is_some() && !crate::runtime_inputs::supports_execution_authority(&cfg)? {
                return Err(errors::not_resumable("this node's command executor cannot enforce host execution permissions"));
            }
            let applied = configure(host, work, spec, &addresses, &cfg, Some(&cpus))?;
            let pins = runtime_identity(&cfg, &applied)?;
            check_current(work, &pins, continuation)?;
            Ok((cfg, applied, pins, rel))
        })();
        match res {
            Ok(ok) => break ok,
            Err(error) if errors::is_not_resumable(&error) => {
                if !continuation { return Err(error); }
                from_files(work)?;
                continuation = false;
            }
            Err(error) => return Err(error),
        }
    };
    if let Some(permission) = permission {
        rebind(work, spec, &addresses, permission, granted.as_ref())?;
    }
    system::mkdir_parents(&directory)?;
    system::mkdir_parents(&work.join("requests"))?;
    control_directory(work)?;
    crate::outbox::ensure(&work.join("outbox"))?;
    let observed_path = directory.join("observed.json");
    let terminal_before = if continuation {
        match read_observation(&observed_path) {
            Ok(agents) => terminal_agents(&agents),
            Err(error) if matches!(error.kind, Kind::Io | Kind::Invalid) => Vec::new(),
            Err(error) => return Err(error),
        }
    } else { Vec::new() };
    if observed_path.exists() {
        system::rename_paths(&observed_path, &directory.join(format!("observed-before-{}.json", crate::system::wall_time_ns())))?;
    }
    mark_address_guard(work)?;
    system::unlink_missing_ok(&directory.join("control/pause.json"))?;
    system::unlink_missing_ok(&directory.join("checkpoint.json"))?;
    let release_name = release.as_ref().and_then(|path| path.file_name().map(|name| name.to_string_lossy().into_owned()));
    let pinned = Pins { identity: pins, release: release_name, at: crate::system::wall_time() };
    record(work, |held| {
        held.pins = Some(pinned);
        held.permission = granted;
    })?;
    let agent_ids: Vec<String> = applied.agents.iter().map(|agent| agent.id.clone()).collect();
    Ok(PreparedRemote { config: resolved_cfg, applied, continuation, terminal_before, agent_ids })
}

pub const OOM_SCORE_HARNESS: i64 = -500;
pub const LAUNCH_ENV: &str = "MULTIPLET_OWNED_LAUNCH";

pub fn process_cgroup(identity: &ProcessId) -> Result<Option<String>> {
    let path = PathBuf::from(format!("/proc/{}/cgroup", identity.pid));
    let text = match system::read_text(&path) {
        Ok(text) => text,
        Err(error) if error.kind == Kind::Io => return Ok(None),
        Err(error) => return Err(error),
    };
    let Some((_, group)) = text.split_once("::") else { return Ok(None) };
    Ok(Some(system::pnorm(&format!("/sys/fs/cgroup{}", group.trim()))))
}

pub fn kill(host: &Host, identity: &ProcessId) -> Result<()> {
    let group = process_cgroup(identity)?;
    let harness_cg = system::normalized_path(&host.harness_cg.clone());
    let live = crate::system::alive(Some(identity));
    match group.filter(|group| live && inside_tree(group, &harness_cg) && Path::new(group).join("cgroup.kill").exists()) {
        Some(group) => crate::system::write(&Path::new(&group).join("cgroup.kill"), "1")?,
        None => { identity.signal(libc::SIGKILL)?; }
    }
    let deadline = crate::system::monotonic() + 30.0;
    while crate::system::alive(Some(identity)) && crate::system::monotonic() < deadline { std::thread::sleep(std::time::Duration::from_secs_f64(0.1)); }
    if crate::system::alive(Some(identity)) {
        return Err(Error::control("harness is still alive after SIGKILL; inspect host cleanup"));
    }
    Ok(())
}

/// `[dev, ino, mtime_ns, size]`, or null when the checkpoint file is absent.
fn checkpoint_stamp(work: &Path) -> Result<Option<Value>> {
    use std::os::unix::fs::MetadataExt;
    let path = system::normalized_path(&work.join("agents/checkpoint.json"));
    if path.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(Error::invalid("stat: embedded null character in path"));
    }
    match std::fs::metadata(&path) {
        Ok(stat) => {
            let mtime_ns = stat.mtime().saturating_mul(1_000_000_000).saturating_add(stat.mtime_nsec());
            Ok(Some(serde_json::json!([stat.dev(), stat.ino(), mtime_ns, stat.size()])))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Error::os(&error, Some(&path))),
    }
}

/// Drain and checkpoint the harness before its VMs stop.
pub fn pause(host: &Host, work: &Path, request_id: Option<&str>) -> Result<Value> {
    let held = section(work)?;
    let identity = held.process;
    let previous = held.checkpoint.filter(|checkpoint| checkpoint.process.is_some() && checkpoint.process == identity);
    let retry = previous.as_ref().is_some_and(|checkpoint| checkpoint.requested);
    if !crate::system::alive(identity.as_ref()) && !retry {
        if let Some(identity) = &identity { crate::host::admission_unregister(work, Some(identity))?; }
        crate::host::execution_meter_update(work, &[], None)?;
        return Ok(serde_json::json!({
            "already_stopped": true,
            "checkpoint": read_value(&work.join("agents/checkpoint.json"))?,
        }));
    }
    let identity = identity.ok_or_else(|| Error::invalid("pause has no harness process"))?;
    let now = crate::system::monotonic();
    // The same run's pause goes on where it was; another run's starts over.
    let mut receipt = match previous {
        Some(previous) => harness_record::Checkpoint {
            started_monotonic: Some(previous.started_monotonic.filter(|at| *at <= now).unwrap_or(now)),
            ..previous
        },
        None => harness_record::Checkpoint {
            process: Some(identity.clone()),
            checkpoint_before: checkpoint_stamp(work)?,
            started_monotonic: Some(now),
            ..Default::default()
        },
    };
    receipt.request_id = request_id.map(str::to_owned);
    let begun = receipt.started_monotonic.unwrap_or(now);
    let save = |receipt: &harness_record::Checkpoint| record(work, |held| held.checkpoint = Some(receipt.clone()));
    if receipt.forced.is_none() {
        let gate = crate::host::authority_gate(work)?;
        receipt.requested = true;
        let result = save(&receipt).and_then(|()| hostmisc::runtime_control::request_pause(work));
        crate::host::authority_exit(gate).and(result)?;
    }
    let deadline = begun + multiplet_config::get().harness.checkpoint_wait_s;
    while receipt.forced.is_none() && crate::system::alive(Some(&identity)) {
        let now = crate::system::monotonic();
        if now >= deadline {
            receipt.forced = Some(serde_json::json!({"forced": true, "seconds": system::rounded_seconds(now - begun, 3), "at": crate::system::wall_time()}));
            save(&receipt)?;
            break;
        }
        std::thread::sleep(std::time::Duration::from_secs_f64(0.1));
    }
    if receipt.forced.is_some() { kill(host, &identity)?; }
    crate::host::admission_unregister(work, Some(&identity))?;
    crate::host::execution_meter_update(work, &[], None)?;
    if let Some(forced) = receipt.forced { return Ok(forced); }
    let checkpoint = read_value(&work.join("agents/checkpoint.json"))?;
    let stamp = checkpoint_stamp(work)?.unwrap_or(Value::Null);
    if !multiplet_spec::json::truthy(&checkpoint) || &stamp == receipt.checkpoint_before.as_ref().unwrap_or(&Value::Null) {
        let forced = serde_json::json!({"forced": true, "exited_without_checkpoint": true, "at": crate::system::wall_time()});
        receipt.forced = Some(forced.clone());
        save(&receipt)?;
        return Ok(forced);
    }
    receipt.checkpoint_after = Some(stamp);
    save(&receipt)?;
    Ok(checkpoint)
}



#[cfg(test)]
mod profile_lookup_tests {
    use super::*;

    #[test]
    fn absent_profile_has_the_configuration_error() {
        let profiles = Profiles(IndexMap::new());
        assert_eq!(profiles.profile("missing").err().unwrap().message, "model profile missing is not used by this fleet");
    }
}
