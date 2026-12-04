//! Standard agent units: the size of a fleet, its credit rate per hour.
//!
//! This is the one pricing rule. External API clients compute the same
//! function, and both are tested against spec/tests/standard_units_vectors.json.
use indexmap::IndexMap;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Bound::{Excluded, Unbounded};

pub const STANDARD_VCPU: i64 = 1;
pub const STANDARD_MEMORY_MIB: i64 = 2048;

/// A count: an integer of at least 1.
pub fn count(value: &Value) -> Option<u64> {
    value.as_u64().filter(|n| *n >= 1)
}

/// A VM's vCPUs when it does not say: its CPU limit (else quota, else 1) rounded up.
pub fn default_vcpu(vm: &Value) -> Option<i64> {
    let basis = vm.get("cpuLimit").or_else(|| vm.get("cpuQuota"));
    match basis {
        None => Some(1),
        Some(b) => b.as_f64().map(|f| (f.ceil() as i64).max(1)),
    }
}

/// Credit size multiplier of one VM: `max(1, cpuQuota/1, memoryMiB/2048)`.
/// `cpuQuota` defaults to `vcpu`, then `default_vcpu`. Only the `memoryMiB` guarantee is priced;
/// `memoryLimitMiB` burst RAM is free.
pub fn vm_multiplier(vm: &Value) -> f64 {
    if !vm.is_object() {
        return 1.0;
    }
    let cpu = ["cpuQuota", "vcpu", "cpu"].iter().find_map(|k| vm.get(k).filter(|v| !v.is_null()));
    let cpu = match cpu {
        Some(cpu) => cpu.as_f64().unwrap_or(1.0),
        None => default_vcpu(vm).filter(|n| *n != 0).unwrap_or(STANDARD_VCPU) as f64,
    };
    let memory = match vm.get("memoryMiB") {
        None => STANDARD_MEMORY_MIB as f64,
        Some(m) => m.as_f64().unwrap_or(0.0),
    };
    1f64.max(cpu / STANDARD_VCPU as f64).max(memory / STANDARD_MEMORY_MIB as f64)
}

/// The home VM of each of a legacy agentGroup's `size` agents, in order (`fleet.bind`
/// checks the binding first): `oneToOne` agent i on VM i, `packed` K per VM, `roundRobin`
/// in turn; none for a binding without a vmGroup.
pub(crate) enum Binding {
    None,
    OneToOne,
    Packed(usize),
    RoundRobin,
}

impl Binding {
    pub(crate) fn parse(mode: Option<&str>, per: Option<u64>) -> Option<Self> {
        match mode? {
            "oneToOne" => Some(Self::OneToOne),
            "packed" => Some(Self::Packed(per.unwrap_or(1) as usize)),
            "roundRobin" => Some(Self::RoundRobin),
            "none" => Some(Self::None),
            _ => None,
        }
    }

    fn index(&self, agent: usize, count: u64) -> Option<u64> {
        let at = match self {
            Self::None => return None,
            Self::Packed(per) => (agent / per) as u64,
            Self::RoundRobin => (agent as u64).checked_rem(count)?,
            Self::OneToOne => agent as u64,
        };
        (at < count).then_some(at)
    }

    pub(crate) fn targets(&self, size: usize, ids: &[String]) -> Vec<Option<String>> {
        (0..size).map(|i| self.index(i, ids.len() as u64).and_then(|at| ids.get(at as usize)).cloned()).collect()
    }
}

/// Each price covers the VM indices up to its exclusive end. A later declaration of
/// the same name replaces the price of its prefix and sets the length used by bindings.
#[derive(Default)]
struct GroupPrice {
    count: u64,
    ends: BTreeMap<u64, f64>,
    assigned: BTreeSet<u64>,
}

fn group_index(id: &str) -> Option<(&str, u64)> {
    let (name, digits) = id.rsplit_once('-')?;
    if digits.len() < 4 || (digits.len() > 4 && digits.starts_with('0')) || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((name, digits.parse().ok()?))
}

/// Add the same positive price once per VM, preserving each rounding step. Within a
/// binary exponent the spacing is constant. After the first addition, even a halfway
/// price rounds by the same number of representable steps until the exponent changes.
fn charge_unused(mut total: f64, price: f64, mut count: u64) -> f64 {
    while count != 0 {
        let next = total + price;
        count -= 1;
        if next == total || count == 0 {
            return next;
        }
        let bits = next.to_bits();
        let exponent = bits >> 52;
        let following = (next + price).to_bits();
        if total.to_bits() >> 52 == exponent && following >> 52 == exponent {
            let step = following - bits;
            if step == 0 { return next; }
            let last = ((exponent + 1) << 52) - 1;
            let steps = count.min((last - bits) / step);
            total = f64::from_bits(bits + steps * step);
            count -= steps;
        } else {
            total = next;
        }
    }
    total
}

/// Standard agent units of a spec body, which need not be valid yet.
///
/// Groups expand like `fleet.normalize` (`<name>-0000`, ...) and group bindings like
/// `fleet.bind`. Each agent pays max(1, its VM's multiplier / the agents sharing that VM),
/// an agent without a VM pays 1 (whatever its app), and a VM with no agents pays its
/// multiplier. `prompt` and `app` are not priced. One standard VM shared by 8 agents is 8
/// units; a 16x VM shared by 8 agents is 16.
pub fn standard_units(body: &Value) -> f64 {
    let list = |key: &str| body.get(key).and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
    let text = |v: &Value| v.as_str().map_or_else(|| v.to_string(), str::to_string);
    let mut vms = IndexMap::new();
    let mut groups: HashMap<String, GroupPrice> = HashMap::new();
    let mut ranges = Vec::new();
    for vm in list("vms") {
        if let Some(id) = vm.get("id").filter(|id| truthy(id)) {
            vms.insert(text(id), vm_multiplier(vm));
        }
    }
    for group in list("vmGroups").iter().filter(|g| g.is_object()) {
        let multiplier = group.get("template").map_or(1.0, vm_multiplier);
        let name = text(&group["name"]);
        let size = group.get("count").and_then(count).unwrap_or(0);
        let group = groups.entry(name.clone()).or_default();
        group.count = size;
        let previous = group.ends.last_key_value().map_or(0, |(&end, _)| end);
        if size > previous {
            ranges.push((name, previous, size));
        }
        group.ends.retain(|end, _| *end > size);
        group.ends.insert(size, multiplier);
    }
    let mut bound: Vec<_> = list("agents").iter().map(|a| a.get("vm").filter(|v| truthy(v)).map(text)).collect();
    for group in list("agentGroups").iter().filter(|g| g.is_object()) {
        let size = group.get("count").and_then(count).unwrap_or(0) as usize;
        let binding = &group["binding"];
        let mode = Binding::parse(binding["mode"].as_str(), count(&binding["perVm"]));
        let home = binding["vmGroup"].as_str().and_then(|name| Some((name, groups.get(name)?.count)));
        bound.extend((0..size).map(|i| {
            let (name, count) = home?;
            let index = mode.as_ref()?.index(i, count)?;
            Some(format!("{name}-{index:04}"))
        }));
    }
    // Explicit VMs keep their position. An agent's generated VM is charged with its agents.
    for id in vms.keys().chain(bound.iter().flatten()) {
        if let Some((group, index)) = group_index(id).and_then(|(name, index)| Some((groups.get_mut(name)?, index))) {
            group.assigned.insert(index);
        }
    }
    let price = |id: &str| {
        group_index(id).and_then(|(name, index)| {
            groups.get(name)?.ends.range((Excluded(index), Unbounded)).next().map(|(_, price)| *price)
        }).or_else(|| vms.get(id).copied()).unwrap_or(1.0)
    };
    let mut sharers = HashMap::new();
    for id in bound.iter().flatten() {
        *sharers.entry(id).or_insert(0usize) += 1;
    }
    let mut units = 0.0;
    for id in &bound {
        units += id.as_ref().map_or(1.0, |id| {
            1f64.max(price(id) / sharers[id] as f64)
        });
    }
    for id in vms.keys() {
        if !sharers.contains_key(id) {
            units += price(id);
        }
    }
    for (name, mut start, end) in ranges {
        let Some(group) = groups.get(&name) else { continue };
        for (&limit, &price) in group.ends.range((Excluded(start), Unbounded)) {
            let stop = end.min(limit);
            let unused = stop - start - group.assigned.range(start..stop).count() as u64;
            units = charge_unused(units, price, unused);
            if stop == end { break; }
            start = stop;
        }
    }
    units
}

/// Whether a JSON value is "set": not null, false, zero or empty.
pub(crate) fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn repeated_vm_prices_match_successive_float_additions() {
        for start in [0.0, 0.25, 33.0, 1e16, f64::MAX] {
            for price in [1.0, 1.25, 1.3, 3.0, 31.5, 1024.5, f64::MAX] {
                for count in [0, 1, 17, 10_003] {
                    let expected = (0..count).fold(start, |total, _| total + price);
                    assert_eq!(super::charge_unused(start, price, count), expected);
                }
            }
        }
        assert_eq!(super::charge_unused(0.0, 1.0, u64::MAX), (1u64 << 53) as f64);
    }

    #[test]
    fn the_shared_vectors() {
        let vectors: serde_json::Value = serde_json::from_str(include_str!("../../../spec/tests/standard_units_vectors.json")).unwrap();
        for v in vectors["vectors"].as_array().unwrap() {
            assert_eq!(super::standard_units(&v["spec"]), v["units"].as_f64().unwrap(), "{}", v["name"]);
        }
    }
}
