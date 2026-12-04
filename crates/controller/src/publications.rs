//! Delivery of the control outbox to the host authority files: each scope's stored
//! snapshot is published (`nodecore::authority::publish`) and its published and applied
//! sequences recorded. Independent of fleet and build policy.
use crate::effects::FleetError;
use crate::{store, Controller, Error, Result};
use nodecore::storage::Store;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

/// What this controller's publisher remembers: the scopes its changes staged and not yet
/// published, and the last failure recorded per scope (an event is written only when it
/// changes). The outbox stays the durable record; the tick's retry reads it.
#[derive(Default)]
pub struct Publications {
    dirty: Mutex<BTreeSet<String>>,
    errors: Mutex<BTreeMap<String, String>>,
}

/// The failures publication tolerates per scope (ControlError, IoError, InvalidValue, MissingKey).
fn tolerated(e: &driver::errors::Error) -> bool {
    e.is_control() || e.is_os() || e.is_value() || e.class == "MissingKey"
}

/// Publish each of `names`, every one even when another fails: the failures, scope by
/// scope. A tolerated failure is recorded as a `control.publication_pending` event when
/// it differs from the last one `errors` holds for the scope.
fn publish_scopes(
    store: &Store,
    names: BTreeSet<String>,
    now: f64,
    errors: &Mutex<BTreeMap<String, String>>,
) -> Result<Vec<(String, Error)>> {
    let mut failures: Vec<(String, Error)> = vec![];
    for name in names {
        let staged = store::connect(store, |db| Ok(::store::outbox::staged(db, &name)?))?;
        let Some(::store::outbox::Staged { body, sequence: recorded }) = staged else { continue };
        // Revalidate even an acknowledged projection on explicit repair.
        let sequence = match nodecore::authority::publish(&nodecore::authority::NodeHost, &body) {
            Ok(s) => s,
            Err(e) if tolerated(&e) => {
                let message = e.to_string();
                let mut errors = errors.lock().unwrap_or_else(|p| p.into_inner());
                if errors.get(&name) != Some(&message) {
                    let detail = serde_json::json!({"error": message, "scope": name});
                    store::connect(store, |db| {
                        let fleet = ::store::fleets::identity(db, &name)?.is_some().then_some(name.as_str());
                        Ok(::store::events::append(db, fleet, "control.publication_pending", &detail, now)?)
                    })?;
                    errors.insert(name.clone(), message);
                }
                failures.push((name, Error::from(e)));
                continue;
            }
            Err(e) => return Err(Error::from(e)),
        };
        if sequence > recorded {
            let fresh: Option<i64> = store::connect(store, |db| Ok(::store::outbox::staged(db, &name)?.map(|staged| staged.sequence)))?;
            if fresh.is_none_or(|f| f < sequence) {
                failures.push((name, Error::unavailable(
                    "control store is behind host authority; reconcile restored state before execution",
                )));
                continue;
            }
        }
        let applied = sequence.min(recorded);
        store::locked(store, || {
            store::connect(store, |db| {
                Ok(::store::outbox::reached(db, &name, applied, recorded)?)
            })
        })?;
        errors.lock().unwrap_or_else(|p| p.into_inner()).remove(&name);
    }
    Ok(failures)
}

/// Publish `names` now, outside any controller (a build's scope): strict, the failures
/// raised together. Each tolerated failure is recorded as an event.
pub fn publish(store: &Store, names: &[&str], now: f64) -> Result<()> {
    let names = names.iter().map(|n| n.to_string()).collect();
    strict(publish_scopes(store, names, now, &Mutex::default())?)
}

fn strict(failures: Vec<(String, Error)>) -> Result<()> {
    if failures.is_empty() { Ok(()) } else { Err(publication_failures(failures).error) }
}

/// Build a `FleetFailures` error reporting authority publication failures needing reconciliation.
fn publication_failures(failures: Vec<(String, Error)>) -> FleetError {
    let mut by_scope = serde_json::Map::new();
    for (name, e) in failures {
        by_scope.insert(name, crate::Value::from(e.text));
    }
    crate::fleet_failure("authority publication requires reconciliation", by_scope, crate::Value::Null)
}

impl<E> Controller<E> {
    /// The scope's control is to be published again (by the next `publish_dirty`).
    pub fn mark_dirty(&self, scope: &str) {
        self.publications.dirty.lock().unwrap_or_else(|p| p.into_inner()).insert(scope.to_owned());
    }
    fn publish_failures(&self, names: Option<BTreeSet<String>>) -> Result<Vec<(String, Error)>> {
        let names = names.unwrap_or_else(|| self.publications.dirty.lock().unwrap_or_else(|p| p.into_inner()).clone());
        let failures = publish_scopes(&self.store, names.clone(), self.now(), &self.publications.errors)?;
        let mut dirty = self.publications.dirty.lock().unwrap_or_else(|p| p.into_inner());
        for name in names.iter().filter(|n| !failures.iter().any(|(f, _)| f == *n)) {
            dirty.remove(name);
        }
        Ok(failures)
    }
    /// Publish `names` (strict: every scope is tried, the failures raised together).
    /// Filesystem and host gate work, always outside the SQLite writer lock.
    pub fn publish(&self, names: &[&str]) -> Result<()> {
        strict(self.publish_failures(Some(names.iter().map(|n| n.to_string()).collect()))?)
    }
    /// Publish the scopes this controller marked dirty (strict).
    pub fn publish_dirty(&self) -> Result<()> {
        strict(self.publish_failures(None)?)
    }
    /// The dirty scopes published for the command path: FleetFailures with each scope's
    /// failure.
    pub fn publish_all(&self) -> std::result::Result<(), FleetError> {
        let failures = self.publish_failures(None)?;
        if failures.is_empty() { Ok(()) } else { Err(publication_failures(failures)) }
    }
    /// Every scope whose snapshot is not published, or whose managed snapshot is not
    /// applied, published again (failures kept for the next pass).
    pub fn retry_pending_publications(&self) -> Result<()> {
        let names = self.connect(|db| Ok(::store::outbox::unpublished(db)?))?;
        self.publish_failures(Some(names.into_iter().collect())).map(drop)
    }
}
