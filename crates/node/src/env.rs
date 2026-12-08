//! The controller's environment on a real node state directory. Read paths first:
//! Views (controller::orchestration::views::FleetViews), Rows and Clock.
use controller::orchestration::builds::Seeds;
use std::collections::BTreeMap;
use driver::doc::DocExt as _;
use controller::{Result, Value};
use serde_json::Map;
use std::path::{Path, PathBuf};
use nodecore::storage::Database;

/// Typed records to JSON values and back at the controller boundary.
pub mod values {
    use serde_json::Value;
    /// A typed record as a JSON value.
    pub fn of<T: serde::Serialize + ?Sized>(value: &T) -> controller::Result<Value> {
        Ok(serde_json::to_value(value).map_err(kernel::Error::from)?)
    }
    /// A JSON value as a typed record.
    pub fn typed<T: serde::de::DeserializeOwned>(value: &Value) -> controller::Result<T> {
        Ok(T::deserialize(value).map_err(kernel::Error::from)?)
    }

}

pub struct NodeEnv {
    pub store: nodecore::storage::Store,
    backend_kind: Option<String>,
    pub meter: multiplet_meter::execution_meter::Meter,
    /// A fixed time for the environment's own clock readings (its build queue, in a
    /// test); the system clock if None. The controller reads the wall clock.
    pub fixed_clock: Option<f64>,
    platform: std::sync::OnceLock<Value>,
    /// NodePlatform._digests, computed once per controller.
    digests: std::sync::OnceLock<Value>,
}

impl NodeEnv {
    /// The node at ``state`` (its control.sqlite, effects log and projects).
    pub fn open(state: impl Into<PathBuf>) -> Result<NodeEnv> {
        // Store::open: a database that cannot be read fails there, before the writer lock
        // leaves a file beside it (SR-09: a corrupt state creates nothing).
        let store = nodecore::storage::Store::open(state.into()).map_err(controller::Error::from)?;
        if store.root.join("control.sqlite").exists()
            && store.connect(|db| Ok(::store::outbox::needs_reconcile(db)?)).unwrap_or(true)
        {
            store
                .locked(|| {
                    store.connect(|db| {
                        controller::orchestration::intents::rebuild_heads(db)?;
                        Ok(::store::outbox::republish_stops(db)?)
                    })
                })
                .map_err(controller::Error::from)?;
        }
        let backend = store.setting("backend", Default::default()).map_err(controller::Error::from)?;
        let backend_kind = backend.get("kind").and_then(|v| v.as_str()).map(str::to_owned);
        let platform_path = backend.get("platform").and_then(|v| v.as_str()).filter(|p| !p.is_empty()).map(str::to_owned);
        let meter = multiplet_meter::execution_meter::Meter::new();
        let env = NodeEnv { store, backend_kind, meter, fixed_clock: None, platform: std::sync::OnceLock::new(), digests: std::sync::OnceLock::new() };
        env.refuse_unimported(platform_path.as_deref())?;
        let dir = env.config_store().dir().to_path_buf();
        if multiplet_config::bound().as_ref() != Some(&dir) {
            multiplet_config::bind(&dir, None);
        }
        Ok(env)
    }

    pub(crate) fn views(&self) -> controller::orchestration::views::FleetViews<'_> {
        controller::orchestration::views::FleetViews { store: &self.store, backend_kind: self.backend_kind.clone(), meter: Some(self.meter.clone()) }
    }
}

impl NodeEnv {
    /// The node's wall clock, or the fixed time of a test.
    pub fn clock(&self) -> f64 {
        self.fixed_clock.unwrap_or_else(kernel::clock::wall_time)
    }
}

/// The controller over this node: its control database and this environment.
pub fn controller(env: NodeEnv) -> controller::Controller<NodeEnv> {
    controller::Controller::new(env.store.clone(), env)
}

/// Read a platform file if it exists on disk.
fn read_platform_file(path: &str) -> Result<Option<Value>> {
    let Ok(text) = std::fs::read_to_string(path) else { return Ok(None) }; // platform_config reports it
    let platform = serde_json::from_str(&text).map_err(|e| err("ControlError", format!("platform config {path}: {e}")))?;
    Ok(Some(platform))
}

/// The platform file a node's backend setting names, with its path, if it can be read.
fn platform_of(state: &Path) -> Result<Option<(String, Value)>> {
    let backend = nodecore::storage::Store::open(state).map_err(controller::Error::from)?.setting("backend", Default::default()).map_err(controller::Error::from)?;
    let path = backend.as_object().and_then(|d| d.get("platform").and_then(|v| v.as_str()).filter(|p| !p.is_empty()).map(str::to_string));
    let Some(path) = path else { return Ok(None) };
    let Some(platform) = read_platform_file(&path)? else { return Ok(None) };
    Ok(Some((path, platform)))
}

/// Move a node's platform-file values into its store: at init, service start and
/// `multiplet config import` (`force`) only; the store wins (multiplet_config::store).
pub fn import_node(state: &Path, force: bool) -> Result<Option<multiplet_config::store::Import>> {
    let Some((path, platform)) = platform_of(state)? else { return Ok(None) };
    let store = multiplet_config::store::Store::of_node(state);
    store.import(&platform, &path, force).map(Some).map_err(|e| err("ControlError", format!("config store: {e}")))
}

impl NodeEnv {
    /// The platform file the backend setting names, if any.
    fn platform_path(&self) -> Result<Option<String>> {
        let backend = self.store.setting("backend", Default::default()).map_err(controller::Error::from)?;
        Ok(backend.as_object().and_then(|b| b.get("platform")).and_then(|v| v.as_str()).filter(|p| !p.is_empty()).map(str::to_string))
    }

    /// This node's configuration store (`<state>/config`).
    pub fn config_store(&self) -> multiplet_config::store::Store {
        multiplet_config::store::Store::of_node(&self.store.root)
    }

    /// Opening a node imports nothing (init and service start do): it refuses while the
    /// platform file holds values the store has never recorded, rather than run on defaults.
    /// Reuses the already-opened `platform_path` and caches the validated platform file
    /// in `self.platform` to avoid a second `Store::open()` and disk parse per request.
    fn refuse_unimported(&self, platform_path: Option<&str>) -> Result<()> {
        let Some(path) = platform_path else { return Ok(()) };
        let Some(platform) = read_platform_file(path)? else { return Ok(()) };
        let pending = self.config_store().pending(&platform).map_err(|e| err("ControlError", format!("config store: {e}")))?;
        if !pending.is_empty() {
            return Err(err("ControlError", format!("{path}: {} not yet imported into the config store; start the node service or run `multiplet config import`", pending.join(", "))));
        }
        let _ = self.platform.set(platform);
        Ok(())
    }

    /// ``NodePlatform.config``: the node's platform file (paths, identity, capacity and
    /// models; tunables live in the configuration store), or {} without one. A
    /// configured file that cannot be read is an error, never a silent fallback.
    pub fn platform_config(&self) -> Result<&Value> {
        if let Some(cached) = self.platform.get() { return Ok(cached); }
        let config = match self.platform_path()? {
            None => Value::Object(Map::new()),
            Some(path) => {
                let cannot = |e: String| crate::env::err("ControlError", format!("cannot read platform config {path}: {e}"));
                driver::system::read_platform(std::path::Path::new(&path)).map_err(|e| cannot(e.to_string()))?
                    .ok_or_else(|| cannot("no such file".into()))?
            }
        };
        Ok(self.platform.get_or_init(|| config))
    }

    /// ``NodePlatform.digests``: sha256 of the platform files every image is built from
    /// (B15), or None without a platform config. Each digest is cached in settings
    /// against the file's (size, mtime_ns, inode) and recomputed only when that changes,
    /// or when it was hashed within RACY_NS of its last change. Once per controller.
    pub fn platform_digests(&self) -> Result<Value> {
        use std::os::unix::fs::MetadataExt;
        const RACY_NS: i128 = 2_000_000_000;
        if let Some(cached) = self.digests.get() { return Ok(cached.clone()); }
        let config = self.platform_config()?;
        let backend = self.store.setting("backend", Value::Null).map_err(controller::Error::from)?;
        let configured = backend.as_object().and_then(|b| b.get("platform")).is_some_and(multiplet_spec::json::truthy);
        if !configured {
            let _ = self.digests.set(Value::Null);
            return Ok(Value::Null);
        }
        let text = |key: &str| config.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
        let mut cache = match self.store.setting("platform_digests", Value::Object(Map::new())).map_err(controller::Error::from)? {
            Value::Object(d) => d,
            _ => Map::new(),
        };
        let (mut digests, mut changed) = (Map::new(), false);
        for key in ["goldenImage", "guestBoot", "guestWatch"] {
            // imagestore.guest_watch_path: guestWatch, else aff-watch beside guestBoot.
            let path = if key == "guestWatch" {
                text("guestWatch").or_else(|| text("guestBoot").map(|b| {
                    std::path::Path::new(&b).with_file_name("aff-watch").to_string_lossy().into_owned()
                }))
            } else {
                text(key)
            };
            let Some(path) = path else { continue };
            let Ok(stat) = std::fs::metadata(&path) else {
                // Non-filesystem OCI image references (e.g. `registry/repo/image:tag` or `@sha256:...`)
                // hash the reference itself so build cache tags stay deterministic on container targets.
                if key == "goldenImage" && !path.starts_with('/') && path.contains(':') {
                    use sha2::{Digest, Sha256};
                    let sha: String = Sha256::digest(path.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
                    digests.insert(key.to_owned(), Value::String(sha));
                } else {
                    // Absent on this machine: hash in the absence, so the tag changes once it exists.
                    digests.insert(key.to_owned(), Value::Null);
                }
                continue;
            };
            let mtime_ns = stat.mtime() as i128 * 1_000_000_000 + stat.mtime_nsec() as i128;
            let num = |n: i128| Value::Number(n.to_string().parse().expect("integer JSON number"));
            let signature = Value::Array(vec![num(stat.size() as i128), num(mtime_ns), num(stat.ino() as i128)]);
            let cached = cache.get(&path).and_then(Value::as_object).cloned();
            let fresh = cached.as_ref().is_some_and(|c| {
                c.get("signature") == Some(&signature) && !c.get("racy").is_some_and(multiplet_spec::json::truthy)
            });
            let sha = if fresh {
                cached.unwrap().get("sha256").cloned().unwrap_or(Value::Null)
            } else {
                let sha = sha256_file(std::path::Path::new(&path))?;
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as i128).unwrap_or(0);
                let entry = serde_json::json!({
                    "signature": signature,
                    "sha256": sha,
                    "racy": now - mtime_ns < RACY_NS,
                });
                cache.insert(path, entry);
                changed = true;
                Value::String(sha)
            };
            digests.insert(key.to_owned(), sha);
        }
        if changed {
            self.store.set("platform_digests", &Value::Object(cache)).map_err(controller::Error::from)?;
        }
        let out = if digests.is_empty() { Value::Null } else { Value::Object(digests) };
        let _ = self.digests.set(out.clone());
        Ok(out)
    }
}

/// Compute the lowercase hex SHA-256 digest of a file by streaming it in 1 MiB chunks
/// (golden images are gigabytes).
fn sha256_file(path: &std::path::Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut file = std::fs::File::open(path).map_err(|e| controller::Error::from(driver::errors::Error::io(e, Some(path))))?;
    let (mut hasher, mut buffer) = (Sha256::new(), vec![0u8; 1 << 20]);
    loop {
        let n = file.read(&mut buffer).map_err(|e| controller::Error::from(driver::errors::Error::io(e, Some(path))))?;
        if n == 0 { break; }
        hasher.update(&buffer[..n]);
    }
    Ok(hasher.finalize().iter().map(|b| format!("{b:02x}")).collect())
}


/// A verb as the node runs it, the one entry of the CLI and the node APIs: the node's own
/// reports (`health`, the same answer as GET /health; `overview`; `inspect`) are answered
/// here once the controller knows the verb and its payload, every other verb by the controller.
pub fn command(c: &controller::Controller<NodeEnv>, action: &str, payload: Option<&Value>, caller: Option<&str>)
               -> std::result::Result<Value, controller::effects::FleetError> {
    if !matches!(action, "health" | "overview" | "inspect") {
        return c.command(action, payload, caller);
    }
    let payload = controller::command_payload(action, payload)?;
    let report = match action {
        "health" => crate::healthz::report(&c.store.root).map_err(controller::Error::from),
        "overview" => nodecore::inspection::overview(&c.effects).map_err(controller::Error::from),
        _ => payload.item("name").map_err(controller::Error::from).and_then(|name| {
            let name = name.as_str().map_or_else(|| std::borrow::Cow::Owned(name.to_string()), std::borrow::Cow::Borrowed);
            c.effects.inspect(&name).map_err(controller::Error::from)
        }),
    };
    Ok(report?)
}

impl NodeEnv {
    /// The host driver's socket, `<hostRoot>/control.sock`.
    pub(crate) fn host_socket(&self) -> Result<PathBuf> {
        let platform = self.platform_config()?;
        let host = platform.item("hostRoot").map_err(controller::Error::from)?;
        Ok(driver::driver::path_of(host).map_err(controller::Error::from)?.join("control.sock"))
    }
    /// Run `body` against the configured host driver command client (default timeout: 300s).
    pub(crate) fn with_command<T>(&self, body: impl FnOnce(&nodecore::backends::Command) -> Result<T>) -> Result<T> {
        let config = self.store.setting("backend", Value::Null).map_err(controller::Error::from)?;
        let timeout = match config.get("timeout") {
            None => Some(300.0),
            Some(timeout) if timeout.is_null() => None,
            Some(timeout) => Some(timeout.as_f64().ok_or_else(|| controller::Error::from(nodecore::Error::value("invalid driver timeout")))?),
        };
        body(&nodecore::backends::Command::new(&self.host_socket()?, timeout))
    }
}

/// Dispatch one operation through the host driver.
impl controller::effects::OperationDriver for NodeEnv {
    fn call(&self, request: &hostbase::hostops::Operation) -> std::result::Result<hostbase::hostops::OperationResult, controller::effects::DriverError> {
        Ok(self.with_command(|backend| backend.call(request).map_err(controller::Error::from))?)
    }
    /// The host's collector (`nodecore::jobs`) wakes the fleet when the job ends, if the
    /// host lists ended jobs (`job_ended`); otherwise the full pass collects it.
    fn watch(&self, request: &hostbase::hostops::Operation, fleet: &str) {
        let listed = self.with_command(|b| Ok(b.capabilities().map_err(controller::Error::from)?.iter().any(|c| c == "job_ended")));
        if let (Ok(socket), Ok(true)) = (self.host_socket(), listed) {
            nodecore::jobs::watch(&socket, &self.store.root, &request.operation_id, fleet);
        }
    }
}

/// The node's backend (controller.backend): ``command``, the host driver over the driver
/// protocol.
impl controller::effects::Backend for NodeEnv {
    fn name(&self) -> Result<String> {
        Ok("command".to_string())
    }
    fn capabilities(&self) -> Result<Vec<String>> {
        self.with_command(|backend| {
            Ok(backend.capabilities().map_err(controller::Error::from)?)
        })
    }
    fn advertised(&self) -> Result<hostbase::hostops::Capabilities> {
        self.with_command(|backend| Ok(backend.advertised()?))
    }
    fn observe(&self, request: &hostbase::hostops::Observe) -> Result<Value> {
        let request = hostbase::hostops::Request::Observe(request.clone());
        self.with_command(|backend| backend.ask(&request).map_err(controller::Error::from))
    }
    fn vm_alive(&self, work: &Path, vm_id: &str) -> Result<bool> {
        Ok(resources::vms::record::read(work, vm_id)?.alive())
    }
    fn wireguard_report(&self, work: &Path) -> Option<controller::effects::WireguardReport> {
        network::record::read(work)
            .ok()
            .and_then(|n| n.wireguard)
            .and_then(|r| serde_json::to_string(&r).ok())
            .and_then(|s| serde_json::from_str(&s).ok())
    }
    fn check_disk_limits(&self, spec_json: &str, platform_json: &str) -> Result<()> {
        let spec = serde_json::from_str(spec_json)
            .map_err(|e| controller::Error::type_error(e.to_string()))?;
        let platform = serde_json::from_str(platform_json)
            .map_err(|e| controller::Error::type_error(e.to_string()))?;
        multiplet_disk::disk_quota::limits_of(&spec, Some(&platform)).map_err(disk_err)?;
        Ok(())
    }
    fn fleet_disk_growth(
        &self,
        platform_json: &str,
        fleet: &str,
        uid: &str,
    ) -> Result<Option<controller::effects::DiskGrowthNotice>> {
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
    fn fleet_disk_footprint(&self, platform_json: &str, uid: &str) -> Result<Option<i128>> {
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
    fn check_ports(&self, vms_json: &str, platform_json: &str) -> Result<()> {
        let vms: Vec<network::policy::Vm> =
            serde_json::from_str(vms_json).map_err(|e| controller::Error::type_error(e.to_string()))?;
        let mut de = serde_json::Deserializer::from_str(platform_json);
        network::ports::check(&vms, &network::ports::policy(&mut de).map_err(net_err)?).map_err(net_err)
    }
}

fn disk_err(e: multiplet_disk::Error) -> controller::Error {
    let mut error = driver::errors::Error::new(e.class(), e.to_string());
    error.errno = e.errno();
    controller::Error::from(error)
}

fn net_err(e: network::error::Error) -> controller::Error {
    controller::Error::from(driver::errors::Error::new(network::error::network_class(&e), e.to_string()))
}

impl NodeEnv {
    pub(crate) fn reservations(&self) -> kernel::Result<controller::orchestration::reservations::Reservations<'_>> {
        let config = self.platform_config()?;
        Ok(controller::orchestration::reservations::Reservations { store: &self.store, config })
    }
}


fn driver_err(e: controller::Error) -> driver::errors::Error {
    driver::errors::Error::new(&e.class, e.text)
}

impl kernel::clock::Clock for NodeEnv {
    fn wall(&self) -> f64 {
        self.clock()
    }
}

impl NodeEnv {
    fn inspect(&self, name: &str) -> driver::errors::Result<Value> {
        let mut fleet = self.views().get(name)?;
        let spec = fleet.spec.take();
        nodecore::inspection::inspect(self, name, &fleet.workspace, fleet.phase, values::of(&fleet).map_err(driver_err)?, spec)
    }
}

impl nodecore::inspection::Controller for NodeEnv {
    fn list(&self) -> driver::errors::Result<Vec<(Value, driver::errors::Result<Value>)>> {
        #[derive(serde::Deserialize)]
        struct SnapBudget {
            #[serde(default)]
            budget: Option<SnapCeiling>,
        }
        #[derive(serde::Deserialize)]
        struct SnapCeiling {
            #[serde(default)]
            ceiling_seconds: Option<f64>,
        }
        let ceiling_of = |doc: Option<&str>| -> Option<f64> {
            serde_json::from_str::<SnapBudget>(doc?).ok()?.budget?.ceiling_seconds
        };
        let views = self.views();
        let meter = multiplet_meter::execution_meter::Meter::new();
        let projection = multiplet_meter::execution_meter::projection(&self.store.root)
            .ok()
            .map(|p| p.snapshot());
        Ok(views.rows()?.into_iter().map(|row| {
            let key = serde_json::json!({"name": row.name, "phase": row.phase});
            let ceiling = ceiling_of(row.control_document.as_deref());
            let entry = views.decode(row, false).map_err(driver::errors::Error::from).and_then(|mut fleet| {
                if let Some(ref p) = projection {
                    if let Ok(Some(measured)) = meter.view_in_projection(
                        p, &self.store.root, &fleet.workspace, &fleet.name, &fleet.uid, ceiling,
                    ) {
                        let active = measured.billable_seconds;
                        fleet.active_seconds = active;
                        fleet.usage = Some(nodecore::fleet_view::Usage::Measured(measured));
                        if fleet.lifetime_mode != "manual" {
                            if let Some(secs) = fleet.spec["spec"].get("lifetime")
                                .and_then(|l| l.get("seconds"))
                                .and_then(Value::as_f64)
                            {
                                fleet.remaining_seconds = Some((secs - active).max(0.0));
                            }
                        }
                        if let Some(ref mut funding) = fleet.funding {
                            funding.remaining_seconds = (funding.ceiling_seconds - active).max(0.0);
                        }
                    }
                }
                let spec = fleet.spec.take();
                nodecore::inspection::shown(self, values::of(&fleet).map_err(driver_err)?, &spec, &fleet.workspace, fleet.phase)
            });
            (key, entry)
        }).collect())
    }
    fn resources(&self, fleet_spec: &Value) -> driver::errors::Result<Value> {
        let platform = self.platform_config().map_err(driver_err)?;
        controller::node_state::demand(fleet_spec, platform).map_err(driver_err)
    }
    fn configured(&self) -> driver::errors::Result<Value> {
        values::of(&self.reservations()?.configured()?).map_err(driver_err)
    }
    fn backend(&self) -> Option<String> {
        self.backend_kind.clone()
    }
    fn queue_hold(&self) -> driver::errors::Result<bool> {
        Ok(nodecore::intents::node(&self.store)?.queue_held())
    }
    fn store(&self) -> &nodecore::storage::Store { &self.store }
}

/// A controller error with its class and kind from the shared error hierarchy.
pub fn err(class: &str, text: String) -> controller::Error {
    controller::Error::from(driver::memreclaim::errors::Error::class(class, driver::memreclaim::errors::kind_of(class), text))
}


/// Convert a disk-crate error into a controller error.
pub(crate) fn disk_error(e: multiplet_disk::Error) -> controller::Error {
    let mut error = driver::errors::Error::new(e.class(), e.to_string());
    error.errno = e.errno();
    controller::Error::from(error)
}


/// The fleet's side of the image-build queue (controller::orchestration::builds).
impl controller::effects::FleetBuilds<Database> for NodeEnv {
    fn digests(&self) -> Result<Value> { self.platform_digests() }
    fn build_tick(&self, now: f64) -> Result<()> {
        self.builds_tick(now)?;
        // The erasures a DELETE committed (forget.rs).
        crate::forget::erase_pending(&self.store).map_err(|e| err(&e.class, e.to_string()))
    }
    fn seeds_of(&self, spec: &Value) -> Result<Seeds> {
        Ok(controller::orchestration::builds::seeds_of(spec)?)
    }
    fn enqueue_fleet(&self, db: &Database, name: &str, images: &serde_json::Map<String, Value>, seeds: &Seeds) -> Result<BTreeMap<String, String>> {
        Ok(controller::orchestration::builds::enqueue_fleet(db, &self.store, &self.platform_digests()?, self.clock(), Some(name), images, seeds)?)
    }
    fn resolve_tags(&self, images: &serde_json::Map<String, Value>, seeds: &Seeds) -> Result<BTreeMap<String, String>> {
        Ok(controller::orchestration::builds::resolve_tags(&self.store, &self.platform_digests()?, images, seeds)?)
    }
    fn requeue(&self, db: &Database, tag: &str, submitter: Option<&str>, now: f64) -> Result<bool> {
        use nodecore::buildqueue::BuildPhase;
        Ok(controller::orchestration::builds::requeue(db, &self.store.root, tag, submitter, now, &[BuildPhase::Failed, BuildPhase::Evicted])?)
    }
}


/// The fat build VM's sizing.
pub(crate) fn build_vm() -> Value {
    serde_json::json!({"vcpu": 8i64, "cpuQuota": 4i64, "memoryMiB": 32768i64})
}

/// The host service deletes image bytes and mounts dataset images as root.
impl controller::effects::HostImages for NodeEnv {
    fn evict_image(&self, tag: &str) -> kernel::Result<u64> {
        use hostbase::hostops::{Images, ImagesAction, ImagesAnswer, Request};
        let request = Request::Images(Images { action: ImagesAction::Evict, tag: Some(tag.to_owned()) });
        let done: ImagesAnswer = self.with_command(|backend| backend.ask(&request).map_err(controller::Error::from))?;
        Ok(done.freed_bytes.unwrap_or(0).max(0) as u64)
    }
    fn image_host_ready(&self) -> kernel::Result<()> {
        use hostbase::hostops::{Images, ImagesAction, ImagesAnswer, Request};
        let request = Request::Images(Images { action: ImagesAction::Status, tag: None });
        self.with_command(|backend| backend.ask::<ImagesAnswer>(&request).map_err(controller::Error::from))?;
        Ok(())
    }
    fn dataset_images(&self) -> std::sync::Arc<nodecore::datasets::ImageFn> {
        crate::datasets::images(&self.store.root)
    }
}

/// A controller error as the driver error the node-core modules raise.
pub(crate) fn to_driver(e: controller::Error) -> driver::errors::Error {
    // An OS error keeps its text (what it was about, the path), not its errno's strerror.
    let mut out = match e.errno {
        Some(_) => driver::errors::Error::from_rendered(&e.class, e.text.clone()),
        None => driver::errors::Error::new(&e.class, e.text.clone()),
    };
    out.errno = e.errno;
    for (name, value) in e.attrs.iter() {
        out.attrs.set(name, value.clone());
    }
    out
}








impl controller::effects::Images<Database> for NodeEnv {
    fn build_status(&self, tag: &str, db: Option<&Database>) -> Result<controller::orchestration::builds::BuildStatus> {
        Ok(controller::orchestration::builds::status(&self.store, db, &self.meter, tag)?)
    }

    fn shared_reason(&self, error: &str, own: bool) -> String {
        nodecore::failures::FAILURES.shared_reason(error, own)
    }

    fn redrive_at(&self, error: Option<&str>, attempts: i64, updated: f64) -> Option<f64> {
        self.buildqueue_redrive_at(error, attempts, updated)
    }

    fn reflink_payload(&self, tags: &BTreeMap<String, String>) -> Result<Value> {
        Ok(serde_json::json!({"internet": true, "tags": tags, "build": [], "sizing": build_vm()}))
    }


}

/// The host service's storage record (run_storage): the controller tells it of stops,
/// starts and deletions.
impl controller::effects::ColdStore for NodeEnv {
    fn storage(&self, action: controller::effects::StorageAction, work: &Path, key: &str) -> kernel::Result<controller::effects::StorageAnswer> {
        use controller::effects::StorageAction as A;
        use hostbase::hostops::{Request, Storage, StorageAction, StorageAnswer};
        use nodecore::run_storage::Wait;
        let (action, archive) = match action {
            A::Stopped => (StorageAction::Stopped, None),
            A::Verified(n) => (StorageAction::Verified, Some(n)),
            A::Start => (StorageAction::Start, None),
            A::Delete => (StorageAction::Delete, None),
            A::Status => (StorageAction::Status, None),
        };
        let request = Request::Storage(Storage { action, workspace: work.to_owned(), fleet: key.to_owned(), archive,
                                                 uid: None, dry_run: None, former: None });
        let answer: StorageAnswer = self.with_command(|backend| backend.ask(&request).map_err(controller::Error::from))?;
        let wait = answer.wait.map(|w| w.failed.map_or(Wait::Ready, Wait::Failed));
        Ok(controller::effects::StorageAnswer { wait })
    }
}

/// The host service's `exports` call: it mounts and unmounts fleets' storage images.
impl controller::effects::Exports for NodeEnv {
    fn mount_exports(&self, work: &Path) -> kernel::Result<std::collections::BTreeMap<String, String>> {
        use hostbase::hostops::{Exports, ExportsAction, ExportsAnswer, Request};
        let request = Request::Exports(Exports { action: ExportsAction::Mount, workspace: work.to_owned() });
        let answer: ExportsAnswer = self.with_command(|backend| backend.ask(&request).map_err(controller::Error::from))?;
        Ok(answer.unavailable.unwrap_or_default().into_iter()
            .map(|(path, cause)| (path, cause.as_str().map_or_else(|| cause.to_string(), str::to_owned))).collect())
    }
    fn let_go(&self, work: &Path) -> Box<dyn FnOnce() + Send> {
        let socket = self.host_socket().ok();
        let work = work.to_owned();
        Box::new(move || {
            let Some(socket) = socket else { return };
            let request = hostbase::hostops::Request::Exports(hostbase::hostops::Exports {
                action: hostbase::hostops::ExportsAction::LetGo, workspace: work.clone() });
            let done = nodecore::backends::Command::new(&socket, Some(300.0)).ask::<hostbase::hostops::ExportsAnswer>(&request);
            if let Err(error) = done {
                eprintln!("storage images of {}: could not let go: {error}", work.display());
            }
        })
    }
    fn export_unavailable(&self, path: &Path) -> Result<bool> {
        let unavailable = multiplet_disk::disk_quota::exportfs().unavailable(path).map_err(|e| {
            let mut error = driver::errors::Error::new(e.class(), e.to_string());
            if let multiplet_disk::exports::errors::Error::Os { errno, .. } = &e {
                error.errno = Some(*errno);
            }
            controller::Error::from(error)
        })?;
        Ok(unavailable.is_some())
    }
}

