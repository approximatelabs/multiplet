//! Node-wide state the controller reads from the node's store directly: the recovery state
//! of each fleet, the fleet an operator moved to the front of the queue, and the node's
//! holds (an operator's admission hold, maintenance).

use crate::{Controller, Result, Value};
use nodecore::storage::Database;

/// A fleet's recovery state as the controller records it (`recovery:<uid>`): each
/// component by its scope, in the order they failed.
pub type Recovery = indexmap::IndexMap<String, nodecore::recovery::Component>;

impl<E> Controller<E> {
    /// A fleet's recovery state (empty when it has none).
    pub(crate) fn recovery_state(&self, uid: &str) -> Result<Recovery> {
        self.connect(|db| recovery_in(db, uid))
    }

    /// The fleet an operator asked to run next, or null.
    pub(crate) fn run_next(&self) -> Result<Option<String>> {
        Ok(self.store.setting("run_next", Value::Null)?.as_str().map(str::to_owned))
    }

    pub(crate) fn set_run_next(&self, name: Option<&str>) -> Result<()> {
        self.connect(|db| Ok(::store::settings::set(db, "run_next", &name)?))
    }

    /// The node is in maintenance.
    pub(crate) fn in_maintenance(&self) -> Result<bool> {
        Ok(nodecore::intents::node(&self.store)?.maintenance)
    }

    /// An operator holds admission.
    pub fn operator_hold(&self) -> kernel::Result<bool> {
        Ok(nodecore::intents::node(&self.store)?.hold)
    }

    /// Admission is held: by an operator, or by maintenance.
    pub fn queue_hold(&self) -> kernel::Result<bool> {
        Ok(nodecore::intents::node(&self.store)?.queue_held())
    }
}

/// A fleet as the node's reservations count it.
pub fn reservation_for(fleet: &crate::fleet::Fleet) -> crate::orchestration::reservations::Fleet<'_> {
    crate::orchestration::reservations::Fleet {
        name: &fleet.name,
        phase: fleet.phase,
        workspace: std::path::Path::new(&fleet.workspace),
        observed_generation: fleet.observed_generation,
        spec: fleet.body(),
    }
}

/// What a fleet document's `spec` asks of a node with this platform file (cpu, memory,
/// VMs): the placement formula admission and host placement share.
pub fn demand(doc: &Value, platform: &Value) -> crate::Result<Value> {
    let spec = doc.get("spec").ok_or_else(|| crate::Error::other("MissingKey", "'spec'"))?;
    let out = resources::placement::demand(spec, platform).map_err(|e| crate::Error::control(format!("{e:?}")))?;
    Ok(Value::Object(out))
}

/// The node's fleet reservations (crate::orchestration::reservations): its admission budget and
/// what placed fleets hold.
impl<E> Controller<E> {
    /// The admission budget: platform.json's capacity, else the `capacity` setting.
    pub(crate) fn capacity(&self) -> kernel::Result<crate::admission::Capacity> {
        crate::orchestration::reservations::Reservations { store: &self.store, config: self.platform()? }.capacity()
    }

    /// Whether `fleet` fits beside the `allocated` fleets: else why not.
    pub(crate) fn fits_beside(&self, fleet: &crate::fleet::Fleet, allocated: &[crate::fleet::Fleet]) -> kernel::Result<std::result::Result<(), String>> {
        let allocated: Vec<_> = allocated.iter().map(reservation_for).collect();
        crate::orchestration::reservations::Reservations { store: &self.store, config: self.platform()? }.check(&reservation_for(fleet), &allocated)
    }

    /// Why `fleet` can never fit in `capacity`, if it cannot.
    pub(crate) fn never_fits(&self, fleet: &crate::fleet::Fleet, capacity: &crate::admission::Capacity) -> kernel::Result<Option<String>> {
        crate::orchestration::reservations::Reservations { store: &self.store, config: self.platform()? }.never_fits(&reservation_for(fleet), capacity)
    }
}

/// A fleet's recovery state in the caller's transaction (empty when it has none).
pub(crate) fn recovery_in(db: &Database, uid: &str) -> Result<Recovery> {
    Ok(::store::kept::get(db, ::store::kept::Kept::Recovery(uid))?.unwrap_or_default())
}
