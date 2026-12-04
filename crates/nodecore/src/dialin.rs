//! The node's outbound link to its control plane.
//!
//! The node opens one outbound WebSocket to the control plane and answers the node API over
//! it: each request is handled by the node API, as an HTTP request to ``/node/v1`` once was.
//! Heartbeats carry ``GET /info`` (model profile health included) and ``GET /capacity``. The
//! node exposes no port for this.
//!
//! ``multiplet node join CONTROL_URL TOKEN`` registers the node: it generates an
//! Ed25519 key here, sends only the public key, and writes ``<state>/link.json``
//! (``control_url``, ``node_id``, ``key_file``, ``lifecycle_authority``: ``control-plane``),
//! which makes the control plane the node's lifecycle authority (lifecycle_authority);
//! ``multiplet node unlink`` returns it to standalone. The private key is written root-only
//! (``DEFAULT_KEY``); the service reads it through systemd ``LoadCredential``
//! (``$CREDENTIALS_DIRECTORY/node-link.key``), else from ``key_file``.
//!
//! Optional reverse-proxy service-token authentication (Cloudflare Access): if
//! ``ACCESS_FILE`` is present (root-only, ``CF_ACCESS_CLIENT_ID`` and
//! ``CF_ACCESS_CLIENT_SECRET`` lines), its headers are sent with the join and on each
//! connection. Without the file nothing is sent. The node key still authenticates the
//! node itself; the service token only authorizes transport through the proxy.

use crate::{
    ed25519,
    lifecycle_authority::{self as authority, Class, Link},
    link::{Headers, Response},
    storage::Store,
};
use kernel::{Error, Result};
use serde::Serialize;
use serde_json::Value;
use std::{
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::Arc,
};

pub use authority::LINK_FILE;

pub const DEFAULT_KEY: &str = "/etc/multiplet/node-link.key";
pub const CREDENTIAL: &str = "node-link.key";
pub const ACCESS_FILE: &str = "/etc/multiplet/node-access.env";
pub const ACCESS_CREDENTIAL: &str = "node-access.env";

/// The node's link file; None for a standalone node.
pub fn config(root: &Path) -> Result<Option<Link>> {
    authority::link(root)
}

/// The node's identity, which the node's controller keeps (the node crate).
pub trait Controller {
    fn node_id(&self, root: &Path) -> Result<String>;
}

fn replace(from: &Path, to: &Path) -> Result<()> {
    fs::rename(from, to).map_err(|e| Error::os(&e, Some(to)))
}

/// The private key (PEM of `seed`), root-only, replaced atomically.
pub fn write_key(path: &Path, seed: &[u8]) -> Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    if let Some(base) = parent.parent().filter(|p| !p.as_os_str().is_empty()) {
        kernel::fs::mkdirs(base)?;
    }
    if let Err(e) = fs::DirBuilder::new().mode(0o700).create(parent) {
        if !parent.is_dir() {
            return Err(Error::os(&e, Some(parent)));
        }
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let mut file = OpenOptions::new().create(true).truncate(true).write(true).mode(0o600).open(&tmp)
        .map_err(|e| Error::os(&e, Some(&tmp)))?;
    file.write_all(ed25519::private_pem(seed).as_bytes()).map_err(|e| Error::os(&e, Some(&tmp)))?;
    kernel::fs::sync(&file, false)?;
    kernel::fs::close_file(file)?;
    replace(&tmp, path)
}

/// A control plane URL is https://, or http:// to this host's loopback.
pub fn check_control_url(url: &str) -> Result<()> {
    let refused = || Error::control(format!("control plane URL '{url}' must be https:// (http:// only to this host's loopback)"));
    let (scheme, rest) = url.split_once("://").ok_or_else(refused)?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    let (host, port) = match authority.strip_prefix('[') {
        Some(v6) => v6.split_once(']').map(|(h, p)| (h, p.strip_prefix(':'))).ok_or_else(refused)?,
        None => authority.split_once(':').map_or((authority, None), |(h, p)| (h, Some(p))),
    };
    if port.is_some_and(|p| !p.is_empty() && p.parse::<u16>().is_err()) {
        return Err(Error::control(format!("control plane URL '{url}' is not a URL")));
    }
    let host = host.to_ascii_lowercase();
    let loopback = host == "localhost" || network::ip::Ip::parse(&host).is_ok_and(|ip| ip.is_loopback());
    match scheme.to_ascii_lowercase().as_str() {
        "https" if !host.is_empty() => Ok(()),
        "http" if loopback => Ok(()),
        _ => Err(refused()),
    }
}

/// What a join needs of the node and of the network.
pub trait Join {
    /// Run `run` as the owner of the node's store (join and unlink from a root CLI).
    fn as_owner(&self, run: &mut dyn FnMut() -> Result<()>) -> Result<()> {
        run()
    }
    /// The node's public key for sealed secrets.
    fn public_key(&self, root: &Path) -> Result<String>;
    fn hostname(&self) -> Result<String>;
    fn access_headers(&self) -> Result<Headers>;
    /// POST the join; the control plane's answer (``grants``, ...).
    fn join(&self, request: &JoinRequest, url: &str, headers: &Headers) -> Result<Value>;
}

/// The join request's body.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct JoinRequest {
    pub token: String,
    pub node_id: String,
    pub hostname: String,
    /// URL-safe base64 of the Ed25519 public key.
    pub public_key: String,
    pub secrets_key: String,
}

fn list_names(names: &[String]) -> String {
    let shown = names.iter().take(10).map(String::as_str).collect::<Vec<_>>().join(", ");
    format!("{shown}{}", if names.len() > 10 { ", ..." } else { "" })
}

/// A standalone node with fleets of its own may not join (they would run unmetered).
pub fn refuse_local_fleets(root: &Path) -> Result<()> {
    if authority::mode(root)? != authority::LOCAL {
        return Ok(());
    }
    let names = authority::unowned_open(&Store::open(root)?)?;
    if !names.is_empty() {
        return Err(Error::control(format!(
            "join refused: {} fleet(s) on this standalone node are not stopped ({}). A managed node runs only fleets its control plane created; stop them (multiplet node stop NAME), then join.",
            names.len(),
            list_names(&names)
        )));
    }
    Ok(())
}

/// What ``join`` reports.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Joined {
    pub node_id: String,
    pub grants: Value,
    pub control_url: String,
    pub key_file: PathBuf,
    pub link: PathBuf,
    pub lifecycle_authority: &'static str,
}

/// Register the node with the control plane at `url`: a new key (kept only if the control
/// plane accepts it), then the link file, written holding the authority exclusively.
pub fn join(c: &dyn Controller, link: &dyn Join, root: &Path, url: &str, token: &str, key_file: &Path) -> Result<Joined> {
    check_control_url(url)?;
    let (mut identity, mut secrets_key) = (String::new(), String::new());
    link.as_owner(&mut || {
        identity = c.node_id(root)?;
        refuse_local_fleets(root)?;
        secrets_key = link.public_key(root)?;
        Ok(())
    })?;
    let seed = ed25519::generate_seed()?;
    let mut pending = key_file.as_os_str().to_owned();
    pending.push(".pending");
    let pending = PathBuf::from(pending);
    write_key(&pending, &seed)?;
    let joined = (|| {
        let request = JoinRequest {
            token: token.into(),
            node_id: identity.clone(),
            hostname: link.hostname()?,
            public_key: crate::link::b64(&ed25519::public_from_seed(&seed)?),
            secrets_key: secrets_key.clone(),
        };
        link.join(&request, url, &link.access_headers()?)
    })();
    let joined = match joined {
        Ok(v) => v,
        Err(e) => {
            if let Err(removed) = fs::remove_file(&pending) {
                if removed.kind() != std::io::ErrorKind::NotFound {
                    return Err(Error::os(&removed, Some(&pending)));
                }
            }
            return Err(e);
        }
    };
    replace(&pending, key_file)?;
    link.as_owner(&mut || {
        let _lock = authority::changing(root, "join")?;
        refuse_local_fleets(root)?;
        let record = Link {
            control_url: url.trim_end_matches('/').into(),
            node_id: identity.clone(),
            key_file: kernel::fs::resolve(key_file)?,
            lifecycle_authority: Some(authority::CONTROL_PLANE.into()),
        };
        kernel::fs::atomic_json(&root.join(LINK_FILE), &record)
    })?;
    Ok(Joined {
        node_id: identity,
        grants: joined.get("grants").cloned().unwrap_or(Value::Null),
        control_url: url.into(),
        key_file: key_file.into(),
        link: root.join(LINK_FILE),
        lifecycle_authority: authority::CONTROL_PLANE,
    })
}

/// ``unlink``'s stamp for the link file it keeps: now, ``YYYYMMDDTHHMMSSZ``.
fn unlinked_stamp() -> Result<String> {
    let now = unsafe { libc::time(std::ptr::null_mut()) };
    let mut tm = std::mem::MaybeUninit::uninit();
    if unsafe { libc::gmtime_r(&now, tm.as_mut_ptr()) }.is_null() {
        return Err(Error::last_os(None));
    }
    let tm = unsafe { tm.assume_init() };
    Ok(format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    ))
}

/// What ``unlink`` reports.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Unlinked {
    pub lifecycle_authority: &'static str,
    pub previous_link: PathBuf,
    pub control_url: String,
    pub node_id: String,
    pub next: [&'static str; 2],
}

pub fn unlink(root: &Path) -> Result<Unlinked> {
    let _lock = authority::changing(root, "unlink")?;
    unlink_held(root)
}

/// ``unlink`` with the authority already held exclusively.
pub fn unlink_held(root: &Path) -> Result<Unlinked> {
    let Some(settings) = config(root)? else {
        return Err(Error::control("this node is not linked to a control plane (no link.json): it is already standalone"));
    };
    let store = Store::open(root)?;
    let owners = authority::owned_names(&store)?;
    let open = authority::not_stopped(&store)?;
    let names: Vec<String> = open.into_iter().filter(|n| owners.contains(n)).collect();
    if !names.is_empty() {
        return Err(Error::control(format!(
            "unlink refused: {} fleet(s) the control plane created are not stopped ({}). Stop them through the control plane (their org's API), or hold the node there and wait, then unlink.",
            names.len(),
            list_names(&names)
        )));
    }
    let path = root.join(LINK_FILE);
    let kept = path.with_file_name(format!("{LINK_FILE}.unlinked-{}", unlinked_stamp()?));
    replace(&path, &kept)?;
    Ok(Unlinked {
        lifecycle_authority: authority::LOCAL,
        previous_link: kept,
        control_url: settings.control_url,
        node_id: settings.node_id,
        next: [
            "restart the node service (multiplet-console) so its link closes",
            "revoke the node at the control plane (its operator's node revoke)",
        ],
    })
}

fn credentials(name: &str) -> Option<PathBuf> {
    std::env::var_os("CREDENTIALS_DIRECTORY").filter(|v| !v.is_empty()).map(|d| PathBuf::from(d).join(name))
}

/// Optional service-token headers from ``ACCESS_FILE`` (or its credential); none without it.
pub fn access_headers(path: Option<&Path>) -> Result<Headers> {
    let p = path.map(Path::to_owned).or_else(|| credentials(ACCESS_CREDENTIAL)).unwrap_or_else(|| ACCESS_FILE.into());
    let text = match fs::read_to_string(&p) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        r => r.map_err(|e| Error::os(&e, Some(&p)))?,
    };
    let value = |key: &str| {
        text.lines()
            .map(str::trim)
            .filter(|l| !l.starts_with('#'))
            .filter_map(|l| l.split_once('='))
            .filter(|(k, _)| *k == key)
            .last()
            .map_or("", |(_, v)| v.trim())
    };
    let (id, secret) = (value("CF_ACCESS_CLIENT_ID"), value("CF_ACCESS_CLIENT_SECRET"));
    if id.is_empty() || secret.is_empty() {
        return Err(Error::control(format!("{}: needs CF_ACCESS_CLIENT_ID and CF_ACCESS_CLIENT_SECRET", p.display())));
    }
    Ok(vec![("CF-Access-Client-Id".into(), id.into()), ("CF-Access-Client-Secret".into(), secret.into())])
}

/// The link key's seed: the service's credential, else the link file's ``key_file``.
pub fn seed(link: &Link) -> Result<Vec<u8>> {
    let path = credentials(CREDENTIAL).unwrap_or_else(|| link.key_file.clone());
    Ok(ed25519::load_private(&kernel::fs::read_text(&path)?)?)
}

/// The node API as the link reaches it.
pub trait NodeApi: Send + Sync {
    fn prefix(&self) -> &str;
    fn handle(&self, root: &Path, request: &crate::link::Request) -> Result<Response>;
    fn open_tunnel(
        &self,
        _root: &Path,
        _req: &crate::link::TunnelOpen,
    ) -> std::result::Result<std::net::TcpStream, crate::link::TunnelRefusal> {
        Err(crate::link::TunnelRefusal {
            status: 501,
            error: "ingress tunnels are not supported by this node".into(),
        })
    }
}

pub use crate::link::error_response;

/// ``GET path`` of the node API, as JSON.
pub fn get_json(api: &dyn NodeApi, root: &Path, path: &str) -> Result<Value> {
    let request = crate::link::Request { method: "GET".into(), path: format!("{}{path}", api.prefix()), ..Default::default() };
    let answer = api.handle(root, &request)?;
    let value: Value = serde_json::from_slice(&answer.body)?;
    if answer.status != 200 {
        let message = value.pointer("/error/message").and_then(Value::as_str).unwrap_or("");
        return Err(Error::other(format!("{path}: {message}")));
    }
    Ok(value)
}

/// A request from the control plane: reads go straight to the node API; a write is admitted
/// by the lifecycle authority first (403 ``not_authority`` when this node is not its).
pub fn request(api: &dyn NodeApi, root: &Path, request: &crate::link::Request) -> Result<Response> {
    let verb = format!("{} {}", request.method, request.path);
    let request = crate::link::Request { path: format!("{}{}", api.prefix(), request.path), ..request.clone() };
    if request.method == "GET" {
        return api.handle(root, &request);
    }
    match authority::admitted(root, authority::CONTROL_PLANE, &verb, None, Some(Class::Lifecycle), None) {
        Ok(_held) => api.handle(root, &request),
        Err(e) if authority::is_refusal(&e) => Ok(error_response(403, "not_authority", &e.message)),
        Err(e) => Err(e),
    }
}

/// The link's dispatcher: requests and heartbeats go to the node API.
pub struct Dispatch {
    pub root: PathBuf,
    pub api: Arc<dyn NodeApi>,
}
impl crate::link::Node for Dispatch {
    fn dispatch(&self, req: &crate::link::Request) -> Result<Response> {
        request(self.api.as_ref(), &self.root, req)
    }
    fn heartbeat(&self) -> Result<serde_json::Map<String, Value>> {
        let mut beat = serde_json::Map::new();
        beat.insert("info".into(), get_json(self.api.as_ref(), &self.root, "/info")?);
        beat.insert("capacity".into(), get_json(self.api.as_ref(), &self.root, "/capacity")?);
        Ok(beat)
    }
    fn open_tunnel(
        &self,
        req: &crate::link::TunnelOpen,
    ) -> std::result::Result<std::net::TcpStream, crate::link::TunnelRefusal> {
        self.api.open_tunnel(&self.root, req)
    }
}

/// The link of a linked node (its dialer, not yet started); None for a standalone node.
pub fn dialer(
    api: Arc<dyn NodeApi>,
    root: &Path,
) -> Result<Option<Arc<crate::link::Dialer>>> {
    let Some(link) = config(root)? else { return Ok(None) };
    let seed = seed(&link)?;
    let dispatch = Dispatch { api, root: root.to_owned() };
    let headers = access_headers(None)?;
    Ok(Some(crate::link::Dialer::new(&link.control_url, link.node_id, seed, Arc::new(dispatch), crate::link::HEARTBEAT_S, &headers)?))
}
