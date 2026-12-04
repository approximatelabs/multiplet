//! What the reclaimer keeps: per VM (``vms/<id>/memory.json``, ``VmState``) and per node
//! (``memreclaim/state.json``, ``Pressure``). Field names are the files' keys; a field an
//! older release wrote and nothing reads now is ignored, and one added later reads as
//! absent from an older file.

use serde::{Deserialize, Serialize};
use serde_json::Value;

fn is_zero(n: &i64) -> bool {
    *n == 0
}

fn no_amount(n: &f64) -> bool {
    *n == 0.0
}

/// A reclaim in flight: the balloon target it set, when, and what the VM held then.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pending {
    pub at: f64,
    #[serde(deserialize_with = "kernel::lenient::int")]
    pub target: i64,
    #[serde(default)]
    pub resident_before: Option<f64>,
    #[serde(default, deserialize_with = "kernel::lenient::opt_int")]
    pub balloon_before: Option<i64>,
    #[serde(default)]
    pub cause: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LastError {
    pub key: String,
    pub at: f64,
    #[serde(default, deserialize_with = "kernel::lenient::int_or_zero")]
    pub repeats: i64,
}

/// The accounting sample (Reclaimer.account), every ~15 s per VM.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Observed {
    pub at: f64,
    #[serde(default)]
    pub resident_mib: Option<f64>,
    #[serde(default, deserialize_with = "kernel::lenient::opt_int")]
    pub balloon_target_mib: Option<i64>,
    #[serde(default, deserialize_with = "kernel::lenient::opt_int")]
    pub balloon_actual_mib: Option<i64>,
    #[serde(default)]
    pub guest_available_mib: Option<f64>,
}

/// One VM's reclaim state.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VmState {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending: Option<Pending>,
    /// This process runs the VM's restart: never persisted.
    #[serde(skip)]
    pub preempting: bool,
    /// The balloon target last set, for a pass whose statistics read fails.
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "kernel::lenient::opt_int")]
    pub balloon_target_mib: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "kernel::lenient::opt_int")]
    pub guest_oom_seen: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<LastError>,
    /// Memory kills (restarts at the guarantee).
    #[serde(skip_serializing_if = "is_zero", deserialize_with = "kernel::lenient::int_or_zero")]
    pub preemptions: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preempted_at: Option<f64>,
    #[serde(skip_serializing_if = "is_zero", deserialize_with = "kernel::lenient::int_or_zero")]
    pub reclaims: i64,
    #[serde(skip_serializing_if = "no_amount", deserialize_with = "kernel::lenient::or_default")]
    pub reclaimed_mib_total: f64,
    #[serde(skip_serializing_if = "no_amount", deserialize_with = "kernel::lenient::or_default")]
    pub burst_mib_s: f64,
    #[serde(skip_serializing_if = "no_amount", deserialize_with = "kernel::lenient::or_default")]
    pub ballooned_mib_s: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed: Option<Observed>,
    /// The VMM the state is about (its process identity).
    #[serde(default)]
    pub vmm: Option<kernel::process::Identity>,
}

impl VmState {
    /// Another VMM runs now (a restart): a reclaim asked of the previous one is dropped;
    /// counters, kills and the last balloon target stay.
    pub fn for_vmm(self, identity: Option<&kernel::process::Identity>) -> VmState {
        if self.vmm.as_ref() == identity {
            return self;
        }
        VmState { pending: None, guest_oom_seen: None, ..self }
    }

    /// Killed often enough to stay at its guarantee.
    pub fn held(&self, restart_limit: i64) -> bool {
        self.preemptions >= restart_limit
    }
}

/// What the last pass found, for people and for health (``at``).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Pressure {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<f64>,
    /// MiB the host was short of, and what it was short of (``notices::CAUSES``).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short_mib: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cause: Option<String>,
    /// Pool MiB waiting fleets were owed, and what lending could grant.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owed_mib: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lend_mib: Option<f64>,
    /// The pass's host summary.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<Value>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file an older release wrote (whole numbers as floats, nulls, a squeeze and a
    /// tier) keeps what this one reads.
    #[test]
    fn an_older_file_keeps_its_pending_step_and_counters() {
        let text = r#"{"squeeze":{"at":10.0,"target":512.0,"keep":null},
            "pending":{"tier":2.0,"at":11.5,"target":768.0,"balloon_before":null},
            "last_error":{"key":"k","at":1.0,"repeats":null},
            "observed":{"at":3.0,"balloon_target_mib":512.0,"balloon_actual_mib":null},
            "balloon_target_mib":512.0,"stats_failures":null,"guest_oom_seen":3.0,"deflate_from_mib":null,
            "preemptions":2.0,"reclaims":null,"reclaimed_mib_total":null,"burst_mib_s":12,"ballooned_mib_s":null,"vmm":{"pid":7}}"#;
        let state: VmState = serde_json::from_str(text).unwrap();
        let pending = state.pending.as_ref().unwrap();
        assert_eq!((pending.target, pending.balloon_before), (768, None));
        assert_eq!(state.last_error.as_ref().unwrap().repeats, 0);
        assert_eq!(state.observed.as_ref().unwrap().balloon_target_mib, Some(512));
        assert_eq!((state.balloon_target_mib, state.guest_oom_seen, state.preemptions, state.reclaims), (Some(512), Some(3), 2, 0));
        assert_eq!((state.burst_mib_s, state.ballooned_mib_s), (12.0, 0.0));
        assert!(state.held(1) && state.held(2) && !state.held(3));
    }

    #[test]
    fn a_fraction_is_still_refused() {
        assert!(serde_json::from_str::<VmState>(r#"{"pending":{"at":1.0,"target":512.5}}"#).is_err());
    }

    #[test]
    fn a_new_vmm_drops_the_reclaim_asked_of_the_old_one() {
        let pid = |pid| kernel::process::Identity { pid, start_ticks: "1".into(), boot_id: None };
        let state = VmState {
            pending: Some(Pending { at: 1.0, target: 512, resident_before: None, balloon_before: None, cause: None }),
            preemptions: 1,
            vmm: Some(pid(7)),
            ..VmState::default()
        };
        let same = state.clone().for_vmm(Some(&pid(7)));
        assert!(same.pending.is_some());
        let next = state.for_vmm(Some(&pid(8)));
        assert_eq!((next.pending, next.preemptions), (None, 1));
    }
}

#[test]
fn saved_pressure_keeps_partial_and_unknown_host_fields() {
    use serde_json::json;
    for host in [json!({"available_mib":"unknown","legacy":47}), json!({"available_mib":null}),
        json!({"available_mib":100.0,"extra":1}), json!(["offline"])] {
        let input = json!({"at":5.0,"host":host});
        let pressure: Pressure = serde_json::from_value(input.clone()).unwrap();
        assert_eq!(serde_json::to_value(pressure).unwrap(), input);
    }
}
