//! Overhead growth tests exercising the controller's growth pass on both running
//! fleets and the disk crate's published views.
use driver::doc::DocExt as _;
use controller::{Controller, Value};
use rusqlite::params;
use serde_json::{json, Value as Json};
use std::path::Path;

struct Fixture {
    root: tempfile::TempDir,
}
fn disk_err(e: multiplet_disk::Error) -> controller::Error {
    let mut error = driver::errors::Error::new(e.class(), e.to_string());
    error.errno = e.errno();
    controller::Error::from(error)
}

impl controller::effects::Backend for Fixture {
    fn name(&self) -> controller::Result<String> { Ok("test".into()) }
    fn capabilities(&self) -> controller::Result<Vec<String>> { Ok(vec![]) }
    fn advertised(&self) -> controller::Result<hostbase::hostops::Capabilities> {
        Ok(hostbase::hostops::Capabilities::default())
    }
    fn observe(&self, _request: &hostbase::hostops::Observe) -> controller::Result<Value> {
        Ok(Value::Null)
    }
    fn fleet_disk_growth(
        &self,
        platform_json: &str,
        fleet: &str,
        uid: &str,
    ) -> controller::Result<Option<controller::effects::DiskGrowthNotice>> {
        let config = serde_json::from_str(platform_json)
            .map_err(|e| controller::Error::type_error(e.to_string()))?;
        let Some(status) = multiplet_disk::disk_quota::fleet_status(Some(&config), uid).map_err(disk_err)? else {
            return Ok(None);
        };
        let Some(growth) = status.pointer("/overhead/growth") else {
            return Ok(None);
        };
        let Some(steps) = growth.get("steps").and_then(|v| v.as_number()).and_then(serde_json::Number::as_i128) else {
            return Ok(None);
        };
        let parsed = serde_json::from_value(growth.clone())
            .map_err(|e| controller::Error::type_error(e.to_string()))?;
        let incident = multiplet_disk::disk_quota::growth_incident(fleet, &parsed).map_err(disk_err)?;
        let encoded = serde_json::to_string(&incident)
            .map_err(|e| controller::Error::value(e.to_string()))?;
        let mut notice: controller::effects::DiskGrowthNotice = serde_json::from_str(&encoded)
            .map_err(|e| controller::Error::value(e.to_string()))?;
        notice.steps = steps;
        Ok(Some(notice))
    }
    fn fleet_disk_footprint(&self, platform_json: &str, uid: &str) -> controller::Result<Option<i128>> {
        let config = serde_json::from_str(platform_json)
            .map_err(|e| controller::Error::type_error(e.to_string()))?;
        let status = multiplet_disk::disk_quota::fleet_status(Some(&config), uid).map_err(disk_err)?;
        multiplet_disk::disk_quota::footprint_bytes(status.as_ref())
            .map_err(disk_err)?
            .map(|bytes| {
                bytes
                    .as_number()
                    .and_then(serde_json::Number::as_i128)
                    .ok_or_else(|| controller::Error::value("disk footprint must be an integer byte count"))
            })
            .transpose()
    }
}
impl Fixture {
    fn root(&self) -> &Path {
        self.root.path()
    }
    /// A connection of its own to the node's control database (autocommit).
    fn sql(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.root().join("control.sqlite")).unwrap()
    }
    /// The JSON text in the first column of each row.
    fn json_rows(&self, sql: &str, args: &[&str]) -> Vec<Value> {
        let db = self.sql();
        let mut query = db.prepare(sql).unwrap();
        query
            .query_map(rusqlite::params_from_iter(args), |r| r.get::<_, String>(0))
            .unwrap()
            .map(|r| driver::doc::loads(&r.unwrap()).unwrap())
            .collect()
    }
}
#[test]
#[ignore = "requires controller start/tick and nodecore health.incident_signals together"]
fn test_a_fleet_past_each_terabyte_raises_one_incident_and_is_never_stopped() {
    panic!("integration fixture requires both controller and nodecore");
}

fn fixture() -> Controller<Fixture> {
    let root = tempfile::tempdir().unwrap();
    let store = nodecore::storage::Store::new(root.path(), nodecore::intents::SCHEMA).unwrap();
    for name in ["big", "ok"] {
        let fleet =
            json!({"name":name,"uid":name,"phase":"running","generation":1,"spec":{"spec":{"state":"running"}}});
        store.connect(|db| {
            db.connection().execute(
                "INSERT INTO fleets(name,uid,generation,created,updated,workspace,observed) VALUES(?1,?1,1,0,0,'projects/'||?1,'live')",
                params![name],
            ).unwrap();
            db.connection().execute("INSERT INTO revisions(fleet,generation,spec,at) VALUES(?1,1,?2,0)", params![name, fleet["spec"].to_string()]).unwrap();
            // Running: the growth check looks only at fleets that are not settled.
            db.connection().execute("UPDATE fleets SET intent=?2 WHERE uid=?1", params![name, r#"{"requested":"running","effective":"running"}"#]).unwrap();
            Ok(())
        }).unwrap();
    }
    // The platform file the node was initialised with (the `backend` setting names it).
    let platform = root.path().join("platform.json");
    std::fs::write(&platform, json!({"hostRoot": root.path()}).to_string()).unwrap();
    store.connect(|db| Ok(::store::settings::set(db, "backend", &json!({"platform": platform}))?)).unwrap();
    Controller::new(store, Fixture { root })
}

#[test]
fn published_growth_drives_controller_incidents() {
    let c = fixture();
    let views = c.effects.root().join("disk-quota/fleets");
    let parts = json!({
        "captures": 900_000_000_000u64,
        "egress": 150_000_000_000u64,
        "journals": 2_000_000_000u64,
        "images": 17_000_000_000u64
    });
    let ticks = [
        (1u64, 1_069_000_000_000u64, 1usize),
        (1, 1_069_000_000_000, 1),
        (1, 1_069_000_000_000, 1),
        (2, 2_010_000_000_000, 2),
        (2, 2_010_000_000_000, 2),
    ];
    let mut now = 0.0;
    for (steps, bytes, expected_incidents) in ticks {
        let growth = json!({
            "steps": steps,
            "step_bytes": 1_000_000_000_000u64,
            "bytes": bytes,
            "parts": parts,
            "at": 1
        });
        for name in ["big", "ok"] {
            let value = if name == "big" { &growth } else { &Json::Null };
            multiplet_disk::exports::system::atomic_json(
                &views.join(format!("{name}.json")),
                &json!({"overhead": {"growth": value}}),
            )
            .unwrap();
        }
        now += 60.0;
        c.step_overhead_growth(now).unwrap();
        let events = c.effects.json_rows(
            "select json_array(fleet,json(body)) from events where kind='incident.storage_growth' order by rowid",
            &[],
        );
        assert_eq!(events.len(), expected_incidents);
        let last = (events.last().unwrap()).clone();
        assert_eq!(last[0], "big");
        assert_eq!(last[1]["severity"], "warning");
        assert_eq!(last[1]["passed_bytes"], expected_incidents as u64 * 1_000_000_000_000);
        assert!(last[1]["summary"].as_str().unwrap().contains("it keeps running"));

        for name in ["big", "ok"] {
            let fleet = c.fleet(name).unwrap();
            assert_eq!(fleet.phase, nodecore::phases::Phase::Running);
            assert_eq!(fleet.desired(), controller::fleet::RunState::Running);
        }
        assert!(c.effects.json_rows("select payload from operations where kind='stop'", &[]).is_empty());
        let body = c.effects.json_rows("select body from events order by rowid limit 1", &[]).pop().unwrap();
        let ordered = (body.item("growing").unwrap()).clone()
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(ordered, ["captures", "egress", "images", "journals"]);
    }
}

#[test]
fn disk_pressure_detects_a_single_byte_of_growth_in_a_large_footprint() {
    let c = fixture();
    let bytes = 1u64 << 53;
    let previous = json!({"big":[10,bytes],"ok":[10,bytes]});
    c.effects.sql().execute("INSERT INTO settings VALUES ('cold_growth', ?)", [previous.to_string()]).unwrap();
    for (name, used) in [("big", bytes + 1), ("ok", bytes)] {
        let view = c.effects.root().join(format!("disk-quota/fleets/{name}.json"));
        multiplet_disk::exports::system::atomic_json(&view, &json!({"used_bytes":used})).unwrap();
    }
    let mut stopped = false;
    c.stop_fastest_growing(11.0, 95.0, |action, payload| {
        assert_eq!(action, "stop");
        assert_eq!(payload.clone(), json!({"name":"big","reason":"disk_full"}));
        stopped = true;
        Ok(Value::Null)
    }).unwrap();
    assert!(stopped);
    let events = c.effects.json_rows("SELECT body FROM events WHERE kind='storage.pressure_stop'", &[]);
    assert_eq!((events[0]).clone(), json!({"percent":95.0,"bytes_per_s":1}));
}
