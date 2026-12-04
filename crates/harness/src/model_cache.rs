//! Model cache budget. A fleet starts only when the KV cache its agents are expected to
//! hold fits beside the fleets already on the endpoint. Nothing already running is stopped.
//! A fleet that can never fit is refused. One that does not fit right now waits.

use crate::doc::{Charge, NodeConfig, ProcessId, Registry, ResolvedModel, ServerInfo};
use crate::errors::{self, Error, Kind, Result};
use crate::modelbackend;
use crate::system;
use serde::Deserialize;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct Settings {
    pub enabled: bool,
    pub share: f64,
    pub buffer: f64,
    pub context_fraction: f64,
    #[serde(deserialize_with = "tails_per_agent")]
    pub tails_per_agent: i64,
    pub tokens_per_rank: Option<i64>,
    pub prefix_tails_per_rank: Option<i64>,
}

fn tails_per_agent<'de, D: serde::Deserializer<'de>>(input: D) -> std::result::Result<i64, D::Error> {
    Ok(Option::<i64>::deserialize(input)?.unwrap_or(2))
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            share: 1.0,
            buffer: 0.10,
            context_fraction: DEFAULT_CONTEXT_FRACTION,
            tails_per_agent: 2,
            tokens_per_rank: None,
            prefix_tails_per_rank: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Pool {
    pub tokens_per_rank: i64,
    pub prefix_tails_per_rank: Option<i64>,
    pub source: String,
}

pub const FOLD_SHARE: f64 = 0.75;
pub const DEFAULT_C_HI: i64 = 64000;
/// How long a model server has to answer `/get_server_info` (harness.model_answer_s).
pub fn server_timeout_s() -> f64 { multiplet_config::get().harness.model_answer_s }
pub const DEFAULT_CONTEXT_FRACTION: f64 = 0.85;


impl Settings {
    pub fn checked(self) -> Result<Self> {
        if !(0.0 < self.share && self.share <= 1.0) { return Err(Error::control("cache.share must be in (0, 1]")); }
        if !(0.0..=0.9).contains(&self.buffer) { return Err(Error::control("cache.buffer must be in [0, 0.9]")); }
        if !(0.0 < self.context_fraction && self.context_fraction <= 1.0) { return Err(Error::control("cache.contextFraction must be in (0, 1]")); }
        if self.tails_per_agent < 0 { return Err(Error::control("cache.tailsPerAgent must be nonnegative")); }
        if self.tokens_per_rank.is_some_and(|n| n < 1) || self.prefix_tails_per_rank.is_some_and(|n| n < 1) {
            return Err(Error::control("per-rank cache limits must be positive"));
        }
        Ok(self)
    }
}

fn trimmed_url(url: &str) -> String { url.trim_end_matches('/').to_owned() }

/// Cache settings of the managed SGLang endpoint `model`. None for any other kind.
pub fn settings(config: &NodeConfig, model: Option<&ResolvedModel>) -> Result<Option<Settings>> {
    let Some(model) = model else { return Ok(None) };
    if !modelbackend::is_sglang(model) { return Ok(None) }
    let url = trimmed_url(model.url.as_deref().unwrap_or(""));
    let mut found = Vec::new();
    for profile in config.models.values() {
        let raw = match modelbackend::parse_profile(profile) {
            Ok(raw) => raw,
            Err(_) if !profile.is_object() => continue,
            Err(error) => return Err(error),
        };
        if modelbackend::kind_of(&raw)? != Some(modelbackend::SGLANG_KIND) { continue }
        let endpoint = trimmed_url(&modelbackend::endpoint_url(&raw).unwrap_or_default());
        if endpoint != url { continue }
        if let Some(cache) = raw.cache.as_ref().filter(|cache| !cache.is_null()) {
            if !cache.is_object() { return Err(Error::control("models entry cache must be a mapping")); }
            let settings = Settings::deserialize(cache).map_err(|e| Error::control(format!("models entry cache: {e}")))?;
            found.push(settings.checked()?);
        }
    }
    if found.iter().any(|item| item != &found[0]) {
        return Err(Error::control("models sharing an endpoint url need one cache setting"));
    }
    Ok(Some(found.into_iter().next().unwrap_or_default()))
}

/// Fold threshold: `c_hi`, or 75% of the window when that is lower.
pub fn fold_at(c_hi: Option<f64>, max_prompt: Option<i64>) -> f64 {
    let c_hi = c_hi.filter(|n| *n > 0.0).unwrap_or(DEFAULT_C_HI as f64);
    match max_prompt.filter(|n| *n > 0) {
        Some(window) => c_hi.min((FOLD_SHARE * window as f64).floor()),
        None => c_hi,
    }
}

/// Tokens one agent is expected to hold. The product is truncated toward zero.
pub fn expected(c_hi: Option<f64>, max_prompt: Option<i64>, fraction: f64) -> i64 {
    (fraction * fold_at(c_hi, max_prompt)) as i64
}

#[derive(Clone, Debug, PartialEq)]
pub struct ServerPools {
    pub tokens_per_rank: Option<i64>,
    pub prefix_tails_per_rank: Option<i64>,
    pub ranks: Option<i64>,
}

fn json_int(value: &Value) -> Option<i64> {
    if !multiplet_spec::json::truthy(value) { return None }
    value.as_i64().or_else(|| value.as_u64().and_then(|n| i64::try_from(n).ok()))
}

fn first_get<'a>(info: &'a Value, states_key: &str, key: &str) -> Result<Option<&'a Value>> {
    if let Some(direct) = info.get(key).filter(|value| multiplet_spec::json::truthy(value)) {
        return Ok(Some(direct));
    }
    let Some(states) = info.get(states_key).filter(|value| multiplet_spec::json::truthy(value)) else { return Ok(None) };
    let Value::Array(items) = states else { return Err(Error::invalid("internal_states must be a list")) };
    let Some(first) = items.first() else { return Err(Error::invalid("internal_states is empty")) };
    if !multiplet_spec::json::truthy(first) { return Ok(None) }
    Ok(first.get(key))
}

/// The server's pool sizes. A server that answers only with its key gets the profile's key.
pub fn fetch(url: &str, key: Option<&str>) -> Result<ServerPools> {
    let request = format!("{}/get_server_info", trimmed_url(url));
    let auth = key.filter(|item| !item.is_empty()).map(|item| format!("Bearer {item}"));
    let begun = system::monotonic();
    let body = crate::http_client::http_get(&request, auth.as_deref(), crate::model_cache::server_timeout_s());
    kernel::clock::slow(&format!("model server request {request}"), system::monotonic() - begun);
    let body = body?;
    let info: Value = serde_json::from_slice(&body)?;
    let tokens = first_get(&info, "internal_states", "max_total_num_tokens")?;
    let tails = first_get(&info, "internal_states", "swa_prefix_tails")?;
    let disabled = info.get("disable_hybrid_swa_memory").is_some_and(multiplet_spec::json::truthy);
    let swa = !disabled && info.get("swa_full_tokens_ratio").is_some_and(|value| !value.is_null());
    let ranks = info.get("attn_dp_size").filter(|value| multiplet_spec::json::truthy(value)).or_else(|| info.get("dp_size"));
    Ok(ServerPools {
        tokens_per_rank: tokens.and_then(json_int),
        prefix_tails_per_rank: tails.filter(|_| swa).and_then(json_int),
        ranks: ranks.and_then(json_int),
    })
}

pub type Fetch<'a> = &'a dyn Fn(&str, Option<&str>) -> Result<ServerPools>;

/// Pool sizes: the profile's numbers, else the server's, remembered in `server.json`.
pub fn pools(root: &Path, model: &ResolvedModel, settings: &Settings, fetch_with: Option<Fetch>, now: f64) -> Result<Option<Pool>> {
    let mut tokens = settings.tokens_per_rank.filter(|n| *n != 0);
    let mut prefix = settings.prefix_tails_per_rank.filter(|n| *n != 0);
    let mut source = "configured".to_string();
    if let Some(tokens_per_rank) = tokens.filter(|_| prefix.is_some() || settings.tails_per_agent == 0) {
        return Ok(Some(Pool { tokens_per_rank, prefix_tails_per_rank: prefix, source }));
    }
    let path = root.join("server.json");
    let mut known: ServerInfo = system::read_json(&path)?.unwrap_or_default();
    let stale = known.at.is_none_or(|at| now - at >= multiplet_config::get().harness.model_server_info_ttl_s);
    if stale {
        let url = model.url.clone().unwrap_or_default();
        let fresh = match fetch_with {
            Some(fetch) => fetch(&url, modelbackend::model_key(model)?.as_deref()),
            None => fetch(&url, modelbackend::model_key(model)?.as_deref()),
        };
        match fresh {
            // A server that does not answer fails the start at once, naming it, instead of
            // retrying repeatedly until timeout.
            Err(error) if error.kind == Kind::Timeout => {
                let name = model.name.as_deref().or(model.model.as_deref()).unwrap_or("(unnamed)");
                let seconds = crate::model_cache::server_timeout_s();
                return Err(Error::other(nodecore::failures::model_server_silent(name, &url, seconds, "/get_server_info")));
            }
            Err(error) if error.is_common() && model.url.is_some() => {
                let line = serde_json::json!({"at": now, "reason": "cache-server-unread", "url": model.url, "error": error.to_string()});
                eprintln!("{}", &line.to_string());
            }
            Err(error) => return Err(error),
            Ok(fresh) => {
                if fresh.tokens_per_rank.is_some() {
                    known.tokens_per_rank = fresh.tokens_per_rank;
                    known.prefix_tails_per_rank = fresh.prefix_tails_per_rank;
                    known.ranks = fresh.ranks;
                    known.at = Some(now);
                    system::atomic_json(&path, &known)?;
                }
            }
        }
    }
    if tokens.is_none() {
        tokens = known.tokens_per_rank.filter(|n| *n != 0);
        source = if known.tokens_per_rank.is_some() { "server" } else { "unknown" }.into();
    }
    if prefix.is_none() {
        prefix = known.prefix_tails_per_rank.filter(|n| *n != 0);
    }
    Ok(tokens.map(|tokens_per_rank| Pool { tokens_per_rank, prefix_tails_per_rank: prefix, source }))
}

/// The running requests a server's `/metrics` reports (SGLang `num_running_reqs`, summed over
/// its ranks); None when it does not say.
pub fn running_requests(metrics: &str) -> Option<f64> {
    let mut seen = None;
    for line in metrics.lines() {
        let Some(rest) = line.strip_prefix("sglang:num_running_reqs") else { continue };
        if !(rest.starts_with('{') || rest.starts_with(' ')) { continue }
        let Some(value) = rest.rsplit(' ').next().and_then(|v| v.parse::<f64>().ok()) else { continue };
        *seen.get_or_insert(0.0) += value;
    }
    seen
}

/// What the start's serving probe found.
#[derive(Debug, PartialEq)]
pub enum Serving {
    /// Every rank answered a 1-token completion.
    Answered,
    /// A rank did not answer in time, but the server runs requests: busy, not broken.
    Busy { rank: i64, running: f64 },
    /// The probe could not be made (no URL, connection refused, a refusal): the start goes on
    /// as before; the node's health check reports an unreachable server.
    Unknown(String),
}

/// Before a fleet joins an SGLang endpoint: does it generate? Each rank (`routed_dp_rank`) gets
/// a 1-token completion within `harness.serving_probe_s`. A server can answer `/get_server_info`,
/// `/v1/models` and `/metrics` while its schedulers are gone and every completion hangs; a
/// fleet started there waits forever with nothing reported. A rank that times out (or answers
/// 5xx) while the server's `/metrics` shows no running request is not serving: the start fails
/// at once naming it. One that times out while requests run is busy: the fleet starts and
/// queues.
pub fn serving(model: &ResolvedModel) -> Result<Serving> {
    let Some(url) = model.url.as_deref().filter(|u| !u.is_empty()) else { return Ok(Serving::Unknown("no url".into())) };
    let base = trimmed_url(url);
    let auth = modelbackend::model_key(model)?.filter(|k| !k.is_empty()).map(|k| format!("Bearer {k}"));
    let ranks = model.ranks.unwrap_or(1).max(1);
    let probe_s = multiplet_config::get().harness.serving_probe_s;
    for rank in 0..ranks {
        let mut body = serde_json::json!({"text": "ok", "sampling_params": {"max_new_tokens": 1, "temperature": 0}});
        if ranks > 1 {
            body["routed_dp_rank"] = serde_json::json!(rank);
        }
        let begun = system::monotonic();
        let answer = crate::http_client::http_post_json(&format!("{base}/generate"), auth.as_deref(), body.to_string().as_bytes(), probe_s);
        kernel::clock::slow(&format!("model server probe {base}/generate rank {rank}"), system::monotonic() - begun);
        let error = match answer {
            Ok(_) => continue,
            Err(error) => error,
        };
        let hung = error.kind == Kind::Timeout || error.cause.as_deref() == Some("http_server_error");
        if !hung {
            return Ok(Serving::Unknown(error.to_string()));
        }
        let metrics = crate::http_client::http_get(&format!("{base}/metrics"), auth.as_deref(), crate::model_cache::server_timeout_s());
        let running = metrics.ok().and_then(|m| running_requests(&String::from_utf8_lossy(&m)));
        if let Some(running) = running.filter(|n| *n > 0.0) {
            return Ok(Serving::Busy { rank, running });
        }
        let name = model.name.as_deref().or(model.model.as_deref()).unwrap_or("(unnamed)");
        return Err(Error::other(nodecore::failures::model_server_not_serving(name, url, rank, probe_s, &error.to_string())));
    }
    Ok(Serving::Answered)
}

/// `(tokens, agents)` this node may place on one rank. Agents is None when unbounded.
pub fn budget(pool: &Pool, settings: &Settings) -> (i64, Option<i64>) {
    let scale = (1.0 - settings.buffer) * settings.share;
    let agents = match pool.prefix_tails_per_rank {
        Some(tails) if tails != 0 && settings.tails_per_agent != 0 => Some((tails as f64 * scale / settings.tails_per_agent as f64) as i64),
        _ => None,
    };
    ((pool.tokens_per_rank as f64 * scale) as i64, agents)
}

pub type Demand = BTreeMap<String, (i64, i64)>;

fn rank_index(rank: i64, ranks: usize) -> Option<usize> {
    (rank >= 0 && (rank as u64) < ranks as u64).then_some(rank as usize)
}

pub fn per_rank(demand: &Demand, ranks: usize) -> (Vec<i64>, Vec<i64>) {
    let (mut tokens, mut agents) = (vec![0i64; ranks], vec![0i64; ranks]);
    for (rank, need) in demand.values() {
        if let Some(slot) = rank_index(*rank, ranks) {
            tokens[slot] = tokens[slot].saturating_add(*need);
            agents[slot] += 1;
        }
    }
    (tokens, agents)
}

fn pad(values: Option<&[i64]>, ranks: usize) -> Vec<i64> {
    let mut out = values.unwrap_or(&[]).iter().copied().take(ranks).collect::<Vec<_>>();
    out.resize(ranks, 0);
    out
}

pub fn charged(entry: &Charge, ranks: usize) -> (Vec<i64>, Vec<i64>) {
    let tokens = pad(entry.rank_tokens.as_deref(), ranks);
    let seen = entry.observed_rank_tokens.clone().unwrap_or_default();
    let tokens = tokens.into_iter().enumerate().map(|(index, estimate)| estimate.max(seen.get(index).copied().unwrap_or(0))).collect();
    (tokens, pad(entry.rank_agents.as_deref(), ranks))
}

pub type Estimate<'a> = &'a dyn Fn(&Value) -> Result<Charge>;

fn member_charge(member: &Value, estimate: Option<Estimate>) -> Result<Charge> {
    if member.get("rank_tokens").is_none() {
        if let Some(estimate) = estimate { return estimate(member) }
    }
    Ok(Charge::deserialize(member)?)
}

fn millions(tokens: i64) -> String { format!("{:.1}M", tokens as f64 / 1e6) }

/// Refuse when any rank cannot hold this fleet. A fleet that exceeds even the ceiling is a
/// control error (it can never fit). One that exceeds the room available now waits.
#[allow(clippy::too_many_arguments)]
pub fn check(mine: &[i64], mine_agents: &[i64], others: &[i64], others_agents: &[i64], room: &(i64, Option<i64>), total_agents: usize, each: Option<i64>, pool: &Pool, settings: &Settings, ceiling: Option<&(i64, Option<i64>)>) -> Result<()> {
    let (tokens_room, agents_room) = *room;
    let (tokens_ceiling, agents_ceiling) = ceiling.copied().unwrap_or(*room);
    let fleet: i64 = mine.iter().sum();
    let what = match each.filter(|n| *n != 0) {
        Some(each) => format!("{total_agents} agents x {:.0}k expected context = {} tokens", each as f64 / 1e3, millions(fleet)),
        None => format!("{} tokens", millions(fleet)),
    };
    let scale = format!(
        "{} pool x {:.2}{}",
        millions(pool.tokens_per_rank),
        1.0 - settings.buffer,
        if settings.share < 1.0 { format!(" x share {}", settings.share) } else { String::new() }
    );
    let ranks = mine.len();
    if mine.iter().any(|tokens| *tokens > tokens_ceiling) || agents_ceiling.is_some_and(|limit| mine_agents.iter().any(|count| *count > limit)) {
        return Err(Error::control(format!(
            "model cache budget: this fleet alone ({what}) needs more than the endpoint's budget of {} tokens per rank ({scale}) \
             on {ranks} ranks; start fewer agents or lower apps.session.config.fold.c_hi",
            millions(tokens_ceiling)
        )));
    }
    let held = |rank: usize| others[rank] + mine[rank];
    let mut over: Vec<usize> = (0..ranks).filter(|rank| held(*rank) > tokens_room).collect();
    if !over.is_empty() {
        over.sort_by_key(|rank| std::cmp::Reverse(held(*rank) - tokens_room));
        let worst = over[0];
        return Err(errors::capacity(format!(
            "model cache budget: this fleet needs {what}; rank {worst} would hold {} of its {} budget ({scale}), \
             {} already charged to the endpoint's fleets",
            millions(held(worst)), millions(tokens_room), millions(others[worst])
        )));
    }
    if let Some(limit) = agents_room {
        for rank in 0..ranks {
            let kept = others_agents[rank] + mine_agents[rank];
            if kept > limit {
                let tails = pool.prefix_tails_per_rank.map(|n| n.to_string()).unwrap_or_else(|| "null".into());
                return Err(errors::capacity(format!(
                    "model cache budget: rank {rank} would keep {kept} agents' prefix tails, past the {limit} its SWA pool holds \
                     ({tails} tails / {} per agent)",
                    settings.tails_per_agent
                )));
            }
        }
    }
    Ok(())
}

pub type Place<'a> = &'a dyn Fn(&[String], &[i64], Option<&BTreeMap<String, i64>>) -> Result<BTreeMap<String, i64>>;
pub type MembersOf<'a> = &'a dyn Fn(&Value, f64) -> Result<Map<String, Value>>;

/// Admit `agents` `(id, expected tokens)` against the endpoint registry, or reserve nothing
/// when the budget is off or the pool size is unknown.
#[allow(clippy::too_many_arguments)]
pub fn admit(uid: &str, work: &Path, config: &NodeConfig, root: &Path, model: &ResolvedModel, agents: &[(String, i64)], place: Place, members_of: MembersOf, fetch_with: Option<Fetch>, now: Option<f64>, estimate: Option<Estimate>) -> Result<Option<Charge>> {
    let Some(mut settings) = settings(config, Some(model))? else { return Ok(None) };
    if !settings.enabled || agents.is_empty() { return Ok(None) }
    let now = now.unwrap_or_else(|| crate::system::wall_time());
    let Some(pool) = pools(root, model, &settings, fetch_with, now)? else {
        let line = serde_json::json!({"at": now, "reason": "cache-budget-unknown", "url": model.url, "fleet": uid});
        eprintln!("{}", &line.to_string());
        return Ok(None);
    };
    let ranks = model.ranks.unwrap_or(1).max(1) as usize;
    let url = model.url.clone().unwrap_or_default();
    let grant = match config.control_root.as_deref() {
        Some(path) if !path.is_empty() => crate::host::grants_current(Path::new(path), &url, now)?,
        _ => None,
    };
    let mut ceiling = None;
    if let Some(grant) = grant {
        let mut whole = settings.clone();
        whole.share = grant.total.as_ref().and_then(|total| total.cache_share).ok_or_else(|| Error::invalid("grant total.cacheShare"))?;
        ceiling = Some(budget(&pool, &whole));
        settings.share = grant.cache_share.ok_or_else(|| Error::invalid("grant cacheShare"))?;
    }
    let room = budget(&pool, &settings);
    let ids: Vec<String> = agents.iter().map(|(id, _)| id.clone()).collect();
    let weights: BTreeMap<String, i64> = agents.iter().cloned().collect();
    system::with_lock(&root.join("registry.lock"), || {
        let mut registry: Registry = system::read_json(&root.join("registry.json"))?.unwrap_or_default();
        let members = Value::Object(std::mem::take(&mut registry.members));
        let member_map = members_of(&members, now)?;
        if let Value::Object(members) = members { registry.members = members; }
        let own = system::path_str(&system::resolve(work)?);
        let live = |charge: &Charge| charge.until.unwrap_or(0.0) > now && system::alive(charge.starter.as_ref());
        let mut records = BTreeMap::new();
        for (id, value) in std::mem::take(&mut registry.reservations) {
            let charge = Charge::deserialize(&value)?;
            if live(&charge) { records.insert(id, (charge, value)); }
        }
        let mine_member = member_map.values().find(|member| member.get("work").and_then(Value::as_str) == Some(&own));
        let mine_reserved = records.values().find(|(charge, _)| charge.work.as_ref() == Some(&own));
        // A starter may exit while the registry lock is held.
        let active: Vec<_> = records.iter().filter(|(_, (charge, _))| live(charge)).collect();
        let (mut others, mut others_agents) = (vec![0i64; ranks], vec![0i64; ranks]);
        let mut add = |charge: &Charge| {
            let (tokens, agents) = charged(charge, ranks);
            for rank in 0..ranks {
                others[rank] = others[rank].saturating_add(tokens[rank]);
                others_agents[rank] = others_agents[rank].saturating_add(agents[rank]);
            }
        };
        for member in member_map.values() {
            if member.get("work").and_then(Value::as_str) != Some(&own) {
                add(&member_charge(member, estimate)?);
            }
        }
        for (id, (charge, raw)) in active {
            if charge.work.as_ref() == Some(&own) || member_map.contains_key(id.as_str()) { continue; }
            if let Some(estimate) = estimate.filter(|_| charge.rank_tokens.is_none()) {
                add(&estimate(raw)?);
            } else {
                add(charge);
            }
        }
        let placed = place(&ids, &others, Some(&weights))?;
        let mut demand = Demand::new();
        for id in &ids {
            let rank = *placed.get(id).ok_or_else(|| Error::invalid(format!("no rank for {id}")))?;
            demand.insert(id.clone(), (rank, weights[id]));
        }
        let (mine, mine_agents) = per_rank(&demand, ranks);
        let total: i128 = mine.iter().map(|n| *n as i128).sum();
        let tokens = |charge: &Charge| charged(charge, ranks).0.into_iter().map(i128::from).sum::<i128>();
        let covered = if let Some(member) = mine_member {
            total <= tokens(&member_charge(member, estimate)?)
        } else if let Some((charge, raw)) = mine_reserved {
            if let Some(estimate) = estimate.filter(|_| charge.rank_tokens.is_none()) {
                total <= tokens(&estimate(raw)?)
            } else { total <= tokens(charge) }
        } else { false };
        if !covered {
            let mut distinct: Vec<i64> = weights.values().copied().collect();
            distinct.sort_unstable();
            distinct.dedup();
            let each = (distinct.len() == 1).then(|| distinct[0]);
            check(&mine, &mine_agents, &others, &others_agents, &room, agents.len(), each, &pool, &settings, ceiling.as_ref())?;
        }
        let reservation = Charge {
            work: Some(own),
            rank_tokens: Some(mine.clone()),
            rank_agents: Some(mine_agents.clone()),
            starter: ProcessId::of(std::process::id() as i64),
            at: Some(now),
            until: Some(now + multiplet_config::get().harness.model_cache_reservation_s),
            ..Charge::default()
        };
        let mut saved: BTreeMap<_, _> = records.into_iter()
            .filter(|(id, (charge, _))| id != uid && live(charge))
            .map(|(id, (_, raw))| (id, raw)).collect();
        saved.insert(uid.to_owned(), serde_json::to_value(&reservation)?);
        registry.reservations = saved.into_iter().collect();
        registry.cache = Some(serde_json::json!({
            "budget_per_rank": room.0,
            "agents_per_rank": room.1,
            "pool": pool,
            "settings": {"share": settings.share, "buffer": settings.buffer, "contextFraction": settings.context_fraction,
                         "tailsPerAgent": settings.tails_per_agent},
            "at": now,
        }));
        system::atomic_json(&root.join("registry.json"), &registry)?;
        Ok(Some(reservation))
    })
}

/// Drop a start's reservation.
pub fn release(root: &Path, uid: &str) -> Result<()> {
    let path = root.join("registry.json");
    if !path.exists() { return Ok(()) }
    system::with_lock(&root.join("registry.lock"), || {
        let mut registry: Registry = system::read_json(&path)?.unwrap_or_default();
        if registry.reservations.shift_remove(uid).is_some() {
            system::atomic_json(&path, &registry)?;
        }
        Ok(())
    })
}
