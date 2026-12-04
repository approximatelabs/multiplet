//! Single canonical owner for reading, acquiring, and conditionally releasing node admission hold state.
//!
//! Both `multiplet-node` and `release-tree` read hold state through this module so
//! `install.sh`, `deploy_check`, and the controller always agree on the same record.
use nodecore::storage::{Database, Store};
use serde::{Deserialize, Serialize};
use std::{
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoldState {
    /// True when admission is held (either operator hold or maintenance).
    pub held: bool,
    pub operator_hold: bool,
    pub maintenance: bool,
    /// Monotonic token covering both the node intent fold sequence and the latest
    /// `queue.hold` event sequence. Any explicit operator `hold on`/`off` or
    /// `maintenance` command advances this token.
    pub token: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcquireOutcome {
    /// True only when this call transitioned admission from unheld to held.
    pub acquired: bool,
    pub held: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseOutcome {
    pub released: bool,
    pub held: bool,
    pub token: String,
}

/// Read hold state from an open database without changing it.
pub fn read_readonly(db: &Database) -> Result<HoldState, String> {
    let recorded = ::store::hold::recorded(db).map_err(|e| e.to_string())?;
    let intent = match recorded.head {
        Some(json) => controller::orchestration::intents::decode(&json).map_err(|e| e.to_string())?,
        None => controller::orchestration::intents::NodeIntent::default(),
    };
    Ok(HoldState {
        held: intent.queue_held(),
        operator_hold: intent.hold,
        maintenance: intent.maintenance,
        token: format!("{}:{}", intent.seq, recorded.event_seq),
    })
}

/// Open `<control>/control.sqlite` read-only (retrying transient WAL close locks) and read hold state.
pub fn read_state_dir(control: &Path) -> Result<HoldState, String> {
    let path = control.join("control.sqlite");
    let (db, _) = Database::read_only_with_version(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    read_readonly(&db)
}

fn unix_now() -> Result<f64, String> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .map_err(|e| e.to_string())
}

fn record_hold_change(
    db: &nodecore::storage::Database,
    enabled: bool,
    now: f64,
) -> driver::errors::Result<HoldState> {
    controller::orchestration::intents::record_node(db, &[controller::orchestration::intents::Intent::Hold { enabled }], now, None)?;
    ::store::events::append(db, None, "queue.hold", &serde_json::json!({ "enabled": enabled }), now)?;
    read_readonly(db).map_err(driver::errors::Error::control)
}

/// Atomically acquire an admission hold ONLY if admission is currently unheld,
/// returning the resulting token in the same locked transaction.
/// If admission is already held (operator hold or maintenance), leaves the database
/// untouched and returns `acquired: false, token: None`.
pub fn acquire_if_unheld(control: &Path) -> Result<AcquireOutcome, String> {
    let store = Store::open(control).map_err(|e| e.to_string())?;
    let now = unix_now()?;
    store
        .locked(|| {
            store.connect(|db| {
                let current =
                    read_readonly(db).map_err(driver::errors::Error::control)?;
                if current.held {
                    return Ok(AcquireOutcome {
                        acquired: false,
                        held: true,
                        token: None,
                    });
                }
                let after = record_hold_change(db, true, now)?;
                Ok(AcquireOutcome {
                    acquired: true,
                    held: after.held,
                    token: Some(after.token),
                })
            })
        })
        .map_err(|e| e.to_string())
}

/// Atomically release the operator hold ONLY if no other hold/maintenance command ran
/// since `expected_token` was observed. Never clears an operator hold it did not set.
pub fn release_if_unchanged(control: &Path, expected_token: &str) -> Result<ReleaseOutcome, String> {
    let store = Store::open(control).map_err(|e| e.to_string())?;
    let now = unix_now()?;
    let expected = expected_token.to_owned();
    store
        .locked(|| {
            store.connect(|db| {
                let current =
                    read_readonly(db).map_err(driver::errors::Error::control)?;
                if current.token != expected || current.maintenance || !current.operator_hold {
                    return Ok(ReleaseOutcome {
                        released: false,
                        held: current.held,
                        token: current.token,
                    });
                }
                let after = record_hold_change(db, false, now)?;
                Ok(ReleaseOutcome {
                    released: true,
                    held: after.held,
                    token: after.token,
                })
            })
        })
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::NodeEnv;

    fn init_db(dir: &Path) {
        let store = Store::new(dir, controller::orchestration::intents::SCHEMA).unwrap();
        store
            .locked(|| {
                store.connect(|db| {
                    controller::orchestration::intents::record_node(db, &[controller::orchestration::intents::Intent::Hold { enabled: true }], 1.0, None)?;
                    Ok(())
                })
            })
            .unwrap();
    }

    #[test]
    fn release_if_unchanged_clears_own_hold_and_preserves_operator_hold() {
        let tmp = tempfile::tempdir().unwrap();
        init_db(tmp.path());

        // Initial hold from init: token is unchanged, so release_if_unchanged clears it.
        let initial = read_state_dir(tmp.path()).unwrap();
        assert!(initial.held);
        let outcome = release_if_unchanged(tmp.path(), &initial.token).unwrap();
        assert!(outcome.released);
        assert!(!outcome.held);

        // Installer atomically acquires hold and receives its own token.
        let acquired = acquire_if_unheld(tmp.path()).unwrap();
        assert!(acquired.acquired);
        assert!(acquired.held);
        let token = acquired.token.expect("acquired hold must return token");

        // Second acquire while held must NOT adopt or mutate the existing hold.
        let second = acquire_if_unheld(tmp.path()).unwrap();
        assert!(!second.acquired);
        assert!(second.held);
        assert!(second.token.is_none());
        assert_eq!(read_state_dir(tmp.path()).unwrap().token, token);

        // Operator explicitly issues `hold on` while installer is running!
        let env = NodeEnv::open(tmp.path()).unwrap();
        let ctrl = crate::env::controller(env);
        let on = serde_json::json!({"enabled": true});
        ctrl.command("hold", Some(&on), Some("local"))
            .unwrap();
        let after_operator = read_state_dir(tmp.path()).unwrap();
        assert_ne!(after_operator.token, token);

        // Installer's EXIT trap must NOT clear the operator's hold!
        let outcome = release_if_unchanged(tmp.path(), &token).unwrap();
        assert!(!outcome.released);
        assert!(outcome.held);
        assert!(read_state_dir(tmp.path()).unwrap().held);
    }

    #[test]
    fn acquire_if_unheld_does_not_touch_existing_operator_hold_or_maintenance() {
        let tmp = tempfile::tempdir().unwrap();
        init_db(tmp.path());

        // Existing hold: acquire_if_unheld refuses to adopt it.
        let before = read_state_dir(tmp.path()).unwrap();
        let res = acquire_if_unheld(tmp.path()).unwrap();
        assert!(!res.acquired);
        assert!(res.held);
        assert!(res.token.is_none());
        assert_eq!(read_state_dir(tmp.path()).unwrap(), before);

        // Clear hold, then acquire and release cleanly.
        assert!(release_if_unchanged(tmp.path(), &before.token).unwrap().released);
        let res = acquire_if_unheld(tmp.path()).unwrap();
        assert!(res.acquired);
        let tok = res.token.unwrap();
        let released = release_if_unchanged(tmp.path(), &tok).unwrap();
        assert!(released.released);
        assert!(!released.held);
    }
}
