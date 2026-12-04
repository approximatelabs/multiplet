//! The harness's egress rules: what a fleet's harness may connect to that is not public.
//!
//! The harness runs on the host, in the host's network namespace, in its fleet's cgroup
//! (vms.harness_group), and opens the model connections itself. A model endpoint a fleet names is
//! checked to be public when the fleet starts (model_endpoints.check_address), but the runtime
//! resolves the name again for every connection, so a name with a short TTL could answer
//! 127.0.0.1, a LAN or tailnet address or another private service afterwards. These rules stop
//! that in the kernel: a connection opened by any process of the fleet's harness cgroup (the
//! harness, its command helpers, their ssh) to an address that is not public (egress.not_public,
//! the node's one definition) or that is one of the host's own (`fib daddr type local`: a
//! service bound to every address, on the host's public address too) is dropped, except to
//!
//! - the node's own model servers: each address its platform config's `models` URLs name or
//!   resolve to, on that URL's port only, TCP (they want their API keys; a harness without one
//!   gets 401);
//! - the operator's `modelEndpoints.allow` (CIDRs, and the addresses its host names resolve
//!   to), only on the ports of the model endpoints the fleet's own file names (`spec.endpoints`:
//!   the list exists for them), TCP; a fleet that names none reaches nothing through it;
//! - the host's resolvers (`/etc/resolv.conf`), DNS only (port 53, UDP and TCP);
//! - the fleet's own VMs, SSH only (TCP 22 to its 10.<slot>.0.0/16): never another fleet's.
//!
//! Everything public that is not the host's own stays reachable, and nothing outside the
//! harness's cgroup is matched. The harness needs nothing else on the host (its helpers talk over
//! files and pipes).
//!
//! One nftables table per fleet (`mph_<uid>`), with an output hook: established flows are
//! accepted at once, and a new one is judged only when its socket belongs to the fleet's harness
//! cgroup (`socket cgroupv2`). The kernel resolves the cgroup path to the cgroup's id when the
//! table is loaded, so it is installed (atomically replaced) at each harness start, after the
//! group exists and before the harness runs or is rejoined, as the fleet's other tables are at its
//! network setup: that is also what restores it after an nftables flush. The fleet's teardown
//! deletes it (network.teardown).

use crate::effects::{run, RunOpts};
use crate::egress;
use crate::error::{Error, Result};
use crate::ip::{collapse, Ip, Net};
use crate::network::AddressMap;
use crate::policy::{FleetEndpoints, HarnessPlatform};
use crate::text::urlsplit;
use std::path::{Component, Path};

pub const RESOLV_CONF: &str = "/etc/resolv.conf";
pub const SSH_PORT: i64 = 22;
/// Host cgroup filesystem.
pub const CGROUP_FS: &str = "/sys/fs/cgroup";

pub fn table(uid: &str) -> String {
    format!("mph_{}", uid.chars().take(10).collect::<String>())
}

/// The addresses `host` (a name or an IP literal) has now; none when it does not resolve.
pub fn resolved(host: &str) -> Result<Vec<Ip>> {
    if let Ok(ip) = egress::real_address(host) {
        return Ok(vec![ip]);
    }
    let infos = match crate::effects::getaddrinfo(Some(host), None, false) {
        Ok(infos) => infos,
        Err(exc) if matches!(exc.underlying(), Error::Os { .. } | Error::Gai(_)) => {
            eprintln!("harness egress: {host} does not resolve: {exc}");
            return Ok(Vec::new());
        }
        Err(exc) => return Err(exc),
    };
    infos.iter().map(|info| egress::real_address(info).map_err(Error::Value)).collect()
}

/// The `nameserver` addresses of the host's resolv.conf.
pub fn resolvers(path: &Path) -> Result<Vec<Ip>> {
    let mut out = Vec::new();
    let text = match crate::files::read_text(path) {
        Ok(text) => text,
        Err(e) if matches!(e.underlying(), Error::Os { .. } | Error::Gai(_)) => return Ok(out),
        Err(e) => return Err(e),
    };
    for line in text.lines() {
        let parts = line.split_whitespace().collect::<Vec<_>>();
        if parts.len() >= 2 && parts[0] == "nameserver" {
            if let Ok(ip) = egress::real_address(parts[1]) {
                out.push(ip);
            }
        }
    }
    Ok(out)
}

/// `(host, port)` of a model URL (the scheme's port when it names none); None for none.
pub fn host_port(url: Option<&str>) -> Option<(String, i64)> {
    let parts = urlsplit(url?).ok()?;
    let port = match parts.port().ok()? {
        Some(port) if port != 0 => Some(port),
        _ => match parts.scheme.as_str() {
            "http" => Some(80),
            "https" => Some(443),
            _ => None,
        },
    };
    match (parts.hostname(), port) {
        (Some(host), Some(port)) => Some((host, port)),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Allowed {
    pub allow: Vec<(Net, i64)>,
    pub dns: Vec<Ip>,
}

/// `{"allow": [(network, port)], "dns": [addresses]}`: the (address, TCP port) pairs a
/// harness may reach although private or the host's own, and its resolvers. `endpoints`:
/// the URLs of the fleet's own model endpoints (`endpoint_urls`), whose ports the
/// `modelEndpoints.allow` entries are open on.
pub fn allowed<'a>(
        config: &HarnessPlatform,
    nameservers: Option<&[Ip]>,
    endpoints: impl IntoIterator<Item = &'a str>,
) -> Result<Allowed> {
    let mut pairs = Vec::new();
    for model in config.models.iter().flat_map(|models| models.values()) {
        if let Some((host, port)) = host_port(model.endpoint()) {
            pairs.extend(resolved(&host)?.into_iter().map(|ip| (Net::host(ip), port)));
        }
    }
    let ports: std::collections::BTreeSet<_> = endpoints.into_iter()
        .filter_map(|url| host_port(Some(url)).map(|(_, port)| port))
        .collect();
    if !ports.is_empty() {
        let allow = config.model_endpoints.as_ref().and_then(|settings| settings.allow.as_deref()).unwrap_or_default();
        let (mut nets, mut names) = (Vec::new(), Vec::new());
        for entry in allow {
            match Net::parse(entry, false) {
                Ok(net) => nets.push(net),
                Err(_) => names.push(entry),
            }
        }
        for name in names {
            nets.extend(resolved(name)?.into_iter().map(Net::host));
        }
        for net in nets {
            pairs.extend(ports.iter().map(|port| (net.clone(), *port)));
        }
    }
    let mut dns: Vec<Ip> = match nameservers {
        Some(given) => given.to_vec(),
        None => resolvers(Path::new(RESOLV_CONF))?,
    };
    let mut seen = std::collections::HashSet::new();
    dns.retain(|ip| seen.insert(ip.clone()));
    dns.sort_by_key(|ip| (ip.version(), ip.value()));
    Ok(Allowed { allow: pairs, dns })
}

fn set_body(text: String) -> String {
    if text.is_empty() {
        String::new()
    } else {
        format!(" elements = {{ {text} }};")
    }
}

/// The elements of an nft set: the items of `version`, addresses or networks as they are.
fn elements<T: ToString>(items: &[T], versions: impl Fn(&T) -> u8, version: u8) -> String {
    set_body(items.iter().filter(|i| versions(i) == version).map(|i| i.to_string()).collect::<Vec<_>>().join(", "))
}

/// The elements of an nft pair set: (network, port) pairs as `network . port`, the networks
/// of one port collapsed (an interval set refuses overlaps).
fn pair_elements(items: &[(Net, i64)], version: u8) -> String {
    let mut by_port = std::collections::HashMap::<i64, Vec<Net>>::new();
    for (net, port) in items.iter().filter(|(net, _)| net.version() == version) {
        by_port.entry(*port).or_default().push(net.clone());
    }
    let mut by_port: Vec<_> = by_port.into_iter().collect();
    by_port.sort_unstable_by_key(|(port, _)| *port);
    let mut chosen = Vec::new();
    for (port, nets) in &by_port {
        for n in collapse(nets) {
            if n.prefix == n.max_prefix() {
                chosen.push(format!("{} . {port}", n.address));
            } else {
                chosen.push(format!("{n} . {port}"));
            }
        }
    }
    set_body(chosen.join(", "))
}

/// `len(Path(cgroup).parts)`
fn path_parts(cgroup: &str) -> usize {
    Path::new(cgroup).components().filter(|c| !matches!(c, Component::CurDir)).count()
}

/// The nftables script that installs (atomically replacing) the fleet's harness egress
/// rules. `cgroup`: the harness group's path below the cgroup root; `slot`: the fleet's
/// network slot (None: a fleet without VMs, which reaches no VM); `allow`: `allowed`.
/// Pure; unit-tested as text, the kernel's matching by test_network_policy_kernel.
pub fn rules(uid: &str, cgroup: &str, slot: Option<u8>, allow: &Allowed) -> String {
    let name = table(uid);
    let level = path_parts(cgroup);
    let (private4, private6) = egress::not_public();
    let mut lines = vec![
        format!("table inet {name} {{}}"),
        format!("delete table inet {name}"),
        format!("table inet {name} {{"),
        format!("\tset private4 {{ type ipv4_addr; flags interval;{} }}", elements(private4, Net::version, 4)),
        format!("\tset private6 {{ type ipv6_addr; flags interval;{} }}", elements(private6, Net::version, 6)),
        format!("\tset allow4 {{ type ipv4_addr . inet_service; flags interval;{} }}", pair_elements(&allow.allow, 4)),
        format!("\tset allow6 {{ type ipv6_addr . inet_service; flags interval;{} }}", pair_elements(&allow.allow, 6)),
        format!("\tset dns4 {{ type ipv4_addr;{} }}", elements(&allow.dns, Ip::version, 4)),
        format!("\tset dns6 {{ type ipv6_addr;{} }}", elements(&allow.dns, Ip::version, 6)),
        "\tchain output {".to_string(),
        "\t\ttype filter hook output priority filter; policy accept;".to_string(),
        "\t\tct state established,related accept".to_string(),
        format!("\t\tsocket cgroupv2 level {level} \"{cgroup}\" jump harness"),
        "\t}".to_string(),
        "\tchain harness {".to_string(),
        "\t\tip daddr . tcp dport @allow4 accept".to_string(),
        "\t\tip6 daddr . tcp dport @allow6 accept".to_string(),
        "\t\tmeta l4proto { tcp, udp } th dport 53 ip daddr @dns4 accept".to_string(),
        "\t\tmeta l4proto { tcp, udp } th dport 53 ip6 daddr @dns6 accept".to_string(),
    ];
    if let Some(slot) = slot {
        lines.push(format!("\t\tip daddr 10.{slot}.0.0/16 tcp dport {SSH_PORT} accept"));
    }
    lines.extend(
        ["\t\tfib daddr type local drop", "\t\tip daddr @private4 drop", "\t\tip6 daddr @private6 drop", "\t}", "}"]
            .iter()
            .map(|l| l.to_string()),
    );
    lines.join("\n") + "\n"
}

/// The fleet's network slot, from its VMs' addresses (10.<slot>.g.h); None without VMs.
pub fn slot_of(addresses: Option<&AddressMap>) -> Result<Option<u8>> {
    addresses.and_then(|map| map.values().next())
        .map(|address| address.ip().map(|ip| ip.octets()[1]))
        .transpose()
}

/// Install the fleet's harness egress rules for its harness cgroup `group` (it must
/// exist: the kernel resolves it now); `spec`: the fleet's, for its own model endpoints.
/// A failure stops the start: no harness runs without them. A group outside the cgroup
/// filesystem, or one that does not exist, is no harness cgroup: there is nothing to match.
pub fn apply(
        uid: &str,
    group: &Path,
    addresses: Option<&AddressMap>,
    config: &HarnessPlatform,
    endpoints: &FleetEndpoints,
) -> Result<Option<String>> {
    use std::os::unix::ffi::OsStrExt;
    let root = crate::files::lexical_path(&std::path::PathBuf::from(CGROUP_FS));
    let group = crate::files::lexical_path(group);
    let double = |p: &Path| p.as_os_str().as_bytes().starts_with(b"//");
    if double(&root) != double(&group) { return Ok(None); }
    let Ok(relative) = group.strip_prefix(&root) else { return Ok(None) };
    if !group.is_dir() {
        return Ok(None);
    }
    let relative = relative.to_str().ok_or_else(|| Error::UnicodeEncode(
        format!("Cgroup path is not UTF-8: {}", group.display())
    ))?;
    let relative = if relative.is_empty() { "." } else { relative };
    let script = rules(uid, relative, slot_of(addresses)?, &allowed(config, None, endpoints.urls())?);
    run(&sv!["nft", "-f", "-"], &RunOpts::new().input(script.clone()))?;
    Ok(Some(script))
}
