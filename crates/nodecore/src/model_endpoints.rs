//! Model endpoints a fleet file names itself (spec.endpoints): each becomes an
//! ``openai-chat`` model profile of that fleet only, merged into the config its start uses, so
//! the binding, admission and fold code treat it like a profile a node operator configured.
//! Nothing is deployed and no other fleet sees it.
//!
//! Safety (node/api/SPEC.md "Model endpoints"): the harness host connects to the URL, so its host
//! must resolve to public addresses only (``egress::is_public``, the egress proxy's own rule, applied
//! to the address an IPv6 form really reaches) unless the node's ``platform.json`` lists the address
//! or the host name under ``modelEndpoints.allow`` (CIDRs or host names). The window probe connects
//! to the address that was checked and follows no redirect. The runtime resolves the name again for
//! each call, so a name that later resolves to a private address is stopped in the kernel instead:
//! the harness's egress rules drop its connections to any address that is not public, but for the
//! node's own model servers, this allow list and its resolvers.

use kernel::{Error, Result};
use network::ip::Net;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};

pub use crate::fleet_secrets::KEY_NAME;

pub const DEFAULT_ADMISSION: u64 = 64;

/// The limits the node publishes for fleet files (``limits.max_endpoint_admission``).
pub fn published_limits() -> Value {
    serde_json::json!({ "max_endpoint_admission": max_admission() })
}

fn max_admission() -> u64 {
    multiplet_config::get().limits.max_endpoint_admission as u64
}

/// What this module reads of the node's config (``platform.json``).
#[derive(Default, Deserialize)]
#[serde(default)]
struct NodeConfig {
    #[serde(rename = "modelEndpoints", deserialize_with = "kernel::lenient::or_default")]
    model_endpoints: EndpointSettings,
    #[serde(rename = "controlRoot")]
    control_root: Option<PathBuf>,
    #[serde(rename = "hostRoot")]
    host_root: Option<PathBuf>,
    tokenizer: Option<PathBuf>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct EndpointSettings {
    /// CIDRs, addresses or host names the operator allows besides public addresses.
    #[serde(deserialize_with = "kernel::lenient::or_default")]
    allow: Vec<String>,
}

impl NodeConfig {
    fn read(config: &Value) -> Result<Self> {
        serde_json::from_value(config.clone()).map_err(|e| Error::invalid(format!("node config: {e}")))
    }
    fn control_root(&self) -> PathBuf {
        root(&self.control_root, "/data/multiplet/control")
    }
}

fn root(value: &Option<PathBuf>, default: &str) -> PathBuf {
    value.as_ref().filter(|p| !p.as_os_str().is_empty()).map_or_else(|| PathBuf::from(default), kernel::fs::normalize)
}

/// One endpoint of a normalized fleet spec (``spec.endpoints.NAME``).
#[derive(Deserialize)]
struct Endpoint {
    #[serde(default)]
    mode: Option<String>,
    url: String,
    model: String,
    #[serde(default)]
    context: Option<u64>,
    #[serde(default)]
    key: Option<SecretRef>,
    #[serde(default, rename = "maxNewTokens")]
    max_new_tokens: Option<u64>,
    #[serde(default, rename = "maxTokensField")]
    max_tokens_field: Option<String>,
    #[serde(default)]
    admission: Option<u64>,
    #[serde(default)]
    sampling: Option<Map<String, Value>>,
    #[serde(default, rename = "providerOptions")]
    provider_options: Option<Map<String, Value>>,
    #[serde(default)]
    headers: Option<Map<String, Value>>,
    #[serde(default, rename = "strictTools")]
    strict_tools: Option<bool>,
    #[serde(default, rename = "cacheTtl")]
    cache_ttl: Option<String>,
    #[serde(default)]
    template: Option<Value>,
    #[serde(default)]
    tokenizer: Option<String>,
}

#[derive(Deserialize)]
struct SecretRef {
    secret: String,
}

/// The model profile an endpoint becomes (the shape of an operator's ``models.NAME``).
#[derive(Serialize)]
struct Profile {
    mode: &'static str,
    url: String,
    model: String,
    key_file: PathBuf,
    key_name: &'static str,
    request_timeout_s: u64,
    #[serde(rename = "contextTokens")]
    context_tokens: u64,
    #[serde(rename = "maxNewTokens")]
    max_new_tokens: u64,
    admission: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    fold: Option<Fold>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sampling: Option<Map<String, Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider_options: Option<Map<String, Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    headers: Option<Map<String, Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    strict_tools: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens_field: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_ttl: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    template: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tokenizer: Option<PathBuf>,
}

#[derive(Serialize)]
struct Fold {
    c_hi: i64,
    c_lo: i64,
    min_freed: i64,
}

/// The host of a URL as written (no user, no port, no brackets), lowercased.
fn hostname(url: &str) -> String {
    let rest = url.split_once("://").map_or("", |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    let host = match host.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => host.split(':').next().unwrap_or(""),
    };
    host.to_ascii_lowercase()
}

/// The address the window probe may use for `url`: None when the operator allows its host by
/// name; a refusal when it resolves to an address that is neither public nor allowed.
pub fn check_address(url: &str, allow: &[String]) -> Result<Option<String>> {
    let host = hostname(url);
    let (nets, names): (Vec<Option<Net>>, Vec<&String>) = (
        allow.iter().map(|a| Net::parse(a, false).ok()).collect(),
        allow.iter().filter(|a| Net::parse(a, false).is_err()).collect(),
    );
    if names.iter().any(|n| n.eq_ignore_ascii_case(&host)) {
        return Ok(None);
    }
    let unresolved = || Error::control(format!("model endpoint {url}: its host does not resolve"));
    let mut found = match resolve(&host) {
        Ok(found) => found,
        Err(e) => {
            eprintln!("model endpoint {url}: {host} does not resolve: {e}");
            return Err(unresolved());
        }
    };
    found.dedup();
    for address in &found {
        let ip = network::egress::real_address(address).map_err(Error::invalid)?;
        if nets.iter().flatten().any(|n| n.version() == ip.version() && n.contains(&ip)) {
            continue;
        }
        if !network::egress::is_public(&ip) {
            eprintln!("model endpoint {url}: refused, {host} resolves to {address}");
            return Err(Error::control(format!(
                "model endpoint {url}: {host} is not a public address; the node's operator can allow it"
            )));
        }
    }
    found.into_iter().next().map(Some).ok_or_else(unresolved)
}

/// The context window the server reports at ``URL/models`` for `model`, if any.
pub fn window(url: &str, model: &str, address: Option<&str>) -> Option<u64> {
    let body = probe(&format!("{url}/models"), multiplet_config::get().harness.model_endpoint_probe_s, address).ok()?;
    let data: Value = serde_json::from_slice(&body).ok()?;
    let items = data.get("data").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    let chosen = items
        .iter()
        .find(|v| v.get("id").and_then(Value::as_str) == Some(model))
        .or(match items {
            [only] if only.is_object() => Some(only),
            _ => None,
        });
    let found = chosen.into_iter().chain([&data]).find_map(|source| {
        ["max_model_len", "context_length"].iter().find_map(|k| source.get(*k).and_then(Value::as_u64).filter(|&n| n > 0))
    });
    found
}

/// The credential file of an endpoint without a key: ``KEY=none``, readable by the control group.
fn keyless_file(config: &NodeConfig) -> Result<PathBuf> {
    let folder = root(&config.host_root, "/data/multiplet/host").join("model-endpoints");
    let p = folder.join("none.env");
    if !p.is_file() {
        kernel::fs::mkdirs(&folder)?;
        let tmp = p.with_extension("tmp");
        fs::write(&tmp, format!("{KEY_NAME}=none\n")).map_err(|e| Error::os(&e, Some(&tmp)))?;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o640)).map_err(|e| Error::os(&e, Some(&tmp)))?;
        let control = config.control_root();
        let owned = fs::metadata(&control).map_err(|e| Error::os(&e, Some(&control))).and_then(|st| {
            std::os::unix::fs::chown(&tmp, Some(0), Some(st.gid())).map_err(|e| Error::os(&e, Some(&tmp)))
        });
        match owned {
            Err(e) if !e.is_os() => return Err(e),
            _ => {} // best effort: an OS failure leaves the file root-only
        }
        fs::rename(&tmp, &p).map_err(|e| Error::os(&e, Some(&p)))?;
    }
    Ok(p)
}

fn profile(config: &NodeConfig, fleet: Option<&str>, ep: Endpoint) -> Result<Profile> {
    let url = ep.url;
    let address = check_address(&url, &config.model_endpoints.allow)?;
    let context = ep.context.filter(|&c| c > 0).or_else(|| window(&url, &ep.model, address.as_deref())).ok_or_else(|| {
        Error::control(format!(
            "model endpoint {url} ({}): the server reports no context length at /models; state it in the fleet file (model.context)",
            ep.model
        ))
    })?;
    let key_file = match (&ep.key, fleet) {
        (Some(key), Some(fleet)) => crate::fleet_secrets::key_file(&config.control_root(), fleet, &key.secret)?,
        (Some(_), None) => return Err(Error::control(format!("model endpoint {url}: its key needs the fleet's secrets"))),
        (None, _) => keyless_file(config)?,
    };
    let max_new_tokens = ep.max_new_tokens.filter(|&n| n > 0).unwrap_or_else(|| (context / 4).min(8192));
    let limit = max_admission();
    let admission = ep.admission.filter(|&n| n > 0).unwrap_or(DEFAULT_ADMISSION.min(limit));
    if admission > limit {
        return Err(Error::control(format!(
            "model endpoint {url}: admission {admission} exceeds this node's limit {limit} (max_endpoint_admission)"
        )));
    }
    let room = context as i64 - max_new_tokens as i64;
    let fold = (room < 80_000).then(|| {
        let hi = (room as f64 * 0.75) as i64;
        Fold { c_hi: hi, c_lo: hi.div_euclid(3), min_freed: hi.div_euclid(4) }
    });
    let tokenizer = match ep.tokenizer {
        None => None,
        Some(name) => {
            let path = config.tokenizer.as_ref().map(|base| base.parent().unwrap_or(Path::new("")).join(&name));
            Some(path.filter(|p| p.is_file()).ok_or_else(|| {
                Error::control(format!("model endpoint tokenizer '{name}' is not installed on this node"))
            })?)
        }
    };
    let mode = match ep.mode.as_deref() {
        None | Some("openai-chat") => "openai-chat",
        Some("responses") => "responses",
        Some("anthropic") => "anthropic",
        Some(other) => return Err(Error::invalid(format!("model endpoint {url}: unsupported mode '{other}'"))),
    };
    Ok(Profile {
        mode,
        url,
        model: ep.model,
        key_file,
        key_name: KEY_NAME,
        request_timeout_s: 1800,
        context_tokens: context,
        max_new_tokens,
        admission,
        fold,
        sampling: ep.sampling,
        provider_options: ep.provider_options,
        headers: ep.headers,
        strict_tools: ep.strict_tools,
        max_tokens_field: ep.max_tokens_field,
        cache_ttl: ep.cache_ttl,
        template: ep.template,
        tokenizer,
    })
}

/// The profiles of the fleet spec's endpoints, by endpoint name (sorted).
pub fn profiles(spec: &Map<String, Value>, config: &Value, fleet: Option<&str>) -> Result<Map<String, Value>> {
    let endpoints = match spec.get("endpoints") {
        Some(Value::Object(endpoints)) => endpoints,
        _ => return Ok(Map::new()),
    };
    let config = NodeConfig::read(config)?;
    let mut names: Vec<&String> = endpoints.keys().collect();
    names.sort();
    let mut out = Map::new();
    for name in names {
        let ep: Endpoint = serde_json::from_value(endpoints[name].clone()).map_err(|e| Error::invalid(format!("endpoint {name}: {e}")))?;
        out.insert(name.clone(), serde_json::to_value(profile(&config, fleet, ep)?)?);
    }
    Ok(out)
}

/// `config` with the fleet's endpoint profiles added to its ``models``.
pub fn merged(config: &Value, spec: &Map<String, Value>, fleet: Option<&str>) -> Result<Value> {
    let extra = profiles(spec, config, fleet)?;
    let mut out = config.clone();
    if extra.is_empty() {
        return Ok(out);
    }
    let object = out.as_object_mut().ok_or_else(|| Error::invalid("node config is not an object"))?;
    let models = object.entry("models").or_insert_with(|| Value::Object(Map::new()));
    if !models.is_object() {
        *models = Value::Object(Map::new());
    }
    models.as_object_mut().unwrap().extend(extra);
    Ok(out)
}

/// The numeric addresses `host` resolves to (the system's resolver, getaddrinfo).
fn resolve(host: &str) -> std::io::Result<Vec<String>> {
    use std::net::ToSocketAddrs;
    Ok((host, 0).to_socket_addrs()?.map(|a| a.ip().to_string()).collect())
}

/// The window probe: `GET url` over HTTP(S) (kernel::fetch) at `address` (the checked
/// IP; never resolved again), redirects not followed: at most 1 MiB of the body.
pub fn probe(url: &str, timeout: f64, address: Option<&str>) -> Result<Vec<u8>> {
    let timeout = std::time::Duration::try_from_secs_f64(timeout).map_err(|e| Error::invalid(e.to_string()))?;
    let mut reply = kernel::fetch::urlopen(&kernel::fetch::Request::get(url), timeout, address)
        .map_err(|e| Error::unavailable(format!("{url}: {}", e.message)))?;
    if !(200..300).contains(&reply.status) {
        return Err(Error::unavailable(format!("{url}: HTTP {}", reply.status)));
    }
    let body = reply.read_bytes(Some(1 << 20)).map_err(|e| Error::os(&e, None));
    reply.close();
    body
}
