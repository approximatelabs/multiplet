//! The standalone image-build queue.
//! The whole queue: each tag built at most once on the fat build VM, independent of any
//! fleet; transient failures re-driven; the driver call off the writer lock.
use crate::env::{values, NodeEnv};
use controller::store;
use controller::{Error, Result, Value};
use nodecore::buildqueue::{self, BuildEvent, BuildPhase};
use nodecore::intents::Requested;
use controller::orchestration::builds::{BuildBudget, BuildSnapshot};
use serde::{Deserialize, Serialize};
use serde_json::{json, Number};

use nodecore::failures::FAILURES;

/// A row of the build queue (the store's).
type BuildRow = ::store::builds::Build;

/// A build's seeds, ``{volume: {digest, mount}}`` (none when the column is empty).
fn seeds(build: &BuildRow) -> Result<indexmap::IndexMap<String, Seed>> {
    let Some(text) = build.seed.as_deref().filter(|s| !s.is_empty()) else { return Ok(Default::default()) };
    let seeds: Option<_> = serde_json::from_str(text).map_err(kernel::Error::from)?;
    Ok(seeds.unwrap_or_default())
}
/// A build's setup script's asset, if it has one.
fn setup(build: &BuildRow) -> Option<&str> {
    build.setup.as_deref().filter(|s| !s.is_empty())
}

/// A dataset version a build mounts read-only.
#[derive(Deserialize)]
struct Seed {
    digest: String,
    mount: String,
}

/// The node's setting ``build-authorization:<tag>``: the seconds a build may run.
#[derive(Default, Deserialize)]
pub struct Allowance {
    seconds: Option<Number>,
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

impl NodeEnv {
    /// Process the standalone image-build queue. Transient failures are re-driven
    /// first, so a re-queued tag is rebuilt in the same tick.
    pub fn builds_tick(&self, now: f64) -> Result<()> {
        let store = nodecore::imagestore::ImageStore::new(&self.store.root).map_err(Error::from)?;
        self.builds_redrive_failed(now)?;
        let evicting = store.evicting().map_err(Error::from)?;
        let queue = store::connect(&self.store, |db| Ok(::store::builds::in_phases(db, &[BuildPhase::Queued, BuildPhase::Building])?))?;
        for build in queue {
            if evicting.contains(&build.tag) {
                // Its old bytes are still being deleted; finished on every tick.
                continue;
            }
            if let Some(record) = store.get(&build.tag).map_err(Error::from)? {
                // The bytes already exist: settle the record to built without a build.
                self.builds_settle(&build, record.built_by.as_deref())?;
                continue;
            }
            let phase = build.phase;
            let wanted: Vec<(String, String, String)> = seeds(&build)?.into_iter()
                .map(|(volume, seed)| (format!("build seed {volume}"), volume, seed.digest)).collect();
            // Queued until every version it mounts is here, as a fleet waits.
            match self.builds_versions(&wanted, &format!("build {}", build.tag)) {
                Ok(()) => {}
                Err(e) if e.is_pending() => continue,
                Err(e) if e.is_control() => {
                    self.builds_fail(&build, phase, &e.text, now)?;
                    continue;
                }
                Err(e) => return Err(e),
            }
            match self.builds_run(&build) {
                Ok(()) => {}
                Err(e) if e.is_pending() => {
                    // The fat build VM is still working: building, polled next tick
                    // (the driver dedups by operation id).
                    if phase != BuildPhase::Building {
                        self.builds_set_phase(&build.tag, phase, BuildEvent::Dispatched, None)?;
                        // Its billed time starts now: the clock, not the tick's start.
                        self.builds_event("build.started", &json!({"tag": build.tag}), self.clock())?;
                    }
                    continue;
                }
                // The host may still be working if the result could not be read.
                Err(e) if e.is_unavailable() => continue,
                Err(e) if e.is_control() || e.is_os() => {
                    // A capacity receipt ends this attempt. Record it so the queue can
                    // retry with backoff and a fresh operation id.
                    let raw = if e.is_capacity() {
                        format!("capacity: {}", e.text)
                    } else if e.is_control() {
                        e.text
                    } else {
                        format!("{}: {}", e.class, e.text)
                    };
                    self.builds_fail(&build, phase, &raw, now)?;
                    continue;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// The failure of one build: its readable reason on the row and in its log, the raw
    /// text (internal paths) only in the node-internal event.
    fn builds_fail(&self, build: &BuildRow, phase: BuildPhase, raw: &str, now: f64) -> Result<()> {
        let described = FAILURES.describe(raw);
        self.builds_record_failure(build, raw, &described.reason)?;
        self.builds_set_phase(&build.tag, phase, BuildEvent::Failed, Some(&described.reason))?;
        let body = json!({"tag": build.tag, "error": described.reason, "class": described.class.name(),
                          "transient": described.transient, "detail": raw});
        self.builds_event("build.failed", &body, now)
    }

    /// Return Pending until every required seed version is cached locally.
    fn builds_versions(&self, seeds: &[(String, String, String)], label: &str) -> Result<()> {
        if seeds.is_empty() {
            return Ok(());
        }
        let env = NodeEnv::open(&self.store.root)?;
        crate::env::controller(env).wait_for_versions(seeds, label)
    }

    /// Move the build row to the target phase; a failed build's running build scope
    /// is stopped in the control outbox.
    fn builds_set_phase(&self, tag: &str, from: BuildPhase, event: BuildEvent, error: Option<&str>) -> Result<()> {
        let target = buildqueue::transition(from, event)?;
        let scope = format!("build:{tag}");
        let mut dirty = false;
        store::locked(&self.store, || {
            store::connect(&self.store, |db| {
                ::store::builds::moved(db, tag, &[], target, &::store::builds::Move { error, ..Default::default() }, self.clock())?;
                if target == BuildPhase::Failed {
                    if let Some(body) = ::store::outbox::staged(db, &scope)?.map(|staged| staged.body) {
                        let snapshot: BuildSnapshot = serde_json::from_str(&body).map_err(kernel::Error::from)?;
                        if snapshot.effective == Requested::Running {
                            let snapshot = snapshot.stopped();
                            ::store::outbox::replace(db, &scope, snapshot.sequence, &snapshot.body().map_err(Error::from)?)?;
                            dirty = true;
                        }
                    }
                }
                Ok(())
            })
        })?;
        if dirty {
            // Published now; a failure (an event when tolerated) is left to the tick's
            // retry of the unpublished outbox rows.
            let _ = controller::publications::publish(&self.store, &[&scope], self.clock());
        }
        Ok(())
    }

    /// Run one durable build attempt; a pending poll keeps its operation id.
    fn builds_run(&self, build: &BuildRow) -> Result<()> {
        let work = self.builds_stage_inputs(build)?;
        let operation_id = self.builds_operation_id(build)?;
        let mut request = self.builds_driver_request(build, &work, &operation_id)?;
        let snapshot = self.builds_authorize(build, &work, &operation_id)?;
        if let (Some(snapshot), Some(fields)) = (&snapshot, request.as_object_mut()) {
            let permission = serde_json::from_str::<nodecore::control::Snapshot>(&snapshot.body().map_err(Error::from)?)
                .map_err(|e| Error::from(driver::errors::Error::control(e.to_string())))?.permission();
            fields.insert("permission".into(), values::of(&permission)?);
        }
        // Provider waits stay outside the writer lock.
        let operation = values::typed(&request)?;
        let result = self.with_command(|backend| backend.call(&operation).map_err(controller::Error::from))?;
        if let Some(snapshot) = snapshot {
            nodecore::authority::validate_receipt(&request, &values::of(&result.execution_receipt)?).map_err(Error::from)?;
            self.builds_retire(&format!("build:{}", build.tag), snapshot.stopped())?;
        }
        let record = nodecore::imagestore::ImageRecord {
            base: Some(build.base.clone()),
            setup: build.setup.clone(),
            config: serde_json::from_str(&build.config).map_err(|e| Error::from(kernel::Error::from(e)))?,
            built_by: build.submitted_by.clone(),
            at: Some(self.clock()),
        };
        let images = nodecore::imagestore::ImageStore::new(&self.store.root).map_err(Error::from)?;
        let record = images.put(&build.tag, &record).map_err(Error::from)?;
        self.builds_settle(build, record.built_by.as_deref())
    }

    /// Stage the frozen setup script into the build workspace.
    fn builds_stage_inputs(&self, build: &BuildRow) -> Result<std::path::PathBuf> {
        let work = self.store.root.join(&build.workspace);
        std::fs::create_dir_all(&work).map_err(|e| Error::from(driver::errors::Error::io(e, Some(&work))))?;
        if let Some(setup) = setup(build) {
            let dest = work.join("inputs").join(&build.image).join("setup.sh");
            std::fs::create_dir_all(dest.parent().unwrap()).map_err(|e| Error::from(driver::errors::Error::io(e, Some(&dest))))?;
            let source = nodecore::assets::asset_path(&self.store.root, setup).map_err(Error::from)?;
            std::fs::copy(&source, &dest).map_err(|e| Error::from(driver::errors::Error::io(e, Some(&source))))?;
        }
        Ok(work)
    }

    /// Return the attempt's 32-hex operation id, storing a new one so pending polls reuse it.
    fn builds_operation_id(&self, build: &BuildRow) -> Result<String> {
        if let Some(found) = build.operation_id.as_deref().filter(|s| !s.is_empty()) {
            return Ok(found.to_owned());
        }
        let operation_id = nodecore::assets::uuid4_hex().map_err(Error::from)?;
        store::locked(&self.store, || store::connect(&self.store, |db| Ok(::store::builds::set_operation(db, &build.tag, &operation_id, self.clock())?)))?;
        Ok(operation_id)
    }

    /// Build a minimal valid fleet document that the driver's normalize accepts,
    /// containing the image and any seeds it mounts read-only.
    fn builds_driver_request(&self, build: &BuildRow, work: &std::path::Path, operation_id: &str) -> Result<Value> {
        let name = &build.image;
        let image: serde_json::Map<String, Value> = [("base", Some(json!(build.base))),
            ("setup", setup(build).map(|asset| json!({"asset": asset}))),
            ("sizeMiB", build.size_mib.filter(|n| *n != 0).map(Value::from))]
            .into_iter().filter_map(|(k, v)| Some((k.to_owned(), v?))).collect();
        let volumes: std::collections::BTreeMap<String, Value> = seeds(build)?.into_iter().map(|(volume, seed)| {
            let seed = json!({"mount": seed.mount, "readOnly": true, "archive": false, "scope": "fleet",
                              "seed": {"dataset": format!("{volume}@{}", seed.digest), "digest": seed.digest}});
            (volume, seed)
        }).collect();
        let spec: serde_json::Map<String, Value> = [("command", Some(json!("image build"))), ("images", Some(json!({name: image}))),
            ("agents", Some(json!([{"id": "builder", "vm": null}]))), ("vms", Some(json!([]))),
            ("volumes", Some(json!(volumes)).filter(|_| !volumes.is_empty()))]
            .into_iter().filter_map(|(k, v)| Some((k.to_owned(), v?))).collect();
        let short: String = operation_id.chars().take(15).collect();
        let doc = json!({"apiVersion": "fleet/v1alpha1", "kind": "Fleet", "metadata": {"name": format!("b{short}")}, "spec": spec});
        let doc = controller::manifest::normalize(&doc, true)?;
        Ok(json!({"protocol": nodecore::backends::PROTOCOL, "operation_id": operation_id, "operation": "build",
            "workspace": work.display().to_string(), "fleet_uid": format!("build-{}", build.tag), "spec": doc,
            "policy": values::of(&nodecore::project::POLICY)?,
            "payload": {"internet": true, "tags": {name: build.tag}, "build": [name], "sizing": crate::env::build_vm()}}))
    }

    /// Authorize the build attempt, reusing the accepted bound so a poll cannot mint
    /// another allowance. Returns `None` if the driver offers no execution authority.
    fn builds_authorize(&self, build: &BuildRow, work: &std::path::Path, operation_id: &str) -> Result<Option<BuildSnapshot>> {
        let scope = format!("build:{}", build.tag);
        let offered = controller::effects::Backend::advertised(self)?.execution_authority;
        if offered.as_ref().and_then(|a| a.get("version")).and_then(Value::as_i64) != Some(1) {
            return Ok(None);
        }
        let active = self.meter.view(work, Default::default()).map_err(controller::Error::from)?.map(|usage| usage.active_seconds);
        let kept = ::store::kept::Kept::BuildAuthorization(&build.tag);
        let allowance: Allowance = self.store.connect(|db| Ok(::store::kept::get(db, kept)?)).map_err(Error::from)?.unwrap_or_default();
        let allowance = allowance.seconds.unwrap_or((4 * 3600 + 900).into());
        // The numbers as the old encoder wrote them: no meter reading starts at the integer 0.
        let float = |x: f64| Number::from_f64(x).ok_or_else(|| Error::from(kernel::Error::invalid("build allowance is not a finite number")));
        let (start, ceiling) = match active {
            None => (0.into(), allowance.clone()),
            Some(active) => (float(active)?, float(active + allowance.as_f64().unwrap_or(0.0))?),
        };
        let now = self.clock();
        let snapshot = store::locked(&self.store, || store::connect(&self.store, |db| {
            let previous = ::store::outbox::staged(db, &scope)?
                .map(|staged| serde_json::from_str::<BuildSnapshot>(&staged.body)).transpose().map_err(kernel::Error::from)?;
            let (epoch, sequence) = match previous {
                Some(p) if p.operation_id == operation_id => return Ok(p),
                Some(p) => (p.epoch + 1, p.sequence + 1),
                None => (1, 1),
            };
            let snapshot = BuildSnapshot { version: 1, kind: "build".into(), mode: "managed".into(), uid: format!("build-{}", build.tag),
                workspace: work.display().to_string(), generation: 1, epoch, sequence, operation_id: operation_id.into(),
                requested: Requested::Running, effective: Requested::Running, constraints: vec![], owner: build.submitted_by.clone(),
                vms: vec!["setup".into()], bindings: Default::default(), recovery: Default::default(), usage_start_seconds: start,
                layout_digest: sha256_hex(driver::doc::encode(&crate::env::build_vm()).map_err(Error::from)?.as_bytes()),
                budget: BuildBudget { ceiling_seconds: ceiling, deadline: now + allowance.as_f64().unwrap_or(0.0), remaining_seconds: allowance } };
            ::store::outbox::stage(db, &scope, &snapshot.workspace, snapshot.sequence, &snapshot.body().map_err(Error::from)?)?;
            Ok(snapshot)
        }))?;
        controller::publications::publish(&self.store, &[&scope], self.clock())?;
        Ok(Some(snapshot))
    }

    /// Revoke a completed attempt after its causal receipt has been validated.
    fn builds_retire(&self, scope: &str, snapshot: BuildSnapshot) -> Result<()> {
        store::locked(&self.store, || store::connect(&self.store, |db| Ok(::store::outbox::replace(db, scope, snapshot.sequence, &snapshot.body().map_err(Error::from)?)?)))?;
        controller::publications::publish(&self.store, &[scope], self.clock())
    }

    /// Append the attempt's failure to the build workspace's `failures.log`
    /// (I/O errors here are ignored so the failure itself is never lost).
    fn builds_record_failure(&self, build: &BuildRow, raw: &str, reason: &str) -> Result<()> {
        let attempt = || -> Result<()> {
            use std::io::Write;
            let work = self.store.root.join(&build.workspace);
            std::fs::create_dir_all(&work).map_err(|e| Error::from(driver::errors::Error::io(e, Some(&work))))?;
            let mut log = std::fs::OpenOptions::new().append(true).create(true).open(work.join("failures.log"))
                .map_err(|e| Error::from(driver::errors::Error::io(e, Some(&work))))?;
            let at = self.clock();
            let mut text = format!("[{at:.0}] attempt {}: {reason}\n", build.attempts + 1);
            let lines = nodecore::failures::visible_lines(raw);
            for line in lines.iter().skip(lines.len().saturating_sub(60)) {
                text += &format!("    {}\n", FAILURES.scrub(line));
            }
            log.write_all(text.as_bytes()).map_err(|e| Error::from(driver::errors::Error::io(e, Some(&work))))
        };
        match attempt() {
            Err(e) if e.is_os() => Ok(()),
            other => other,
        }
    }

    /// Mark a build built once its bytes are in the store.
    fn builds_settle(&self, build: &BuildRow, built_by: Option<&str>) -> Result<()> {
        let target = buildqueue::transition(build.phase, BuildEvent::Completed)?;
        store::locked(&self.store, || {
            store::connect(&self.store, |db| {
                Ok(::store::builds::moved(db, &build.tag, &[BuildPhase::Queued, BuildPhase::Building], target, &Default::default(), self.clock()).map(drop)?)
            })
        })?;
        self.builds_event("build.completed", &json!({"tag": build.tag, "built_by": built_by}), self.clock())
    }

    /// Requeue transient failures with backoff and a bounded number of attempts;
    /// deterministic failures stay parked. A placement refusal waits for room
    /// without consuming a retry. Both get a fresh operation id and keep the content tag.
    pub fn builds_redrive_failed(&self, now: f64) -> Result<()> {
        let failed = store::connect(&self.store, |db| Ok(::store::builds::in_phases(db, &[BuildPhase::Failed])?))?;
        for ::store::builds::Build { tag, error, attempts, updated, .. } in failed {
            let Some(due) = self.buildqueue_redrive_at(error.as_deref(), attempts, updated) else {
                continue;
            };
            if now < due {
                continue;
            }
            let target = buildqueue::transition(BuildPhase::Failed, BuildEvent::Resubmitted)?;
            let placement_wait = buildqueue::waiting_for_placement(error.as_deref());
            let increment = i64::from(!placement_wait);
            store::locked(&self.store, || {
                store::connect(&self.store, |db| {
                    // operation_id reset so the re-driven build gets a fresh fat-VM job.
                    let again = ::store::builds::Move { new_attempt: true, attempts: ::store::builds::Attempts::Add(increment), ..Default::default() };
                    Ok(::store::builds::moved(db, &tag, &[BuildPhase::Failed], target, &again, now).map(drop)?)
                })
            })?;
            let body = if placement_wait {
                json!({"tag": tag, "waiting_for_capacity": true})
            } else {
                json!({"tag": tag, "attempt": attempts + 1})
            };
            self.builds_event("build.redriven", &body, now)?;
        }
        Ok(())
    }

    /// A node event of the build queue.
    fn builds_event(&self, kind: &str, body: &impl Serialize, at: f64) -> Result<()> {
        store::connect(&self.store, |db| Ok(::store::events::append(db, None, kind, body, at)?))
    }

    /// Compute the timestamp when a failed build is eligible for redrive, if any.
    pub fn buildqueue_redrive_at(&self, error: Option<&str>, attempts: i64, updated: f64) -> Option<f64> {
        buildqueue::redrive_at(&FAILURES, error, attempts, updated)
    }
}

