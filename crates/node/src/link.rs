//! The dial-in link over the Rust node: one persistent WebSocket to the control plane
//! (nodecore::link::Dialer), whose requests are answered by the node API (node::api) under
//! the lifecycle authority (nodecore::dialin::request); and the node's join and unlink.
use crate::host_sleep::FleetSpecDoc;
use kernel::{Error, Result};
use nodecore::dialin::{self, Join, JoinRequest};
use nodecore::link::{Headers, Request, Response, TunnelOpen, TunnelRefusal};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// Open a raw TCP stream to a fleet's declared ingress endpoint (shared by node-link
/// and standalone `/cp/v1/fleets/:id/ingress/:name/*`). Enforces ingress auth mode, touches
/// ingress activity, and transparently wakes sleeping VMs before connecting.
pub(crate) fn open_ingress_stream(
    root: &Path,
    fleet_id: &str,
    ingress: &str,
    caller_org_matched: bool,
    link_verified: bool,
) -> std::result::Result<TcpStream, TunnelRefusal> {
    let refuse = |status: u16, msg: &str| TunnelRefusal { status, error: msg.to_owned() };
    let env = crate::env::NodeEnv::open(root).map_err(|e| refuse(500, &e.text))?;
    let node = crate::api::Node { c: crate::env::controller(env) };
    let name = crate::handlers::resolve_name(&node, fleet_id)
        .map_err(|_| refuse(404, "fleet not found"))?;
    let fleet = node.get(&name).map_err(|_| refuse(404, "fleet not found"))?;
    if fleet.phase == ::store::phases::Phase::Stopped {
        return Err(refuse(409, "fleet is stopped"));
    }
    let doc: FleetSpecDoc = serde_json::from_value(fleet.spec.clone())
        .map_err(|_| refuse(500, "invalid fleet spec"))?;
    let entry = doc
        .spec
        .ingress
        .into_iter()
        .find(|e| e.name == ingress)
        .ok_or_else(|| refuse(404, "ingress endpoint not found on this fleet"))?;
    match entry.auth.as_str() {
        "public" => {}
        "link" if caller_org_matched || link_verified => {}
        "org" if caller_org_matched => {}
        _ => return Err(refuse(401, "authentication required for this ingress")),
    }
    let work = node.c.workspace(&fleet.workspace);
    crate::host_sleep::touch_ingress_activity(&work, &entry.vm);
    let mut woke = false;
    if resources::vms::record::read(&work, &entry.vm)
        .is_ok_and(|r| r.is_sleeping() || r.waking_since.is_some())
    {
        let sock = crate::host_sleep::host_socket_from_node(&node)
            .ok_or_else(|| refuse(503, "host service socket not configured"))?;
        let rpc_timeout_s = multiplet_config::get().sleep.rpc_timeout_s;
        crate::host_sleep::request_wake(&sock, &work, &fleet.uid, Some(&entry.vm), rpc_timeout_s)
            .map_err(|e| {
                let status = if e.kind() == kernel::Kind::Capacity { 503 } else { 502 };
                refuse(status, &format!("could not wake sleeping ingress VM: {e}"))
            })?;
        woke = true;
    }
    let net = network::record::read(&work)
        .map_err(|_| refuse(503, "fleet network is not ready"))?;
    if net.lease != network::record::Lease::Leased {
        return Err(refuse(503, "fleet network is not active"));
    }
    let ip = net
        .addresses
        .get(&entry.vm)
        .and_then(|a| a.ip)
        .ok_or_else(|| refuse(503, "target VM has no assigned IP"))?;
    let target = SocketAddr::from((ip, entry.port));
    let attempts = if woke { 6 } else { 1 };
    let mut last_err = None;
    for attempt in 0..attempts {
        match TcpStream::connect_timeout(&target, Duration::from_secs(if woke { 2 } else { 5 })) {
            Ok(stream) => return Ok(stream),
            Err(e) => {
                last_err = Some(e);
                if attempt + 1 < attempts {
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }
    Err(refuse(502, &format!(
        "could not connect to ingress target: {}",
        last_err.map(|e| e.to_string()).unwrap_or_else(|| "connect failed".into())
    )))
}

/// The node API as the link reaches it: ``/node/v1`` plus the requested path.
pub struct LinkApi;

impl dialin::NodeApi for LinkApi {
    fn prefix(&self) -> &str {
        crate::handlers::PREFIX
    }
    fn handle(&self, root: &Path, r: &Request) -> Result<Response> {
        // Authenticated by the link's authority gate: the control plane is the caller.
        let actor = "control plane (dial-in link)";
        let body = r.body.as_deref().unwrap_or(b"");
        match crate::api::handle_encoded(root, &r.method, &r.path, &r.query, body, &r.content_type, &r.accept_encoding, actor) {
            Ok((status, headers, body)) => Ok(Response {
                status,
                headers: headers.into_iter().collect(),
                body,
            }),
            Err(e) => Ok(dialin::error_response(500, "internal", e.message())),
        }
    }
    fn open_tunnel(&self, root: &Path, req: &TunnelOpen) -> std::result::Result<TcpStream, TunnelRefusal> {
        open_ingress_stream(root, &req.fleet_id, &req.ingress, req.caller_org_matched, req.link_verified)
    }
}

/// ``dialin.dialer(root)``, started: None for a node not linked to a control plane.
pub fn start(root: &Path) -> Result<Option<Arc<nodecore::link::Dialer>>> {
    let Some(dialer) = dialin::dialer(Arc::new(LinkApi), root)? else {
        return Ok(None);
    };
    dialer.start()?;
    Ok(Some(dialer))
}

struct LinkAdmin;

impl dialin::Controller for LinkAdmin {
    fn node_id(&self, root: &Path) -> Result<String> {
        let env = crate::env::NodeEnv::open(root).map_err(|err| Error::control(err.text))?;
        let cp = crate::api::Node { c: crate::env::controller(env) };
        let id = crate::handlers::node_id(&cp).map_err(|err| Error::control(err.message()))?;
        id.as_str().map(str::to_owned).ok_or_else(|| Error::control("the node has no id"))
    }
}

/// Runs `run` as the owner of the node's store when called as root (join and unlink from
/// the CLI); the daemon and link workers keep their systemd user throughout.
fn as_owner<T>(root: &Path, run: impl FnOnce() -> Result<T>) -> Result<T> {
    let caller = unsafe { libc::geteuid() };
    if caller != 0 {
        return run();
    }
    let group = unsafe { libc::getegid() };
    let database = root.join("control.sqlite");
    let owner = database.metadata().map_err(|err| Error::os(&err, Some(&database)))?;
    if owner.uid() == 0 {
        return run();
    }
    let checked = |rc| if rc == 0 { Ok(()) } else { Err(Error::last_os(None)) };
    checked(unsafe { libc::setegid(owner.gid()) })?;
    let result = checked(unsafe { libc::seteuid(owner.uid()) }).and_then(|()| run());
    checked(unsafe { libc::seteuid(caller) })?;
    checked(unsafe { libc::setegid(group) })?;
    result
}

struct LinkJoin<'a>(&'a Path);

impl Join for LinkJoin<'_> {
    fn as_owner(&self, run: &mut dyn FnMut() -> Result<()>) -> Result<()> {
        as_owner(self.0, run)
    }
    fn public_key(&self, root: &Path) -> Result<String> {
        nodecore::fleet_secrets::public_key(root)
    }
    fn hostname(&self) -> Result<String> {
        Ok(nodecore::failures::hostname())
    }
    fn access_headers(&self) -> Result<Headers> {
        dialin::access_headers(None)
    }
    fn join(&self, request: &JoinRequest, url: &str, headers: &Headers) -> Result<serde_json::Value> {
        nodecore::link::join(url, request, 10.0, headers)
    }
}

pub fn join(root: &Path, url: &str, token: &str, key: &Path) -> Result<dialin::Joined> {
    dialin::join(&LinkAdmin, &LinkJoin(root), root, url, token, key)
}

pub fn unlink(root: &Path) -> Result<dialin::Unlinked> {
    as_owner(root, || dialin::unlink(root))
}
