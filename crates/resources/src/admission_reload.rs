//! Update a live endpoint's cap and verify the first pass of its replacement daemon.
use multiplet_kernel::{fs as kfs, clock::wall_time};
use crate::{
    admission,
    system, Error, Result,
};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

/// Run the target release's actual daemon on an empty registry before touching a live endpoint.
/// This also works when rolling back to an older resource-io without the reload command.
fn check_worker(worker: &Path, control: &Value) -> Result<()> {
    let scratch = tempfile::tempdir()?;
    // No endpoint, but the node's config store, which the daemon starts on.
    kfs::atomic_json(&scratch.path().join("registry.json"), &json!({"control_root": control}))?;
    let result = Command::new("timeout")
        .arg("10")
        .arg(worker)
        .arg("admission")
        .arg(scratch.path())
        .output()?;
    if !result.status.success()
        || kfs::read::<serde_json::Value>(&scratch.path().join("state.json"))?
            .is_none_or(|state| state["idle"] != true)
    {
        return Err(Error::control(format!(
            "{} failed the admission startup check: {}",
            worker.display(),
            String::from_utf8_lossy(&result.stderr).trim()
        )));
    }
    Ok(())
}

fn update(root: &Path, config: &Value, worker: &Path, apply: bool) -> Result<Option<(f64, Value)>> {
    let mut registry = kfs::read::<serde_json::Value>(&root.join("registry.json"))?
        .ok_or_else(|| Error::control("missing admission registry"))?;
    let chosen = admission::cap(config, registry.get("url"))?;
    let process = kfs::read::<serde_json::Value>(&root.join("process.json"))?;
    let alive = system::alive(process.as_ref());
    let line = serde_json::to_string(&json!({
        "root": root,
        "old": admission::registry_cap(&registry)?,
        "new": chosen,
        "daemon": process,
        "daemon_alive": alive,
    }))
    .map_err(|e| Error::control(e.to_string()))?;
    admission::stdout_line(&line)?;
    if !apply {
        return Ok(None);
    }

    let members = admission::live_members(
        registry.get("members").unwrap_or(&json!({})),
        wall_time(),
    )?;
    let record = registry
        .as_object_mut()
        .ok_or_else(|| Error::control("invalid admission registry"))?;
    record.insert("cap".into(), chosen.clone());
    record.insert("control_root".into(), config["controlRoot"].clone());
    for stale in ["policy", "dial", "dial_at"] {
        record.remove(stale);
    }
    kfs::atomic_json(&root.join("registry.json"), &registry)?;
    if let Some(identity) = process.as_ref().filter(|_| alive) {
        let pid = <crate::vms::PidIdentity as serde::Deserialize>::deserialize(identity)
            .map_err(|err| Error::control(err.to_string()))?;
        pid.signal(libc::SIGTERM)
        .map_err(|err| Error::control(err.to_string()))?;
        let deadline = Instant::now() + Duration::from_secs(10);
        while system::alive(Some(identity)) {
            if Instant::now() >= deadline {
                return Err(Error::control(format!(
                    "admission daemon {} did not exit",
                    identity["pid"]
                )));
            }
            admission::sleep_seconds(0.2)?;
        }
    }
    kfs::atomic_json(&root.join("process.json"), &Value::Null)?;
    if members.is_empty() {
        return Ok(None);
    }
    let since = wall_time();
    let argv = [
        multiplet_disk::exports::text::fsdecode(worker.as_os_str()),
        "admission".into(),
        multiplet_disk::exports::text::fsdecode(root.as_os_str()),
    ];
    admission::spawn_with(root, |log| {
        admission::spawn_detached(&argv, root, log)
    })?;
    Ok(Some((since, chosen)))
}

pub fn run(platform: &Path, worker: &Path, apply: bool) -> Result<()> {
    let config = kfs::read::<serde_json::Value>(platform)?
        .ok_or_else(|| Error::control(format!("missing platform {}", platform.display())))?;
    let control = config["controlRoot"].as_str().ok_or_else(|| Error::control("platform has no controlRoot"))?;
    multiplet_config::start_imported(Path::new(control), "admission").map_err(|e| Error::invalid(e.to_string()))?;
    let base = Path::new(
        config["hostRoot"]
            .as_str()
            .ok_or_else(|| Error::control("platform has no hostRoot"))?,
    )
    .join("model-admission");
    let entries = match fs::read_dir(&base) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(multiplet_kernel::Error::os(&err, Some(&base)).into()),
    };
    let mut roots: Vec<PathBuf> = entries
        .map(|entry| entry.map(|e| e.path()))
        .collect::<std::io::Result<_>>()?;
    roots.retain(|root| root.join("registry.json").is_file());
    roots.sort();
    if apply && !roots.is_empty() {
        check_worker(worker, &config["controlRoot"])?;
    }
    let mut pending = Vec::new();
    for root in roots {
        let updated = kfs::locked(&root.join("registry.lock"))?
            .run(|| update(&root, &config, worker, apply))?;
        if let Some((since, cap)) = updated {
            pending.push((root, since, cap));
        }
    }
    let mut failures = Vec::new();
    for (root, since, chosen) in pending {
        match admission::started(&root, since, 20.0) {
            Ok(state) => {
                let line = serde_json::to_string(&json!({
                    "root": root,
                    "daemon": kfs::read::<serde_json::Value>(&root.join("process.json"))?,
                    "limit": state["limit"],
                    "assigned": state["assigned"],
                    "assignments": state["assignments"],
                }))
                .map_err(|e| Error::control(e.to_string()))?;
                admission::stdout_line(&line)?;
                if state["reason"] != "grant" && state["limit"] != chosen {
                    failures.push(format!(
                        "admission daemon at {} applied cap {}, expected {chosen}",
                        root.display(),
                        state["limit"]
                    ));
                }
            }
            Err(error) => failures.push(error.to_string()),
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(Error::control(failures.join("\n")))
    }
}
