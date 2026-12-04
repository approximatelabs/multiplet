//! Connections to the file-backed authority, execution meter, grant leases and worker.

use multiplet_kernel::clock::wall_time;
use std::io::Write as _;
use multiplet_meter::effects::schema::Reserved;
use crate::edge;
use crate::system;
use crate::{Error, Result};
use multiplet_meter::authority::{self, Permission};
use serde::Deserialize;
use serde_json::{Map, Value};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) fn permission_of(value: Option<&Value>) -> Result<Option<Permission>> {
    value.filter(|v| !v.is_null()).map(Permission::deserialize).transpose().map_err(|e| Error::invalid(format!("invalid execution permission: {e}")))
}

/// The admission daemon's command line for the endpoint at ``root``.
pub fn daemon_argv(root: &Path) -> Vec<String> {
        vec![multiplet_disk::exports::text::fsdecode(system::resource_worker().as_os_str()), "admission".into(), multiplet_disk::exports::text::fsdecode(root.as_os_str())]
    }

pub fn grants_current(root: &Value, url: &Value, now: Option<f64>) -> Result<Option<Value>> {
    let rows = crate::grants::stored(root.as_str())?;
    Ok(crate::grants::effective(&rows, &multiplet_spec::grants::url(url), now.unwrap_or_else(wall_time)))
}

fn ledger_shadow(old: &[Reserved], new: &Map<String, Value>) -> Result<()> {
    use multiplet_meter::effects::schema::Effect;
    use multiplet_meter::effects::{capture, fleets};

    let root = new.values()
        .filter_map(|record| record.get("work").and_then(Value::as_str))
        .chain(old.iter().filter_map(|row| row.work.as_deref()))
        .find_map(|work| capture::control_root(Path::new(work)));
    let Some(root) = root else { return Ok(()) };
    // Each record goes to its fleet's log: a release names only the uid, so it goes where the
    // reservation it ends was (its workspace).
    let mut effects: Vec<(Option<String>, Effect)> = old.iter().filter(|row| !new.contains_key(&row.uid))
        .map(|row| (row.work.as_deref().and_then(|w| fleets::of_work(&root, Path::new(w))), Effect::Released { uid: row.uid.clone() })).collect();
    for (uid, record) in new {
        let whole = |v: Option<&Value>| v.and_then(|n| edge::whole(n).ok());
        let resources = record.get("resources");
        let made = Reserved {
            uid: uid.clone(),
            generation: whole(record.get("resourceGeneration")).unwrap_or_default().into(),
            slot: whole(record.get("slot")).map(Into::into),
            cpu: resources.and_then(|r| edge::finite(r.get("cpu")?).ok()).unwrap_or_default(),
            memory_mib: whole(resources.and_then(|r| r.get("memoryMiB"))).unwrap_or_default().into(),
            vms: record.get("vms").and_then(Value::as_array).map_or(0, Vec::len).into(),
            work: record.get("work").and_then(Value::as_str).map(str::to_owned),
        };
        if !old.iter().any(|row| row == &made) {
            effects.push((made.work.as_deref().and_then(|w| fleets::of_work(&root, Path::new(w))), Effect::Reserved(made)));
        }
    }
    let mut by_fleet: Vec<(Option<String>, Vec<Effect>)> = Vec::new();
    for (fleet, effect) in effects {
        match by_fleet.iter_mut().find(|(f, _)| *f == fleet) {
            Some((_, group)) => group.push(effect),
            None => by_fleet.push((fleet, vec![effect])),
        }
    }
    for (fleet, group) in by_fleet {
        fleets::append_for(&root, fleet.as_deref(), &group)?;
    }
    Ok(())
}

/// Times a ledger shadow failed. The ledger itself still commits.
pub static SHADOW_MISSES: AtomicU64 = AtomicU64::new(0);

pub(crate) fn guarded_shadow(before: &[Reserved], new: &Map<String, Value>) -> Result<()> {
    if let Err(error) = ledger_shadow(before, new) {
        SHADOW_MISSES.fetch_add(1, Ordering::Relaxed);
        std::io::stderr().write_all(format!("effects: reservation record failed ({error})\n").as_bytes())?;
    }
    Ok(())
}

/// A VM-scoped grow: the one authority decision (meter::authority::decide) for `grow` on
/// `vm`, made holding the fleet's gate, which is returned held.
pub fn vm_effect(work: &Path, permission: Option<&Permission>, vm: &str) -> Result<authority::Gate> {
    let root = permission.map_or_else(|| multiplet_disk::exports::text::fsdecode(work.as_os_str()), |p| multiplet_disk::exports::text::fsdecode(p.workspace.as_os_str()));
    let guard = authority::gate(Path::new(&root))?;
    let scope = authority::Scope { vm: Some(vm.to_owned()), ..Default::default() };
    authority::check(Path::new(&root), "grow", permission, &scope)?;
    Ok(guard)
}
