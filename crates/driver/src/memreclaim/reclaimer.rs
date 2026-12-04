//! The loop (RECLAIM.md): measure, settle, decide, act, record.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

use crate::memreclaim::decide::{decide, Asked, Node, Step, Vm, Why};
use crate::memreclaim::deps::Env;
use crate::memreclaim::hostops;
use crate::memreclaim::runtime;
use crate::memreclaim::measure::{inventory, parallel};
use crate::memreclaim::notices::{guest_oom_notice, held_notice, preempt_notice, reclaim_notice};
use crate::memreclaim::errors::{ErrorKind, Error, Result};
use crate::memreclaim::state::{LastError, Observed, Pending, Pressure};
use crate::memreclaim::system::{oom_score_vm, read_json, replace_json};
use crate::memreclaim::views::{settings, Action, ActionKind, HostView, Key, Settings, VMView, ViewRef, TOLERANCE_MIB};

/// A restart running beside the loop (None: not started yet).
type Restarting = Option<std::thread::JoinHandle<()>>;

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

fn opt_round(value: Option<f64>) -> Option<f64> {
    value.map(round1)
}

/// The part of the reclaimer its threads share (restarts, a pass's parallel balloon moves).
pub(crate) struct Core {
    env: Env,
    /// run_forever replaces the config every pass; a restart reads it live.
    config: RwLock<Arc<crate::memreclaim::Config>>,
    /// (uid, vm) -> restart in flight
    busy: Mutex<indexmap::IndexMap<Key, Restarting>>,
    ledger_lock: Mutex<()>,
}

#[derive(serde::Serialize)]
#[serde(untagged)]
enum Field<'a> {
    Value(serde_json::Value),
    Agents(&'a [String]),
}

impl<T: Into<serde_json::Value>> From<T> for Field<'_> {
    fn from(value: T) -> Self { Self::Value(value.into()) }
}

impl Core {
    fn config(&self) -> Arc<crate::memreclaim::Config> {
        self.config.read().unwrap_or_else(|p| p.into_inner()).clone()
    }

    fn is_busy(&self, key: &Key) -> bool {
        self.busy.lock().unwrap_or_else(|p| p.into_inner()).contains_key(key)
    }

    fn contract(&self) -> bool {
        self.config().get("resourceContract").is_some_and(spec::json::truthy)
    }

    /// The VM's fleet lost its permission to run: the host stops it itself, so a failed
    /// action on it is the fleet ending, not a reclaim error.
    fn revoked(&self, view: &VMView) -> Result<bool> {
        let Some(work) = &view.work else { return Ok(false) };
        match runtime::authority_revoked(work) {
            Ok(cause) => Ok(cause.is_some_and(|cause| !cause.is_empty())),
            Err(error) if matches!(error.kind, ErrorKind::Os | ErrorKind::Control | ErrorKind::Deferred | ErrorKind::BurstHeld | ErrorKind::Value | ErrorKind::Key | ErrorKind::Type) => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn record<'a>(&self, view: &VMView, host: &HostView, now: f64, kind: &str,
              fields: impl IntoIterator<Item = (&'static str, Field<'a>)>, notice: Option<(Option<String>, String)>) -> Result<()> {
        let Some(work) = &view.work else { return Ok(()) };
        let _held = self.ledger_lock.lock().unwrap_or_else(|p| p.into_inner());
        let result = crate::memreclaim::ledger::append(work, |seq| {
            let mut record = indexmap::IndexMap::<_, _>::from_iter([
                ("seq", seq.into()),
                ("at", now.into()), ("kind", kind.into()),
                ("fleet_uid", view.uid.as_str().into()), ("vm", view.vm_id.as_str().into()),
                ("guarantee_mib", view.guarantee_mib.into()), ("limit_mib", view.limit_mib.into()),
                ("resident_mib", opt_round(view.resident_mib).into()),
                ("balloon_target_mib", view.balloon_target_mib.into()), ("balloon_actual_mib", view.balloon_actual_mib.into()),
                ("host", serde_json::json!({"available_mib": round1(host.available_mib)}).into()),
            ]);
            record.extend(fields);
            if let Some((id, text)) = notice {
                let message = id.as_deref().is_some_and(|id| !id.is_empty()).then_some(text);
                record.insert("message_id", id.into());
                record.insert("message", message.into());
            }
            record
        });
        match result {
            Err(error) if error.kind == ErrorKind::Os => Ok(()),
            other => other.map(drop),
        }
    }

    /// Move the balloon; through the resource manager where grants are kept.
    fn balloon(&self, view: &VMView, target: i64) -> Result<()> {
        if self.contract() {
            let manager = runtime::manager(&self.config())?;
            runtime::burst(&manager, view, target, &mut || hostops::set_balloon(&self.env, view, target))
        } else {
            hostops::set_balloon(&self.env, view, target)
        }
    }

    /// One balloon move decided this pass.
    fn apply(&self, action: &Action, host: &HostView, now: f64) -> Result<()> {
        let view = action.vm.snapshot();
        let before = view.target();
        self.balloon(&view, action.target_mib)?;
        let mut guard = action.vm.get();
        let v = &mut *guard;
        v.state.balloon_target_mib = Some(action.target_mib);
        match action.kind {
            ActionKind::Inflate => {
                v.state.pending = Some(Pending {
                    at: now,
                    target: action.target_mib,
                    resident_before: v.resident_mib.map(round1),
                    balloon_before: Some(before),
                    cause: Some(action.cause.clone()),
                });
            }
            ActionKind::Hold => v.state.pending = None,
            ActionKind::Deflate | ActionKind::Preempt => {}
        }
        let saved = v.clone();
        drop(guard);
        hostops::save_state(&saved, true)?;
        if action.kind == ActionKind::Deflate && action.target_mib == 0 {
            self.record(&saved, host, now, "vm.memory_returned", [("returned_mib", before.into())], None)?;
        }
        Ok(())
    }

    /// Kill the VM and restart it at its guarantee; runs beside the loop.
    fn preempt(&self, action: &Action, host: &HostView, now: f64, s: &Settings) -> Result<()> {
        let started = std::time::Instant::now();
        let target = action.target_mib;
        let (vm_id, guarantee, limit, kills) = {
            let view = action.vm.get();
            (view.vm_id.clone(), view.guarantee_mib, view.limit_mib, view.state.preemptions + 1)
        };
        let held = kills >= s.restart_limit;
        let mut text = preempt_notice(&vm_id, guarantee, limit);
        if held {
            text = format!("{text} {}", held_notice(&vm_id, guarantee));
        }
        let mut sent: Option<Option<String>> = None;
        let attempt = (|| -> Result<hostops::Restart> {
            let view = action.vm.snapshot();
            hostops::preempt(&self.env, &|| self.config(), &view, target, &mut || {
                sent = Some(hostops::notify(&view, "preempt", &text, now)?);
                Ok(())
            })
        })();
        let message_id = sent.flatten();
        let result = match attempt {
            Ok(result) => result,
            Err(error) if matches!(error.kind, ErrorKind::Os | ErrorKind::Control | ErrorKind::Deferred | ErrorKind::BurstHeld | ErrorKind::CommandTimeout | ErrorKind::Key | ErrorKind::Value) => {
                let view = action.vm.snapshot();
                if self.revoked(&view)? {
                    return Ok(());
                }
                self.record(&view, host, now, "vm.preempt_failed", [
                    ("error", clip(&error.text, 500).into()), ("agents", Field::Agents(&view.agents)),
                    ("message_id", message_id.into()),
                ], None)?;
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let view = {
            let mut view = action.vm.get();
            view.state.preemptions = kills;
            view.state.preempted_at = Some(now);
            view.state.balloon_target_mib = Some(target);
            view.state.pending = None;
            view.clone()
        };
        hostops::save_state(&view, true)?;
        if self.contract() {
            // The ledger's grant follows the balloon the VM restarted with; it settles
            // once the new VMM reports it.
            let manager = runtime::manager(&self.config())?;
            if let Err(error) = runtime::burst(&manager, &view, target, &mut || Ok(())) {
                eprintln!("memreclaim: grant of restarted {}/{} not lowered yet: {error}", view.uid, view.vm_id);
            }
        }
        if let Some(work) = &view.work {
            let root = meter::execution_meter::root_of(work);
            let took = started.elapsed().as_nanos().min(u64::MAX as u128) as u64;
            if let Err(e) = meter::effects::ingest::record_overhead(&root, work, "reclaim_kill", took, Some(vm_id.clone())) {
                eprintln!("reclaim: overhead span of {vm_id} not recorded: {}: {}", e.class(), e.message);
            }
        }
        self.record(&view, host, now, "vm.preempted", [
            ("restart", serde_json::to_value(result).map_err(|e| Error::value(e.to_string()))?.into()),
            ("restarted_balloon_mib", target.into()), ("agents", Field::Agents(&view.agents)),
            ("freed_mib", opt_round(view.resident_mib).into()), ("preemptions", kills.into()), ("burst_held", held.into()),
        ], Some((message_id, text)))?;
        Ok(())
    }

    /// vm.memory_reclaim_error, once per VM, action and error text; a repeat is counted.
    fn error(&self, action: &Action, exc: &Error, host: &HostView, now: f64) -> Result<()> {
        let view = action.vm.snapshot();
        if self.revoked(&view)? {
            return Ok(());
        }
        let key = format!("{}:{}", action.kind.as_str(), clip(&exc.text, 200));
        let repeated = view.state.last_error.as_ref().filter(|last| last.key == key).map(|last| last.repeats);
        let last = match repeated {
            Some(repeats) => LastError { key, at: now, repeats: repeats + 1 },
            None => {
                self.record(&view, host, now, "vm.memory_reclaim_error", [
                    ("action", action.kind.as_str().into()), ("error", clip(&exc.text, 500).into()),
                ], None)?;
                LastError { key, at: now, repeats: 0 }
            }
        };
        action.vm.get().state.last_error = Some(last);
        if view.work.is_some() {
            match hostops::save_state(&action.vm.snapshot(), false) {
                Err(error) if error.kind != ErrorKind::Os => return Err(error),
                _ => {}
            }
        }
        Ok(())
    }
}

pub struct Reclaimer {
    core: Arc<Core>,
    pub cgroup_root: PathBuf,
    pub state_path: PathBuf,
    /// state.json: what the last pass found.
    pub glob: Pressure,
    /// the first pass adopts what a previous process left
    pub started: bool,
    /// (uid, vm) -> the oom_score_adj last written for that VMM
    scores: HashMap<Key, (kernel::process::Identity, i64)>,
}

impl Reclaimer {
    pub fn new(config: crate::memreclaim::Config, env: Env) -> Result<Reclaimer> {
        let host_root = crate::memreclaim::system::host_root(&config)?;
        let state_path = host_root.join("memreclaim").join("state.json");
        let glob = match read_json(&state_path) {
            Ok(glob) => glob.unwrap_or_default(),
            // A torn file (written without fsync) must not stop the reclaimer.
            Err(error) if error.kind == ErrorKind::Value => Default::default(),
            Err(error) => return Err(error),
        };
        let cgroup_root = env.paths.cg.clone();
        Ok(Reclaimer {
            core: Arc::new(Core {
                env,
                config: RwLock::new(Arc::new(config)),
                busy: Mutex::new(indexmap::IndexMap::new()),
                ledger_lock: Mutex::new(()),
            }),
            cgroup_root,
            state_path,
            glob,
            started: false,
            scores: HashMap::new(),
        })
    }

    pub fn config(&self) -> Arc<crate::memreclaim::Config> {
        self.core.config()
    }

    pub fn set_config(&self, config: crate::memreclaim::Config) {
        *self.core.config.write().unwrap_or_else(|p| p.into_inner()) = Arc::new(config);
    }

    /// Wait for every restart in flight.
    pub fn finish(&mut self) {
        let running: Vec<_> = self.core.busy.lock().unwrap_or_else(|p| p.into_inner()).drain(..).collect();
        for (_, thread) in running {
            if let Some(thread) = thread {
                let _ = thread.join();
            }
        }
    }

    /// The host and every VM on the node.
    pub fn measure(&self) -> Result<(HostView, Vec<ViewRef>)> {
        let views = inventory(&self.core.env, &self.config(), &self.cgroup_root)?;
        Ok((self.measure_host_node()?, views))
    }

    /// The host's MemAvailable and the caps above the VMs.
    pub fn measure_host_node(&self) -> Result<HostView> {
        let paths = &self.core.env.paths;
        let (pool, outer) = crate::memreclaim::measure::cap_rooms(&self.cgroup_root)?;
        let (available, protected) = crate::memreclaim::measure::host_available_mib(&paths.meminfo, &paths.cgroup_fs)?;
        Ok(HostView { available_mib: available, protected_mib: protected, pool_mib: pool, outer_mib: outer })
    }

    /// One pass now: measure, then [`Reclaimer::pass`].
    pub fn step(&mut self) -> Result<Vec<Action>> {
        let (host, views) = self.measure()?;
        self.pass(crate::memreclaim::system::now(), host, views)
    }

    /// One pass over what was measured: settle, decide, act, and write state.json.
    pub fn pass(&mut self, now: f64, host: HostView, views: Vec<ViewRef>) -> Result<Vec<Action>> {
        let mut s = settings()?;
        let core = Arc::clone(&self.core);
        let config = self.config();
        // A start waiting for host memory raises the floor while it keeps asking.
        let headroom = runtime::demanded(&config, Some("headroom"))?;
        if headroom != 0 {
            s.floor_mib = s.floor_mib.max(headroom as f64);
        }
        let waiting = runtime::demanded(&config, None)? != 0;
        let manager = runtime::manager(&config)?;

        // Each step is isolated: one step's error costs that step this pass, never the pass.
        let mut owed = 0.0;
        let mut lend_room = f64::INFINITY;
        if manager.profile.enabled {
            let capacity = || {
                config.get("capacity").and_then(|c| c.get("memoryMiB")).and_then(serde_json::Value::as_f64)
                    .ok_or_else(|| Error::key("capacity.memoryMiB"))
            };
            let grants = runtime::settle(&manager, &self.cgroup_root, capacity, &views);
            match self.isolated("settle grants", grants)? {
                Some(pool) => (owed, lend_room) = pool,
                None => lend_room = 0.0,
            }
        }
        core.busy.lock().unwrap_or_else(|p| p.into_inner()).retain(|_, thread| thread.as_ref().is_some_and(|t| !t.is_finished()));
        if !self.started {
            self.adopt(&views)?;
            self.started = true;
        }
        for view in &views {
            // Only a live thread of this process makes a VM "preempting".
            let mut v = view.get();
            v.state.preempting = core.is_busy(&v.key());
        }
        let scored = self.oom_scores(&views);
        self.isolated("oom scores", scored)?;
        let reported = self.guest_ooms(&views, &host, now, &s, waiting);
        self.isolated("guest ooms", reported)?;
        let settled = self.settle_pending(&views, &host, now);
        self.isolated("settle reclaims", settled)?;

        // The one decision.
        let (cause, short) = host.shortfall(&s);
        // Nothing is lent while a start waits for memory.
        let fenced = waiting || owed > 0.0;
        let spare = if fenced { 0.0 } else { host.spare_mib(&s).max(0.0) };
        let room = if fenced { 0.0 } else { lend_room.max(0.0) };
        let lend = spare.min(room);
        let node = Node { short_mib: short, owed_mib: owed, host_spare_mib: spare, pool_room_mib: room, now, deadline_s: s.deadline_s };
        let eligible: Vec<ViewRef> = views
            .iter()
            .filter(|view| {
                let v = view.get();
                v.preemptible() && v.alive && v.running && !v.state.preempting
            })
            .cloned()
            .collect();
        let vms: Vec<Vm> = eligible.iter().map(|view| decision_vm(&view.get(), &s)).collect();
        let cause = if short > 0.0 { cause } else { "demand" };
        let actions: Vec<Action> = decide(&node, &vms)
            .into_iter()
            .map(|step| match step {
                Step::Kill { vm } => {
                    let view = &eligible[vm];
                    let target = view.get().burst_mib();
                    Action { kind: ActionKind::Preempt, vm: view.clone(), target_mib: target, cause: cause.into() }
                }
                Step::Grant { vm, grant_mib, why } => {
                    let view = &eligible[vm];
                    let target = view.get().limit_mib - grant_mib;
                    let kind = match why {
                        Why::Hold => ActionKind::Hold,
                        Why::Reclaim | Why::Rebalance => ActionKind::Inflate,
                        Why::Lend => ActionKind::Deflate,
                    };
                    Action { kind, vm: view.clone(), target_mib: target, cause: cause.into() }
                }
            })
            .collect();

        let mut held = Vec::new();
        let outcomes = Mutex::new(Vec::new());
        let moves: Vec<&Action> = actions.iter().filter(|a| a.kind != ActionKind::Preempt).collect();
        // A balloon PATCH can take seconds under host load: one slow VM must not hold up the rest.
        parallel(&moves, &|action: &&Action| {
            let outcome = core.apply(action, &host, now);
            outcomes.lock().unwrap_or_else(|p| p.into_inner()).push(((*action).clone(), outcome));
            Ok(())
        })?;
        for (action, outcome) in outcomes.into_inner().unwrap_or_else(|p| p.into_inner()) {
            match outcome {
                Ok(()) => {}
                // The pool or the balloon refused growth: retried next pass.
                Err(error) if error.kind == ErrorKind::BurstHeld => held.push(error.text),
                // A stop, start or restore holds the VM: the next pass acts.
                Err(error) if error.kind == ErrorKind::Deferred => {}
                Err(error) if matches!(error.kind, ErrorKind::Os | ErrorKind::Control | ErrorKind::Deferred | ErrorKind::BurstHeld | ErrorKind::CommandTimeout | ErrorKind::Key | ErrorKind::Value) => {
                    core.error(&action, &error, &host, now)?
                }
                Err(error) => return Err(error),
            }
        }
        for action in actions.iter().filter(|a| a.kind == ActionKind::Preempt) {
            self.start_preempt(action, &host, now, &s)?;
        }
        if let Some(reason) = held.first() {
            eprintln!("memreclaim: burst growth held for {} VMs: {reason}", held.len());
        }
        let accounted = self.account(&views, now);
        self.isolated("accounting", accounted)?;
        self.glob = Pressure {
            at: Some(now),
            short_mib: Some(round1(short)),
            cause: Some(cause.to_string()),
            owed_mib: Some(round1(owed)),
            lend_mib: Some(if lend.is_finite() { round1(lend) } else { -1.0 }),
            host: Some(serde_json::json!({
                "available_mib": round1(host.available_mib), "protected_cache_mib": round1(host.protected_mib),
                "pool_room_mib": opt_round(host.pool_mib), "outer_room_mib": opt_round(host.outer_mib),
                "floor_mib": s.floor_mib, "hysteresis_mib": s.hysteresis_mib,
            })),
        };
        if let Some(parent) = self.state_path.parent() {
            crate::memreclaim::system::mkdir_all(parent)?;
        }
        // Every pass, without fsyncs: the next pass rewrites it from what it measures.
        replace_json(&self.state_path, &self.glob)?;
        Ok(actions)
    }

    /// Run a restart in a thread beside the loop (a restart takes seconds to minutes);
    /// the VM is skipped by every pass until it ends.
    fn start_preempt(&mut self, action: &Action, host: &HostView, now: f64, s: &Settings) -> Result<()> {
        let key = {
            let mut view = action.vm.get();
            view.state.preempting = true;
            view.key()
        };
        let (core, action, host, s) = (Arc::clone(&self.core), action.clone(), host.clone(), s.clone());
        let name = format!("preempt-{}", key.1);
        let failed_name = name.clone();
        let run = move || {
            if let Err(error) = core.preempt(&action, &host, now, &s) {
                eprintln!("memreclaim: restart in {failed_name} failed: {error}");
            }
        };
        let busy = &self.core.busy;
        busy.lock().unwrap_or_else(|p| p.into_inner()).insert(key.clone(), None);
        let handle = std::thread::Builder::new().name(name).spawn(run)
            .map_err(|_| Error::other("Runtime", "can't start new thread"))?;
        busy.lock().unwrap_or_else(|p| p.into_inner()).insert(key, Some(handle));
        Ok(())
    }

    /// Run one step of a pass; an error costs that step this pass, never the pass.
    fn isolated<T>(&mut self, name: &str, outcome: Result<T>) -> Result<Option<T>> {
        match outcome {
            Ok(value) => Ok(Some(value)),
            Err(error) if matches!(error.kind, ErrorKind::Os | ErrorKind::Control | ErrorKind::Deferred | ErrorKind::BurstHeld | ErrorKind::CommandTimeout | ErrorKind::Key | ErrorKind::Value | ErrorKind::Type) => {
                eprintln!("memreclaim: {name} failed this pass: {error}");
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// First pass: a preemption still recorded was left by a reclaimer that stopped
    /// mid-restart. It is over, so a VM it left stopped is recovered now.
    fn adopt(&mut self, views: &[ViewRef]) -> Result<()> {
        for view in views {
            let v = view.get();
            let Some(work) = &v.work else { continue };
            match resources::vms::record::update(work, &v.vm_id, |held| Ok(held.preempting_until = None)).map_err(crate::memreclaim::runtime::vm_err) {
                Ok(()) => {}
                Err(error) if error.kind == ErrorKind::Os => eprintln!("memreclaim: cannot adopt {}/{}: {}", v.uid, v.vm_id, error),
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// Each VMM's oom_score_adj follows how far it is over its guarantee, so the host's
    /// OOM killer takes burst before guarantees; written only when it changes.
    fn oom_scores(&mut self, views: &[ViewRef]) -> Result<()> {
        let mut live_keys: std::collections::HashSet<(String, String)> = std::collections::HashSet::with_capacity(views.len());
        for view in views {
            let v = view.get();
            live_keys.insert(v.key());
            let Some(identity) = v.process_identity.clone().filter(|i| i.pid != 0) else { continue };
            if !v.alive {
                continue;
            }
            let score = oom_score_vm(v.over_mib(), v.burst_mib());
            if self.scores.get(&v.key()).is_some_and(|(vmm, last)| *vmm == identity && *last == score) {
                continue;
            }
            match hostops::set_oom_score(&v, score) {
                Ok(()) => {}
                Err(error) if error.kind == ErrorKind::Os => continue,
                Err(error) => return Err(error),
            }
            self.scores.insert(v.key(), (identity, score));
        }
        self.scores.retain(|k, _| live_keys.contains(k));
        Ok(())
    }

    /// Every OOM kill inside a guest (its balloon statistics' oom_kill counter moved) is
    /// recorded as ``vm.guest_out_of_memory`` with its cause and told to the agents.
    fn guest_ooms(&mut self, views: &[ViewRef], host: &HostView, now: f64, s: &Settings, waiting: bool) -> Result<()> {
        for view in views {
            let mut guard = view.get();
            let v: &mut VMView = &mut guard;
            let Some(kills) = v.guest_oom_kills else { continue };
            if !v.preemptible() || !v.alive || v.state.preempting {
                continue;
            }
            let seen = v.state.guest_oom_seen;
            if seen == Some(kills) {
                continue;
            }
            v.state.guest_oom_seen = Some(kills);
            let reported = seen.is_some_and(|seen| kills > seen);
            if reported {
                let cause = if v.state.pending.is_some() {
                    "reclaim"
                } else if v.target() <= TOLERANCE_MIB {
                    "ceiling"
                } else if v.target() >= v.burst_mib() - TOLERANCE_MIB {
                    if v.state.held(s.restart_limit) || waiting { "held" } else { "guarantee" }
                } else if waiting {
                    "held"
                } else {
                    "grant"
                };
                let text = guest_oom_notice(&v.vm_id, cause, v.guarantee_mib, v.limit_mib, v.grant_mib(), v.guest_total_mib, v.guest_available_mib)?;
                let message_id = match hostops::notify(v, "guest-oom", &text, now) {
                    Ok(id) => id,
                    Err(error) if matches!(error.kind, ErrorKind::Os | ErrorKind::Control | ErrorKind::Deferred | ErrorKind::BurstHeld) => None, // recorded all the same
                    Err(error) => return Err(error),
                };
                self.core.record(v, host, now, "vm.guest_out_of_memory", [
                    ("oom_kills", (kills - seen.unwrap_or(0)).into()), ("cause", cause.into()), ("grant_mib", v.grant_mib().into()),
                    ("guest_total_mib", opt_round(v.guest_total_mib).into()),
                    ("guest_available_mib", opt_round(v.guest_available_mib).into()), ("agents", Field::Agents(&v.agents)),
                ], Some((message_id, text)))?;
            }
            match hostops::save_state(v, reported) {
                Err(error) if error.kind != ErrorKind::Os => return Err(error),
                _ => {}
            }
        }
        Ok(())
    }

    /// Report each reclaim whose balloon got there (``vm.memory_reclaimed``). The agents
    /// are told when memory the guest was using was taken. One fleet's files failing
    /// costs that VM this report, never the pass.
    fn settle_pending(&mut self, views: &[ViewRef], host: &HostView, now: f64) -> Result<()> {
        for view in views {
            let mut guard = view.get();
            let v: &mut VMView = &mut guard;
            let Some(pending) = v.state.pending.clone() else { continue };
            if v.state.preempting || !v.alive || !v.reached(pending.target) {
                continue;
            }
            let reclaimed = match (pending.resident_before, v.resident_mib) {
                (Some(before), Some(resident)) => Some(round1(before - resident)),
                _ => None,
            };
            // Told only when it took memory the guest held, not grant it left unused.
            let grant = (v.limit_mib - pending.target) as f64;
            let used_before = pending.resident_before.map(|r| r - v.overhead_mib);
            let notice = if used_before.is_some_and(|used| used > grant + TOLERANCE_MIB as f64) {
                let text = reclaim_notice(&v.vm_id, v.guarantee_mib, v.limit_mib, reclaimed.filter(|r| *r > 0.0), pending.cause.as_deref(), v.guest_total_mib, v.guest_available_mib)?;
                let message_id = match hostops::notify(v, "reclaim", &text, now) {
                    Ok(id) => id,
                    Err(error) if matches!(error.kind, ErrorKind::Os | ErrorKind::Control | ErrorKind::Deferred | ErrorKind::BurstHeld) => None,
                    Err(error) => return Err(error),
                };
                Some((message_id, text))
            } else { None };
            v.state.reclaims += 1;
            v.state.reclaimed_mib_total = round1(v.state.reclaimed_mib_total + reclaimed.unwrap_or(0.0).max(0.0));
            v.state.pending = None;
            let written = self.core.record(v, host, now, "vm.memory_reclaimed", [
                ("balloon_before_mib", pending.balloon_before.into()), ("reclaimed_mib", reclaimed.into()),
                ("effect_s", (round1((now - pending.at) * 100.0) / 100.0).into()),
                ("guest_available_mib", opt_round(v.guest_available_mib).into()), ("agents", Field::Agents(&v.agents)),
            ], notice).and_then(|_| hostops::save_state(v, true));
            match written {
                Err(error) if error.kind == ErrorKind::Os => eprintln!("memreclaim: fleet {} files reject writes ({error}); VM {} skipped", v.uid, v.vm_id),
                other => other?,
            }
        }
        Ok(())
    }

    /// Integrate burst use and balloon size per VM (MiB-seconds) for usage reports.
    /// Sampled every ~15 s per VM; gaps over 120 s (reclaimer down) are not integrated.
    fn account(&mut self, views: &[ViewRef], now: f64) -> Result<()> {
        for view in views {
            let mut guard = view.get();
            let v: &mut VMView = &mut guard;
            if !v.preemptible() || !v.alive || v.state.preempting {
                continue;
            }
            if let Some(last) = v.state.observed.as_ref().map(|o| o.at) {
                let dt = now - last;
                if dt < 15.0 {
                    continue;
                }
                if dt < 120.0 {
                    v.state.burst_mib_s = round1(v.state.burst_mib_s + v.over_mib() * dt);
                    v.state.ballooned_mib_s = round1(v.state.ballooned_mib_s + v.actual() as f64 * dt);
                }
            }
            v.state.observed = Some(Observed {
                at: now,
                resident_mib: opt_round(v.resident_mib),
                balloon_target_mib: v.balloon_target_mib,
                balloon_actual_mib: v.balloon_actual_mib,
                guest_available_mib: opt_round(v.guest_available_mib),
            });
            if v.work.is_some() {
                match hostops::save_state(v, false) {
                    Err(error) if error.kind != ErrorKind::Os => return Err(error),
                    _ => {}
                }
            }
        }
        Ok(())
    }
}

/// One VM as ``decide`` sees it.
pub fn decision_vm(v: &VMView, s: &Settings) -> Vm {
    Vm {
        guarantee_mib: v.guarantee_mib,
        limit_mib: v.limit_mib,
        grant_mib: v.grant_mib(),
        used_mib: v.used_mib(),
        reached_mib: v.balloon_actual_mib.map(|actual| v.limit_mib - actual),
        held: v.state.held(s.restart_limit),
        asked: v.state.pending.as_ref().map(|p| Asked { grant_mib: v.limit_mib - p.target, at: p.at }),
    }
}

/// The first ``n`` characters of an error text, as records keep it.
fn clip(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}
