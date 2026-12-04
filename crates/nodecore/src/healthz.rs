//! `GET /healthz` (docs/health.md): whether this node's service can work and, if not,
//! why. The node gathers the checks in constant time (node/src/healthz.rs); this is their
//! answer. `200` while the node can serve (`ok`, or `degraded` with reasons), `503` when its
//! database cannot be read (`down`).
use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Info,
    Warning,
    Critical,
}

/// One reason the node is not fully well.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Reason {
    /// What was checked (`database`, `service.host`, `memory.reclaimer`,
    /// `model.unreachable`, `model.platform_refusal`, `config.refused`,
    /// `storage.image_store`, `effects_log.damaged`, `effects_log.torn_tail`; all but the
    /// first two keep the ids of the signals they replace).
    pub check: &'static str,
    /// Which one, when the check has several (a model, a provider profile).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    pub severity: Severity,
    pub detail: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Healthz {
    pub reasons: Vec<Reason>,
}

#[derive(Serialize)]
pub struct HealthzWire<'a> {
    pub service: &'static str,
    pub status: &'static str,
    #[serde(rename = "apiVersion")]
    pub api_version: &'static str,
    pub reasons: &'a [Reason],
}

impl Healthz {
    pub fn down(&self) -> bool {
        self.reasons.iter().any(|r| r.check == "database" && r.severity == Severity::Critical)
    }

    pub fn status(&self) -> &'static str {
        if self.down() {
            "down"
        } else if self.reasons.iter().any(|r| r.severity != Severity::Info) {
            "degraded"
        } else {
            "ok"
        }
    }

    pub fn http_status(&self) -> u16 {
        if self.down() { 503 } else { 200 }
    }

    pub fn wire(&self) -> HealthzWire<'_> {
        HealthzWire {
            service: "multiplet",
            status: self.status(),
            api_version: "fleet/v1alpha1",
            reasons: &self.reasons,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn reason(check: &'static str, severity: Severity) -> Reason {
        Reason { check, key: None, severity, detail: "why".into() }
    }

    #[test]
    fn only_the_database_takes_the_node_down() {
        assert_eq!((Healthz::default().status(), Healthz::default().http_status()), ("ok", 200));
        let degraded = Healthz { reasons: vec![reason("model.unreachable", Severity::Critical), reason("config.refused", Severity::Warning)] };
        assert_eq!((degraded.status(), degraded.http_status()), ("degraded", 200));
        let down = Healthz { reasons: vec![reason("database", Severity::Critical)] };
        assert_eq!((down.status(), down.http_status()), ("down", 503));
        assert_eq!(serde_json::to_value(down.wire()).unwrap()["reasons"][0], json!({"check": "database", "severity": "critical", "detail": "why"}));
    }
}
