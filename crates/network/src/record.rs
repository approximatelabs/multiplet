//! The network section of a fleet's record (`kernel::fleet_record`): the slot it leases,
//! its addresses and tunnels, and exactly what it put in the kernel (`installed`).
//!
//! A slot is leased iff a fleet's section says `leased`; nothing else holds it. Setup names
//! what it will create before creating it (`network::planned`, and each WireGuard link as
//! it is brought up); teardown removes exactly what `installed` names, then forgets it, and
//! only then says `released`. A released section names nothing, so a repeated stop finds
//! nothing to do, and nothing is ever removed because its name or address matches a pattern
//! (a later fleet in the same slot has the same addresses).

use crate::effects::Progress;
use crate::error::{Error, Result};
use crate::network::{self as net, AddressMap};
use crate::policy::Vm;
use crate::wireguard::{self, Exit, Report};
use kernel::fleet_record::{self, Section};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Lease {
    Leased,
    #[default]
    Released,
}

/// What a fleet put in place, by exact name. Its taps are its address rows'.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Installed {
    /// Its gateway device and its WireGuard links.
    pub devices: Vec<String>,
    /// Its nftables tables, `"<family> <name>"`.
    pub nft: Vec<String>,
    /// Its iptables chains (with their jumps from MP-INPUT and MP-FORWARD).
    pub chains: Vec<String>,
    /// Its NAT lines, as `iptables -t nat -S` prints them.
    pub nat: Vec<String>,
    /// An earlier version's per-tunnel rule tables (a fleet converted while it ran).
    pub rule_tables: Vec<u32>,
}

impl Installed {
    fn add(&mut self, other: Installed) {
        fn join<T: Eq + std::hash::Hash + Clone>(into: &mut Vec<T>, more: Vec<T>) {
            let mut seen: std::collections::HashSet<T> = into.iter().cloned().collect();
            for item in more {
                if seen.insert(item.clone()) {
                    into.push(item);
                }
            }
        }
        join(&mut self.devices, other.devices);
        join(&mut self.nft, other.nft);
        join(&mut self.chains, other.chains);
        join(&mut self.nat, other.nat);
        join(&mut self.rule_tables, other.rule_tables);
    }
}

/// A released section names nothing installed and no tunnels. It keeps `addresses` (the
/// fleet's own addresses, MACs and taps, and each VM's last exit: `lease` gives them back on
/// the next start, rebased when the slot moved, and the tunnel choice prefers the same
/// configs) and the last start's `wireguard` report (the controller shows it).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Network {
    /// The fleet's uid as its kernel names were made from it (a fleet converted from an
    /// earlier record: the part its names show).
    pub owner: String,
    pub slot: Option<u8>,
    pub lease: Lease,
    /// `wireguard::LAYOUT` for tunnels this version set up; an earlier layout's are left as
    /// they are until the fleet's stop.
    pub layout: i64,
    pub addresses: AddressMap,
    pub installed: Installed,
    pub tunnels: Vec<Exit>,
    pub wireguard: Option<Report>,
    pub wireguard_error: Option<String>,
    pub wireguard_replaced_at: Option<f64>,
}

impl Section for Network {
    const KEY: &'static str = "network";
}

impl Network {
    /// Whether the observation checks its tunnels: leased, tunnels of this version's layout,
    /// and the node's tunnels on (a released section, or an earlier layout's tunnels, are
    /// left as they are).
    pub fn checked(&self) -> bool {
        self.lease == Lease::Leased && self.layout == wireguard::LAYOUT && self.addresses.values().any(|a| a.exit.is_some())
            && wireguard::Settings::configured().is_some()
    }
}

fn error(e: kernel::Error) -> Error {
    match e.errno {
        Some(errno) => Error::Os { errno, strerror: e.message, filename: None, filename2: None },
        None => Error::control(e.message),
    }
}

/// The fleet's network section as last written.
pub fn read(work: &Path) -> Result<Network> {
    fleet_record::read(work).map_err(error)
}

/// Change the fleet's network section under its record's lock.
pub fn update<T>(work: &Path, change: impl FnOnce(&mut Network) -> Result<T>) -> Result<T> {
    fleet_record::update(work, |n| change(n).map_err(|e| kernel::Error::control(e.to_string()))).map_err(error)
}

/// How the section follows the fleet's WireGuard links (`wireguard::Names`).
fn names(work: &Path) -> impl Fn(&[String], bool) -> Result<()> + '_ {
    move |links, add| update(work, |n| {
        n.installed.devices.retain(|d| !links.contains(d));
        if add {
            n.installed.devices.extend(links.iter().cloned());
        }
        Ok(())
    })
}

/// Fleet workspaces and preparations with a control record.
fn works(control_root: &Path) -> Result<Vec<PathBuf>> {
    let list = |dir: &Path| -> Result<Vec<PathBuf>> {
        match std::fs::read_dir(dir) {
            Ok(entries) => entries.map(|e| e.map(|e| e.path()).map_err(|e| Error::from_io(&e, Some(dir)))).collect(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(Error::from_io(&e, Some(dir))),
        }
    };
    let projects = control_root.join("projects");
    let mut found = Vec::new();
    for named in list(&control_root.join(fleet_record::HOME))? {
        let work = projects.join(named.file_name().unwrap_or_default());
        for prep in list(&named.join("preparations"))? {
            found.push(work.join("preparations").join(prep.file_name().unwrap_or_default()));
        }
        found.push(work);
    }
    found.sort();
    Ok(found)
}

/// Every fleet's network section on the node.
pub fn all(control_root: &Path) -> Result<Vec<(PathBuf, Network)>> {
    works(control_root)?.into_iter().map(|work| {
        let network = read(&work)?;
        Ok((work, network))
    }).collect()
}

/// Cached summary of one fleet's network section, validated by its `fleet.json` stat key
/// `(dev, ino, mtime_sec, mtime_nsec, len)` so unchanged stopped fleets are never opened or
/// JSON-parsed while holding host-wide `allocation.lock`.
#[derive(Clone)]
struct LeaseSummary {
    owner: String,
    slot: Option<u8>,
    lease: Lease,
    has_installed: bool,
}

fn read_lease_summary(work: &Path) -> Result<LeaseSummary> {
    use std::collections::HashMap;
    use std::os::unix::fs::MetadataExt;
    use std::sync::{LazyLock, Mutex};
    type StatKey = (u64, u64, i64, i64, u64);
    static LEASE_CACHE: LazyLock<Mutex<HashMap<PathBuf, (StatKey, LeaseSummary)>>> = LazyLock::new(Default::default);
    const MAX_CACHED: usize = 16_384;

    let file = fleet_record::home(work).map_err(error)?.join("fleet.json");
    let stat = match std::fs::metadata(&file) {
        Ok(m) => Some((m.dev(), m.ino(), m.mtime(), m.mtime_nsec(), m.len())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(Error::from_io(&e, Some(&file))),
    };
    let Some(key) = stat else {
        LEASE_CACHE.lock().unwrap_or_else(|e| e.into_inner()).remove(&file);
        return Ok(LeaseSummary { owner: String::new(), slot: None, lease: Lease::Released, has_installed: false });
    };
    if let Some((cached_key, summary)) = LEASE_CACHE.lock().unwrap_or_else(|e| e.into_inner()).get(&file) {
        if *cached_key == key {
            return Ok(summary.clone());
        }
    }
    let network = read(work)?;
    let summary = LeaseSummary {
        owner: network.owner,
        slot: network.slot,
        lease: network.lease,
        has_installed: network.installed != Installed::default(),
    };
    let mut cache = LEASE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if cache.len() >= MAX_CACHED {
        cache.clear();
    }
    cache.insert(file, (key, summary.clone()));
    Ok(summary)
}

/// The leased slot for the fleet at `work` with uid `uid`: its own slot when no other
/// fleet's section leases it, else the first free one of `slots`, with its addresses moved
/// there. Refused when another fleet on the node has kernel names this uid would also make
/// (the same first 7 characters): nothing is created for it.
pub fn lease(control_root: &Path, work: &Path, uid: &str, slots: impl Iterator<Item = i64>) -> Result<(u8, AddressMap)> {
    let mut used = std::collections::HashSet::new();
    let self_path = crate::files::lexical_path(work);
    for other in works(control_root)? {
        if crate::files::lexical_path(&other) == self_path {
            continue;
        }
        let network = read_lease_summary(&other)?;
        let named = network.lease == Lease::Leased || network.has_installed;
        if named && network.owner != uid && network.owner.get(..7).is_some_and(|o| uid.get(..7) == Some(o)) {
            return Err(Error::control(format!(
                "fleet uid {uid} begins with the same 7 characters as the fleet at {}, whose kernel names (taps, links, tables) it would share; \
                 this fleet is refused on this node (recreate it to get another uid)",
                other.display()
            )));
        }
        if network.lease == Lease::Leased {
            if let Some(s) = network.slot {
                used.insert(s);
            }
        }
    }
    let mine = read(work)?;
    let slot = match mine.slot.filter(|s| !used.contains(s)) {
        Some(slot) => slot,
        None => slots.filter_map(|s| u8::try_from(s).ok()).find(|s| !used.contains(s))
            .ok_or_else(|| Error::control("all project network leases are allocated"))?,
    };
    let addresses = if mine.slot == Some(slot) { mine.addresses } else { net::rebase(&mine.addresses, slot)? };
    Ok((slot, addresses))
}

impl Report {
    fn with_wait(self, seconds: f64) -> Self {
        Self { waited_s: wireguard::ms(seconds.max(0.0)), ..self }
    }
}

/// Set up the fleet's network from its section (leased, with its slot and addresses): name
/// what it will create, create it, record the result. Answers the addresses (with each
/// VM's WireGuard exit).
/// Wait for the node's tunnel allowance before reading the fleet's record.
pub fn setup(work: &Path, uid: &str, vms: &[Vm], publish: Option<&crate::ports::Policy>, before: &dyn Fn(&[Vm]) -> Result<f64>) -> Result<AddressMap> {
    let waited_s = before(vms)?;
    let held = read(work)?;
    let slot = match (held.lease, held.slot) {
        (Lease::Leased, Some(slot)) => i64::from(slot),
        _ => return Err(Error::control("the fleet's network section leases no slot: it is not set up")),
    };
    // Links an earlier start left (its teardown never ran): exactly those it named.
    let leftover: Vec<String> = held.installed.devices.iter().filter(|d| d.starts_with(wireguard::LINK_PREFIX)).cloned().collect();
    let name = names(work);
    wireguard::delete(&leftover, &name)?;
    let planned = net::planned(uid, slot, vms, &held.addresses)?;
    update(work, |n| Ok(n.installed.add(planned)))?;
    let assigned = net::setup(uid, slot, vms, &held.addresses, publish, &name)?;
    update(work, |n| {
        n.layout = wireguard::LAYOUT;
        if let Some(assigned) = assigned {
            n.addresses = assigned.addresses;
            n.tunnels = assigned.tunnels;
            n.wireguard = assigned.report.map(|report| report.with_wait(waited_s));
        }
        Ok(n.addresses.clone())
    })
}

/// Remove exactly what the section names, then forget it and release the slot. A released
/// section names nothing: tearing down again does nothing.
pub fn teardown(work: &Path, uid: &str, progress: Option<Progress>) -> Result<()> {
    let held = read(work)?;
    if held.lease == Lease::Released && held.installed == Installed::default() {
        return Ok(());
    }
    net::teardown(uid, &held.installed, &held.addresses, progress)?;
    update(work, |n| {
        n.installed = Installed::default();
        n.tunnels.clear();
        n.lease = Lease::Released;
        Ok(())
    })
}

/// Retire the VMs not in `active`: their taps and NAT lines, then the section forgets the lines.
pub fn retire(work: &Path, uid: &str, active: &[String]) -> Result<()> {
    let held = read(work)?;
    let Some(slot) = held.slot.filter(|_| held.lease == Lease::Leased) else { return Ok(()) };
    let removed = net::retire(uid, slot.into(), &held.installed, &held.addresses, active)?;
    update(work, |n| Ok(n.installed.nat.retain(|l| !removed.contains(l))))
}

/// Current records require no conversion.
pub fn convert(_work: &Path) -> Result<()> { Ok(()) }

/// Remove orphaned WireGuard links and rules outside every recorded installation.
pub fn sweep(control_root: &Path) -> Result<Vec<String>> {
    let mut named = Installed::default();
    for (_, network) in all(control_root)? {
        named.add(network.installed);
    }
    wireguard::sweep(&named)
}

/// The fleet at `work` leases `slot` for `addresses`, its kernel names made from `uid`
/// (written before anything is created for it).
pub fn hold(work: &Path, uid: &str, slot: u8, addresses: AddressMap) -> Result<()> {
    update(work, |n| {
        n.owner = uid.to_owned();
        n.slot = Some(slot);
        n.lease = Lease::Leased;
        n.addresses = addresses;
        Ok(())
    })
}

/// While the fleet runs (each observation): its tunnels checked and the dead replaced
/// (`wireguard::repair`), for a fleet whose tunnels this version set up. The section follows
/// at once; the policy file is the caller's. Answers what changed, or None.
pub fn repair(work: &Path, uid: &str, vms: &[Vm], suspects: &[wireguard::Suspect], now: f64) -> Result<Option<wireguard::Assigned>> {
    let held = read(work)?;
    if !held.checked() {
        return Ok(None);
    }
    let may_replace = now - held.wireguard_replaced_at.unwrap_or(0.0) >= multiplet_config::get().network.wireguard_replace_interval_s;
    let name = names(work);
    let repaired = wireguard::repair(uid, vms, &held.addresses, &held.tunnels, suspects, may_replace, &held.installed.devices, &name)?;
    let Some(assigned) = repaired else { return Ok(None) };
    update(work, |n| {
        n.addresses = assigned.addresses.clone();
        n.tunnels = assigned.tunnels.clone();
        if let Some(report) = &assigned.report {
            n.wireguard = Some(report.clone());
            if report.added > 0 {
                n.wireguard_replaced_at = Some(now);
            }
        }
        Ok(())
    })?;
    Ok(Some(assigned))
}

#[test]
fn stored_report_rounds_waited_seconds_and_omits_zero() {
    let root = tempfile::tempdir().unwrap();
    let work = root.path().join("projects/f");
    let file = fleet_record::home(&work).unwrap().join(fleet_record::NAME);
    for (seconds, expected) in [(1.23456, Some(1.235)), (0.0, None)] {
        update(&work, |n| Ok(n.wireguard = Some(Report::default().with_wait(seconds)))).unwrap();
        let stored: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        let report = stored["network"]["wireguard"].as_object().unwrap();
        assert_eq!(report.get("waited_s"), expected.map(serde_json::Value::from).as_ref());
    }
}
