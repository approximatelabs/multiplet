//! The node's side of the internal-address guard (multiplet_viewer::exposure): what is
//! internal here, and when a tenant answer that shows it is reported. Checked where a
//! tenant reads a guarded run: the node API's fleet routes and its run views (viewing).
//!
//! What is internal comes from this node's configuration and state, nothing hard-coded:
//!
//! - ``endpoints``: every model profile's endpoint (platform.json ``models``); a hosted
//!   provider's public API is not internal (exposure::endpoint_terms);
//! - ``addresses``: the node's own interface addresses that are not public (a tailnet's, a
//!   LAN's), but loopback, link-local, the guest-facing interfaces (VM taps and bridges,
//!   container bridges: a fleet's VMs see those by design) and the addresses the operator
//!   lets fleets publish on (platform.json ``publish.addresses``: a tenant names them).

use kernel::exposure::{canonical, properties};
use serde::Deserialize;
use kernel::Result;
pub use multiplet_viewer::exposure::Guard;
use serde_json::Value as Json;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

/// How long a built guard is used before the node's addresses are read again.
pub const REFRESH_S: f64 = 300.0;

/// Interfaces that face guests, not the node's own networks.
pub const GUEST_FACING: [&str; 9] = ["lo", "mt", "mp", "br-", "virbr", "docker", "veth", "cni", "flannel"];

/// One interface as `ip -j addr show` lists it.
#[derive(Deserialize)]
pub struct Link {
    #[serde(default)]
    pub ifname: String,
    #[serde(default)]
    pub addr_info: Vec<Address>,
}

#[derive(Deserialize)]
pub struct Address {
    #[serde(default)]
    pub local: Option<String>,
}

/// The addresses of `links` that are the node's own and not public (not loopback,
/// link-local or global), sorted, but those of guest-facing interfaces.
pub fn addresses_of(links: &[Link]) -> Vec<String> {
    let mut found: Vec<String> = links.iter()
        .filter(|link| !GUEST_FACING.iter().any(|prefix| link.ifname.starts_with(prefix)))
        .flat_map(|link| &link.addr_info)
        .filter_map(|info| canonical(info.local.as_deref()?))
        .filter(|(address, _)| properties(*address) == (false, false, false))
        .map(|(_, shown)| shown)
        .collect();
    found.sort();
    found.dedup();
    found
}

/// The node's own non-public interface addresses. A failure of `ip` (not found, a status,
/// five seconds, not JSON) is printed and means none (the endpoints and the tailnet still
/// guard).
pub fn own_addresses() -> Vec<String> {
    let listed = hostbase::system::run(&["ip", "-j", "addr", "show"].map(String::from), &hostbase::system::RunOptions { timeout: Some(5.0), ..Default::default() })
        .and_then(|text| Ok(serde_json::from_str::<Vec<Link>>(&text)?));
    match listed {
        Ok(links) => addresses_of(&links),
        Err(error) => {
            eprintln!("exposure: the node's own addresses are unknown: {error}");
            Vec::new()
        }
    }
}

/// The internal endpoints and addresses of this node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Internal {
    pub endpoints: Vec<String>,
    pub addresses: Vec<String>,
}

impl Internal {
    pub fn guard(&self) -> Result<Guard> {
        let terms = self.endpoints.iter().flat_map(|u| multiplet_viewer::exposure::endpoint_terms(u));
        Ok(Guard::new(terms.chain(self.addresses.iter().cloned()))?)
    }
}

/// The model endpoints (sorted, distinct) and the addresses fleets may publish on.
fn configured(platform: &Json) -> (Vec<String>, Vec<String>) {
    let mut endpoints: Vec<String> = platform["models"]
        .as_object()
        .into_iter()
        .flat_map(|m| m.values())
        .filter_map(|p| p["url"].as_str().map(str::to_owned))
        .collect();
    endpoints.sort();
    endpoints.dedup();
    let published = platform["publish"]["addresses"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| a.as_str().map(str::to_owned))
        .collect();
    (endpoints, published)
}

/// What is internal on this node: the model endpoints of ``platform`` and the node's own
/// addresses that fleets may not publish on.
pub fn internal_addresses(own: Vec<String>, platform: &Json) -> Internal {
    let (endpoints, published) = configured(platform);
    let addresses = own.into_iter().filter(|a| !published.contains(a)).collect();
    Internal { endpoints, addresses }
}

#[derive(Default)]
struct Cache {
    at: f64,
    key: Option<(Vec<String>, Vec<String>)>,
    guard: Option<Arc<Guard>>,
    reported: HashMap<(String, String), f64>,
}

/// The process's guard (rebuilt when the configuration changes or REFRESH_S passes) and
/// when each route of each fleet was last reported.
#[derive(Default)]
pub struct State(Mutex<Cache>);

pub static STATE: LazyLock<State> = LazyLock::new(State::default);

/// The guard for ``platform`` at monotonic time ``now``.
pub fn guard(state: &State, platform: &Json, now: f64) -> Result<Arc<Guard>> {
    let key = configured(platform);
    let mut cache = state.0.lock().unwrap();
    match &cache.guard {
        Some(g) if cache.key.as_ref() == Some(&key) && now - cache.at <= REFRESH_S => Ok(g.clone()),
        _ => {
            let guard = Arc::new(internal_addresses(own_addresses(), platform).guard()?);
            *cache = Cache { at: now, key: Some(key), guard: Some(guard.clone()), reported: std::mem::take(&mut cache.reported) };
            Ok(guard)
        }
    }
}

/// Whether a refused answer of ``fleet`` at ``source`` (``"<who> <route> ..."``) is to be
/// reported now: once per fleet and route (the first two words) in `controller.exposure_incident_s`.
pub fn should_report(state: &State, fleet: &str, source: &str, now: f64) -> bool {
    let route = source.split(' ').take(2).collect::<Vec<_>>().join(" ");
    let mut cache = state.0.lock().unwrap();
    match cache.reported.get_mut(&(fleet.to_owned(), route.clone())) {
        Some(at) if now - *at < multiplet_config::get().controller.exposure_incident_s => false,
        Some(at) => {
            *at = now;
            true
        }
        None => {
            cache.reported.insert((fleet.to_owned(), route), now);
            true
        }
    }
}

/// The incident a reported answer becomes: it names the route, never the address.
pub const INCIDENT: &str = "incident.internal_address";
