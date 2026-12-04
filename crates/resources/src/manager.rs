//! Host resource transitions shared by lifecycle jobs and the reclaimer.
use multiplet_kernel::{fs as kfs, clock::wall_time, process::Identity};
use crate::edge; use crate::enforce::{self, vm_records}; use crate::error::{Error, Kind, Result}; use crate::host::Host; use crate::ledger::{Ledger, GRANT_DEMAND}; use crate::memory::{self, stranded_mib};
use crate::model::{cpu_total, cpu_units, vm_cpu, vm_limit, Profile, CPU_UNITS, MIB}; use crate::observe; use crate::placement::awaiting_reclaim; use crate::system; use kfs::locked; use serde_json::{json, Map, Value}; use std::cmp::Ordering; use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf}; use std::sync::Mutex;
/// `Deferred`: the VM's lifecycle lock is held (a stop, start or restore runs), so the resource action waits for the next pass. Not an error of the VM.
pub fn deferred(message: impl Into<String>) -> Error { Error::new(Kind::Deferred, message) }
/// `BurstHeld`: a burst cannot grow now (the pool is lent out, a minimum waits, or the VM's balloon does not answer). The reclaimer holds burst growth and retries later.
pub fn burst_held(message: impl Into<String>) -> Error { Error::new(Kind::BurstHeld, message) }
fn get<'a>(value: &'a Value, key: &str) -> Option<&'a Value> { value.as_object().and_then(|map| map.get(key)) }
fn present(value: &Value) -> bool {
    match value { Value::Null => false, Value::Bool(flag) => *flag, Value::Number(number) => number.as_f64().is_some_and(|amount| amount != 0.0), Value::String(text) => !text.is_empty(), Value::Array(items) => !items.is_empty(), Value::Object(map) => !map.is_empty(), }
}
fn contract_is_one(record: &Value) -> bool { get(record, "resourceContract").and_then(|version| edge::whole(version).ok()) == Some(1) }
fn show(value: &Value) -> String { value.as_str().map(str::to_owned).unwrap_or_else(|| value.to_string()) }
fn fit(value: i128) -> Result<i64> { i64::try_from(value).map_err(|_| Error::invalid("memory value is out of range")) }
fn mib(value: &Value, key: &str) -> Result<i64> { edge::whole(edge::field(value, key)?) }
/// Missing key: `default`. An explicit null is not a number.
fn mib_or(value: &Value, key: &str, default: i64) -> Result<i64> { match edge::object(value)?.get(key) { Some(found) => edge::whole(found), None => Ok(default), } }
fn grant_mib(vm: &Value) -> Result<i64> { match edge::object(vm)?.get("memoryGrantMiB") { Some(found) => edge::whole(found), None => mib(vm, "memoryMiB"), } }
fn num_f64(value: &Value) -> Result<f64> { match value { Value::Bool(flag) => Ok(if *flag { 1.0 } else { 0.0 }), other => edge::finite(other), } }
/// Integer `left` against a float, with the fraction kept (a whole value equals its float).
fn cmp_i64_f64(left: i64, right: f64) -> Option<Ordering> {
    if right.is_nan() { return None; }
    if right.is_infinite() { return Some(if right.is_sign_positive() { Ordering::Less } else { Ordering::Greater }); }
    let trunc = right.trunc(); if trunc >= i64::MAX as f64 { return Some(Ordering::Less); }
    if trunc < i64::MIN as f64 { return Some(Ordering::Greater); }
    let fraction = right - trunc; Some(left.cmp(&(trunc as i64)).then_with(|| 0.0f64.partial_cmp(&fraction).unwrap()))
}
fn exceeds(whole: i64, limit: f64) -> bool { cmp_i64_f64(whole, limit) == Some(Ordering::Greater) }
fn bytes_of_mib(mib: f64) -> Result<i64> {
    if !mib.is_finite() { return Err(Error::invalid("memory value is out of range")); }
    let bytes = mib * MIB as f64; if !bytes.is_finite() || bytes >= i64::MAX as f64 || bytes < i64::MIN as f64 { return Err(Error::invalid("memory value is out of range")); }
    Ok(bytes.trunc() as i64)
}
fn ceil_mib(value: f64) -> Result<i64> { if !value.is_finite() { return Err(Error::invalid("memory value is out of range")); } let raised = value.ceil(); if raised >= i64::MAX as f64 || raised < i64::MIN as f64 { return Err(Error::invalid("memory value is out of range")); } Ok(raised as i64) }
fn pool_mib(config: &Value) -> Result<i64> { mib(edge::field(config, "capacity")?, "memoryMiB") }
fn record_key(value: &Value) -> Result<String> {
    if value.is_array() || value.is_object() { return Err(Error::invalid("unsupported map key type")); }
    if let Some(text) = value.as_str() { return Ok(if text.starts_with('\u{1}') { format!("\u{1}{text}") } else { text.to_owned() }); }
    if let Some(number) = value.as_number() { if !number.as_str().contains(['.', 'e', 'E']) { return Ok(format!("\u{1}{}", edge::whole(value)?)); } }
    Ok(value.to_string())
}
fn array<'a>(value: &'a Value, key: &str) -> &'a [Value] { get(value, key).and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]) }
/// Pool MiB an allocation holds: its guarantee and harness (`resources.memoryMiB`) plus RAM lent above each VM's guarantee.
pub fn backing_mib(record: &Value) -> Result<i64> { let mut total = mib(edge::field(record, "resources")?, "memoryMiB")? as i128; for vm in vm_records(record)? { let extra = grant_mib(vm)? as i128 - mib(vm, "memoryMiB")? as i128; if extra > 0 { total += extra; } } fit(total) }
/// What the workload pool has committed: every allocation's backing and the pool's own bookkeeping. Admission, burst growth and revocation compare this one sum with the pool.
pub fn committed_mib<'a>(records: impl IntoIterator<Item = &'a Value>, profile: &Profile) -> Result<i64> { let mut total = profile.pool_overhead_mib as i128; for record in records { total += backing_mib(record)? as i128; } fit(total) }
/// What the VMs may hold under the VM pool's cap: every grant and its VMM overhead.
pub fn lent_mib<'a>(records: impl IntoIterator<Item = &'a Value>) -> Result<i64> { let mut total = 0i128; for record in records { for vm in vm_records(record)? { total += grant_mib(vm)? as i128 + mib_or(vm, "vmmOverheadMiB", 64)? as i128; } } fit(total) }
/// A cgroup's memory.max in MiB. None when it is `max` or unreadable.
fn memory_max_mib(group: &Path) -> Result<Option<f64>> {
    let read = (|| -> Result<Option<f64>> {
        let text = kfs::read_text(&group.join("memory.max"))?; if text.trim() == "max" { return Ok(None); }
        let bytes: i64 = text.trim().parse().map_err(|_| Error::invalid(format!("invalid integer {text:?}")))?; Ok(Some(bytes as f64 / MIB as f64))
    })(); match read { Err(error) if error.is(Kind::Io) || error.kind == Kind::Invalid => Ok(None), other => other, }
}
/// Half the host reserve caps the services.
pub fn services_cap_mib() -> i64 { (multiplet_config::get().resources.host_reserve_mib / 2) as i64 }
fn harness_reserved(records: &Map<String, Value>) -> Result<i64> { let mut total = 0i128; for record in records.values() { total += mib_or(record, "harnessMemoryMiB", 0)? as i128; } fit(total) }
/// Balloon actual within this of its target counts as reached.
pub const TOLERANCE_MIB: i64 = 8;
/// The reclaimer's measured state of one VM, as far as the manager reads it.
#[derive(Debug, Clone, PartialEq)]
pub struct VmView {
    pub uid: String,
    pub vm_id: String,
    pub guarantee_mib: i64,
    pub limit_mib: i64,
    pub alive: bool,
    /// Fleet phase is running (not starting or stopping).
    pub running: bool,
    pub balloon_target_mib: Option<i64>,
    pub balloon_actual_mib: Option<i64>,
    pub guest_available_mib: Option<f64>,
    /// The balloon statistics read failed, which is not a VM without a balloon.
    pub stats_failed: bool,
    pub preempting: bool,
    pub process_identity: Option<Value>,
    pub work: PathBuf,
}
impl VmView {
    pub fn new(uid: &str, vm_id: &str, guarantee_mib: i64, limit_mib: i64, work: &Path) -> Self {
        VmView { uid: uid.into(), vm_id: vm_id.into(), guarantee_mib, limit_mib, alive: true, running: true, balloon_target_mib: None, balloon_actual_mib: None, guest_available_mib: None, stats_failed: false, preempting: false, process_identity: None, work: work.to_path_buf() }
    }
    fn live_process(&self, work: &Path) -> Result<Option<Identity>> {
        let process = crate::vms::record::read(work, &self.vm_id)?.process;
        Ok(process.filter(|p| self.process_identity.as_ref().is_some_and(|record| system::same_process(p, record)) && p.alive()))
    }
    pub fn target(&self) -> i64 { self.balloon_target_mib.unwrap_or(0) }
    pub fn actual(&self) -> i64 { self.balloon_actual_mib.unwrap_or(0) }
}
/// Lifecycle locks this process holds: `{path: (file, holders)}`.
static GUARDS: Mutex<Option<HashMap<std::ffi::OsString, (std::fs::File, usize)>>> = Mutex::new(None);
/// `(root, uid, vm_id)` burst grants actively in flight inside this process so concurrent
/// `pool()` / `settle_grants()` calls never treat a live `"granting"` row as crash-orphaned.
static IN_FLIGHT_GRANTS: Mutex<Option<std::collections::HashSet<(PathBuf, String, String)>>> = Mutex::new(None);

struct InFlightGrant {
    key: (PathBuf, String, String),
}

impl InFlightGrant {
    fn enter(root: &Path, uid: &str, vm_id: &str) -> Self {
        let key = (kfs::normalize(root), uid.to_owned(), vm_id.to_owned());
        IN_FLIGHT_GRANTS
            .lock()
            .unwrap()
            .get_or_insert_with(std::collections::HashSet::new)
            .insert(key.clone());
        Self { key }
    }
}

impl Drop for InFlightGrant {
    fn drop(&mut self) {
        if let Some(set) = IN_FLIGHT_GRANTS.lock().unwrap().as_mut() {
            set.remove(&self.key);
        }
    }
}

fn grant_in_flight(root: &Path, uid: &str, vm_id: &str) -> bool {
    IN_FLIGHT_GRANTS
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(|set| set.contains(&(kfs::normalize(root), uid.to_owned(), vm_id.to_owned())))
}

enum GrantOp<'a> {
    Put {
        uid: &'a str,
        vm: &'a str,
        amount: i64,
        state: &'a str,
        target: Option<i64>,
        identity: Option<&'a Identity>,
    },
    Delete {
        uid: &'a str,
        vm: &'a str,
    },
}
/// One hold of a fleet's lifecycle lock.
pub struct VmGuard { path: Option<std::ffi::OsString>, }
impl VmGuard {
    fn release(&mut self) -> Result<()> {
        let Some(path) = self.path.take() else {
            return Ok(());
        }; let mut guards = GUARDS.lock().unwrap(); let map = guards.as_mut().expect("active lifecycle guard"); let held = map.get_mut(&path).expect("active lifecycle lock"); held.1 -= 1; if held.1 == 0 { let (file, _) = map.remove(&path).unwrap(); kfs::close_file(file)?; }
        Ok(())
    }
}
impl Drop for VmGuard { fn drop(&mut self) { let _ = self.release(); } }
/// A fleet's row of the ledger as the host writes it (a reservation, or a released fleet's
/// claim on its slot): the placement plan and what the host adds to it. The keys it does not
/// name stay in `rest`, so a row read and written back keeps them.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Allocation {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vms: Option<Vec<AllocatedVm>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retiring_vms: Option<Vec<AllocatedVm>>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "multiplet_kernel::lenient::opt_int")]
    pub resource_contract: Option<i64>,
    #[serde(rename = "harnessMemoryMiB", default, skip_serializing_if = "Option::is_none")]
    pub harness_memory_mib: Option<serde_json::Number>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_cpu: Option<serde_json::Number>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "multiplet_kernel::lenient::opt_int")]
    pub resource_generation: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enforcement_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<f64>,
    #[serde(flatten)]
    pub rest: Map<String, Value>,
}
/// A VM of an allocation: its id, and its record as placement and `compile` wrote it.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AllocatedVm { pub id: String, #[serde(flatten)] pub rest: Map<String, Value> }
pub struct Manager { pub config: Value, pub root: PathBuf, pub profile: Profile, pub ledger: Ledger, pub host: Host, }
/// `("vms" | "retiringVms", index)` of a VM, or none.
fn locate_vm(record: &Value, vm_id: &str) -> Result<Option<(&'static str, usize)>> {
    let active = array(record, "vms").len(); for (index, vm) in vm_records(record)?.enumerate() { if edge::field(vm, "id")?.as_str() == Some(vm_id) { return Ok(Some(if index < active { ("vms", index) } else { ("retiringVms", index - active) })); } }
    Ok(None)
}
impl Manager {
    pub fn new(config: Value, host: Host) -> Result<Manager> {
        let root = system::path_value(edge::field(&config, "hostRoot")?)?; let profile = Profile::from_config(&config)?; let ledger = Ledger::new(&root)?;
        Ok(Manager { config, root, profile, ledger, host })
    }
    pub fn fingerprint(&self) -> Result<String> { let contract = get(&self.config, "resourceContract").unwrap_or(&Value::Null); Ok(system::sha256_hex(&edge::canonical_text(contract)?)) }
    pub fn assert_profile(&self, records: &Map<String, Value>, replacement: Option<(&str, &Value)>) -> Result<()> {
        let rows = || records.iter().map(|(uid, record)| {
            let active = replacement.filter(|(name, _)| *name == uid).map_or(record, |(_, row)| row);
            (uid.as_str(), active)
        }).chain(replacement.filter(|(uid, _)| !records.contains_key(*uid)));
        let fingerprint = self.fingerprint()?; for (_, record) in rows() {
            let active = get(record, "vms").is_some_and(present) || record.get("resources").and_then(|r| r.get("memoryMiB")).is_some_and(present);
            if self.profile.enabled && !contract_is_one(record) && active { return Err(Error::capacity("allocations do not match the configured resource profile")); }
            if contract_is_one(record)
                && (!self.profile.enabled || record.get("profileFingerprint").is_some_and(|v| v.as_str() != Some(&fingerprint)))
             { return Err(Error::capacity("resource profile changed; restore it or drain existing allocations")); }
        }
        Ok(())
    }
    pub fn allocations(&self) -> Result<Map<String, Value>> { self.ledger.snapshot() }
    pub fn replace(&self, records: &Map<String, Value>) -> Result<()> { self.ledger.replace(records) }
    /// Atomically persist `allocations` together with `grants` table updates in a single
    /// `BEGIN IMMEDIATE ... COMMIT` SQLite transaction so a crash can never leave them out of sync.
    fn commit_allocations_and_grants(
        &self,
        caller: &str,
        allocations: &Map<String, Value>,
        ops: &[GrantOp<'_>],
    ) -> Result<()> {
        use multiplet_meter::effects::schema::Reserved;
        use rusqlite::params;
        let before = self.ledger.connect(caller, |db| {
            db.execute_batch("BEGIN IMMEDIATE")?;
            let before = (|| -> Result<Vec<Reserved>> {
                let mut stmt = db.prepare(crate::ledger::LEDGER_SUMMARY)?;
                let mut rows = stmt.query([])?;
                let mut out = Vec::new();
                while let Some(row) = rows.next()? {
                    let text_col = |i| -> Result<Option<String>> {
                        match row.get_ref(i)? {
                            rusqlite::types::ValueRef::Null => Ok(None),
                            rusqlite::types::ValueRef::Text(b) => Ok(Some(String::from_utf8_lossy(b).into_owned())),
                            _ => Ok(None),
                        }
                    };
                    let num_col = |i| -> Result<Option<i64>> {
                        match row.get_ref(i)? {
                            rusqlite::types::ValueRef::Integer(v) => Ok(Some(v)),
                            rusqlite::types::ValueRef::Real(v) => Ok(Some(v as i64)),
                            _ => Ok(None),
                        }
                    };
                    let f64_col = |i| -> Result<f64> {
                        match row.get_ref(i)? {
                            rusqlite::types::ValueRef::Real(v) => Ok(v),
                            rusqlite::types::ValueRef::Integer(v) => Ok(v as f64),
                            _ => Ok(0.0),
                        }
                    };
                    out.push(Reserved {
                        uid: text_col(0)?.unwrap_or_default(),
                        generation: num_col(1)?.unwrap_or_default().into(),
                        slot: num_col(2)?.map(Into::into),
                        cpu: f64_col(3)?,
                        memory_mib: num_col(4)?.unwrap_or_default().into(),
                        vms: num_col(5)?.unwrap_or_default().into(),
                        work: text_col(6)?,
                    });
                }
                Ok(out)
            })()
            .ok();
            let mut existing = HashMap::<String, String>::new();
            {
                let mut select = db.prepare("SELECT uid,data FROM allocations")?;
                let mut rows = select.query([])?;
                while let Some(row) = rows.next()? {
                    existing.insert(row.get(0)?, row.get(1)?);
                }
            }
            let mut delete_alloc = db.prepare("DELETE FROM allocations WHERE uid=?")?;
            for uid in existing.keys() {
                if !allocations.contains_key(uid) {
                    delete_alloc.execute(params![uid])?;
                }
            }
            let mut upsert_alloc = db.prepare("INSERT OR REPLACE INTO allocations VALUES(?,?)")?;
            for (uid, record) in allocations {
                let text = edge::canonical_text(record)?;
                if existing.get(uid).map(String::as_str) != Some(text.as_str()) {
                    upsert_alloc.execute(params![uid, text])?;
                }
            }
            let mut select_gen = db.prepare("SELECT generation FROM grants WHERE uid=? AND vm=?")?;
            let mut upsert_grant = db.prepare("INSERT OR REPLACE INTO grants VALUES(?,?,?,?,?,?)")?;
            let mut delete_grant = db.prepare("DELETE FROM grants WHERE uid=? AND vm=?")?;
            for op in ops {
                match op {
                    GrantOp::Put { uid, vm, amount, state, target, identity } => {
                        let mut data = Map::new();
                        if let Some(identity) = identity {
                            data.insert("identity".into(), serde_json::to_value(identity)?);
                        }
                        if let Some(target) = target {
                            data.insert("target".into(), (*target).into());
                        }
                        let known: Option<i64> = {
                            let mut rows = select_gen.query(params![uid, vm])?;
                            match rows.next()? {
                                Some(row) => Some(row.get(0)?),
                                None => None,
                            }
                        };
                        let generation = known
                            .unwrap_or(0)
                            .checked_add(1)
                            .ok_or_else(|| Error::invalid("grant generation is out of range"))?;
                        upsert_grant.execute(params![
                            uid,
                            vm,
                            amount,
                            state,
                            generation,
                            edge::canonical_text(&Value::Object(data))?
                        ])?;
                    }
                    GrantOp::Delete { uid, vm } => {
                        delete_grant.execute(params![uid, vm])?;
                    }
                }
            }
            Ok(before)
        })?;
        if let Some(before) = before {
            crate::runtime::guarded_shadow(&before, allocations)?;
        }
        Ok(())
    }
    pub fn measure(&self, records: &mut Map<String, Value>, vm_root: &Path, harness_root: &Path) -> Result<()> {
        for (uid, record) in records.iter_mut() {
            // Same owner set for reservation and residency, even with sibling trees.
            let slot = observe::try_harness(harness_root, uid)?.1;
            let resident = if contract_is_one(record) {
                let mut total = crate::policy::NodeMap::new();
                if let Some(slot) = slot { observe::add_residency(&mut total, &slot)?; }
                for vm in vm_records(record)? { observe::add_residency(&mut total, &observe::vm_handle(vm_root, uid, vm)?)?; }
                total
            } else {
                observe::composite_residency(std::iter::once(vm_root.join(uid).as_path()).chain(slot.as_deref()))?
            };
            let mut per_vm = Map::new(); for vm in vm_records(record)? {
                let limit = get(vm, "memoryLimitMiB").cloned().unwrap_or(json!(0));
                if num_f64(&limit)? > num_f64(edge::field(vm, "memoryMiB")?)? { let id = edge::field(vm, "id")?; let residency = crate::placement::resident_by_node(&observe::vm_handle(vm_root, uid, vm)?)?; per_vm.insert(record_key(id)?, Value::Object(residency.object())); }
            }
            let record = record.as_object_mut().ok_or_else(|| Error::invalid("allocation: expected an object"))?; record.insert("residentByNode".into(), Value::Object(resident.object())); record.insert("vmResidentByNode".into(), Value::Object(per_vm));
        }
        Ok(())
    }
    /// Assign representable CPU domains and baseline-backed memory grants.
    pub fn compile(&self, uid: &str, plan: &mut Value, records: &Map<String, Value>, nodes: &[Value]) -> Result<()> {
        let host = &self.host;
        let held = self.allocations()?.remove(uid).unwrap_or_else(|| json!({}));
        self.assert_profile(records, Some((uid, &held)))?;
        if !self.profile.enabled { return Err(Error::control("native execution requires resourceContract configuration")); }
        struct Domain {
            order: usize,
            cpus: Vec<i32>,
            occupied: i64,
            assigned: i64,
        }
        let mut domains = HashMap::<String, Domain>::new();
        for node in nodes {
            let cpus = crate::model::worker_intersection(edge::cpu_list(edge::field(node, "cpus")?), &self.profile.worker_cpus);
            for (index, chunk) in cpus.chunks(self.profile.domain_size as usize).enumerate() {
                let name = format!("{}-{index}", show(edge::field(node, "id")?));
                let order = domains.len();
                domains.entry(name).or_insert_with(|| Domain {
                    order, cpus: Vec::new(), occupied: 0, assigned: 0,
                }).cpus = chunk.to_vec();
            }
        }
        for record in records.values() {
            if let Some(domain_cpu) = get(record, "domainCpu") {
                let map = domain_cpu.as_object().ok_or_else(|| Error::invalid("domainCpu must be an object"))?;
                for (name, amount) in map {
                    if let Some(domain) = domains.get_mut(name).filter(|_| present(amount)) {
                        domain.occupied = domain.occupied.checked_add(cpu_units(edge::decimal(amount)?)?)
                            .ok_or_else(|| Error::invalid("CPU reservation is out of range"))?;
                    }
                }
            } else {
                for vm in vm_records(record)? {
                    if let Some(name) = get(vm, "cpuDomain").and_then(Value::as_str) {
                        if let Some(domain) = domains.get_mut(name) {
                            domain.occupied = domain.occupied.checked_add(crate::model::vm_units(vm)?)
                                .ok_or_else(|| Error::invalid("CPU reservation is out of range"))?;
                        }
                    }
                }
            }
        }
        let mut old = HashMap::new();
        for vm in vm_records(&held)? { old.insert(record_key(edge::field(vm, "id")?)?, vm); }
        let cg = host.cg();
        let overhead = multiplet_config::get().resources.vm_overhead_mib as i64;
        let vms = edge::field(plan, "vms")?.as_array().ok_or_else(|| Error::invalid("plan vms must be a list"))?;
        let mut order = Vec::with_capacity(vms.len());
        for (index, vm) in vms.iter().enumerate() {
            let former = old.get(&record_key(edge::field(vm, "id")?)?).copied();
            order.push((index, former));
        }
        order.sort_by_key(|(_, former)| former.is_none());
        for (index, former) in order {
            let vm = &plan["vms"][index];
            if num_f64(edge::field(vm, "memoryMiB")?)? < self.profile.minimum_guest_mib as f64 { return Err(Error::control("VM minimum is below the host image/runtime memory profile")); }
            let ceiling = crate::model::cpu_ceiling(vm)?;
            let units = crate::model::vm_units(vm)?;
            vm_limit(units, ceiling)?;
            let prefix = format!("{}-", show(edge::field(vm, "cpuNode")?));
            let vcpu = num_f64(edge::field(vm, "vcpu")?)?;
            let wide = |name: &str, d: &Domain| name.starts_with(&prefix) && d.cpus.len() as f64 >= vcpu;
            if !domains.iter().any(|(name, d)| wide(name, d)) { return Err(Error::control("VM width exceeds every local CPU scheduling domain")); }
            let reserved = units as f64 / CPU_UNITS as f64;
            let mut candidates = domains.iter_mut().filter(|(name, d)| wide(name, d) && d.occupied.checked_add(units)
                .is_some_and(|n| n <= (d.cpus.len() as i64).saturating_mul(CPU_UNITS))).peekable();
            if candidates.peek().is_none() { return Err(Error::capacity("VM does not fit a representable CPU scheduling domain")); }
            let (name, domain) = match former {
                Some(vm) => candidates.find(|(name, _)| contract_is_one(vm) && get(vm, "cpuDomain").and_then(Value::as_str) == Some(name.as_str()))
                    .ok_or_else(|| Error::capacity("live resource profile changed; explicit cutover required"))?,
                None => candidates.min_by(|a, b| (a.1.occupied, a.0).cmp(&(b.1.occupied, b.0)))
                    .ok_or_else(|| Error::capacity("VM does not fit a representable CPU scheduling domain"))?,
            };
            domain.occupied += units;
            domain.assigned += units;
            let guarantee = edge::field(vm, "memoryMiB")?.clone();
            let id = show(edge::field(vm, "id")?);
            let slot = plan["vms"][index].as_object_mut().ok_or_else(|| Error::invalid("VM: expected an object"))?; slot.insert("resourceContract".into(), json!(1)); slot.insert("cpuDomain".into(), json!(name)); slot.insert("cpus".into(), json!(domain.cpus)); slot.insert("cpuReserved".into(), json!(reserved));
            slot.insert("vmmOverheadMiB".into(), json!(overhead)); slot.insert("pageCacheMiB".into(), json!(self.profile.cache_mib)); slot.insert("memoryGrantMiB".into(), guarantee.clone()); slot.insert("hostMemoryMiB".into(), json!(fit(edge::whole(&guarantee)? as i128 + overhead as i128)?));
            slot.insert("cgroup".into(), json!(multiplet_disk::exports::text::fsdecode(cg.join(format!("domain-{name}")).join(uid).join(&id).as_os_str()))); if let Some(former) = former { for key in ["memoryGrantMiB", "hostMemoryMiB", "cgroup"] { slot.insert(key.into(), edge::field(former, key)?.clone()); } }
        }
        let wants_harness = get(plan, "harnessMemoryMiB").is_some_and(present); let harness_cpu = if wants_harness { json!(self.profile.harness_cpu) } else { json!(0) }; let services = std::iter::once(&harness_cpu).chain(records.values().filter_map(|record| get(record, "harnessCpu")));
        let service_units = cpu_total(services.filter(|quota| present(quota)).map(|quota| cpu_units(edge::decimal(quota)?)))?;
        if service_units as f64 / CPU_UNITS as f64 > self.profile.harness_cpus.len() as f64 { return Err(Error::capacity("harness CPU pool lacks the requested service reservation")); }
        let mut domains: Vec<_> = domains.into_iter().collect();
        domains.sort_unstable_by_key(|(_, domain)| domain.order);
        let domain_cpu = domains.into_iter().map(|(name, d)| (name, json!(d.assigned as f64 / CPU_UNITS as f64))).collect();
        let fingerprint = self.fingerprint()?; {
            let plan = plan.as_object_mut().ok_or_else(|| Error::invalid("plan: expected an object"))?; plan.insert("resourceContract".into(), json!(1)); plan.insert("harnessCpu".into(), harness_cpu); plan.insert("profileFingerprint".into(), json!(fingerprint));
            plan.insert("domainCpu".into(), Value::Object(domain_cpu));
        }
        // What running fleets really use comes first: a fleet that does not fit beside it is queued with the numbers, and asks nothing of the VMs that are running (no reclaim demand, so no fence on their bursts).
        memory::admit(uid, plan, records, &self.config, &self.profile, &cg, &host.harness_cg())?;
        let own = backing_mib(plan)?;
        let pool = pool_mib(&self.config)?;
        let committed = committed_mib(records.values(), &self.profile)?;
        let shortfall = own as i128 + committed as i128 - pool as i128;
        let key = format!("{GRANT_DEMAND}{uid}");
        if shortfall > 0 {
            // It fits what VMs use, so the shortfall is RAM granted but not used. The reclaimer recomputes it from the ledger as grants come back.
            self.ledger.demand(&key, fit(shortfall)?, 30.0, Some(own))?;
            return Err(awaiting_reclaim(shortfall as f64, "waiting_reclaim: outstanding RAM permissions must be revoked before admission"));
        }
        // When the reclaimer is enabled and the pool has spare room beyond the burst headroom
        // margin, opportunistically grant new bursting VMs (memoryLimitMiB > memoryMiB) up to
        // their ceiling at placement so sudden memory spikes do not OOM-kill before reactive
        // memreclaim ticks; under pressure memreclaim revokes unused burst grant down to the
        // VM's guarantee (US-10).
        if multiplet_config::get().reclaim.enabled {
            let margin = memory::burst_headroom_mib(pool)?.max(0) as i128;
            let mut spare = (pool as i128 - committed as i128 - own as i128 - margin).max(0);
            if spare > 0 {
                let vms = plan["vms"].as_array_mut().ok_or_else(|| Error::invalid("plan vms must be a list"))?;
                let mut demands: Vec<(usize, i64, i64)> = Vec::new();
                let mut total_want: i128 = 0;
                for (i, vm) in vms.iter().enumerate() {
                    let id = record_key(edge::field(vm, "id")?)?;
                    if old.contains_key(&id) {
                        continue;
                    }
                    let guarantee = edge::whole(edge::field(vm, "memoryMiB")?)?;
                    let limit = vm.get("memoryLimitMiB").filter(|v| present(v)).map(edge::whole).transpose()?.unwrap_or(guarantee);
                    let want = (limit - guarantee).max(0);
                    if want > 0 {
                        total_want += want as i128;
                        demands.push((i, guarantee, want));
                    }
                }
                if total_want > 0 {
                    let mut left = demands.len();
                    for (i, guarantee, want) in demands {
                        let share = if spare >= total_want {
                            want
                        } else {
                            (spare / left as i128).min(want as i128) as i64
                        };
                        if share > 0 {
                            let grant = fit(guarantee as i128 + share as i128)?;
                            if let Some(slot) = vms[i].as_object_mut() {
                                slot.insert("memoryGrantMiB".into(), json!(grant));
                                slot.insert("hostMemoryMiB".into(), json!(fit(grant as i128 + overhead as i128)?));
                            }
                            spare -= share as i128;
                        }
                        total_want -= want as i128;
                        left -= 1;
                    }
                }
            }
        }
        self.ledger.clear_demand(&key)
    }
    pub fn demand_reclaim(&self, uid: &str, need_mib: f64) -> Result<()> {
        if !need_mib.is_finite() { return Err(Error::invalid("memory value is out of range")); }
        let amount = need_mib.trunc(); if amount >= i64::MAX as f64 || amount < i64::MIN as f64 { return Err(Error::invalid("memory value is out of range")); }
        self.ledger.demand(uid, (amount as i64).max(0), 30.0, None)
    }
    pub fn capacity_health(&self, vm_root: &Path) -> Result<Value> {
        if !self.profile.enabled { return Ok(json!({"state": "unconfigured", "reason": "resourceContract configuration is required"})); }
        let host = &self.host; let health = (|| -> Result<Value> {
            let requested: Vec<i32> = self.profile.worker_cpus.iter().chain(&self.profile.harness_cpus).chain(&self.profile.control_cpus).copied().collect(); let effective = host.effective_cpus()?;
            if !requested.iter().all(|cpu| effective.contains(cpu)) { return Ok(json!({"state": "degraded", "reason": "CPU profile is no longer available"})); }
            let mut distinct = requested; distinct.sort_unstable(); distinct.dedup();
            if let Some(bandwidth) = observe::ancestor_cpu_capacity(vm_root)? { if bandwidth + 1e-9 < distinct.len() as f64 { return Ok(json!({"state": "degraded", "reason": "ancestor CPU bandwidth is below the profile"})); } }
            let pool = pool_mib(&self.config)?; let reserve = multiplet_config::get().resources.host_reserve_mib as f64; if pool as f64 + reserve > host.host_memory_mib()? { return Ok(json!({"state": "degraded", "reason": "workload and service RAM exceed the effective host"})); }
            // The pools' parent sits under multiplet.slice: its MemoryMax must hold the workload pool and the services' cap, or the slice, not the pool, binds.
            let parent = vm_root.parent().unwrap_or(vm_root); let budget = pool as i128 + services_cap_mib() as i128;
            if budget > i64::MAX as i128 || exceeds(budget as i64, observe::effective_memory_mib(host, parent)?) { return Ok(json!({"state": "degraded", "reason": "workload and service RAM exceed the multiplet budget"})); }
            let records = self.allocations()?; self.assert_profile(&records, None)?; if observe::unowned_groups(&records, vm_root, &host.harness_cg())? { return Ok(json!({"state": "degraded", "reason": "unowned cgroup resources require explicit recovery"})); }
            Ok(json!({"state": "available"}))
        })(); match health {
            Ok(value) => Ok(value),
            Err(error) if error.is(Kind::Capacity) => Ok(json!({"state": "degraded", "reason": "resource profile changed with active allocations"})),
            Err(error) if error.is(Kind::Io) || error.kind == Kind::Invalid => Ok(json!({"state": "unknown", "reason": "capacity observation unavailable"})),
            Err(error) => Err(error),
        }
    }
    pub fn require_capacity(&self, vm_root: &Path) -> Result<()> {
        let health = self.capacity_health(vm_root)?; if health["state"] != "available" { return Err(Error::capacity(format!("degraded_capacity: {}", show(&health["reason"])))); }
        Ok(())
    }
    /// Global lock covers bounded kernel writes only, never guest waits.
    pub fn apply_roots(&self, vm_root: &Path, harness_root: &Path, nodes: &[Value]) -> Result<()> {
        let host = &self.host; locked(&self.root.join("allocation.lock"))?.run(|| -> Result<_> {
            locked(&self.root.join("resource-apply.lock"))?.run(|| -> Result<_> {
                let records = self.allocations()?; self.assert_profile(&records, None)?; self.require_capacity(vm_root)?;
                // The pool's own bookkeeping is funded once, as admission already sets aside, and so is the percpu of the harness pool's idle slots: they are kept and the pool is reused, so few are idle under load.
                let idle = ceil_mib(observe::idle_slots_mib(harness_root)?)?; let extra = fit(self.profile.pool_overhead_mib as i128 + idle as i128)?; let harness = fit(harness_reserved(&records)? as i128 + extra as i128)?; let pool = pool_mib(&self.config)?; let root_key = format!("{GRANT_DEMAND}root-budget");
                // The VM pool gets the budget less the reservations; the harness pool holds every slot's cap (enforce::harness_pool_cap_mib), so a harness is limited by its own slot.
                let harness_cap = enforce::harness_pool_cap_mib(records.values().map(|r| edge::mib_or(r, "harnessMemoryMiB", 0)), extra, pool)?;
                if let Err(error) = enforce::root_budgets_capped(vm_root, harness_root, pool, harness, harness_cap) { if error.kind == Kind::ReclaimNeeded { self.demand_reclaim(&root_key, error.mib.unwrap_or(0.0))?; } return Err(error); }
                let mut memory_nodes = Vec::new(); for node in nodes { let id = edge::whole(edge::field(node, "id")?)?; memory_nodes.push(i32::try_from(id).map_err(|_| Error::invalid("node id must be an int"))?); }
                enforce::hierarchy(host, vm_root, harness_root, &records, &self.profile, Some(&memory_nodes))?; self.ledger.clear_demand(&root_key)
            })
        })
    }
    pub fn status(&self, uid: Option<&str>) -> Result<Value> {
        let host = &self.host; let mut records = self.allocations()?; if let Some(uid) = uid { records.retain(|owner, _| owner == uid); }
        let sampled_at = wall_time(); let mut out = Map::new(); out.insert("version".into(), json!(1)); out.insert("mode".into(), json!(if self.profile.enabled { "managed" } else { "unconfigured" })); out.insert("qualified".into(), json!(false)); out.insert("cpuQuantum".into(), json!(0.01));
        out.insert("capacity".into(), self.capacity_health(&host.cg())?); let mut reservations = Map::new(); for (owner, record) in &records {
            let mut entry = Map::new(); entry.insert("resources".into(), edge::field(record, "resources")?.clone()); entry.insert("harnessMemoryMiB".into(), get(record, "harnessMemoryMiB").cloned().unwrap_or(json!(0)));
            entry.insert("retiringVms".into(), json!(crate::placement::length(get(record, "retiringVms").unwrap_or(&json!([])))?)); entry.insert("generation".into(), get(record, "resourceGeneration").cloned().unwrap_or(json!(0)));
            entry.insert("enforcement".into(), get(record, "enforcementState").cloned().unwrap_or(json!("unknown"))); entry.insert("verifiedAt".into(), get(record, "verifiedAt").cloned().unwrap_or(Value::Null)); let mut vms = Vec::new(); for vm in vm_records(record)? {
                let mut row = Map::new(); row.insert("id".into(), edge::field(vm, "id")?.clone()); row.insert("cpuMinimum".into(), json!(vm_cpu(vm)?)); row.insert("requestedCpuMinimum".into(), crate::model::requested_cpu(vm)?.cloned().unwrap_or_else(|| 1.into()));
                row.insert("cpuCeiling".into(), get(vm, "cpuLimit").or_else(|| get(vm, "vcpu")).cloned().unwrap_or(json!(1))); row.insert("memoryMinimumMiB".into(), edge::field(vm, "memoryMiB")?.clone()); row.insert("memoryGrantMiB".into(), get(vm, "memoryGrantMiB").cloned().unwrap_or(Value::Null));
                let observed = match get(vm, "cgroup").filter(|cgroup| present(cgroup)) {
                    Some(cgroup) => observe::current_mib(&system::path_value(cgroup)?)?.map(|mib| json!(mib)).unwrap_or(Value::Null),
                    None => Value::Null,
                }; row.insert("observedMemoryMiB".into(), observed); row.insert("sampledAt".into(), json!(sampled_at)); row.insert("memoryCeilingMiB".into(), get(vm, "memoryLimitMiB").unwrap_or(edge::field(vm, "memoryMiB")?).clone()); vms.push(Value::Object(row));
            }
            entry.insert("vms".into(), Value::Array(vms)); reservations.insert(owner.clone(), Value::Object(entry));
        }
        out.insert("reservations".into(), Value::Object(reservations)); let wanted = |owner: &Value| uid.map(|uid| owner.as_str() == Some(uid)).unwrap_or(true);
        out.insert("pending".into(), Value::Array(self.ledger.pending(uid)?));
        let grants = self.ledger.grants()?.into_iter().filter(|g| wanted(&g["uid"])).map(|mut grant| {
            let mut fields = Map::new();
            if let Some(row) = grant.as_object_mut() {
                for key in ["uid", "vm", "amount", "state", "generation", "target", "deadline"] {
                    if let Some(value) = row.shift_remove(key) { fields.insert(key.into(), value); }
                }
            }
            Value::Object(fields)
        }).collect();
        out.insert("grants".into(), Value::Array(grants)); out.insert("reclaimDemandMiB".into(), json!(self.ledger.demanded(None, &[])?)); Ok(Value::Object(out))
    }
    /// Verify each VM's group before the start is acknowledged. A VM its recovery gate holds out of the start keeps the boot cpu.weight its failed boot left.
    pub fn mark_applied(&self, uid: &str) -> Result<()> {
        locked(&self.root.join("allocation.lock"))?.run(|| -> Result<_> {
            let mut records = self.allocations()?; let record = records.get_mut(uid).ok_or_else(|| Error::invalid(format!("'{uid}'")))?; let applied = contract_is_one(record); if applied {
                let home = get(record, "work").filter(|work| present(work)).map(system::path_value).transpose()?
                    .and_then(|work| multiplet_meter::authority::home(&work).ok());
                let gates = home.map(|home| kfs::read::<Value>(&home.join("recovery-gates.json"))).transpose()?.flatten();
                if let Some(gates) = &gates {
                    if !gates.is_object() || ["blocked_agents", "blocked_vms"].iter().any(|key| gates.get(*key).is_some_and(|v| !v.is_array())) {
                        return Err(Error::invalid("invalid recovery gate record"));
                    }
                }
                let blocked = gates.as_ref().map(|g| array(g, "blocked_vms")).unwrap_or_default();
                let names: std::collections::HashSet<_> = blocked.iter().filter_map(Value::as_str).collect();
                for vm in array(record, "vms") {
                    let id = edge::field(vm, "id")?;
                    let held = match id {
                        Value::String(name) => names.contains(name.as_str()),
                        Value::Array(_) | Value::Object(_) => return Err(Error::invalid("cannot use this value as a set element")),
                        other => blocked.iter().any(|gate| edge::same(gate, other)),
                    };
                    if !held { enforce::verify_guest(vm)?; }
                }
            }
            let verified_at = json!(wall_time()); let record = record.as_object_mut().ok_or_else(|| Error::invalid("allocation: expected an object"))?;
            if applied { record.insert("enforcementState".into(), json!("applied")); record.insert("verifiedAt".into(), verified_at); } else { record.insert("enforcementState".into(), json!("disabled")); record.insert("verifiedAt".into(), Value::Null); }
            self.replace(&records)?; self.ledger.complete(uid, None)
        })
    }
    /// Do not abandon charged cache or a process merely because stop returned. One pass over the fleet measures the host's pool once instead of re-reading every cgroup per group. Page cache stays charged until rmdir hands it to the parent;
    /// reclaiming it first cost a child and up to 5 s per group.
    pub fn retire(&self, uid: &str, vm_ids: Option<&[String]>) -> Result<()> {
        let host = &self.host; let record = self.allocations()?.remove(uid).unwrap_or_else(|| json!({})); if !contract_is_one(&record) { return Ok(()); }
        let wanted_ids: Option<std::collections::HashSet<&str>> = vm_ids.map(|ids| ids.iter().map(String::as_str).collect());
        let mut groups: Vec<(PathBuf, &Value)> = Vec::new();
        for vm in vm_records(&record)? { if let Some(ids) = &wanted_ids { if !edge::field(vm, "id")?.as_str().is_some_and(|id| ids.contains(id)) { continue; } } groups.push((system::path_value(edge::field(vm, "cgroup")?)?, edge::field(vm, "id")?)); }
        let busy = || Error::unavailable("waiting_retirement: cgroup still contains processes"); for (group, _) in &groups { if group.exists() && !kfs::read_text(&group.join("cgroup.procs"))?.trim().is_empty() { return Err(busy()); } }
        if vm_ids.is_none() && !enforce::release_harness(&host.harness_cg(), uid)? {
            // The harness group goes; its slot stays, so no residue moves and nothing is drained.
            return Err(busy());
        }
        let (mut charged, mut empty): (Vec<(PathBuf, f64)>, Vec<PathBuf>) = (Vec::new(), Vec::new()); for (group, _) in &groups {
            if !group.exists() { continue; }
            let Some(current) = observe::current_mib(group)? else {
                return Err(Error::unavailable("waiting_retirement: cgroup accounting unavailable"));
            }; if current != 0.0 { charged.push((group.clone(), current)); } else { empty.push(group.clone()); }
        }
        let transferred = if charged.is_empty() { Vec::new() } else { self.retire_residue(uid, &charged)? }; for group in &empty { std::fs::remove_dir(group).map_err(|error| multiplet_kernel::Error::os(&error, Some(group)))?; }
        // Clean cache left in a removed group stays in a dying memcg. One detached worker reclaims it from the live ancestors.
        let transferred_set: std::collections::HashSet<&Path> = transferred.iter().map(PathBuf::as_path).collect();
        let removed: Vec<(PathBuf, f64)> = charged.iter().filter(|(group, _)| transferred_set.contains(group.as_path())).cloned().collect(); self.drain(&removed)?; let waiting: Vec<PathBuf> = charged.iter().filter(|(group, _)| !transferred_set.contains(group.as_path())).map(|(group, _)| group.clone()).collect();
        let waiting_set: std::collections::HashSet<&Path> = waiting.iter().map(PathBuf::as_path).collect();
        let retired = groups.iter().filter(|(group, id)| !waiting_set.contains(group.as_path()) && !id.is_null()).map(|(_, id)| *id);
        self.meter_retirement(uid, &record, retired)?; for (group, id) in &groups {
            // Container groups may be shared. Remove only demonstrably empty groups.
            if id.is_null() || waiting_set.contains(group.as_path()) { continue; }
            let parent = group.parent().map(Path::to_path_buf).unwrap_or_default(); let grand = parent.parent().map(Path::to_path_buf).unwrap_or_default();
            for ancestor in [parent, grand] { match std::fs::remove_dir(&ancestor).map_err(|error| Error::from(multiplet_kernel::Error::os(&error, Some(&ancestor)))) { Ok(()) => {} Err(error) if error.is(Kind::Io) => break, Err(error) => return Err(error), } }
        }
        // One reclaim worker for all groups still charged, avoiding per-group spawn overhead on control CPUs.
        let mut folders: Vec<(PathBuf, PathBuf)> = Vec::new();
        let mut seen_folders: std::collections::HashSet<&Path> = std::collections::HashSet::new();
        for group in &waiting { let folder = self.root.join("resource-reclaim").join(system::sha256_hex(&kfs::normalize(group).to_str().ok_or_else(|| Error::invalid("path is not UTF-8"))?)); if seen_folders.insert(group.as_path()) { folders.push((group.clone(), folder)); } }
        let mut idle = Vec::new(); for pair in &folders { if !system::alive(kfs::read::<serde_json::Value>(&pair.1.join("process.json"))?.as_ref()) { idle.push(pair); } }
        if !idle.is_empty() {
            let mut argv = crate::host::reclaim_worker(); argv.extend(idle.iter().map(|(group, _)| multiplet_disk::exports::text::fsdecode(group.as_os_str())));
            let pid = enforce::popen_detached(&argv)?; let identity = multiplet_kernel::process::Identity::of(pid); for (_, folder) in &idle { kfs::mkdirs(folder)?; kfs::atomic_json(&folder.join("process.json"), &identity)?; }
        }
        if !waiting.is_empty() { return Err(Error::unavailable("waiting_retirement: kernel memory reclaim remains charged")); }
        if vm_ids.is_none() { self.ledger.complete(uid, None)?; }
        Ok(())
    }
    /// One detached `reclaim_worker --drain` for removed `(group, MiB)`. Best effort: a failure to spawn leaves the memory bounded by the pool.
    fn drain(&self, removed: &[(PathBuf, f64)]) -> Result<Option<i64>> {
        let removed: Vec<&(PathBuf, f64)> = removed.iter().filter(|(_, current)| *current > 0.0).collect(); if removed.is_empty() { return Ok(None); }
        let mut argv = crate::host::reclaim_worker(); argv.push("--drain".into()); for (group, current) in removed { argv.push(multiplet_disk::exports::text::fsdecode(group.parent().unwrap_or(Path::new("")).as_os_str())); argv.push(bytes_of_mib(*current)?.to_string()); }
        match enforce::popen_detached(&argv) { Ok(pid) => Ok(Some(pid)), Err(error) if error.is(Kind::Io) => Ok(None), Err(error) => Err(error), }
    }
    fn meter_retirement<'a>(&self, uid: &str, record: &Value, vm_ids: impl Iterator<Item = &'a Value>) -> Result<()> {
        use multiplet_meter::execution_meter::{Meter, Update};
        let mut numeric = false;
        let names = vm_ids.map(|id| match id.as_str() {
            Some(name) => Ok(name.to_owned()),
            None => {
                numeric = true;
                edge::whole(id).map(|n| n.to_string())
            }
        }).collect::<Result<Vec<_>>>()?;
        let Some(first) = names.first() else { return Ok(()) };
        self.ledger.drop_grants(uid, Some(&names))?;
        let Some(work) = get(record, "work").filter(|work| present(work)) else { return Ok(()) };
        let work = system::path_value(work)?;
        let incarnation = crate::vms::record::read(&work, first)?.incarnation;
        let permission = crate::runtime::permission_of(incarnation.as_ref().map(|i| &i.permission))?;
        if numeric {
            return Err(Error::invalid("a VM id is not a string"));
        }
        Meter::new().update(&work, Update { remove_vms: Some(names), permission, ..Default::default() })?;
        Ok(())
    }
    /// Transfer empty-group metadata and clean shared cache into the backed pool. The pool bound applies to stranded memory only: what the kernel will not give back by itself. Clean page cache and reclaimable slab return under pressure. Counting those made the pool look full after a few retirements, so every later
    /// retirement waited forever. Stranded pages count against the bound rather than requiring zero bytes so tiny residual charges do not block build retirement. `charged`: `(empty group, its charge in MiB)`. Returns the groups removed.
    pub fn retire_residue(&self, uid: &str, charged: &[(PathBuf, f64)]) -> Result<Vec<PathBuf>> {
        let host = &self.host; locked(&self.root.join("retirement-pool.lock"))?.run(|| -> Result<_> {
            let roots = [host.cg(), host.harness_cg()]; let mut owned = Vec::new(); for (owner, record) in &self.allocations()? {
                for vm in vm_records(record)? { if let Some(cgroup) = get(vm, "cgroup").filter(|cgroup| present(cgroup)) { owned.push(system::path_value(cgroup)?); } }
                if let Some(slot) = observe::try_harness(&roots[1], owner)?.1 { owned.push(slot); }
            }
            let Some(root_stats) = roots.iter().map(|path| memory::stats(path)).collect::<Option<Vec<_>>>() else { return Ok(Vec::new()) };
            let pooled = crate::policy::compensated_sum(root_stats.iter().map(stranded_mib).collect::<Result<Vec<_>>>()?);
            let owned_stranded = crate::policy::compensated_sum(owned.iter().filter_map(|path| memory::stats(path)).map(|stats| stranded_mib(&stats)).collect::<Result<Vec<_>>>()?);
            let mut residual = f64::max(0.0, pooled - owned_stranded); let bound = self.profile.pool_overhead_mib as f64; let before = residual;
            let mut moved: Vec<&(PathBuf, f64)> = Vec::new(); for entry in charged { let Some(stats) = memory::stats(&entry.0) else { continue }; let stranded = stranded_mib(&stats)?; if residual + stranded > bound { continue; } residual += stranded; moved.push(entry); }
            if moved.is_empty() { return Ok(Vec::new()); }
            let names: Vec<String> = moved.iter().map(|(group, _)| multiplet_disk::exports::text::fsdecode(group.as_os_str())).collect(); let mut identities = Vec::new();
            for (group, _) in &moved { use std::os::unix::fs::MetadataExt; let inode = std::fs::metadata(group).map_err(|error| multiplet_kernel::Error::os(&error, Some(group)))?.ino(); identities.push((multiplet_disk::exports::text::fsdecode(group.as_os_str()), inode)); }
            let op = format!("retire:{uid}:{}", &system::sha256_hex(&serde_json::to_string(&identities)?)[..24]); let residue = crate::policy::compensated_sum(moved.iter().map(|(_, current)| *current));
            self.ledger.begin_retirement(&op, uid, &names, bytes_of_mib(residue)?, before, self.profile.pool_overhead_mib)?;
            for (group, _) in &moved { std::fs::remove_dir(group).map_err(|error| multiplet_kernel::Error::os(&error, Some(group)))?; }
            self.ledger.applied(&op)?; Ok(moved.into_iter().map(|(group, _)| group.clone()).collect())
        })
    }
    /// Hold the VM's fleet lifecycle lock so no start, stop or restore runs under a resource action. `Deferred` when one does. Never waits behind a guest lifecycle operation while holding a host allocation lock. Threads of one process share one hold of a fleet: a flock excludes every
    /// other open, including this process, so separate opens would defer every action but one per fleet per pass.
    pub fn vm_guard(&self, view: &VmView) -> Result<VmGuard> {
        let path = kfs::normalize(&view.work.join("runtime/lifecycle.lock")).into_os_string(); let mut guards = GUARDS.lock().unwrap(); let map = guards.get_or_insert_with(HashMap::new); if !map.contains_key(&path) {
            let handle = std::fs::OpenOptions::new().append(true).create(true).open(&path).map_err(|error| multiplet_kernel::Error::os(&error, Some(Path::new(&path))))?; if let Err(failure) = kfs::flock(&handle, libc::LOCK_EX | libc::LOCK_NB).map_err(Error::from) {
                if failure.is_blocking() { kfs::close_file(handle)?; let mut error = deferred("VM lifecycle operation in progress; resource action deferred"); error.source = Some(Box::new(failure)); return Err(error); }
                return Err(failure);
            }
            map.insert(path.clone(), (handle, 0));
        }
        map.get_mut(&path).unwrap().1 += 1; Ok(VmGuard { path: Some(path) })
    }
    /// Caller holds the lifecycle fence before a destructive reclaim action.
    pub fn verify_borrower(&self, view: &VmView) -> Result<()> {
        let record = self.allocations()?.remove(&view.uid).unwrap_or_else(|| json!({}));
        let found = locate_vm(&record, &view.vm_id)?.map(|(field, index)| &record[field][index]);
        let identity = view.live_process(&view.work)?; let at_minimum = match found {
            Some(vm) => grant_mib(vm)? <= mib(vm, "memoryMiB")?,
            None => true,
        }; if identity.is_none() || at_minimum { return Err(Error::capacity("resource reclaim deferred: incarnation changed or VM is at its minimum")); }
        Ok(())
    }
    /// Prepare or fence a grant before growing it, and free it only after the return is verified. `target_mib` is the balloon target. The grant becomes `limit - target`.
    pub fn burst(&self, view: &VmView, target_mib: i64, set_balloon: &mut dyn FnMut() -> Result<()>) -> Result<()> {
        let record = self.allocations()?.remove(&view.uid).unwrap_or(Value::Null); if !contract_is_one(&record) { return Err(Error::control("VM is missing its current resource allocation")); }
        let mut guard = self.vm_guard(view)?; let result = self.burst_guarded(view, target_mib, set_balloon); guard.release()?; result
    }
    fn burst_guarded(&self, view: &VmView, target_mib: i64, set_balloon: &mut dyn FnMut() -> Result<()>) -> Result<()> {
        let host = &self.host;
        let _in_flight = InFlightGrant::enter(&self.root, &view.uid, &view.vm_id);
        let (new, old, old_backing, guarantee, identity) = locked(&self.root.join("allocation.lock"))?.run(|| -> Result<_> {
            let mut records = self.allocations()?;
            self.assert_profile(&records, None)?;
            let record = match records.get(&view.uid) {
                Some(record) if present(record) && contract_is_one(record) => record,
                _ => return Err(Error::control("VM is missing its current resource allocation")),
            };
            let place = locate_vm(record, &view.vm_id)?;
            let work = system::path_value(edge::field(record, "work")?)?;
            let identity = view.live_process(&work)?;
            let Some(((field, index), identity)) = place.zip(identity) else {
                return Err(Error::control("stale VM resource incarnation"));
            };
            let vm = &record[field][index];
            let new = view.limit_mib as i128 - target_mib as i128;
            if new < view.guarantee_mib as i128 || new > view.limit_mib as i128 {
                return Err(Error::control("memory grant outside guarantee/ceiling"));
            }
            let new = new as i64;
            let old = grant_mib(vm)?;
            let guarantee = mib(vm, "memoryMiB")?;
            let overhead = mib_or(vm, "vmmOverheadMiB", 64)?;
            let old_backing = mib_or(vm, "hostMemoryMiB", fit(old as i128 + overhead as i128)?)?;
            let group = system::path_value(edge::field(vm, "cgroup")?)?;
            if new < old {
                self.ledger.put_grant(&view.uid, &view.vm_id, old, "revoking", Some(new), Some(&identity))?;
            } else {
                let grows = new > old;
                if self.ledger.demanded(None, &[])? != 0 && grows {
                    return Err(burst_held("pending minimums fence new burst growth"));
                }
                if grows {
                    self.require_capacity(&host.cg())?;
                    // Never lend what reclaim could not take back: only a balloon that answers can be revoked without a restart.
                    if view.balloon_actual_mib.is_none() || view.stats_failed {
                        return Err(burst_held("VM balloon is not answering; burst is lent only through a working balloon"));
                    }
                }
                let used = committed_mib(records.values(), &self.profile)?;
                // The burst pool is the workload pool less the admission headroom.
                let pool = pool_mib(&self.config)?;
                let headroom = memory::burst_headroom_mib(pool)?;
                if used as i128 + new as i128 - old as i128 > pool as i128 - headroom as i128 {
                    return Err(burst_held("shared RAM burst pool is fully allocated"));
                }
                // And by the VM pool's own kernel cap, which is lower (the burst pool also holds the harnesses): on a test node 32.9 GiB was lent against a 29.6 GiB cap, so VMs filling their grants would be OOM-killed inside the pool.
                if let (true, Some(cap)) = (grows, memory_max_mib(&host.cg())?) {
                    let lent = lent_mib(records.values())? as i128 + new as i128 - old as i128;
                    let limit = cap - self.profile.pool_overhead_mib as f64;
                    if lent > i64::MAX as i128 || exceeds(lent as i64, limit) {
                        return Err(burst_held("VM pool memory limit is fully lent"));
                    }
                }
                let incarnation = crate::vms::record::read(&view.work, &view.vm_id)?.incarnation;
                let permission = crate::runtime::permission_of(incarnation.as_ref().map(|i| &i.permission))?;
                let _effect = crate::runtime::vm_effect(&view.work, permission.as_ref(), &view.vm_id)?;
                let backing = fit(new as i128 + overhead as i128)?;
                let slot = &mut records.get_mut(&view.uid).ok_or_else(|| Error::invalid("missing allocation"))?[field][index];
                slot["memoryGrantMiB"] = new.into();
                slot["hostMemoryMiB"] = backing.into();
                self.commit_allocations_and_grants(
                    "burst_granting",
                    &records,
                    &[GrantOp::Put {
                        uid: &view.uid,
                        vm: &view.vm_id,
                        amount: new,
                        state: "granting",
                        target: Some(old),
                        identity: Some(&identity),
                    }],
                )?;
                let enforced = locked(&self.root.join("resource-apply.lock"))?.run(|| -> Result<_> {
                    enforce::hierarchy(host, &host.cg(), &host.harness_cg(), &records, &self.profile, None)?;
                    enforce::guest(&group, &records[&view.uid][field][index], false)?;
                    Ok(())
                });
                if let Err(err) = enforced {
                    // Roll back the inflated allocation and "granting" row so capacity is never leaked.
                    let slot = &mut records.get_mut(&view.uid).ok_or_else(|| Error::invalid("missing allocation"))?[field][index];
                    slot["memoryGrantMiB"] = old.into();
                    slot["hostMemoryMiB"] = old_backing.into();
                    let _ = locked(&self.root.join("resource-apply.lock"))
                        .map_err(Error::from)
                        .and_then(|l| {
                            l.run(|| -> Result<()> {
                                let _ = enforce::guest(&group, &records[&view.uid][field][index], false);
                                let _ = enforce::hierarchy(host, &host.cg(), &host.harness_cg(), &records, &self.profile, None);
                                Ok(())
                            })
                        });
                    let rollback_op = if old <= guarantee {
                        GrantOp::Delete { uid: &view.uid, vm: &view.vm_id }
                    } else {
                        GrantOp::Put {
                            uid: &view.uid,
                            vm: &view.vm_id,
                            amount: old,
                            state: "granted",
                            target: None,
                            identity: Some(&identity),
                        }
                    };
                    let _ = self.commit_allocations_and_grants("burst_rollback_enforce", &records, &[rollback_op]);
                    return Err(err);
                }
            }
            Ok((new, old, old_backing, guarantee, identity))
        })?;
        if let Err(err) = set_balloon() {
            // Roll back allocations and grant state so a failed balloon command never leaks capacity.
            let _ = locked(&self.root.join("allocation.lock"))
                .map_err(Error::from)
                .and_then(|l| {
                    l.run(|| -> Result<()> {
                        let mut records = self.allocations()?;
                        let rollback_op = if old <= guarantee {
                            GrantOp::Delete { uid: &view.uid, vm: &view.vm_id }
                        } else {
                            GrantOp::Put {
                                uid: &view.uid,
                                vm: &view.vm_id,
                                amount: old,
                                state: "granted",
                                target: None,
                                identity: Some(&identity),
                            }
                        };
                        if new >= old {
                            if let Some(record) = records.get(&view.uid) {
                                if let Some((field, index)) = locate_vm(record, &view.vm_id)? {
                                    let group = system::path_value(edge::field(&record[field][index], "cgroup")?)?;
                                    let slot = &mut records.get_mut(&view.uid).unwrap()[field][index];
                                    slot["memoryGrantMiB"] = old.into();
                                    slot["hostMemoryMiB"] = old_backing.into();
                                    let _ = locked(&self.root.join("resource-apply.lock"))
                                        .map_err(Error::from)
                                        .and_then(|al| {
                                            al.run(|| -> Result<()> {
                                                let _ = enforce::guest(&group, &records[&view.uid][field][index], false);
                                                let _ = enforce::hierarchy(host, &host.cg(), &host.harness_cg(), &records, &self.profile, None);
                                                Ok(())
                                            })
                                        });
                                }
                            }
                        }
                        self.commit_allocations_and_grants("burst_rollback_balloon", &records, &[rollback_op])
                    })
                });
            return Err(err);
        }
        if new >= old {
            self.ledger.put_grant(&view.uid, &view.vm_id, new, "granted", None, Some(&identity))?;
        }
        Ok(())
    }

    /// Reconcile any crash-orphaned `"granting"` rows (not actively in flight in this process
    /// and whose fleet lifecycle lock is uncontended) so a mid-burst crash never leaves
    /// inflated `allocations` leaked forever.
    fn reconcile_stale_granting(&self, views: Option<&[VmView]>) -> Result<()> {
        let grants = self.ledger.grants()?;
        let stale: Vec<_> = grants
            .into_iter()
            .filter(|g| g.get("state").and_then(Value::as_str) == Some("granting"))
            .filter(|g| {
                let Some(uid) = g.get("uid").and_then(Value::as_str) else { return false };
                let Some(vm) = g.get("vm").and_then(Value::as_str) else { return false };
                !grant_in_flight(&self.root, uid, vm)
            })
            .collect();
        if stale.is_empty() {
            return Ok(());
        }
        let host = &self.host;
        let view_map: HashMap<(&str, &str), &VmView> = views
            .unwrap_or(&[])
            .iter()
            .map(|v| ((v.uid.as_str(), v.vm_id.as_str()), v))
            .collect();
        // Acquire non-blocking lifecycle guards before allocation.lock to preserve lock ordering.
        let snapshot = self.allocations()?;
        let mut guards = VecDeque::new();
        let mut candidates = Vec::new();
        for grant in stale {
            let Some(uid) = grant.get("uid").and_then(Value::as_str) else { continue };
            let Some(vm_id) = grant.get("vm").and_then(Value::as_str) else { continue };
            if let Some(work_val) = snapshot.get(uid).and_then(|r| get(r, "work")).filter(|w| present(w)) {
                if let Ok(work) = system::path_value(work_val) {
                    if work.join("runtime").is_dir() {
                        let probe = VmView::new(uid, vm_id, 0, 0, &work);
                        match self.vm_guard(&probe) {
                            Ok(guard) => guards.push_front(guard),
                            Err(err) if err.kind == Kind::Deferred => continue,
                            Err(err) => return Err(err),
                        }
                    }
                }
            }
            candidates.push(grant);
        }
        if candidates.is_empty() {
            for mut guard in guards {
                let _ = guard.release();
            }
            return Ok(());
        }
        let result = locked(&self.root.join("allocation.lock"))?.run(|| -> Result<()> {
            let current_grants = self.ledger.grants()?;
            let mut records = self.allocations()?;
            let mut changed_records = false;
            let mut grant_ops: Vec<(String, String, Option<(i64, &'static str, Option<Identity>)>)> = Vec::new();
            for candidate in &candidates {
                let Some(uid) = candidate.get("uid").and_then(Value::as_str) else { continue };
                let Some(vm_id) = candidate.get("vm").and_then(Value::as_str) else { continue };
                if grant_in_flight(&self.root, uid, vm_id) {
                    continue;
                }
                let Some(live_grant) = current_grants.iter().find(|g| {
                    g.get("uid").and_then(Value::as_str) == Some(uid)
                        && g.get("vm").and_then(Value::as_str) == Some(vm_id)
                        && g.get("state").and_then(Value::as_str) == Some("granting")
                        && edge::same(&g["generation"], &candidate["generation"])
                }) else {
                    continue;
                };
                let amount = match live_grant.get("amount").and_then(|v| edge::whole(v).ok()) {
                    Some(a) => a,
                    None => {
                        grant_ops.push((uid.to_owned(), vm_id.to_owned(), None));
                        continue;
                    }
                };
                let Some((field, index)) = records
                    .get(uid)
                    .map(|r| locate_vm(r, vm_id))
                    .transpose()?
                    .flatten()
                else {
                    grant_ops.push((uid.to_owned(), vm_id.to_owned(), None));
                    continue;
                };
                let identity = live_grant
                    .get("identity")
                    .and_then(|v| serde_json::from_value::<Identity>(v.clone()).ok());
                // If a live view proves set_balloon already applied this grant before the crash,
                // promote "granting" -> "granted" instead of revoking active guest memory.
                let promoted = view_map.get(&(uid, vm_id)).is_some_and(|view| {
                    view.alive
                        && view
                            .balloon_target_mib
                            .is_some_and(|t| i128::from(view.limit_mib) - i128::from(t) >= i128::from(amount) - i128::from(TOLERANCE_MIB))
                });
                if promoted {
                    grant_ops.push((uid.to_owned(), vm_id.to_owned(), Some((amount, "granted", identity))));
                    continue;
                }
                let vm = &records[uid][field][index];
                let guarantee = mib(vm, "memoryMiB")?;
                let current_grant = grant_mib(vm)?;
                let prev = live_grant
                    .get("target")
                    .and_then(|v| edge::whole(v).ok())
                    .filter(|&p| p >= guarantee && p <= current_grant)
                    .unwrap_or(guarantee);
                let overhead = mib_or(vm, "vmmOverheadMiB", 64)?;
                let backing = fit(prev as i128 + overhead as i128)?;
                let group = get(vm, "cgroup").filter(|c| present(c)).map(system::path_value).transpose()?;
                let slot = &mut records.get_mut(uid).unwrap()[field][index];
                slot["memoryGrantMiB"] = prev.into();
                slot["hostMemoryMiB"] = backing.into();
                changed_records = true;
                if let Some(group) = group {
                    let _ = locked(&self.root.join("resource-apply.lock"))
                        .map_err(Error::from)
                        .and_then(|al| {
                            al.run(|| -> Result<()> {
                                let _ = enforce::guest(&group, &records[uid][field][index], false);
                                Ok(())
                            })
                        });
                }
                if prev <= guarantee {
                    grant_ops.push((uid.to_owned(), vm_id.to_owned(), None));
                } else {
                    grant_ops.push((uid.to_owned(), vm_id.to_owned(), Some((prev, "granted", identity))));
                }
            }
            if changed_records {
                let _ = locked(&self.root.join("resource-apply.lock"))
                    .map_err(Error::from)
                    .and_then(|al| {
                        al.run(|| -> Result<()> {
                            let _ = enforce::hierarchy(host, &host.cg(), &host.harness_cg(), &records, &self.profile, None);
                            Ok(())
                        })
                    });
            }
            if !grant_ops.is_empty() {
                let ops: Vec<GrantOp<'_>> = grant_ops
                    .iter()
                    .map(|(uid, vm, action)| match action {
                        Some((amount, state, identity)) => GrantOp::Put {
                            uid,
                            vm,
                            amount: *amount,
                            state,
                            target: None,
                            identity: identity.as_ref(),
                        },
                        None => GrantOp::Delete { uid, vm },
                    })
                    .collect();
                self.commit_allocations_and_grants("reconcile_granting", &records, &ops)?;
            }
            Ok(())
        });
        let mut final_res = result;
        for mut guard in guards {
            if let Err(err) = guard.release() {
                final_res = Err(err);
            }
        }
        final_res
    }

    /// `(owed, lend room)` of the workload pool, in MiB. Owed: what fleets waiting to
    /// start need backed beyond what the pool has (and any other grant demand), less
    /// grants already on their way back. Lend room: what burst grants may still take,
    /// under the pool less its burst headroom and under the VM pool's own kernel cap.
    /// The reclaimer's one decision reads both.
    pub fn pool(&self) -> Result<(i64, i64)> {
        self.reconcile_stale_granting(None)?;
        let records = self.allocations()?; let pool = pool_mib(&self.config)?;
        let waiters = self.ledger.waiters()?; let keys: Vec<String> = waiters.keys().cloned().collect(); let mut need = self.ledger.demanded(Some("grants"), &keys)? as i128;
        if !waiters.is_empty() {
            let waiting: std::collections::HashSet<&str> = keys.iter().map(|key| key.get(GRANT_DEMAND.len()..).unwrap_or("")).collect(); let others = records.iter().filter(|(uid, _)| !waiting.contains(&uid.as_str())).map(|(_, record)| record);
            let backing: i128 = waiters.values().map(|amount| *amount as i128).sum(); need = need.max(committed_mib(others, &self.profile)? as i128 + backing - pool as i128);
        }
        for grant in self.ledger.grants()? {
            if grant.get("state").and_then(Value::as_str) != Some("revoking") { continue; }
            let target = match get(&grant, "target") { Some(target) => edge::whole(target)?, None => continue };
            need -= (edge::whole(edge::field(&grant, "amount")?)? as i128 - target as i128).max(0);
        }
        let mut room = pool as i128 - memory::burst_headroom_mib(pool)? as i128 - committed_mib(records.values(), &self.profile)? as i128;
        if let Some(cap) = memory_max_mib(&self.host.cg())? { room = room.min((cap - self.profile.pool_overhead_mib as f64).floor() as i128 - lent_mib(records.values())? as i128); }
        Ok((fit(need.max(0))?, fit(room.max(0))?))
    }
    /// Poll-backed receipts. Expired, stale, or unreclaimed loans stay charged. Every grant whose balloon reached its target is settled in one pass: one cgroup hierarchy update and one ledger write, not one each (a waiting 256-agent fleet gets 26-36 grants back at once). A VM whose cgroup write fails keeps its grant;
    /// the others settle, and the first error is raised after.
    pub fn settle_grants(&self, views: &[VmView]) -> Result<()> {
        self.reconcile_stale_granting(Some(views))?;
        let host = &self.host;
        fn key(grant: &Value) -> Option<(&str, &str)> {
            Some((grant.get("uid")?.as_str()?, grant.get("vm")?.as_str()?))
        }
        let grants = self.ledger.grants()?;
        let pending: HashMap<_, _> = grants.iter().filter(|g| g["state"] == "revoking")
            .filter_map(|grant| Some((key(grant)?, grant))).collect();
        let mut ready = Vec::new();
        for view in views {
            let Some(grant) = pending.get(&(view.uid.as_str(), view.vm_id.as_str())) else { continue };
            let Some(actual) = view.balloon_actual_mib.filter(|_| view.alive) else { continue };
            let target = edge::whole(edge::field(grant, "target")?)?;
            let floor = view.limit_mib as i128 - target as i128 - TOLERANCE_MIB as i128;
            if i128::from(actual) >= floor { ready.push((view, &grant["generation"], target, grant.get("identity"))); }
        }
        if ready.is_empty() { return Ok(()); }
        let mut guards = VecDeque::new(); let mut result = (|| {
            let mut guarded = Vec::new(); for entry in ready { match self.vm_guard(entry.0) { Ok(guard) => guards.push_front(guard), Err(error) if error.is(Kind::Capacity) => continue, Err(error) => return Err(error), } guarded.push(entry); }
            if guarded.is_empty() { return Ok(()); }
            locked(&self.root.join("allocation.lock"))?.run(|| -> Result<_> {
                let grants = self.ledger.grants()?;
                let latest: HashMap<_, _> = grants.iter().filter_map(|g| Some((key(g)?, &g["generation"]))).collect(); let mut records = self.allocations()?; let mut settle = Vec::new(); for (view, generation, new, granted_to) in guarded {
                    let key = (view.uid.as_str(), view.vm_id.as_str()); if !latest.get(&key).is_some_and(|current| edge::same(current, generation)) { continue; }
                    let Some((field, index)) = locate_vm(records.get(&view.uid).unwrap_or(&json!({})), &view.vm_id)? else {
                        continue;
                    }; let Some(identity) = view.live_process(&view.work)? else { continue };
                    let granted_to = granted_to.ok_or_else(|| Error::invalid("missing identity"))?; if !system::same_process(&identity, granted_to) && system::alive(Some(granted_to)) { continue; }
                    let vm = &records[&view.uid][field][index]; let backing = fit(new as i128 + mib_or(vm, "vmmOverheadMiB", 64)? as i128)?; let maximum = fit(backing as i128 + mib_or(vm, "pageCacheMiB", 0)? as i128)?;
                    match observe::current_mib(&system::path_value(edge::field(vm, "cgroup")?)?)? { Some(used) if cmp_i64_f64(maximum, used) != Some(Ordering::Less) => {} _ => continue, }
                    settle.push((view, field, index, new, identity));
                }
                if settle.is_empty() { return Ok(()); }
                let (mut settled, mut error) = (Vec::new(), None); locked(&self.root.join("resource-apply.lock"))?.run(|| -> Result<_> {
                    for (view, field, index, new, identity) in settle {
                        let vm = &records[&view.uid][field][index];
                        let backing = fit(new as i128 + mib_or(vm, "vmmOverheadMiB", 64)? as i128)?;
                        let group = system::path_value(edge::field(vm, "cgroup")?)?;
                        let mut changed = vm.clone();
                        changed["memoryGrantMiB"] = new.into();
                        changed["hostMemoryMiB"] = backing.into();
                        match enforce::guest(&group, &changed, false) {
                            Ok(_) => {}
                            Err(failure) if failure.is(Kind::Io) || failure.kind == Kind::Unavailable => { error.get_or_insert(failure); continue; }
                            Err(failure) => return Err(failure),
                        }
                        records.get_mut(&view.uid).ok_or_else(|| Error::invalid("missing allocation"))?[field][index] = changed;
                        settled.push((view, new, identity));
                    }
                    if !settled.is_empty() { enforce::hierarchy(host, &host.cg(), &host.harness_cg(), &records, &self.profile, None)?; }
                    Ok(())
                })?;
                if !settled.is_empty() {
                    let ops: Vec<GrantOp<'_>> = settled
                        .iter()
                        .map(|(view, new, identity)| GrantOp::Put {
                            uid: &view.uid,
                            vm: &view.vm_id,
                            amount: *new,
                            state: "returned",
                            target: None,
                            identity: Some(identity),
                        })
                        .collect();
                    self.commit_allocations_and_grants("settle_grants", &records, &ops)?;
                }
                match error { Some(error) => Err(error), None => Ok(()), }
            })
        })(); for mut guard in guards { if let Err(error) = guard.release() { result = Err(error); } }
        result
    }
}
