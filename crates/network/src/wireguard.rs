//! Fleet egress through a pool of WireGuard tunnels (docs/wireguard.md).
//!
//! When `network.wireguard_dir` is set, a fleet with internet brings up
//! `network.wireguard_per_fleet` (no more than its internet VMs) of the directory's client configs, chosen at random. Each
//! is a kernel WireGuard link of the fleet's own (`mpwg<uid7><ii>`), and each internet VM is
//! assigned one (`exit` on its address row). A guest's packets are never routed to the
//! internet: the fleet's nftables table `mpw_<uid7>` sends its DNS (UDP 53) to the fleet's
//! egress proxy, which resolves through the VM's tunnel, sends its other TCP (any port) to
//! the proxy's transparent relay, and rejects anything else that would leave the fleet. The
//! proxy binds each upstream socket to the VM's link (SO_BINDTODEVICE): a socket bound to a
//! device is routed out of that device with no routing rule or table, so the only kernel
//! state of a fleet's tunnels is its links and its nftables table, both named by the fleet's
//! uid, created by its start and removed by its teardown. The tunnels' own encrypted UDP
//! leaves by the node's default route, or, with `network.wireguard_route_table`, by that
//! table (one fwmark rule per node).
//! A start looks for room before it reads or changes the fleet's network. Only the link batch charges attempts.

use crate::effects::{run, RunOpts};
use crate::error::{Error, Result};
use crate::network::{fleet_taps, link_batch, nfs_address, AddressMap, SYS_NET};
use crate::policy::Vm;
use kernel::clock::Clock;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The priority of the node's one tunnel rule (`fwmark ROUTE_MARK lookup <table>`), and of
/// its fail-closed companion (`fwmark ROUTE_MARK unreachable`) at the next priority.
pub const RULE_PRIORITY: u32 = 5100;
/// The fwmark every tunnel link puts on its own encrypted packets when
/// `network.wireguard_route_table` is set. Bits 16-23 stay clear for other software
/// (Tailscale's `0xff0000`).
pub const ROUTE_MARK: u32 = 0x6d00_0001;
/// The tunnel layout a fleet's network section names (`layout`) when this version set it up:
/// tunnels without rules, guests only through the proxy. A section converted from an earlier
/// record says 1: its tunnels are left exactly as they are until its own stop, which removes
/// what the section names.
pub const LAYOUT: i64 = 2;
/// The resolver used through a tunnel whose config names none.
pub const FALLBACK_DNS: Ipv4Addr = Ipv4Addr::new(1, 1, 1, 1);
// The UDP tries one lookup's timeout (network.wireguard_connect_s) is split into.
const DNS_ATTEMPTS: usize = 2;
/// The tunnel a VM leaves by, as its address row records it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Exit {
    /// The config's file name without `.conf`.
    pub tunnel: String,
    pub device: String,
    /// The resolver the proxy asks through this tunnel.
    pub dns: Ipv4Addr,
}

/// A usable client config. `setconf` holds its keys: never logged or shown.
pub struct Tunnel {
    pub name: String,
    pub address: Ipv4Addr,
    pub dns: Ipv4Addr,
    pub endpoint: String,
    setconf: String,
}

impl std::fmt::Debug for Tunnel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Tunnel({}, {}, dns {})", self.name, self.address, self.dns)
    }
}

/// The node's settings; None when the feature is off.
pub struct Settings {
    pub dir: PathBuf,
    pub per_fleet: usize,
    pub handshake_s: f64,
    /// `network.wireguard_route_table`: the routing table the tunnels' own UDP leaves by
    /// (None: the default route).
    pub route_table: Option<u32>,
    /// `network.wireguard_handshakes_per_min`: the node-wide ceiling on links brought up.
    pub per_min: usize,
    /// `network.wireguard_connect_s`: the proxy's connect timeout through a tunnel, and
    /// the health probe's.
    pub connect_s: f64,
}

impl Settings {
    pub fn configured() -> Option<Settings> {
        let config = multiplet_config::get();
        let dir = config.network.wireguard_dir.clone().filter(|dir| !dir.as_os_str().is_empty())?;
        Some(Settings {
            dir,
            per_fleet: config.network.wireguard_per_fleet as usize,
            handshake_s: config.network.wireguard_handshake_s,
            connect_s: config.network.wireguard_connect_s,
            route_table: config.network.wireguard_route_table.map(|t| t as u32),
            per_min: config.network.wireguard_handshakes_per_min as usize,
        })
    }
}

fn key(value: &str, field: &str) -> std::result::Result<(), String> {
    // 32 bytes in base64: 43 characters, the last carrying 2 zero bits, then '='.
    let bytes = value.as_bytes();
    let ok = bytes.len() == 44
        && bytes[43] == b'='
        && bytes[..43].iter().all(|b| b.is_ascii_alphanumeric() || *b == b'+' || *b == b'/')
        && b"AEIMQUYcgkosw048".contains(&bytes[42]);
    if ok { Ok(()) } else { Err(format!("{field} is not a WireGuard key")) }
}

/// Parse a wg-quick style client config: one `[Interface]` with a private key and an IPv4
/// address, one `[Peer]` with a public key, endpoint and allowed IPs. wg-quick's own
/// settings (MTU, Table, PostUp...) are not applied. Errors never quote a value.
pub fn parse(name: &str, text: &str) -> std::result::Result<Tunnel, String> {
    let (mut section, mut peers) = ("", 0);
    let (mut private, mut address, mut dns) = (None, None, None);
    let (mut peer, mut endpoint) = (Vec::new(), String::new());
    for raw in text.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            section = match line.to_ascii_lowercase().as_str() {
                "[interface]" => "interface",
                "[peer]" => {
                    peers += 1;
                    "peer"
                }
                _ => return Err("unknown section".into()),
            };
            continue;
        }
        let (field, value) = line.split_once('=').ok_or("a line is not `Key = value`")?;
        let (field, value) = (field.trim().to_ascii_lowercase(), value.trim());
        match (section, field.as_str()) {
            ("interface", "privatekey") => {
                key(value, "PrivateKey")?;
                private = Some(value.to_owned());
            }
            ("interface", "address") => {
                address = value.split(',').find_map(|a| a.trim().split('/').next()?.parse::<Ipv4Addr>().ok());
            }
            ("interface", "dns") => dns = value.split(',').find_map(|a| a.trim().parse::<Ipv4Addr>().ok()),
            ("interface", _) => {}
            ("peer", "publickey" | "presharedkey") => {
                key(value, &field)?;
                peer.push(format!("{} = {value}", if field == "publickey" { "PublicKey" } else { "PresharedKey" }));
            }
            ("peer", "endpoint") => {
                endpoint = value.to_ascii_lowercase();
                peer.push(format!("Endpoint = {value}"));
            }
            ("peer", "allowedips") => peer.push(format!("AllowedIPs = {value}")),
            ("peer", _) => {}
            _ => return Err("a setting outside [Interface] and [Peer]".into()),
        }
    }
    let private = private.ok_or("no PrivateKey")?;
    let address = address.ok_or("no IPv4 Address")?;
    if peers != 1 {
        return Err(format!("{peers} [Peer] sections; one is needed"));
    }
    for needed in ["PublicKey", "Endpoint", "AllowedIPs"] {
        if !peer.iter().any(|line| line.starts_with(&format!("{needed} "))) {
            return Err(format!("no {needed}"));
        }
    }
    let setconf = format!(
        "[Interface]\nPrivateKey = {private}\n[Peer]\n{}\nPersistentKeepalive = {}\n",
        peer.join("\n"),
        multiplet_config::get().network.wireguard_keepalive_s
    );
    Ok(Tunnel { name: name.to_owned(), address, dns: dns.unwrap_or(FALLBACK_DNS), endpoint, setconf })
}

/// The directory's usable configs by file name, and a line for each unusable one.
pub fn pool(dir: &Path) -> Result<(Vec<Tunnel>, Vec<String>)> {
    let unreadable = |e: std::io::Error| Error::control(format!("cannot read the WireGuard config directory {}: {e}", dir.display()));
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir).map_err(unreadable)?
        .map(|entry| entry.map(|e| e.path())).collect::<std::io::Result<_>>().map_err(unreadable)?;
    files.retain(|path| path.extension().is_some_and(|ext| ext == "conf"));
    files.sort();
    let (mut tunnels, mut unusable) = (Vec::new(), Vec::new());
    for path in files {
        let name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_owned();
        let shown = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let parsed = if name.is_empty() || name.len() > 64 || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)) {
            Err("the file name is not [A-Za-z0-9._-]".to_owned())
        } else {
            std::fs::read_to_string(&path).map_err(|e| e.to_string()).and_then(|text| parse(&name, &text))
        };
        match parsed {
            Ok(tunnel) => tunnels.push(tunnel),
            Err(why) => unusable.push(format!("{shown}: {why}")),
        }
    }
    Ok((tunnels, unusable))
}

/// Every tunnel link starts with this, then the fleet uid's first 7 characters and the
/// tunnel's index in hex. Only WireGuard links with this shape are ever deleted.
pub const LINK_PREFIX: &str = "mpwg";
/// Each fleet's nftables table: this, then the fleet uid's first 7 characters.
pub const NFT_PREFIX: &str = "mpw_";
/// Indexes fit two hex digits, and the low byte of the mark.
pub const MAX_LINKS: usize = 256;

fn uid7(uid: &str) -> String {
    uid.chars().take(7).collect()
}

/// What every tunnel link of the fleet starts with (`mpwg<uid7>`).
pub fn device_prefix(uid: &str) -> String {
    format!("{LINK_PREFIX}{}", uid7(uid))
}

pub fn device(uid: &str, index: usize) -> String {
    format!("{LINK_PREFIX}{}{index:02x}", uid7(uid))
}

/// The fleet's nftables table of tunnel marks and the fail-closed drop.
pub fn nft_table(uid: &str) -> String {
    format!("{NFT_PREFIX}{}", uid7(uid))
}

/// The fleet uid prefix of one of our link names, or None for any other name.
fn link_owner(name: &str) -> Option<&str> {
    let rest = name.strip_prefix(LINK_PREFIX)?;
    (rest.len() == 9 && rest.is_char_boundary(7) && u8::from_str_radix(&rest[7..], 16).is_ok()).then(|| &rest[..7])
}

fn mix(state: &mut u64) -> u64 {
    // splitmix64
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// A random seed from the kernel (the tunnel choice); the clock's bits if getrandom fails.
fn random_u64() -> u64 {
    let mut bytes = [0u8; 8];
    // getrandom(2) on 8 bytes never returns short.
    if unsafe { libc::getrandom(bytes.as_mut_ptr().cast(), bytes.len(), 0) } != 8 {
        return (kernel::clock::wall_time() * 1e9) as u64 ^ u64::from(std::process::id());
    }
    u64::from_ne_bytes(bytes)
}

/// Up to `count` tunnels: those the fleet's VMs already use first, then the pool in a
/// uniformly random order drawn from `seed` (a fresh kernel random number at each start
/// and each replacement: Fisher-Yates over splitmix64).
pub fn choose<'a>(seed: u64, addresses: &AddressMap, pool: &[&'a Tunnel], count: usize) -> Vec<&'a Tunnel> {
    let mut state = seed;
    let mut order: Vec<usize> = (0..pool.len()).collect();
    for i in (1..order.len()).rev() {
        order.swap(i, (mix(&mut state) % (i as u64 + 1)) as usize);
    }
    let used: HashSet<&str> = addresses.values().filter_map(|a| Some(a.exit.as_ref()?.tunnel.as_str())).collect();
    order.sort_by_key(|&i| !used.contains(pool[i].name.as_str()));
    order.into_iter().take(count).map(|i| pool[i]).collect()
}

impl Tunnel {
    /// What `wg setconf` reads for this tunnel's link: its keys, and the mark of its own
    /// packets when the node routes them by a table of their own.
    fn setconf(&self, mark: Option<u32>) -> String {
        match mark {
            Some(mark) => self.setconf.replacen("[Interface]\n", &format!("[Interface]\nFwMark = 0x{mark:x}\n"), 1),
            None => self.setconf.clone(),
        }
    }
}

/// The fleet's nftables table: a guest's DNS (UDP 53, to any address) goes to the egress
/// proxy's resolver, the other TCP of `relay` (its internet VMs that do not use the proxy
/// explicitly) to the proxy's transparent relay, both on the fleet's own address; and any
/// packet from a fleet tap that would leave by another device than a fleet tap (replies to
/// inbound flows aside) is rejected, visibly (ICMP administratively prohibited), and counted.
/// No guest packet is ever routed to the internet.
pub fn rules(uid: &str, slot: u8, relay: &[Ipv4Addr]) -> String {
    let (table, taps) = (nft_table(uid), fleet_taps(uid));
    let own = nfs_address(slot.into());
    let (dns, relay_port) = (crate::egress::dns_port(slot.into()).unwrap_or(0), crate::egress::relay_port(slot.into()).unwrap_or(0));
    let elements: Vec<String> = relay.iter().map(ToString::to_string).collect();
    let elements = if elements.is_empty() { String::new() } else { format!(" elements = {{ {} }};", elements.join(", ")) };
    [
        format!("table ip {table} {{}}"),
        format!("delete table ip {table}"),
        format!("table ip {table} {{"),
        format!("\tset relay {{ type ipv4_addr;{elements} }}"),
        "\tchain divert {".into(),
        "\t\ttype nat hook prerouting priority dstnat; policy accept;".into(),
        format!("\t\tiifname \"{taps}*\" udp dport 53 dnat to {own}:{dns}"),
        format!("\t\tiifname \"{taps}*\" ip daddr != 10.{slot}.0.0/16 ip saddr @relay meta l4proto tcp dnat to {own}:{relay_port}"),
        "\t}".into(),
        "\tchain closed {".into(),
        "\t\ttype filter hook forward priority filter; policy accept;".into(),
        format!("\t\tiifname \"{taps}*\" oifname != \"{taps}*\" ct direction original counter reject with icmp type admin-prohibited"),
        "\t}".into(),
        "}".into(),
    ]
    .join("\n")
        + "\n"
}

/// The tunnels a fleet brings up: `network.wireguard_per_fleet`, but never more than it has
/// internet VMs (each VM uses one tunnel; more only cost handshakes against the provider
/// and a slower start and stop), and at most `MAX_LINKS`.
fn wanted(settings: &Settings, vms: &[Vm]) -> usize {
    settings.per_fleet.min(MAX_LINKS).min(vms.iter().filter(|vm| vm.network.internet).count())
}

/// A start brings up the requested tunnels, then at most this share of them again (at
/// least one, at most `network.wireguard_start_spare_max`) to replace those without a
/// handshake: one round.
fn spare(want: usize) -> usize {
    let config = multiplet_config::get();
    let share = (want as f64 * config.network.wireguard_start_spare_fraction).ceil() as usize;
    share.clamp(1, (config.network.wireguard_start_spare_max as usize).max(1))
}

/// What a fleet's start made of its tunnels (the fleet's `network.wireguard` event).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Report {
    /// `network.wireguard_per_fleet`, capped at the fleet's internet VMs (`wanted`).
    pub requested: usize,
    /// Tunnels that completed a handshake and carry the fleet's VMs.
    pub healthy: usize,
    /// Configs dropped for want of a handshake.
    pub dead: Vec<String>,
    /// Usable configs in the directory, and unusable files skipped.
    pub pool: usize,
    pub unusable: usize,
    /// Seconds spent bringing links up, and waiting for their handshakes (both rounds).
    pub up_s: f64,
    pub handshake_s: f64,
    /// Links brought up (handshake attempts) by this start or check.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub attempts: usize,
    /// Links not brought up because the node reached `network.wireguard_handshakes_per_min`.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub throttled: usize,
    /// Seconds spent waiting for the node allowance before setup.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub waited_s: f64,
    /// True for a check while the fleet runs (`repair`), false for a start.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub running: bool,
    /// Why each dead config was dropped while the fleet ran (config name to reason).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub reasons: BTreeMap<String, String>,
    /// Configs the egress proxy reported failing whose probe answered: kept.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kept: Vec<String>,
    /// Most tunnels failed at once (the provider or key): nothing was replaced.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub held: bool,
    /// Links this check brought up (replacements and top-ups).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub added: usize,
    /// Set when VMs are left without a healthy tunnel: their internet egress is closed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The addresses with each internet VM's exit, every tunnel the fleet has up (VMs may
/// move to any of them), and the start's report (None when the feature is off and
/// recorded exits were cleared, or when a running check changed nothing worth an event).
#[derive(Debug, PartialEq)]
pub struct Assigned {
    pub addresses: AddressMap,
    pub tunnels: Vec<Exit>,
    pub report: Option<Report>,
}

fn is_zero<T: Default + PartialEq>(n: &T) -> bool {
    *n == T::default()
}

pub(crate) fn ms(s: f64) -> f64 {
    (s * 1000.0).round() / 1000.0
}

/// The index of one of our devices (its last two hex digits).
fn index_of(device: &str) -> Option<usize> {
    device.get(device.len().saturating_sub(2)..).and_then(|ii| usize::from_str_radix(ii, 16).ok())
}

/// The internet VMs that reach the internet by the transparent relay (not the explicit proxy).
fn relayed(vms: &[Vm], addresses: &AddressMap) -> Result<Vec<Ipv4Addr>> {
    vms.iter().filter(|vm| vm.network.direct())
        .map(|vm| crate::network::address_of(addresses, &vm.id)?.ip()).collect()
}

/// The node's rule for the tunnels' own packets: `fwmark ROUTE_MARK lookup <table>`, and
/// `fwmark ROUTE_MARK unreachable` after it, so that a table that loses its default route
/// drops them rather than letting them fall to the main table. Refused (the start fails)
/// when the table has no default route. One rule pair per node, whatever the fleets.
pub fn route_rule(table: u32) -> Result<()> {
    let routes = run(&sv!["ip", "-4", "route", "show", "table", table.to_string(), "default"], &RunOpts::new().check(false))?;
    if routes.trim().is_empty() {
        return Err(Error::control(format!(
            "network.wireguard_route_table is {table}, which has no default route: the tunnels would have no way out; the fleet is not started"
        )));
    }
    let mark = format!("fwmark 0x{ROUTE_MARK:x}");
    let listed = |priority: u32| -> Result<Vec<String>> {
        Ok(run(&sv!["ip", "rule", "show", "priority", priority.to_string()], &RunOpts::new())?
            .lines().filter(|l| l.contains(&mark)).map(str::to_owned).collect())
    };
    let (routed, closed) = (listed(RULE_PRIORITY)?, listed(RULE_PRIORITY + 1)?);
    let wanted = routed.len() == 1 && routed[0].trim_end().ends_with(&format!("lookup {table}"))
        && closed.len() == 1 && closed[0].contains("unreachable");
    if wanted {
        return Ok(());
    }
    // The closed rule first: while the routed one is replaced, the packets are dropped.
    let mut lines = String::new();
    lines += &closed.iter().map(|_| format!("rule del priority {} {mark}\n", RULE_PRIORITY + 1)).collect::<String>();
    lines += &format!("rule add priority {} {mark} unreachable\n", RULE_PRIORITY + 1);
    lines += &routed.iter().map(|_| format!("rule del priority {RULE_PRIORITY} {mark}\n")).collect::<String>();
    lines += &format!("rule add priority {RULE_PRIORITY} {mark} lookup {table}\n");
    link_batch(|change| change.run(&sv!["ip", "-batch", "-"], &RunOpts::new().input(lines)))?;
    if listed(RULE_PRIORITY)?.len() != 1 || listed(RULE_PRIORITY + 1)?.len() != 1 {
        return Err(Error::control(format!("the tunnels' route rule (fwmark 0x{ROUTE_MARK:x} lookup {table}) did not take; the fleet is not started")));
    }
    Ok(())
}

/// Bring up the fleet's tunnels and assign each internet VM one. Answers None when
/// nothing changed (off, and no exit recorded).
pub fn setup(uid: &str, slot: i64, vms: &[Vm], addresses: &AddressMap, name: Names) -> Result<Option<Assigned>> {
    let slot = u8::try_from(slot).map_err(|_| Error::control("network slot is out of range"))?;
    let settings = Settings::configured().filter(|_| vms.iter().any(|vm| vm.network.internet));
    let Some(settings) = settings else {
        if !addresses.values().any(|a| a.exit.is_some()) {
            return Ok(None);
        }
        run(&sv!["nft", "delete", "table", "ip", nft_table(uid)], &RunOpts::new().check(false))?;
        let mut cleared = addresses.clone();
        cleared.values_mut().for_each(|a| a.exit = None);
        return Ok(Some(Assigned { addresses: cleared, tunnels: Vec::new(), report: None }));
    };
    let (pool, unusable) = pool(&settings.dir)?;
    for problem in &unusable {
        eprintln!("wireguard egress: skipped {problem}");
    }
    if let Some(table) = settings.route_table {
        route_rule(table)?;
    }
    // Fail closed first: from here on, nothing from the fleet's taps is routed out.
    run(&sv!["nft", "-f", "-"], &RunOpts::new().input(rules(uid, slot, &relayed(vms, addresses)?)))?;
    let want = wanted(&settings, vms);
    let mark = settings.route_table.map(|_| ROUTE_MARK);
    let (mut live, mut dead, mut tried) = (Vec::new(), Vec::new(), HashSet::new());
    let (mut next, mut up_s, mut handshake_s, mut attempts, mut throttled) = (0, 0.0, 0.0, 0, 0);
    // The requested tunnels, then one bounded round of replacements for those without a
    // handshake: at most `want + spare(want)` attempts per start.
    for round in 0..2 {
        let need = if round == 0 { want } else { (want - live.len()).min(spare(want)) }.min(MAX_LINKS - next);
        if need == 0 {
            break;
        }
        let started = kernel::clock::monotonic();
        let indexes: Vec<usize> = (next..next + need).collect();
        let (fresh, short) = bring_up(uid, &settings, mark, addresses, &pool, &tried, &indexes, name)?;
        up_s += kernel::clock::monotonic() - started;
        throttled += short;
        if fresh.is_empty() {
            break;
        }
        let exhausted = short > 0;
        attempts += fresh.len();
        next = fresh.iter().map(|(i, _)| i + 1).max().unwrap_or(next);
        tried.extend(fresh.iter().map(|(_, t)| t.name.clone()));
        let indexes: Vec<usize> = fresh.iter().map(|(i, _)| *i).collect();
        let started = kernel::clock::monotonic();
        let up = handshaken(uid, &indexes, settings.handshake_s)?;
        handshake_s += kernel::clock::monotonic() - started;
        let (good, bad): (Vec<_>, Vec<_>) = fresh.into_iter().partition(|(i, _)| up.contains(i));
        delete(&bad.iter().map(|&(i, _)| device(uid, i)).collect::<Vec<_>>(), name)?;
        dead.extend(bad.into_iter().map(|(_, t)| t.name.clone()));
        live.extend(good);
        if exhausted {
            break; // the node's ceiling is reached: no replacement round
        }
    }
    if live.is_empty() {
        run(&sv!["nft", "delete", "table", "ip", nft_table(uid)], &RunOpts::new().check(false))?;
        return Err(Error::control(if tried.is_empty() && throttled > 0 {
            format!(
                "the node reached network.wireguard_handshakes_per_min ({}): no WireGuard tunnel may be brought up now; the fleet is not started (retry in a minute)",
                settings.per_min
            )
        } else if tried.is_empty() {
            format!("WireGuard egress is on but {} has no usable *.conf that no other fleet is using; the fleet is not started", settings.dir.display())
        } else {
            no_handshake(settings.handshake_s, tried.len())
        }));
    }
    let report = Report {
        requested: want, healthy: live.len(), dead, pool: pool.len(), unusable: unusable.len(), up_s: ms(up_s), handshake_s: ms(handshake_s),
        attempts, throttled, ..Report::default()
    };
    if report.healthy < want || !report.dead.is_empty() {
        eprintln!(
            "fleet {uid}: WireGuard egress: {} of {want} tunnels up; no handshake: {}{}",
            report.healthy,
            if report.dead.is_empty() { "none".into() } else { report.dead.join(", ") },
            if throttled > 0 { format!("; {throttled} not tried (node limit network.wireguard_handshakes_per_min)") } else { String::new() },
        );
    }
    let exits: Vec<Exit> = live.iter().map(|&(i, t)| Exit { tunnel: t.name.clone(), device: device(uid, i), dns: t.dns }).collect();
    let mut assigned = addresses.clone();
    for vm in vms {
        let row = assigned.get_mut(&vm.id).ok_or_else(|| Error::Key(vm.id.clone()))?;
        if !vm.network.internet {
            row.exit = None;
            continue;
        }
        let kept = row.exit.as_ref().and_then(|old| exits.iter().find(|e| e.tunnel == old.tunnel));
        row.exit = Some(match kept {
            Some(kept) => kept.clone(),
            None => exits[row.index()? as usize % exits.len()].clone(),
        });
    }
    Ok(Some(Assigned { addresses: assigned, tunnels: exits, report: Some(report) }))
}

/// A start's refusal when not one tunnel answered: the provider does not answer the node's
/// key, which only an operator can change. Its reader classes it `setup`
/// (nodecore::failures), so the start fails at once: a retry would send the one key to
/// another set of servers.
pub fn no_handshake(handshake_s: f64, tried: usize) -> String {
    format!("no WireGuard egress tunnel completed a handshake within {handshake_s} s (0 of {tried} tried); the fleet is not started")
}

/// Well-known anycast resolvers a tunnel's probe also tries (on 443), so one server
/// being down never marks a tunnel dead.
pub const PROBE_ANYCAST: [Ipv4Addr; 2] = [Ipv4Addr::new(1, 1, 1, 1), Ipv4Addr::new(9, 9, 9, 9)];

/// What a tunnel's probe connects to: its config's resolver on 53, then the anycast
/// resolvers on 443. Any answer (a connection, or a refusal: the reset came back through
/// the tunnel) shows the tunnel carries traffic.
pub fn probe_targets(exit: &Exit) -> Vec<SocketAddr> {
    let mut targets = vec![SocketAddr::from((exit.dns, 53))];
    targets.extend(PROBE_ANYCAST.iter().map(|ip| SocketAddr::from((*ip, 443))));
    targets
}

/// A tunnel the egress proxy failed through (a connect or lookup timeout, or a
/// tunnel-level error), as it reported it in its record directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Suspect {
    pub device: String,
    pub reason: String,
}

/// While the fleet runs (the host's periodic observation of it): probe each of the
/// fleet's tunnels (one TCP connection through it, `probe_targets`, within
/// `network.wireguard_connect_s`); a tunnel whose probe gets no answer, whose newest
/// handshake is older than `network.wireguard_stale_s` (the backstop: the probe finds
/// a dead tunnel at the next observation) or whose link is gone is dead. Each dead tunnel is
/// replaced by a config the fleet is not using and its VMs move there (or onto the
/// fleet's other healthy tunnels when no config is left; with none left they stay closed).
/// `suspects`, the tunnels the egress proxy failed through, are probed the same way: one
/// that answers is kept, and the answer still rewrites the policy so the proxy uses it
/// again. Answers None when every tunnel answered and no suspect was reported. Only the
/// fleet's own links are ever touched.
pub fn repair(
    uid: &str, vms: &[Vm], addresses: &AddressMap, tunnels: &[Exit], suspects: &[Suspect], may_replace: bool, named: &[String], name: Names,
) -> Result<Option<Assigned>> {
    let Some(settings) = Settings::configured() else { return Ok(None) };
    // The fleet's tunnels: as recorded, and every VM's exit (a record from before the list).
    let mut fleet: Vec<Exit> = tunnels.to_vec();
    for exit in addresses.values().filter_map(|a| a.exit.as_ref()) {
        if !fleet.iter().any(|t| t.device == exit.device) {
            fleet.push(exit.clone());
        }
    }
    if fleet.is_empty() {
        return Ok(None);
    }
    let stale_s = multiplet_config::get().network.wireguard_stale_s;
    let now = kernel::clock::wall_time();
    let out = run(&sv!["wg", "show", "all", "latest-handshakes"], &RunOpts::new())?;
    let latest = |device: &str| out.lines().find_map(|line| {
        let words: Vec<&str> = line.split_whitespace().collect();
        (words.first() == Some(&device)).then(|| words.get(2)?.parse::<f64>().ok()).flatten()
    });
    // Device to why it is dead.
    let mut reasons: BTreeMap<String, String> = BTreeMap::new();
    for t in &fleet {
        match latest(&t.device) {
            None => { reasons.insert(t.device.clone(), "its link is gone".into()); }
            Some(at) if at <= 0.0 || now - at > stale_s => {
                reasons.insert(t.device.clone(), format!("no handshake for {stale_s} s"));
            }
            Some(_) => {}
        }
    }
    let probed: Vec<&Exit> = fleet.iter().filter(|t| !reasons.contains_key(&t.device)).collect();
    let targets: Vec<(String, Vec<SocketAddr>)> = probed.iter().map(|t| (t.device.clone(), probe_targets(t))).collect();
    let answers = if targets.is_empty() { Vec::new() } else { probe(&targets, settings.connect_s) };
    let mut kept = Vec::new();
    for (i, t) in probed.iter().enumerate() {
        let alive = answers.get(i).copied().unwrap_or(false);
        match (alive, suspects.iter().find(|s| s.device == t.device)) {
            (true, Some(_)) => kept.push(t.tunnel.clone()),
            (true, None) => {}
            (false, Some(s)) => {
                reasons.insert(t.device.clone(), format!("the egress proxy failed through it ({}) and its probe got no answer", s.reason));
            }
            (false, None) => {
                reasons.insert(t.device.clone(), format!("its probe got no answer within {} s", settings.connect_s));
            }
        }
    }
    let requested = wanted(&settings, vms);
    // Most of the fleet's tunnels failing at once is the provider or the key, not the
    // tunnels: nothing is deleted or brought up (no churn against the provider), the fleet
    // stays closed where its tunnels are dead, and its tunnels come back on their own when
    // the provider answers again.
    if reasons.len() >= 2 && reasons.len() * 2 > fleet.len() {
        let error = format!(
            "{} of {} WireGuard tunnels failed at once: the provider or its key looks unavailable; nothing is replaced, \
             and the VMs on failed tunnels stay closed until they answer again",
            reasons.len(), fleet.len()
        );
        eprintln!("fleet {uid}: WireGuard egress: {error}");
        let report = Report { requested, healthy: fleet.len() - reasons.len(), running: true, held: true, error: Some(error), ..Report::default() };
        return Ok(Some(Assigned { addresses: addresses.clone(), tunnels: fleet, report: Some(report) }));
    }
    // Links to bring up: toward the requested count, at most network.wireguard_replace_max, and only
    // when the fleet brought none up within network.wireguard_replace_interval_s (`may_replace`).
    let want = if may_replace { requested.saturating_sub(fleet.len() - reasons.len()).min(multiplet_config::get().network.wireguard_replace_max as usize) } else { 0 };
    if reasons.is_empty() && want == 0 {
        if suspects.is_empty() {
            return Ok(None);
        }
        // Kept: the policy is rewritten as it is, which clears the proxy's suspicion.
        let report = (!kept.is_empty()).then(|| {
            eprintln!("fleet {uid}: WireGuard egress: kept {} (the probe answered)", kept.join(", "));
            Report { requested, healthy: fleet.len(), running: true, kept, ..Report::default() }
        });
        return Ok(Some(Assigned { addresses: addresses.clone(), tunnels: fleet, report }));
    }
    let stale: Vec<&Exit> = fleet.iter().filter(|t| reasons.contains_key(&t.device)).collect();
    // Links the record names (`named`) that no live tunnel is go with the dead ones, and
    // replacements take indexes nothing named uses.
    let alive: HashSet<&str> = fleet.iter().filter(|t| !reasons.contains_key(&t.device)).map(|t| t.device.as_str()).collect();
    let present: Vec<String> = named.iter().filter(|d| d.starts_with(LINK_PREFIX)).cloned().collect();
    let mut gone: Vec<String> = stale.iter().map(|t| t.device.clone()).collect();
    let orphans: Vec<String> = present.iter().filter(|name| !alive.contains(name.as_str()) && !gone.contains(name)).cloned().collect();
    gone.extend(orphans);
    let gone_any = !gone.is_empty();
    delete(&gone, name)?;
    let (pool, unusable) = pool(&settings.dir)?;
    let tried: HashSet<String> = fleet.iter().map(|t| t.tunnel.clone()).collect();
    let used: HashSet<usize> = alive.iter().filter_map(|d| index_of(d)).collect();
    let free: Vec<usize> = (0..MAX_LINKS).filter(|i| !used.contains(i)).take(want).collect();
    let mark = settings.route_table.map(|_| ROUTE_MARK);
    let started = kernel::clock::monotonic();
    let (fresh, throttled) = if free.is_empty() { (Vec::new(), 0) } else { bring_up(uid, &settings, mark, addresses, &pool, &tried, &free, name)? };
    let up_s = kernel::clock::monotonic() - started;
    let started = kernel::clock::monotonic();
    let indexes: Vec<usize> = fresh.iter().map(|(i, _)| *i).collect();
    let up = if indexes.is_empty() { Vec::new() } else { handshaken(uid, &indexes, settings.handshake_s)? };
    let handshake_s = kernel::clock::monotonic() - started;
    let added = fresh.len();
    let (good, bad): (Vec<_>, Vec<_>) = fresh.into_iter().partition(|(i, _)| up.contains(i));
    if reasons.is_empty() && added == 0 && !gone_any {
        // A top-up found no config to bring up: nothing changed.
        return Ok((!suspects.is_empty()).then(|| Assigned { addresses: addresses.clone(), tunnels: fleet.clone(), report: None }));
    }
    delete(&bad.iter().map(|&(i, _)| device(uid, i)).collect::<Vec<_>>(), name)?;
    // The healthy exits: the fleet's other tunnels, then the replacements.
    let mut exits: Vec<Exit> = fleet.iter().filter(|t| !reasons.contains_key(&t.device)).cloned().collect();
    let replacements: Vec<Exit> = good.iter().map(|&(i, t)| Exit { tunnel: t.name.clone(), device: device(uid, i), dns: t.dns }).collect();
    exits.extend(replacements.iter().cloned());
    let mut assigned = addresses.clone();
    let mut closed = 0;
    for vm in vms.iter().filter(|vm| vm.network.internet) {
        let row = assigned.get_mut(&vm.id).ok_or_else(|| Error::Key(vm.id.clone()))?;
        let Some(old) = row.exit.clone() else { continue };
        let moved = match stale.iter().position(|t| t.device == old.device) {
            None => exits.iter().find(|e| e.device == old.device).cloned(),
            // A dead tunnel's VMs go to its replacement, else spread over the healthy ones.
            Some(k) => replacements.get(k).cloned()
                .or_else(|| (!exits.is_empty()).then(|| exits[row.index().unwrap_or(0) as usize % exits.len()].clone())),
        };
        match moved {
            Some(exit) => row.exit = Some(exit),
            None => closed += 1, // no healthy tunnel: the VM keeps its dead exit and stays closed
        }
    }
    let mut named: BTreeMap<String, String> = stale.iter().map(|t| (t.tunnel.clone(), reasons[&t.device].clone())).collect();
    let mut dead: Vec<String> = stale.iter().map(|t| t.tunnel.clone()).collect();
    for (_, t) in bad {
        named.insert(t.name.clone(), format!("a replacement without a handshake within {} s", settings.handshake_s));
        dead.push(t.name.clone());
    }
    let error = (closed > 0).then(|| format!(
        "no healthy WireGuard tunnel and no unused config is left: the internet egress of {closed} VM(s) is closed (never sent by the node's address)"
    ));
    let report = Report {
        requested, healthy: exits.len(), dead, pool: pool.len(), unusable: unusable.len(),
        up_s: ms(up_s), handshake_s: ms(handshake_s), running: true, reasons: named, kept, error, added, attempts: added, throttled,
        ..Report::default()
    };
    eprintln!(
        "fleet {uid}: WireGuard egress: replaced dead tunnels {} by {}; {} healthy{}",
        report.dead.join(", "),
        if replacements.is_empty() { "none (no config left)".into() } else { replacements.iter().map(|e| e.tunnel.clone()).collect::<Vec<_>>().join(", ") },
        report.healthy,
        report.error.as_deref().map(|e| format!("; {e}")).unwrap_or_default(),
    );
    Ok(Some(Assigned { addresses: assigned, tunnels: exits, report: Some(report) }))
}


/// Whether an upstream connection's error is the tunnel's (the egress proxy then moves
/// the VM to another tunnel): a timeout, or the link or its route gone. A refusal is the
/// far end answering through the tunnel, so it is not.
pub fn tunnel_failure(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::TimedOut
        || matches!(
            error.raw_os_error(),
            Some(libc::ENODEV | libc::ENXIO | libc::ENETDOWN | libc::ENETUNREACH | libc::EHOSTUNREACH | libc::ETIMEDOUT | libc::EADDRNOTAVAIL)
        )
}

/// The egress proxy's choice for a VM whose exit `failed` (or is suspect): another of the
/// fleet's tunnels that is not suspect, by `key` (the VM's address, so VMs spread
/// evenly). None: no healthy tunnel is left and the VM's egress fails closed.
pub fn failover<'a>(failed: &str, tunnels: &'a [Exit], suspect: &HashSet<String>, key: usize) -> Option<&'a Exit> {
    let healthy: Vec<&Exit> = tunnels.iter().filter(|t| t.device != failed && !suspect.contains(&t.device)).collect();
    (!healthy.is_empty()).then(|| healthy[key % healthy.len()])
}

/// Under the egress proxy's record directory: one file per tunnel it failed through,
/// named by the device and holding the reason, for the host's next observation.
pub const SUSPECT_DIR: &str = "wireguard-suspect";
const REASON_MAX: usize = 200;

/// The proxy's side: report `device` as suspect (written whole, by rename).
pub fn report_suspect(record_dir: &Path, device: &str, reason: &str) -> std::io::Result<()> {
    if link_owner(device).is_none() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a tunnel device"));
    }
    let dir = record_dir.join(SUSPECT_DIR);
    std::fs::create_dir_all(&dir)?;
    let partial = dir.join(format!(".{device}.{}", std::process::id()));
    std::fs::write(&partial, reason.chars().take(REASON_MAX).collect::<String>())?;
    std::fs::rename(&partial, dir.join(device))
}

/// The host's side: the suspects reported in `record_dir` (the proxy's own directory: only
/// regular files named like one of our devices are read, never through a link, and the
/// reason is kept to printable text).
pub fn suspects(record_dir: &Path) -> Vec<Suspect> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let Ok(entries) = std::fs::read_dir(record_dir.join(SUSPECT_DIR)) else { return Vec::new() };
    let mut found = Vec::new();
    for entry in entries.flatten().take(MAX_LINKS) {
        let name = entry.file_name().to_string_lossy().into_owned();
        if link_owner(&name).is_none() || !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        let mut text = String::new();
        let read = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(entry.path())
            .and_then(|file| file.take(REASON_MAX as u64 * 4).read_to_string(&mut text));
        let reason: String = if read.is_ok() { text.chars().filter(|c| !c.is_control()).take(REASON_MAX).collect() } else { String::new() };
        found.push(Suspect { device: name, reason: if reason.is_empty() { "unreported".into() } else { reason } });
    }
    found.sort_by(|a, b| a.device.cmp(&b.device));
    found
}

/// The host's side, after acting on them: forget the reports read.
pub fn clear_suspects(record_dir: &Path, suspects: &[Suspect]) {
    for suspect in suspects {
        let _ = std::fs::remove_file(record_dir.join(SUSPECT_DIR).join(&suspect.device));
    }
}

/// Which of `tunnels` (device, targets) answers a TCP connection through it to any of its
/// targets within `timeout_s`: all connections at once, non-blocking, bound to the device.
pub fn probe(tunnels: &[(String, Vec<SocketAddr>)], timeout_s: f64) -> Vec<bool> {
    use socket2::{Domain, Protocol, Socket, Type};
    use std::os::fd::AsRawFd;
    let answered = |e: &std::io::Error| e.raw_os_error() == Some(libc::ECONNREFUSED);
    let mut alive = vec![false; tunnels.len()];
    let mut pending: Vec<(usize, Socket)> = Vec::new();
    for (i, (device, targets)) in tunnels.iter().enumerate() {
        for target in targets {
            let Ok(socket) = Socket::new(Domain::for_address(*target), Type::STREAM, Some(Protocol::TCP)) else { continue };
            if socket.bind_device(Some(device.as_bytes())).is_err() || socket.set_nonblocking(true).is_err() {
                continue; // a missing link cannot answer
            }
            match socket.connect(&(*target).into()) {
                Ok(()) => alive[i] = true,
                Err(e) if e.raw_os_error() == Some(libc::EINPROGRESS) => pending.push((i, socket)),
                Err(e) if answered(&e) => alive[i] = true,
                Err(_) => {}
            }
        }
    }
    let deadline = std::time::Instant::now() + Duration::from_secs_f64(timeout_s.max(0.0));
    loop {
        pending.retain(|(i, _)| !alive[*i]);
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if pending.is_empty() || left.is_zero() {
            break;
        }
        let mut fds: Vec<libc::pollfd> = pending.iter()
            .map(|(_, s)| libc::pollfd { fd: s.as_raw_fd(), events: libc::POLLOUT, revents: 0 }).collect();
        let wait = left.as_millis().clamp(1, i32::MAX as u128) as i32;
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, wait) } < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break;
        }
        for k in (0..fds.len()).rev() {
            if fds[k].revents == 0 {
                continue;
            }
            let (i, socket) = pending.remove(k);
            match socket.take_error() {
                Ok(None) => alive[i] = true,
                Ok(Some(e)) if answered(&e) => alive[i] = true,
                _ => {}
            }
        }
    }
    alive
}


fn recent_attempts(path: &Path, now: f64) -> Vec<f64> {
    let mut times: Vec<f64> = std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
    times.retain(|t| now - t < 60.0 && *t <= now + 1.0);
    times
}

/// Look for room before touching the fleet's network. The link batch makes the actual grant.
pub fn await_room(vms: &[Vm], check: &dyn Fn() -> Result<()>) -> Result<f64> {
    let Some(settings) = Settings::configured() else { return Ok(0.0) };
    let want = wanted(&settings, vms);
    if want == 0 { return Ok(0.0); }
    let waited = wait_for_room(want, settings.per_min, multiplet_config::get().network.wireguard_allowance_wait_s,
        Path::new(ATTEMPTS), Path::new(crate::network::LINK_LOCK), &kernel::clock::SystemClock, check)?;
    if waited > 0.0 {
        eprintln!("WireGuard egress: waited {waited:.3} s for network.wireguard_handshakes_per_min");
    }
    Ok(waited)
}

fn wait_for_room(want: usize, per_min: usize, wait_s: f64, record: &Path, lock: &Path, clock: &dyn Clock, check: &dyn Fn() -> Result<()>) -> Result<f64> {
    let need = want.min(per_min);
    let room = || crate::effects::lock(lock).map(|_guard| {
        per_min.saturating_sub(recent_attempts(record, clock.wall()).len()) >= need
    }).unwrap_or(true); // A failed look leaves admission to the link batch.
    if wait_s == 0.0 || room() || !(wait_s > 0.0 && wait_s.is_finite()) { return Ok(0.0); }
    let start = clock.monotonic();
    let end = start + wait_s;
    let mut last = start;
    check()?;
    loop {
        let before = clock.monotonic();
        let left = end - before;
        if !(before >= last && left > 0.0) { break; }
        clock.sleep(left.min(0.5));
        last = clock.monotonic();
        let ready = room();
        check()?;
        if ready || !(last > before) { break; }
    }
    Ok((clock.monotonic() - start).max(0.0))
}

/// The node-wide ceiling on handshake attempts: grant up to `want` link bring-ups now,
/// counting those of the last minute by every fleet (a record beside the link lock, read
/// and written under it).
fn take_attempts(want: usize, per_min: usize) -> Result<usize> {
    let path = std::path::PathBuf::from(ATTEMPTS);
    let now = kernel::clock::wall_time();
    let mut times = recent_attempts(&path, now);
    let granted = want.min(per_min.saturating_sub(times.len()));
    if granted > 0 {
        times.extend(std::iter::repeat_n(now, granted));
        let partial = path.with_extension(format!("{}.tmp", std::process::id()));
        std::fs::write(&partial, serde_json::to_vec(&times).unwrap_or_default())
            .and_then(|_| std::fs::rename(&partial, &path))
            .map_err(|e| Error::control(format!("cannot record WireGuard handshake attempts in {}: {e}", path.display())))?;
    }
    Ok(granted)
}

/// Choose up to `indexes.len()` tunnels among those not `tried` and no other link uses (one
/// key on two links to one server would take turns at being its peer), within the node's
/// handshake ceiling, and bring them up as those indexes, under the link lock. Answers the
/// links brought up and how many the ceiling held back. Refused when the fleet's nftables
/// table is gone (its network was torn down): no link outlives its fleet.
#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn bring_up<'a>(
    uid: &str, settings: &Settings, mark: Option<u32>, addresses: &AddressMap, pool: &'a [Tunnel], tried: &HashSet<String>, indexes: &[usize], name: Names,
) -> Result<(Vec<(usize, &'a Tunnel)>, usize)> {
    link_batch(|change| {
        let table = nft_table(uid);
        run(&sv!["nft", "list", "table", "ip", table], &RunOpts::new()).map_err(|_| Error::control(format!(
            "the fleet's nftables table {table} is missing: no WireGuard tunnel is brought up for a fleet whose network is gone"
        )))?;
        let used = run(&sv!["wg", "show", "all", "endpoints"], &RunOpts::new())?;
        let used: HashSet<String> = used.lines().filter_map(|line| Some(line.split_whitespace().nth(2)?.to_ascii_lowercase())).collect();
        let free: Vec<&Tunnel> = pool.iter().filter(|t| !used.contains(&t.endpoint) && !tried.contains(&t.name)).collect();
        let mut chosen: Vec<(usize, &Tunnel)> = choose(random_u64(), addresses, &free, indexes.len()).into_iter().zip(indexes).map(|(t, &i)| (i, t)).collect();
        let granted = take_attempts(chosen.len(), settings.per_min)?;
        let throttled = chosen.len() - granted;
        chosen.truncate(granted);
        if chosen.is_empty() {
            return Ok((chosen, throttled));
        }
        let devices: Vec<String> = chosen.iter().map(|&(i, _)| device(uid, i)).collect();
        name(&devices, true)?;
        let add: String = devices.iter().map(|d| format!("link add {d} type wireguard\n")).collect();
        change.run(&sv!["ip", "-batch", "-"], &RunOpts::new().input(add))?;
        let mut sysctl = sv!["sysctl", "-q", "-w"];
        for d in &devices {
            // Replies arrive on the tunnel from addresses main routes elsewhere.
            sysctl.push(format!("net.ipv4.conf.{d}.rp_filter=2"));
            sysctl.push(format!("net.ipv6.conf.{d}.disable_ipv6=1"));
        }
        change.run(&sysctl, &RunOpts::new())?;
        // The keys go on stdin only, and a failure never echoes them; many links at once.
        std::thread::scope(|scope| {
            let runs: Vec<_> = devices.chunks(SETCONF_BATCH).zip(chosen.chunks(SETCONF_BATCH)).map(|(ds, ts)| scope.spawn(move || {
                for (d, (_, tunnel)) in ds.iter().zip(ts) {
                    change.run(&sv!["wg", "setconf", d, "/dev/stdin"], &RunOpts::new().input(tunnel.setconf(mark)))
                        .map_err(|_| Error::control(format!("wg setconf failed for WireGuard tunnel {}", tunnel.name)))?;
                }
                Ok(())
            })).collect();
            runs.into_iter().map(|r| r.join().unwrap_or_else(|_| Err(Error::control("a tunnel's setup panicked")))).collect::<Result<Vec<()>>>()
        })?;
        let up: String = devices.iter().zip(&chosen)
            .map(|(d, (_, tunnel))| format!("address add {}/32 dev {d}\nlink set {d} up\n", tunnel.address)).collect();
        change.run(&sv!["ip", "-batch", "-"], &RunOpts::new().input(up))?;
        Ok((chosen, throttled))
    })
}

/// Where the node records its recent link bring-ups (shared by every node process).
pub const ATTEMPTS: &str = "/run/multiplet-wireguard-attempts.json";

/// `wg setconf` runs per thread of a start's bring-up.
pub const SETCONF_BATCH: usize = 8;

/// Which of the fleet's tunnels `indexes` have a handshake, waiting up to `wait_s` for all.
fn handshaken(uid: &str, indexes: &[usize], wait_s: f64) -> Result<Vec<usize>> {
    let deadline = kernel::clock::monotonic() + wait_s;
    loop {
        let out = run(&sv!["wg", "show", "all", "latest-handshakes"], &RunOpts::new())?;
        let mut up: Vec<usize> = out.lines().filter_map(|line| {
            let words: Vec<&str> = line.split_whitespace().collect();
            let name = *words.first()?;
            let index = *indexes.iter().find(|&&i| device(uid, i) == name)?;
            (words.get(2)?.parse::<u64>().ok()? > 0).then_some(index)
        }).collect();
        up.sort_unstable();
        up.dedup();
        if up.len() == indexes.len() || kernel::clock::monotonic() >= deadline {
            return Ok(up);
        }
        crate::files::sleep(multiplet_config::get().network.wireguard_handshake_poll_s);
    }
}

/// How a fleet's record follows its WireGuard links: called with the links about to be
/// brought up (`true`, before the first is created) and with links removed (`false`, after
/// they are gone).
pub type Names<'a> = &'a dyn Fn(&[String], bool) -> Result<()>;

/// Delete links, all at once (each WireGuard link's destruction waits for its own grace
/// period: 16 deleted one after another took 1.3 s, all at once 0.17 s), check they went,
/// then let the record forget them.
pub(crate) fn delete(links: &[String], name: Names) -> Result<()> {
    if links.is_empty() {
        return Ok(());
    }
    link_batch(|change| {
        // One request per link, all at once: measured on 128 WireGuard links, 4.9 s, against
        // 11 s as one netdev group and 19 s as one batch (each link's destruction waits for
        // RCU; separate requests overlap those waits).
        std::thread::scope(|scope| {
            let deletes: Vec<_> = links.iter()
                .map(|d| scope.spawn(move || change.run(&sv!["ip", "link", "delete", d], &RunOpts::new().check(false))))
                .collect();
            deletes.into_iter().map(|d| d.join().unwrap_or_else(|_| Err(Error::control("a link deletion panicked")))).collect::<Result<Vec<_>>>()
        })
    })?;
    if let Some(d) = links.iter().find(|d| crate::files::path(SYS_NET, &[d.as_str()]).exists()) {
        return Err(Error::Control(format!("WireGuard link {d} survived deletion")));
    }
    name(links, false)
}

/// Our WireGuard links on the node: (name, owner uid prefix). Any other link is ignored.
pub(crate) fn our_links() -> Result<Vec<(String, String)>> {
    Ok(run(&sv!["ip", "-o", "link", "show", "type", "wireguard"], &RunOpts::new())?
        .lines().filter_map(|line| line.split(':').nth(1)).map(|name| name.trim().split('@').next().unwrap_or(""))
        .filter_map(|name| Some((name.to_owned(), link_owner(name)?.to_owned()))).collect())
}

/// A fleet's tunnels at its teardown: exactly the `links` its record names.
/// Its nftables table goes with its other tables.
pub fn remove(links: &[String]) -> Result<()> {
    delete(links, &|_, _| Ok(()))
}

/// Node start-up: delete WireGuard links (`mpwg<uid7><ii>`) and fleet tunnel tables (`mpw_`)
/// that no fleet's record names (`named`: every record's `installed`). Answers the links deleted.
pub fn sweep(named: &crate::record::Installed) -> Result<Vec<String>> {
    let gone: Vec<String> = our_links()?.into_iter().map(|(name, _)| name).filter(|name| !named.devices.contains(name)).collect();
    delete(&gone, &|_, _| Ok(()))?;
    let listed = run(&sv!["nft", "list", "tables", "ip"], &RunOpts::new().check(false))?;
    for name in listed.lines().filter_map(|line| line.strip_prefix("table ip ")).map(str::trim) {
        if name.strip_prefix(NFT_PREFIX).is_some_and(|owner| owner.len() == 7) && !named.nft.contains(&format!("ip {name}")) {
            run(&sv!["nft", "delete", "table", "ip", name], &RunOpts::new().check(false))?;
        }
    }
    Ok(gone)
}

/// A DNS query for `name`'s A records, or None for a name that cannot be one.
pub fn query(id: u16, name: &str) -> Option<Vec<u8>> {
    let mut out = [id.to_be_bytes(), [1, 0], [0, 1], [0, 0], [0, 0], [0, 0]].concat();
    let name = name.trim_end_matches('.');
    if name.is_empty() || name.len() > 253 {
        return None;
    }
    for label in name.split('.') {
        if label.is_empty() || label.len() > 63 {
            return None;
        }
        out.push(label.len() as u8);
        out.extend_from_slice(label.as_bytes());
    }
    out.extend_from_slice(&[0, 0, 1, 0, 1]);
    Some(out)
}

/// The A records of a reply to query `id`; None for anything that is not that reply.
pub fn answers(reply: &[u8], id: u16) -> Option<Vec<Ipv4Addr>> {
    let word = |at: usize| Some(u16::from_be_bytes([*reply.get(at)?, *reply.get(at + 1)?]));
    if word(0)? != id || reply[2] & 0x80 == 0 {
        return None;
    }
    if reply[3] & 0x0f != 0 {
        return Some(Vec::new()); // NXDOMAIN and other refusals: no address
    }
    let skip_name = |mut at: usize| -> Option<usize> {
        loop {
            let len = *reply.get(at)?;
            match len {
                0 => return Some(at + 1),
                l if l & 0xc0 == 0xc0 => return Some(at + 2),
                l => at += 1 + l as usize,
            }
        }
    };
    let mut at = 12;
    for _ in 0..word(4)? {
        at = skip_name(at)? + 4;
    }
    let mut found = Vec::new();
    for _ in 0..word(6)? {
        at = skip_name(at)?;
        let (kind, length) = (word(at)?, word(at + 8)? as usize);
        let data = reply.get(at + 10..at + 10 + length)?;
        if kind == 1 && length == 4 {
            found.push(Ipv4Addr::new(data[0], data[1], data[2], data[3]));
        }
        at += 10 + length;
    }
    Some(found)
}

/// Resolve `host` through the VM's tunnel (its A records), never through the node's
/// resolver, within `wait_s` (two attempts).
pub fn resolve(exit: &Exit, host: &str, wait_s: f64) -> Result<Vec<String>> {
    resolve_io(exit, host, wait_s)?.map_err(|e| Error::Gai(format!("lookup through {}: {e}", exit.tunnel)))
}

/// `resolve`, with the socket's own error kept apart (inner) from a name that cannot be
/// looked up (outer), so the egress proxy can tell a failing tunnel (`tunnel_failure`).
pub fn resolve_io(exit: &Exit, host: &str, wait_s: f64) -> Result<std::io::Result<Vec<String>>> {
    use socket2::{Domain, Protocol, Socket, Type};
    if let Ok(ip) = host.trim_matches(|c| c == '[' || c == ']').parse::<std::net::IpAddr>() {
        return Ok(Ok(vec![ip.to_string()]));
    }
    let name = crate::effects::idna_host(host)?;
    let mut id = [0u8; 2];
    if unsafe { libc::getrandom(id.as_mut_ptr().cast(), id.len(), 0) } != 2 {
        return Ok(Err(std::io::Error::last_os_error()));
    }
    let id = u16::from_be_bytes(id);
    let message = query(id, &name).ok_or_else(|| Error::Gai(format!("invalid host name {host:?}")))?;
    let attempt = Duration::from_secs_f64((wait_s / DNS_ATTEMPTS as f64).max(0.05));
    let ask = || -> std::io::Result<Vec<String>> {
        let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        socket.bind_device(Some(exit.device.as_bytes()))?;
        socket.set_read_timeout(Some(attempt))?;
        socket.connect(&SocketAddr::from((exit.dns, 53)).into())?;
        let socket: std::net::UdpSocket = socket.into();
        let mut reply = [0u8; 1500];
        for _ in 0..DNS_ATTEMPTS {
            socket.send(&message)?;
            match socket.recv(&mut reply) {
                Ok(n) => {
                    if let Some(found) = answers(&reply[..n], id) {
                        return Ok(found.iter().map(ToString::to_string).collect());
                    }
                }
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
                Err(e) => return Err(e),
            }
        }
        Err(std::io::ErrorKind::TimedOut.into())
    };
    Ok(ask())
}

#[cfg(test)]
mod pacing_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::SeqCst};

    struct TestClock<'a> {
        lock: &'a Path,
        millis: AtomicU64,
        looks: AtomicUsize,
        stalled: bool,
    }

    impl Clock for TestClock<'_> {
        fn monotonic(&self) -> f64 { self.millis.load(SeqCst) as f64 / 1000.0 }
        fn wall(&self) -> f64 {
            assert!(std::fs::File::open(self.lock).unwrap().try_lock().is_err());
            assert!(self.looks.fetch_add(1, SeqCst) < 200, "allowance wait did not finish");
            1000.0 + self.monotonic()
        }
        fn sleep(&self, seconds: f64) {
            assert!(seconds > 0.0 && seconds <= 0.5);
            std::fs::File::open(self.lock).unwrap().try_lock().expect("link lock held during sleep");
            if !self.stalled { self.millis.fetch_add((seconds * 1000.0).round() as u64, SeqCst); }
        }
    }

    // Six wanted, ceiling four. Every look uses the same unchanged record.
    fn wait(bytes: Option<&[u8]>, limit_s: f64, stalled: bool, check: impl Fn(f64) -> Result<()>) -> (Result<f64>, usize) {
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("attempts");
        let lock = dir.path().join("lock");
        if let Some(bytes) = bytes { std::fs::write(&record, bytes).unwrap(); }
        let clock = TestClock { lock: &lock, millis: 0.into(), looks: 0.into(), stalled };
        let result = wait_for_room(6, 4, limit_s, &record, &lock, &clock, &|| {
            std::fs::File::open(&lock).unwrap().try_lock().expect("link lock held during stop check");
            check(clock.monotonic())
        });
        match bytes {
            Some(bytes) => assert_eq!(std::fs::read(record).unwrap(), bytes),
            None => assert!(!record.exists()),
        }
        assert_eq!(lock.exists(), limit_s != 0.0);
        (result, clock.looks.load(SeqCst))
    }

    #[test]
    fn room_now_missing_or_malformed_records_and_disabled_waits_return_immediately() {
        let defaults = multiplet_config::Config::default();
        assert_eq!(defaults.network.wireguard_handshakes_per_min, 40);
        assert_eq!(defaults.network.wireguard_allowance_wait_s, 90.0);
        for bytes in [b"[]".as_slice(), b"[940, 1002]", b"", b"[broken", b"{}"] {
            assert_eq!(wait(Some(bytes), 90.0, false, |_| panic!("unexpected wait")), (Ok(0.0), 1));
        }
        assert_eq!(wait(None, 90.0, false, |_| panic!("unexpected wait")), (Ok(0.0), 1));
        assert_eq!(wait(Some(b"[1000]"), 0.0, false, |_| panic!("unexpected wait")), (Ok(0.0), 0));
        for limit in [-1.0, f64::INFINITY, f64::NAN] {
            assert_eq!(wait(Some(b"[1000]"), limit, false, |_| panic!("unexpected wait")), (Ok(0.0), 1));
        }
    }

    #[test]
    fn a_full_minute_ages_out_and_the_waiter_needs_at_most_the_ceiling() {
        assert_eq!(wait(Some(b"[1000,1000,1000,1000]\n"), 90.0, false, |_| Ok(())), (Ok(60.0), 121));
    }

    #[test]
    fn the_last_sleep_is_followed_by_a_look_even_at_the_deadline() {
        // A timestamp expires exactly as the half-second budget ends.
        assert_eq!(wait(Some(b"[940.5]"), 0.5, false, |_| Ok(())), (Ok(0.5), 2));
        // Still insufficient at the deadline: proceed after the final quarter-second.
        assert_eq!(wait(Some(b"[1000]"), 0.75, false, |_| Ok(())), (Ok(0.75), 3));
        assert_eq!(wait(Some(b"[1000]"), 90.0, true, |_| Ok(())), (Ok(0.0), 2));
    }

    #[test]
    fn a_stop_before_or_during_the_last_sleep_preempts_the_start() {
        for (record, stop_at, looks) in [(b"[1000]".as_slice(), 0.0, 1), (b"[1000]", 0.5, 2), (b"[940.5]", 0.5, 2)] {
            let stopped = wait(Some(record), 0.5, false, |now| {
                if now >= stop_at { Err(Error::StopPreempted) } else { Ok(()) }
            });
            assert_eq!(stopped, (Err(Error::StopPreempted), looks));
        }
    }
}
