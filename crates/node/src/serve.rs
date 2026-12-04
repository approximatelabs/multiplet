//! `multiplet node serve`: the local admin API (`/healthz`,
//! `/metrics`, `/health`, `/v1/commands`) and the reconciler thread, nodecore::api's server over the
//! controller and node environment. A fresh controller is created per request so nothing
//! is shared between requests except the state directory.
use crate::env::{to_driver as from_controller, NodeEnv};
use driver::errors::Error;
use nodecore::api;
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;

type Result<T> = std::result::Result<T, Error>;

struct NodeController {
    // The controller and its environment are used by one request at a time.
    inner: std::sync::Mutex<controller::Controller<NodeEnv>>,
    root: std::path::PathBuf,
}

impl api::Controller for NodeController {
    fn command(&self, action: &str, payload: &Value, caller: &str) -> Result<Value> {
        let c = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let result = crate::env::command(&c, action, Some(payload), Some(caller)).map_err(|e| from_controller(e.error))?;
        crate::api::wire_document(result).map_err(|e| Error::value(e.to_string()))
    }
    /// The node's health report (healthz::report).
    fn collect(&self) -> Result<Value> {
        crate::healthz::report(&self.root)
    }
    fn pass(&self) -> Result<()> {
        let c = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        c.pass().map_err(from_controller)
    }
    fn lane(&self, woken: nodecore::wake::Woken, swept: &mut f64) -> Result<()> {
        let c = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        c.lane(woken, swept).map_err(from_controller)
    }
    fn controller_incident(&self, message: &str) -> Result<()> {
        let c = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        c.emit(None, "incident.controller", &serde_json::json!({"error": message, "severity": "critical"})).map_err(Into::into)
    }
}

/// The server's host: controllers over the state directory, faults to the journal.
pub struct NodeHost;

impl api::Host for NodeHost {
    fn controller(&self, root: &Path) -> Result<Box<dyn api::Controller>> {
        let state = root.to_str().ok_or_else(|| Error::value("the state directory is not text"))?;
        let env = NodeEnv::open(state).map_err(from_controller)?;
        Ok(Box::new(NodeController { inner: std::sync::Mutex::new(crate::env::controller(env)), root: root.to_path_buf() }))
    }
    fn fault(&self, where_: &str, error: Error) -> Result<()> {
        eprintln!("node: fault in {where_}: {}: {error}", error.class);
        Ok(())
    }
    /// `/healthz` (healthz::check).
    fn healthz(&self, root: &Path) -> nodecore::healthz::Healthz {
        crate::healthz::check(root)
    }
    fn print_exc(&self, error: &Error) {
        eprintln!("node: {}: {error}", error.class);
    }
    /// The gauges read at scrape time (healthz::scrape), then every metric.
    fn metrics(&self, root: &Path) -> String {
        crate::healthz::scrape(root);
        kernel::metrics::render()
    }
    /// Streaming/upgrade public routes (`/cp/v1/fleets/:id/stream`, `/cp/v1/fleets/:id/ingress/...`).
    fn public_stream(&self, root: &Path, request: &mut kernel::http::Request, authorized: bool) -> Option<kernel::http::Response> {
        crate::public::handle_stream(root, request, authorized)
    }
    /// The public API (`/cp/v1`), served on this listener.
    fn public(&self, root: &Path, request: api::PublicRequest) -> api::PublicReply {
        crate::public::handle(root, request)
    }
}

/// The node answering on `address:port`: its store opened (`Store::open`: the database
/// brought to this release before anything reads it), the platform file's values imported
/// into the config store, then the admin API and the controller (`api::make_server`).
/// Nothing here reads a table end to end: `serve` builds missing indexes after this.
pub fn start(state: &str, address: &str, port: u16) -> Result<(api::Server, nodecore::storage::Store)> {
    let store = nodecore::storage::Store::open(state)?;
    let host: Arc<dyn api::Host> = Arc::new(NodeHost);
    // The node's config store: the platform file's values imported (the store wins), then
    // bound, before the controller's threads read it.
    let import = crate::env::import_node(Path::new(state), false).map_err(crate::env::to_driver)?;
    multiplet_config::bind(multiplet_config::store::Store::of_node(Path::new(state)).dir(), Some("node"));
    // The retired health engine kept its signal onsets (with fleet names) here.
    let _ = std::fs::remove_file(Path::new(state).join("health-onsets.json"));
    for e in import.iter().flat_map(|i| i.messages()) {
        eprintln!("node: platform.json value not imported into the config store: {e}");
    }
    let server = api::make_server(host, Path::new(state), address, port, true, api::LIMITS)?;
    crate::public::copies::start(driver::system::resolve(Path::new(state))?, format!("http://{}", server.address));
    Ok((server, store))
}

/// Serve until the process is stopped: `start`, then the control plane link, then the
/// lookup indexes the database lacks, built while the node answers (one at a time, each
/// holding the writer lock for its own build).
pub fn serve(state: &str, address: &str, port: u16) -> Result<()> {
    let (server, store) = start(state, address, port)?;
    eprintln!("node: serving http://{}/healthz", server.address);
    let _fleet_api = match crate::fleet_api::start(Path::new(state)) {
        Ok(api) => { eprintln!("node: fleet.internal bridge listening on {}", api.address); Some(api) }
        Err(e) => { eprintln!("node: fleet.internal bridge did not start: {e}"); None }
    };
    // dialin.dialer(root).start(): the link to the control plane, for a linked node.
    let _link = match crate::link::start(Path::new(state)) {
        Ok(Some(link)) => { eprintln!("node: dialing the control plane"); Some(link) }
        Ok(None) => { eprintln!("node: not linked to a control plane"); None }
        Err(e) => { eprintln!("node: the control plane link did not start: {e}"); None }
    };
    match store.build_missing_indexes() {
        Ok(built) => eprintln!("node: lookup indexes complete ({} built)", built.len()),
        Err(e) => eprintln!("node: the missing lookup indexes were not built: {}: {e}", e.class),
    }
    loop {
        std::thread::park();
    }
}
