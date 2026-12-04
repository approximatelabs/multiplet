//! Reclaimer events and the operator's agent loss report.
use nodecore::storage::Database;
use crate::{Controller, Result};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value as Json};
use std::collections::BTreeMap;

const DISRUPTIVE_MEMORY_EVENTS: [(&str, &str); 8] = [
    ("vm.guest_oom_triggered", "warning"),
    ("vm.memory_squeeze_failed", "error"),
    ("vm.preempted", "error"),
    ("vm.preempt_failed", "error"),
    ("vm.memory_reclaim_error", "error"),
    ("vm.out_of_memory", "error"),
    ("vm.guest_out_of_memory", "warning"),
    ("vm.memory_unreclaimable", "warning"),
];

/// Reclaimer ledger row. Each producer's diagnostic fields are published with its event.
#[derive(Deserialize)]
pub struct LedgerEntry {
    kind: Option<String>,
    #[serde(flatten)]
    record: EventRecord,
}

#[derive(Clone, Serialize, Deserialize)]
struct EventRecord {
    seq: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    lost: Option<bool>,
    #[serde(flatten)]
    diagnostics: Map<String, Json>,
}

impl LedgerEntry {
    /// A damaged row cannot hide subsequent valid records in an observation.
    pub fn decode_batch(input: &Json) -> kernel::Result<Vec<Self>> {
        match input.as_array() {
            Some(rows) => Ok(rows.iter().filter_map(|row| Self::deserialize(row).ok()).collect()),
            // A malformed batch reports its position in the serialized ledger.
            None => Ok(serde_json::from_str::<Vec<Self>>(&input.to_string())?),
        }
    }
}

pub fn memory_cursor(db: &Database, uid: &str) -> kernel::Result<i64> {
    Ok(::store::settings::get(db, &format!("memory_seq:{uid}"))?.unwrap_or(0))
}

pub(crate) fn claim_observation(db: &Database, uid: &str, now: f64) -> kernel::Result<Option<i64>> {
    let key = format!("observation:{uid}");
    let previous: f64 = ::store::settings::get(db, &key)?.unwrap_or_default();
    if now - previous < 5.0 {
        return Ok(None);
    }
    ::store::settings::set(db, &key, &now)?;
    memory_cursor(db, uid).map(Some)
}

impl<E> Controller<E> {
    /// Record the new fleet events and advance the memory cursor in one transaction.
    pub fn record_memory_events(
        &self,
        name: &str,
        uid: &str,
        ledger: &[LedgerEntry],
    ) -> Result<()> {
        if ledger.is_empty() {
            return Ok(());
        }
        let mut ledger: Vec<_> = ledger.iter().collect();
        ledger.sort_by_key(|entry| entry.record.seq);
        let now = self.now();
        self.write_lock(|| {
            self.connect(|db| {
                let initial = memory_cursor(db, uid)?;
                let mut cursor = initial;
                for entry in ledger {
                    if entry.record.seq <= cursor {
                        continue;
                    }
                    cursor = entry.record.seq;
                    let Some(kind) = entry.kind.as_deref() else {
                        continue;
                    };
                    let agent = kind.starts_with("agent.");
                    // agent.*, vm.* and model.* (model_stall) are fleet events.
                    if !agent && !kind.starts_with("vm.") && !kind.starts_with("model.") {
                        continue;
                    }
                    ::store::events::append(db, Some(name), kind, &entry.record, now)?;
                    let incident = if agent && entry.record.lost == Some(true) {
                        Some(("incident.agent_lost", "error", Some(name)))
                    } else {
                        DISRUPTIVE_MEMORY_EVENTS
                            .iter()
                            .find_map(|(event, severity)| {
                                (*event == kind).then_some((
                                    "incident.memory_reclaim",
                                    *severity,
                                    None,
                                ))
                            })
                    };
                    if let Some((incident, severity, fleet)) = incident {
                        let mut fields = entry.record.clone();
                        fields.diagnostics.entry("severity").or_insert_with(|| severity.into());
                        fields.diagnostics.entry("event").or_insert_with(|| kind.into());
                        if let Some(fleet) = fleet {
                            fields.diagnostics.entry("fleet").or_insert_with(|| fleet.into());
                        }
                        ::store::events::append(db, Some(name), incident, &fields, now)?;
                    }
                }
                if cursor != initial {
                    ::store::settings::set(db, &format!("memory_seq:{uid}"), &cursor)?;
                }
                Ok(())
            })
        })
    }
}

/// The newest agent losses and their cause counts.
#[derive(Default, Serialize)]
pub struct Losses {
    items: Vec<Loss>,
    by_cause: BTreeMap<String, usize>,
}

#[derive(Serialize)]
struct Loss {
    seq: i64,
    at: f64,
    fleet: Option<String>,
    #[serde(flatten)]
    fields: LossFields,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
pub struct LossFields {
    agent: Option<String>,
    cause: Option<String>,
    #[serde(rename(serialize = "kind", deserialize = "event"))]
    kind: Option<String>,
    reason: Option<String>,
    error: Option<String>,
    detail: Option<String>,
    #[serde(deserialize_with = "present_time")]
    stopped_at: Option<Option<f64>>,
    #[serde(skip_serializing)]
    last_activity_at: Option<f64>,
    evidence: Option<Json>,
}

fn present_time<'de, D: Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<Option<f64>>, D::Error> {
    Option::deserialize(d).map(Some)
}

pub fn losses(db: &Database, fleet: Option<&str>, limit: i64) -> Result<Losses> {
    {
        let mut report = Losses::default();
        for event in ::store::events::of_kind(db, "incident.agent_lost", fleet, limit)? {
            let mut fields: LossFields =
                serde_json::from_str(&event.body).map_err(kernel::Error::from)?;
            let cause = fields
                .cause
                .take()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "unknown".into());
            *report.by_cause.entry(cause.clone()).or_default() += 1;
            fields.cause = Some(cause);
            fields.stopped_at = fields.stopped_at.or(Some(fields.last_activity_at));
            report.items.push(Loss {
                seq: event.seq,
                fleet: event.fleet,
                at: event.at,
                fields,
            });
        }
        Ok(report)
    }
}
