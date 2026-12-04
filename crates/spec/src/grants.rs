//! Model-server grants, as a control plane sends them over the node link
//! (`POST /node/v1/admission`) and a node enforces them.
//!
//! A grant is a lease on part of a shared model server's budget: the node keeps it `hold_s`
//! after it arrived (at most [`SKEW_S`] after the control plane issued it), then lets it decay
//! toward its `floor`, half the excess every `half_life_s`. The control plane charges a grant
//! by the same curve, so both sides call [`Grant::effective`].

use crate::{Error, Result};
use serde::Serialize;
use serde_json::{Map, Value};

/// A grant's hold starts when it arrives, but never later than this after the control
/// plane issued it: a grant delivered late (a congested link) is not held longer than the
/// control plane, which starts its own clock 10 s after sending, assumes.
pub const SKEW_S: f64 = 5.0;

pub fn url(value: &Value) -> String {
    value.as_str().unwrap_or("").trim_end_matches('/').to_owned()
}

/// One admission/cache pair. Admission is a whole count; the share is a fraction.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Pair {
    pub admission: i64,
    #[serde(rename = "cacheShare")]
    pub cache_share: f64,
}

/// A stored grant. Field names are the file's names.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Grant {
    pub server: String,
    pub url: String,
    pub admission: i64,
    #[serde(rename = "cacheShare")]
    pub cache_share: f64,
    pub floor: Pair,
    pub total: Pair,
    pub seq: i64,
    pub issued_at: f64,
    pub hold_s: f64,
    pub half_life_s: f64,
    pub received_at: f64,
}

fn invalid() -> Error {
    Error::new("InvalidValue", "invalid grant")
}

fn number(value: Option<f64>, integer: bool, low: f64, high: Option<f64>) -> Result<f64> {
    let n = value.filter(|n| n.is_finite()).ok_or_else(|| Error::new("InvalidValue", "invalid grant number"))?;
    if n < low || high.is_some_and(|h| n > h) || (integer && n.fract() != 0.0) {
        return Err(Error::new("InvalidValue", "invalid grant number"));
    }
    Ok(n)
}

fn pair(obj: &Map<String, Value>, admission_high: Option<f64>, share_high: Option<f64>, admission_low: f64) -> Result<Pair> {
    if obj.len() != 2 || !obj.contains_key("admission") || !obj.contains_key("cacheShare") {
        return Err(invalid());
    }
    Ok(Pair {
        admission: number(obj["admission"].as_f64(), true, admission_low, admission_high)? as i64,
        cache_share: number(obj["cacheShare"].as_f64(), false, 0.0, share_high)?,
    })
}

fn round_digits(value: f64, digits: usize) -> f64 {
    if !value.is_finite() {
        return value;
    }
    format!("{value:.digits$}").parse().unwrap_or(value)
}

impl Grant {
    /// The on-disk object, or `invalid grant` when a field or a bound is wrong.
    /// Number checks run in file order so the first bad field still wins.
    pub fn parse(row: &Value) -> Result<Self> {
        let keys = ["server", "url", "admission", "cacheShare", "floor", "total", "seq", "issued_at", "hold_s", "half_life_s"];
        let obj = row.as_object()
            .filter(|o| o.len() == keys.len() + usize::from(o.contains_key("received_at")) && keys.iter().all(|k| o.contains_key(*k)))
            .ok_or_else(invalid)?;
        let floor = obj["floor"].as_object().ok_or_else(invalid)?;
        let total_row = obj["total"].as_object().ok_or_else(invalid)?;
        let total = pair(total_row, None, Some(1.0), 1.0)?;
        let seq = number(obj["seq"].as_f64(), true, 0.0, None)? as i64;
        let issued_at = number(obj["issued_at"].as_f64(), false, 0.0, None)?;
        let hold_s = number(obj["hold_s"].as_f64(), false, 0.0, None)?;
        let half_life_s = number(obj["half_life_s"].as_f64(), false, 1.0, None)?;
        let admission = number(obj["admission"].as_f64(), true, 1.0, Some(total.admission as f64))? as i64;
        let cache_share = number(obj["cacheShare"].as_f64(), false, 0.0, Some(total.cache_share))?;
        let floor = pair(floor, Some(admission as f64), Some(cache_share), 1.0)?;
        let url = url(&obj["url"]);
        if !url.starts_with("http://") && !url.starts_with("https://") {
            return Err(invalid());
        }
        let server = obj["server"].as_str().ok_or_else(invalid)?.to_owned();
        Ok(Grant {
            server,
            url,
            admission,
            cache_share,
            floor,
            total,
            seq,
            issued_at,
            hold_s,
            half_life_s,
            received_at: number(obj.get("received_at").ok_or_else(invalid)?.as_f64(), false, 0.0, None)?,
        })
    }

    /// The lease in force at `now`: full grant through `hold_s`, then exponential decay
    /// toward the floor. `admission` stays a whole count; `cacheShare` stays a fraction.
    pub fn effective(&self, now: f64) -> Result<Value> {
        let age = (now - self.received_at).max(0.0);
        let decay = |value: f64, floor: f64| -> f64 {
            if age <= self.hold_s {
                return value;
            }
            let power = (age - self.hold_s) / self.half_life_s;
            floor + (value - floor) * 0.5_f64.powf(power)
        };
        let admission = decay(self.admission as f64, self.floor.admission as f64);
        let limit = self.floor.admission.max((admission + 1e-9).floor() as i64);
        let state = if age <= self.hold_s {
            "granted"
        } else if limit <= self.floor.admission {
            "floor"
        } else {
            "decaying"
        };
        Ok(serde_json::json!({
            "server": self.server,
            "url": self.url,
            "admission": limit,
            "cacheShare": round_digits(decay(self.cache_share, self.floor.cache_share), 6),
            "state": state,
            "age_s": round_digits(age, 1),
            "seq": self.seq,
            "granted": {"admission": self.admission, "cacheShare": self.cache_share},
            "floor": self.floor,
            "total": self.total,
        }))
    }
}

pub fn effective(grant: &Value, now: f64) -> Result<Value> {
    Grant::parse(grant)?.effective(now)
}
