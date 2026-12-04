//! Hosted provider evidence and the controller's incident records.

use crate::{Error, Result, Value};
use nodecore::failures::Routes;
use serde::Serialize;
pub use driver::refusals::{fact, reason, unknown_route, Refusal, ALERTED, INCIDENT};

pub(crate) struct PlatformRefusal {
    pub profile: String,
    pub refusal: Refusal,
    pub agents: Vec<String>,
}

impl<E> crate::Controller<E> {
    /// Mark unused provider answers and expire them after the grace period.
    pub(crate) fn expire_unused(&self, fleets: &[crate::fleet::Fleet], now: f64) -> Result<()> {
        let active = self.connect(|db| Ok(::store::providers::open(db)?))?;
        if active.is_empty() {
            return Ok(());
        }
        let mut used = std::collections::BTreeSet::new();
        for fleet in fleets {
            use crate::fleet::Phase;
            if !matches!(fleet.phase, Phase::Running | Phase::Starting | Phase::Stopping) {
                continue;
            }
            let routes: Routes = crate::values::from_value(fleet.body())?;
            used.extend(routes.routes().into_iter().filter_map(|(_, profile)| {
                (!routes.is_customer(profile)).then(|| profile.to_owned())
            }));
        }
        use ::store::providers::Use;
        self.connect(|db| {
            for incident in active {
                let seen = match (used.contains(&incident.profile), incident.unused) {
                    (true, Some(since)) => Use::Again { since },
                    (false, None) => Use::Stopped { now },
                    (false, Some(since)) if now - since >= multiplet_config::get().controller.provider_refusal_clear_s => Use::Expired { since, now },
                    _ => continue,
                };
                ::store::providers::record_use(db, &incident.profile, seen)?;
            }
            Ok(())
        })
    }
}

/// Classify a start's per-agent provider refusal facts.
pub(crate) fn from_driver(error: Error, spec: &Value) -> Result<(Error, Vec<PlatformRefusal>)> {
    if error.class == "Refused" {
        return Ok((error, Vec::new()));
    }
    let raw = error.text.strip_prefix("driver error: ").unwrap_or(&error.text);
    let prefix = "the agent runtime exited with status 1 during its start:";
    let facts = raw.strip_prefix(prefix).map_or_else(Vec::new, |tail| driver::refusals::launch_facts(tail, fact));
    if facts.is_empty() {
        return Ok((error, Vec::new()));
    }
    let spec: Routes = crate::values::from_value(spec)?;
    let routes = spec.routes();
    let mut all_customer = true;
    let mut platform: Vec<PlatformRefusal> = Vec::new();
    for (agent, refusal) in &facts {
        let Some((_, profile)) = routes.iter().find(|(id, _)| *id == agent) else {
            all_customer = false;
            continue;
        };
        if spec.is_customer(profile) {
            continue;
        }
        all_customer = false;
        if let Some(group) = platform.iter_mut().find(|group| group.profile == *profile) {
            group.agents.push(agent.clone());
        } else {
            platform.push(PlatformRefusal {
                profile: (*profile).to_owned(), refusal: refusal.clone(), agents: vec![agent.clone()],
            });
        }
    }
    let message = match platform.first() {
        Some(group) => reason(&group.refusal, Some(false)),
        None => reason(&facts[0].1, all_customer.then_some(true)),
    };
    let error = Error::class("Refused", crate::errkind::ErrorKind::Control, format!("model_provider: {message}"));
    Ok((error, platform))
}

#[test]
fn only_platform_agents_enter_a_provider_incident() {
    let spec: serde_json::Value = serde_json::from_str(r#"{
        "model":{"profile":"platform"},
        "agents":[{"id":"one"},{"id":"two","model":"customer"},{"id":"three"}],
        "endpoints":{"customer":{}}
    }"#).unwrap();
    let spec = crate::values::to_value(&spec).unwrap();
    let error = Error::control("the agent runtime exited with status 1 during its start:\none: loop_error: chat HTTP 403 denied\ntwo: loop_error: chat HTTP 402 blocked\nthree: loop_error: chat HTTP 404 model not found");
    let (error, platform) = from_driver(error, &spec).unwrap();
    assert_eq!(error.class, "Refused");
    assert_eq!(platform.len(), 1);
    assert_eq!(platform[0].profile, "platform");
    assert_eq!(platform[0].refusal.status, 403);
    assert_eq!(platform[0].agents, ["one", "three"]);
}

#[derive(Serialize)]
struct Incident<'a> {
    severity: &'static str,
    profile: &'a str,
    status: i64,
    detail: &'static str,
}

/// Record a provider's refusal of `profile` and the fleet's agents it affected; open the
/// profile's incident unless it is open or was cleared too recently
/// (`controller.provider_incident_reopen_s`). In the caller's write transaction. True when
/// it opened.
pub(crate) fn refused<'a>(
    db: &nodecore::storage::Database, profile: &str, status: i64, fleet: &str, agents: impl IntoIterator<Item = &'a str>, at: f64, now: f64,
) -> kernel::Result<bool> {
    let agents: Vec<&str> = agents.into_iter().collect();
    let detail = driver::refusals::detail(status).unwrap_or("");
    ::store::providers::record_refusal(
        db,
        &::store::providers::Refusal { profile, status, fleet, agents: &agents, at },
        now,
        multiplet_config::get().controller.provider_incident_reopen_s,
        (INCIDENT, &Incident { severity: "critical", profile, status, detail }),
    )
}

#[test]
fn a_platform_profile_returning_to_use_resets_its_expiry() {
    let dir = tempfile::tempdir().unwrap();
    let store = nodecore::storage::Store::new(dir.path(), crate::orchestration::intents::SCHEMA).unwrap();
    let c = crate::Controller::new(store, ());
    assert!(c.connect(|db| Ok(refused(db, "p", 403, "fleet", ["one"], 1.0, 1.0)?)).unwrap());
    let fleet: crate::fleet::Fleet = serde_json::from_value(serde_json::json!({
        "name":"f","uid":"u","generation":1,"phase":"running",
        "spec":{"spec":{"model":{"profile":"p"},"agents":[{"id":"one"}]}}
    })).unwrap();
    let status = || c.connect(|db| Ok(db.connection().query_row("SELECT status FROM provider_answers WHERE profile='p'", [], |r| {
        r.get::<_, Option<i64>>(0)
    }).unwrap())).unwrap();
    c.expire_unused(&[], 10.0).unwrap();
    c.expire_unused(&[fleet], 100.0).unwrap();
    c.expire_unused(&[], 200.0).unwrap();
    c.expire_unused(&[], 499.0).unwrap();
    assert_eq!(status(), Some(403));
    c.expire_unused(&[], 500.0).unwrap();
    assert_eq!(status(), None);
}

/// The agents a provider refusal affected are recorded under the fleet's uid. A fleet's
/// erasure names those rows as the fleet's (and its check finds one left), though the fleet
/// is erased by its name; another fleet's rows are not touched.
#[test]
fn the_agents_a_refusal_affected_are_among_the_rows_a_fleets_erasure_removes() {
    let dir = tempfile::tempdir().unwrap();
    let store = nodecore::storage::Store::new(dir.path(), crate::orchestration::intents::SCHEMA).unwrap();
    let affected = |db: &nodecore::storage::Database| -> Vec<String> {
        let mut statement = db.connection().prepare("SELECT fleet||'/'||agent FROM provider_affected ORDER BY 1").unwrap();
        let rows = statement.query_map([], |r| r.get::<_, String>(0)).unwrap();
        rows.map(|row| row.unwrap()).collect()
    };
    store
        .connect(|db| {
            assert!(refused(db, "p", 403, "uid-of-a", ["amy", "zed"], 1.0, 1.0)?);
            refused(db, "p", 403, "uid-of-b", ["bob"], 2.0, 2.0)?;
            assert_eq!(affected(db), ["uid-of-a/amy", "uid-of-a/zed", "uid-of-b/bob"]);
            Ok(())
        })
        .unwrap();
    let owned = ::store::erasure::owned("name-of-a", "uid-of-a");
    let of_table: Vec<_> = owned.iter().filter(|rows| rows.table() == "provider_affected").collect();
    assert_eq!(of_table.len(), 1);
    for rows in of_table {
        ::store::erasure::erase(&store, rows).unwrap();
    }
    store
        .connect(|db| {
            assert_eq!(affected(db), ["uid-of-b/bob"], "the erased fleet's agents are gone, the other fleet's stay");
            Ok(())
        })
        .unwrap();
}
