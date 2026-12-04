//! Conservative charges for running fleets and work accepted by the controller.
//! Callers serialize admission with the node writer lock.
use kernel::{Error, Result};
use nodecore::phases::Phase;
use nodecore::storage::Store;
use resources::{memory, model, placement, policy};

use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value as Json;
use std::collections::BTreeSet;
use std::path::Path;

const RESOURCE_NAMES: [&str; 3] = ["cpu", "memoryMiB", "vms"];

fn whole<S: Serializer>(amount: &f64, serializer: S) -> std::result::Result<S::Ok, S::Error> {
    if amount.fract() == 0.0 && amount.abs() < 9.0e15 {
        serializer.serialize_i64(*amount as i64)
    } else {
        serializer.serialize_f64(*amount)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Resources {
    #[serde(serialize_with = "whole")]
    pub cpu: f64,
    #[serde(rename = "memoryMiB", serialize_with = "whole")]
    pub memory_mib: f64,
    #[serde(serialize_with = "whole")]
    pub vms: f64,
}

impl Resources {
    fn amounts(self) -> [f64; 3] {
        [self.cpu, self.memory_mib, self.vms]
    }

    fn zip(self, other: Self, f: impl Fn(f64, f64) -> f64) -> Self {
        Self {
            cpu: f(self.cpu, other.cpu),
            memory_mib: f(self.memory_mib, other.memory_mib),
            vms: f(self.vms, other.vms),
        }
    }

    fn exceeds(self, other: Self) -> bool {
        self.amounts().into_iter().zip(other.amounts()).any(|(a, b)| a > b)
    }

    pub fn over(self, limit: Self) -> Self {
        self.zip(limit, |amount, limit| (amount - limit).max(0.0))
    }

}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NumaNode {
    #[serde(serialize_with = "whole")]
    pub cpu: f64,
    #[serde(deserialize_with = "kernel::lenient::int")]
    pub id: i64,
    #[serde(rename = "memoryMiB", serialize_with = "whole")]
    pub memory_mib: f64,
    #[serde(serialize_with = "whole")]
    pub vms: f64,
}

impl NumaNode {
    fn with_resources(id: i64, resources: Resources) -> Self {
        Self { id, cpu: resources.cpu, memory_mib: resources.memory_mib, vms: resources.vms }
    }

    pub fn totals(self) -> Resources {
        Resources { cpu: self.cpu, memory_mib: self.memory_mib, vms: self.vms }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Capacity {
    #[serde(serialize_with = "whole")]
    pub cpu: f64,
    #[serde(rename = "memoryMiB", serialize_with = "whole")]
    pub memory_mib: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nodes: Option<Vec<NumaNode>>,
    #[serde(serialize_with = "whole")]
    pub vms: f64,
}

impl Capacity {
    pub fn totals(&self) -> Resources {
        Resources { cpu: self.cpu, memory_mib: self.memory_mib, vms: self.vms }
    }

    fn nodes(&self) -> Vec<NumaNode> {
        self.nodes.clone().unwrap_or_else(|| vec![NumaNode::with_resources(0, self.totals())])
    }
}

impl Default for Capacity {
    fn default() -> Self {
        Self { cpu: 64.0, memory_mib: 131072.0, vms: 1024.0, nodes: None }
    }
}

pub fn validate(value: &Json) -> Result<Capacity> {
    let budget = Capacity::deserialize(value).map_err(|e| Error::control(format!("capacity: {e}")))?;
    validate_amounts("capacity", budget.totals(), [1.0, 128.0, 1.0])?;
    if value.get("nodes").is_some() {
        let nodes = budget.nodes.as_deref().filter(|nodes| !nodes.is_empty())
            .ok_or_else(|| Error::control("capacity.nodes must be a nonempty list"))?;
        let mut ids = BTreeSet::new();
        let mut total = Resources::default();
        for node in nodes {
            if node.id < 0 || !ids.insert(node.id) {
                return Err(Error::control("capacity node IDs must be distinct nonnegative integers"));
            }
            validate_amounts("capacity node", node.totals(), [0.0; 3])?;
            total = total.zip(node.totals(), |a, b| a + b);
        }
        if total != budget.totals() {
            return Err(Error::control("capacity node totals must equal the host totals"));
        }
    }
    Ok(budget)
}

fn validate_amounts(label: &str, resources: Resources, minimums: [f64; 3]) -> Result<()> {
    for ((key, amount), minimum) in RESOURCE_NAMES.into_iter().zip(resources.amounts()).zip(minimums) {
        if amount.fract() != 0.0 || amount < minimum {
            return Err(Error::control(format!("{label}.{key} must be an integer of at least {minimum}")));
        }
    }
    Ok(())
}

pub struct Fleet<'a> {
    pub name: &'a str,
    pub phase: Phase,
    pub workspace: &'a Path,
    pub observed_generation: i64,
    pub spec: &'a Json,
}

#[derive(Deserialize)]
struct FleetDocument {
    spec: Json,
}

#[derive(Deserialize)]
pub struct OperationContext {
    spec: FleetDocument,
}

fn on(plan: &placement::Plan, id: i64) -> Resources {
    Resources {
        cpu: plan.cpu_by_node.get(&id).copied().unwrap_or_default(),
        memory_mib: plan.memory_by_node.get(&id).copied().unwrap_or_default(),
        vms: plan.vms.iter().filter(|vm| vm.cpu_node == Some(id)).count() as f64,
    }
}

pub struct Reservations<'a> {
    pub store: &'a Store,
    pub config: &'a Json,
}



fn resource_error(error: resources::Error) -> Error {
    use resources::error::Kind;
    if error.is(Kind::Capacity) {
        Error::capacity(error.message)
    } else {
        Error::control(error.message)
    }
}

pub fn burst_admission(pool_mib: f64) -> Result<(f64, f64, f64)> {
    let headroom = memory::burst_headroom_mib(pool_mib as i64).map_err(resource_error)? as f64;
    let share = multiplet_config::get().resources.default_burst_fraction;
    Ok((share, headroom, memory::MAX_BURST_POOLS as f64 * pool_mib))
}

impl Reservations<'_> {
    fn demand(&self, spec: &Json) -> Result<Resources> {
        let amounts = placement::demand(spec, self.config).map_err(resource_error)?;
        Ok(Resources::deserialize(Json::Object(amounts))?)
    }

    fn revision_demand(&self, fleet: &Fleet<'_>) -> Result<Option<Resources>> {
        let generation = fleet.observed_generation;
        if generation <= 0 {
            return Ok(None);
        }
        let spec: Option<String> = self.store.connect(|db| Ok(::store::revisions::document(db, &fleet.name, generation)?))?;
        spec.map(|spec| {
            let document: FleetDocument = serde_json::from_str(&spec)?;
            self.demand(&document.spec)
        }).transpose()
    }

    pub fn configured(&self) -> Result<Capacity> {
        if let Some(capacity) = self.config.get("capacity") {
            return validate(capacity);
        }
        let setting: Option<String> = self.store.connect(|db| Ok(::store::settings::text(db, "capacity")?))?;
        Ok(setting.as_deref()
            .map(serde_json::from_str::<Option<Capacity>>)
            .transpose()?.flatten().unwrap_or_default())
    }

    pub fn capacity(&self) -> Result<Capacity> {
        let budget = serde_json::to_value(self.configured()?)?;
        let available = placement::admission_capacity(&budget, self.config).map_err(resource_error)?;
        Ok(Capacity::deserialize(available)?)
    }

    /// Where the node placed the fleet; None once it released its reservation.
    fn placed(&self, fleet: &Fleet<'_>) -> Result<Option<placement::Plan>> {
        Ok(kernel::fleet_record::read::<placement::Placement>(&self.store.root.join(fleet.workspace))?.plan)
    }

    fn allocation(&self, fleet: &Fleet<'_>) -> Result<Resources> {
        if fleet.phase == Phase::Stopping && self.placed(fleet)?.is_none() {
            return Ok(Resources::default());
        }
        let observed = if matches!(fleet.phase, Phase::Running | Phase::Stopping) {
            self.revision_demand(fleet)?
        } else {
            None
        };
        let mut held = match observed {
            Some(demand) => demand,
            None => self.demand(fleet.spec)?,
        };
        let contexts: Vec<String> = self.store.connect(|db| {
            let open = ::store::operations::Filter { fleet: Some(&fleet.name), kinds: &["start", "reconcile"], not_statuses: &["done", "superseded"], ..Default::default() };
            // A start with no frozen inputs is not skipped: what it holds would go uncounted.
            let contexts: Vec<String> = ::store::operations::find(db, &open, ::store::operations::Order::Queued, None)?
                .into_iter()
                .map(|op| op.context.ok_or_else(|| Error::control(format!("operation {} of {} has no frozen inputs", op.id, fleet.name))))
                .collect::<Result<_>>()?;
            contexts.iter().map(|c| Ok(super::operations::resolved(db, Some(&fleet.name), c)?)).collect()
        })?;
        for context in contexts {
            let context: OperationContext = serde_json::from_str(&context)?;
            held = held.zip(self.demand(&context.spec.spec)?, f64::max);
        }
        Ok(held)
    }

    pub fn occupied(&self, fleets: &[Fleet<'_>]) -> Result<Resources> {
        fleets.iter().try_fold(Resources::default(), |total, fleet| {
            Ok(total.zip(self.allocation(fleet)?, |a, b| a + b))
        })
    }

    /// Preserve the published per-NUMA charges and spread any unlocated part of
    /// the reservation evenly (including when no placement was published yet).
    pub fn headroom(&self, fleets: &[Fleet<'_>], capacity: &Capacity) -> Result<Vec<NumaNode>> {
        let mut nodes = capacity.nodes();
        let count = nodes.len() as f64;
        for fleet in fleets {
            let demand = self.allocation(fleet)?;
            let layout = if nodes.len() > 1 { self.placed(fleet)? } else { None };
            let located = |node: i64| layout.as_ref().map_or(Resources::default(), |plan| on(plan, node));
            let total = nodes.iter().fold(Resources::default(), |total, node| total.zip(located(node.id), |a, b| a + b));
            let spread = demand.over(total).zip(Resources::default(), |amount, _| amount / count);
            for node in &mut nodes {
                let charge = located(node.id).zip(spread, |a, b| a + b);
                *node = NumaNode::with_resources(node.id, node.totals().zip(charge, |a, b| a - b));
            }
        }
        Ok(nodes)
    }

    pub fn never_fits(&self, fleet: &Fleet<'_>, capacity: &Capacity) -> Result<Option<String>> {
        let demand = self.demand(fleet.spec)?;
        let over: Vec<_> = RESOURCE_NAMES.into_iter().zip(demand.amounts()).zip(capacity.totals().amounts())
            .filter(|((_, want), have)| want > have)
            .map(|((key, want), have)| format!("{key} {want} > {have}"))
            .collect();
        if !over.is_empty() {
            return Ok(Some(format!("never fits node capacity: needs {}", over.join(", "))));
        }
        let (vms, harness, burst) = self.vm_reservations(fleet)?;
        let profile = model::Profile::from_config(self.config).map_err(resource_error)?;
        if profile.enabled && vms.iter().any(|vm| vm.vcpu > profile.domain_size as f64) {
            return Ok(Some(format!("never fits node capacity: a VM's vcpu exceeds the CPU domain size {}", profile.domain_size)));
        }
        let nodes = capacity.nodes();
        if let Err(reason) = pack(&vms, harness, &nodes, &nodes)? {
            return Ok(Some(format!("never fits node capacity: {reason}")));
        }
        if burst == 0.0 {
            return Ok(None);
        }
        let (share, headroom, max_burst) = burst_admission(capacity.memory_mib)?;
        let room = capacity.memory_mib - headroom;
        let need = demand.memory_mib + share * burst;
        if burst > max_burst {
            return Ok(Some(format!(
                "never fits node capacity: its VMs' burst above their guarantees is {burst} MiB > {max_burst}, the most burst this node admits; lower memoryLimitMiB or the number of VMs"
            )));
        }
        Ok((need > room).then(|| format!(
            "never fits node capacity: needs memoryMiB {need} (guarantees plus {:.0}% of its VMs' burst above them) > {room}; lower memoryLimitMiB or the number of VMs",
            share * 100.0
        )))
    }

    fn vm_reservations<'a>(&self, fleet: &Fleet<'a>) -> Result<(Vec<VmCharge<'a>>, f64, f64)> {
        let spec = fleet.spec;
        let vms = spec["vms"].as_array().ok_or_else(|| Error::invalid("spec.vms must be a list"))?;
        let mut charges = Vec::with_capacity(vms.len());
        let mut burst = 0.0;
        for vm in vms {
            let id = vm["id"].as_str().ok_or_else(|| Error::invalid("VM id is missing"))?;
            let memory = vm["memoryMiB"].as_f64().ok_or_else(|| Error::invalid("VM memoryMiB is missing"))?;
            let cpu = model::vm_cpu(vm).map_err(resource_error)?;
            let vcpu = placement::vcpu_of(vm).map_err(resource_error)?.as_f64()
                .ok_or_else(|| Error::invalid("VM vcpu must be a number"))?;
            let memory_mib = memory + multiplet_config::get().resources.vm_overhead_mib as f64;
            charges.push(VmCharge { id, memory_mib, cpu, vcpu });
            burst += placement::burst_of(vm).map_err(resource_error)? as f64;
        }
        let agents = placement::length(&spec["agents"]).map_err(resource_error)?;
        let harness = placement::harness_memory_mib(agents, self.config).map_err(resource_error)? as f64;
        Ok((charges, harness, burst))
    }

    /// A lower budget preserves existing commitments and allows non-growing resizes.
    pub fn check(&self, fleet: &Fleet<'_>, allocated: &[Fleet<'_>]) -> Result<std::result::Result<(), String>> {
        let capacity = self.capacity()?;
        let used = self.occupied(allocated)?;
        let need = self.demand(fleet.spec)?;
        let starting = !matches!(fleet.phase, Phase::Running | Phase::Starting);
        let delta = match fleet.phase {
            Phase::Running => need.zip(self.revision_demand(fleet)?.unwrap_or(need), |a, b| a - b),
            Phase::Starting => Resources::default(),
            _ => need,
        };
        if (starting || delta.exceeds(Resources::default())) && used.zip(delta, |a, b| a + b).exceeds(capacity.totals()) {
            return Ok(Err("waiting for full requested allocation".into()));
        }
        if let Some(nodes) = capacity.nodes.as_deref().filter(|_| starting) {
            let (vms, harness, _) = self.vm_reservations(fleet)?;
            return pack(&vms, harness, &self.headroom(allocated, &capacity)?, nodes);
        }
        Ok(Ok(()))
    }
}

#[derive(Serialize)]
struct VmCharge<'a> {
    id: &'a str,
    #[serde(rename = "memoryMiB")]
    memory_mib: f64,
    cpu: f64,
    vcpu: f64,
}

fn pack(vms: &[VmCharge<'_>], harness: f64, free: &[NumaNode], total: &[NumaNode]) -> Result<std::result::Result<(), String>> {
    let vms = vms.iter().map(serde_json::to_value).collect::<serde_json::Result<Vec<_>>>()?;
    let nodes = free.iter().zip(total).map(|(free, total)| serde_json::json!({
        "id": free.id, "memoryMiB": free.memory_mib, "cpu": free.cpu,
        "cpuTotal": total.cpu, "vms": free.vms,
    })).collect::<Vec<_>>();
    let decision = policy::decide(&vms, harness.into(), &nodes).map_err(resource_error)?;
    Ok(if decision.fits { Ok(()) } else { Err(decision.reason.unwrap_or_else(|| "waiting for placement".into())) })
}
