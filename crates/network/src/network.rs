//! Per-fleet network devices and packet policy.
//!
//! Every VM's tap is a point-to-point link, routed: no bridge. The host holds each
//! VM's /32 route via its tap and answers its ARP (proxy ARP), so every packet a VM
//! sends, to the gateway, a peer or the internet, passes the host's own policy.
//! The fleet's gateway addresses (one per /24 of 250 VMs, as the guests are
//! configured) live on one dummy device. Removing a bridge port waits for an RCU
//! grace period under rtnl: tens of milliseconds a VM, so a 2048-VM fleet's taps took
//! over a minute to delete. A tap that is no port takes about 3 ms.
//!
//! Each VM has its own network namespace (the jailed VMM joins it), named
//! after its tap. The host-side link keeps the tap's name (`mt<fleet><index>`), so
//! every host rule, route, guard, shaper and proxy-ARP setting above still applies
//! to it unchanged; it is now one end of a veth pair. Inside the namespace the other
//! end (`eth0`) and the VMM's tap (`tap0`) are joined by tc mirred redirects in
//! both directions: a layer-2 wire with no addresses, routes, ARP or forwarding of
//! its own, so the namespace adds no policy and the host sees the guest's frames as
//! before.
//!
//! ```text
//!     host: route 10.s.g.h/32 dev mtXXXXXXXIIII (proxy ARP, guards, tc shaping)
//!             veth  mtXXXXXXXIIII  <->  eth0  [netns mtXXXXXXXIIII]
//!                                           eth0 <-mirred-> tap0 <- jailed VMM
//! ```

use crate::effects::{run, Progress, RunOpts};
use crate::error::{Error, Result};
use crate::policy::{Audience, Vm, VmNetwork};
use crate::ports;
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::net::Ipv4Addr;
use indexmap::{IndexMap, IndexSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

// All Multiplet projects share both the mutation lock and its quiet interval.
// Parallelism alone still produces continuous churn and can starve getifaddrs()
// and netlink route dumps used by SSH login summaries and sudo policy setup.
// The path is shared by every running node process and must not change.
pub const LINK_LOCK: &str = "/run/fleet-fleet-ip.lock";
// The project lease pool: one 10.<slot>.0.0/16 per project, 112 slots.
// The node API's capacity.network_slots counts from this range.
pub const LEASE_SLOTS: std::ops::Range<i64> = 128..240;
// Seconds: a tap batch slower than this (its quiet interval aside) is logged with its parts
// (latency doctrine: a thousand taps can take a large share of a start or resume).
pub const TAP_BATCH_BUDGET: f64 = 1.0;
// Every guest's tap, for host-wide rules (iptables interface wildcard).
pub const GUESTS: &str = "mt+";
// Per-VM network namespaces (`ip netns`), and the markers that record a
// namespace's wiring as complete (the namespace's inode: a new namespace of the
// same name is not complete until wired).
pub const NETNS: &str = "/run/netns";
pub const WIRED: &str = "/run/multiplet-jail/net";
pub const INSIDE_TAP: &str = "tap0";
pub const INSIDE_LINK: &str = "eth0";

pub(crate) const SYS_NET: &str = "/sys/class/net";
const PROC_SYS: &str = "/proc/sys";

/// The `change` callable `link_batch` yields: `run`, remembering that the host
/// network was changed.
pub struct Change {
    changed: AtomicBool,
}

impl Change {
    pub fn run(&self, argv: &[String], opts: &RunOpts) -> Result<String> {
        self.changed.store(true, Ordering::SeqCst);
        run(argv, opts)
    }
}

pub(crate) fn with_link_lock<T>(body: impl FnOnce() -> Result<T>) -> Result<T> {
    let lock = crate::effects::lock(std::path::Path::new(LINK_LOCK))?;
    let result = body();
    crate::error::finish(result, crate::files::close_file(lock))
}

/// Finish a bounded burst, then leave the host network alone before unlocking.
///
/// Callers must join all their mutation workers inside this context, including
/// on error. The quiet interval is held against other Multiplet projects too.
/// Commands may have partial effects on failure, so failures also settle.
pub fn link_batch<T>(body: impl FnOnce(&Change) -> Result<T>) -> Result<T> {
    with_link_lock(|| {
        let change = Change { changed: AtomicBool::new(false) };
        body(&change)
    })
}

impl Drop for Change {
    fn drop(&mut self) {
        if self.changed.load(Ordering::SeqCst) {
            crate::files::sleep(multiplet_config::get().network.link_quiet_s);
        }
    }
}

pub const PRIVATE: [&str; 10] = [
    "0.0.0.0/8",
    "10.0.0.0/8",
    "100.64.0.0/10",
    "127.0.0.0/8",
    "169.254.0.0/16",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "198.18.0.0/15",
    "224.0.0.0/4",
    "240.0.0.0/4",
];

/// iptables in `table`. `check` fails the call when the command exits non-zero.
pub fn ipt(args: &[String], table: &str, check: bool) -> Result<String> {
    let mut argv = sv!["iptables", "-w", "10", "-t", table];
    argv.extend(args.iter().cloned());
    run(&argv, &RunOpts::new().check(check))
}

/// Add the rule unless it is already present. `first` inserts at the head of the chain.
pub fn rule(chain: &str, args: &[String], table: &str, first: bool) -> Result<()> {
    let mut probe = sv!["iptables", "-w", "10", "-t", table, "-C", chain];
    probe.extend(args.iter().cloned());
    if crate::effects::probe(&probe)? != 0 {
        let mut add = sv![if first { "-I" } else { "-A" }, chain];
        add.extend(args.iter().cloned());
        crate::network::ipt(&add, table, true)?;
    }
    Ok(())
}

/// Host-wide mangle PREROUTING guard dropping non-guest traffic to `0.0.0.0:FLEET_API_PORT`.
pub fn fleet_api_guard_args() -> Vec<String> {
    sv![
        "!",
        "-i",
        GUESTS,
        "-p",
        "tcp",
        "--dport",
        FLEET_API_PORT.to_string(),
        "-m",
        "addrtype",
        "--dst-type",
        "LOCAL",
        "-m",
        "conntrack",
        "--ctstate",
        "NEW",
        "-j",
        "DROP"
    ]
}

pub fn global_rules() -> Result<()> {
    for chain in ["MP-INPUT", "MP-FORWARD"] {
        crate::network::ipt(&sv!["-N", chain], "filter", false)?;
    }
    crate::network::rule("INPUT", &sv!["-i", GUESTS, "-j", "MP-INPUT"], "filter", true)?;
    crate::network::rule("FORWARD", &sv!["-i", GUESTS, "-j", "MP-FORWARD"], "filter", true)?;
    crate::network::rule("FORWARD", &sv!["-o", GUESTS, "-j", "MP-FORWARD"], "filter", true)?;
    // Separate chains never accept unrelated traffic. Per-project jumps are inserted ahead.
    crate::network::rule("MP-INPUT", &sv!["-j", "DROP"], "filter", false)?;
    crate::network::rule("MP-FORWARD", &sv!["-j", "DROP"], "filter", false)?;
    // The per-fleet egress proxies listen on every host address (a fleet over 250
    // VMs has several gateways). Only guests, arriving on their mt+ taps and then
    // admitted per fleet in its own input chain, may open a connection to one;
    // from the LAN or tailnet they would be open intercepting proxies egressing
    // as the fleet. In mangle PREROUTING, so a filter INPUT ACCEPT inserted
    // ahead of ours (tailscale's ts-input) cannot bypass it.
    let proxies = sv![
        "-p",
        "tcp",
        "--dport",
        format!(
            "{}:{}",
            crate::egress::PROXY_PORT_BASE,
            crate::egress::PROXY_PORT_BASE + crate::egress::PROXY_PORT_SPAN - 1
        ),
        "-m",
        "addrtype",
        "--dst-type",
        "LOCAL",
        "-m",
        "conntrack",
        "--ctstate",
        "NEW",
        "-j",
        "DROP"
    ];
    let mut guard = sv!["!", "-i", GUESTS];
    guard.extend(proxies.iter().cloned());
    crate::network::rule("PREROUTING", &guard, "mangle", true)?;
    // The same for the proxies' resolvers (UDP, on WireGuard nodes).
    let udp: Vec<String> = guard.iter().map(|w| if w == "tcp" { "udp".to_owned() } else { w.clone() }).collect();
    crate::network::rule("PREROUTING", &udp, "mangle", true)?;
    // The fleet.internal listener binds 0.0.0.0:FLEET_API_PORT because each
    // fleet's gateway lives on its own /24. Only guests on mt+ taps (further
    // scoped per fleet by its nftables DNAT and input chain) may connect to it;
    // dropping non-mt+ traffic in mangle PREROUTING prevents LAN or tailnet
    // peers from reaching it even when filter INPUT accepts them ahead of ours.
    crate::network::rule("PREROUTING", &fleet_api_guard_args(), "mangle", true)?;
    // Guests used to arrive on mp+ bridges: that rule would now drop them.
    let mut old = sv!["-D", "PREROUTING", "!", "-i", "mp+"];
    old.extend(proxies.iter().cloned());
    crate::network::ipt(&old, "mangle", false)?;
    for chain in ["INPUT", "FORWARD"] {
        // There is no IPv6 guest service in this version; prevent alternate-route bypass.
        let args = sv!["ip6tables", "-w", "10", "-C", chain, "-i", GUESTS, "-j", "DROP"];
        if crate::effects::probe(&args)? != 0 {
            run(&sv!["ip6tables", "-w", "10", "-I", chain, "-i", GUESTS, "-j", "DROP"], &RunOpts::new())?;
        }
    }
    Ok(())
}

pub type AddressMap = IndexMap<String, Address>;

/// A row of the network section's address map (network::record). Keep the bridge-era fields
/// readable so a fleet can be rebased before its settings are reapplied.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct Address {
    #[serde(default, deserialize_with = "crate::lenient::opt_u32", skip_serializing_if = "Option::is_none")]
    pub index: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ip: Option<Ipv4Addr>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gateway: Option<Ipv4Addr>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subnet: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tap: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mac: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ports: Option<Vec<crate::policy::PublishedPort>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub isolated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub share: Option<std::path::PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub routed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guard: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bridge: Option<String>,
    /// The WireGuard tunnel the VM leaves by (wireguard.rs), when the node has them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit: Option<crate::wireguard::Exit>,
}

impl Address {
    pub fn tap(&self) -> Result<&str> {
        self.tap.as_deref().ok_or_else(|| Error::Key("tap".into()))
    }

    pub fn ip(&self) -> Result<Ipv4Addr> {
        self.ip.ok_or_else(|| Error::Key("ip".into()))
    }

    /// The hardware address of the host end of the VM's link, given when the link is made. A link made
    /// without one starts with a random address that the host's device manager replaces a moment later
    /// (a long moment while hundreds of links are being made); a guest that resolved its gateway in
    /// between keeps sending to an address nobody owns, and its first mounts stall for most of a minute.
    pub fn link_mac(&self) -> Result<String> {
        let [_, slot, group, host] = self.ip()?.octets();
        Ok(format!("02:ac:{slot:02x}:{group:02x}:{host:02x}:02"))
    }

    pub(crate) fn has_ports(&self) -> bool {
        self.ports.as_ref().is_some_and(|ports| !ports.is_empty())
    }

    fn gateway(&self) -> Result<Ipv4Addr> {
        self.gateway.ok_or_else(|| Error::Key("gateway".into()))
    }

    pub(crate) fn index(&self) -> Result<u32> {
        self.index.ok_or_else(|| Error::Key("index".into()))
    }

    fn locate(&mut self, slot: u8, index: u32) -> Result<()> {
        let group = (index / 250 + 1).try_into().ok().filter(|&group| group < 255)
            .ok_or_else(|| Error::control("project network exhausted"))?;
        let host = (index % 250 + 2) as u8;
        self.ip = Some(Ipv4Addr::new(10, slot, group, host));
        self.gateway = Some(Ipv4Addr::new(10, slot, group, 1));
        self.subnet = Some(format!("10.{slot}.{group}.0/24"));
        self.mac = Some(format!("02:ac:{slot:02x}:{group:02x}:{host:02x}:01"));
        Ok(())
    }
}

pub(crate) fn address_of<'a>(addresses: &'a AddressMap, vm: &str) -> Result<&'a Address> {
    addresses.get(vm).ok_or_else(|| Error::Key(vm.into()))
}

/// Move a project's addresses to another slot, keeping each VM's index and tap.
pub fn rebase(addresses: &AddressMap, slot: u8) -> Result<AddressMap> {
    let mut moved = addresses.clone();
    for row in moved.values_mut() {
        row.locate(slot, row.index()?)?;
    }
    Ok(moved)
}

/// Allocate new addresses after the last index in the cumulative fleet history.
pub fn address_map(uid: &str, slot: u8, vms: &[Vm], existing: Option<&AddressMap>) -> Result<AddressMap> {
    let mut addresses = existing.cloned().unwrap_or_default();
    let mut next = 0;
    for row in addresses.values() {
        next = next.max(row.index()?.saturating_add(1));
    }
    for vm in vms {
        let row = match addresses.entry(vm.id.clone()) {
            indexmap::map::Entry::Occupied(entry) => entry.into_mut(),
            indexmap::map::Entry::Vacant(entry) => {
                let mut row = Address {
                    index: Some(next),
                    tap: Some(format!("mt{}{next:04x}", prefix(uid, 7))),
                    ..Address::default()
                };
                row.locate(slot, next)?;
                next += 1;
                entry.insert(row)
            }
        };
        if !vm.network.ports.is_empty() {
            row.ports = Some(vm.network.ports.clone());
        }
    }
    Ok(addresses)
}

/// Record peer isolation and private volume paths, clearing the old bridge flags.
pub fn apply_network(addresses: &mut AddressMap, peer_network: bool, private: bool) {
    for (id, row) in addresses {
        row.isolated = (!peer_network).then_some(true);
        row.share = private.then(|| PathBuf::from(format!("vms/{id}")));
        row.routed = None;
        row.guard = None;
        row.bridge = None;
    }
}

pub fn isolated_fleet(vms: &[Vm], addresses: &AddressMap) -> Result<bool> {
    for vm in vms {
        if address_of(addresses, &vm.id)?.isolated != Some(true) {
            return Ok(false);
        }
    }
    Ok(!vms.is_empty())
}

/// A tap answers ARP for the gateway and every other VM at once (proxy ARP
/// without the default 0.8 s proxy delay) and carries no IPv6.
pub fn tap_sysctls(tap: &str) -> Vec<(String, String)> {
    vec![
        (format!("net/ipv4/conf/{tap}/proxy_arp"), "1".to_string()),
        (format!("net/ipv4/neigh/{tap}/proxy_delay"), "0".to_string()),
        (format!("net/ipv6/conf/{tap}/disable_ipv6"), "1".to_string()),
    ]
}

/// `ip -batch` lines that bring a configured tap up and route its VM through it.
pub fn tap_lines(address: &Address) -> Result<String> {
    let (tap, ip, gateway) = (address.tap()?, address.ip()?, address.gateway()?);
    Ok(format!("link set {tap} up\nroute replace {ip}/32 dev {tap} src {gateway}\n"))
}

fn prefix(text: &str, count: usize) -> String {
    text.chars().take(count).collect()
}

/// The dummy device holding the fleet's gateway addresses.
pub fn gateway_device(uid: &str) -> String {
    format!("mp{}", prefix(uid, 7))
}

pub fn fleet_taps(uid: &str) -> String {
    format!("mt{}", prefix(uid, 7))
}

/// The fleet's nftables table that drops what a VM sends from another address.
pub fn guard_table(uid: &str) -> String {
    format!("mpg_{}", prefix(uid, 10))
}

/// The nftables script that installs (atomically replacing) the fleet's source
/// guard: a packet from a tap must carry that VM's own address, or it is dropped
/// before routing; and its connection bound: a packet from a tap that would open a
/// connection is dropped while its source (the VM, by the guard) already has
/// `network.vm_connections_max` tracked (the host table is shared: without a bound one VM
/// opening flows to many ports filled it, and new flows failed node-wide) (chain `flows`, after connection tracking). Pure;
/// unit-tested as text; the kernel's counting only by test_network_policy_kernel.
pub fn guard_rules(uid: &str, vms: &[Vm], addresses: &AddressMap) -> Result<String> {
    guard_rules_bounded(uid, vms, addresses, multiplet_config::get().network.vm_connections_max)
}

/// `guard_rules` with a bound of `connections_max` connections per VM.
pub fn guard_rules_bounded(
    uid: &str,
    vms: &[Vm],
    addresses: &AddressMap,
    connections_max: u64,
) -> Result<String> {
    let table = guard_table(uid);
    let mut pairs = Vec::new();
    for v in vms {
        let address = &address_of(addresses, &v.id)?;
        pairs.push(format!("\"{}\" . {}", address.tap()?, address.ip()?));
    }
    let pairs = pairs.join(", ");
    let elements = if pairs.is_empty() { String::new() } else { format!(" elements = {{ {pairs} }};") };
    let taps = fleet_taps(uid);
    Ok([
        format!("table ip {table} {{}}"),
        format!("delete table ip {table}"),
        format!("table ip {table} {{"),
        format!("\tset own {{ type ifname . ipv4_addr;{elements} }}"),
        "\tset flows { type ipv4_addr; size 65535; flags dynamic; }".to_string(),
        "\tchain guard {".to_string(),
        "\t\ttype filter hook prerouting priority raw; policy accept;".to_string(),
        format!("\t\tiifname \"{taps}*\" iifname . ip saddr != @own drop"),
        "\t}".to_string(),
        "\tchain flows {".to_string(),
        "\t\ttype filter hook prerouting priority mangle; policy accept;".to_string(),
        format!("\t\tiifname \"{taps}*\" ct state new add @flows {{ ip saddr ct count over {connections_max} }} drop"),
        "\t}".to_string(),
        "}".to_string(),
    ]
    .join("\n")
        + "\n")
}

/// The fleet's nftables table: its VM-to-VM policy (per-VM peers and expose).
pub fn peer_table(uid: &str) -> String {
    format!("mp_{}", prefix(uid, 10))
}

#[derive(Default)]
struct NamedSets {
    lines: Vec<String>,
    audiences: HashMap<Audience, String>,
    counts: HashMap<char, usize>,
}

impl NamedSets {
    fn add(&mut self, kind: char, description: impl std::fmt::Display, mut ips: Vec<std::net::Ipv4Addr>) -> String {
        let count = self.counts.entry(kind).or_default();
        let name = format!("{kind}{count}");
        *count += 1;
        ips.sort();
        let body = if ips.is_empty() {
            String::new()
        } else {
            let elements = ips.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ");
            format!(" elements = {{ {elements} }};")
        };
        self.lines.push(format!("\t# {kind} {description}"));
        self.lines.push(format!("\tset {name} {{ type ipv4_addr;{body} }}"));
        format!("@{name}")
    }

    fn audience(&mut self, key: &Audience, members: impl FnOnce() -> Vec<std::net::Ipv4Addr>) -> String {
        if let Some(name) = self.audiences.get(key) {
            return name.clone();
        }
        let name = self.add('a', key, members());
        self.audiences.insert(key.clone(), name.clone());
        name
    }
}

/// The nftables script that installs (atomically replacing) the fleet's
/// VM-to-VM policy. Pure; unit-tested.
///
/// A connection from VM `s` to VM `d` is allowed when `d` carries a group
/// in `s`'s `peers` (or `peers` is `all`), or `d` exposes the port to an
/// audience that `s` is in. Rules are directional: `peers` says whom a VM
/// may open connections to, and replies flow because the connection is
/// established. A connection nobody allows is dropped, ICMP included.
///
/// The table has its own forward hook, separate from the iptables chains: a
/// packet must be accepted by both, and a drop in either is final. The fleet's
/// iptables chain accepts VM-to-VM traffic in this mode (`setup`), so this
/// table decides. Each audience is one address set (the VMs carrying any of its
/// groups), so the rule count grows with the number of distinct audiences, not
/// with the number of VMs.
pub fn peer_rules(uid: &str, slot: i64, vms: &[Vm], addresses: &AddressMap) -> Result<String> {
    if let Some(issue) = ports::expose_issues(vms).into_iter().next() {
        return Err(Error::control(issue));
    }
    let cidr = format!("10.{slot}.0.0/16");
    let table = peer_table(uid);
    let mut by_id = IndexMap::new();
    for vm in vms {
        let row = address_of(addresses, &vm.id)?;
        let ip = row.ip()?;
        by_id.insert(&vm.id, (ip, &vm.network));
    }
    let mut sets = NamedSets::default();
    let mut rules = Vec::new();
    let members = |audience: &Audience| {
        let Audience::Groups(wanted) = audience else { return Vec::new() };
        by_id.values()
            .filter(|(_, net)| net.groups.iter().any(|group| wanted.contains(group)))
            .map(|(ip, _)| *ip)
            .collect()
    };

    let mut by_peers = IndexMap::<_, Vec<_>>::new();
    let mut by_port = IndexMap::<_, Vec<_>>::new();
    for (ip, net) in by_id.values() {
        by_peers.entry(net.peers.as_ref().unwrap_or(&Audience::ALL)).or_default().push(*ip);
        for port in net.expose.iter().flatten() {
            by_port.entry(port).or_default().push(*ip);
        }
    }
    for (peers, sources) in by_peers {
        if *peers == Audience::NONE {
            continue;
        }
        let src = sets.add('s', peers, sources);
        if *peers == Audience::ALL {
            rules.push(format!("ip saddr {src} accept"));
        } else {
            let audience = sets.audience(peers, || members(peers));
            rules.push(format!("ip saddr {src} ip daddr {audience} accept"));
        }
    }
    for (expose, targets) in by_port {
        let (port, protocol, to) = (expose.port, expose.protocol, &expose.to);
        let dst = sets.add('e', format_args!("{protocol}/{port} to {to}"), targets);
        let matched = format!("ip daddr {dst} {protocol} dport {port}");
        if *to == Audience::ALL {
            rules.push(format!("{matched} accept"));
        } else {
            let audience = sets.audience(to, || members(to));
            rules.push(format!("ip saddr {audience} {matched} accept"));
        }
    }
    let mut lines = vec![format!("table ip {table} {{}}"), format!("delete table ip {table}"), format!("table ip {table} {{")];
    lines.extend(sets.lines);
    lines.push("\tchain forward {".to_string());
    lines.push("\t\ttype filter hook forward priority 0; policy accept;".to_string());
    lines.push(format!("\t\tip saddr != {cidr} return"));
    lines.push(format!("\t\tip daddr != {cidr} return"));
    lines.push("\t\tct state established,related accept".to_string());
    lines.extend(rules.iter().map(|r| format!("\t\t{r}")));
    lines.push("\t\tdrop".to_string());
    lines.push("\t}".to_string());
    // A packet routed back out of the link it came in on makes the host
    // send an ICMP redirect (send_redirects is or-ed with conf.all). It
    // would only repeat that the peer is on-link; do not send it.
    lines.push("\tchain output {".to_string());
    lines.push("\t\ttype filter hook output priority 0; policy accept;".to_string());
    lines.push(format!("\t\tip daddr {cidr} icmp type redirect drop"));
    lines.push("\t}".to_string());
    lines.push("}".to_string());
    Ok(lines.join("\n") + "\n")
}

/// The host-side unprivileged port for the `fleet.internal` service-account bridge.
/// Authorized VMs reach it on `http://fleet.internal` (10.<slot>.0.1:80), transparently
/// redirected here by the per-fleet nftables `fleet_api` chain and admitted in `inp` by source IP.
pub const FLEET_API_PORT: u16 = 8119;

/// The fleet's NFS server address, on its gateway device: the group
/// gateways are 10.<slot>.<1..254>.1, so 10.<slot>.0.1 is never one of them.
pub fn nfs_address(slot: i64) -> String {
    format!("10.{slot}.0.1")
}

/// Optional nftables dstnat chain appended into `guard_table(uid)` when one or more VMs have
/// `fleetApi` scopes enabled: redirects `10.<slot>.0.1:80` -> `:FLEET_API_PORT` strictly for
/// authorized VM source IPs. Deleted atomically with `guard_table(uid)` on teardown.
pub fn fleet_api_nat_rules(
    uid: &str,
    slot: i64,
    vms: &[Vm],
    addresses: &AddressMap,
) -> Result<Option<String>> {
    let mut allowed = Vec::new();
    for v in vms {
        if !v.fleet_api.is_empty() {
            allowed.push(address_of(addresses, &v.id)?.ip()?);
        }
    }
    if allowed.is_empty() {
        return Ok(None);
    }
    allowed.sort();
    allowed.dedup();
    let table = guard_table(uid);
    let taps = fleet_taps(uid);
    let target = nfs_address(slot);
    let sources = allowed.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ");
    Ok(Some(format!(
        "table ip {table} {{\n\
         \tchain fleet_api {{\n\
         \t\ttype nat hook prerouting priority dstnat; policy accept;\n\
         \t\tiifname \"{taps}*\" ip saddr {{ {sources} }} ip daddr {target} tcp dport 80 dnat to {target}:{FLEET_API_PORT}\n\
         \t}}\n\
         }}\n"
    )))
}

/// `publish`: the node's publish policy (ports.policy of the platform
/// config); None publishes nothing. Checked before any rule is touched. `name`: the record
/// names (and forgets) each WireGuard link as it is brought up (and removed); everything
/// else this creates is `planned`, named before the call.
pub fn setup(
        uid: &str,
    slot: i64,
    vms: &[Vm],
    addresses: &AddressMap,
    publish: Option<&ports::Policy>,
    name: crate::wireguard::Names,
) -> Result<Option<crate::wireguard::Assigned>> {
    let default_policy = ports::Policy::default();
    let publish = publish.unwrap_or(&default_policy);
    ports::check(vms, publish)?;
    crate::network::global_rules()?;
    let stem = format!("MP{}", prefix(uid, 10).to_uppercase());
    let inp = format!("{stem}I");
    let fwd = format!("{stem}F");
    for chain in [&inp, &fwd] {
        crate::network::ipt(&sv!["-N", chain], "filter", false)?;
        crate::network::ipt(&sv!["-F", chain], "filter", true)?;
    }
    let gateway = gateway_device(uid);
    link_batch(|change| {
        if !crate::files::path(SYS_NET, &[&gateway]).exists() {
            change.run(&sv!["ip", "link", "add", gateway, "type", "dummy"], &RunOpts::new())?;
        }
        change.run(&sv!["sysctl", "-q", "-w", format!("net.ipv6.conf.{gateway}.disable_ipv6=1")], &RunOpts::new())?;
        let gateways = vms.iter().map(|vm| Ok(address_of(addresses, &vm.id)?.gateway()?.to_string()))
            .collect::<Result<BTreeSet<_>>>()?;
        let mut input: String = gateways.iter()
            .map(|ip| format!("address replace {ip}/32 dev {gateway}\n")).collect();
        input += &format!("address replace {}/32 dev {gateway}\n", nfs_address(slot));
        input += &format!("link set {gateway} up\n");
        change.run(&sv!["ip", "-batch", "-"], &RunOpts::new().input(input))?;
        Ok(())
    })?;
    // Before any tap is up: a VM sends from its own address or not at all.
    run(
        &sv!["nft", "-f", "-"],
        &RunOpts::new().input(guard_rules_bounded(uid, vms, addresses, multiplet_config::get().network.vm_connections_max)?),
    )?;
    if let Some(api_nat) = fleet_api_nat_rules(uid, slot, vms, addresses)? {
        run(&sv!["nft", "-f", "-"], &RunOpts::new().input(api_nat))?;
    }
    // Before any NAT rule: with WireGuard egress, fleet traffic leaves only by its tunnels.
    let assigned = crate::wireguard::setup(uid, slot, vms, addresses, name)?;
    let taps_of = format!("{}+", fleet_taps(uid));
    crate::network::rule("MP-INPUT", &sv!["-i", taps_of, "-j", inp], "filter", true)?;
    crate::network::rule("MP-FORWARD", &sv!["-i", taps_of, "-j", fwd], "filter", true)?;
    crate::network::rule("MP-FORWARD", &sv!["-o", taps_of, "-j", fwd], "filter", true)?;
    let routed = vms.iter().any(|vm| vm.network.peers.is_some() || vm.network.expose.is_some());
    // Host-side services available to guests are only their fleet's NFS server and ICMP.
    // SSH replies remain allowed.
    crate::network::ipt(&sv!["-A", inp, "-m", "conntrack", "--ctstate", "ESTABLISHED,RELATED", "-j", "ACCEPT"], "filter", true)?;
    crate::network::ipt(&sv!["-A", inp, "-p", "tcp", "-d", nfs_address(slot), "--dport", "2049", "-j", "ACCEPT"], "filter", true)?;
    // Echo only to the fleet's own host addresses (its gateways and NFS address, all in
    // 10.<slot>/16): a VM never learns by ping which other fleets' gateways exist or
    // which other addresses the node has.
    crate::network::ipt(
        &sv!["-A", inp, "-p", "icmp", "--icmp-type", "echo-request", "-d", format!("10.{slot}.0.0/16"), "-j", "ACCEPT"],
        "filter",
        true,
    )?;
    // Proxy mode: a fleet whose policy forces egress through the per-fleet
    // intercepting proxy reaches it as a host service on its gateway at this
    // port. Admitting the port here (before the INPUT DROP) is what lets guests
    // talk to the proxy; it is scoped to this fleet because inp is only entered
    // from this fleet's taps, and to the fleet's own host addresses (10.<slot>/16),
    // as echo is: a guest reaches nothing else the node listens on at that port.
    // A WireGuard fleet: its internet VMs leave only through the proxy, by its explicit
    // port, its transparent relay or its resolver (the fleet's nftables table redirects
    // their TCP and DNS there, to the fleet's own address).
    let tunnels = assigned.as_ref().is_some_and(|a| a.addresses.values().any(|row| row.exit.is_some()));
    if tunnels {
        for (protocol, port) in [("tcp", crate::egress::relay_port(slot)?), ("udp", crate::egress::dns_port(slot)?)] {
            crate::network::ipt(
                &sv!["-A", inp, "-p", protocol, "-d", format!("10.{slot}.0.0/16"), "--dport", port, "-j", "ACCEPT"],
                "filter",
                true,
            )?;
        }
    }
    if tunnels || vms.iter().any(|vm| vm.network.uses_proxy()) {
        crate::network::ipt(
            &sv![
                "-A",
                inp,
                "-p",
                "tcp",
                "-d",
                format!("10.{slot}.0.0/16"),
                "--dport",
                crate::egress::proxy_port(slot)?,
                "-j",
                "ACCEPT"
            ],
            "filter",
            true,
        )?;
    }
    // Service-account bridge (`fleet.internal`): admit ONLY VMs explicitly granted `fleetApi`
    // scopes to reach the node's listener on 10.<slot>.0.1:FLEET_API_PORT (port 80 is
    // redirected here by `fleet_api_nat_rules` above). All other VMs hit the final DROP.
    for vm in vms {
        if !vm.fleet_api.is_empty() {
            let src = address_of(addresses, &vm.id)?.ip()?.to_string();
            crate::network::ipt(
                &sv![
                    "-A",
                    inp,
                    "-p",
                    "tcp",
                    "-s",
                    src,
                    "-d",
                    nfs_address(slot),
                    "--dport",
                    FLEET_API_PORT.to_string(),
                    "-j",
                    "ACCEPT"
                ],
                "filter",
                true,
            )?;
        }
    }
    crate::network::ipt(&sv!["-A", inp, "-j", "DROP"], "filter", true)?;
    let cidr = format!("10.{slot}.0.0/16");
    // No established flow can cross projects: both source and destination are checked first.
    // Every VM-to-VM packet is routed through here. peerNetwork false drops it.
    // The gateway addresses are the host's own (INPUT), so NFS, the proxy and
    // host SSH replies are unaffected. Per-VM peer policy: VM-to-VM traffic is
    // accepted here and decided by the fleet's nftables table (peer_rules),
    // installed first.
    if routed {
        run(&sv!["nft", "-f", "-"], &RunOpts::new().input(peer_rules(uid, slot, vms, addresses)?))?;
    }
    let verdict = if isolated_fleet(vms, addresses)? && !routed { "DROP" } else { "ACCEPT" };
    crate::network::ipt(&sv!["-A", fwd, "-s", cidr, "-d", cidr, "-j", verdict], "filter", true)?;
    ports::apply(uid, vms, addresses, &fwd, Some(publish))?;
    for private in PRIVATE {
        crate::network::ipt(&sv!["-A", fwd, "-s", cidr, "-d", private, "-j", "DROP"], "filter", true)?;
    }
    // Proxy-mode VMs get NO direct forward/NAT path: their only internet
    // route is the host proxy (admitted above), so the final DROP forces all
    // egress through it. Connection-audit VMs keep full NAT; conntrack logs
    // them (see driver.logger). This per-VM gate is also how "all or none"
    // is kept honest: an internet VM without proxy cannot forward for a
    // proxy VM because both are matched on their own source address.
    // A WireGuard fleet routes none of its VMs' packets out (no forward accept, no NAT): the
    // proxy is their only path, and everything else reaches the final DROP.
    let direct = vms.iter().filter(|vm| vm.network.direct() && !tunnels)
        .map(|vm| address_of(addresses, &vm.id)?.ip())
        .collect::<Result<Vec<_>>>()?;
    let present: HashSet<String> = if direct.is_empty() {
        HashSet::new()
    } else {
        crate::network::ipt(&sv!["-S", "POSTROUTING"], "nat", true)?.lines().map(|l| l.to_string()).collect()
    };
    let nat: Vec<String> = direct.iter().map(|ip| masquerade(slot, &ip.to_string())).filter(|rule| !present.contains(rule)).collect();
    // One transaction for every VM: four iptables runs per VM each rewrote the
    // whole ruleset, quadratic in the fleet (8,192 runs for 2048 VMs).
    let mut restore = String::from("*filter\n");
    for ip in &direct {
        restore += &format!(
            "-A {fwd} -s {ip} -j ACCEPT\n-A {fwd} -d {ip} -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT\n"
        );
    }
    restore += &format!("-A {fwd} -j DROP\nCOMMIT\n");
    if !nat.is_empty() {
        restore += "*nat\n";
        for r in &nat {
            restore += &format!("{r}\n");
        }
        restore += "COMMIT\n";
    }
    run(&sv!["iptables-restore", "-w", "10", "--noflush"], &RunOpts::new().input(restore))?;
    // One neighbour entry per tap, and netlink buffers for large batches.
    for (key, value) in [
        ("net.ipv4.neigh.default.gc_thresh3", 32768i64),
        ("net.ipv4.neigh.default.gc_thresh2", 16384),
        ("net.ipv4.neigh.default.gc_thresh1", 8192),
        ("net.core.rmem_max", 33554432),
    ] {
        let current = crate::files::path(PROC_SYS, &[&key.replace('.', "/")]);
        if current.exists() {
            let text = crate::files::read_text(&current)?;
            if parse_setting::<i64>(&text)? < value {
                run(&sv!["sysctl", "-q", "-w", format!("{key}={value}")], &RunOpts::new())?;
            }
        }
    }
    Ok(assigned)
}

pub fn write_sysctls(values: &[(String, String)]) -> Result<()> {
    for (key, value) in values {
        crate::files::write_text(&crate::files::path(PROC_SYS, &[key]), value)?;
    }
    Ok(())
}

pub fn netns_path(address: &Address) -> Result<PathBuf> {
    Ok(crate::files::path(NETNS, &[address.tap()?]))
}

/// `argv` run in the VM's network namespace, and only that one.
///
/// Not `ip -n`/`tc -n`: iproute2 also unshares a mount namespace and remounts
/// /sys for each call, copying every host mount (two per /run/netns entry) under
/// the kernel's global namespace lock, so per-VM cost grew with the namespaces
/// already on the host and the calls serialized (a few hundred milliseconds a
/// VM, minutes for a thousand). `nsenter --net` only joins the network namespace.
pub fn in_netns(address: &Address, argv: &[&str]) -> Result<Vec<String>> {
    let mut out = sv!["nsenter", format!("--net={}", netns_path(address)?.display())];
    out.extend(argv.iter().map(|a| a.to_string()));
    Ok(out)
}

/// `ip -batch` lines (run in the VM's namespace): the VMM's tap (its owner is set at each start,
/// the jailed VMM owns the tap) and the veth's inner end, with no IPv6 link-local addresses. Still down:
/// the mirred qdiscs go on first (`up_lines` after `mirror_lines`).
pub fn inside_lines() -> String {
    format!(
        "tuntap add dev {INSIDE_TAP} mode tap\n\
         link set dev {INSIDE_TAP} addrgenmode none\n\
         link set dev {INSIDE_LINK} addrgenmode none\n"
    )
}

/// `ip -batch` lines (run in the VM's namespace) that bring both ends up, once wired.
///
/// A qdisc grafted onto a device that is up deactivates it first, and that waits for an
/// RCU grace period (synchronize_net) under RTNL, so it serializes across every thread
/// and fleet on the host: two a VM when the links were up before their ingress qdiscs,
/// a large share of a VM's wiring, whatever the parallelism.
pub fn up_lines() -> String {
    format!("link set dev {INSIDE_TAP} up\nlink set dev {INSIDE_LINK} up\n")
}

/// `tc -batch` lines (run in the VM's namespace): every frame in on one end goes out the other.
pub fn mirror_lines() -> String {
    [(INSIDE_TAP, INSIDE_LINK), (INSIDE_LINK, INSIDE_TAP)]
        .iter()
        .map(|(a, b)| {
            format!(
                "qdisc add dev {a} ingress\n\
                 filter add dev {a} parent ffff: matchall action mirred egress redirect dev {b}\n"
            )
        })
        .collect()
}

fn netns_inode(address: &Address) -> Result<Option<String>> {
    match crate::files::inode(&netns_path(address)?) {
        Ok(inode) => Ok(Some(inode.to_string())),
        Err(e) if matches!(e.underlying(), Error::Os { .. } | Error::Gai(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// The VM's namespace exists, its wiring finished (marker = its inode) and the
/// host-side link exists.
pub fn wired(address: &Address) -> Result<bool> {
    let tap = address.tap()?.to_owned();
    if !crate::files::path(SYS_NET, &[&tap]).exists() {
        return Ok(false);
    }
    let Some(inode) = netns_inode(address)? else { return Ok(false) };
    match crate::files::read_text(&crate::files::path(WIRED, &[&tap])) {
        Ok(text) => Ok(text == inode),
        Err(e) if matches!(e.underlying(), Error::Os { .. } | Error::Gai(_)) => Ok(false),
        Err(e) => Err(e),
    }
}

fn parse_setting<T: std::str::FromStr>(text: &str) -> Result<T> {
    text.trim().parse().map_err(|_| Error::Value(format!("Invalid kernel value {text:?}")))
}

fn parse_flags(text: &str) -> Result<u32> {
    let digits = text.trim().trim_start_matches("0x");
    u32::from_str_radix(digits, 16).map_err(|_| Error::Value(format!("Invalid link flags {text:?}")))
}

/// The VM's link exists, is up, answers ARP and is wired into its namespace. A
/// tap that is a bridge port is not this model's: it is refused, never reparented.
pub fn tap_ready(address: &Address) -> Result<bool> {
    let tap = address.tap()?.to_owned();
    let path = crate::files::path(SYS_NET, &[&tap]);
    if path.join("master").is_symlink() {
        return Err(Error::Control(format!("refusing to rewire tap {tap}: it is a bridge port")));
    }
    let ready = (|| -> Result<bool> {
        if parse_flags(&crate::files::read_text(&path.join("flags"))?)? & 1 == 0 {
            return Ok(false);
        }
        for (k, v) in tap_sysctls(&tap) {
            if crate::files::read_text(&crate::files::path(PROC_SYS, &[&k]))?.trim() != v {
                return Ok(false);
            }
        }
        wired(address)
    })();
    match ready {
        Err(e) if matches!(e.underlying(), Error::Os { .. } | Error::Gai(_)) => Ok(false),
        other => other,
    }
}

/// Whether a VMM holds this VM's tap: a legacy host tap with carrier, or the
/// namespace's tap0 with carrier. Checked only before rebuilding unfinished wiring.
fn held(address: &Address) -> Result<bool> {
    let path = crate::files::path(SYS_NET, &[address.tap()?]);
    if path.join("tun_flags").exists() {
        return match crate::files::read_text(&path.join("carrier")) {
            Ok(text) => Ok(text.trim() == "1"),
            Err(e) if matches!(e.underlying(), Error::Os { .. } | Error::Gai(_)) => Ok(false),
            Err(e) => Err(e),
        };
    }
    if !netns_path(address)?.exists() {
        return Ok(false);
    }
    let shown = run(&in_netns(address, &["ip", "-o", "link", "show", "dev", INSIDE_TAP])?, &RunOpts::new().check(false))?;
    Ok(shown.contains("LOWER_UP") && !shown.contains("NO-CARRIER"))
}

/// Bound concurrent namespace changes and wait for all of them, even after an error.
fn run_parallel<T: Sync>(
    workers: usize,
    items: &[T],
    task: impl Fn(&T) -> Result<()> + Sync,
) -> Result<()> {
    use std::sync::atomic::AtomicUsize;

    let next = AtomicUsize::new(0);
    let first_failure = Mutex::new(None);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            std::thread::Builder::new()
                .spawn_scoped(scope, || {
                    while let Some(item) = items.get(next.fetch_add(1, Ordering::Relaxed)) {
                        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| task(item)));
                        if !matches!(outcome, Ok(Ok(()))) {
                            first_failure.lock().unwrap().get_or_insert(outcome);
                        }
                    }
                })
                .map_err(|error| Error::from_io(&error, None))?;
        }
        Ok(())
    })?;
    match first_failure.into_inner().unwrap() {
        None => Ok(()),
        Some(Ok(result)) => result,
        Some(Err(panic)) => std::panic::resume_unwind(panic),
    }
}

/// Build each VM's namespace and veth from nothing, removing whatever an
/// unfinished build (or a legacy host tap no VMM holds) left behind first.
/// `part(name)` marks the end of each step for the slow-batch log.
pub fn wire(
        addresses: &[Address],
    change: &Change,
    part: &dyn Fn(&str) -> Result<()>,
) -> Result<()> {
    let mut held_taps = Vec::new();
    for a in addresses {
        if held(a)? {
            held_taps.push(a.tap()?);
        }
    }
    if let Some(first) = held_taps.first() {
        return Err(Error::Control(format!(
            "refusing to rewire {first}: a VMM still holds it (a VM started before the \
             jailer: drain the node first)"
        )));
    }
    let mut leftovers = String::new();
    for a in addresses {
        let tap = a.tap()?;
        if crate::files::path(SYS_NET, &[&tap]).exists() {
            leftovers += &format!("link delete {tap}\n");
        }
    }
    for a in addresses {
        if netns_path(a)?.exists() {
            leftovers += &format!("netns delete {}\n", a.tap()?);
        }
    }
    if !leftovers.is_empty() {
        change.run(&sv!["ip", "-force", "-batch", "-"], &RunOpts::new().timeout_seconds(120).input(leftovers).check(false))?;
    }
    for a in addresses {
        crate::error::unlink_missing_ok(&crate::files::path(WIRED, &[a.tap()?]))?;
    }
    part("create_cleanup")?;
    // One process per VM, many at once: a veth pair made after another in one process
    // costs the kernel about 90 ms each on a large host (128 VMs: 22 s), and several
    // made side by side cost about a fifth of that.
    let create = |address: &Address| -> Result<()> {
        let tap = address.tap()?;
        let lines = format!("netns add {tap}\nlink add {tap} address {} type veth peer name {INSIDE_LINK} netns {tap}\n", address.link_mac()?);
        change.run(&sv!["ip", "-batch", "-"], &RunOpts::new().timeout_seconds(120).input(lines)).map(|_| ())
    };
    run_parallel((multiplet_config::get().network.netns_workers as usize).min(addresses.len()).max(1), addresses, create)?;
    part("create_links")?;

    let inside = |address: &Address| -> Result<()> {
        change.run(&in_netns(address, &["ip", "-batch", "-"])?, &RunOpts::new().input(inside_lines()))?;
        change.run(&in_netns(address, &["tc", "-batch", "-"])?, &RunOpts::new().input(mirror_lines()))?;
        change.run(&in_netns(address, &["ip", "-batch", "-"])?, &RunOpts::new().input(up_lines()))?;
        let tap = address.tap()?;
        let Some(inode) = netns_inode(address)? else {
            return Err(Error::Control(format!("network namespace {tap} vanished while being wired")));
        };
        crate::files::mkdir_parents(&crate::files::path(WIRED, &[]))?;
        crate::files::write_text(&crate::files::path(WIRED, &[&tap]), &inode)
    };
    run_parallel((multiplet_config::get().network.netns_workers as usize).min(addresses.len()).max(1), addresses, inside)?;
    part("create_inside")?;
    Ok(())
}

/// The addresses whose /32 route goes out of their own tap (one route dump).
pub fn routed_ips(addresses: &[Address]) -> Result<IndexSet<Ipv4Addr>> {
    let shown = run(&sv!["ip", "-4", "-o", "route", "show", "table", "main"], &RunOpts::new().check(false))?;
    let routes: HashSet<(&str, &str, &str)> = shown.lines().filter_map(|line| {
        let words = line.split_whitespace().collect::<Vec<_>>();
        Some((*words.first()?, *words.get(1)?, *words.get(2)?))
    }).collect();
    let mut found = IndexSet::new();
    for a in addresses {
        let (ip, tap) = (a.ip()?, a.tap()?);
        if routes.contains(&(ip.to_string().as_str(), "dev", tap)) {
            found.insert(ip);
        }
    }
    Ok(found)

}

/// Batch netlink setup, then verify every link and route before any guest uses it.
///
/// One ip process per chunk avoids thousands of fork/exec calls. The lock also
/// bounds concurrent rtnetlink mutations when several projects start together.
/// Each tap: its namespace and veth wired (`wire`), the host side's sysctls set
/// (proxy ARP, no IPv6), up, and its VM's /32 routed through it from the gateway
/// address.
pub fn taps(addresses: &[Address]) -> Result<()> {
    let attempts = multiplet_config::get().network.tap_attempts as usize;
    for chunk in addresses.chunks((multiplet_config::get().network.link_create_batch as usize).max(1)) {
        let mut error: Option<Error> = None;
        for attempt in 0..attempts {
            let parts: RefCell<Vec<(String, f64)>> = RefCell::new(Vec::new());
            let mark = RefCell::new(kernel::clock::monotonic());
            let part = |name: &str| {
                let now = kernel::clock::monotonic();
                let spent = now - *mark.borrow();
                let mut parts = parts.borrow_mut();
                match parts.iter_mut().find(|(k, _)| k == name) {
                    Some((_, total)) => *total = (*total + now) - *mark.borrow(),
                    None => parts.push((name.to_string(), spent)),
                }
                *mark.borrow_mut() = now;
            };
            let (todo_count, missing) = link_batch(|change| {
                part("lock");
                // refuses a bridge port before any change
                let mut ready = Vec::with_capacity(chunk.len());
                for a in chunk {
                    ready.push(tap_ready(a)?);
                }
                let done = routed_ips(chunk)?;
                let mut todo: Vec<Address> = Vec::new();
                for (a, up) in chunk.iter().zip(&ready) {
                    if !(*up && done.contains(&a.ip()?)) {
                        todo.push(a.clone());
                    }
                }
                part("check");
                let attempted = (|| -> Result<()> {
                    let mut unwired = Vec::new();
                    for a in &todo {
                        if !wired(a)? {
                            unwired.push(a.clone());
                        }
                    }
                    if !unwired.is_empty() {
                        wire(&unwired, change, &|name| {
                            part(name);
                            Ok(())
                        })?;
                    }
                    part("create");
                    for a in &todo {
                        write_sysctls(&tap_sysctls(a.tap()?))?;
                    }
                    part("sysctls");
                    if !todo.is_empty() {
                        let mut lines = String::new();
                        for a in &todo {
                            lines += &tap_lines(a)?;
                        }
                        change.run(&sv!["ip", "-batch", "-"], &RunOpts::new().timeout_seconds(120).input(lines))?;
                    }
                    part("up_route");
                    Ok(())
                })();
                match attempted {
                    Ok(()) => {}
                    // rtnetlink can fail after a partially applied batch. Retry
                    // only the links that are not ready yet.
                    Err(exc) if matches!(exc.underlying(), Error::Control(_) | Error::ControlWithCause(..) | Error::Capacity(_) | Error::CapacityWithCause(..) | Error::Os { .. } | Error::Gai(_)) => error = Some(exc),
                    Err(other) => return Err(other),
                }
                let done = routed_ips(chunk)?;
                let mut missing = Vec::new();
                for a in chunk {
                    if !(tap_ready(a)? && done.contains(&a.ip()?)) {
                        missing.push(a.clone());
                    }
                }
                part("verify");
                Ok((todo.len(), missing))
            })?;
            let parts = parts.into_inner();
            let total: f64 = parts.iter().map(|(_, seconds)| *seconds).sum();
            if total > TAP_BATCH_BUDGET {
                eprintln!(
                    "network: slow tap batch of {} ({} to set up): {:.2} s: {}",
                    chunk.len(),
                    todo_count,
                    total,
                    parts.iter().map(|(k, v)| format!("{k} {v:.2}")).collect::<Vec<_>>().join(", ")
                );
            }
            if missing.is_empty() {
                break;
            }
            if attempt + 1 == attempts {
                let message = format!(
                    "tap {} failed readiness verification after {} attempts: {}",
                    missing[0].tap()?,
                    attempts,
                    error.as_ref().map(|e| e.to_string()).unwrap_or_else(|| "partial netlink batch".to_string())
                );
                return Err(match error.take() {
                    Some(cause) => Error::ControlWithCause(message, Box::new(cause)),
                    None => Error::Control(message),
                });
            }
            crate::files::sleep(0.1 * 2f64.powi(attempt as i32));
        }
    }
    Ok(())
}

pub fn tap(address: &Address) -> Result<()> {
    taps(std::slice::from_ref(address))
}

/// Install this node's bandwidth caps on its tap, if any.
///
/// Download (`bandwidthMbps`): a token bucket on the tap's root qdisc. Upload
/// (`uploadMbps`): a policer on the tap's ingress, see `bandwidth.ingress_batch`.
///
/// Per-node cap: one bucket per VM, sized from network.bandwidthMbps.
/// No field means no shaping, so existing fleets are unchanged. Called once the
/// tap is up (see vms._start). Applying tc and checking the achieved rate need
/// a real tap and root; the sizing math is unit-tested in bandwidth.tbf_params.
///
/// `tc qdisc replace` dumps every host link before it changes one qdisc.
/// The VM launch pool runs `shape` on many threads at once, and those dumps
/// pile up on RTNL (about 100 `tc` processes in D state, then the 60s
/// command timeout). The shared link lock serializes them with each other
/// and with `ip` batches, across threads and processes. Do not call `shape`
/// while already holding `LINK_LOCK`: the flock is not re-entrant. The quiet
/// interval stays on `link_batch` only, so a 512-VM start does not pay one
/// second of settle per tap.
pub fn shape(address: &Address, net: &VmNetwork) -> Result<()> {
    let mbps = net.bandwidth_mbps.filter(|&rate| rate != 0.0);
    let up = net.upload_mbps.filter(|&rate| rate != 0.0);
    if mbps.is_none() && up.is_none() {
        return Ok(());
    }
    with_link_lock(|| {
        let tap = address.tap()?;
        if let Some(mbps) = mbps {
            run(&crate::bandwidth::apply_command(&tap, mbps)?, &RunOpts::new())?;
        }
        if let Some(up) = up {
            // The tap's ingress is what the guest sends: its upload cap.
            run(&crate::bandwidth::clear_ingress_command(&tap), &RunOpts::new().check(false))?;
            run(&sv!["tc", "-batch", "-"], &RunOpts::new().input(crate::bandwidth::ingress_batch(&tap, up)?))?;
        }
        Ok(())
    })
}

// netdev group numbers used only for the moment of a teardown (devices default to 0).
pub const TEARDOWN_GROUP_BASE: u32 = 0x4D500000;

/// Remove links only after their VM processes have been confirmed stopped.
///
/// A chunk is moved into a netdev group and deleted with one `ip link delete
/// group`, which unregisters them together; each VM's route goes with its tap.
/// Chunks stay small so the kernel's network lock is never held for long;
/// anything left over is deleted one by one.
pub fn remove_taps(addresses: &[Address], progress: Option<Progress>) -> Result<()> {
    let mut owned = addresses.iter().map(|row| Ok((row.tap()?, row))).collect::<Result<Vec<_>>>()?;
    owned.sort_by_key(|(tap, _)| *tap);
    let group = (TEARDOWN_GROUP_BASE + (std::process::id() & 0xFFFFF)).to_string();
    let link = |tap: &str| crate::files::path(SYS_NET, &[tap]);

    let remove = |entry: &(&str, &Address), change: &Change| -> Result<()> {
        let path = link(entry.0);
        if path.exists() {
            change.run(&sv!["ip", "link", "delete", entry.0], &RunOpts::new())?;
        }
        if path.exists() {
            return Err(Error::Control(format!("tap {} survived deletion", entry.0)));
        }
        Ok(())
    };

    let size = (multiplet_config::get().network.link_group_delete_batch as usize).max(1);
    let total = owned.len();
    for (number, part) in owned.chunks(size).enumerate() {
        let offset = number * size;
        let mut chunk: Vec<(&str, &Address)> = Vec::new();
        for entry in part {
            tap_ready(entry.1)?; // Refuse bridge ports: not this model's links.
            if link(entry.0).exists() {
                chunk.push(*entry);
            }
        }
        link_batch(|change| {
            // The group must hold only this chunk (the link lock serializes teardowns).
            if !chunk.is_empty()
                && run(&sv!["ip", "-o", "link", "show", "group", group], &RunOpts::new().check(false))?.is_empty()
            {
                let lines: String = chunk.iter().map(|(tap, _)| format!("link set dev {tap} group {group}\n")).collect();
                change.run(&sv!["ip", "-batch", "-"], &RunOpts::new().input(lines).check(false))?;
                change.run(&sv!["ip", "link", "delete", "group", group], &RunOpts::new().check(false))?;
            }
            let left: Vec<(&str, &Address)> = chunk.iter().filter(|(tap, _)| link(tap).exists()).cloned().collect();
            run_parallel((multiplet_config::get().network.link_delete_batch as usize).min(left.len()).max(1), &left, |entry| remove(entry, change))?;
            // The namespaces go with their links (their VMMs are gone), in the same
            // quiet interval; the jail uid leases with both.
            let mut spaces = String::new();
            for (tap, a) in part {
                if netns_path(a)?.exists() {
                    spaces += &format!("netns delete {tap}\n");
                }
            }
            if !spaces.is_empty() {
                change.run(&sv!["ip", "-force", "-batch", "-"], &RunOpts::new().timeout_seconds(120).check(false).input(spaces))?;
            }
            Ok(())
        })?;
        let mut survivor = None;
        for (tap, a) in part {
            if netns_path(a)?.exists() {
                survivor.get_or_insert(tap);
            }
        }
        if let Some(tap) = survivor {
            return Err(Error::Control(format!("network namespace {tap} survived deletion")));
        }
        for (tap, _) in part {
            crate::error::unlink_missing_ok(&crate::files::path(WIRED, &[tap]))?;
        }
        crate::deps::jail_release(&part.iter().map(|(tap, _)| (*tap).to_owned()).collect::<Vec<_>>())?;
        if let Some(progress) = progress {
            progress("tap_cleanup", &[("removed", (offset + size).min(total) as i64), ("total", total as i64)])?;
        }
    }
    Ok(())
}

/// Delete the fleet's gateway device, once its taps are gone.
pub fn remove_gateway(gateway: &str) -> Result<()> {
    link_batch(|change| {
        if crate::files::path(SYS_NET, &[gateway]).exists() {
            change.run(&sv!["ip", "link", "delete", gateway], &RunOpts::new())?;
        }
        if crate::files::path(SYS_NET, &[gateway]).exists() {
            return Err(Error::Control(format!("gateway {gateway} survived deletion")));
        }
        Ok(())
    })
}

/// A VM's NAT rule as `iptables -S` prints it.
pub fn masquerade(slot: i64, ip: &str) -> String {
    format!("-A POSTROUTING -s {ip}/32 ! -d 10.{slot}.0.0/16 -j MASQUERADE")
}

/// Delete exactly these NAT lines (as `iptables -S` prints them), those still present.
pub fn remove_nat(lines: &[String]) -> Result<()> {
    if lines.is_empty() {
        return Ok(());
    }
    let rules = crate::network::ipt(&sv!["-S", "POSTROUTING"], "nat", true)?;
    let wanted: std::collections::HashSet<&str> = lines.iter().map(String::as_str).collect();
    let removals: Vec<String> = rules.lines()
        .filter(|line| wanted.contains(*line))
        .map(|line| format!("-D{}", line.chars().skip(2).collect::<String>()))
        .collect();
    if !removals.is_empty() {
        run(
            &sv!["iptables-restore", "-w", "10", "--noflush"],
            &RunOpts::new().input(format!("*nat\n{}\nCOMMIT\n", removals.join("\n"))),
        )?;
    }
    Ok(())
}

/// What `setup` may put in place for the fleet (before anything is created: the record
/// names it first): its gateway device, nftables tables, chains and its VMs' NAT lines. The
/// WireGuard links are named as each is brought up.
pub fn planned(uid: &str, slot: i64, vms: &[Vm], addresses: &AddressMap) -> Result<crate::record::Installed> {
    let tunnels = crate::wireguard::Settings::configured().is_some() && vms.iter().any(|vm| vm.network.internet);
    let stem = format!("MP{}", prefix(uid, 10).to_uppercase());
    let mut nft = vec![format!("ip {}", guard_table(uid)), format!("ip {}", peer_table(uid)), format!("inet {}", crate::harness_egress::table(uid))];
    if tunnels {
        nft.push(format!("ip {}", crate::wireguard::nft_table(uid)));
    }
    let nat = vms.iter().filter(|vm| vm.network.direct() && !tunnels)
        .map(|vm| Ok(masquerade(slot, &address_of(addresses, &vm.id)?.ip()?.to_string()))).collect::<Result<Vec<_>>>()?;
    Ok(crate::record::Installed {
        devices: vec![gateway_device(uid)],
        nft,
        chains: vec![format!("{stem}I"), format!("{stem}F")],
        nat,
        ..Default::default()
    })
}

/// Retire inactive kernel objects while retaining cumulative address history: their taps
/// and their NAT lines among those `installed` names. Answers the NAT lines removed.
///
/// The caller must stop removed VMs before this operation. Active VMs keep
/// their taps, the gateway and firewall policy; the caller updates the fleet's
/// NFS exports (nfs.serve).
pub fn retire(
        uid: &str,
    slot: i64,
    installed: &crate::record::Installed,
    addresses: &AddressMap,
    active_ids: &[String],
) -> Result<Vec<String>> {
    let active_ids: HashSet<&str> = active_ids.iter().map(String::as_str).collect();
    let inactive: Vec<_> = addresses.iter()
        .filter(|(id, _)| !active_ids.contains(id.as_str()))
        .map(|(_, row)| row.clone()).collect();
    if inactive.is_empty() {
        return Ok(Vec::new());
    }
    if inactive.iter().any(Address::has_ports) {
        let ips = inactive.iter().map(|a| Ok(a.ip()?.to_string())).collect::<Result<Vec<_>>>()?;
        ports::remove(uid, Some(&ips))?;
    }
    crate::network::remove_taps(&inactive, None)?;
    let theirs: HashSet<String> = inactive.iter().map(|a| Ok(masquerade(slot, &a.ip()?.to_string()))).collect::<Result<_>>()?;
    let lines: Vec<String> = installed.nat.iter().filter(|l| theirs.contains(*l)).cloned().collect();
    crate::network::remove_nat(&lines)?;
    Ok(lines)
}

/// Remove what the fleet put in place: its taps (by its address rows) and exactly what
/// `installed` names, "not there" counting as removed. Nothing is found by slot or pattern.
pub fn teardown(
        uid: &str,
    installed: &crate::record::Installed,
    addresses: &AddressMap,
    progress: Option<Progress>,
) -> Result<()> {
    // All owned VM processes, and the fleet's NFS server (nfs.stop), must already
    // be gone before removing their links.
    let values: Vec<_> = addresses.values().cloned().collect();
    if values.iter().any(Address::has_ports) {
        ports::remove(uid, None)?;
    }
    // The tables first, under the link lock: a tunnel bring-up for the fleet (an observation
    // that read its section before this stop) finds its tunnel table gone and adds nothing.
    crate::network::with_link_lock(|| {
        for table in &installed.nft {
            let mut argv = sv!["nft", "delete", "table"];
            argv.extend(table.split(' ').map(str::to_owned));
            run(&argv, &RunOpts::new().check(false))?;
        }
        Ok(())
    })?;
    crate::network::remove_taps(&values, progress)?;
    let (links, devices): (Vec<String>, Vec<String>) = installed.devices.iter().cloned()
        .partition(|d| d.starts_with(crate::wireguard::LINK_PREFIX));
    for device in &devices {
        crate::network::remove_gateway(device)?;
    }
    crate::wireguard::remove(&links)?;
    if let Some(progress) = progress {
        progress("gateway_cleanup", &[])?;
    }
    crate::network::remove_nat(&installed.nat)?;
    let taps_of = format!("{}+", fleet_taps(uid));
    for chain in &installed.chains {
        if chain.ends_with('I') {
            crate::network::ipt(&sv!["-D", "MP-INPUT", "-i", taps_of, "-j", chain], "filter", false)?;
        } else {
            crate::network::ipt(&sv!["-D", "MP-FORWARD", "-i", taps_of, "-j", chain], "filter", false)?;
            crate::network::ipt(&sv!["-D", "MP-FORWARD", "-o", taps_of, "-j", chain], "filter", false)?;
        }
        crate::network::ipt(&sv!["-F", chain], "filter", false)?;
        crate::network::ipt(&sv!["-X", chain], "filter", false)?;
    }
    if let Some(progress) = progress {
        progress("firewall_cleanup", &[])?;
        progress("network_cleanup_complete", &[])?;
    }
    Ok(())
}

#[cfg(test)]
mod worker_tests {
    use super::*;
    #[test]
    fn multiple_worker_failures_finish_before_return() {
        let seen=Mutex::new(Vec::new());
        let both=std::sync::Barrier::new(2);
        let err=run_parallel(2,&[0,1],|i|{
            both.wait();
            seen.lock().unwrap().push(i.to_string());
            Err(Error::Value(i.to_string()))
        }).unwrap_err();
        let mut actual=seen.into_inner().unwrap();
        actual.sort();
        assert_eq!(actual,["0","1"]);
        assert!(actual.contains(&err.to_string()));
        let ran=Mutex::new(Vec::new());
        let panic=std::panic::catch_unwind(|| run_parallel(1,&[0,1,2],|i|{
            ran.lock().unwrap().push(*i);
            if *i==0 {panic!("worker unwound");}
            Ok(())
        }));
        assert!(panic.is_err());
        assert_eq!(ran.into_inner().unwrap(),[0,1,2]);
    }
}
