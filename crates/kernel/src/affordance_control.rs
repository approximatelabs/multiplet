//! A client of an Affordance run's control socket (`affordance run --control PATH`, harness
//! contract 9): JSON lines over a Unix socket. A request with an `id` is answered
//! `{type: "result", id, value}` or `{type: "error", id, message}`; status pushes of a
//! subscription and the run's `{type: "exit", ended}` arrive between them.
//!
//! Every call opens its own connection: several controllers may connect, and one that
//! disconnects leaves the run as it is.

use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long a request waits for its answer. An event is answered once its journal line is
/// committed; a close once the run accepted it (not once it ended).
pub const ANSWER_S: f64 = 30.0;

/// A run's control socket, relative to its fleet's workspace (`--control`).
pub const SOCKET: &str = "runtime/affordance.sock";

/// Optional TCP control endpoint pointer for remote harness pods (`host:port`).
pub const TCP_POINTER: &str = "runtime/affordance.tcp";

/// Corresponding TCP pointer path next to a control socket path.
pub fn tcp_pointer_for(socket: &Path) -> PathBuf {
    socket.with_extension("tcp")
}

/// The operations a run accepts on its control socket.
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Command<'a> {
    Subscribe { streams: [&'a str; 1] },
    Close { timeout_ms: u64 },
    Event {
        target: &'a str,
        name: &'a str,
        payload: &'a Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        key: Option<&'a str>,
    },
    SetModelLimit { limit: i64 },
    Status,
}

#[derive(Serialize)]
struct Request<'a> {
    #[serde(flatten)]
    command: Command<'a>,
    id: u64,
}

/// A status push on a subscription, or the run's exit.
pub enum Update {
    Status(Status),
    Exit,
}

/// The run's observed state. Instance data, model counts, and optional worker/commit telemetry pass through to the mirror.
#[derive(Debug, PartialEq, Serialize)]
pub struct Status {
    agents: Value,
    at: Option<f64>,
    model_active: Value,
    model_queued: Value,
    pub quiescing: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    workers: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    commits: Option<Value>,
}

impl Status {
    fn read(mut status: Value) -> Self {
        let at = status.get("wall_ms").and_then(Value::as_f64).map(|ms| ms / 1000.0);
        let quiescing = status.get("state").and_then(Value::as_str) == Some("closing");
        let mut take = |key: &str| status.get_mut(key).map(Value::take);
        Self {
            agents: take("instances").unwrap_or_else(|| json!([])),
            at,
            model_active: take("model_active").unwrap_or(json!(0)),
            model_queued: take("model_queued").unwrap_or(json!(0)),
            quiescing,
            workers: take("workers").filter(|v| !v.is_null()),
            commits: take("commits").filter(|v| !v.is_null()),
        }
    }
}

impl<'de> Deserialize<'de> for Status {
    fn deserialize<D: serde::Deserializer<'de>>(decoder: D) -> std::result::Result<Self, D::Error> {
        let mut value = Value::deserialize(decoder)?;
        if let Some(fields) = value.as_object_mut() {
            let known_keys = fields.keys().all(|k| {
                matches!(k.as_str(), "agents" | "at" | "model_active" | "model_queued" | "quiescing" | "workers" | "commits")
            });
            if known_keys && fields.contains_key("agents") && fields.contains_key("at")
                && fields.contains_key("model_active") && fields.contains_key("model_queued")
            {
                if let Some(quiescing) = fields.get("quiescing").and_then(Value::as_bool) {
                    return Ok(Self {
                        at: fields["at"].as_f64(),
                        agents: fields["agents"].take(),
                        model_active: fields["model_active"].take(),
                        model_queued: fields["model_queued"].take(),
                        quiescing,
                        workers: fields.get_mut("workers").map(Value::take).filter(|v| !v.is_null()),
                        commits: fields.get_mut("commits").map(Value::take).filter(|v| !v.is_null()),
                    });
                }
            }
        }
        Ok(Self::read(value))
    }
}

/// A run sends answers and subscription updates on the same connection.
enum Incoming {
    Answer(u64, Result<Value>),
    Status(Option<u64>, Option<Value>),
    Exit(Option<u64>),
    Other(Option<u64>, Option<String>),
}

impl Incoming {
    fn parse(mut message: Value) -> Self {
        let id = message["id"].as_u64();
        match (id, message["type"].as_str()) {
            (Some(id), Some("result")) => Self::Answer(id, Ok(message.get_mut("value").map(Value::take).unwrap_or_default())),
            (Some(id), Some("error")) => Self::Answer(id, Err(Error::control(
                message["message"].as_str().unwrap_or("the run refused the request"),
            ))),
            (_, Some("status")) => Self::Status(id, message.get_mut("value").map(Value::take)),
            (_, Some("exit")) => Self::Exit(id),
            (_, other) => Self::Other(id, other.map(str::to_owned)),
        }
    }
}

enum ControlStream {
    Unix(UnixStream),
    Tcp(TcpStream),
}

impl ControlStream {
    fn try_clone(&self) -> std::io::Result<Self> {
        match self {
            Self::Unix(s) => s.try_clone().map(Self::Unix),
            Self::Tcp(s) => s.try_clone().map(Self::Tcp),
        }
    }

    fn set_read_timeout(&self, dur: Option<Duration>) -> std::io::Result<()> {
        match self {
            Self::Unix(s) => s.set_read_timeout(dur),
            Self::Tcp(s) => s.set_read_timeout(dur),
        }
    }

    fn set_write_timeout(&self, dur: Option<Duration>) -> std::io::Result<()> {
        match self {
            Self::Unix(s) => s.set_write_timeout(dur),
            Self::Tcp(s) => s.set_write_timeout(dur),
        }
    }
}

impl Read for ControlStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Unix(s) => s.read(buf),
            Self::Tcp(s) => s.read(buf),
        }
    }
}

impl Write for ControlStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Unix(s) => s.write(buf),
            Self::Tcp(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Unix(s) => s.flush(),
            Self::Tcp(s) => s.flush(),
        }
    }
}

/// One connection to a run's control socket (local Unix socket or remote TCP proxy).
pub struct Control {
    writer: ControlStream,
    reader: BufReader<ControlStream>,
    next: u64,
}

/// Whether an error means the run is not there to answer (no socket, nobody listening):
/// a run that is not running has nothing to close and takes no event.
pub fn not_running(error: &Error) -> bool {
    matches!(
        error.errno,
        Some(libc::ENOENT | libc::ECONNREFUSED | libc::ENOTDIR | libc::EHOSTUNREACH | libc::ENETUNREACH)
    )
}

impl Control {
    pub fn connect(path: &Path, timeout_s: f64) -> Result<Control> {
        let timeout_dur = Duration::from_secs_f64(timeout_s.max(0.001));
        let (stream, source): (ControlStream, PathBuf) = if path.exists() {
            let s = connect_shared(path).map_err(|e| Error::os(&e, Some(path)))?;
            (ControlStream::Unix(s), path.to_path_buf())
        } else {
            let tcp_path = tcp_pointer_for(path);
            if !tcp_path.is_file() {
                return Err(Error::os(&std::io::Error::from_raw_os_error(libc::ENOENT), Some(path)));
            }
            let raw = std::fs::read_to_string(&tcp_path).map_err(|e| Error::os(&e, Some(&tcp_path)))?;
            let addr: SocketAddr = raw
                .trim()
                .parse()
                .map_err(|e| Error::invalid(format!("control tcp pointer {}: {e}", tcp_path.display())))?;
            let s = TcpStream::connect_timeout(&addr, timeout_dur)
                .map_err(|e| Error::os(&e, Some(&tcp_path)))?;
            let _ = s.set_nodelay(true);
            (ControlStream::Tcp(s), tcp_path)
        };
        let timeout = Some(timeout_dur);
        stream.set_read_timeout(timeout).map_err(|e| Error::os(&e, Some(&source)))?;
        stream.set_write_timeout(timeout).map_err(|e| Error::os(&e, Some(&source)))?;
        let reader = BufReader::new(stream.try_clone().map_err(|e| Error::os(&e, Some(&source)))?);
        Ok(Control { writer: stream, reader, next: 1 })
    }

    /// The next wire message, or None when the run closed the connection.
    fn read(&mut self) -> Result<Option<Incoming>> {
        let mut line = String::new();
        match self.reader.read_line(&mut line) {
            Ok(0) => Ok(None),
            Ok(_) => serde_json::from_str(line.trim_end())
                .map_err(|e| Error::invalid(format!("control socket: {e}: {}", line.trim_end())))
                .map(Incoming::parse).map(Some),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                Err(Error::unavailable("control socket: no answer in time"))
            }
            Err(e) => Err(Error::os(&e, None)),
        }
    }

    fn request(&mut self, command: Command<'_>) -> Result<Value> {
        let id = self.next;
        self.next += 1;
        let mut line = serde_json::to_vec(&Request { command, id })?;
        line.push(b'\n');
        self.writer.write_all(&line).map_err(|e| Error::os(&e, None))?;
        loop {
            let kind = match self.read()? {
                None => return Err(Error::unavailable("control socket: the run closed the connection before answering")),
                Some(Incoming::Answer(reply, result)) if reply == id => return result,
                Some(Incoming::Status(Some(reply), _)) if reply == id => Some("status".to_owned()),
                Some(Incoming::Exit(Some(reply))) if reply == id => Some("exit".to_owned()),
                Some(Incoming::Other(Some(reply), kind)) if reply == id => kind,
                _ => continue,
            };
            return Err(Error::invalid(format!("control socket: unexpected answer type {kind:?}")));
        }
    }

    /// Subscribe to status updates until the run exits or disconnects.
    pub fn subscribe(&mut self) -> Result<()> {
        self.request(Command::Subscribe { streams: ["status"] }).map(drop)
    }

    /// The next status or exit, ignoring replies and other pushes.
    pub fn update(&mut self) -> Result<Option<Update>> {
        while let Some(message) = self.read()? {
            match message {
                Incoming::Status(_, Some(status)) => return Ok(Some(Update::Status(Status::read(status)))),
                Incoming::Exit(_) => return Ok(Some(Update::Exit)),
                _ => {}
            }
        }
        Ok(None)
    }
}

/// How long a connect refused for permission waits for the launcher to share a socket the
/// run has just made ([`share_with_owner`] runs every `SHARE_POLL_MS` until it is shared).
pub const DENIED_WAIT_MS: u64 = 500;
/// How often the launcher checks that the run's socket is shared.
pub const SHARE_POLL_MS: u64 = 100;

/// Connect, waiting out the moment between the run making its socket (root's, 0600) and
/// its launcher sharing it with the workspace's owner.
fn connect_shared(path: &Path) -> std::io::Result<UnixStream> {
    let deadline = std::time::Instant::now() + Duration::from_millis(DENIED_WAIT_MS);
    loop {
        match UnixStream::connect(path) {
            Err(e) if matches!(e.raw_os_error(), Some(libc::EACCES | libc::EPERM)) && std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(SHARE_POLL_MS / 2));
            }
            other => return other,
        }
    }
}

/// What the run's socket must become: owned by the workspace's owner (`owner`: uid, gid),
/// mode 0600. The node's service owns the workspace and commands the run (a model limit, a
/// close); root, the launcher, reaches it anyway; nobody else may (no group, no other bits;
/// a fleet's VMs never see the host's files). None when it already is.
pub fn sharing(now: (u32, u32, u32), owner: (u32, u32)) -> Option<(u32, u32, u32)> {
    let (uid, gid, mode) = now;
    (uid != owner.0 || gid != owner.1 || mode & 0o7777 != 0o600).then_some((owner.0, owner.1, 0o600))
}

/// Share the run's socket at `socket` with the owner of the workspace `work` (see
/// [`sharing`]). False when there is no socket yet or nothing had to change. Only a socket
/// is touched (never what a link points at). The launcher (root) calls this from the run's
/// start for as long as the run lives: a socket the run makes again is shared again.
pub fn share_with_owner(socket: &Path, work: &Path) -> std::io::Result<bool> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
    let now = match std::fs::symlink_metadata(socket) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    if !now.file_type().is_socket() {
        return Err(std::io::Error::new(ErrorKind::InvalidInput, format!("{} is not a socket", socket.display())));
    }
    let owner = std::fs::metadata(work)?;
    let Some((uid, gid, mode)) = sharing((now.uid(), now.gid(), now.mode()), (owner.uid(), owner.gid())) else {
        return Ok(false);
    };
    // Narrow the mode first: a socket made with wider bits is never open to others while
    // it changes hands.
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(mode))?;
    std::os::unix::fs::lchown(socket, Some(uid), Some(gid))?;
    Ok(true)
}

/// One request on its own connection.
impl Command<'_> {
    fn execute(self, socket: &Path) -> Result<Value> {
        Control::connect(socket, ANSWER_S)?.request(self)
    }
}

/// Close the run, giving running calls `timeout_ms` to finish. False when no run was there.
pub fn close(socket: &Path, timeout_ms: u64) -> Result<bool> {
    match (Command::Close { timeout_ms }).execute(socket) {
        Ok(_) => Ok(true),
        Err(error) if not_running(&error) => Ok(false),
        Err(error) => Err(error),
    }
}

/// Post an event to `target`. With a `key`, a second post of the same key is journaled but
/// not taken again (per target instance).
pub fn post(socket: &Path, target: &str, name: &str, payload: &Value, key: Option<&str>) -> Result<Value> {
    Command::Event { target, name, payload, key }.execute(socket)
}

/// How many model calls may run at once (0 holds every model call).
pub fn set_model_limit(socket: &Path, limit: i64) -> Result<()> {
    Command::SetModelLimit { limit }.execute(socket).map(drop)
}

/// A run's current observation. A missing socket means the run has no status.
pub fn observed(socket: &Path) -> Result<Option<Status>> {
    match Command::Status.execute(socket) {
        Ok(status) => Ok(Some(Status::read(status))),
        Err(error) if not_running(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    /// A run's side of the socket that answers each request as `answer` says.
    fn serve(path: &Path, answer: impl Fn(&Value) -> Vec<Value> + Send + 'static) -> std::thread::JoinHandle<()> {
        let listener = UnixListener::bind(path).unwrap();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut writer = stream;
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap() > 0 {
                let request: Value = serde_json::from_str(line.trim_end()).unwrap();
                for reply in answer(&request) {
                    writer.write_all(format!("{reply}\n").as_bytes()).unwrap();
                }
                line.clear();
            }
        })
    }

    /// Against a real run: AFFORDANCE_CONTROL_SOCKET=PATH cargo test -- --ignored live_run
    #[test]
    #[ignore]
    fn live_run_status_subscribe_and_close() {
        let path = std::path::PathBuf::from(std::env::var("AFFORDANCE_CONTROL_SOCKET").unwrap());
        let status = observed(&path).unwrap().unwrap();
        assert!(status.agents.is_array(), "{status:?}");
        let mut watch = Control::connect(&path, 5.0).unwrap();
        watch.subscribe().unwrap();
        assert!(close(&path, 0).unwrap());
        loop {
            match watch.update().unwrap() {
                Some(Update::Status(_)) => continue,
                Some(Update::Exit) => break,
                None => panic!("the run disconnected before sending its exit"),
            }
        }
    }

    #[test]
    fn commands_keep_the_wire_field_order_and_omit_absent_keys() {
        let payload = json!({"text": "hi"});
        let cases = [
            (Command::Subscribe { streams: ["status"] }, r#"{"type":"subscribe","streams":["status"],"id":9}"#),
            (Command::Close { timeout_ms: 5 }, r#"{"type":"close","timeout_ms":5,"id":9}"#),
            (Command::Status, r#"{"type":"status","id":9}"#),
            (Command::SetModelLimit { limit: 0 }, r#"{"type":"set_model_limit","limit":0,"id":9}"#),
            (Command::Event { target: "worker", name: "message", payload: &payload, key: None },
             r#"{"type":"event","target":"worker","name":"message","payload":{"text":"hi"},"id":9}"#),
            (Command::Event { target: "worker", name: "message", payload: &payload, key: Some("task") },
             r#"{"type":"event","target":"worker","name":"message","payload":{"text":"hi"},"key":"task","id":9}"#),
        ];
        for (command, expected) in cases {
            assert_eq!(serde_json::to_string(&Request { command, id: 9 }).unwrap(), expected);
        }
    }

    #[test]
    fn a_status_reads_as_the_observed_shape() {
        let status = json!({"state": "closing", "wall_ms": 1500, "instances": [{"id": "agent-0", "state": "idle"}],
            "model_active": 2, "model_queued": 1});
        assert_eq!(serde_json::to_value(Status::deserialize(status).unwrap()).unwrap(), json!({"agents": [{"id": "agent-0", "state": "idle"}], "at": 1.5,
            "model_active": 2, "model_queued": 1, "quiescing": true}));
        assert_eq!(observed(Path::new("/nonexistent/affordance.sock")).unwrap(), None);
    }

    #[test]
    fn observed_status_round_trips_with_and_without_a_clock() {
        for wall_ms in [json!(1500), Value::Null] {
            let status = Status::read(json!({
                "instances": [{"id": "a0"}], "wall_ms": wall_ms, "model_active": 2,
                "model_queued": 1, "state": "closing"
            }));
            let bytes = serde_json::to_vec(&status).unwrap();
            assert_eq!(serde_json::from_slice::<Status>(&bytes).unwrap(), status);
        }
    }

    #[test]
    fn observed_status_passes_through_workers_and_commits() {
        let raw = json!({
            "state": "running",
            "wall_ms": 2500,
            "instances": [{"id": "a0", "state": "idle"}],
            "model_active": 1,
            "model_queued": 0,
            "workers": [{"worker": 0, "busy_ms": 120, "current": "a0", "queued": 3, "last_wait_ms": 45, "long_turns": 1}],
            "commits": {"count": 12, "p50_ms": 1.2, "p99_ms": 8.4, "max_ms": 15.0}
        });
        let status = Status::read(raw);
        let serialized = serde_json::to_value(&status).unwrap();
        assert_eq!(serialized["workers"][0]["busy_ms"], 120);
        assert_eq!(serialized["commits"]["p99_ms"], 8.4);
        let bytes = serde_json::to_vec(&status).unwrap();
        assert_eq!(serde_json::from_slice::<Status>(&bytes).unwrap(), status);
    }

    #[test]
    fn a_request_waits_for_its_own_answer_past_pushes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("control.sock");
        let server = serve(&path, |request| {
            let id = request["id"].clone();
            vec![
                json!({"type": "status", "value": {"state": "running"}}),
                json!({"type": "result", "id": id, "value": {"delivered": request["key"]}}),
            ]
        });
        let answer = post(&path, "agent-0", "operator", &json!({"text": "hi"}), Some("op-1")).unwrap();
        assert_eq!(answer, json!({"delivered": "op-1"}));
        server.join().unwrap();
    }

    #[test]
    fn a_refusal_is_a_control_error_and_no_run_is_not_running() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("control.sock");
        let server = serve(&path, |request| vec![json!({"type": "error", "id": request["id"], "message": "no such instance"})]);
        let error = post(&path, "nobody", "operator", &Value::Null, None).unwrap_err();
        assert!(error.message.contains("no such instance"), "{error}");
        server.join().unwrap();
        assert!(!close(&dir.path().join("absent.sock"), 0).unwrap());
    }

    fn mode_of(path: &Path) -> u32 {
        use std::os::unix::fs::MetadataExt;
        std::fs::symlink_metadata(path).unwrap().mode() & 0o7777
    }
    fn set_mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }
    fn me() -> (u32, u32) {
        unsafe { (libc::geteuid(), libc::getegid()) }
    }

    #[test]
    fn the_socket_goes_to_the_workspace_owner_alone() {
        let owner = (1000, 1000);
        assert_eq!(sharing((0, 0, 0o140600), owner), Some((1000, 1000, 0o600)), "root's, as the run makes it");
        assert_eq!(sharing((1000, 1000, 0o140777), owner), Some((1000, 1000, 0o600)), "never open to others");
        assert_eq!(sharing((1000, 1000, 0o140660), owner), Some((1000, 1000, 0o600)), "nor to a group");
        assert_eq!(sharing((1000, 0, 0o140600), owner), Some((1000, 1000, 0o600)));
        assert_eq!(sharing((1000, 1000, 0o140600), owner), None, "already shared");
    }

    #[test]
    fn share_with_owner_narrows_a_socket_and_leaves_anything_else() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path();
        std::fs::create_dir(work.join("runtime")).unwrap();
        let socket = work.join(SOCKET);
        assert!(!share_with_owner(&socket, work).unwrap(), "no socket yet");
        let _listener = UnixListener::bind(&socket).unwrap();
        set_mode(&socket, 0o777);
        assert!(share_with_owner(&socket, work).unwrap());
        assert_eq!(mode_of(&socket), 0o600);
        assert!(!share_with_owner(&socket, work).unwrap(), "nothing more to do");
        let file = work.join("runtime/not-a-socket");
        std::fs::write(&file, "").unwrap();
        set_mode(&file, 0o644);
        assert!(share_with_owner(&file, work).is_err());
        assert_eq!(mode_of(&file), 0o644, "only a socket is touched");
    }

    /// The node's service (not root) against a socket as the run makes it: refused until
    /// the launcher shares it, then answered, also when the share comes while it waits.
    #[test]
    fn an_unprivileged_client_reaches_the_run_once_its_launcher_shares_the_socket() {
        if me().0 == 0 {
            return; // root connects to anything: nothing to show
        }
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().to_path_buf();
        std::fs::create_dir(work.join("runtime")).unwrap();
        let socket = work.join(SOCKET);
        let server = serve(&socket, |r| vec![json!({"type": "result", "id": r["id"], "value": {"state": "closing"}})]);
        // Root's socket, 0600: for anyone but root (this test's user stands for the node's
        // service; a test cannot make a socket root's) no write permission.
        set_mode(&socket, 0o000);
        let refused = observed(&socket).unwrap_err();
        assert_eq!(refused.errno, Some(libc::EACCES), "{refused}");
        assert!(!not_running(&refused), "a refusal is not a run that is not there");
        let sharer = {
            let (socket, work) = (socket.clone(), work.clone());
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(SHARE_POLL_MS));
                share_with_owner(&socket, &work).unwrap()
            })
        };
        assert!(observed(&socket).unwrap().unwrap().quiescing, "the connect waits out the share");
        assert!(sharer.join().unwrap());
        assert_eq!(mode_of(&socket), 0o600);
        drop(server);
    }

    #[test]
    fn tcp_pointer_supports_observed_post_and_close() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path();
        std::fs::create_dir(work.join("runtime")).unwrap();
        let socket = work.join(SOCKET);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::fs::write(tcp_pointer_for(&socket), format!("{addr}\n")).unwrap();

        let server = std::thread::spawn(move || {
            for _ in 0..3 {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut writer = stream;
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() > 0 {
                    let req: Value = serde_json::from_str(line.trim_end()).unwrap();
                    let val = match req["type"].as_str() {
                        Some("status") => json!({"state": "running", "instances": [{"id": "a0"}], "wall_ms": 1500.0}),
                        Some("event") => json!({"delivered": true}),
                        Some("close") => json!({"closed": true}),
                        _ => json!({}),
                    };
                    let reply = json!({"type": "result", "id": req["id"], "value": val});
                    writer.write_all(format!("{reply}\n").as_bytes()).unwrap();
                }
            }
        });

        let st = observed(&socket).unwrap().unwrap();
        assert!(!st.quiescing);
        let posted = post(&socket, "a0", "message", &json!({"text": "hello"}), Some("op-1")).unwrap();
        assert_eq!(posted["delivered"], json!(true));
        assert!(close(&socket, 1000).unwrap());
        server.join().unwrap();
    }
}
