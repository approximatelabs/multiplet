//! A fleet's usage as reported (US-23): cumulative counters, exact, in seconds.
//!
//! 51200 ticks form a standard unit (1 reserved CPU or 2048 MiB). This is
//! resource normalization; pricing is handled outside the node. Counters are integer
//! nanoseconds and ticks in the fold; only this report converts to seconds.

use std::path::Path;

use num_bigint::BigInt;
use serde::{Deserialize, Serialize};

use crate::effects::schema::serde_bigint;
use crate::errors::Result;
use crate::execution_meter::{Meter, View};

pub const TICKS: i128 = 51200;

/// One fleet's usage report (the meter's view of its counter).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epoch: Option<String>,
    #[serde(with = "serde_bigint")]
    pub sequence: BigInt,
    pub quality: String,
    pub active_seconds: f64,
    pub agent_seconds: f64,
    pub unit_seconds: f64,
    pub unit_ticks: String,
    pub ticks_per_unit_second: i128,
    pub billable_seconds: f64,
    pub billable_agent_seconds: f64,
    pub billable_unit_ticks: String,
    pub billable_unit_seconds: f64,
    pub multiplet_seconds: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<f64>,
    pub running: bool,
}

/// The usage of a fleet that never ran: exact, nothing billable, no record yet.
pub fn zero() -> UsageView {
    UsageView {
        quality: "exact".into(),
        unit_ticks: "0".into(),
        billable_unit_ticks: "0".into(),
        ticks_per_unit_second: TICKS * 1_000_000,
        ..UsageView::default()
    }
}

/// The fleet's usage as reported to the control plane: billable seconds are agent time
/// only.
pub fn view(meter: &Meter, work: &Path, uid: Option<&str>) -> Result<Option<UsageView>> {
    let uid = uid.filter(|u| !u.is_empty());
    let Some(mut measured) = meter.view(work, View { uid, ..View::default() })? else {
        // A fleet nothing of which ever ran (stopped before its first start) has an
        // exact counter: zero, under the epoch its meter will open with, at sequence 0.
        // Without it the control plane would have no exact counter for its final usage record,
        // leaving billing holds open. Only proof of absence
        // reports it (never_metered): a log that cannot be read reports none.
        let Some(uid) = uid.filter(|_| meter.never_metered(work)) else { return Ok(None) };
        return Ok(Some(UsageView { epoch: Some(format!("u:{uid}")), ..zero() }));
    };
    measured.active_seconds = measured.billable_seconds;
    measured.agent_seconds = measured.billable_agent_seconds;
    measured.unit_ticks = measured.billable_unit_ticks.clone();
    measured.unit_seconds = measured.billable_unit_seconds;
    Ok(Some(measured))
}
