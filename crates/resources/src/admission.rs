//! One cap on in-flight model calls per managed SGLang endpoint.
//!
//! The cap is this node's grant of the model server's budget when the control plane
//! has issued one; otherwise the endpoint's model profile `admission`, otherwise
//! platform `harnessAdmission`, otherwise [`DEFAULT_CAP`]. One detached daemon per
//! endpoint splits it by agent count across live harnesses, at least one slot each,
//! and writes each fleet's `agents/model_inflight`.
//!
//! A hybrid fleet registers only the agents its managed endpoint serves. Hosted
//! profiles keep fixed slots, added to the share the endpoint assigns, because the
//! runtime has one model gate per fleet. Summaries need no slots of their own.
//!
//! Records on disk stay JSON objects. Counts inside this module are `i64`.

use multiplet_kernel::{fs as kfs, clock::wall_time};
use std::io::Write as _;
use crate::edge::{self, same};
use crate::error::{Error, Result};
use crate::system;
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, LazyLock};

pub const DEFAULT_CAP: i64 = 1024;

/// Erase a departed fleet from shared endpoint records. The daemon keeps its log
/// descriptor open, so matching bytes are overwritten in place.
pub fn forget(host_root: &Path, work: &Path, uid: &str, preview: bool) -> Result<(usize, usize)> {
    use std::io::{BufRead, BufReader};
    use std::os::unix::fs::{FileExt, OpenOptionsExt};

    let base = host_root.join("model-admission");
    let directories = match fs::read_dir(&base) {
        Ok(found) => found,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok((0, 0)),
        Err(err) => return Err(multiplet_kernel::Error::os(&err, Some(&base)).into()),
    };
    let fleet = work.file_name().unwrap_or_default().as_encoded_bytes();
    let tokens = [fleet, uid.as_bytes()];
    let (mut records, mut size) = (0usize, 0usize);
    for dir in directories {
        let dir = dir?;
        if !dir.file_type()?.is_dir() {
            continue;
        }
        let root = dir.path();
        let guard = kfs::locked(&root.join("registry.lock"))?;
        let registry = kfs::read::<serde_json::Value>(&root.join("registry.json"))?.unwrap_or_else(empty);
        if !uid.is_empty() && live_registry_members(&registry)?.iter().any(|(id, _)| *id == uid) {
            return Err(Error::control("a model admission still serves this fleet"));
        }
        for (name, mut data, fields) in [
            ("registry.json", registry, ["members", "reservations"]),
            ("state.json", kfs::read::<serde_json::Value>(&root.join("state.json"))?.unwrap_or_else(empty), ["assignments", "failed"]),
        ] {
            let mut changed = false;
            for field in fields {
                if uid.is_empty() {
                    continue;
                }
                let removed = match data.get_mut(field) {
                    Some(Value::Object(items)) => items.shift_remove(uid)
                        .map(|item| edge::canonical_text(&item))
                        .transpose()?,
                    Some(Value::Array(items)) => items.iter().position(|item| item.as_str() == Some(uid)).map(|at| {
                        items.remove(at);
                        "null".into()
                    }),
                    _ => None,
                };
                if let Some(removed) = removed {
                    changed = true;
                    records += 1;
                    size += uid.len() + removed.len();
                }
            }
            if changed && !preview {
                kfs::atomic_json(&root.join(name), &data)?;
            }
        }
        let log = root.join("controller.log");
        let stream = match fs::OpenOptions::new().read(true).write(!preview)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&log)
        {
            Ok(file) if file.metadata()?.is_file() => file,
            Ok(_) => return Err(Error::control("model admission log is not a regular file")),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(multiplet_kernel::Error::os(&err, Some(&log)).into()),
        };
        let mut reader = BufReader::new(&stream);
        let mut position = 0u64;
        let mut line = Vec::new();
        while reader.read_until(b'\n', &mut line)? != 0 {
            let mut changed = false;
            for token in tokens.into_iter().filter(|token| !token.is_empty()) {
                let mut start = 0;
                while let Some(offset) = line[start..].windows(token.len()).position(|bytes| bytes == token) {
                    let offset = start + offset;
                    start = offset + token.len();
                    line[offset..start].fill(b'_');
                    size += token.len();
                    changed = true;
                }
            }
            if changed {
                records += 1;
                if !preview {
                    stream.write_all_at(&line, position)?;
                }
            }
            position += line.len() as u64;
            line.clear();
        }
        if !preview {
            stream.sync_data()?;
        }
        drop(guard);
    }
    Ok((records, size))
}

pub fn sleep_seconds(seconds: f64) -> Result<()> {
    if !seconds.is_finite() {
        return Err(Error::invalid("sleep length must be finite"));
    }
    if seconds < 0.0 {
        return Err(Error::invalid("sleep length must be non-negative"));
    }
    if seconds * 1e9 >= i64::MAX as f64 {
        return Err(Error::other("sleep length is out of range"));
    }
    std::thread::sleep(std::time::Duration::from_secs_f64(seconds));
    Ok(())
}

static CHILDREN: LazyLock<Mutex<HashMap<String, std::process::Child>>> = LazyLock::new(Default::default);

/// The retained daemon child of `root`, for a caller that waits on it.
pub fn take_child(root: &Path) -> Option<std::process::Child> {
    CHILDREN.lock().unwrap().remove(&path_str(root))
}

fn admission_gate(work: &str, wait: bool) -> Result<multiplet_meter::authority::Gate> {
    use multiplet_meter::authority;
    let work = Path::new(work);
    Ok(if wait { authority::gate(work)? } else { authority::try_gate(work)? })
}

fn harness_effect(work: &str, permission: &Value, wait: bool) -> Result<multiplet_meter::authority::Gate> {
    let root = match permission {
        Value::Object(fields) if !fields.is_empty() =>
            edge::text(fields.get("workspace").ok_or_else(|| Error::invalid("permission has no workspace"))?)?,
        _ => work,
    };
    let gate = admission_gate(root, wait)?;
    let parsed = crate::runtime::permission_of(Some(permission))?;
    multiplet_meter::authority::check(Path::new(root), "harness", parsed.as_ref(), &Default::default())?;
    Ok(gate)
}

#[derive(Serialize)]
struct RankCharge {
    rank_tokens: Vec<i64>,
    rank_agents: Vec<i64>,
}

/// The endpoint a binding is served at, named as callers name endpoints, or none.
type BindingRoot<'a> = &'a dyn Fn(&Value) -> Result<Option<String>>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Backend { Sglang, Chat, Anthropic, Responses, Other }

/// A model binding or profile, with the provider's default URL already resolved.
struct Endpoint<'a> {
    kind: Backend,
    url: &'a str,
    model: Option<&'a Value>,
}

impl<'a> Endpoint<'a> {
    fn binding(binding: &'a Value) -> Result<Self> {
        let kind = match opt(binding, "kind")?.and_then(Value::as_str) {
            Some("sglang") => Backend::Sglang,
            Some("chat") => Backend::Chat,
            Some("anthropic") => Backend::Anthropic,
            Some("responses") => Backend::Responses,
            _ => Backend::Other,
        };
        Ok(Self { kind, url: binding.get("url").and_then(Value::as_str).unwrap_or(""), model: binding.get("model") })
    }

    fn profile(profile: &'a Value) -> Result<Self> {
        let mode = match opt(profile, "mode")? {
            None => Some("local-sglang"),
            Some(value) if value.is_array() || value.is_object() => return Err(Error::invalid("model mode must be text")),
            Some(value) => value.as_str(),
        };
        let (kind, default) = match mode {
            Some("local-sglang" | "remote") => (Backend::Sglang, ""),
            Some("openai-chat") => (Backend::Chat, ""),
            Some("anthropic") => (Backend::Anthropic, "https://api.anthropic.com"),
            Some("responses") => (Backend::Responses, "https://api.openai.com/v1"),
            _ => (Backend::Other, ""),
        };
        let url = profile.get("url").map(|value| value.as_str().unwrap_or("")).unwrap_or(default);
        Ok(Self { kind, url, model: profile.get("model") })
    }

    fn serves(&self, requested: &Self) -> bool {
        self.url.trim_end_matches('/') == requested.url.trim_end_matches('/') &&
            (!matches!(requested.kind, Backend::Chat | Backend::Anthropic | Backend::Responses)
            || (self.kind == requested.kind && same(self.model.unwrap_or(&Value::Null), requested.model.unwrap_or(&Value::Null))))
    }
}

fn cache_estimate_member(member: &Value, ranks: usize, binding_root: BindingRoot, root: Option<&str>, fraction: &dyn Fn() -> Result<f64>) -> Result<RankCharge> {
    let applied = applied_of(member)?;
    cache_per_rank(&cache_applied_demand(&applied, binding_root, root, fraction)?, ranks)
}

/// One line of a daemon frame on stdout.
pub fn stdout_line(line: &str) -> Result<()> {
    let line = format!("{line}\n");
    let mut bytes = line.as_bytes();
    while !bytes.is_empty() {
        let count = unsafe { libc::write(libc::STDOUT_FILENO, bytes.as_ptr().cast(), bytes.len()) };
        if count < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted { continue; }
            return Err(error.into());
        }
        bytes = &bytes[count as usize..];
    }
    Ok(())
}

const CONTEXT_FRACTION: f64 = 0.85;
const CACHE_DEFAULT_C_HI: i64 = 64000;
const CACHE_FOLD_SHARE: f64 = 0.75;
const CACHE_TRACE_TAIL_BYTES: u64 = 32768;

fn cache_fraction(value: &Value, key: &str, low: f64, high: f64, open_low: bool) -> Result<f64> {
    let number = (!value.is_boolean()).then(|| edge::finite(value)).transpose()?;
    match number {
        Some(n) if n.is_finite() && n <= high && n >= low && !(open_low && n == low) => Ok(n),
        _ => Err(Error::control(format!(
            "models entry cache.{key} must be a number in {}{low}, {high}]",
            if open_low { '(' } else { '[' }
        ))),
    }
}

#[derive(PartialEq)]
struct CacheProfile {
    enabled: bool,
    share: f64,
    buffer: f64,
    context_fraction: f64,
    tails_per_agent: Option<i64>,
    tokens_per_rank: Option<Option<i64>>,
    prefix_tails_per_rank: Option<Option<i64>>,
}

impl Default for CacheProfile {
    fn default() -> Self {
        Self { enabled: true, share: 1.0, buffer: 0.10, context_fraction: CONTEXT_FRACTION,
            tails_per_agent: Some(2), tokens_per_rank: None, prefix_tails_per_rank: None }
    }
}

fn cache_parse(value: &Value) -> Result<CacheProfile> {
    let Some(given) = value.as_object() else {
        return Err(Error::control("models entry cache must be a mapping"));
    };
    const KEYS: [&str; 7] = ["enabled", "share", "buffer", "contextFraction", "tailsPerAgent", "tokensPerRank", "prefixTailsPerRank"];
    let mut unknown: Vec<&str> = given.keys().map(String::as_str).filter(|k| !KEYS.contains(k)).collect();
    if !unknown.is_empty() {
        unknown.sort_unstable();
        return Err(Error::control(format!("unknown models entry cache settings: {}", unknown.join(","))));
    }
    let defaults = CacheProfile::default();
    let fraction = |key, low, high, open, default| match given.get(key) {
        Some(value) => cache_fraction(value, key, low, high, open),
        None => Ok(default),
    };
    let count = |key, low, word| given.get(key).map(|value| {
        if value.is_null() { return Ok(None); }
        edge::whole(value).ok().filter(|n| *n >= low).map(Some)
            .ok_or_else(|| Error::control(format!("models entry cache.{key} must be a {word} integer")))
    }).transpose();
    Ok(CacheProfile {
        enabled: given.get("enabled").map(|v| v.as_bool()
            .ok_or_else(|| Error::control("models entry cache.enabled must be true or false"))).transpose()?.unwrap_or(defaults.enabled),
        share: fraction("share", 0.0, 1.0, true, defaults.share)?,
        buffer: fraction("buffer", 0.0, 0.9, false, defaults.buffer)?,
        context_fraction: fraction("contextFraction", 0.0, 1.0, true, defaults.context_fraction)?,
        tails_per_agent: count("tailsPerAgent", 0, "nonnegative")?.unwrap_or(defaults.tails_per_agent),
        tokens_per_rank: count("tokensPerRank", 1, "positive")?,
        prefix_tails_per_rank: count("prefixTailsPerRank", 1, "positive")?,
    })
}

/// Tokens one agent is expected to hold: `c_hi`, or 75% of the window when that is lower.
fn cache_expected(c_hi: Option<i64>, max_prompt: Option<i64>, fraction: f64) -> Result<i64> {
    let c_hi = c_hi.filter(|n| *n > 0).unwrap_or(CACHE_DEFAULT_C_HI);
    let fold = match max_prompt.filter(|n| *n > 0) {
        Some(window) => c_hi.min((CACHE_FOLD_SHARE * window as f64).floor() as i64),
        None => c_hi,
    };
    let product = fraction * fold as f64;
    if !product.is_finite() {
        return Err(Error::invalid("expected cache size is not finite"));
    }
    Ok(product.trunc() as i64)
}

fn cache_settings(config: &Value, url: &str) -> Result<CacheProfile> {
    let url = url.trim_end_matches('/');
    let mut found = Vec::new();
    if let Some(models) = object_of(config, "models")? {
        for profile in models.values() {
            if !profile.is_object() { continue; }
            let endpoint = Endpoint::profile(profile)?;
            if endpoint.kind != Backend::Sglang || endpoint.url.trim_end_matches('/') != url { continue; }
            let cache = g(profile, "cache")?;
            if cache.is_null() { continue; }
            found.push(cache_parse(cache)?);
        }
    }
    if found.iter().any(|item| item != &found[0]) {
        return Err(Error::control("models sharing an endpoint url need one cache setting"));
    }
    Ok(found.into_iter().next().unwrap_or_default())
}

fn cache_applied_demand(applied: &Value, binding_root: BindingRoot, root: Option<&str>, fraction: &dyn Fn() -> Result<f64>)
    -> Result<Vec<(String, (i64, i64))>>
{
    let empty = empty();
    let default = opt(applied, "model")?.unwrap_or(&empty);
    let models = object_of(applied, "models")?;
    let mut positions = HashMap::<String, usize>::new();
    let mut out = Vec::<(String, (i64, i64))>::new();
    for agent in applied.get("instances").and_then(Value::as_array).into_iter().flatten() {
        let name = match opt(agent, "model")? {
            None => std::borrow::Cow::Borrowed("default"),
            Some(Value::Null) => continue,
            Some(Value::String(name)) => std::borrow::Cow::Borrowed(name.as_str()),
            Some(other) => std::borrow::Cow::Owned(edge::whole(other)?.to_string()),
        };
        let binding = models.and_then(|models| models.get(name.as_ref())).or_else(|| (name == "default").then_some(default));
        let Some(binding) = binding.filter(|b| !b.is_null()) else { continue };
        let Some(rank) = g(agent, "rank")?.as_i64() else { continue };
        if binding_root(binding)?.as_deref() != root { continue; }
        let props = opt(agent, "props")?;
        let c_hi = props.map(|p| g(p, "c_hi")).transpose()?.unwrap_or(&Value::Null);
        let need = cache_expected(edge::whole(c_hi).ok(), edge::whole(g(agent, "max_prompt")?).ok(), fraction()?)?;
        let id = edge::id_text(g(agent, "id")?)?;
        let index = *positions.entry(id).or_insert_with(|| {
            out.push((String::new(), (0, 0)));
            out.len() - 1
        });
        out[index].1 = (rank, need);
    }
    for (id, index) in positions { out[index].0 = id; }
    Ok(out)
}

fn cache_per_rank(demand: &[(String, (i64, i64))], ranks: usize) -> Result<RankCharge> {
    let (mut tokens, mut agents) = (vec![0i64; ranks], vec![0i64; ranks]);
    for &(_, (rank, need)) in demand {
        if (0..ranks as i64).contains(&rank) {
            let at = rank as usize;
            tokens[at] = tokens[at].checked_add(need).ok_or_else(|| Error::other("cache token count overflowed"))?;
            agents[at] = agents[at].checked_add(1).ok_or_else(|| Error::other("cache agent count overflowed"))?;
        }
    }
    Ok(RankCharge { rank_tokens: tokens, rank_agents: agents })
}

fn cache_live_reservations(registry: &Value, now: f64) -> Result<Vec<(&str, &Value)>> {
    let mut out = Vec::new();
    let Some(reservations) = object_of(registry, "reservations")? else { return Ok(out) };
    for (uid, reservation) in reservations {
        let until = number_or(reservation, "until", 0.0)?;
        if until > now && system::alive(opt(reservation, "starter")?) {
            out.push((uid.as_str(), reservation));
        }
    }
    Ok(out)
}

fn cache_load(registry: &Value, ranks: usize, now: f64, work: Option<&Path>,
              members: &Map<String, Value>, estimate: &dyn Fn(&Value) -> Result<RankCharge>) -> Result<RankCharge>
{
    let (mut tokens, mut agents) = (vec![0i64; ranks], vec![0i64; ranks]);
    let own = work.map(resolve).transpose()?.as_deref().map(path_str);
    let reservations = cache_live_reservations(registry, now)?;
    let entries = members.values().chain(reservations.into_iter()
        .filter(|(uid, _)| !members.contains_key(*uid)).map(|(_, record)| record));
    for entry in entries {
        if let (Some(own), Some(Value::String(work))) = (&own, opt(&entry, "work")?) {
            if work == own { continue; }
        }
        let charge = if g(entry, "rank_tokens")?.is_null() { Some(estimate(entry)?) } else { None };
        let (charged, counted) = cache_charged(entry, ranks, charge)?;
        for rank in 0..ranks {
            tokens[rank] = tokens[rank].checked_add(charged[rank]).ok_or_else(|| Error::other("cache token count overflowed"))?;
            agents[rank] = agents[rank].checked_add(counted[rank]).ok_or_else(|| Error::other("cache agent count overflowed"))?;
        }
    }
    Ok(RankCharge { rank_tokens: tokens, rank_agents: agents })
}

fn cache_charged(entry: &Value, ranks: usize, charge: Option<RankCharge>) -> Result<(Vec<i64>, Vec<i64>)> {
    let padded = |key: &str| -> Result<Vec<i64>> {
        let mut out = Vec::new();
        if let Some(value) = opt(entry, key)? {
            if let Some(items) = value.as_array() {
                for item in items.iter().take(ranks) {
                    out.push(edge::whole(item).unwrap_or(0));
                }
            }
        }
        out.resize(ranks, 0);
        Ok(out)
    };
    let (mut tokens, agents) = match charge {
        Some(charge) => (charge.rank_tokens, charge.rank_agents),
        None => (padded("rank_tokens")?, padded("rank_agents")?),
    };
    if let Some(seen) = opt(entry, "observed_rank_tokens")? {
        for (rank, token) in tokens.iter_mut().enumerate() {
            let sample = match seen {
                Value::Array(items) => items.get(rank),
                Value::Object(map) => map.get(&rank.to_string()).or_else(|| map.get(&format!("\u{1}{rank}"))),
                _ => None,
            };
            if let Some(sample) = sample.and_then(|value| edge::whole(value).ok()) {
                *token = (*token).max(sample);
            }
        }
    }
    Ok((tokens, agents))
}

fn cache_last_prompt(trace: &Path) -> Result<Option<i64>> {
    use std::io::{Read, Seek, SeekFrom};
    let tail = (|| -> std::io::Result<Vec<u8>> {
        let mut file = fs::File::open(trace)?;
        let size = file.seek(SeekFrom::End(0))?;
        file.seek(SeekFrom::Start(size.saturating_sub(CACHE_TRACE_TAIL_BYTES)))?;
        let mut tail = Vec::new();
        file.read_to_end(&mut tail)?;
        kfs::close_file(file).map_err(|e| std::io::Error::from_raw_os_error(e.errno.unwrap_or(libc::EIO)))?;
        Ok(tail)
    })();
    let Ok(tail) = tail else { return Ok(None) };
    let lines: Vec<&[u8]> = tail.split(|b| *b == b'\n' || *b == b'\r').collect();
    for line in lines.into_iter().rev() {
        const NEEDLE: &[u8] = b"\"prompt_tokens\"";
        if !line.windows(NEEDLE.len()).any(|window| window == NEEDLE) { continue; }
        let Ok(event) = serde_json::from_slice::<Value>(line) else { continue };
        let Some(event) = event.as_object() else { continue };
        let kind = event.get("t").and_then(Value::as_str);
        let tokens = event.get("prompt_tokens");
        let tag = event.get("tag").and_then(Value::as_str);
        if matches!(kind, Some("render" | "generate")) && tag != Some("summary") {
            if let Some(tokens) = tokens.and_then(|value| edge::whole(value).ok()) {
                return Ok(Some(tokens));
            }
        }
    }
    Ok(None)
}

fn cache_observe(work: &Path, ranks: usize, binding_root: BindingRoot, root: Option<&str>)
    -> Result<Option<Vec<i64>>>
{
    let Some(applied) = kfs::read::<serde_json::Value>(&work.join("runtime/affordance.json"))? else { return Ok(None) };
    if !applied.is_object() { return Ok(None); }
    let demand = cache_applied_demand(&applied, binding_root, root, &|| Ok(CONTEXT_FRACTION))?;
    let mut tokens = vec![0i64; ranks];
    let dirs = multiplet_kernel::run_layout::Dirs::of(work);
    for (agent, (rank, _)) in demand {
        let Some(held) = cache_last_prompt(&work.join(dirs.get(&agent)).join("trace.jsonl"))? else { continue };
        if held != 0 && (0..ranks as i64).contains(&rank) {
            let at = rank as usize;
            tokens[at] = tokens[at].checked_add(held).ok_or_else(|| Error::other("cache token count overflowed"))?;
        }
    }
    Ok(Some(tokens))
}

fn applied_of(member: &Value) -> Result<Value> {
    let work = g(member, "work")?;
    if let Value::String(work) = work {
        if let Some(applied) = kfs::read::<serde_json::Value>(&Path::new(work).join("runtime/affordance.json"))? {
            if applied.is_object() { return Ok(applied); }
        }
    }
    Ok(empty())
}

fn empty() -> Value { Value::Object(Map::new()) }

fn opt<'a>(value: &'a Value, key: &str) -> Result<Option<&'a Value>> {
    Ok(value.as_object().ok_or_else(|| Error::invalid(format!("expected an object for {key}")))?.get(key))
}

fn g<'a>(value: &'a Value, key: &str) -> Result<&'a Value> {
    Ok(opt(value, key)?.unwrap_or(&Value::Null))
}

fn object_of<'a>(value: &'a Value, key: &str) -> Result<Option<&'a Map<String, Value>>> {
    match opt(value, key)? {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(map)) => Ok(Some(map)),
        Some(_) => Err(Error::invalid(format!("{key} must be an object"))),
    }
}

fn whole_field(value: &Value, key: &str) -> Result<i64> {
    edge::whole(g(value, key)?).map_err(|_| Error::invalid(format!("{key} must be an integer")))
}

fn number_or(value: &Value, key: &str, default: f64) -> Result<f64> {
    match opt(value, key)? {
        None => Ok(default),
        Some(found) => edge::finite(found).map_err(|_| Error::invalid(format!("{key} must be a number"))),
    }
}

fn text_of(value: Option<&Value>) -> String {
    value.and_then(Value::as_str).unwrap_or("").to_owned()
}


fn path_str(path: &Path) -> String { multiplet_disk::exports::text::fsdecode(kfs::normalize(path).as_os_str()) }

fn show(value: &Value) -> String {
    value.as_str().map(str::to_owned).unwrap_or_else(|| value.to_string())
}



fn take_live_members(registry: &mut Value, now: f64) -> Result<Map<String, Value>> {
    let map = registry.as_object_mut().ok_or_else(|| Error::invalid("expected an object for members"))?;
    let mut live = Map::new();
    if let Some(members) = map.get_mut("members") {
        let rows = match members.take() {
            Value::Null => return Ok(live),
            Value::Object(rows) => rows,
            _ => return Err(Error::invalid("members must be an object")),
        };
        for (uid, member) in rows {
            if member_live(&member, now)? { live.insert(uid, member); }
        }
    }
    Ok(live)
}

/// Absolute path, symbolic links followed, `..` applied after them. A missing tail is kept.
fn resolve(path: &Path) -> Result<PathBuf> {
    use std::path::Component;
    let absolute = if path.is_absolute() { path.to_path_buf() } else { std::env::current_dir()?.join(path) };
    enum Part { Name(std::ffi::OsString), Resolved(PathBuf) }
    let mut pending: Vec<Part> = absolute.components().rev().filter_map(|c| match c {
        Component::Normal(name) => Some(Part::Name(name.to_os_string())),
        Component::ParentDir => Some(Part::Name("..".into())),
        _ => None,
    }).collect();
    let mut out = PathBuf::from("/");
    let mut seen = HashMap::<PathBuf, Option<PathBuf>>::new();
    while let Some(part) = pending.pop() {
        let part = match part {
            Part::Resolved(link) => { seen.insert(link, Some(out.clone())); continue; }
            Part::Name(part) => part,
        };
        if part == ".." { out.pop(); continue; }
        let candidate = out.join(&part);
        if part.as_encoded_bytes().contains(&0) {
            return Err(Error::invalid("path contains an embedded null"));
        }
        match fs::read_link(&candidate) {
            Ok(target) => {
                if let Some(resolved) = seen.get(&candidate) {
                    out = resolved.clone().unwrap_or(candidate);
                    continue;
                }
                seen.insert(candidate.clone(), None);
                pending.push(Part::Resolved(candidate));
                if target.is_absolute() { out = PathBuf::from("/"); }
                for component in target.components().rev() {
                    match component {
                        Component::Normal(name) => pending.push(Part::Name(name.to_os_string())),
                        Component::ParentDir => pending.push(Part::Name("..".into())),
                        _ => {}
                    }
                }
            }
            _ => out = candidate,
        }
    }
    Ok(out)
}

fn io_text(error: &Error) -> String {
    match error.errno {
        Some(errno) => {
            let text = unsafe { std::ffi::CStr::from_ptr(libc::strerror(errno)) }.to_string_lossy();
            text.into_owned()
        }
        None => error.message.clone(),
    }
}

pub fn spawn_detached(argv: &[String], root: &Path, log: fs::File) -> Result<i64> {
    use std::process::{Command, Stdio};
    let Some(program) = argv.first() else { return Err(Error::invalid("empty daemon command line")) };
    let mut command = Command::new(system::fsencode(program)?);
    command.args(argv[1..].iter().map(|s| system::fsencode(s)).collect::<Result<Vec<_>>>()?)
        .stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log);
    multiplet_kernel::process::child_setup(&mut command, None, true);
    crate::enforce::reap_detached();
    let child = system::spawn(&mut command)?;
    let pid = child.id() as i64;
    let mut kept = CHILDREN.lock().unwrap();
    kept.retain(|_, child| matches!(child.try_wait(), Ok(None)));
    if let Some(previous) = kept.insert(path_str(root), child) {
        crate::enforce::retain_detached(previous);
    }
    Ok(pid)
}

fn ranks_of(binding: &Value) -> i64 {
    binding.get("ranks").and_then(|n| edge::whole(n).ok()).unwrap_or(1).max(1)
}

fn registry_ranks(registry: &Value) -> Result<i64> {
    Ok(match opt(registry, "ranks")? {
        None | Some(Value::Null) => 1,
        Some(value) => edge::whole(value).unwrap_or(1).max(1),
    })
}

fn count(ranks: i64) -> Result<usize> {
    if ranks < 0 {
        return Ok(0);
    }
    usize::try_from(ranks).map_err(|_| Error::other("rank count is too large"))
}

fn positive(where_: &str) -> Error {
    Error::control(format!("{where_} must be a positive integer (concurrent model calls)"))
}

/// A positive integer cap. JSON booleans and fractional numbers are refused.
fn int(n: &Value, where_: &str) -> Result<i64> {
    if n.is_boolean() {
        return Err(positive(where_));
    }
    let n = edge::whole(n).map_err(|_| positive(where_))?;
    if n < 1 {
        return Err(positive(where_));
    }
    Ok(n)
}

fn parse_cap(value: &Value, where_: &str) -> Result<i64> {
    int(value, where_)
}

pub fn cap(config: &Value, model: Option<&Value>) -> Result<Value> {
    let endpoint = match model {
        Some(model) if model.is_object() => Endpoint::binding(model)?,
        other => Endpoint { kind: Backend::Other, url: other.and_then(Value::as_str).unwrap_or(""), model: None },
    };
    Ok(endpoint.slots(config)?.into())
}

impl Endpoint<'_> {
    fn slots(&self, config: &Value) -> Result<i64> {
        let default = opt(config, "harnessAdmission")?.map(|v| parse_cap(v, "harnessAdmission")).transpose()?.unwrap_or(DEFAULT_CAP);
        if self.url.is_empty() { return Ok(default); }
        let mut chosen = None;
        if let Some(models) = object_of(config, "models")? {
            for profile in models.values() {
                if !profile.is_object() || g(profile, "admission")?.is_null() || !Endpoint::profile(profile)?.serves(self) { continue; }
                let cap = parse_cap(&profile["admission"], "models entry admission")?;
                if chosen.is_some_and(|held| held != cap) {
                    return Err(Error::control("models sharing an endpoint url need one admission cap"));
                }
                chosen = Some(cap);
            }
        }
        Ok(chosen.unwrap_or(default))
    }
}

pub fn registry_cap(registry: &Value) -> Result<Value> {
    if registry.get("cap").is_some() { return Ok(registry["cap"].clone()); }
    Ok(Value::Null)
}

pub fn endpoint_root(config: &Value, model: &Value) -> Result<Option<PathBuf>> {
    if Endpoint::binding(model)?.kind != Backend::Sglang { return Ok(None); }
    let url = g(model, "url")?.as_str().ok_or_else(|| Error::invalid("the model url is not text"))?;
    let root = g(config, "hostRoot")?.as_str().ok_or_else(|| Error::invalid("platform has no hostRoot"))?;
    Ok(Some(url_root(Path::new(root), url)))
}

pub fn url_root(root: &Path, url: &str) -> PathBuf {
    let url = url.trim_end_matches('/');
    let key = &system::sha256_hex(url)[..24];
    kfs::normalize(&root.join("model-admission").join(key))
}

fn current_cap(registry: &Value) -> Result<(Value, Option<Value>)> {
    let (root, url) = (g(registry, "control_root")?, g(registry, "url")?);
    if !root.is_null() && !url.is_null() && url.as_str() != Some("") {
        if let Some(grant) = crate::runtime::grants_current(root, url, None)? {
            return Ok((g(&grant, "admission")?.clone(), Some(grant)));
        }
    }
    let fixed = registry_cap(registry)?;
    Ok((if fixed.is_null() { DEFAULT_CAP.into() } else { fixed }, None))
}

/// The fields published with an admission decision, in registry order.
fn published_grant(grant: Value) -> Value {
    let Value::Object(mut fields) = grant else { return Value::Null };
    let keys = ["server", "admission", "cacheShare", "state", "floor", "total"];
    Value::Object(keys.into_iter().filter_map(|key| fields.shift_remove_entry(key)).collect())
}

fn blank_process(value: &Value) -> bool {
    value.is_null() || value.as_object().is_some_and(|fields| fields.is_empty())
}

fn member_live(member: &Value, now: f64) -> Result<bool> {
    let process = g(member, "process")?;
    let pending = number_or(member, "pending_until", 0.0)?;
    Ok(if blank_process(process) {
        pending > now && system::alive(opt(member, "starter")?)
    } else {
        system::alive(Some(process))
    })
}

fn live_registry_members(registry: &Value) -> Result<Vec<(&String, &Value)>> {
    let now = wall_time();
    let mut live = Vec::new();
    for (id, member) in object_of(registry, "members")?.into_iter().flatten() {
        if member_live(member, now)? { live.push((id, member)); }
    }
    Ok(live)
}

pub fn live_members(members: &Value, now: f64) -> Result<Map<String, Value>> {
    let mut out = Map::new();
    let Some(members) = members.as_object() else {
        return Err(Error::invalid("admission members must be an object"));
    };
    for (uid, member) in members {
        if member_live(member, now)? { out.insert(uid.clone(), member.clone()); }
    }
    Ok(out)
}

pub fn rank_load(config: &Value, model: &Value, work: Option<&Path>) -> Result<Option<Vec<Value>>> {
    if g(config, "hostRoot")?.as_str().unwrap_or("").is_empty() { return Ok(None); }
    let Some(root) = endpoint_root(config, model)? else { return Ok(None) };
    let mut registry = kfs::read::<Value>(&root.join("registry.json"))?.unwrap_or_else(empty);
    let now = wall_time();
    let members = take_live_members(&mut registry, now)?;
    let ranks = count(ranks_of(model))?;
    let root = path_str(&root);
    let fraction = cache_settings(config, Endpoint::binding(model)?.url)?.context_fraction;
    let estimate = |member: &Value| cache_estimate_member(member, ranks, &|binding|
        Ok(endpoint_root(config, binding)?.map(|path| path_str(&path))), Some(&root), &|| Ok(fraction));
    let charge = cache_load(&registry, ranks, now, work, &members, &estimate)?;
    Ok(Some(charge.rank_tokens.into_iter().map(Value::from).collect()))
}

pub fn member_estimate<'a>(config: &'a Value, model: &Value)
    -> Result<impl Fn(&Value) -> Result<Value> + 'a>
{
    let root = endpoint_root(config, model)?.map(|path| path_str(&path));
    let ranks = count(ranks_of(model))?;
    let endpoint = Endpoint::binding(model)?;
    let fraction = if endpoint.kind == Backend::Sglang { cache_settings(config, endpoint.url)?.context_fraction } else { CONTEXT_FRACTION };
    Ok(move |member: &Value| {
        let charge = cache_estimate_member(member, ranks, &|binding|
            Ok(endpoint_root(config, binding)?.map(|path| path_str(&path))), root.as_deref(), &|| Ok(fraction))?;
        Ok(serde_json::to_value(charge)?)
    })
}

pub fn place_ranks(agent_ids: &[String], ranks: i64, prior: Option<&Value>, load: Option<&[Value]>, seed: &str,
                   weights: Option<&Value>) -> Result<Map<String, Value>>
{
    use sha2::{Digest, Sha256};
    let ranks = count(ranks.max(1))?;
    let mut load: Vec<i64> = match load {
        Some(given) if !given.is_empty() && given.len() == ranks => {
            given.iter().map(|value| edge::whole(value).map_err(|_| Error::invalid("rank load must be an integer"))).collect::<Result<_>>()?
        }
        _ => vec![0; ranks],
    };
    let digest = Sha256::digest(seed.as_bytes());
    let mut offset = (u64::from_be_bytes(digest[..8].try_into().unwrap()) % ranks as u64) as usize;
    let weight_of = |agent: &str| -> Result<i64> {
        match weights.and_then(|map| map.get(agent)) {
            Some(value) => edge::whole(value).map_err(|_| Error::invalid("rank weight must be an integer")),
            None => Ok(1),
        }
    };
    let mut placed = Map::new();
    if let Some(prior) = prior.and_then(Value::as_object) {
        for agent in agent_ids {
            if let Some(rank) = prior.get(agent).and_then(|value| edge::whole(value).ok()).filter(|rank| (0..ranks as i64).contains(rank)) {
                placed.insert(agent.clone(), json!(rank));
                let at = rank as usize;
                load[at] = load[at].checked_add(weight_of(agent)?).ok_or_else(|| Error::other("rank load overflowed"))?;
            }
        }
    }
    for agent in agent_ids {
        if placed.contains_key(agent) { continue; }
        let mut chosen = 0usize;
        for candidate in 1..ranks {
            let earlier = if load[candidate] == load[chosen] {
                (candidate + ranks - offset) % ranks < (chosen + ranks - offset) % ranks
            } else {
                load[candidate] < load[chosen]
            };
            if earlier { chosen = candidate; }
        }
        placed.insert(agent.clone(), json!(chosen));
        load[chosen] = load[chosen].checked_add(weight_of(agent)?).ok_or_else(|| Error::other("rank load overflowed"))?;
        offset = (chosen + 1) % ranks;
    }
    Ok(placed)
}

/// Registered fleets in admission order, with their agent and thread limits.
fn demands(members: &Map<String, Value>) -> impl Iterator<Item = Result<(&str, i64, i64)>> + '_ {
    members.iter().map(|(uid, member)| Ok((uid.as_str(), whole_field(member, "agents")?, whole_field(member, "model_threads")?)))
}

/// Integer agent-proportional shares. Never exceeds `budget` or a fleet's own agent count.
/// Every fleet receives at least one slot.
pub fn allocate<'a>(budget: i64, demands: impl IntoIterator<Item = Result<(&'a str, i64, i64)>>) -> Result<Vec<(String, i64)>> {
    struct Fleet {
        agents: i64,
        capacity: i64,
        slots: i64,
    }
    let overflow = || Error::other("admission count overflowed");
    let mut fleets = Vec::new();
    let mut capacity = 0i64;
    for demand in demands {
        let (uid, agents, threads) = demand?;
        let limit = threads.min(agents);
        capacity = capacity.checked_add(limit).ok_or_else(overflow)?;
        fleets.push((uid, Fleet { agents, capacity: limit, slots: 1 }));
    }
    let budget = budget.min(capacity);
    if budget < fleets.len() as i64 {
        return Err(Error::control("model admission budget cannot give every managed harness a slot"));
    }
    let mut remaining = budget - fleets.len() as i64;
    while remaining > 0 {
        let eligible = fleets.iter_mut().filter(|(_, fleet)| fleet.slots < fleet.capacity);
        let mut eligible: Vec<_> = eligible.collect();
        let total = eligible.iter().try_fold(0i64, |n, (_, fleet)| n.checked_add(fleet.agents).ok_or_else(overflow))?;
        if total == 0 { break; }
        let share = |agents| remaining as f64 * agents as f64 / total as f64;
        let mut granted = 0i64;
        for (_, fleet) in &mut eligible {
            let slots = (share(fleet.agents).trunc() as i64).clamp(0, fleet.capacity - fleet.slots);
            fleet.slots += slots;
            granted = granted.checked_add(slots).ok_or_else(overflow)?;
        }
        if granted == 0 {
            eligible.sort_by(|a, b| share(b.1.agents).total_cmp(&share(a.1.agents)).then(a.0.cmp(&b.0)));
            for (_, fleet) in eligible.into_iter().take(remaining as usize) {
                fleet.slots += 1;
                granted += 1;
            }
        }
        remaining -= granted;
    }
    Ok(fleets.into_iter().map(|(uid, fleet)| (uid.to_owned(), fleet.slots)).collect())
}

/// Give a running run the cap just recorded at `path` (`<work>/agents/model_inflight`):
/// contract 9 takes it over the run's control socket. A run not running takes it at its
/// launch, from the deployment.
fn apply_cap(path: &Path, cap: i64) -> Result<()> {
    let Some(work) = path.parent().and_then(Path::parent) else { return Ok(()) };
    let socket = work.join(multiplet_kernel::affordance_control::SOCKET);
    match multiplet_kernel::affordance_control::set_model_limit(&socket, cap) {
        Err(error) if !multiplet_kernel::affordance_control::not_running(&error) => {
            Err(Error::control(format!("model limit {cap} for {}: {}", work.display(), error.message)))
        }
        _ => Ok(()),
    }
}

pub fn write_caps(members: &Map<String, Value>, assignments: &[(String, i64)], wait_for: Option<&str>)
    -> Result<BTreeMap<String, String>>
{
    let owns = |member: &Value| -> Result<bool> {
        let work = PathBuf::from(g(member, "work")?.as_str().unwrap_or(""));
        let held = crate::harness_record::read(&work)?;
        let registration = g(member, "registration")?;
        let owns_registration = match held.admission {
            Some(owner) => registration.as_str() == Some(owner.registration.as_str()),
            None => registration.is_null(),
        };
        if !owns_registration { return Ok(false); }
        let process = g(member, "process")?;
        Ok(blank_process(process) || held.process.is_some_and(|running| system::same_process(&running, process)))
    };
    let revoked = |member: &Value| -> Result<bool> {
        let permission = g(member, "permission")?;
        if permission.is_null() { return Ok(false); }
        let workspace = g(permission, "workspace")?.as_str().unwrap_or("");
        let snapshot = match multiplet_meter::authority::read(Path::new(workspace)).map_err(Error::from) {
            Ok(snapshot) => snapshot,
            Err(error) if error.is_os() || error.kind == crate::Kind::Invalid || error.is_control() => return Ok(true),
            Err(error) => return Err(error),
        };
        Ok(match snapshot {
            None => true,
            Some(snapshot) => !same(&snapshot.epoch.into(), g(permission, "epoch")?)
                || match (snapshot.layout_digest.as_deref(), g(permission, "layout_digest")?) {
                    (Some(digest), field) => field.as_str() != Some(digest),
                    (None, field) => !field.is_null(),
                },
        })
    };
    let mut failed = BTreeMap::new();
    let mut targets = Vec::with_capacity(assignments.len());
    for (uid, assigned) in assignments {
        let member = members.get(uid).ok_or_else(|| Error::invalid(format!("unknown fleet {uid}")))?;
        let extra = opt(member, "static")?.filter(|v| !v.is_null()).map(edge::whole).transpose()?.unwrap_or(0);
        let target = assigned.checked_add(extra).ok_or_else(|| Error::other("admission count overflowed"))?;
        let path = Path::new(g(member, "cap")?.as_str().unwrap_or(""));
        targets.push((uid.as_str(), member, path, target));
    }
    let observed: Vec<_> = targets.iter().map(|(_, _, path, _)|
        kfs::read_text(path).ok().and_then(|text| text.trim().parse::<i64>().ok())).collect();
    let mut changed = Vec::new();
    for ((uid, member, path, target), held) in targets.into_iter().zip(observed) {
        if held != Some(target) || (held != Some(0) && revoked(member)?) {
            changed.push((uid, member, path, held, target));
        }
    }
    changed.sort_by_key(|(_, _, _, held, target)| i128::from(*target) - i128::from(held.unwrap_or(0)));
    for (uid, member, path, held, cap) in changed {
        let permission = g(member, "permission")?;
        let blocking = wait_for == Some(uid);
        let outcome = (|| -> Result<()> {
            if permission.is_null() { kfs::atomic_json(path, &cap)?; return apply_cap(path, cap); }
            let admitted = (|| -> Result<()> {
                let _effect = harness_effect(g(member, "work")?.as_str().unwrap_or(""), permission, blocking)?;
                if owns(member)? { kfs::atomic_json(path, &cap)?; apply_cap(path, cap)?; }
                Ok(())
            })();
            match admitted {
                Err(error) if error.is_control() => {
                    if held != Some(0) {
                        let _gate = admission_gate(g(member, "work")?.as_str().unwrap_or(""), blocking)?;
                        if owns(member)? {
                            kfs::atomic_json(path, &json!(0))?;
                            std::io::stderr().write_all(format!("{}\n", json!({"at": wall_time(), "reason": "cap-refused", "fleet": uid, "error": error.message})).as_bytes())?;
                        }
                    }
                    Ok(())
                }
                other => other,
            }
        })();
        match outcome {
            Ok(()) => {}
            Err(error) if error.kind == crate::Kind::Busy => continue,
            Err(error) if error.is_os() => {
                let text = io_text(&error);
                failed.insert(uid.to_string(), text.clone());
                std::io::stderr().write_all(format!("{}\n", json!({"at": wall_time(), "reason": "cap-write-failed", "fleet": uid, "error": text})).as_bytes())?;
            }
            Err(error) => return Err(error),
        }
    }
    Ok(failed)
}

struct ManagedEndpoint<'a> {
    root: PathBuf,
    binding: &'a Value,
    agents: i64,
    static_slots: i64,
}

fn managed<'a>(config: &Value, applied: &'a Value) -> Result<Option<ManagedEndpoint<'a>>> {
    let default = g(applied, "model")?;
    let bindings = object_of(applied, "models")?;
    let mut users: Vec<(String, i64)> = Vec::new();
    // The deployment's instances (`agents` before contract 9).
    let agents = g(applied, "instances")?;
    let agents = agents.as_array().ok_or_else(|| Error::invalid("applied instances must be a list"))?;
    for agent in agents {
        let name = match opt(agent, "model")? {
            None => "default".to_string(),
            Some(Value::Null) => continue,
            Some(Value::String(text)) => text.clone(),
            Some(other) if other.is_object() || other.is_array() => {
                return Err(Error::invalid("an agent model name must be text"));
            }
            Some(other) => show(other),
        };
        match users.iter_mut().find(|(existing, _)| existing == &name) {
            Some(user) => user.1 += 1,
            None => users.push((name, 1)),
        }
    }
    let mut managed: Option<ManagedEndpoint> = None;
    let mut others: Vec<(Value, &Value, i64)> = Vec::new();
    for (name, count) in &users {
        let Some(binding) = bindings.and_then(|models| models.get(name)).or_else(|| (name == "default").then_some(default)).filter(|binding| !binding.is_null()) else {
            return Err(Error::control(format!("no model binding {name} for the fleet's agents")));
        };
        if let Some(root) = endpoint_root(config, binding)? {
            if let Some(endpoint) = &mut managed {
                if endpoint.root != root {
                    return Err(Error::control("a fleet can use at most one managed SGLang endpoint"));
                }
                endpoint.agents += count;
            } else {
                managed = Some(ManagedEndpoint {
                    root, binding,
                    agents: *count, static_slots: 0,
                });
            }
        } else {
            let key = json!([g(binding, "kind")?, text_of(opt(binding, "url")?).trim_end_matches('/'), g(binding, "model")?]);
            match others.iter_mut().find(|(existing, _, _)| same(existing, &key)) {
                Some(other) => other.2 += count,
                None => others.push((key, binding, *count)),
            }
        }
    }
    let Some(mut managed) = managed else { return Ok(None) };
    for (_, binding, count) in &others {
        let cap = Endpoint::binding(binding)?.slots(config)?;
        managed.static_slots += (*count).min(cap);
    }
    Ok(Some(managed))
}

pub fn prepare(uid: &str, work: &Path, config: &Value, applied: &Value, process: Option<&Value>,
               permission: Option<&Value>) -> Result<Option<Value>>
{
    let Some(endpoint) = managed(config, applied)? else { return Ok(None) };
    Ok(Some(register(&endpoint, uid, work, config, applied, process, permission)?.into()))
}

fn register(endpoint: &ManagedEndpoint, uid: &str, work: &Path, config: &Value, applied: &Value,
            process: Option<&Value>, permission: Option<&Value>) -> Result<i64> {
    let root = &endpoint.root;
    let fixed = Endpoint::binding(endpoint.binding)?.slots(config)?;
    let ranks = ranks_of(endpoint.binding);
    let binding_url = g(endpoint.binding, "url")?.as_str().ok_or_else(|| Error::invalid("the model url is not text"))?;
    let url = binding_url.trim_end_matches('/');
    let permission = permission.filter(|value| !value.is_null());
    let (failed, assignments) = kfs::locked(&root.join("registry.lock"))?.run(|| -> Result<_> {
        let mut registry = kfs::read::<Value>(&root.join("registry.json"))?.unwrap_or_else(empty);
        let mut members = take_live_members(&mut registry, wall_time())?;
        if !members.is_empty() {
            let endpoint = registry_cap(&registry)?;
            if !(same(g(&registry, "url")?, &json!(url)) && same(g(&registry, "ranks")?, &json!(ranks)) && same(&endpoint, &fixed.into())) {
                return Err(Error::control(format!(
                    "managed harnesses sharing a model endpoint require one admission cap \
                     (endpoint {}, this fleet {}): run `release-tree switch-upgrade`, which reloads admission",
                    show(&endpoint), fixed)));
            }
        }
        let registration = registration_token()?;
        let mut member = Map::new();
        member.insert("work".into(), json!(path_str(&resolve(work)?)));
        member.insert("cap".into(), json!(path_str(&resolve(&work.join("agents/model_inflight"))?)));
        member.insert("agents".into(), json!(endpoint.agents));
        member.insert("model_threads".into(), g(applied, "model_threads")?.clone());
        member.insert("process".into(), process.cloned().unwrap_or(Value::Null));
        member.insert("starter".into(), system::identity_value(std::process::id() as i64));
        member.insert("pending_until".into(), json!(wall_time() + 150.0));
        member.insert("permission".into(), permission.cloned().unwrap_or(Value::Null));
        member.insert("registration".into(), json!(registration.clone()));
        if endpoint.static_slots != 0 { member.insert("static".into(), json!(endpoint.static_slots)); }
        let settings = cache_settings(config, binding_url)?;
        let binding_root = |binding: &Value| Ok(endpoint_root(config, binding)?.map(|path| path_str(&path)));
        let demand = cache_applied_demand(applied, &binding_root, Some(&path_str(root)), &|| Ok(settings.context_fraction))?;
        let charge = cache_per_rank(&demand, count(ranks)?)?;
        member.insert("rank_agents".into(), json!(charge.rank_agents));
        member.insert("rank_tokens".into(), json!(charge.rank_tokens));
        members.insert(uid.to_string(), Value::Object(member));
        if let Some(reservations) = registry.get_mut("reservations") {
            match reservations {
                Value::Object(reservations) => { reservations.shift_remove(uid); }
                _ => return Err(Error::invalid("admission reservations must be an object")),
            }
        }
        let registry_map = registry.as_object_mut().ok_or_else(|| Error::invalid("the registry is not an object"))?;
        registry_map.insert("control_root".into(), g(config, "controlRoot")?.clone());
        let grant = if url.is_empty() { None } else {
            crate::grants::effective(&crate::grants::stored(g(config, "controlRoot")?.as_str())?, url, wall_time())
        };
        let limit = match &grant { Some(grant) => whole_field(grant, "admission")?, None => fixed };
        let fleets = members.len() as i64;
        if grant.is_none() && fleets > limit {
            return Err(Error::control("more managed harnesses than the endpoint admission cap"));
        }
        let assignments = allocate(limit.max(fleets), demands(&members))?;
        {
            let _effect = match permission {
                Some(permission) => Some(harness_effect(&path_str(work), permission, true)?),
                None => None,
            };
            let owner = crate::harness_record::Admission { root: root.clone(), uid: uid.to_owned(), registration: registration.clone() };
            crate::harness_record::update(work, |held| held.admission = Some(owner))?;
        }
        let failed = write_caps(&members, &assignments, Some(uid))?;
        registry_map.insert("url".into(), json!(url));
        registry_map.insert("ranks".into(), json!(ranks));
        registry_map.insert("cap".into(), fixed.into());
        registry_map.insert("members".into(), Value::Object(members));
        let assigned: i64 = assignments.iter().map(|(_, slots)| slots).sum();
        registry_map.insert("assigned_limit".into(), json!(assigned));
        kfs::atomic_json(&root.join("registry.json"), &registry)?;
        Ok((failed, assignments))
    })?;
    if let Some(error) = failed.get(uid) {
        return Err(Error::control(format!("cannot write this fleet's model admission cap: {error}")));
    }
    let (_, slots) = assignments.iter().find(|(fleet, _)| fleet == uid)
        .ok_or_else(|| Error::invalid(format!("unknown fleet {uid}")))?;
    slots.checked_add(endpoint.static_slots).ok_or_else(|| Error::other("admission count overflowed"))
}

pub fn activate(uid: &str, work: &Path, config: &Value, applied: &Value, process: Option<&Value>,
                permission: Option<&Value>) -> Result<()>
{
    let Some(endpoint) = managed(config, applied)? else { return Ok(()) };
    register(&endpoint, uid, work, config, applied, process, permission)?;
    kfs::locked(&endpoint.root.join("registry.lock"))?.run(|| spawn(&endpoint.root))
}


fn controller_log_tail(path: &Path) -> Result<String> {
    use std::io::Read;
    let mut file = fs::File::open(path).map_err(|e| multiplet_kernel::Error::os(&e, Some(path)))?;
    let mut bytes = Vec::new();
    let result = file.read_to_end(&mut bytes);
    kfs::close_file(file)?;
    if let Err(error) = result {
        if error.kind() != std::io::ErrorKind::WouldBlock { return Err(error.into()); }
        if bytes.is_empty() { return Err(Error::invalid("admission log is empty")); }
    }
    Ok(String::from_utf8_lossy(&bytes[bytes.len().saturating_sub(2000)..]).into_owned())
}

pub fn started(root: &Path, since: f64, timeout: f64) -> Result<Value> {
    let deadline = multiplet_kernel::clock::monotonic() + timeout;
    loop {
        let state = kfs::read::<serde_json::Value>(&root.join("state.json"))?.unwrap_or_else(empty);
        if let Ok(at) = edge::finite(g(&state, "at")?) {
            if at >= since && g(&state, "idle")? != &json!(true) { return Ok(state); }
        }
        let identity = kfs::read::<serde_json::Value>(&root.join("process.json"))?;
        let identity = identity.as_ref().filter(|value| !value.is_null());
        if !system::alive(identity) || multiplet_kernel::clock::monotonic() >= deadline {
            let log = match controller_log_tail(&root.join("controller.log")) {
                Ok(log) => log,
                Err(error) if error.is_os() => String::new(),
                Err(error) => return Err(error),
            };
            let what = if !system::alive(identity) {
                "exited".to_string()
            } else {
                format!("completed no pass in {timeout:.0} s")
            };
            let pid = identity.and_then(|value| value.get("pid")).unwrap_or(&Value::Null);
            return Err(Error::control(format!(
                "admission daemon {} at {} {what}; its log ends:\n{log}", show(pid), path_str(root)
            )));
        }
        sleep_seconds(0.1)?;
    }
}

pub fn spawn(root: &Path) -> Result<()> {
    spawn_with(root, |log| spawn_detached(&crate::runtime::daemon_argv(root), root, log))
}

pub(crate) fn spawn_with(root: &Path, start: impl FnOnce(fs::File) -> Result<i64>) -> Result<()> {
    let identity = kfs::read::<serde_json::Value>(&root.join("process.json"))?;
    if system::alive(identity.as_ref().filter(|value| !value.is_null())) { return Ok(()); }
    let log = fs::OpenOptions::new().append(true).create(true).open(root.join("controller.log"))
        .map_err(|e| multiplet_kernel::Error::os(&e, Some(&root.join("controller.log"))))?;
    let pid = start(log)?;
    Ok(kfs::atomic_json(&root.join("process.json"), &multiplet_kernel::process::Identity::of(pid))?)
}

pub fn unregister(work: &Path, process: Option<&Value>) -> Result<()> {
    let Some(owner) = crate::harness_record::read(work)?.admission else {
        return Ok(());
    };
    let root = owner.root;
    kfs::locked(&root.join("registry.lock"))?.run(|| -> Result<_> {
        let mut registry = kfs::read::<Value>(&root.join("registry.json"))?.unwrap_or_else(empty);
        let uid = owner.uid;
        let Some(member) = object_of(&registry, "members")?.and_then(|members| members.get(&uid)) else { return Ok(()) };
        if member.is_object()
            && g(member, "work")?.as_str() == Some(path_str(&resolve(work)?).as_str())
            && same(g(member, "process")?, process.unwrap_or(&Value::Null))
        {
            if let Some(members) = registry.get_mut("members").and_then(Value::as_object_mut) {
                members.shift_remove(&uid);
            }
            kfs::atomic_json(&root.join("registry.json"), &registry)?;
        }
        Ok(())
    })
}

/// A fresh registration: 16 random bytes as a version-4 UUID in hex.
fn registration_token() -> Result<String> {
    let mut bytes = [0u8; 16];
    let mut filled = 0;
    while filled < bytes.len() {
        let n = unsafe { libc::getrandom(bytes[filled..].as_mut_ptr().cast(), bytes.len() - filled, 0) };
        match n {
            n if n > 0 => filled += n as usize,
            _ if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted => {}
            _ => return Err(std::io::Error::last_os_error().into()),
        }
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

pub fn serve(root: &Path) -> Result<()> {
    kfs::locked(&root.join("daemon.lock"))?.run(|| serve_passes(root))
}

fn serve_passes(root: &Path) -> Result<()> {
    let mut observed_at = 0.0;
    let mut cache = None;
    let mut last = None;
    loop {
        let observing = multiplet_kernel::clock::monotonic() - observed_at >= multiplet_config::get().admission.cache_observe_s;
        if observing {
            observed_at = multiplet_kernel::clock::monotonic();
            refresh_observed(root)?;
        }
        let pass = kfs::locked(&root.join("registry.lock"))?.run(|| -> Result<_> {
            let mut current = kfs::read::<Value>(&root.join("registry.json"))?.unwrap_or_else(empty);
            let members = take_live_members(&mut current, wall_time())?;
            if members.is_empty() {
                let (limit, grant) = current_cap(&current)?;
                let mut state = Map::new();
                state.insert("at".into(), json!(wall_time()));
                state.insert("idle".into(), json!(true));
                state.insert("limit".into(), limit);
                state.insert("assigned".into(), json!(0));
                state.insert("assignments".into(), empty());
                state.insert("reason".into(), json!(if grant.is_some() { "grant" } else { "cap" }));
                state.insert("cap".into(), registry_cap(&current)?);
                if let Some(grant) = grant { state.insert("grant".into(), published_grant(grant)); }
                let state = Value::Object(state);
                kfs::atomic_json(&root.join("state.json"), &state)?;
                stdout_line(&edge::canonical_text(&state)?)?;
                kfs::atomic_json(&root.join("process.json"), &Value::Null)?;
                return Ok(None);
            }
            let (cap_now, granted) = current_cap(&current)?;
            let assignments = allocate(edge::whole(&cap_now)?.max(members.len() as i64), demands(&members))?;
            let failed = write_caps(&members, &assignments, None)?;
            let map = current.as_object_mut().ok_or_else(|| Error::invalid("the registry is not an object"))?;
            map.insert("members".into(), Value::Object(members));
            let assigned: i64 = assignments.iter().map(|(_, slots)| slots).sum();
            map.insert("assigned_limit".into(), json!(assigned));
            map.insert("grant".into(), granted.map(published_grant).unwrap_or(Value::Null));
            for stale in ["policy", "dial", "dial_at"] { map.shift_remove(stale); }
            kfs::atomic_json(&root.join("registry.json"), &current)?;
            Ok(Some((current, cap_now, assignments, failed)))
        })?;
        let Some((mut registry, limit, assignments, failed)) = pass else { return Ok(()) };
        if observing || cache.is_none() {
            cache = Some(cache_state(&registry, edge::object(&registry["members"])?)?);
        }
        let assigned: i64 = assignments.iter().map(|(_, slots)| slots).sum();
        let mut frame = Map::new();
        frame.insert("at".into(), Value::Null);
        frame.insert("limit".into(), limit.clone());
        frame.insert("assigned".into(), json!(assigned));
        frame.insert("assignments".into(), Value::Object(assignments.into_iter().map(|(uid, slots)| (uid, slots.into())).collect()));
        let grant = registry["grant"].take();
        frame.insert("reason".into(), json!(if grant.is_null() { "cap" } else { "grant" }));
        frame.insert("cap".into(), registry_cap(&registry)?);
        if !grant.is_null() { frame.insert("grant".into(), grant); }
        if !failed.is_empty() {
            let uids: Vec<_> = failed.keys().collect();
            frame.insert("failed".into(), json!(uids));
        }
        if let Some(cache) = cache.as_ref().and_then(Value::as_object) {
            for (key, value) in cache { frame.insert(key.clone(), value.clone()); }
        }
        let mut frame = Value::Object(frame);
        if !last.as_ref().is_some_and(|previous| same(previous, &frame)) {
            frame["at"] = json!(wall_time());
            kfs::atomic_json(&root.join("state.json"), &frame)?;
            stdout_line(&edge::canonical_text(&frame)?)?;
            frame["at"] = Value::Null;
            last = Some(frame);
        }
        let deadline = multiplet_kernel::clock::monotonic() + multiplet_config::get().admission.period_s;
        loop {
            let left = deadline - multiplet_kernel::clock::monotonic();
            if !(left > 0.0) { break; }
            let poll = multiplet_config::get().admission.grant_poll_s;
            sleep_seconds(if left < poll { left } else { poll })?;
            if g(&registry, "control_root")?.as_str().is_some_and(|text| !text.is_empty())
                && !same(&current_cap(&registry)?.0, &limit)
            {
                break;
            }
        }
    }
}

pub fn main(root: &Path) -> Result<()> {
    let registry = kfs::read::<Value>(&root.join("registry.json"))?.unwrap_or_else(empty);
    let control = registry.get("control_root").and_then(Value::as_str)
        .ok_or_else(|| Error::invalid("registry.json names no control_root: no config store, so no start"))?;
    multiplet_config::start_imported(Path::new(control), "admission").map_err(|e| Error::invalid(e.to_string()))?;
    serve(root)
}

fn at_endpoint(binding: &Value) -> Result<Option<String>> {
    let endpoint = Endpoint::binding(binding)?;
    Ok((endpoint.kind == Backend::Sglang && !endpoint.url.is_empty()).then(|| endpoint.url.trim_end_matches('/').to_owned()))
}

pub fn observe_members(registry: &Value) -> Result<Map<String, Value>> {
    let url = text_of(opt(registry, "url")?).trim_end_matches('/').to_string();
    let ranks = count(registry_ranks(registry)?)?;
    let mut out = Map::new();
    for (uid, member) in live_registry_members(registry)? {
        let observed = cache_observe(Path::new(g(member, "work")?.as_str().unwrap_or("")), ranks, &at_endpoint, Some(&url));
        match observed {
            Ok(Some(tokens)) => { out.insert(uid.clone(), json!([g(member, "registration")?, tokens])); }
            Ok(None) => {}
            Err(error) if error.is_os() || error.kind == crate::Kind::Invalid => {
                std::io::stderr().write_all(format!("{}\n", json!({"at": wall_time(), "reason": "cache-observe-failed", "fleet": uid, "error": error.message})).as_bytes())?;
            }
            Err(error) => return Err(error),
        }
    }
    Ok(out)
}

pub fn refresh_observed(root: &Path) -> Result<()> {
    let seen = observe_members(&kfs::read::<Value>(&root.join("registry.json"))?.unwrap_or_else(empty))?;
    if seen.is_empty() { return Ok(()); }
    kfs::locked(&root.join("registry.lock"))?.run(|| -> Result<_> {
        let mut registry = kfs::read::<Value>(&root.join("registry.json"))?.unwrap_or_else(empty);
        if let Some(members) = registry.get_mut("members").and_then(Value::as_object_mut) {
            for (uid, mut observation) in seen {
                if let Some(member) = members.get_mut(&uid) {
                    if same(g(member, "registration")?, &observation[0]) {
                        let member = member.as_object_mut().ok_or_else(|| Error::invalid("a registry member is not an object"))?;
                        member.insert("observed_rank_tokens".into(), observation[1].take());
                        member.insert("observed_at".into(), json!(wall_time()));
                    }
                }
            }
        }
        Ok(kfs::atomic_json(&root.join("registry.json"), &registry)?)
    })
}

pub fn cache_state(registry: &Value, members: &Map<String, Value>) -> Result<Value> {
    let cache = g(registry, "cache")?;
    if !cache.is_object() { return Ok(empty()); }
    let ranks = count(registry_ranks(registry)?)?;
    let url = text_of(opt(registry, "url")?).trim_end_matches('/').to_string();
    let fraction = opt(cache, "settings")?.and_then(|settings| settings.get("contextFraction"));
    let now = wall_time();
    let estimate = |member: &Value| cache_estimate_member(member, ranks, &at_endpoint, Some(&url), &|| Ok(fraction.map(edge::finite).transpose()?.unwrap_or(CONTEXT_FRACTION)));
    let charge = cache_load(registry, ranks, now, None, members, &estimate)?;
    let mut held = vec![0i64; ranks];
    for member in members.values() {
        if let Some(Value::Array(seen)) = opt(member, "observed_rank_tokens")? {
            for (rank, amount) in seen.iter().take(ranks).enumerate() {
                if let Ok(amount) = edge::whole(amount) {
                    held[rank] = held[rank].checked_add(amount).ok_or_else(|| Error::other("cache token count overflowed"))?;
                }
            }
        }
    }
    Ok(json!({"cache": {
        "budget_per_rank": g(cache, "budget_per_rank")?,
        "agents_per_rank": g(cache, "agents_per_rank")?,
        "charged": charge.rank_tokens, "held": held, "agents": charge.rank_agents,
    }}))
}

pub fn endpoint_urls(config: &Value) -> Result<Vec<String>> {
    let mut urls = Vec::new();
    if let Some(models) = object_of(config, "models")? {
        for profile in models.values() {
            if !profile.is_object() { continue; }
            let endpoint = Endpoint::profile(profile)?;
            if endpoint.kind == Backend::Sglang && !endpoint.url.is_empty() { urls.push(endpoint.url.trim_end_matches('/').to_owned()); }
        }
    }
    urls.sort();
    urls.dedup();
    Ok(urls)
}

pub fn report(config: &Value, queued: Option<&Value>, now: Option<f64>) -> Result<Vec<Value>> {
    let now = now.unwrap_or_else(wall_time);
    let grants = crate::grants::stored(opt(config, "controlRoot")?.and_then(Value::as_str))?;
    let mut out = Vec::new();
    for url in endpoint_urls(config)? {
        let mut registry = if let Some(root) = g(config, "hostRoot")?.as_str().filter(|text| !text.is_empty()) {
            match kfs::read::<Value>(&url_root(Path::new(root), &url).join("registry.json")).map(|found| found.unwrap_or_else(empty)) {
                Ok(found) if found.is_object() && !found.as_object().unwrap().is_empty() => found,
                Ok(_) => empty(),
                Err(error) if error.is_os() || error.kind == multiplet_kernel::Kind::Invalid => empty(),
                Err(error) => return Err(error.into()),
            }
        } else {
            empty()
        };
        let members = take_live_members(&mut registry, now)?;
        let mut running = 0i64;
        for member in members.values() {
            let agents = match opt(member, "agents")? { Some(value) if !value.is_null() => edge::whole(value)?, _ => 0 };
            let threads = match opt(member, "model_threads")? { Some(value) if !value.is_null() => edge::whole(value)?, _ => 0 };
            running += agents.min(threads);
        }
        let mut starting = 0i64;
        for (uid, reservation) in cache_live_reservations(&registry, now)? {
            if members.contains_key(uid) { continue; }
            if let Some(Value::Array(agents)) = opt(&reservation, "rank_agents")? {
                for amount in agents {
                    if let Ok(amount) = edge::whole(amount) { starting += amount; }
                }
            }
        }
        let waiting = match queued.and_then(|table| table.get(&url)) {
            Some(amount) => edge::whole(amount).unwrap_or(0),
            None => 0,
        };
        let fixed_share = (|| -> Result<_> {
            let fixed = Endpoint { kind: Backend::Other, url: &url, model: None }.slots(config)?;
            Ok((Some(fixed), Some(cache_settings(config, &url)?.share)))
        })();
        let (fixed, share) = match fixed_share {
            Ok(pair) => pair,
            Err(error) if error.is_control() => (None, None),
            Err(error) => return Err(error),
        };
        let grant = crate::grants::effective(&grants, &url, now);
        let granted = grant.as_ref().filter(|value| value.is_object());
        let in_effect = match granted {
            Some(grant) => json!({"admission": g(grant, "admission")?, "cacheShare": g(grant, "cacheShare")?}),
            None => json!({"admission": fixed, "cacheShare": share}),
        };
        out.push(json!({
            "url": url,
            "demand": {"agents": running + starting + waiting, "running": running, "starting": starting, "queued": waiting},
            "fixed": {"admission": fixed, "cacheShare": share},
            "grant": grant.unwrap_or(Value::Null),
            "in_effect": in_effect,
        }));
    }
    Ok(out)
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profiles_distinguish_missing_null_and_non_objects() {
        let binding = json!({"kind":"anthropic", "url":"https://api.anthropic.com", "model":"m"});
        let mut config = json!({"models":{"hosted":{"mode":"anthropic","model":"m","admission":4}}});
        assert_eq!(cap(&config, Some(&binding)).unwrap(), 4);
        config["models"]["hosted"]["url"] = Value::Null;
        assert_eq!(cap(&config, Some(&binding)).unwrap(), DEFAULT_CAP);
        let profiles = json!({"models":{"a":{"url":"http://a"}, "b":{"mode":null,"url":"http://b"}, "c":7}});
        assert_eq!(endpoint_urls(&profiles).unwrap(), ["http://a"]);
        assert_eq!(Endpoint::profile(&json!([])).err().unwrap().message, "expected an object for mode");
    }

    #[test]
    fn cache_demand_keeps_first_position_and_last_charge() {
        let applied = json!({"model": {}, "instances": [
            {"id":"z", "rank":0}, {"id":"a", "rank":1}, {"id":"z", "rank":2}
        ]});
        let demand = cache_applied_demand(&applied, &|_| Ok(None), None, &|| Ok(1.0)).unwrap();
        let agents: Vec<_> = demand.iter().map(|(id, (rank, _))| (id.as_str(), *rank)).collect();
        assert_eq!(agents, [("z", 2), ("a", 1)]);
    }
}
