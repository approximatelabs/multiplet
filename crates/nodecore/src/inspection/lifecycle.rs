//! Durable lifecycle progress and timings. A started phase counts only once it completes.

use hostbase::records::StopProgress;
use kernel::{Kind, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    path::Path,
};

use store::operations::{Operation, OperationStatus};

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Running,
    Failed,
    Complete,
    Incomplete,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TimingKind {
    Start,
    ColdStop,
    Build,
}

#[derive(Deserialize, Serialize)]
pub struct Measurement {
    operation_id: String,
    pub started_at: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<TimingKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    finished_at: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<Status>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stage: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_completed_stage: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stage_started_at: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    attempt: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    attempts: Vec<Measurement>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    stage_order: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    seconds_cumulative: BTreeMap<String, Option<f64>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    seconds_by_stage: BTreeMap<String, Option<f64>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    steps: BTreeMap<String, f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    harness_seconds: Option<f64>,
    pub total_seconds: Option<f64>,
    pub error: Option<String>,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ProgressRecord {
    Stop(StopProgress),
    Start(Measurement),
}

#[derive(Serialize)]
#[serde(transparent)]
pub struct Progress(ProgressRecord);

#[derive(Serialize)]
pub struct Timing {
    #[serde(flatten)]
    pub measurement: Measurement,
    operation_status: Option<OperationStatus>,
    pub phases: Vec<Phase>,
    pub elapsed_seconds: Option<f64>,
}

#[derive(Serialize)]
pub struct Phase {
    name: String,
    seconds: f64,
}

// A partially written or unreadable diagnostic does not prevent inspecting a fleet.
fn read<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match kernel::fs::read(path) {
        Err(e) if matches!(e.kind, Kind::Io | Kind::Invalid) => Ok(None),
        result => result,
    }
}

pub fn lifecycle_progress(work: &Path, operations: &[Operation]) -> Result<Option<Progress>> {
    let active: HashSet<_> = operations
        .iter()
        .filter(|op| {
            !matches!(
                op.status,
                OperationStatus::Done | OperationStatus::Superseded
            )
        })
        .map(|op| op.id.as_str())
        .collect();
    let runtime = work.join("runtime");
    if let Some(stop) = read::<StopProgress>(&runtime.join("stop-progress.json"))?
        .filter(|r| active.contains(r.operation_id.as_str()))
    {
        return Ok(Some(Progress(ProgressRecord::Stop(stop))));
    }
    let mut starts = active.iter().map(|id| read::<Measurement>(&runtime.join("lifecycle").join(format!("{id}-start.json"))));
    Ok(starts.find_map(Result::transpose).transpose()?
        .map(|mut record| {
            record.kind = None;
            Progress(ProgressRecord::Start(record))
        }))
}

fn seconds(value: Option<f64>) -> Option<f64> {
    value.filter(|n| n.is_finite() && *n >= 0.0)
}

impl Measurement {
    fn phases(&self, kind: TimingKind) -> Vec<Phase> {
        let cumulative = |name: &str| seconds(self.seconds_cumulative.get(name).copied().flatten());
        let mut phases = Vec::new();
        if kind == TimingKind::Start {
            let mut seen = HashSet::new();
            let mut previous = Some(0.0);
            for name in &self.stage_order {
                if !seen.insert(name) {
                    return Vec::new();
                }
                let end = cumulative(name);
                if let (Some(start), Some(end)) = (previous, end) {
                    if end >= start {
                        phases.push(Phase {
                            name: name.clone(),
                            seconds: end - start,
                        });
                    }
                }
                previous = end;
            }
        } else {
            for (name, time) in &self.seconds_by_stage {
                if let Some(seconds) = seconds(*time) {
                    phases.push(Phase {
                        name: name.clone(),
                        seconds,
                    });
                }
            }
            phases.sort_by(|a, b| {
                cumulative(&a.name)
                    .unwrap_or(f64::INFINITY)
                    .total_cmp(&cumulative(&b.name).unwrap_or(f64::INFINITY))
            });
        }
        phases
    }

    fn summarize(mut self, kind: TimingKind, operation: Option<&Operation>) -> Timing {
        let operation_status = operation.map(|op| &op.status);
        let complete = match kind {
            TimingKind::Start => self.last_completed_stage.as_deref() == Some("complete"),
            _ => self.status == Some(Status::Complete),
        };
        let total = seconds(self.total_seconds);
        let status = if self.status == Some(Status::Failed)
            || operation_status == Some(&OperationStatus::Failed)
        {
            Status::Failed
        } else if complete
            && total.is_some()
            && self.finished_at.is_some_and(|t| t >= self.started_at)
        {
            Status::Complete
        } else {
            Status::Incomplete
        };
        let phases = self.phases(kind);
        let elapsed_seconds = total.or_else(|| {
            self.seconds_cumulative
                .values()
                .filter_map(|n| seconds(*n))
                .reduce(f64::max)
        });
        self.kind = Some(kind);
        self.status = Some(status);
        self.total_seconds = (status == Status::Complete).then_some(total).flatten();
        if self.error.as_ref().is_none_or(String::is_empty) {
            self.error = operation.and_then(|op| op.error.clone());
        }
        Timing {
            measurement: self,
            operation_status: operation_status.map(|s| match s {
                OperationStatus::Unknown(_) => OperationStatus::Unknown("unknown".into()),
                known => known.clone(),
            }),
            phases,
            elapsed_seconds,
        }
    }
}

pub fn lifecycle_timings(work: &Path, operations: &[Operation]) -> Result<Vec<Timing>> {
    let ops: HashMap<_, _> = operations.iter().map(|op| (op.id.as_str(), op)).collect();
    let mut records = Vec::new();
    for entry in fs::read_dir(work.join("runtime/lifecycle"))
        .into_iter()
        .flatten()
        .flatten()
    {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some((id, kind)) = [
            ("-start.json", TimingKind::Start),
            ("-stop.json", TimingKind::ColdStop),
            ("-build.json", TimingKind::Build),
        ]
        .into_iter()
        .find_map(|(suffix, kind)| name.strip_suffix(suffix).map(|id| (id, kind))) else {
            continue;
        };
        let Some(record) = read::<Measurement>(&entry.path())? else {
            continue;
        };
        if record.operation_id == id && seconds(Some(record.started_at)).is_some() {
            records.push(record.summarize(kind, ops.get(id).copied()));
        }
    }
    records.sort_by(|a, b| {
        b.measurement
            .started_at
            .total_cmp(&a.measurement.started_at)
            .then_with(|| b.measurement.operation_id.cmp(&a.measurement.operation_id))
    });
    records.truncate(20);
    Ok(records)
}
