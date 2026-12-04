//! Pure placement shared by node admission and host enforcement.
//!
//! `pack` is the one per-NUMA packer behind `plan` (the node) and `decide` (the
//! controller pre-check), so the two cannot disagree.

use serde_json::{Map, Value};

use crate::edge;
use crate::error::{Error, Result};
use crate::model::{cpu_weight, CPU_UNITS};
use std::collections::BTreeMap;

/// A map keyed by NUMA node id, in insertion order.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct NodeMap<T>(pub Vec<(i32, T)>);

impl<T: Clone> NodeMap<T> {
    pub fn new() -> Self {
        NodeMap(Vec::new())
    }
    pub fn set(&mut self, node: i32, value: T) {
        match self.0.iter_mut().find(|(n, _)| *n == node) {
            Some(slot) => slot.1 = value,
            None => self.0.push((node, value)),
        }
    }
    pub fn get(&self, node: i32) -> Option<&T> {
        self.0.iter().find(|(n, _)| *n == node).map(|(_, v)| v)
    }
    pub fn get_mut(&mut self, node: i32) -> Option<&mut T> {
        self.0.iter_mut().find(|(n, _)| *n == node).map(|(_, v)| v)
    }
    pub fn contains(&self, node: i32) -> bool {
        self.get(node).is_some()
    }
    pub fn keys(&self) -> Vec<i32> {
        self.0.iter().map(|(n, _)| *n).collect()
    }
    pub fn at(&self, node: i32) -> Result<&T> {
        self.get(node).ok_or_else(|| Error::invalid(format!("missing node {node}")))
    }
}

impl NodeMap<f64> {
    pub fn object(&self) -> Map<String, Value> {
        self.0.iter().map(|(n, v)| (n.to_string(), edge::number(*v))).collect()
    }
}

/// Where `pack` put a fleet.
#[derive(Debug, Clone, PartialEq)]
pub struct Packing {
    pub vms: BTreeMap<String, VmPlacement>,
    pub memory: NodeMap<f64>,
    pub cpu: NodeMap<f64>,
    pub harness: NodeMap<f64>,
}

fn node_id(node: &Value) -> Result<i32> {
    let id = edge::whole(edge::field(node, "id")?)
        .map_err(|_| Error::invalid("NUMA node id must be an integer"))?;
    i32::try_from(id).map_err(|_| Error::invalid("NUMA node id must be an integer"))
}

fn amount(value: &Value) -> Result<f64> {
    edge::finite(value).map_err(|_| Error::invalid("expected a number"))
}

fn hundredths_of(cpu: f64) -> i64 {
    (cpu * 100.0).round_ties_even() as i64
}

#[derive(Debug, Clone, PartialEq)]
pub struct VmPlacement {
    pub cpu_node: i32,
    pub memory_nodes: Vec<i32>,
}

pub(crate) struct NodeCapacity {
    pub id: i32,
    pub cpu: f64,
    pub total_cpu: f64,
    pub memory_mib: f64,
    pub slots: Option<f64>,
}

fn mi_text(n: f64) -> String {
    format!("{n:.0}")
}

/// Place `vms` onto `nodes`.
///
/// Each VM takes CPU on the least-loaded pool wide enough for it, and memory on
/// that node when it fits, otherwise on the node with the most room (a split
/// placement). `Capacity` means the fleet does not fit right now. `Control`
/// means a VM is wider than every CPU pool. `harness_memory` is then spread in
/// proportion to the room each node has left. `retained` keeps a running VM on
/// its previous node.
/// `need` MiB does not fit in `have` MiB. Whole amounts compare as integers, so a
/// reservation of `2^53 + 1` is larger than a node of `2^53`.
fn exceeds(need: i64, have: f64) -> bool {
    if have.is_finite() && have.fract() == 0.0 && have >= i64::MIN as f64 && have < i64::MAX as f64 {
        let whole = have as i64;
        if whole as f64 == have {
            return need > whole;
        }
    }
    (need as f64) > have + 1e-8
}

fn finite(n: f64) -> Result<f64> {
    if n.is_finite() { Ok(n) } else { Err(Error::invalid("expected a number")) }
}

#[derive(Clone)]
struct Pool {
    width: f64,
    used: i128,
    assigned: i128,
    slots: Option<f64>,
    free_mib: f64,
    charged_mib: f64,
}

pub(crate) struct Packer {
    pools: NodeMap<Pool>,
    placed: BTreeMap<String, VmPlacement>,
}

impl Packer {
    pub(crate) fn new(nodes: impl IntoIterator<Item = Result<NodeCapacity>>) -> Result<Self> {
        let mut pools = NodeMap::new();
        for node in nodes {
            let node = node?;
            let free_mib = finite(node.memory_mib)?;
            let width = finite(node.total_cpu)?;
            let used = i128::from(hundredths_of(width - finite(node.cpu)?));
            pools.set(node.id, Pool { width, used, free_mib, assigned: 0, charged_mib: 0.0,
                slots: node.slots.map(finite).transpose()? });
        }
        Ok(Self { pools, placed: BTreeMap::new() })
    }

    pub(crate) fn place(&mut self, name: &str, quota: f64, vcpu: f64,
        pinned: impl FnOnce() -> Result<Option<i64>>,
        memory: impl FnOnce() -> Result<(f64, Option<Vec<i32>>)>) -> Result<()> {
        let units = i128::from(hundredths_of(quota));
        let mut candidates = self.pools.0.iter().filter(|(_, pool)| pool.width >= vcpu
            && pool.used + units <= i128::from(hundredths_of(pool.width))
            && pool.slots.is_none_or(|left| left >= 1.0)).peekable();
        let pin = if candidates.peek().is_some() { pinned()? } else { None };
        let chosen = candidates.filter(|(node, _)| pin.is_none_or(|id| id == i64::from(*node)))
            .min_by_key(|(node, pool)| (pool.used, *node)).map(|(node, _)| *node);
        let Some(node) = chosen else {
            if self.pools.0.iter().any(|(_, pool)| pool.width >= vcpu) {
                return Err(Error::capacity(format!(
                    "VM {name} cannot fit a worker NUMA CPU pool yet (needs {} cpus and {} cpu quota; pools currently occupied)",
                    mi_text(vcpu), mi_text(quota))));
            }
            return Err(Error::control(format!("VM {name} does not fit a worker NUMA CPU pool")));
        };
        let (need, retained) = memory()?;
        let memory_nodes = match retained {
            Some(nodes) => nodes,
            None if self.pools.at(node)?.free_mib + 1e-8 >= need => vec![node],
            None => {
                let (most, pool) = self.roomiest()?;
                if pool.free_mib + 1e-8 < need {
                    return Err(Error::capacity(format!(
                        "VM {name} does not fit remaining NUMA memory reservations: no NUMA node has room for {} MiB; most-free node {most} has {} MiB",
                        mi_text(need), mi_text(pool.free_mib))));
                }
                vec![*most]
            }
        };
        for &target in &memory_nodes {
            let charge = need / memory_nodes.len() as f64;
            let pool = self.pools.get_mut(target).ok_or_else(|| Error::invalid(format!("missing node {target}")))?;
            if pool.free_mib + 1e-8 < charge {
                return Err(Error::capacity(format!("VM {name} no longer fits its retained NUMA memory reservation")));
            }
            pool.free_mib -= charge;
            pool.charged_mib += charge;
        }
        let pool = self.pools.get_mut(node).ok_or_else(|| Error::invalid(format!("missing node {node}")))?;
        pool.used += units;
        pool.assigned += units;
        if let Some(left) = &mut pool.slots { *left -= 1.0; }
        self.placed.insert(name.to_owned(), VmPlacement { cpu_node: node, memory_nodes });
        Ok(())
    }

    fn roomiest(&self) -> Result<&(i32, Pool)> {
        self.pools.0.iter().max_by(|(a, x), (b, y)|
            x.free_mib.total_cmp(&y.free_mib).then_with(|| b.cmp(a)))
            .ok_or_else(|| Error::invalid("missing NUMA pool"))
    }

    pub(crate) fn finish(self, harness_memory: i64) -> Result<Packing> {
        let order = self.pools.keys();
        let mut charged = NodeMap(self.pools.0.iter().map(|(id, pool)| (*id, pool.charged_mib)).collect());
        let room: NodeMap<f64> = NodeMap(
            self.pools.0.iter().map(|(n, p)| (*n, p.free_mib.max(0.0))).collect(),
        );
        let total_room = compensated_sum(room.0.iter().map(|(_, v)| *v));
        if exceeds(harness_memory, total_room) {
            return Err(Error::capacity(format!(
                "NUMA nodes lack memory headroom for harness reservation: {} MiB required, {} MiB free after VM placement",
                harness_memory,
                mi_text(total_room)
            )));
        }
        let harness_memory = harness_memory as f64;
        let mut harness: NodeMap<f64> = NodeMap(order.iter().copied().map(|n| (n, 0.0)).collect());
        let with_room: Vec<i32> = order.iter().copied().filter(|n| room.get(*n).copied().unwrap_or(0.0) > 0.0).collect();
        if harness_memory > 0.0 && !with_room.is_empty() {
            let sink = self.roomiest()?.0;
            let mut remaining = harness_memory;
            for &node in &with_room {
                if node != sink {
                    let share = harness_memory * room.at(node)? / total_room;
                    harness.set(node, share);
                    remaining -= share;
                }
            }
            harness.set(sink, remaining);
        }
        for &node in &order {
            if let Some(value) = charged.get_mut(node) { *value += harness.at(node)?; }
        }
        let cpu = NodeMap(
            self.pools.0.iter().map(|(n, p)| (*n, p.assigned as f64 / 100.0)).collect(),
        );
        Ok(Packing { vms: self.placed, memory: charged, cpu, harness })
    }
}

/// A structured admission verdict.
#[derive(Debug, Clone, PartialEq)]
pub struct Decision {
    pub fits: bool,
    pub reason: Option<String>,
    pub headroom: Value,
    pub nodes: Vec<i32>,
}

/// Whether this fleet packs onto the current per-node headroom.
pub fn decide(vms: &[Value], harness_memory: f64, nodes: &[Value]) -> Result<Decision> {
    if nodes.is_empty() {
        return Ok(Decision {
            fits: false,
            reason: Some("no NUMA nodes are configured".into()),
            headroom: serde_json::json!({}),
            nodes: vec![],
        });
    }
    let mut current: NodeMap<(f64, f64, i64)> = NodeMap::new();
    for node in nodes {
        let count = edge::whole(edge::field(node, "vms")?)
            .map_err(|_| Error::invalid("vms must be an integer"))?;
        let id = node_id(node)?;
        let cpu = amount(edge::field(node, "cpu")?)?;
        let memory_mib = amount(edge::field(node, "memoryMiB")?)?;
        current.set(id, (cpu, memory_mib, count));
    }
    let harness_mib = if harness_memory.is_finite() && harness_memory.fract() == 0.0 && harness_memory >= i64::MIN as f64 && harness_memory < i64::MAX as f64 {
        let whole = harness_memory as i64;
        if whole as f64 == harness_memory { whole } else { return Err(Error::invalid("harness reservation is out of range")); }
    } else {
        return Err(Error::invalid("harness reservation must be a whole number of MiB"));
    };
    let packing = match (|| {
        let capacity = nodes.iter().map(|node| {
            let id = node_id(node)?;
            let cpu = amount(edge::field(node, "cpu")?)?;
            Ok(NodeCapacity {
                id, cpu, total_cpu: edge::opt(node, "cpuTotal")?.map(amount).transpose()?.unwrap_or(cpu),
                memory_mib: amount(edge::field(node, "memoryMiB")?)?,
                slots: edge::opt(node, "vms")?.map(amount).transpose()?,
            })
        });
        let mut packer = Packer::new(capacity)?;
        for vm in vms {
            let quota = cpu_weight(edge::field(vm, "cpu")?)? as f64 / CPU_UNITS as f64;
            let vcpu = edge::opt(vm, "vcpu")?.map(amount).transpose()?.unwrap_or(quota.ceil().max(1.0));
            let id = crate::model::vm_id(vm)?;
            packer.place(&id, quota, vcpu, || Ok(None),
                || Ok((amount(edge::field(vm, "memoryMiB")?)?, None)))?;
        }
        packer.finish(harness_mib)
    })() {
        Ok(packing) => packing,
        Err(error) if error.is(crate::Kind::Control) => {
            return Ok(Decision {
                fits: false,
                reason: Some(error.message),
                headroom: report(&current),
                nodes: vec![],
            });
        }
        Err(error) => return Err(error),
    };
    let mut after = NodeMap::new();
    for (nid, (cpu, mem, count)) in &current.0 {
        let hosted = packing
            .vms
            .values()
            .filter(|placed| placed.cpu_node == *nid)
            .count() as i64;
        after.set(*nid, (cpu - packing.cpu.at(*nid)?, mem - packing.memory.at(*nid)?, count - hosted));
    }
    let mut used = Vec::new();
    for placed in packing.vms.values() {
        used.push(placed.cpu_node);
        used.extend(&placed.memory_nodes);
    }
    used.sort_unstable();
    used.dedup();
    Ok(Decision { fits: true, reason: None, headroom: report(&after), nodes: used })
}

fn report(free: &NodeMap<(f64, f64, i64)>) -> Value {
    Value::Object(
        free.0
            .iter()
            .map(|(nid, (cpu, mem, vms))| {
                (
                    nid.to_string(),
                    serde_json::json!({
                        "cpu": edge::number(round_digits(*cpu, 3)),
                        "memoryMiB": edge::number(round_digits(*mem, 1)),
                        "vms": vms,
                    }),
                )
            })
            .collect(),
    )
}

fn round_digits(value: f64, digits: usize) -> f64 {
    if !value.is_finite() {
        return value;
    }
    format!("{value:.digits$}").parse().unwrap_or(value)
}

/// Neumaier summation. A plain left-to-right sum drifts in the last digit, and
/// the packer's 1e-8 room checks notice.
pub(crate) fn compensated_sum(values: impl IntoIterator<Item = f64>) -> f64 {
    let (total, compensation) = values.into_iter().fold((0.0, 0.0), |state, value| {
        let (total, compensation) = state;
        let next = total + value;
        let compensation = if total.abs() >= value.abs() {
            compensation + ((total - next) + value)
        } else {
            compensation + ((value - next) + total)
        };
        (next, compensation)
    });
    if compensation != 0.0 && compensation.is_finite() {
        total + compensation
    } else {
        total
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integer_harness_reservation_above_exact_float_headroom_is_refused() {
        let big = 1i64 << 53;
        let capacity = NodeCapacity { id: 0, cpu: 1.0, total_cpu: 1.0, memory_mib: big as f64, slots: None };
        let error = Packer::new([Ok(capacity)]).unwrap().finish(big + 1).unwrap_err();
        assert!(error.is(crate::Kind::Capacity) && error.message.contains("harness reservation"));
    }
}
