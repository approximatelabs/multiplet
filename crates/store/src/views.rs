//! The fleets as they are read: each fleet's row joined with its authority snapshot, what
//! was asked of it (its intent head) and its recovery state.
//!
//! A read model: nothing is written here. The console's index page reads through two
//! indexes it names (`fleets_console`, `console_control`); the expressions here and in
//! `indexes` must stay the same text, or the page reads every fleet's whole snapshot.
use crate::phases::Phase;
use crate::sql::rows;
use crate::storage::Database;
use kernel::Result;
use serde::{Deserialize, Serialize};

/// The fleets columns compared for change detection.
const COMPARED_COLUMNS: [&str; 13] = [
    "seq", "name", "uid", "generation", "observed_generation", "active_seconds",
    "accounted_at", "prepared", "error", "created", "updated", "workspace", "status_note",
];

/// The indexed expression for the few lifecycle fields the console needs from the host
/// permission snapshot (up to 80 KB of membership).
fn console_control(body: &str) -> String {
    format!("json_object('requested', json_extract({body},'$.requested'),\
             'constraints', json_extract({body},'$.constraints'),\
             'budget', json_object('ceiling_seconds', json_extract({body},'$.budget.ceiling_seconds')))")
}

/// A fleets row joined with its control snapshot, intent head and recovery state.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FleetRow {
    pub seq: i64,
    pub name: String,
    pub uid: String,
    pub generation: i64,
    #[serde(default)]
    pub observed_generation: i64,
    /// The stored fleet document (absent when the query skipped it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec: Option<String>,
    #[serde(default)]
    pub active_seconds: f64,
    #[serde(default)]
    pub accounted_at: Option<f64>,
    #[serde(default)]
    pub prepared: i64,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub created: f64,
    #[serde(default)]
    pub updated: f64,
    pub workspace: String,
    #[serde(default)]
    pub status_note: Option<String>,
    /// The phase (`nodecore::phases::sql`); None when the record has no phase.
    #[serde(default)]
    pub phase: Option<String>,
    #[serde(default)]
    pub control_document: Option<String>,
    #[serde(default)]
    pub control_applied: Option<i64>,
    #[serde(default)]
    pub intent_state: Option<String>,
    #[serde(default)]
    pub recovery_state: Option<String>,
}

fn column<T: rusqlite::types::FromSql + Default>(r: &rusqlite::Row, name: &str) -> rusqlite::Result<T> {
    match r.as_ref().column_index(name) {
        Ok(i) => r.get(i),
        Err(_) => Ok(T::default()),
    }
}

impl FleetRow {
    fn of(r: &rusqlite::Row) -> rusqlite::Result<FleetRow> {
        Ok(FleetRow {
            seq: r.get("seq")?, name: r.get("name")?, uid: r.get("uid")?, generation: r.get("generation")?,
            observed_generation: column(r, "observed_generation")?, spec: column(r, "spec")?,
            active_seconds: r.get("active_seconds")?, accounted_at: column(r, "accounted_at")?,
            prepared: column(r, "prepared")?, error: r.get("error")?, created: r.get("created")?,
            updated: column(r, "updated")?, workspace: r.get("workspace")?, status_note: column(r, "status_note")?,
            phase: r.get("phase")?, control_document: r.get("control_document")?,
            control_applied: column(r, "control_applied")?, intent_state: r.get("intent_state")?,
            recovery_state: r.get("recovery_state")?,
        })
    }
}

/// Which fleets a read wants. They come back in the order they were created.
#[derive(Clone, Copy)]
pub enum Which<'a> {
    All,
    Named(&'a str),
    /// The fleets in one of these phases.
    InPhases(&'a [Phase]),
    NotStopped,
    /// A page: the fleets created after `after`, at most `limit`; with `unsettled_at`, only
    /// those not settled then (`phases::unsettled_sql`).
    Page { after: i64, limit: i64, unsettled_at: Option<f64> },
    /// The fleets that may have changed since a comparison of every fleet: created after
    /// `after_fleet`, not settled at `now`, with a journal row after `after_journal`, or
    /// one of `carried` (by `seq`).
    MayHaveChanged { after_fleet: i64, after_journal: i64, now: f64, carried: &'a [i64] },
}

/// The joined rows of the fleets a read wants, with (`specs`) or without each fleet's
/// document.
pub fn joined(db: &Database, which: Which<'_>, specs: bool) -> Result<Vec<FleetRow>> {
    let phase_names;
    let (clause, args): (String, Vec<&dyn rusqlite::ToSql>) = match &which {
        Which::All => ("ORDER BY f.seq".into(), vec![]),
        Which::Named(name) => ("WHERE f.name=?".into(), vec![name]),
        Which::InPhases(phases) => {
            if phases.is_empty() {
                return Ok(vec![]);
            }
            phase_names = phases.iter().map(|phase| phase.as_str()).collect::<Vec<_>>();
            let slots = vec!["?"; phases.len()].join(",");
            // Without `stopped`, only the fleets that may not be stopped are looked at.
            let candidates = if phases.contains(&Phase::Stopped) { String::new() } else { format!("{} AND ", crate::phases::maybe_unstopped("f")) };
            (
                format!("WHERE {candidates}{} IN ({slots}) ORDER BY f.seq", crate::phases::sql("f")),
                phase_names.iter().map(|name| name as &dyn rusqlite::ToSql).collect(),
            )
        }
        Which::NotStopped => (format!("WHERE {} ORDER BY f.seq", crate::phases::not_stopped("f")), vec![]),
        Which::Page { after, limit, unsettled_at } => {
            let filter = unsettled_at.map(|now| format!(" AND {}", crate::phases::unsettled_sql("f", &format!("{now:.3}")))).unwrap_or_default();
            (format!("WHERE f.seq>?{filter} ORDER BY f.seq LIMIT ?"), vec![after, limit])
        }
        Which::MayHaveChanged { after_fleet, after_journal, now, carried } => {
            // One `rowid IN` of the candidates: as an `OR` of terms it read every fleet.
            let carried = if carried.is_empty() {
                String::new()
            } else {
                format!(" UNION SELECT value FROM json_each('[{}]')", carried.iter().map(i64::to_string).collect::<Vec<_>>().join(","))
            };
            (
                format!(
                    "WHERE f.rowid IN (SELECT seq FROM fleets WHERE seq>?1 UNION {} \
                     UNION SELECT x.rowid FROM project_changes p JOIN fleets x ON x.name=p.fleet WHERE p.seq>?2{carried}) ORDER BY f.seq",
                    crate::phases::maybe_active_rows(&format!("{now:.3}"))
                ),
                vec![after_fleet, after_journal],
            )
        }
    };
    let columns = COMPARED_COLUMNS.iter().map(|c| format!("f.{c}")).collect::<Vec<_>>().join(",")
        + if specs { ",(SELECT spec FROM fleet_documents d WHERE d.name=f.name) AS spec" } else { "" }
        + &format!(",{} AS phase", crate::phases::sql("f"));
    let sql = format!(
        "SELECT {columns},o.body AS control_document,o.applied_sequence AS control_applied,\
         f.intent AS intent_state,f.recovery AS recovery_state FROM fleets f \
         LEFT JOIN control_outbox o ON o.scope=f.name {clause}"
    );
    rows(db, &sql, rusqlite::params_from_iter(args), FleetRow::of)
}

/// A fleet on the console's index page: its row (its snapshot cut to the lifecycle fields
/// the page shows), the summary of its document, and what the page shows of the node.
#[derive(Clone, Debug, PartialEq)]
pub struct IndexRow {
    pub row: FleetRow,
    /// The summary of the fleet's document (JSON text).
    pub summary: String,
    /// The node's backend setting, as stored (JSON text).
    pub backend_config: Option<String>,
    pub maintenance: Option<bool>,
    /// The error of the fleet's newest failed start.
    pub start_error: Option<String>,
}

/// One page of the console's fleet index: the fleets created after `after`, at most
/// `limit`. One indexed keyset query.
pub fn index_page(db: &Database, after: i64, limit: i64) -> Result<Vec<IndexRow>> {
    let sql = format!(
        "SELECT f.seq,f.name,f.uid,f.generation,{} AS phase,f.active_seconds,f.created,f.workspace,f.error,\
         CASE WHEN o.scope IS NOT NULL THEN {} END AS control_document,\
         f.intent AS intent_state,\
         f.recovery AS recovery_state,s.summary,(SELECT value FROM settings WHERE key='backend') AS backend_config,\
         (SELECT json_extract(state,'$.maintenance') FROM intent_heads WHERE scope='node') AS maintenance,\
         (SELECT error FROM operations WHERE fleet=f.name AND kind='start' AND error IS NOT NULL \
         ORDER BY updated DESC LIMIT 1) AS start_error \
         FROM fleets f INDEXED BY fleets_console JOIN fleet_console_specs s ON s.seq=f.seq \
         LEFT JOIN control_outbox o INDEXED BY console_control ON o.scope=f.name \
         WHERE f.seq>? ORDER BY f.seq LIMIT ?",
        crate::phases::sql("f"),
        console_control("o.body")
    );
    rows(db, &sql, [after, limit], |r| {
        Ok(IndexRow {
            row: FleetRow::of(r)?,
            summary: r.get("summary")?,
            backend_config: r.get("backend_config")?,
            maintenance: r.get("maintenance")?,
            start_error: r.get("start_error")?,
        })
    })
}
