//! What `prepare-switch` and `switch-upgrade` report (RELEASE.md, "Node upgrade
//! contract"): a progress line on stderr at least every 10 s, and one summary line on
//! stdout at the end, with the exit code it states.
use serde_json::{json, Value};
use std::{
    io::Write,
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// Exit codes.
pub const DONE: u8 = 0;
/// Refused or failed; the release that was serving still serves, unchanged.
pub const UNCHANGED: u8 = 1;
/// The switch failed and so did its recovery: services are stopped.
pub const STOPPED: u8 = 3;

struct State {
    step: String,
    since: Instant,
    steps: Vec<(String, f64)>,
    done: bool,
}

#[derive(Clone)]
pub struct Run {
    started: Instant,
    state: Arc<Mutex<State>>,
    pub from: Arc<Mutex<Option<String>>>,
    pub stopped_at: Arc<Mutex<Option<Instant>>>,
    pub verified_at: Arc<Mutex<Option<Instant>>>,
    pub usage: Arc<Mutex<Option<Value>>>,
    /// What the command did (`swap`: the programs that differ and the services restarted).
    pub detail: Arc<Mutex<Option<Value>>>,
    /// The exit code of a failure, set where the switch knows it (default `UNCHANGED`).
    pub exit: Arc<Mutex<u8>>,
    /// The switch's durable record of its steps (`journal`).
    journal: Arc<Mutex<Option<(std::path::PathBuf, Value)>>>,
}

impl Run {
    /// Start the heartbeat: the current step on stderr every 5 s.
    pub fn start(first: &str) -> Run {
        let now = Instant::now();
        let run = Run {
            started: now,
            state: Arc::new(Mutex::new(State { step: first.into(), since: now, steps: vec![], done: false })),
            from: Arc::default(),
            stopped_at: Arc::default(),
            verified_at: Arc::default(),
            usage: Arc::default(),
            detail: Arc::default(),
            exit: Arc::new(Mutex::new(UNCHANGED)),
            journal: Arc::default(),
        };
        let beat = run.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(5));
            let state = beat.state.lock().unwrap();
            if state.done {
                return;
            }
            let _ = writeln!(std::io::stderr().lock(), "{}", json!({"progress": state.step, "done": null, "total": null, "elapsed_s": round(beat.started.elapsed())}));
        });
        run
    }

    /// The current step ends and `next` begins.
    pub fn step(&self, next: &str) {
        let mut state = self.state.lock().unwrap();
        let ended = std::mem::replace(&mut state.step, next.into());
        let took = round(state.since.elapsed());
        state.steps.push((ended, took));
        if let Some((path, record)) = self.journal.lock().unwrap().as_mut() {
            record["steps"].as_array_mut().expect("steps").push(json!([state.steps.last().unwrap().0, took]));
            record["now"] = json!(next);
            let _ = write_durably(path, record);
        }
        state.since = Instant::now();
        let _ = writeln!(std::io::stderr().lock(), "{}", json!({"progress": next, "done": null, "total": null, "elapsed_s": round(self.started.elapsed())}));
    }

    /// Keep the original endpoints across retries, even after target activation.
    pub fn journal(&self, path: &Path, from: &str, to: &str) -> std::io::Result<()> {
        let record = json!({"from": from, "to": to, "pid": std::process::id(), "now": "start", "steps": []});
        write_durably(path, &record)?;
        *self.journal.lock().unwrap() = Some((path.to_path_buf(), record));
        Ok(())
    }

    /// The switch ended with services running (on either release): the record goes.
    pub fn close_journal(&self) {
        if let Some((path, _)) = self.journal.lock().unwrap().take() {
            let _ = std::fs::remove_file(&path);
            if let Some(dir) = path.parent() {
                let _ = std::fs::File::open(dir).and_then(|d| d.sync_all());
            }
        }
    }

    /// Print the summary on stdout and return its exit code.
    pub fn finish(&self, command: &str, from: Option<&str>, to: &str, root: &Path, control: Option<&Path>, exit: u8, error: Option<String>) -> u8 {
        self.step("end");
        let mut state = self.state.lock().unwrap();
        state.done = true;
        let steps: serde_json::Map<String, Value> = state.steps.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
        let drained = match (*self.stopped_at.lock().unwrap(), *self.verified_at.lock().unwrap()) {
            (Some(a), Some(b)) => Some(round(b - a)),
            (Some(a), None) => Some(round(a.elapsed())),
            _ => None,
        };
        let active = super::current(&root.join("app"));
        let holds = control.map(|c| match node::hold::read_state_dir(c) {
            Ok(h) => json!({"operator_hold": h.operator_hold, "maintenance": h.maintenance}),
            Err(e) => json!({"error": e}),
        });
        let original = self.from.lock().unwrap();
        let from = original.as_deref().or(from);
        let units = super::inventory::SERVICES;
        let verified = exit != STOPPED && self.verified_at.lock().unwrap().is_some();
        let serving = verified || control.is_some() && std::process::Command::new("systemctl")
            .arg("is-active").args(units.iter().map(|s| s.unit)).output().is_ok_and(|status| {
                let states = String::from_utf8_lossy(&status.stdout);
                status.status.success() && states.lines().eq(units.iter().map(|_| "active"))
            });
        println!("{}", json!({"summary": {
            "command": command, "ok": exit == DONE, "exit": exit, "from": from, "to": to,
            "active": active, "serving": serving, "elapsed_s": round(self.started.elapsed()),
            "drained_s": drained, "steps": steps, "usage_import": *self.usage.lock().unwrap(),
            "holds": holds, "detail": self.detail.lock().unwrap().clone(), "error": error,
        }}));
        exit
    }
}

fn write_durably(path: &Path, record: &Value) -> std::io::Result<()> {
    use std::io::Write;
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    temp.write_all(record.to_string().as_bytes())?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|e| e.error)?;
    std::fs::File::open(dir)?.sync_all()
}

fn round(d: Duration) -> f64 {
    (d.as_secs_f64() * 100.0).round() / 100.0
}
