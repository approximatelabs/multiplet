//! Published ports (``network.ports``): which host bindings a fleet may ask for.
//!
//! A published port is a DNAT rule on the node: ``hostIP:hostPort`` is rewritten to
//! the guest. Two layers decide whether a binding is allowed.
//!
//! The grammar (``host_ip``, ``MAX_PER_FLEET``; applied by ``fleet.normalize``)
//! refuses addresses no node may ever hand to a tenant, whatever its configuration:
//! unspecified, loopback, link-local, multicast, broadcast and reserved addresses, and
//! the node's fleet networks (``FLEET_NETWORKS``: every fleet's guests and its
//! gateway and NFS addresses live there). A loopback binding would capture or
//! blackhole the node's own local services (the admin API, model health scrapes);
//! a gateway binding would sit on another fleet's host side.
//!
//! The node's policy (``errors``; derived from its platform config by the node and
//! applied at submit, at reservation and again before the rules are written) admits
//! only the operator's publish addresses and refuses the node's own service ports and
//! any binding past its per-fleet cap. A node with no publish addresses publishes
//! nothing (``max_published_ports`` 0).
use serde_json::Value;
use std::net::Ipv4Addr;
use std::sync::LazyLock;

/// The grammar's cap on one fleet's bindings (whatever a node allows): every binding is a
/// few whole-table iptables runs under the node-wide xtables lock.
pub static MAX_PER_FLEET: LazyLock<i64> = LazyLock::new(|| crate::limit_registry::limit("max_published_ports").hard_max as i64);

/// Every reason the node's policy refuses these VMs' published ports.
///
/// `addresses`: the node's publish addresses; `reserved_ports`: host ports the node keeps
/// for itself, on every address; `max_ports`: the node's per-fleet cap. Messages do not
/// list the node's addresses.
pub fn errors(vms: &Value, addresses: &[String], reserved_ports: &[i64], max_ports: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut count = 0;
    for vm in vms.as_array().into_iter().flatten() {
        let Some(ports) = vm.pointer("/network/ports").and_then(Value::as_array).filter(|p| !p.is_empty()) else { continue };
        if addresses.is_empty() {
            return vec!["this node does not publish ports (no publish addresses are configured)".into()];
        }
        count += ports.len();
        let id = &vm["id"];
        let vm_id = id.as_str().map_or_else(|| std::borrow::Cow::Owned(id.to_string()), std::borrow::Cow::Borrowed);
        for port in ports {
            let host = &port["hostIP"];
            match host_ip(host) {
                Err(problem) => out.push(format!("VM {vm_id}: {problem}")),
                Ok(ip) if !addresses.iter().any(|a| host == a.as_str()) => {
                    out.push(format!("VM {vm_id}: published port hostIP {ip} is not one of this node's publish addresses"));
                }
                Ok(_) => {}
            }
            if let Some(number) = port["hostPort"].as_i64().filter(|n| reserved_ports.contains(n)) {
                out.push(format!("VM {vm_id}: published host port {number} is reserved for the node's own services"));
            }
        }
    }
    if count > max_ports {
        out.insert(0, format!("{count} published ports exceeds the limit {max_ports}"));
    }
    let mut seen = std::collections::HashSet::new();
    out.retain(|m| seen.insert(m.clone()));
    out
}

/// A publishable host address in canonical dotted-quad form.
pub fn host_ip(value: &Value) -> Result<Ipv4Addr, &'static str> {
    let ip = match value {
        Value::String(t) => t.parse::<Ipv4Addr>().ok(),
        Value::Number(n) => n.as_u64().and_then(|n| u32::try_from(n).ok()).map(Ipv4Addr::from),
        _ => None,
    };
    let Some(ip) = ip else {
        return Err("published port hostIP must be an explicit IPv4 address");
    };
    let oct = ip.octets();
    Err(if value.as_str() != Some(ip.to_string().as_str()) {
        "published port hostIP must be an explicit IPv4 address in dotted-quad form"
    } else if ip.is_unspecified() || ip.is_multicast() || ip == Ipv4Addr::BROADCAST {
        "published port hostIP must be an explicit unicast IPv4 address"
    } else if ip.is_loopback() {
        "published port hostIP cannot be a loopback address: it would capture the node's own local services"
    } else if ip.is_link_local() {
        "published port hostIP cannot be a link-local address"
    } else if oct[0] >= 240 || oct[0] == 0 {
        "published port hostIP cannot be a reserved address"
    } else if oct[0] == 10 && oct[1] >= 128 {
        "published port hostIP cannot be in the node's fleet networks (guest and gateway addresses)"
    } else {
        return Ok(ip);
    })
}
