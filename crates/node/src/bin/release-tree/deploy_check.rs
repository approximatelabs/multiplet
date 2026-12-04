//! Decide whether the installed state permits a switch. The caller runs as the database owner.
use super::{collect::runtimes, config::Result};
use nodecore::storage::Database;
use serde::Serialize;
use std::path::Path;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Drained,
    Live,
    FirstInstall,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeployCheckReport {
    pub running: usize,
}

fn check_database(db: &Database, version: i64, operator: &str, mode: Mode) -> Result<()> {
    // An interrupted first install may leave an empty SQLite file or empty schema.
    if mode == Mode::FirstInstall && matches!(version, 0 | nodecore::storage::VERSION) && db.holds_nothing(version == 0).map_err(|e| e.to_string())? {
        return Ok(());
    }
    if version != nodecore::storage::VERSION {
        return Err("this release requires the current Rust node schema".into());
    }
    // One canonical owner for hold state (Rule 4).
    let hold = node::hold::read_readonly(db)?;
    if hold.held {
        return Ok(());
    }
    Err(format!("hold admission before deployment: {operator} hold on").into())
}

pub fn check(app: &Path, control: &Path, mode: Mode) -> Result<DeployCheckReport> {
    let operator = format!(
        "{}/bin/multiplet-node --state {}",
        app.display(),
        control.display()
    );
    let db = control.join("control.sqlite");
    if db.try_exists()? {
        let (conn, version) = Database::read_only_with_version(&db).map_err(|e| e.to_string())?;
        check_database(&conn, version, &operator, mode)?;
    }
    let mut running = Vec::new();
    if control.try_exists()? {
        for (name, runtime) in runtimes(control)? {
            let work = runtime.parent().unwrap_or(&runtime);
            let held = resources::harness_record::read(work).map_err(|e| format!("{}: {e}", work.display()))?;
            if held.process.is_some_and(|process| process.alive()) {
                running.push(name);
            }
        }
    }
    if mode != Mode::Live && !running.is_empty() {
        return Err(format!(
            "stop fleet harnesses before deploying (running: {}): {operator} maintenance drains every fleet (a standalone node may also stop each); deploy once none is running",
            running.join(", ")
        )
        .into());
    }
    Ok(DeployCheckReport {
        running: running.len(),
    })
}

#[cfg(test)]
#[path = "../../../tests/support/deploy_check.rs"]
mod tests;
