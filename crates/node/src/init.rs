//! Initialize the existing controller state format for a native host.


use kernel::{Error, Result};
use nodecore::backends::Command;
use nodecore::storage::Store;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// What a platform file says that initialization reads.
#[derive(Deserialize)]
struct Platform {
    #[serde(rename = "hostRoot")]
    host_root: PathBuf,
    capacity: Value,
}

/// The outcome of `multiplet-node init`.
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum Initialized {
    /// `--if-needed` on a node that already has a backend.
    Already { state: PathBuf, initialized: bool },
    Done { state: PathBuf, capacity: Value, backend: &'static str, queue_hold: bool, config_import_errors: Vec<String> },
}

/// Bind the state directory to the host whose platform file is `platform` (its socket
/// must answer), with the node held until its operator releases it.
pub fn initialize(state: &Path, platform: &Path, if_needed: bool) -> Result<Initialized> {
    let platform = std::fs::canonicalize(platform).map_err(|e| Error::os(&e, Some(platform)))?;
    let text = kernel::fs::read_text(&platform)?;
    let config: Platform = serde_json::from_str(&text).map_err(|e| Error::control(format!("platform config: {e}")))?;
    let socket = config.host_root.join("control.sock");
    Command::new(&socket, Some(30.0)).advertised()?;

    let backend = json!({"kind": "command", "platform": platform});
    let store = Store::create(state)?;
    let initialized = store.locked(|| store.connect(|db| {
        if if_needed && ::store::settings::text(db, "backend")?.is_some() {
            return Ok(false);
        }
        if ::store::fleets::count(db)? > 0 {
            return Err(Error::control("initialization cannot reconfigure a state directory containing fleets").into());
        }
        for (name, value) in [("capacity", &config.capacity), ("backend", &backend)] {
            ::store::settings::set_text(db, name, &kernel::json::canonical_text(value)?)?;
        }
        nodecore::intents::record_node(db, &[nodecore::intents::Intent::Hold { enabled: true }], kernel::clock::wall_time(), None)?;
        Ok(true)
    }))?;
    if !initialized {
        return Ok(Initialized::Already { state: store.root.clone(), initialized: false });
    }
    // The platform file's tunables move into the config store; a bad one is reported, not fatal.
    let platform_json = serde_json::from_str(&text).map_err(|e| Error::control(format!("platform config: {e}")))?;
    let import = multiplet_config::store::Store::of_node(&store.root)
        .import(&platform_json, &platform.to_string_lossy(), false)
        .map_err(|e| Error::control(format!("config store: {e}")))?;
    Ok(Initialized::Done { state: store.root.clone(), capacity: config.capacity, backend: "command", queue_hold: true,
                           config_import_errors: import.messages().map(str::to_owned).collect() })
}
