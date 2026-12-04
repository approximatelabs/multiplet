//! Hard RAM admission and explicit CPU quotas, with reproducible placement.
//!
//! A fleet that does not fit because other fleets occupy the host is `Capacity`:
//! the controller re-queues it. Only a spec that could never fit on an empty host
//! is `Control`. `decide` uses the same packer, so the controller and the node
//! agree.

use multiplet_kernel::fs as kfs;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use crate::edge::{self, same};
use crate::error::{Error, Kind, Result};
use crate::model::{self, cpu_total, vm_id, vm_cpu, CpuId, Profile};
use crate::policy::{compensated_sum, NodeCapacity, NodeMap, Packer};
use crate::system;

pub const MIB: i64 = 1024 * 1024;

pub const NODE_ROOT: &str = "/sys/devices/system/node";
pub const EFFECTIVE_CPUS: &str = "/sys/fs/cgroup/cpuset.cpus.effective";
pub const CPU_ROOT: &str = "/sys/devices/system/cpu";

fn finite(value: &Value) -> Option<f64> {
    edge::finite(value).ok().filter(|n| n.is_finite())
}

/// Guest CPU count. A present `vcpu` is kept as written.
pub fn vcpu_of(vm: &Value) -> Result<Value> {
    if edge::object(vm)?.contains_key("vcpu") {
        return Ok(vm["vcpu"].clone());
    }
    let basis = edge::opt(vm, "cpuLimit")?.or(edge::opt(vm, "cpuQuota")?);
    Ok(basis.and_then(finite).map_or(1, |n| n.ceil().max(1.0) as i64).into())
}

fn quotas_match(old: &Value, vm: &Value) -> Result<bool> {
    let left = edge::object(old)?.get("cpuQuota");
    let right = edge::object(vm)?.get("cpuQuota");
    Ok(match (left, right) {
        (Some(a), Some(b)) => same(a, b),
        (None, Some(b)) => same(&vcpu_of(old)?, b),
        (Some(a), None) => same(a, &vcpu_of(vm)?),
        (None, None) => same(&vcpu_of(old)?, &vcpu_of(vm)?),
    })
}

/// RAM the guest sees (`memoryLimitMiB`), defaulting to the guarantee.
fn memory_limit_mib(vm: &Value) -> Result<i64> {
    let fields = edge::object(vm)?;
    mib_count(fields.get("memoryLimitMiB").or_else(|| fields.get("memoryMiB"))
        .ok_or_else(|| Error::invalid("missing memoryMiB"))?)
}

/// MiB above the guarantee that the host may reclaim. Zero is not preemptible.
pub fn burst_of(vm: &Value) -> Result<i64> {
    let limit = memory_limit_mib(vm)?;
    let guarantee = mib_count(edge::field(vm, "memoryMiB")?)?;
    Ok((limit - guarantee).max(0))
}

fn mib_count(value: &Value) -> Result<i64> {
    if let Ok(n) = edge::whole(value) {
        return Ok(n);
    }
    Ok(edge::finite(value).map_err(|_| Error::invalid("expected a memory amount"))? as i64)
}

fn numa_nodes(root: &Path) -> Result<Vec<(i32, std::path::PathBuf)>> {
    let entries = match crate::observe::entries(root) {
        Ok(entries) => entries,
        Err(error) if error.is(Kind::Io) => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut found = Vec::new();
    for entry in entries {
        let name = multiplet_disk::exports::text::fsdecode(Path::new(entry.file_name().unwrap_or_default()).as_os_str());
        let Some(rest) = name.strip_prefix("node") else { continue };
        if !rest.starts_with(|c: char| c.is_ascii_digit()) {
            continue;
        }
        let Ok(id) = rest.parse::<i32>() else { continue };
        found.push((id, entry));
    }
    found.sort_by_key(|(id, _)| *id);
    Ok(found)
}

fn local_cpus(node: &Path, effective: Option<&[CpuId]>) -> Result<Vec<CpuId>> {
    let mut cpus = system::cpus(&kfs::read_text(&node.join("cpulist"))?)?;
    if let Some(allowed) = effective {
        cpus.retain(|cpu| allowed.contains(cpu));
        cpus.sort_unstable();
        cpus.dedup();
    }
    Ok(cpus)
}

fn require_cpus(value: &Value) -> Result<Vec<CpuId>> {
    let items = value.as_array().ok_or_else(|| Error::invalid("expected a cpu list"))?;
    items
        .iter()
        .map(|cpu| edge::cpu_id(cpu).ok_or_else(|| Error::invalid("cpu id must be a nonnegative integer")))
        .collect()
}

/// Initial pools from the CPUs this host can actually allocate.
pub fn default_contract(
    root: &Path,
    effective: &Path,
    reserve_host_cpus: u64,
    inference_cpus: &[u64],
) -> Result<Value> {
    let allowed = system::cpus(&kfs::read_text(effective)?)?;
    let mut nodes = Vec::new();
    for (id, node) in numa_nodes(root)? {
        nodes.push((id, local_cpus(&node, Some(&allowed))?));
    }
    let inference = inference_cpus
        .iter()
        .map(|cpu| i32::try_from(*cpu).map_err(|_| Error::invalid("inference cpu id is out of range")))
        .collect::<Result<Vec<_>>>()?;
    let reserve = i64::try_from(reserve_host_cpus).map_err(|_| Error::control("reserveHostCpus must be a nonnegative integer"))?;
    let profile = model::derived_contract(nodes, reserve, &inference)?;
    let mut contract = json!({
        "version": model::CONTRACT_VERSION,
        "controlCpus": profile.control_cpus,
        "harnessCpus": profile.harness_cpus,
        "workerCpus": profile.worker_cpus,
    });
    if !profile.inference_cpus.is_empty() {
        contract["inferenceCpus"] = json!(profile.inference_cpus);
    }
    Ok(contract)
}

/// NUMA nodes, their CPUs inside the host cpuset, and MiB that can back a new
/// reservation (free plus reclaimable file and slab pages).
pub fn topology(root: &Path, effective: &Path) -> Result<Vec<Value>> {
    let mut nodes = Vec::new();
    for (id, node) in numa_nodes(root)? {
        let mut memory: BTreeMap<String, f64> = BTreeMap::new();
        for line in kfs::read_text(&node.join("meminfo"))?.lines() {
            if !line.ends_with("kB") {
                continue;
            }
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.len() < 4 {
                return Err(Error::invalid(format!("short meminfo line in {}", node.display())));
            }
            let amount: i64 = fields[3]
                .parse()
                .map_err(|_| Error::invalid(format!("bad meminfo amount in {}", node.display())))?;
            memory.insert(fields[2].trim_end_matches(':').to_string(), amount as f64 / 1024.0);
        }
        let reclaimable = ["Active(file)", "Inactive(file)", "SReclaimable"]
            .iter()
            .map(|key| memory.get(*key).copied().unwrap_or(0.0))
            .sum::<f64>();
        let allowed = if effective.exists() {
            Some(system::cpus(&kfs::read_text(effective)?)?)
        } else {
            None
        };
        let local = local_cpus(&node, allowed.as_deref())?;
        let free = memory.get("MemFree").copied().ok_or_else(|| Error::invalid("missing MemFree"))?;
        nodes.push(json!({"id": id, "cpus": local, "available_mib": edge::number(free + reclaimable)}));
    }
    Ok(nodes)
}

/// Worker and inference pools. `reserved_cores` whole cores, SMT siblings included,
/// become inference on each node. Both returned lists are sorted.
pub fn cpu_pools(nodes: &[Value], reserved_cores: i64, cpu_root: &Path) -> Result<Value> {
    let mut worker = Vec::new();
    let mut inference = Vec::new();
    let mut by_node = Map::new();
    for node in nodes {
        let cpus = require_cpus(edge::field(node, "cpus")?)?;
        let mut groups: Vec<Vec<CpuId>> = Vec::new();
        for cpu in &cpus {
            let path = cpu_root.join(format!("cpu{cpu}/topology/thread_siblings_list"));
            let siblings = system::cpus(&kfs::read_text(&path)?)?;
            if !groups.contains(&siblings) {
                groups.push(siblings);
            }
        }
        groups.sort();
        let take = if reserved_cores < 0 {
            (groups.len() as i64 + reserved_cores).max(0) as usize
        } else {
            (reserved_cores as usize).min(groups.len())
        };
        let mut reserved: Vec<CpuId> = groups.iter().take(take).flatten().copied().collect();
        reserved.sort_unstable();
        reserved.dedup();
        let local: Vec<CpuId> = cpus.into_iter().filter(|cpu| !reserved.contains(cpu)).collect();
        inference.extend(reserved);
        worker.extend(local.iter().copied());
        by_node.insert(edge::id_text(edge::field(node, "id")?)?, json!(local));
    }
    worker.sort_unstable();
    worker.dedup();
    inference.sort_unstable();
    inference.dedup();
    Ok(json!({"workers": worker, "inference": inference, "nodes": by_node}))
}

/// Harness cgroup cap and its placement charge, in MiB.
///
/// `harnessBaseMiB + max(harnessFloorMiB, agents × agentOverheadMiB) + slots × tool_transport`.
/// A fleet with no agents runs no harness and reserves nothing.
pub fn harness_memory_mib(agents: i64, config: &Value) -> Result<i64> {
    if agents == 0 {
        return Ok(0);
    }
    let resources = &multiplet_config::get().resources;
    let overhead = agents
        .checked_mul(resources.agent_overhead_mib as i64)
        .ok_or_else(|| Error::invalid("agent overhead overflows"))?;
    let body = (resources.harness_base_mib as i64)
        .checked_add(overhead.max(resources.harness_floor_mib as i64))
        .ok_or_else(|| Error::invalid("harness reservation overflows"))?;
    let slots = edge::opt(config, "harnessRuntime")?.and_then(|runtime| runtime.get("execThreads"))
        .and_then(|threads| edge::whole(threads).ok()).filter(|slots| *slots >= 1).unwrap_or(agents);
    body.checked_add(
        slots
            .checked_mul(resources.tool_transport_mib as i64)
            .ok_or_else(|| Error::invalid("tool transport overflows"))?,
    )
    .ok_or_else(|| Error::invalid("harness reservation overflows"))
}

/// Length of a list or object of agents.
pub fn length(agents: &Value) -> Result<i64> {
    match agents {
        Value::Array(items) => Ok(items.len() as i64),
        Value::Object(map) => Ok(map.len() as i64),
        _ => Err(Error::invalid("agents must be a list")),
    }
}

fn agent_count(spec: &Value) -> Result<i64> {
    length(edge::field(spec, "agents")?)
}

fn spec_vms(spec: &Value) -> Result<&Vec<Value>> {
    edge::field(spec, "vms")?
        .as_array()
        .ok_or_else(|| Error::invalid("vms must be a list"))
}

/// A fleet's record's `placement`: a copy of its ledger row's plan for the readers that cannot open
/// the root's ledger (the node service) and the harness. The ledger is the truth: the host enforces
/// and admits from it. The copy is written before the row grows (`Host.reserve`) and emptied after
/// it is dropped (`Host.release`), so a crash can leave a plan without a row, never a row
/// without a plan: the controller never counts as free what the host still holds. The host
/// service's start makes every copy equal to the ledger (`Host.convert_earlier_records`).
#[derive(Debug, Default, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Placement { pub plan: Option<Plan> }
impl multiplet_kernel::fleet_record::Section for Placement { const KEY: &'static str = "placement"; }

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Plan {
    #[serde(default, skip_serializing_if = "Option::is_none")] pub resource_contract: Option<i64>,
    pub cpu_by_node: BTreeMap<i64, f64>,
    pub memory_by_node: BTreeMap<i64, f64>,
    pub vms: Vec<PlacedVm>,
    #[serde(rename = "harnessMemoryMiB")] pub harness_memory_mib: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub harness_memory_nodes: Option<Vec<i64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub harness_cpu: Option<f64>,
}
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PlacedVm { pub id: String, #[serde(rename = "cpuNode", default, deserialize_with = "multiplet_kernel::lenient::opt_int")] pub cpu_node: Option<i64> }

/// The VMs of the fleet at `work` as its placement names them (none when it is not placed).
pub fn placed_vms(work: &Path) -> multiplet_kernel::Result<Vec<String>> {
    let placement = multiplet_kernel::fleet_record::read::<Placement>(work)?;
    Ok(placement.plan.map(|plan| plan.vms.into_iter().map(|vm| vm.id).collect()).unwrap_or_default())
}

/// Per-VM VMM overhead charged on top of each guest's guarantee.
pub fn vm_overhead_mib() -> i64 {
    multiplet_config::get().resources.vm_overhead_mib as i64
}


/// What a fleet reserves. Memory is the guarantee only; burst above it is not reserved.
pub fn demand(spec: &Value, config: &Value) -> Result<Map<String, Value>> {
    let (demand, _) = FleetDemand::read(spec_vms(spec)?, spec, config)?;
    Ok(demand.fields())
}

struct FleetDemand {
    memory_mib: f64,
    cpu: f64,
    vms: usize,
}

impl FleetDemand {
    fn read(vms: &[Value], spec: &Value, config: &Value) -> Result<(Self, i64)> {
        let overhead = vm_overhead_mib() as f64;
        let mut memory = 0.0;
        let mut quotas = Vec::with_capacity(vms.len());
        for vm in vms {
            memory += edge::finite(edge::field(vm, "memoryMiB")?)
                .map_err(|_| Error::invalid("memoryMiB must be a number"))? + overhead;
            quotas.push(model::vm_units(vm)?);
        }
        let harness = harness_memory_mib(agent_count(spec)?, config)?;
        Ok((Self { memory_mib: memory + harness as f64, cpu: cpu_total(quotas.into_iter().map(Ok))? as f64 / model::CPU_UNITS as f64, vms: vms.len() }, harness))
    }

    fn fields(&self) -> Map<String, Value> {
        [("memoryMiB".into(), edge::number(self.memory_mib)),
         ("cpu".into(), edge::number(self.cpu)),
         ("vms".into(), self.vms.into())].into_iter().collect()
    }
}

/// Pool bookkeeping is funded once, outside individual fleet reservations.
pub fn admission_capacity(capacity: &Value, config: &Value) -> Result<Value> {
    let profile = Profile::from_config(config)?;
    if !profile.enabled {
        return Ok(capacity.clone());
    }
    let mut result = edge::object(capacity)?.clone();
    let overhead = profile.pool_overhead_mib as f64;
    let have = edge::finite(result.get("memoryMiB").unwrap_or(&Value::Null))
        .map_err(|_| Error::invalid("capacity memoryMiB must be a number"))?;
    result.insert("memoryMiB".into(), edge::number((have - overhead).max(0.0)));
    let mut remaining = overhead;
    for node in result.get_mut("nodes").and_then(Value::as_array_mut).into_iter().flatten() {
        let node = node.as_object_mut().ok_or_else(|| Error::invalid("expected an object"))?;
        let have = edge::finite(node.get("memoryMiB").unwrap_or(&Value::Null))
            .map_err(|_| Error::invalid("capacity node memoryMiB must be a number"))?;
        let amount = remaining.min(have.max(0.0));
        node.insert("memoryMiB".into(), edge::number(have - amount));
        remaining -= amount;
    }
    Ok(Value::Object(result))
}

/// Residency excluded from topology's reclaimable-page estimate, keyed by node id.
/// An unreadable file is an empty object.
pub fn resident_by_node(group: &Path) -> Result<NodeMap<f64>> {
    let mut result = NodeMap::new();
    let text = match kfs::read_text(&group.join("memory.numa_stat")).map_err(Error::from) {
        Ok(text) => text,
        Err(error) if error.is(Kind::Io) => return Ok(result),
        Err(error) => return Err(error),
    };
    const COUNTED: &[&str] = &[
        "anon",
        "shmem",
        "kernel_stack",
        "pagetables",
        "sec_pagetables",
        "slab_unreclaimable",
    ];
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let Some(key) = fields.next() else { continue };
        if !COUNTED.contains(&key) {
            continue;
        }
        for value in fields {
            let Some((node, amount)) = value.split_once('=') else {
                return Err(Error::invalid(format!("bad numa_stat field {value}")));
            };
            let node = node.strip_prefix('N').unwrap_or(node);
            let node: i32 = node.parse().map_err(|_| Error::invalid(format!("bad numa node {node}")))?;
            let amount: i64 = amount.parse().map_err(|_| Error::invalid(format!("bad numa amount {amount}")))?;
            let held = result.get(node).copied().unwrap_or(0.0);
            result.set(node, held + amount as f64 / MIB as f64);
        }
    }
    Ok(result)
}

/// Whether this node runs the memory reclaimer.
pub fn reclaim_enabled(_config: &Value) -> Result<bool> {
    Ok(multiplet_config::get().reclaim.enabled)
}

/// RAM the host keeps free. The default is half the host reserve, at least 2 GiB.
fn host_floor_mib() -> i64 {
    let config = multiplet_config::get();
    config
        .reclaim
        .floor_mib
        .unwrap_or((config.resources.host_reserve_mib / 2).max(2048)) as i64
}

fn node_ids(nodes: &[Value]) -> Result<Vec<i32>> {
    nodes.iter().map(|node| {
        let id = edge::whole(edge::field(node, "id")?)
            .map_err(|_| Error::invalid("node id must be an integer"))?;
        i32::try_from(id).map_err(|_| Error::invalid("node id must be an integer"))
    }).collect()
}

/// A live-id list stores the id itself. Older rows stored a VM object.
fn live_id(value: &Value) -> Result<String> {
    if value.is_object() {
        vm_id(value)
    } else {
        edge::id_text(value).map_err(|_| Error::invalid("vm id must be a string or integer"))
    }
}

/// Per-node MiB one allocation's preemptible VMs hold above their guarantees.
fn burst_by_node(allocation: &Value, nodes: &[i32]) -> Result<NodeMap<f64>> {
    let mut held = NodeMap::new();
    for &id in nodes {
        held.set(id, 0.0);
    }
    let empty = Value::Object(Map::new());
    let resident = edge::opt(allocation, "vmResidentByNode")?.unwrap_or(&empty);
    let vms = edge::opt(allocation, "vms")?.and_then(Value::as_array);
    for vm in vms.into_iter().flatten() {
        if edge::object(vm)?.get("memoryMiB").is_none() || burst_of(vm)? <= 0 {
            continue;
        }
        let id = vm_id(vm)?;
        let mut by: NodeMap<f64> = NodeMap::new();
        if let Some(entry) = resident.as_object().and_then(|map| map.get(&id).or_else(|| map.get(&format!("\u{1}{id}")))) {
            if !entry.is_null() && entry.as_object().is_some_and(|m| !m.is_empty()) {
                let map = edge::object(entry)?;
                for (node, value) in map {
                    let Some(node) = edge::node_key(node) else { continue };
                    by.set(node, edge::finite(value).map_err(|_| Error::invalid("residency must be a number"))?);
                }
            }
        }
        let total: f64 = by.0.iter().map(|(_, v)| *v).sum();
        let limit = memory_limit_mib(vm)? as f64;
        let host = match edge::opt(vm, "hostMemoryMiB")? {
            Some(value) => mib_count(value)? as f64,
            None => limit,
        };
        let overhead = (host - limit).max(0.0);
        let guarantee = mib_count(edge::field(vm, "memoryMiB")?)? as f64;
        let over = (burst_of(vm)? as f64).min(total - guarantee - overhead);
        if over <= 0.0 || total == 0.0 {
            continue;
        }
        for (node, value) in &by.0 {
            if let Some(slot) = held.get_mut(*node) {
                *slot += over * value / total;
            }
        }
    }
    Ok(held)
}

/// Per-node burst above guarantees, summed across other fleets.
pub fn burst_credit(allocations: &[Value], nodes: &[Value]) -> Result<NodeMap<f64>> {
    let mut credit = NodeMap::new();
    let ids = node_ids(nodes)?;
    for &id in &ids {
        credit.set(id, 0.0);
    }
    for allocation in allocations {
        for (node, value) in burst_by_node(allocation, &ids)?.0 {
            *credit.get_mut(node).unwrap() += value;
        }
    }
    Ok(credit)
}

/// `field` on `node`, or `default` when that node is absent.
pub fn by_node(allocation: &Value, field: &str, node: i32, default: f64) -> Result<f64> {
    let Some(values) = edge::opt(allocation, field)? else { return Ok(default) };
    let map = values.as_object().ok_or_else(|| Error::invalid(format!("{field} must be an object")))?;
    match edge::lookup_node(map, node) {
        Some(value) => edge::finite(value).map_err(|_| Error::invalid(format!("{field} must be a number"))),
        None => Ok(default),
    }
}

/// The fleet fits once the reclaimer takes back `mib` of other fleets' burst.
pub fn awaiting_reclaim(mib: f64, message: impl Into<String>) -> Error {
    Error::new(Kind::AwaitingReclaim, message).with_mib(mib)
}

/// One node's room: free RAM, reclaimable burst, and unfilled guarantees.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Room {
    pub free: f64,
    pub reclaimable: f64,
    pub unfilled: f64,
}

/// Physical room per node. `free` can back a new guarantee now. `reclaimable` is
/// burst above guarantees. `unfilled` is other fleets' untouched guarantees.
fn host_room(nodes: &[Value], ids: &[i32], allocations: &[Value], previous: Option<&Value>, floor: f64, reclaim: bool) -> Result<NodeMap<Room>> {
    let mut room = NodeMap::new();
    let bursts = allocations.iter().map(|a| burst_by_node(a, ids)).collect::<Result<Vec<_>>>()?;
    let previous = recorded(previous);
    for (&node, item) in ids.iter().zip(nodes) {
        let unfilled = allocations.iter().zip(&bursts).map(|(a, burst)| {
            let memory = edge::finite(edge::field(edge::field(a, "resources")?, "memoryMiB")?)
                .map_err(|_| Error::invalid("memoryMiB must be a number"))?;
            let reserved = by_node(a, "memoryByNode", node, memory / ids.len() as f64)?;
            let held = by_node(a, "residentByNode", node, 0.0)? - burst.at(node)?;
            Ok((reserved - held).max(0.0))
        }).collect::<Result<Vec<_>>>()?;
        let unfilled = compensated_sum(unfilled);
        let own = match previous {
            Some(previous) => by_node(previous, "residentByNode", node, 0.0)?,
            None => 0.0,
        };
        let reclaimable = if reclaim {
            compensated_sum(bursts.iter().filter_map(|burst| burst.get(node).copied()))
        } else {
            0.0
        };
        let available = edge::finite(edge::field(item, "available_mib")?)
            .map_err(|_| Error::invalid("available_mib must be a number"))?;
        room.set(node, Room { free: available + own - unfilled - floor / ids.len() as f64, reclaimable, unfilled });
    }
    Ok(room)
}

fn recorded(value: Option<&Value>) -> Option<&Value> {
    value.filter(|value| value.as_object().is_some_and(|object| !object.is_empty()))
}

fn mi_text(n: f64) -> String {
    format!("{n:.0}")
}

fn pool_cpus<'a>(pools: &'a Value, node: i32) -> Option<&'a Value> {
    edge::lookup_node(pools.get("nodes")?.as_object()?, node)
}

/// The node's reservation for a fleet: resources, placed VMs, per-node charges,
/// and the harness reservation actually made.
#[allow(clippy::too_many_arguments)]
pub fn plan(
    spec: &Value,
    config: &Value,
    nodes: &[Value],
    pools: &Value,
    allocations: &[Value],
    previous: Option<&Value>,
    available_mib: Option<f64>,
    harness_minimum_mib: i64,
) -> Result<Value> {
    let spec_vms = spec_vms(spec)?;
    let (mut need, computed_harness_mib) = FleetDemand::read(spec_vms, spec, config)?;
    let harness_mib = computed_harness_mib.max(harness_minimum_mib);
    if !need.memory_mib.is_finite() { need.memory_mib = 0.0; }
    need.memory_mib += (harness_minimum_mib as f64 - computed_harness_mib as f64).max(0.0);
    let mut quantities = [("memoryMiB", need.memory_mib, 0.0), ("cpu", need.cpu, 0.0), ("vms", need.vms as f64, 0.0)];
    for (key, _, used) in &mut quantities {
        let parts = allocations.iter().map(|allocation| {
            let resources = edge::field(allocation, "resources")?;
            edge::finite(edge::field(resources, key)?).map_err(|_| Error::invalid(format!("{key} must be a number")))
        }).collect::<Result<Vec<_>>>()?;
        let sum = compensated_sum(parts);
        *used = if sum.is_finite() { sum } else { 0.0 };
    }
    let capacity = admission_capacity(edge::field(config, "capacity")?, config)?;
    for (key, n, u) in quantities {
        let c = edge::finite(edge::field(&capacity, key)?).map_err(|_| Error::invalid(format!("capacity {key} must be a number")))?;
        if u + n > c + 1e-8 {
            return Err(Error::capacity(format!(
                "placement does not fit: {key} requires {}, available {}",
                mi_text(n),
                mi_text(c - u)
            )));
        }
    }
    let mut old_vms = BTreeMap::new();
    if let Some(previous) = recorded(previous) {
        if let Some(vms) = edge::opt(previous, "vms")?.and_then(Value::as_array) {
            for vm in vms {
                old_vms.insert(vm_id(vm)?, vm);
            }
        }
    }
    let live = recorded(previous)
        .and_then(|previous| edge::opt(previous, "liveVmIds").ok().flatten())
        .and_then(Value::as_array);
    let live_ids = live.into_iter().flatten().map(live_id).collect::<Result<HashSet<_>>>()?;
    let mut ordered = spec_vms.iter().map(|vm| Ok((vm_id(vm)?, vm))).collect::<Result<Vec<_>>>()?;
    let mut replay_layout = None;
    if let Some(previous) = recorded(previous) {
        let requested_ids: HashSet<_> = ordered.iter().map(|(id, _)| id.as_str()).collect();
        if requested_ids.len() == old_vms.len() && old_vms.len() == live_ids.len()
            && old_vms.keys().all(|id| live_ids.contains(id) && requested_ids.contains(id.as_str()))
            && previous.get("memoryByNode").is_some()
            && previous.get("cpuByNode").is_some()
        {
            replay_layout = Some(previous);
            for (id, vm) in &ordered {
                let old = old_vms[id];
                let fields_match = vm.as_object().is_none_or(|fields| {
                    fields.iter().all(|(key, value)| {
                        old.get(key).map(|current| same(current, value)).unwrap_or(value.is_null())
                    })
                });
                let node = edge::whole(edge::field(old, "cpuNode")?).ok();
                let pool = node.and_then(|id| i32::try_from(id).ok()).and_then(|id| pool_cpus(pools, id));
                if !fields_match
                    || !quotas_match(old, vm)?
                    || pool.is_none_or(|pool| !same(edge::field(old, "cpus").unwrap_or(&Value::Null), pool))
                {
                    replay_layout = None;
                    break;
                }
            }
        }
    }
    let overhead = vm_overhead_mib() as f64;
    let harness_memory = harness_mib as f64;
    let replay = |previous: &Value, memory_by_node: Value, resources: Value| -> Result<Value> {
        let mut out = Map::new();
        out.insert("resources".into(), resources);
        let vms = ordered.iter().map(|(id, _)| old_vms[id].clone()).collect();
        out.insert("vms".into(), Value::Array(vms));
        out.insert("cpuByNode".into(), previous["cpuByNode"].clone());
        out.insert("memoryByNode".into(), memory_by_node);
        out.insert("harnessMemoryMiB".into(), edge::number(harness_memory));
        out.insert(
            "harnessMemoryNodes".into(),
            Value::Array(nodes.iter().map(|node| edge::field(node, "id").cloned()).collect::<Result<_>>()?),
        );
        out.insert("memoryPolicy".into(), json!("per-vm"));
        out.insert("workerCpus".into(), edge::field(pools, "workers")?.clone());
        out.insert("inferenceCpus".into(), edge::field(pools, "inference")?.clone());
        Ok(Value::Object(out))
    };
    if let Some(previous) = replay_layout {
        let demand = Value::Object(need.fields());
        if same(edge::field(previous, "resources")?, &demand) {
            return replay(previous, previous["memoryByNode"].clone(), demand);
        }
    }
    let need_memory = need.memory_mib;
    let old = match recorded(previous) {
        Some(previous) => finite(edge::field(edge::field(previous, "resources")?, "memoryMiB")?).unwrap_or(0.0),
        None => 0.0,
    };
    let growth = (need_memory - old).max(0.0);
    let all_nodes = node_ids(nodes)?;
    let floor = host_floor_mib() as f64;
    let room = host_room(nodes, &all_nodes, allocations, previous, floor, reclaim_enabled(config)?)?;
    let credit_total = compensated_sum(room.0.iter().map(|(_, r)| r.reclaimable));
    let mut reclaim_mib = 0.0;
    if let Some(available) = available_mib {
        let unfilled = compensated_sum(room.0.iter().map(|(_, r)| r.unfilled));
        let free = available - unfilled - floor;
        if growth > 0.0 && growth > free + credit_total + 1e-8 {
            return Err(Error::capacity(format!(
                "host RAM headroom insufficient: {} MiB new reservation; {} MiB available, {} MiB of it backs other fleets' unfilled guarantees, {} MiB host floor, {} MiB reclaimable burst",
                mi_text(growth),
                mi_text(available),
                mi_text(unfilled),
                mi_text(floor),
                mi_text(credit_total)
            )));
        }
        reclaim_mib = (growth - free).max(0.0);
    }
    let awaiting = |reclaim_mib: f64| -> Result<()> {
        if reclaim_mib > 1e-8 {
            return Err(awaiting_reclaim(
                reclaim_mib,
                format!(
                    "waiting_reclaim: {} MiB of other fleets' burst above their guarantees must be reclaimed first",
                    mi_text(reclaim_mib)
                ),
            ));
        }
        Ok(())
    };
    if let Some(previous) = replay_layout {
        let resources = edge::field(previous, "resources")?;
        if same(edge::field(resources, "cpu")?, &edge::number(need.cpu)) && same(edge::field(resources, "vms")?, &need.vms.into()) {
            let delta = need_memory
                - finite(edge::field(resources, "memoryMiB")?).unwrap_or(0.0);
            let share = if nodes.is_empty() { 0.0 } else { delta / nodes.len() as f64 };
            let mut memory_by_node = Map::new();
            let existing = edge::object(&previous["memoryByNode"])?;
            for (key, value) in existing {
                let current = edge::finite(value).map_err(|_| Error::invalid("memoryByNode must be numeric"))?;
                memory_by_node.insert(key.clone(), edge::number(current + share));
            }
            awaiting(reclaim_mib)?;
            return replay(previous, Value::Object(memory_by_node), Value::Object(need.fields()));
        }
    }
    let mut headroom = NodeMap::new();
    for &node in &all_nodes {
        let share = if nodes.is_empty() { 0.0 } else { floor / nodes.len() as f64 };
        let row = room.at(node)?;
        let raw = row.free + share + row.reclaimable;
        if raw < -1e-8 {
            return Err(Error::capacity(format!(
                "NUMA node {node} lacks memory headroom for host reservation"
            )));
        }
        headroom.set(node, (raw - share).max(0.0));
    }
    let mut node_cpu: NodeMap<f64> = NodeMap(headroom.keys().into_iter().map(|n| (n, 0.0)).collect());
    for allocation in allocations {
        let recorded_cpu = edge::opt(allocation, "cpuByNode")?.filter(|value| value.as_object().is_some());
        for node in node_cpu.keys() {
            let amount = if recorded_cpu.is_some() {
                by_node(allocation, "cpuByNode", node, 0.0)?
            } else {
                let resources = edge::field(allocation, "resources")?;
                finite(edge::field(resources, "cpu")?).unwrap_or(0.0) / nodes.len() as f64
            };
            *node_cpu.get_mut(node).unwrap() += amount;
        }
    }
    ordered.sort_by_key(|(id, _)| !old_vms.contains_key(id));
    let mut requests = Vec::with_capacity(ordered.len());
    for (id, vm) in ordered {
        let memory = mib_count(edge::field(vm, "memoryMiB")?)? as f64 + overhead;
        requests.push((id, vm, memory, vm_cpu(vm)?, vcpu_of(vm)?));
    }
    let free_nodes = all_nodes.iter().map(|&node| {
        let pool = pool_cpus(pools, node).ok_or_else(|| Error::invalid(format!("missing cpu pool for node {node}")))?;
        let width = length(pool)? as f64;
        Ok(NodeCapacity {
            id: node, memory_mib: *headroom.at(node)?, cpu: width - node_cpu.at(node)?,
            total_cpu: width, slots: None,
        })
    });
    let mut packer = Packer::new(free_nodes)?;
    for (id, _, memory, quota, vcpu) in &requests {
        let vcpu = if vcpu.is_null() { quota.ceil().max(1.0) } else {
            edge::finite(vcpu).map_err(|_| Error::invalid("expected a number"))?
        };
        let former = old_vms.get(id).filter(|old| old.get("cpuNode").is_some());
        packer.place(id, *quota, vcpu,
            || former.map(|vm| edge::whole(&vm["cpuNode"]).map_err(|_| Error::invalid("cpuNode must be an integer"))).transpose(),
            || {
                let nodes = former.map(|vm| {
                    let list = edge::field(vm, "memoryNodes")?.as_array().ok_or_else(|| Error::invalid("memoryNodes must be a list"))?;
                    list.iter().map(|n| edge::whole(n).ok().and_then(|n| i32::try_from(n).ok())
                        .ok_or_else(|| Error::invalid("memory node must be an integer"))).collect::<Result<Vec<_>>>()
                }).transpose()?;
                Ok((*memory, nodes))
            })?;
    }
    let packing = packer.finish(harness_mib)?;
    awaiting(reclaim_mib)?;
    let mut placements = Vec::new();
    for (id, vm, _, quota, width) in requests {
        let placed = packing.vms.get(&id).ok_or_else(|| Error::invalid(format!("missing placement for {id}")))?;
        let mut out = edge::object(vm)?.clone();
        if !out.contains_key("cpuQuota") { out.insert("cpuQuota".into(), width.clone()); }
        out.insert("cpuReserved".into(), edge::number(quota));
        if !out.contains_key("cpuLimit") { out.insert("cpuLimit".into(), width); }
        let cpu_node = placed.cpu_node;
        let pool = pool_cpus(pools, cpu_node).ok_or_else(|| Error::invalid(format!("missing cpu pool for node {cpu_node}")))?;
        out.insert("cpus".into(), pool.clone());
        out.insert("cpuNode".into(), json!(cpu_node));
        out.insert("memoryNodes".into(), json!(placed.memory_nodes));
        let policy = match old_vms.get(&id).filter(|vm| vm.get("cpuNode").is_some()) {
            Some(old) => old.get("memoryPolicy").cloned().unwrap_or_else(|| json!("interleave")),
            None => json!("preferred"),
        };
        out.insert("memoryPolicy".into(), policy);
        let former = old_vms.get(&id).filter(|vm| vm.as_object().is_some_and(|o| !o.is_empty()));
        out.insert(
            "allowedMemoryNodes".into(),
            match former.and_then(|vm| vm.get("allowedMemoryNodes")) {
                Some(nodes) => nodes.clone(),
                None => json!(all_nodes),
            },
        );
        out.insert(
            "hostMemoryMiB".into(),
            edge::number(memory_limit_mib(vm)? as f64 + overhead),
        );
        placements.push(Value::Object(out));
    }
    let mut carrying: Vec<i32> = packing.harness.0.iter().filter(|(_, share)| *share > 0.0).map(|(n, _)| *n).collect();
    carrying.sort_unstable();
    let mut out = Map::new();
    out.insert("resources".into(), Value::Object(need.fields()));
    out.insert("vms".into(), Value::Array(placements));
    out.insert("cpuByNode".into(), Value::Object(packing.cpu.object()));
    out.insert("memoryByNode".into(), Value::Object(packing.memory.object()));
    out.insert("harnessMemoryMiB".into(), edge::number(harness_memory));
    out.insert(
        "harnessMemoryNodes".into(),
        json!(if carrying.is_empty() { all_nodes } else { carrying }),
    );
    out.insert("memoryPolicy".into(), json!("per-vm"));
    out.insert("workerCpus".into(), edge::field(pools, "workers")?.clone());
    out.insert("inferenceCpus".into(), edge::field(pools, "inference")?.clone());
    Ok(Value::Object(out))
}
