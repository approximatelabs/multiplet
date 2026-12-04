//! The node's metrics, rendered in the Prometheus text format (`GET /metrics` on the admin
//! port; docs/health.md). Every metric is declared below, once: its name, help and label
//! names. A value is updated where the thing it counts happens, never by scanning state.
//!
//! Label values come from bounded sets (phases, operation kinds, event kinds, outcomes,
//! API routes, the names fleets give their models): never a fleet or agent name. A metric keeps at most
//! [`MAX_SERIES`] label sets; any further one is counted under `other`.
//!
//! Values live in this process: `/metrics` shows what the node service did since it started.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::{LazyLock, Mutex};

/// Bucket upper bounds (seconds) of every histogram: 10 ms to 30 min.
pub const BUCKETS: [f64; 12] = [0.01, 0.05, 0.1, 0.5, 1.0, 5.0, 10.0, 30.0, 60.0, 300.0, 900.0, 1800.0];

/// The most label sets one metric keeps, `other` included.
pub const MAX_SERIES: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Type {
    Counter,
    Gauge,
    Histogram,
}

/// One metric: declared as a `static` here, updated from anywhere.
#[derive(Debug)]
pub struct Metric {
    pub name: &'static str,
    pub help: &'static str,
    pub kind: Type,
    pub labels: &'static [&'static str],
}

macro_rules! metrics {
    ($($id:ident: $kind:ident $name:literal [$($label:literal),*] $help:literal;)*) => {
        $(pub static $id: Metric = Metric { name: $name, help: $help, kind: Type::$kind, labels: &[$($label),*] };)*
        /// Every metric, in the order rendered.
        pub static ALL: &[&Metric] = &[$(&$id),*];
    };
}

metrics! {
    BUILD_INFO: Gauge "multiplet_build_info" ["version"] "The running release (always 1).";
    START_TIME: Gauge "multiplet_process_start_time_seconds" [] "When this node service started (Unix seconds).";
    FLEETS: Gauge "multiplet_fleets" ["phase"] "Fleets on this node by phase, as of the controller's last pass (stopped: as of the scrape).";
    FLEET_STAGE: Histogram "multiplet_fleet_stage_seconds" ["stage"] "Time from a fleet's previous lifecycle stage to this one (built, admitted, booted, first_model_call).";
    OPERATIONS: Counter "multiplet_operations_total" ["kind", "status"] "Lifecycle operations that ended (done) or failed an attempt (retry, failed), by kind.";
    OPERATION_SECONDS: Histogram "multiplet_operation_seconds" ["kind"] "Time from an operation's creation to its completion, by kind.";
    EVENTS: Counter "multiplet_events_total" ["kind"] "Fleet and node events recorded, by kind (vm.out_of_memory, incident.*, fleet.capacity_wait, ...).";
    MODEL_CALLS: Counter "multiplet_model_calls_total" ["outcome"] "Agents' model calls metered by this node service, ok or error.";
    MODEL_CALL_SECONDS: Histogram "multiplet_model_call_seconds" [] "Latency of agents' model calls metered by this node service.";
    MODEL_OUTPUT_TOKENS: Counter "multiplet_model_output_tokens_total" ["model"] "Output tokens of agents' model calls metered by this node service, by the fleet's model name.";
    API_REQUESTS: Histogram "multiplet_api_request_seconds" ["route"] "Node API requests served over the control-plane link, by route.";
    API_FAULTS: Counter "multiplet_api_faults_total" ["route"] "Node API requests that failed with an internal fault, by route.";
    UPKEEP_FAILURES: Counter "multiplet_upkeep_failures_total" ["task"] "Background upkeep passes that failed (image store, database retention).";
    WRITER_LOCK_SLOW: Counter "multiplet_writer_lock_slow_total" ["event"] "Database writer lock waits or holds over the slow threshold.";
    EFFECTS_QUARANTINED: Counter "multiplet_effects_log_quarantined_total" ["reason"] "Effects log bytes moved to a quarantine file (damaged line or torn tail).";
    IMAGE_STORE_BYTES: Gauge "multiplet_image_store_bytes" [] "Bytes in the image store at its last eviction pass.";
    IMAGE_STORE_LIMIT: Gauge "multiplet_image_store_limit_bytes" [] "The image store's budget.";
    IMAGE_STORE_FULL: Gauge "multiplet_image_store_full" [] "1 when the image store is over budget and every image in it is held.";
    DATABASE_BYTES: Gauge "multiplet_database_bytes" [] "Size of the node database file.";
    DATABASE_FREE: Gauge "multiplet_database_free_bytes" [] "Free pages in the node database file.";
    SLICE_MEMORY: Gauge "multiplet_vm_slice_memory_bytes" [] "Memory in use by the VM slice.";
    SLICE_MEMORY_MAX: Gauge "multiplet_vm_slice_memory_max_bytes" [] "The VM slice's memory cap.";
}

enum Value {
    Number(f64),
    Histogram { counts: [u64; BUCKETS.len()], sum: f64, count: u64 },
}

type Series = BTreeMap<Vec<String>, Value>;

static VALUES: LazyLock<Mutex<BTreeMap<&'static str, Series>>> = LazyLock::new(Mutex::default);

impl Metric {
    pub fn inc(&'static self, labels: &[&str]) {
        self.add(labels, 1.0)
    }

    pub fn add(&'static self, labels: &[&str], by: f64) {
        self.update(labels, |v| match v {
            Value::Number(n) => *n += by,
            Value::Histogram { .. } => {}
        })
    }

    pub fn set(&'static self, labels: &[&str], to: f64) {
        self.update(labels, |v| *v = Value::Number(to))
    }

    /// A counter's or gauge's current value (none before its first update).
    pub fn value(&'static self, labels: &[&str]) -> Option<f64> {
        let all = VALUES.lock().unwrap_or_else(|e| e.into_inner());
        let key: Vec<String> = labels.iter().map(|l| l.to_string()).collect();
        match all.get(self.name)?.get(&key)? {
            Value::Number(n) => Some(*n),
            Value::Histogram { .. } => None,
        }
    }

    pub fn observe(&'static self, labels: &[&str], seconds: f64) {
        self.update(labels, |v| {
            if let Value::Histogram { counts, sum, count } = v {
                if let Some(i) = BUCKETS.iter().position(|b| seconds <= *b) {
                    counts[i] += 1;
                }
                *sum += seconds;
                *count += 1;
            }
        })
    }

    fn update(&'static self, labels: &[&str], f: impl FnOnce(&mut Value)) {
        debug_assert_eq!(labels.len(), self.labels.len(), "{}: label values {labels:?}", self.name);
        let mut all = VALUES.lock().unwrap_or_else(|e| e.into_inner());
        let series = all.entry(self.name).or_default();
        let mut key: Vec<String> = labels.iter().map(|l| l.to_string()).collect();
        if !series.contains_key(&key) && series.len() + 1 >= MAX_SERIES {
            key = vec!["other".into(); labels.len()];
        }
        let fresh = || match self.kind {
            Type::Histogram => Value::Histogram { counts: [0; BUCKETS.len()], sum: 0.0, count: 0 },
            _ => Value::Number(0.0),
        };
        f(series.entry(key).or_insert_with(fresh))
    }
}

fn escape(value: &str) -> String {
    value.replace('\\', r"\\").replace('"', "\\\"").replace('\n', r"\n")
}

fn label_text(names: &[&str], values: &[String], extra: Option<(&str, &str)>) -> String {
    let pairs = names.iter().zip(values).map(|(n, v)| format!("{n}=\"{}\"", escape(v)));
    let pairs: Vec<String> = pairs.chain(extra.map(|(n, v)| format!("{n}=\"{v}\""))).collect();
    if pairs.is_empty() { String::new() } else { format!("{{{}}}", pairs.join(",")) }
}

/// Every metric with a value, in the Prometheus text exposition format (0.0.4).
pub fn render() -> String {
    static STARTED: LazyLock<f64> = LazyLock::new(crate::clock::wall_time);
    BUILD_INFO.set(&[env!("CARGO_PKG_VERSION")], 1.0);
    START_TIME.set(&[], *STARTED);
    let all = VALUES.lock().unwrap_or_else(|e| e.into_inner());
    let mut out = String::new();
    for metric in ALL {
        let Some(series) = all.get(metric.name) else { continue };
        let kind = match metric.kind { Type::Counter => "counter", Type::Gauge => "gauge", Type::Histogram => "histogram" };
        let _ = writeln!(out, "# HELP {} {}\n# TYPE {} {kind}", metric.name, metric.help, metric.name);
        for (labels, value) in series {
            match value {
                Value::Number(n) => {
                    let _ = writeln!(out, "{}{} {n}", metric.name, label_text(metric.labels, labels, None));
                }
                Value::Histogram { counts, sum, count } => {
                    let mut cumulative = 0;
                    for (bound, n) in BUCKETS.iter().zip(counts) {
                        cumulative += n;
                        let le = bound.to_string();
                        let _ = writeln!(out, "{}_bucket{} {cumulative}", metric.name, label_text(metric.labels, labels, Some(("le", &le))));
                    }
                    let _ = writeln!(out, "{}_bucket{} {count}", metric.name, label_text(metric.labels, labels, Some(("le", "+Inf"))));
                    let _ = writeln!(out, "{}_sum{} {sum}", metric.name, label_text(metric.labels, labels, None));
                    let _ = writeln!(out, "{}_count{} {count}", metric.name, label_text(metric.labels, labels, None));
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_counters_gauges_and_cumulative_histograms() {
        OPERATIONS.inc(&["start", "done"]);
        OPERATIONS.inc(&["start", "done"]);
        OPERATION_SECONDS.observe(&["start"], 0.2);
        OPERATION_SECONDS.observe(&["start"], 4000.0);
        let text = render();
        assert!(text.contains("# TYPE multiplet_operations_total counter\n"));
        assert!(text.contains("multiplet_operations_total{kind=\"start\",status=\"done\"} 2\n"));
        assert!(text.contains("multiplet_operation_seconds_bucket{kind=\"start\",le=\"0.1\"} 0\n"));
        assert!(text.contains("multiplet_operation_seconds_bucket{kind=\"start\",le=\"0.5\"} 1\n"));
        assert!(text.contains("multiplet_operation_seconds_bucket{kind=\"start\",le=\"1800\"} 1\n"));
        assert!(text.contains("multiplet_operation_seconds_bucket{kind=\"start\",le=\"+Inf\"} 2\n"));
        assert!(text.contains("multiplet_operation_seconds_count{kind=\"start\"} 2\n"));
        assert!(text.contains("multiplet_build_info{version="));
    }

    #[test]
    fn label_sets_are_bounded_and_escaped() {
        for i in 0..MAX_SERIES + 10 {
            API_FAULTS.inc(&[&format!("route-{i}")]);
        }
        let text = render();
        let series = text.lines().filter(|l| l.starts_with("multiplet_api_faults_total{")).count();
        assert_eq!(series, MAX_SERIES);
        assert!(text.contains("multiplet_api_faults_total{route=\"other\"} 11\n"));
        assert_eq!(escape("a \"b\"\n\\"), r#"a \"b\"\n\\"#);
    }
}
