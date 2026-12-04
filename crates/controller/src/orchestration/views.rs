//! Fleet read models: the rows of the fleets table joined with their control snapshot,
//! L1 intent fold and recovery state, decoded into the fleet documents the controller
//! and the node API read.
use kernel::{Error, Result};
use multiplet_meter::execution_meter::{self, Ceiling, Meter};
use multiplet_meter::usage::UsageView;
use nodecore::intents::FleetIntent;
use nodecore::fleet_view::{ControlView, FleetView, Funding, IndexFacts, Stored, Usage};
use nodecore::phases::Phase;
use nodecore::recovery;
use nodecore::storage::Store;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;

pub use ::store::views::{FleetRow, Which};

/// What the views read of a published snapshot besides `ControlView`'s fields.
#[derive(Deserialize)]
struct SnapshotBudget {
    #[serde(default)]
    budget: Option<PublishedCeiling>,
}

/// A ceiling can be read even when unrelated budget fields have an older shape.
#[derive(Deserialize)]
struct PublishedCeiling {
    #[serde(default)]
    ceiling_seconds: Option<f64>,
}

fn ceiling_of(document: Option<&str>) -> Option<f64> {
    let snapshot: SnapshotBudget = serde_json::from_str(document?).ok()?;
    snapshot.budget?.ceiling_seconds
}

/// The console index's counts for a fleet.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Counts {
    pub agents: i64,
    pub vms: i64,
    pub models: Vec<Option<String>>,
}

#[derive(Deserialize)]
pub struct Summary {
    #[serde(default)]
    state: Value,
    #[serde(default)]
    lifetime: Value,
    #[serde(default)]
    agents: Option<i64>,
    #[serde(default)]
    vms: Option<i64>,
    #[serde(default)]
    models: Vec<Option<String>>,
}

fn invalid(what: &str, e: serde_json::Error) -> Error {
    Error::new(kernel::Kind::Corrupt, format!("{what}: {e}"))
}

/// A stored fleet document in the current vocabulary (`multiplet_spec::upgrade`).
pub fn upgrade_spec_text(text: &str) -> Result<Value> {
    let doc: Value = serde_json::from_str(text).map_err(|e| invalid("fleet spec", e))?;
    Ok(multiplet_spec::upgrade::upgrade(doc))
}

use multiplet_spec::normalized::Lifetime;

pub struct FleetViews<'a> {
    pub store: &'a Store,
    /// The node's backend kind (`settings.backend.kind`).
    pub backend_kind: Option<String>,
    /// The execution meter the physical usage is read from.
    pub meter: Option<Meter>,
}

/// How a fleet is decoded.
enum Source {
    /// The full row, with (`true`) or without the meter's usage.
    Row { physical: bool },
    /// A console index row: its spec summary and the node's fold.
    Index { spec: Value, projection: Option<Arc<multiplet_meter::effects::fold::Projection>>, facts: IndexFacts },
}

impl<'a> FleetViews<'a> {
    pub fn workspace(&self, relative: &str) -> PathBuf {
        self.store.root.join(relative)
    }

    pub(crate) fn joined(&self, which: Which<'_>, specs: bool) -> Result<Vec<FleetRow>> {
        Ok(self.store.connect(|db| Ok(::store::views::joined(db, which, specs)?))?)
    }

    /// Every fleet, decoded, with its physical usage from the meter.
    pub fn list(&self) -> Result<Vec<FleetView>> {
        self.list_rows(Which::All, true)
    }

    /// Every fleet's row, for a caller that decodes ([`FleetViews::decode`]) each on its own.
    pub fn rows(&self) -> Result<Vec<FleetRow>> {
        self.joined(Which::All, true)
    }


    fn list_rows(&self, which: Which<'_>, physical: bool) -> Result<Vec<FleetView>> {
        self.joined(which, true)?.into_iter().map(|row| self.decode(row, physical)).collect()
    }

    /// The fleets in `phases` (none: no fleet), with or without the meter.
    pub fn list_in(&self, phases: &[Phase], physical: bool) -> Result<Vec<FleetView>> {
        self.list_rows(Which::InPhases(phases), physical)
    }

    /// The fleets not stopped (`phases::not_stopped`), with or without the meter.
    pub fn list_live(&self, physical: bool) -> Result<Vec<FleetView>> {
        self.list_rows(Which::NotStopped, physical)
    }

    /// The fleet's joined row; a Control error for an unknown name.
    pub fn get_row(&self, name: &str) -> Result<FleetRow> {
        self.joined(Which::Named(name), true)?.into_iter().next()
            .ok_or_else(|| Error::control(format!("unknown fleet {name}")))
    }

    /// The fleet, decoded, with its physical usage.
    pub fn get(&self, name: &str) -> Result<FleetView> {
        self.decode(self.get_row(name)?, true)
    }

    /// Up to `limit` rows after the `seq` cursor, and the next cursor when more remain.
    pub fn page_rows(&self, after: i64, limit: usize) -> Result<(Vec<FleetRow>, Option<String>)> {
        self.page_rows_unsettled(after, limit, None)
    }

    /// [`FleetViews::page_rows`], with `unsettled_at` only the fleets not settled then
    /// (`nodecore::phases::settled_sql`): what a caller looking for running or changing
    /// fleets needs, without a full summary of every fleet the node ever held.
    pub fn page_rows_unsettled(&self, after: i64, limit: usize, unsettled_at: Option<f64>) -> Result<(Vec<FleetRow>, Option<String>)> {
        let rows = self.joined(Which::Page { after, limit: limit as i64 + 1, unsettled_at }, true)?;
        Ok(page(rows, limit, |r| r.seq))
    }

    /// One indexed keyset query for the console's fleet index: each fleet decoded
    /// without reading the meter (its billable time from the node's fold) beside its
    /// counts, and the next cursor when more remain.
    pub fn index_page(&self, after: i64, limit: usize) -> Result<(Vec<(FleetView, Counts)>, Option<String>)> {
        let rows: Vec<(FleetRow, String, IndexFacts)> = self.store.connect(|db| Ok(::store::views::index_page(db, after, limit as i64 + 1)?))?
            .into_iter()
            .map(|r| (r.row, r.summary, IndexFacts { backend_config: r.backend_config, maintenance: r.maintenance, start_error: r.start_error }))
            .collect();
        let (rows, cursor) = page(rows, limit, |r| r.0.seq);
        let projection = if rows.is_empty() { None } else { execution_meter::index_projection(&self.store.root)? };
        let mut entries = Vec::with_capacity(rows.len());
        for (row, summary, facts) in rows {
            let summary: Summary = serde_json::from_str(&summary).map_err(|e| invalid("fleet summary", e))?;
            let spec = json!({"spec": {"state": summary.state, "lifetime": summary.lifetime}});
            let counts = Counts { agents: summary.agents.unwrap_or(0), vms: summary.vms.unwrap_or(0), models: summary.models };
            entries.push((self.decode_from(row, Source::Index { spec, projection: projection.clone(), facts })?, counts));
        }
        Ok((entries, cursor))
    }

    /// The meter's view of the fleet, at the snapshot's ceiling.
    pub(crate) fn physical_usage(&self, row: &FleetRow) -> Result<Option<UsageView>> {
        let Some(meter) = &self.meter else { return Ok(None) };
        let view = execution_meter::View {
            live: false, uid: Some(row.uid.as_str()), ceiling: Ceiling::Given(ceiling_of(row.control_document.as_deref())),
        };
        meter.view(&self.workspace(&row.workspace), view)
    }

    /// A joined row decoded, with or without the meter.
    pub fn decode(&self, row: FleetRow, physical: bool) -> Result<FleetView> {
        self.decode_from(row, Source::Row { physical })
    }

    fn decode_from(&self, row: FleetRow, source: Source) -> Result<FleetView> {
        let phase = Phase::of(&row.name, row.phase.as_deref())?;
        let intent: Option<FleetIntent> = match &row.intent_state {
            Some(text) => Some(nodecore::intents::decode_fleet(text)?),
            None => None,
        };
        // A mid-flight durable operation (note "progress", e.g. "start in progress") is
        // not an error; error is null so status, live, watch and list agree. Waiting
        // and failure notes remain on error.
        let error = if row.status_note.as_deref() == Some("progress") { None } else { row.error.clone() };
        let (mut spec, physical, index) = match source {
            Source::Row { physical } => (upgrade_spec_text(row.spec.as_deref().unwrap_or("null"))?, physical, None),
            Source::Index { spec, projection, facts } => (spec, false, Some((projection, facts))),
        };
        if let Some(intent) = &intent {
            // The requested state is L1's (stop and resume are intents, not revisions).
            match spec.get_mut("spec").and_then(Value::as_object_mut) {
                Some(body) => {
                    body.insert("state".into(), json!(intent.requested));
                }
                None => return Err(Error::invalid(format!("fleet {}: a fleet spec without a spec body", row.name))),
            }
        }
        let control = match &row.control_document {
            Some(text) => {
                let mut control: ControlView = serde_json::from_str(text).map_err(|e| invalid("control snapshot", e))?;
                control.enforced_sequence = row.control_applied.unwrap_or(0);
                control.stop_reason = intent.as_ref().and_then(|i| i.stop_reason.clone());
                control.stopped_at = intent.as_ref().and_then(|i| i.stopped_at);
                Some(control)
            }
            None => None,
        };
        let recovery = match &row.recovery_state {
            Some(text) => {
                let state: recovery::RecoveryState = serde_json::from_str(text).map_err(|e| invalid("recovery state", e))?;
                (!state.is_empty()).then(|| recovery::view(&state))
            }
            None => None,
        };
        let mut active = row.active_seconds;
        let mut usage = None;
        if physical {
            if let Some(measured) = self.physical_usage(&row)? {
                active = measured.billable_seconds;
                usage = Some(Usage::Measured(measured));
            }
        } else if let Some((Some(projection), _)) = &index {
            let measured = execution_meter::index_usage(&self.store.root, Some(projection.clone()), &row.workspace, &row.name,
                                                        &row.uid, ceiling_of(row.control_document.as_deref()))?;
            if let Some((billable, at)) = measured {
                active = billable;
                usage = Some(Usage::Billable { billable_seconds: billable, at });
            }
        }
        let lifetime: Lifetime = spec["spec"].get("lifetime").and_then(|l| serde_json::from_value(l.clone()).ok()).unwrap_or_default();
        let lifetime_mode = lifetime.effective_mode().as_str().to_owned();
        let remaining_seconds = if lifetime.is_manual() { None } else { lifetime.seconds_f64().map(|s| (s - active).max(0.0)) };
        let funding = intent.as_ref().and_then(|i| i.ceiling_s)
            .map(|ceiling| Funding { ceiling_seconds: ceiling, remaining_seconds: (ceiling - active).max(0.0) });
        let stored = index.is_none().then_some(Stored {
            observed_generation: row.observed_generation, accounted_at: row.accounted_at, prepared: row.prepared, updated: row.updated,
        });
        Ok(FleetView {
            project_path: self.workspace(&row.workspace).to_string_lossy().into_owned(),
            seq: row.seq, name: row.name, uid: row.uid, generation: row.generation, spec, active_seconds: active, error,
            created: row.created, workspace: row.workspace, phase, backend: self.backend_kind.clone(), stored,
            index: index.map(|(_, facts)| facts), control, recovery, usage, lifetime_mode, remaining_seconds, funding,
        })
    }
}

/// The first `limit` of `rows` and, when more remain, the cursor after them.
fn page<T>(mut rows: Vec<T>, limit: usize, seq: impl Fn(&T) -> i64) -> (Vec<T>, Option<String>) {
    let cursor = (rows.len() > limit && limit > 0).then(|| seq(&rows[limit - 1]).to_string());
    rows.truncate(limit);
    (rows, cursor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_status_note_does_not_surface_as_error() {
        let dir = std::env::temp_dir().join(format!("views-note-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::new(&dir, nodecore::intents::SCHEMA).unwrap();
        let views = FleetViews { store: &store, backend_kind: Some("host".into()), meter: None };
        let spec = r#"{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"name":"f1"},"spec":{"state":"running","lifetime":{"mode":"finite","seconds":3600},"agents":[],"vms":[]}}"#;
        let decode = |status_note: Option<&str>, error: &str| {
            let row = FleetRow {
                name: "f1".into(), uid: "u1".into(), phase: Some("starting".into()), spec: Some(spec.into()),
                workspace: "projects/f1".into(), error: Some(error.into()), status_note: status_note.map(str::to_owned),
                ..FleetRow::default()
            };
            views.decode(row, false).unwrap().error
        };
        assert_eq!(decode(Some("progress"), "start in progress"), None);
        for (note, error) in [(Some("waiting"), "capacity: waiting for a VM"), (Some("failure"), "memory: VM failed to boot"), (None, "an error")] {
            assert_eq!(decode(note, error).as_deref(), Some(error));
        }
    }
}
