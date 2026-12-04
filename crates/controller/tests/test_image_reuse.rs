//! A fleet whose images are all in the store, prepared byte for byte: the reflink build it
//! asks the host for, the `image.json` it writes for each image, its events and its rows.
#[path = "support/store.rs"]
mod store;
#[path = "support/quiet.rs"]
mod quiet;
use controller::orchestration::builds::Seeds;
use std::collections::BTreeMap;
use ::controller::effects::*;
use ::controller::Controller;
use hostbase::hostops::{Operation, OperationResult};
use nodecore::storage::Database;
use serde_json::{json, Value};
use std::path::Path;

const TAG: &str = "img-sha256-1111111111111111111111111111111111111111111111111111111111111111";

/// A node whose host runs every build (a reflink of stored images) and answers with its
/// receipt; its build queue has every image the fleet names built.
struct Node;
impl ColdStore for Node {
    fn storage(&self, a: StorageAction, w: &Path, k: &str) -> kernel::Result<StorageAnswer> {
        quiet::Quiet.storage(a, w, k)
    }
}
impl Backend for Node {
    fn name(&self) -> controller::Result<String> {
        Ok("test".into())
    }
    fn capabilities(&self) -> controller::Result<Vec<String>> {
        Ok(vec!["cold_stop".into()])
    }
    fn advertised(&self) -> controller::Result<hostbase::hostops::Capabilities> {
        Ok(serde_json::from_value(json!({"capabilities": ["cold_stop"]})).unwrap())
    }
    fn observe(&self, _: &hostbase::hostops::Observe) -> controller::Result<Value> {
        unreachable!("no fleet is observed here")
    }
}
impl OperationDriver for Node {
    fn call(&self, request: &Operation) -> Result<OperationResult, DriverError> {
        assert!(matches!(request.operation, hostbase::hostops::Lifecycle::Build(_)), "{request:?}");
        let request = serde_json::to_value(request).unwrap();
        let receipt = nodecore::authority::receipt(&nodecore::authority::NodeHost, &request, &Default::default()).unwrap();
        Ok(serde_json::from_value(json!({"status": "prepared", "operation_id": "op", "retirement_verified": true, "execution_receipt": receipt})).unwrap())
    }
}
impl FleetBuilds<Database> for Node {
    fn digests(&self) -> controller::Result<Value> {
        Ok(Value::Null)
    }
    fn seeds_of(&self, _: &Value) -> controller::Result<Seeds> {
        Ok(Seeds::new())
    }
    /// Every image names a stored tag: nothing is queued and each resolves to its tag.
    fn enqueue_fleet(&self, _: &Database, _: &str, images: &serde_json::Map<String, Value>, _: &Seeds) -> controller::Result<BTreeMap<String, String>> {
        Ok(images.iter().map(|(name, image)| (name.clone(), image["image"].as_str().unwrap().to_owned())).collect())
    }
    fn resolve_tags(&self, _: &serde_json::Map<String, Value>, _: &Seeds) -> controller::Result<BTreeMap<String, String>> {
        unreachable!("tags are resolved when the fleet is queued")
    }
    fn requeue(&self, _: &Database, _: &str, _: Option<&str>, _: f64) -> controller::Result<bool> {
        unreachable!("no build failed here")
    }
    fn build_tick(&self, _: f64) -> controller::Result<()> {
        unreachable!("no pass runs here")
    }
}
impl Images<Database> for Node {
    fn build_status(&self, _: &str, _: Option<&Database>) -> controller::Result<controller::orchestration::builds::BuildStatus> {
        unreachable!("no build is submitted here")
    }
    fn shared_reason(&self, _: &str, _: bool) -> String {
        unreachable!("no build failed here")
    }
    fn redrive_at(&self, _: Option<&str>, _: i64, _: f64) -> Option<f64> {
        unreachable!("no build failed here")
    }
    /// The node's reflink-only build: every tag is in the store.
    fn reflink_payload(&self, tags: &BTreeMap<String, String>) -> controller::Result<Value> {
        Ok(json!({"internet": true, "tags": tags, "build": [], "sizing": {"vcpu": 8, "cpuQuota": 4, "memoryMiB": 32768}}))
    }
}
impl HostImages for Node {
    fn evict_image(&self, _: &str) -> kernel::Result<u64> {
        unreachable!("no image is evicted here")
    }
    fn image_host_ready(&self) -> kernel::Result<()> {
        Ok(())
    }
    fn dataset_images(&self) -> std::sync::Arc<nodecore::datasets::ImageFn> {
        std::sync::Arc::new(|_, _| Err(kernel::Error::control("no dataset image here").into()))
    }
}
impl Exports for Node {
    fn mount_exports(&self, _: &Path) -> kernel::Result<std::collections::BTreeMap<String, String>> {
        Ok(Default::default())
    }
    fn let_go(&self, _: &Path) -> Box<dyn FnOnce() + Send> {
        Box::new(|| ())
    }
}

/// Fleet `f` (to run, not prepared) whose image `worker` is [`TAG`], stored and built by
/// `built_by`: what preparing it answers, its `image.json`, then the rows it wrote.
fn prepared(built_by: &str) -> String {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let images = nodecore::imagestore::ImageStore::new(root).unwrap();
    let record = nodecore::imagestore::ImageRecord { base: Some("golden".into()), config: json!({}), built_by: Some(built_by.into()), at: Some(1.0), ..Default::default() };
    images.put(TAG, &record).unwrap();
    std::fs::create_dir_all(images.root.join(TAG)).unwrap();
    std::fs::write(images.root.join(TAG).join("root.ext4"), [1; 4096]).unwrap();
    std::fs::write(images.root.join(TAG).join("manifest.json"), "{}").unwrap();
    let store = store::node(root);
    let spec = json!({"spec": {"vms": [{"id": "w0", "image": "worker"}], "agents": [{"id": "a0", "vm": "w0"}], "images": {"worker": {"image": TAG}}}});
    store
        .connect(|db| {
            quiet::fleet(db.connection(), root, "f", "running", "stopped", &spec);
            db.connection().execute("INSERT OR REPLACE INTO revisions(fleet,generation,spec,at) VALUES('f',1,?1,0)", [spec.to_string()]).unwrap();
            Ok(())
        })
        .unwrap();
    let c = Controller::new(store, Node);
    // The submit that recorded it staged its authority snapshot.
    c.connect(|db| c.stage_control(db, "f", None)).unwrap();
    let answer = match c.build_images(&c.fleet("f").unwrap()) {
        Ok(()) => "prepared".to_string(),
        Err(e) => format!("{} {}", e.class, e.text),
    };
    let image = std::fs::read_to_string(root.join("projects/f/images/worker/image.json")).unwrap_or_else(|e| e.to_string());
    let mut out = vec![answer, format!("image.json {image}")];
    let rows = |sql: &str| -> Vec<String> {
        c.connect(|db| {
            let mut rows = db.connection().prepare(sql).unwrap();
            Ok(rows.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect())
        })
        .unwrap()
    };
    for sql in [
        "SELECT 'fleet prepared='||prepared FROM fleets",
        "SELECT 'operation '||kind||' '||status||' '||payload FROM operations ORDER BY rowid",
        "SELECT 'event '||kind||' '||body FROM events WHERE kind NOT IN ('spec.changed','control.changed') ORDER BY seq",
    ] {
        out.extend(rows(sql));
    }
    let text = regex::Regex::new("[0-9a-f]{32}").unwrap().replace_all(&out.join("\n").replace(TAG, "TAG"), "ID").into_owned();
    regex::Regex::new(r"1[0-9]{9}(\.[0-9]+)?").unwrap().replace_all(&text, "NOW").into_owned()
}

/// Recorded on the code before the bodies were typed.
const PINS: &[(&str, &str)] = &[
    ("built by this fleet", r#"prepared
image.json {"reused":true,"tag":"TAG"}

fleet prepared=1
operation build done {"build":[],"internet":true,"sizing":{"cpuQuota":4,"memoryMiB":32768,"vcpu":8},"tags":{"worker":"TAG"}}
event operation.completed {"kind":"build","operation":"ID"}
event image.reused {"cached":false,"image":"worker","tag":"TAG"}
event fleet.stage {"previous":"submitted","since_previous_s":0.0,"since_submitted_s":0.0,"stage":"built"}"#),
    ("built by another fleet", r#"prepared
image.json {"reused":true,"tag":"TAG"}

fleet prepared=1
operation build done {"build":[],"internet":true,"sizing":{"cpuQuota":4,"memoryMiB":32768,"vcpu":8},"tags":{"worker":"TAG"}}
event operation.completed {"kind":"build","operation":"ID"}
event image.reused {"cached":true,"image":"worker","tag":"TAG"}
event fleet.stage {"previous":"submitted","since_previous_s":0.0,"since_submitted_s":0.0,"stage":"built"}"#),
];

#[test]
fn stored_images_are_reused_as_pinned() {
    let got = [("built by this fleet", prepared("f")), ("built by another fleet", prepared("other"))];
    if std::env::var_os("PIN_PRINT").is_some() {
        for (name, out) in &got {
            println!("    ({name:?}, r#\"{out}\"#),");
        }
    }
    assert_eq!(got.len(), PINS.len());
    for ((name, out), (pinned, want)) in got.iter().zip(PINS) {
        assert_eq!(name, pinned);
        assert_eq!(out, want, "{name}");
    }
}

#[test]
fn preparing_images_reports_the_unreadable_image_store() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let store = store::node(root);
    let spec = json!({"spec":{"images":{"first":{"image":TAG},"later":{"image":TAG}}}});
    store.connect(|db| {
        quiet::fleet(db.connection(), root, "f", "running", "stopped", &spec);
        Ok(())
    }).unwrap();
    let images = nodecore::imagestore::ImageStore::new(root).unwrap();
    std::fs::write(&images.manifest_path, "{").unwrap();
    let expected = controller::Error::from(images.has(TAG).unwrap_err());
    let c = Controller::new(store, Node);
    let actual = c.prepare_images(&c.fleet("f").unwrap(), root).unwrap_err();
    assert_eq!((actual.class, actual.text), (expected.class, expected.text));
}
