//! Meter fixtures with a controlled clock, boot identity, and filesystem.

#![allow(dead_code)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use multiplet_meter::authority::{self, Permission};
use multiplet_meter::effects::heartbeat::Recorder;
use multiplet_meter::effects::log as effects_log;
use multiplet_meter::effects::{capture, fold};
use multiplet_meter::execution_meter::{Meter, Receipt, View};
use multiplet_meter::usage::UsageView;
use serde::{de::DeserializeOwned, Serialize};
pub use serde_json::{json, Value as Json};

pub const WALL0: f64 = 1_700_000_000.0;

pub fn j(text: &str) -> Json {
    serde_json::from_str(text).expect("test JSON")
}

/// A JSON value as one of the meter's typed inputs.
pub fn typed<T: DeserializeOwned>(value: &Json) -> T {
    serde_json::from_value(value.clone()).expect("a typed value")
}

pub fn rounded(value: f64, places: i32) -> f64 {
    format!(
        "{:.*}",
        usize::try_from(places).expect("nonnegative decimal places"),
        value
    )
    .parse()
    .unwrap()
}

pub fn almost(a: f64, b: f64, places: i32) {
    assert!(
        a == b || rounded((a - b).abs(), places) == 0.0,
        "{a} != {b} within {places} places"
    );
}

pub fn number(view: &impl Serialize, key: &str) -> f64 {
    let value = serde_json::to_value(view).unwrap();
    value[key].as_f64().or_else(|| value[key].as_str()?.parse().ok()).expect("a number")
}

pub struct World {
    pub tmp: tempfile::TempDir,
    pub root: PathBuf,
    pub t: Arc<Mutex<f64>>,
    pub boot: String,
    pub in_node: bool,
    pub clocked: Vec<PathBuf>,
    pub receipts: HashMap<String, Receipt>,
    pub meter: Meter,
}

impl World {
    pub fn new(in_node: bool) -> World {
        let tmp = tempfile::tempdir().expect("a temporary directory");
        let root = tmp.path().to_path_buf();
        if in_node {
            std::fs::write(root.join("control.sqlite"), b"").unwrap();
        }
        let t = Arc::new(Mutex::new(1000.0));
        let mut world = World {
            tmp,
            root,
            t,
            boot: "boot-1".to_string(),
            in_node,
            clocked: Vec::new(),
            receipts: HashMap::new(),
            meter: Meter::new(),
        };
        let log = world.log("f");
        world.set_clock(&log);
        world
    }

    pub fn now(&self) -> f64 {
        *self.t.lock().unwrap()
    }

    pub fn advance(&self, seconds: f64) {
        *self.t.lock().unwrap() += seconds;
    }

    pub fn clock(&self) -> Arc<dyn Fn() -> f64 + Send + Sync> {
        let t = self.t.clone();
        Arc::new(move || *t.lock().unwrap())
    }

    pub fn log(&self, fleet: &str) -> PathBuf {
        if self.in_node {
            capture::log_path(&self.root)
        } else {
            capture::log_path(&self.work_path(fleet))
        }
    }

    pub fn set_clock(&mut self, log: &Path) {
        if !self.clocked.contains(&log.to_path_buf()) {
            self.clocked.push(log.to_path_buf());
        }
        let (t, wall) = (self.t.clone(), self.t.clone());
        effects_log::use_clock(
            log,
            &self.boot,
            Arc::new(move || (*t.lock().unwrap() * 1e9).round_ties_even() as i128),
        );
        effects_log::use_wall(log, Arc::new(move || WALL0 + *wall.lock().unwrap()));
    }

    pub fn set_boot(&mut self, boot: &str) {
        self.boot = boot.to_string();
        for log in self.clocked.clone() {
            self.set_clock(&log);
        }
    }

    fn work_path(&self, fleet: &str) -> PathBuf {
        match fleet.strip_prefix('/') {
            Some(rest) => self.root.join(rest),
            None => self.root.join("projects").join(fleet),
        }
    }

    pub fn work(&mut self, fleet: &str) -> PathBuf {
        let work = self.work_path(fleet);
        std::fs::create_dir_all(work.join("runtime")).unwrap();
        if !self.in_node {
            let log = capture::log_path(&work);
            self.set_clock(&log);
        }
        work
    }

    pub fn grant(&mut self, fleet: &str, uid: &str) -> Permission {
        Permission { uid: uid.into(), workspace: self.work(fleet), ..Permission::default() }
    }

    pub fn beat(&self) -> bool {
        Recorder::new(&self.root, false).beat().expect("a heartbeat")
    }

    pub fn view(&mut self, fleet: &str) -> UsageView {
        self.beat();
        let work = self.work(fleet);
        self.meter
            .view(&work, View::default())
            .unwrap()
            .expect("a counter")
    }

    pub fn live(&mut self, fleet: &str) -> UsageView {
        let work = self.work(fleet);
        self.meter
            .view(&work, View { live: true, ..View::default() })
            .unwrap()
            .expect("a counter")
    }

    pub fn write_authority(&mut self, fleet: &str, snapshot: &Json) {
        let work = self.work(fleet);
        let mut snapshot = snapshot.clone();
        if let Some(effective) = snapshot.get("effective").cloned() {
            let defaults = json!({"mode": "managed", "requested": effective, "constraints": [], "generation": 1, "sequence": 1, "workspace": work});
            for (key, value) in defaults.as_object().unwrap() {
                snapshot.as_object_mut().unwrap().entry(key).or_insert(value.clone());
            }
        }
        self.write_raw_authority(&work, &snapshot);
    }

    pub fn write_raw_authority(&self, work: &Path, snapshot: &Json) {
        let path = authority::path(&work).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        match snapshot {
            Json::String(text) => std::fs::write(&path, text).unwrap(),
            other => multiplet_kernel::fs::atomic_json(&path, other).unwrap(),
        }
    }

    pub fn config(&self) -> Json {
        json!({"hostRoot": self.root.join("host")})
    }

    pub fn request(&mut self, op: &Json) -> Json {
        let fleet = op["fleet"].as_str().unwrap_or("f").to_string();
        let work = self.work(&fleet);
        let or = |key: &str, default: Json| op.get(key).cloned().unwrap_or(default);
        let mut request = json!({
            "workspace": work,
            "operation": or("operation", json!("start")),
            "operation_id": or("operation_id", json!("b".repeat(32))),
            "fleet_uid": or("uid", json!("u1")),
        });
        if !op.get("permission").is_some_and(Json::is_null) {
            let mut permission = json!({"version": 1, "generation": 1, "uid": or("uid", json!("u1")), "workspace": work, "epoch": or("epoch", json!(1))});
            if let Some(extra) = op["permission_extra"].as_object() {
                for (k, v) in extra {
                    permission[k] = v.clone();
                }
            }
            request["permission"] = permission;
        }
        request
    }
}

pub fn replay_fold(log: &Path) -> String {
    String::from_utf8(fold::encode(&fold::replay(log).unwrap())).unwrap()
}
