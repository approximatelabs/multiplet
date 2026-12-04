use kernel::{Error, Kind, Result};
use nodecore::{
    dialin::{self as d, JoinRequest},
    link::{Headers, Request, Response},
};
use serde_json::{json, Value};
use std::{
    cell::RefCell,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

struct Host {
    joins: RefCell<Vec<JoinRequest>>,
    refused: bool,
}

impl Host {
    /// A node whose store (with no fleet) is at `root`.
    fn new(root: PathBuf, refused: bool) -> Self {
        nodecore::storage::Store::new(&root, nodecore::intents::SCHEMA).unwrap();
        Self { joins: Default::default(), refused }
    }
}

impl d::Controller for Host {
    fn node_id(&self, _: &Path) -> Result<String> {
        Ok("n1".into())
    }
}

impl d::Join for Host {
    fn public_key(&self, _: &Path) -> Result<String> {
        Ok("public".into())
    }
    fn hostname(&self) -> Result<String> {
        Ok("host".into())
    }
    fn access_headers(&self) -> Result<Headers> {
        Ok(vec![])
    }
    fn join(&self, request: &JoinRequest, _: &str, _: &Headers) -> Result<Value> {
        self.joins.borrow_mut().push(request.clone());
        if self.refused {
            return Err(Error::control("the control plane refused the join: this node id is already registered"));
        }
        Ok(json!({"node_id": request.node_id, "grants": ["local"]}))
    }
}

#[test]
fn a_refused_join_or_rekey_keeps_the_working_key() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("state");
    let host = Host::new(root.clone(), true);
    let key = t.path().join("etc/node-link.key");
    d::write_key(&key, &[1; 32]).unwrap();
    let old = fs::read_to_string(&key).unwrap();

    let err = d::join(&host, &host, &root, "https://cp.invalid/", "token", &key).unwrap_err();
    assert_eq!(err.kind, Kind::Control);
    assert!(err.to_string().contains("already registered"));
    assert_eq!(fs::read_to_string(&key).unwrap(), old);
    assert!(d::config(&root).unwrap().is_none());
    assert_eq!(fs::read_dir(key.parent().unwrap()).unwrap().count(), 1);
}

#[test]
fn an_accepted_rekey_replaces_the_key() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("state");
    let host = Host::new(root.clone(), false);
    let key = t.path().join("etc/node-link.key");
    d::write_key(&key, &[1; 32]).unwrap();
    let old = fs::read_to_string(&key).unwrap();

    let joined = d::join(&host, &host, &root, "https://cp.invalid/", "token", &key).unwrap();
    let text = fs::read_to_string(&key).unwrap();
    assert_ne!(text, old);
    let seed = nodecore::ed25519::load_private(&text).unwrap();
    let public = nodecore::ed25519::public_from_seed(&seed).unwrap();
    let sent = host.joins.borrow()[0].clone();
    assert_eq!(sent.public_key, nodecore::link::b64(&public));
    assert_eq!((sent.token.as_str(), sent.secrets_key.as_str()), ("token", "public"));
    assert_eq!(key.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    let link = d::config(&root).unwrap().unwrap();
    assert_eq!(link.node_id, joined.node_id);
    assert_eq!(link.control_url, "https://cp.invalid");
    assert_eq!(joined.grants, json!(["local"]));
}

#[test]
fn only_https_or_loopback_http_is_joined() {
    let t = tempfile::tempdir().unwrap();
    let key = t.path().join("etc/key");
    d::write_key(&key, &[1; 32]).unwrap();
    let old = fs::read(&key).unwrap();
    let h = Host::new(t.path().join("db"), false);
    for u in ["http://cp.example.com", "http://10.0.0.5:8080", "ws://cp.example.com", "cp.example.com", "https://", "http://localhost.example.com"] {
        let e = d::join(&h, &h, t.path(), u, "token", &key).unwrap_err();
        assert_eq!(e.kind, Kind::Control);
        assert!(e.to_string().contains("must be https://"), "{u}: {e}")
    }
    assert!(h.joins.borrow().is_empty());
    assert_eq!(fs::read(key).unwrap(), old);
    for u in ["https://cp.example.com", "http://127.0.0.1:8080", "http://localhost:9", "http://[::1]:9"] {
        d::check_control_url(u).unwrap()
    }
}

struct Api;
impl d::NodeApi for Api {
    fn prefix(&self) -> &str {
        "/node/v1"
    }
    fn handle(&self, _: &Path, request: &Request) -> Result<Response> {
        assert!(request.path.starts_with("/node/v1/"));
        Ok(Response { status: 200, headers: vec![], body: br#"{"ok":true}"#.to_vec() })
    }
}

#[test]
fn control_plane_request_routing_enforces_link_authority() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("state");
    fs::create_dir(&root).unwrap();
    let request = |method: &str| Request { method: method.into(), path: "/fleets".into(), body: Some(b"{}".to_vec()), ..Default::default() };

    // Standalone (no link.json): a control-plane POST is refused with 403, a GET is answered.
    assert_eq!(d::request(&Api, &root, &request("POST")).unwrap().status, 403);
    assert_eq!(d::request(&Api, &root, &request("GET")).unwrap().status, 200);

    // Linked node: a control-plane POST is admitted.
    fs::write(root.join("link.json"), r#"{"control_url":"https://cp.example"}"#).unwrap();
    assert_eq!(d::request(&Api, &root, &request("POST")).unwrap().status, 200);
}

#[test]
fn access_headers_come_from_the_root_only_file_or_nothing() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("node-access.env");
    assert!(d::access_headers(Some(&path)).unwrap().is_empty());
    fs::write(&path, "# Cloudflare Access\nCF_ACCESS_CLIENT_ID=abc.access\nCF_ACCESS_CLIENT_SECRET=s=1\n").unwrap();
    assert_eq!(
        d::access_headers(Some(&path)).unwrap(),
        [("CF-Access-Client-Id".to_string(), "abc.access".to_string()), ("CF-Access-Client-Secret".into(), "s=1".into())]
    );
    fs::write(&path, "CF_ACCESS_CLIENT_ID=abc.access\n").unwrap();
    assert!(d::access_headers(Some(&path)).unwrap_err().is_control());
}
