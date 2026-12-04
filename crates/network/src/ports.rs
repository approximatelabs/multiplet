//! Fleet-owned kernel TCP forwarding; no host proxy process or guest agent.
//!
//! Which bindings a fleet may publish is the node's platform policy (`policy`),
//! platform.json `publish`:
//!
//! ```text
//!     "publish": {
//!       "addresses": ["192.0.2.10"],   # the only hostIPs a fleet may publish on (default none)
//!       "hostLocal": [],                # of those, where host processes reach the guest too
//!       "reservedPorts": [9090]         # host ports kept for the node, beyond the derived ones
//!     }
//! ```
//!
//! The per-fleet port cap is the config store's `limits.max_published_ports`.
//!
//! Without `addresses` the node publishes nothing. The reserved host ports are
//! derived from the rest of the platform config: the admin endpoint
//! (`service.port`, default 8118), every model URL's port
//! (`models.*.url`) and the egress proxy range.
//!
//! The node never trusts a spec it did not check: `check` runs at submit, under the
//! allocation lock in `reserve` and again in `apply` before any rule is written.
//! A binding is DNATed in PREROUTING only (traffic arriving from the network or from
//! guests); the OUTPUT rule that also redirects the host's own connections is written
//! only for a `hostLocal` address.

use crate::deps::address_error;
use crate::egress;
use crate::error::{Error, Result};
use crate::ip::Ip;
use crate::network::{address_of, Address, AddressMap};
use crate::policy::{Platform, Protocol, PublishedPort, Vm};
use crate::text::{shlex_split, urlsplit};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::net::SocketAddrV4;

/// install.sh DEFAULT_PORT
pub const ADMIN_PORT: i64 = 8118;

fn scheme_port(scheme: &str) -> Option<i64> {
    match scheme {
        "http" => Some(80),
        "https" => Some(443),
        _ => None,
    }
}

/// Reserved host ports: a set plus the egress proxy range.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct Reserved {
    pub ports: std::collections::BTreeSet<i64>,
}

impl Reserved {
    pub fn contains_port(&self, port: i64) -> bool {
        self.ports.contains(&port)
            || port == i64::from(crate::network::FLEET_API_PORT)
            || (egress::PROXY_PORT_BASE..egress::PROXY_PORT_BASE + egress::PROXY_PORT_SPAN).contains(&port)
    }
}

/// A node's publish policy: host addresses, the subset that also redirects the
/// host's own connections, reserved host ports, and the per-fleet cap.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Policy {
    pub addresses: std::collections::BTreeSet<String>,
    pub host_local: std::collections::BTreeSet<String>,
    pub reserved: Option<Reserved>,
    pub max_ports: i64,
}

impl Default for Policy {
    /// The policy with no publish addresses: it publishes nothing.
    fn default() -> Policy {
        Policy::new(&[], &[], None, multiplet_config::get().limits.max_published_ports as i64)
    }
}

impl Policy {
    pub fn new(addresses: &[String], host_local: &[String], reserved: Option<Reserved>, max_ports: i64) -> Policy {
        let addresses: std::collections::BTreeSet<_> = addresses.iter().cloned().collect();
        let max_ports = if addresses.is_empty() { 0 } else { max_ports };
        Policy { addresses, host_local: host_local.iter().cloned().collect(), reserved, max_ports }
    }
}

/// The host port a configured URL uses, if the node must keep it: an explicit
/// port always; the scheme's default only when the URL is on this host.
fn url_port(url: Option<&str>, label: &str, local: &std::collections::HashSet<&str>) -> Result<Option<i64>> {
    let Some(url) = url else { return Ok(None) };
    if url.is_empty() {
        return Ok(None);
    }
    let parts = match urlsplit(url).and_then(|parts| parts.port().map(|port| (parts, port))) {
        Ok(found) => found,
        Err(Error::Value(exc)) => {
            return Err(Error::ControlWithCause(
                format!("platform {label} is not a URL: {exc}"),
                Box::new(Error::Value(exc)),
            ))
        }
        Err(other) => return Err(other),
    };
    let (parts, port) = parts;
    if port.is_some() {
        return Ok(port);
    }
    let host = parts.hostname().unwrap_or_default();
    if host == "localhost" || local.contains(host.as_str()) || loopback(&host) {
        return Ok(scheme_port(&parts.scheme));
    }
    Ok(None)
}

fn loopback(host: &str) -> bool {
    Ip::parse(host).map(|ip| ip.is_loopback()).unwrap_or(false)
}

/// The host ports the node keeps for itself, derived from its platform config.
fn reserved_ports(config: &Platform, addresses: &[String]) -> Result<Reserved> {
    let admin = config.service.as_ref().and_then(|service| service.port).unwrap_or(ADMIN_PORT);
    if !usable_port(admin) {
        return Err(Error::control("platform service.port must be a port 1..65535"));
    }
    let mut ports = std::collections::BTreeSet::from([admin]);
    let local = addresses.iter().map(String::as_str).collect();
    for (name, model) in config.models.iter().flatten() {
        if let Some(port) = url_port(model.url.as_ref().and_then(|url| url.as_deref()), &format!("models.{name}.url"), &local)? {
            ports.insert(port);
        }
    }
    for port in config.publish.iter().flat_map(|publish| &publish.reserved_ports) {
        if !usable_port(*port) {
            return Err(Error::control("platform publish.reservedPorts[] must be a port 1..65535"));
        }
        ports.insert(*port);
    }
    Ok(Reserved { ports })
}

/// Read a node's publishing settings from the operator's platform configuration.
pub fn policy<'de, D: serde::Deserializer<'de>>(config: D) -> Result<Policy> {
    let config = Option::<Platform>::deserialize(config)
        .map_err(|e| Error::control(format!("platform publish addresses, service, and reserved ports: {e}")))?
        .unwrap_or_default();
    let default_publish = crate::policy::Publish::default();
    let publish = config.publish.as_ref().unwrap_or(&default_publish);
    for (key, list) in [("addresses", &publish.addresses), ("hostLocal", &publish.host_local)] {
        for address in list {
            if let Some(problem) = address_error(address) {
                return Err(Error::control(format!("platform publish.{key} {address}: {problem}")));
            }
        }
    }
    if !publish.host_local.iter().all(|host| publish.addresses.contains(host)) {
        return Err(Error::control("platform publish.hostLocal must be a subset of publish.addresses"));
    }
    let cap = multiplet_config::get().limits.max_published_ports as i64;
    let reserved = reserved_ports(&config, &publish.addresses)?;
    Ok(Policy::new(&publish.addresses, &publish.host_local, Some(reserved), cap))
}

/// Refuse, as a control error (HTTP 400), any binding the node's policy does not allow.
pub fn check(vms: &[Vm], rules: &Policy) -> Result<()> {
    let count = bindings(vms).count() as i64;
    if count == 0 {
        return issues_or_ok(expose_issues(vms));
    }
    if rules.addresses.is_empty() {
        return Err(Error::control("this node does not publish ports (no publish addresses are configured)"));
    }
    let mut problems = indexmap::IndexSet::new();
    if count > rules.max_ports {
        problems.insert(format!("{count} published ports exceeds the limit {}", rules.max_ports));
    }
    for issue in expose_issues(vms) {
        problems.insert(issue);
    }
    for (vm, port) in bindings(vms) {
        if let Some(problem) = address_error(&port.host_ip) {
            problems.insert(format!("VM {vm}: {problem}"));
        } else if !rules.addresses.contains(&port.host_ip) {
            problems.insert(format!("VM {vm}: published port hostIP {} is not one of this node's publish addresses", port.host_ip));
        }
        if !usable_port(port.host_port) || !usable_port(port.guest_port) || port.protocol != Protocol::Tcp {
            problems.insert(format!("VM {vm}: published ports must use TCP and port numbers 1..65535"));
        }
        if rules.reserved.as_ref().is_some_and(|r| r.contains_port(port.host_port)) {
            problems.insert(format!("VM {vm}: published host port {} is reserved for the node's own services", port.host_port));
        }
    }
    issues_or_ok(problems.into_iter().collect())
}

fn issues_or_ok(problems: Vec<String>) -> Result<()> {
    if problems.is_empty() {
        Ok(())
    } else {
        Err(Error::Control(problems.join("; ")))
    }
}

#[derive(Debug, Serialize)]
pub struct Limits {
    max_published_ports: i64,
}

/// The node API's publishing limit is zero if publishing is absent or misconfigured.
pub fn published_limits<'de, D: serde::Deserializer<'de>>(config: D) -> Result<Limits> {
    let max_published_ports = match policy(config) {
        Ok(policy) => policy.max_ports,
        Err(e) if matches!(e.underlying(), Error::Control(_) | Error::ControlWithCause(..) | Error::Capacity(_) | Error::CapacityWithCause(..)) => 0,
        Err(other) => return Err(other),
    };
    Ok(Limits { max_published_ports })
}

pub fn bindings(vms: &[Vm]) -> impl Iterator<Item = (&str, &PublishedPort)> {
    vms.iter().flat_map(|vm| vm.network.ports.iter().map(move |port| (vm.id.as_str(), port)))
}

/// + the fleet's uid: the comment on its DNAT rules
pub const MARKER: &str = "multiplet-ports-";

fn usable_port(port: i64) -> bool {
    (1..=65535).contains(&port)
}

/// An expose entry the fleet table would otherwise copy into a rule.
pub(crate) fn expose_issues(vms: &[Vm]) -> Vec<String> {
    let mut issues = Vec::new();
    for vm in vms {
        if vm.network.expose.iter().flatten().any(|expose| {
            !expose.protocol.is_transport() || !usable_port(expose.port)
        }) {
            issues.push(format!(
                "VM {}: expose ports must use tcp or udp and port numbers 1..65535",
                vm.id
            ));
        }
    }
    issues
}

fn key(port: &PublishedPort) -> (&str, i64, Protocol) {
    (&port.host_ip, port.host_port, port.protocol)
}

#[derive(Default, Deserialize, Serialize)]
pub struct Allocation {
    #[serde(default, deserialize_with = "kernel::lenient::or_default")]
    vms: Vec<Vm>,
    #[serde(default, deserialize_with = "kernel::lenient::or_default")]
    ports: Vec<PublishedPort>,
}

/// Called under the host allocation lock before the new plan is committed.
/// A fleet whose network is still being torn down claims its ports through its
/// leased slot (its allocation's `ports`), until its DNAT rules are gone.
/// `rules` (the node's `policy`) is checked first; None is the default
/// policy, which publishes nothing. Then the kernel is asked (`installed`): a port
/// another fleet (`uid` asks; `live` are the fleets
/// holding an allocation) still has a rule for is refused, and the rules of a
/// fleet with no allocation, which nothing would ever remove, are removed. Last, each
/// new binding must be free on the host (`effects::bind_probe`).
pub fn reserve(
    vms: &[Vm],
    allocations: &[Allocation],
    previous: Option<&Allocation>,
    rules: Option<&Policy>,
    uid: Option<&str>,
    live: &[String],
) -> Result<()> {
    let default_policy = Policy::default();
    check(vms, rules.unwrap_or(&default_policy))?;
    let occupied: HashSet<_> = allocations.iter()
        .flat_map(|a| bindings(&a.vms).map(|(_, port)| port).chain(&a.ports))
        .map(key).collect();
    let retained: HashSet<_> = previous.into_iter()
        .flat_map(|a| bindings(&a.vms)).map(|(_, port)| key(port)).collect();
    let mut wanted = indexmap::IndexSet::new();
    for (_, port) in bindings(vms) {
        let binding = key(port);
        if occupied.contains(&binding) {
            return Err(Error::Capacity(format!(
                "published port {}:{} is owned by another fleet", port.host_ip, port.host_port
            )));
        }
        if !retained.contains(&binding) {
            wanted.insert(binding);
        }
    }
    if !wanted.is_empty() {
        let tuples: HashSet<_> = wanted.iter().map(|&(host, port, _)| (host, port)).collect();
        let active: HashSet<_> = live.iter().map(String::as_str).collect();
        for ((host, port), owner) in installed()? {
            if !tuples.contains(&(host.as_str(), i64::from(port))) || Some(owner.as_str()) == uid {
                continue;
            }
            if active.contains(owner.as_str()) {
                return Err(Error::Capacity(format!("published port {host}:{port} is owned by another fleet")));
            }
            remove(&owner, None)?;
        }
    }
    for (host, port, _) in wanted {
        let port = u16::try_from(port).map_err(|_| Error::control("published ports must use TCP and port numbers 1..65535"))?;
        let address = SocketAddrV4::new(host.parse().map_err(|e: std::net::AddrParseError| Error::Value(e.to_string()))?, port);
        if let Err(exc) = crate::effects::bind_probe(address) {
            if !matches!(exc.underlying(), Error::Os { .. } | Error::Gai(_)) { return Err(exc); }
            return Err(Error::CapacityWithCause(format!("published port {address} is unavailable: {exc}"), Box::new(exc)));
        }
    }
    Ok(())
}

fn after<'a>(args: &'a [String], flag: &str) -> Option<&'a String> {
    args.iter().position(|a| a == flag).and_then(|index| args.get(index + 1))
}

/// The word after `flag`. Missing flag is None; a flag with no following word is an error.
fn next_word<'a>(args: &'a [String], flag: &str) -> Result<Option<&'a String>> {
    match args.iter().position(|a| a == flag) {
        None => Ok(None),
        Some(index) => args.get(index + 1).map(Some).ok_or_else(|| Error::Index("missing value after flag".to_string())),
    }
}

/// `{(hostIP, hostPort): fleet uid}` of every published-port DNAT rule in the kernel.
pub fn installed() -> Result<Vec<((String, u16), String)>> {
    let mut found = indexmap::IndexMap::new();
    let listed = crate::network::ipt(&sv!["-S", "PREROUTING"], "nat", true)?;
    for line in listed.lines() {
        let args = shlex_split(line)?;
        let Some(comment) = next_word(&args, "--comment")? else { continue };
        if !comment.starts_with(MARKER) {
            continue;
        }
        if args.iter().any(|a| a == "-d") && args.iter().any(|a| a == "--dport") {
            let host = next_word(&args, "-d")?.cloned().unwrap_or_default();
            let host = host.strip_suffix("/32").unwrap_or(&host).to_string();
            let dport = next_word(&args, "--dport")?.cloned().unwrap_or_default();
            let port = dport.parse::<u16>().map_err(|e| Error::Value(format!("Invalid DNAT port {dport}: {e}")))?;
            let owner = comment[MARKER.len()..].to_string();
            found.insert((host, port), owner);
        }
    }
    Ok(found.into_iter().collect())
}

/// Remove only this fleet's exact comment-tagged DNAT rules (OUTPUT too: a
/// hostLocal binding, or one written before OUTPUT became opt-in). A rule that
/// cannot be deleted is an error so the caller keeps the port claimed and retries
/// rather than leaving orphaned DNAT rules behind.
pub fn remove(uid: &str, guest_ips: Option<&[String]>) -> Result<()> {
    let selected = guest_ips.map(|ips| ips.iter().map(String::as_str).collect::<std::collections::HashSet<_>>());
    let marker = format!("{MARKER}{uid}");
    for chain in ["PREROUTING", "OUTPUT"] {
        let rules = crate::network::ipt(&sv!["-S", chain], "nat", true)?;
        for line in rules.lines() {
            let args = shlex_split(line)?;
            if let Some(guest_ips) = &selected {
                let guest = match next_word(&args, "--to-destination")? {
                    None => None,
                    Some(target) => Some(target.rsplit_once(':').map(|(ip, _)| ip).unwrap_or(target).to_string()),
                };
                if !guest.map(|g| guest_ips.contains(g.as_str())).unwrap_or(false) {
                    continue;
                }
            }
            if after(&args, "--comment").map(|c| *c == marker).unwrap_or(false) {
                let mut delete = sv!["-D"];
                delete.extend(args.iter().skip(1).cloned());
                crate::network::ipt(&delete, "nat", true)?;
            } else {
                // `args[args.index('--comment')+1]`: a trailing --comment is an OutOfBounds.
                next_word(&args, "--comment")?;
            }
        }
    }
    Ok(())
}

/// Install the fleet's published ports: DNAT from each binding's exact host address (and
/// OUTPUT for a hostLocal one) and the forward accepts for exactly that flow, after
/// removing its earlier rules. `rules` None is the default policy.
pub fn apply(
    uid: &str,
    vms: &[Vm],
    addresses: &AddressMap,
    forward_chain: &str,
    rules: Option<&Policy>,
) -> Result<()> {
    if bindings(vms).next().is_none() && !addresses.values().any(Address::has_ports) {
        return Ok(());
    }
    // Re-checked here, before any rule is written: the spec reached this host
    // through files the node did not validate itself.
    let default_policy = Policy::default();
    let rules = rules.unwrap_or(&default_policy);
    check(vms, rules)?;
    remove(uid, None)?;
    let marker = format!("{MARKER}{uid}");
    for (vm, port) in bindings(vms) {
        let ip = address_of(addresses, vm)?.ip()?.to_string();
        let host_text = &port.host_ip;
        let hp = port.host_port;
        let gp = port.guest_port.to_string();
        // Only a hostLocal binding redirects connections opened by this host.
        let local = rules.host_local.contains(host_text);
        let chains: &[&str] = if local { &["PREROUTING", "OUTPUT"] } else { &["PREROUTING"] };
        for chain in chains {
            crate::network::rule(
                chain,
                &sv![
                    "-d", host_text, "-p", "tcp", "--dport", hp, "-m", "comment", "--comment", marker, "-j", "DNAT",
                    "--to-destination", format!("{ip}:{gp}")
                ],
                "nat",
                false,
            )?;
        }
        // Match the original destination too: arbitrary guest private traffic
        // cannot use this exception merely by choosing the service source port.
        for direction in [["-d", &ip, "--dport", &gp], ["-s", &ip, "--sport", &gp]] {
            let mut args = sv!["-A", forward_chain, "-p", "tcp"];
            args.extend(direction.iter().map(|d| d.to_string()));
            args.extend(sv!["-m", "conntrack", "--ctstate", "DNAT", "--ctorigdst", host_text, "--ctorigdstport", hp, "-j", "ACCEPT"]);
            crate::network::ipt(&args, "filter", true)?;
        }
    }
    Ok(())
}
