//! Reads of the files guests write: the console's one way to them.
//!
//! Guests write their fleet's exports (the registry ``fleet/`` and each writable volume
//! ``volumes/<name>``) as their own users, with whatever modes they choose (``mkstemp``
//! makes 0600). The console (the network-facing node API) holds no capability to read past
//! file modes, so a read bug in it reaches only what its own account may read. Every read
//! of guest-written content goes through ``Files``, which asks the root host service
//! (operation ``guest`` on its socket) to do it:
//!
//! - ``list``: the entries of directories (names and lstat), each compared first with the
//!   mtime the caller already knows, so an unchanged directory costs one ``fstat``;
//! - ``stat``: the lstat of paths (a symlink's text);
//! - ``open``: the host opens regular files read-only and passes the open descriptors back
//!   over its socket (``SCM_RIGHTS``); the console reads, streams or clones them itself.
//!
//! The host serves only paths that begin with one of the fleet's export roots
//! (``export_root``) in the named workspace of its own ``<controlRoot>/projects``, reached
//! from its own descriptor of that directory with no symlink followed at any component
//! (devices and FIFOs are never opened). Nothing else on the host is reachable this way:
//! not the workspace's ``keys/``, not another fleet, not the node's keys. On the host every
//! export root must be a filesystem of its own (its image mounted); one on the workspace's
//! device is an image that is not mounted, whose directory holds the raw ``export.img``,
//! and is refused (``EIO``). Without a host service (tests, whose exports are plain
//! directories) the test calls ``serve`` in its own process.
//!
//! Sizes are bounded in encoded bytes, never by counts alone (a name that is not UTF-8 takes
//! six bytes per byte in JSON): a ``list`` answer stops at ``ANSWER_BYTES`` (a page ends
//! early with ``more``; the directories left are answered ``again``), and the console splits
//! a ``list`` request at ``REQUEST_BYTES`` of paths. Both stay well under the host service's
//! frame limit (``LIMIT``).
//!
//! Every failure of the host service to answer, or its refusal, reaches the console's
//! readers as ``HostReadError``: an ``IoError`` (so a reader that skips an unreadable item
//! skips it) and ``Unavailable`` (so the node API answers 503).
//!
//! On the wire a request is ``{"operation": "guest", "workspace", "action", ...}`` with
//! ``after``, ``limit`` and ``dirs`` (``[[parts, known mtime], ...]``) for ``list`` and
//! ``paths`` for ``stat`` and ``open``, in that order. An answer is ``{"dirs": [...]}`` or
//! ``{"paths": [...]}``, one item per directory or path, or ``{"error": text}``.

pub const OPERATION: &str = "guest";

// descriptors in one answer (SCM_RIGHTS carries at most 253)
pub const MAX_OPEN: usize = 64;

// directories in one ``list`` request
pub const MAX_DIRS: usize = 20000;

// an answer's bytes (the host service's frame limit)
pub const LIMIT: usize = 94371840;

// a ``list`` answer's entries, encoded (as the listing counts them)
pub const ANSWER_BYTES: i64 = 33554432;

// a ``list`` request's paths, encoded
pub const REQUEST_BYTES: usize = 33554432;

use crate::{Error, Result};
use hostbase::filetree::{file_names, plain_names, Dir, Listing, Stat, Walker};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    ffi::{CString, OsStr},
    fs::File,
    io::Write,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::{ffi::OsStrExt, fs::MetadataExt, net::UnixStream},
    },
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
pub use hostbase::filetree::{FileTree, Listings, Opened};
pub const DIR_FLAGS: i32 = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;

/// One request to the host service: an action on paths of a workspace's exports.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub workspace: String,
    #[serde(flatten)]
    pub action: Action,
}
impl Request {
    /// A request as the host reads it off the socket. The action, then the workspace, are
    /// refused with the texts the host has always answered.
    pub fn parse(req: &serde_json::Value) -> Result<Self> {
        if !matches!(req.get("action").and_then(|a| a.as_str()), Some("list" | "stat" | "open")) {
            return Err(Error::control("guest action must be list, stat or open"));
        }
        if !req.get("workspace").is_some_and(|w| w.is_string()) {
            return Err(Error::control("guest needs the workspace's name"));
        }
        Self::deserialize(req).map_err(|e| Error::control(format!("guest request: {e}")))
    }
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "lowercase")]
pub enum Action {
    List { after: Option<String>, limit: Option<i64>, dirs: Vec<Dir> },
    Stat { paths: Vec<Vec<String>> },
    Open { paths: Vec<Vec<String>> },
}
/// A request as it is framed on the socket.
#[derive(Serialize)]
struct Framed<'a> {
    operation: &'static str,
    #[serde(flatten)]
    request: &'a Request,
}

/// The host service's answer, one item per directory or path asked.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Answer {
    Refused { error: String },
    Dirs { dirs: Vec<DirItem> },
    Paths { paths: Vec<PathItem> },
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DirItem {
    /// Not answered within this answer's budget: ask again.
    Again { again: bool },
    Failed(Failure),
    Listed(Listing),
}
#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PathItem {
    Failed(Failure),
    Stat(Stat),
    /// The index of its descriptor among those passed with the answer.
    Opened { fd: usize },
}
/// Why one item was not answered: its errno and text, and the kind of a path that is not a
/// regular file.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Failure {
    pub errno: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}
/// An answer and the descriptors passed with it.
pub type Reply = (Answer, Vec<OwnedFd>);
/// A frame's body and the descriptors passed with it.
type Frame = (Vec<u8>, Vec<OwnedFd>);

impl Failure {
    fn of(e: &Error) -> Self {
        let errno = e.errno.filter(|v| *v != 0).unwrap_or(libc::EIO);
        let kind = (e.class == "NotRegular")
            .then(|| e.attrs.get("kind").and_then(|k| k.as_str()).map(str::to_owned))
            .flatten();
        Self { errno, error: Some(hostbase::errors::strerror(errno)), kind }
    }
    fn error(&self) -> Error {
        if let Some(kind) = self.kind.as_deref().filter(|k| !k.is_empty()) {
            let message = format!("not a regular file (a {kind})");
            let mut e = Error::new("NotRegular", format!("[Errno {}] {message}", libc::EINVAL));
            e.errno = Some(libc::EINVAL);
            e.attrs.set("strerror", message.into());
            e.attrs.set("kind", kind.into());
            return e;
        }
        let message = self.error.clone().filter(|m| !m.is_empty()).unwrap_or_else(|| hostbase::errors::strerror(self.errno));
        let mut e = Error::os(self.errno, None);
        e.args = vec![self.errno.into(), message.into()];
        e
    }
}

impl Answer {
    fn dirs(self) -> Result<Vec<DirItem>> {
        match self {
            Answer::Dirs { dirs } => Ok(dirs),
            _ => Err(Error::value("the host service answered a listing without dirs")),
        }
    }
    fn paths(self) -> Result<Vec<PathItem>> {
        match self {
            Answer::Paths { paths } => Ok(paths),
            _ => Err(Error::value("the host service answered without paths")),
        }
    }
}

pub fn host_read_error(text: String) -> Error {
    // An IoError(EIO, text): args (5, text).
    let mut e = Error::with_args("HostReadError", vec![libc::EIO.into(), text.as_str().into()]);
    e.errno = Some(libc::EIO);
    e.attrs.set("strerror", text.into());
    e
}

/// How many leading names of `parts` are a fleet export root (`fleet/`, a volume): 0 when
/// the path is outside the exports.
pub fn export_root(parts: &[String]) -> usize {
    use multiplet_disk::exports::exportfs::{ADOPTING, DIRECTORIES, VOLUMES};
    match parts {
        [first, ..] if DIRECTORIES.contains(&first.as_str()) => 1,
        [first, name, ..] if first == VOLUMES && !(name.starts_with('.') || name.ends_with(ADOPTING)) => 2,
        _ => 0,
    }
}

fn open_dir(at: RawFd, name: &OsStr, flags: i32) -> Result<File> {
    let path = Path::new(name);
    let s = CString::new(name.as_bytes()).map_err(|_| Error::value("embedded null byte"))?;
    let fd = unsafe { libc::openat(at, s.as_ptr(), flags) };
    if fd < 0 {
        return Err(Error::last_os(Some(path)));
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}
fn workspace(root: &Path, name: &str) -> Result<File> {
    let not_ours = || Error::control("guest names a workspace of this node");
    plain_names(&[name.to_owned()]).map_err(|_| not_ours())?;
    let projects = {
        let base = open_dir(libc::AT_FDCWD, root.as_os_str(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC)?;
        open_dir(base.as_raw_fd(), OsStr::new("projects"), DIR_FLAGS)?
    };
    open_dir(projects.as_raw_fd(), OsStr::new(name), DIR_FLAGS)
        .map_err(|e| if e.is_os() { not_ours() } else { e })
}
/// A check that an export root below `work` is a filesystem of its own (its image
/// mounted), answered once per root.
fn mounted_exports(work: &File) -> Result<impl FnMut(&[String]) -> Result<()> + '_> {
    let dev = work.metadata().map_err(|e| Error::io(e, None))?.dev();
    let mut seen: HashMap<Vec<String>, bool> = HashMap::new();
    Ok(move |root: &[String]| {
        let own = match seen.get(root) {
            Some(own) => *own,
            None => {
                let check = || -> Result<bool> {
                    let mut fds: Vec<File> = vec![];
                    for name in root {
                        let at = fds.last().map(File::as_raw_fd).unwrap_or(work.as_raw_fd());
                        fds.push(open_dir(at, OsStr::new(name), DIR_FLAGS)?);
                    }
                    Ok(fds.last().unwrap().metadata().map_err(|e| Error::io(e, None))?.dev() != dev)
                };
                let own = match check() {
                    Err(e) if e.is_os() => true,
                    r => r?,
                };
                seen.insert(root.to_vec(), own);
                own
            }
        };
        if own {
            Ok(())
        } else {
            Err(Error::os_message(libc::EIO, "the export's storage image is not mounted"))
        }
    })
}
fn confined(parts: &[String], mounted: &mut Option<impl FnMut(&[String]) -> Result<()>>) -> Result<()> {
    plain_names(parts).map_err(|e| Error::os_message(libc::EINVAL, &e.to_string()))?;
    let n = export_root(parts);
    if n == 0 {
        return Err(Error::os_message(libc::EPERM, "outside the fleet's exports"));
    }
    if let Some(check) = mounted {
        check(&parts[..n])?;
    }
    Ok(())
}
fn oss(e: &Error) -> bool {
    e.is_os()
}
pub fn serve(req: &Request, control_root: &Path, images: bool) -> Result<Reply> {
    serve_with_budget(req, control_root, images, ANSWER_BYTES)
}
/// `serve` with a smaller answer budget (paging tests).
pub fn serve_with_budget(
    req: &Request,
    control_root: &Path,
    images: bool,
    answer_bytes: i64,
) -> Result<Reply> {
    let work = workspace(control_root, &req.workspace)?;
    let mut mounted = if images { Some(mounted_exports(&work)?) } else { None };
    let (paths, open) = match &req.action {
        Action::List { after, limit, dirs } => {
            if dirs.len() > MAX_DIRS {
                return Err(Error::control(format!("guest list needs at most {MAX_DIRS} directories")));
            }
            if limit.is_some_and(|l| l < 1) {
                return Err(Error::control("limit is a positive number"));
            }
            let mut items = vec![DirItem::Again { again: true }; dirs.len()];
            let mut indices = vec![];
            let mut asked = vec![];
            for (i, dir) in dirs.iter().enumerate() {
                match confined(&dir.0, &mut mounted) {
                    Ok(()) => {
                        indices.push(i);
                        asked.push(dir.clone());
                    }
                    Err(e) if oss(&e) => items[i] = DirItem::Failed(Failure::of(&e)),
                    Err(e) => return Err(e),
                }
            }
            let limit = limit.map(|l| usize::try_from(l).unwrap_or(usize::MAX));
            for (i, result) in indices.into_iter().zip({
                // Large directories keep only the next page of names in memory.
                let asked = asked.iter().map(|(parts, known)| (file_names(parts), *known));
                Walker::new(work.as_raw_fd()).listing(asked, after.as_deref(), limit, Some(answer_bytes))
            }) {
                items[i] = match result {
                    Ok(None) => DirItem::Again { again: true },
                    Ok(Some(listing)) => DirItem::Listed(listing),
                    Err(e) => {
                        let e: Error = e.into();
                        if oss(&e) { DirItem::Failed(Failure::of(&e)) } else { return Err(e) }
                    }
                };
            }
            return Ok((Answer::Dirs { dirs: items }, vec![]));
        }
        Action::Stat { paths } => (paths, false),
        Action::Open { paths } => (paths, true),
    };
    if paths.is_empty() || paths.len() > MAX_OPEN {
        let action = if open { "open" } else { "stat" };
        return Err(Error::control(format!("guest {action} needs 1 to {MAX_OPEN} paths")));
    }
    let mut items = vec![];
    let mut fds = vec![];
    for parts in paths {
        let result = confined(parts, &mut mounted).and_then(|()| {
            if open {
                fds.push(Walker::new(work.as_raw_fd()).open_regular(&file_names(parts)?)?);
                Ok(PathItem::Opened { fd: fds.len() - 1 })
            } else {
                Ok(PathItem::Stat(Walker::new(work.as_raw_fd()).stat(&file_names(parts)?)?))
            }
        });
        items.push(match result {
            Err(e) if oss(&e) => PathItem::Failed(Failure::of(&e)),
            r => r?,
        });
    }
    Ok((Answer::Paths { paths: items }, fds))
}
/// One frame read from the socket as JSON, with its descriptors.
pub fn _read_answer(socket: &UnixStream) -> Result<(serde_json::Value, Vec<OwnedFd>)> {
    let (body, fds) = read_answer(socket, None)?;
    Ok((serde_json::from_slice(&body).map_err(|e| Error::value(e.to_string()))?, fds))
}
fn read_answer(socket: &UnixStream, until: Option<std::time::Instant>) -> Result<Frame> {
    let mut data = vec![];
    let mut fds = vec![];
    loop {
        if data.len() >= 4 {
            let len = u32::from_be_bytes(data[..4].try_into().unwrap()) as usize;
            if data.len() >= 4 + len {
                break;
            }
            if len > LIMIT {
                return Err(Error::value("the host service's answer is too large"));
            }
        }
        let mut chunk = vec![0u8; 1 << 18];
        let mut iov = libc::iovec {
            iov_base: chunk.as_mut_ptr().cast(),
            iov_len: chunk.len(),
        };
        // Room for MAX_OPEN descriptors.
        let ctrl_len =
            unsafe { libc::CMSG_LEN((MAX_OPEN * size_of::<i32>()) as u32) } as usize;
        let mut control = vec![0usize; ctrl_len.div_ceil(size_of::<usize>())];
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = ctrl_len;
        let n = loop {
            if let Some(until) = until {
                wait_socket(socket.as_raw_fd(), libc::POLLIN, until)?;
            }
            let n = unsafe { libc::recvmsg(socket.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC) };
            if n >= 0 {
                break n as usize;
            }
            let e = Error::last_os(None);
            if e.errno != Some(libc::EINTR) && !(until.is_some() && e.errno == Some(libc::EAGAIN)) {
                return Err(e);
            }
        };
        unsafe {
            let mut c = libc::CMSG_FIRSTHDR(&msg);
            while !c.is_null() {
                if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                    let size = ((*c).cmsg_len as usize).saturating_sub(libc::CMSG_LEN(0) as usize);
                    let ptr = libc::CMSG_DATA(c).cast::<i32>();
                    for i in 0..size / size_of::<i32>() {
                        fds.push(OwnedFd::from_raw_fd(ptr.add(i).read_unaligned()));
                    }
                }
                c = libc::CMSG_NXTHDR(&msg, c);
            }
        }
        if msg.msg_flags & libc::MSG_CTRUNC != 0 {
            return Err(Error::value(
                "descriptors from the host service were cut off",
            ));
        }
        if n == 0 {
            return Err(Error::os_message(
                libc::ECONNRESET,
                "the host service closed the connection",
            ));
        }
        data.extend_from_slice(&chunk[..n]);
    }
    data.drain(..4);
    Ok((data, fds))
}
fn wait_socket(fd: RawFd, events: i16, until: std::time::Instant) -> Result<()> {
    loop {
        let left = until.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return Err(Error::new("Timeout", "timed out"));
        }
        let mut poll = libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        let ms = left.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128) as i32;
        let result = unsafe { libc::poll(&mut poll, 1, ms) };
        if result > 0 {
            return Ok(());
        }
        if result == 0 {
            return Err(Error::new("Timeout", "timed out"));
        }
        let e = Error::last_os(None);
        if e.errno != Some(libc::EINTR) {
            return Err(e);
        }
    }
}
fn timeout() -> std::time::Instant {
    std::time::Instant::now() + Duration::from_secs(multiplet_config::get().vm.guest_file_timeout_s)
}
fn connect(path: &Path, until: std::time::Instant) -> Result<UnixStream> {
    let raw = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            0,
        )
    };
    if raw < 0 {
        return Err(Error::last_os(None));
    }
    let stream = unsafe { UnixStream::from_raw_fd(raw) };
    let bytes = path.as_os_str().as_bytes();
    let abstract_path = bytes.first() == Some(&0);
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    let name_len = bytes.len() + usize::from(!abstract_path);
    if name_len > addr.sun_path.len() {
        return Err(Error::os_plain("AF_UNIX path too long"));
    }
    addr.sun_family = libc::AF_UNIX as _;
    for (c, b) in addr.sun_path.iter_mut().zip(bytes) {
        *c = *b as _;
    }
    let size = std::mem::offset_of!(libc::sockaddr_un, sun_path) + name_len;
    let rc = unsafe { libc::connect(raw, (&addr as *const libc::sockaddr_un).cast(), size as _) };
    if rc < 0 {
        let e = Error::last_os(None);
        if !matches!(e.errno, Some(libc::EINPROGRESS | libc::EINTR)) {
            return Err(e);
        }
        wait_socket(raw, libc::POLLOUT, until)?;
        if let Some(error) = stream.take_error().map_err(|e| Error::io(e, None))? {
            return Err(Error::io(error, None));
        }
    }
    Ok(stream)
}
fn send_all(mut socket: &UnixStream, mut frame: &[u8], until: std::time::Instant) -> Result<()> {
    while !frame.is_empty() {
        wait_socket(socket.as_raw_fd(), libc::POLLOUT, until)?;
        match socket.write(frame) {
            Ok(0) => return Err(Error::io(std::io::ErrorKind::WriteZero.into(), None)),
            Ok(n) => frame = &frame[n..],
            Err(e) if matches!(e.raw_os_error(), Some(libc::EINTR | libc::EAGAIN)) => continue,
            Err(e) => return Err(Error::io(e, None)),
        }
    }
    Ok(())
}

static CONNECTIONS: std::sync::LazyLock<std::sync::Mutex<(u32, HashMap<PathBuf, Vec<UnixStream>>)>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new((std::process::id(), HashMap::new())));

fn exchange(path: &Path, frame: &[u8]) -> Result<Frame> {
    for attempt in 0..2 {
        let prev = {
            let mut guard = CONNECTIONS.lock().unwrap_or_else(|p| p.into_inner());
            if guard.0 != std::process::id() {
                guard.1.clear();
                guard.0 = std::process::id();
            }
            guard.1.get_mut(path).and_then(Vec::pop)
        };
        let reused = prev.is_some();
        let until = timeout();
        let stream = if let Some(s) = prev {
            s
        } else {
            connect(path, until)?
        };
        match send_all(&stream, frame, until).and_then(|_| read_answer(&stream, Some(until))) {
            Ok(answer) => {
                let mut guard = CONNECTIONS.lock().unwrap_or_else(|p| p.into_inner());
                let pool = guard.1.entry(path.into()).or_default();
                if pool.len() < 16 {
                    pool.push(stream);
                }
                return Ok(answer);
            }
            Err(e)
                if reused
                    && attempt == 0
                    && (matches!(e.errno, Some(libc::EPIPE | libc::ESHUTDOWN | libc::ECONNRESET))
                        || matches!(e.class.as_str(), "BrokenPipe" | "ConnectionReset")) =>
            {
                ()
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!()
}

/// A command request uses a fresh connection. The host may have acted even if
/// the reply is lost, so the transport leaves retry policy to its caller.

/// A command request uses a fresh connection. The host may have acted even if
/// the reply is lost, so the transport leaves retry policy to its caller.
pub(crate) fn command(path: &Path, body: &[u8], until: std::time::Instant) -> Result<serde_json::Value> {
    let reply = command_bytes(path, body, until)?;
    serde_json::from_slice(&reply).map_err(|e| Error::value(e.to_string()))
}

/// Framed JSON command to `multiplet-host`, returning the raw reply bytes.
pub fn command_bytes(path: &Path, body: &[u8], until: std::time::Instant) -> Result<Vec<u8>> {
    if body.is_empty() || body.len() >= LIMIT {
        return Err(Error::value("invalid message size"));
    }
    let socket = connect(path, until)?;
    send_all(&socket, &(body.len() as u32).to_be_bytes(), until)?;
    send_all(&socket, body, until)?;
    let (reply, descriptors) = read_answer(&socket, Some(until))?;
    if !descriptors.is_empty() {
        return Err(Error::value("unexpected descriptors in the host command reply"));
    }
    Ok(reply)
}

/// Guest reads through the host service at `socket_path`.
pub struct Client {
    pub socket_path: PathBuf,
}
impl Client {
    pub fn call(&self, req: &Request) -> Result<Reply> {
        let path = &self.socket_path;
        let framed = serde_json::to_value(Framed { operation: OPERATION, request: req }).map_err(|e| Error::value(e.to_string()))?;
        let body = hostbase::doc::try_dumps(&framed)?;
        let len = u32::try_from(body.len())
            .map_err(|_| Error::new("error", "'I' format requires 0 <= number <= 4294967295"))?;
        let mut frame = len.to_be_bytes().to_vec();
        frame.extend_from_slice(body.as_bytes());
        let did_not_answer = |e: Error| {
            if oss(&e) || e.is_value() {
                host_read_error(format!("the host service did not answer a file read: {e}"))
            } else {
                e
            }
        };
        let (body, fds) = exchange(path, &frame).map_err(did_not_answer)?;
        let answer = serde_json::from_slice(&body).map_err(|e| did_not_answer(Error::value(e.to_string())))?;
        if let Answer::Refused { error } = &answer {
            return Err(host_read_error(format!("the host service refused a file read: {error}")));
        }
        Ok((answer, fds))
    }
}

/// The client's call, which the run viewer and archive readers substitute in tests.
pub trait GuestCall {
    fn call(&self, req: &Request) -> Result<Reply>;
}
impl GuestCall for Client {
    fn call(&self, req: &Request) -> Result<Reply> {
        Client::call(self, req)
    }
}

/// A workspace's exports as a file tree read through the host service.
pub struct Files<'a> {
    pub client: &'a dyn GuestCall,
    pub work: PathBuf,
    pub request_bytes: usize,
}
impl<'a> Files<'a> {
    pub fn new(client: &'a dyn GuestCall, work: &Path) -> Self {
        Self { client, work: work.into(), request_bytes: REQUEST_BYTES }
    }
    fn call(&self, action: Action) -> Result<Reply> {
        let name = match self.work.components().next_back() {
            Some(std::path::Component::Normal(s)) => s.to_string_lossy().into_owned(),
            Some(std::path::Component::ParentDir) => "..".into(),
            _ => String::new(),
        };
        self.client.call(&Request { workspace: name, action })
    }
}
impl FileTree for Files<'_> {
    fn listing(&self, dirs: &[Dir], after: Option<&str>, limit: Option<usize>) -> kernel::Result<Listings> {
        // Twelve bytes per character allows for a surrogate pair in the outgoing JSON.
        let sizes: Vec<usize> = dirs
            .iter()
            .map(|(parts, _)| 4 * parts.len() + 32 + parts.iter().map(|name| 12 * name.chars().count()).sum::<usize>())
            .collect();
        let mut out: Listings = (0..dirs.len()).map(|_| Ok(None)).collect();
        let mut pending = (0..dirs.len()).collect::<Vec<_>>();
        while !pending.is_empty() {
            let mut count = 0;
            let mut size = 0;
            for &i in &pending {
                if count > 0 && (count == MAX_DIRS || size + sizes[i] > self.request_bytes) {
                    break;
                }
                count += 1;
                size += sizes[i];
            }
            let batch = &pending[..count];
            let (answer, _) = self.call(Action::List {
                after: after.map(str::to_owned),
                limit: limit.map(|l| l as i64),
                dirs: batch.iter().map(|&i| dirs[i].clone()).collect(),
            })?;
            let mut again = vec![];
            for (&i, item) in batch.iter().zip(answer.dirs()?) {
                match item {
                    DirItem::Again { .. } => again.push(i),
                    DirItem::Failed(failure) => out[i] = Err(failure.error().into()),
                    DirItem::Listed(listing) => out[i] = Ok(Some(listing)),
                }
            }
            if again.len() == count {
                return Err(host_read_error("the host service answered no directory of a listing".into()).into());
            }
            again.extend_from_slice(&pending[count..]);
            pending = again;
        }
        Ok(out)
    }
    fn stat(&self, parts: &[String]) -> kernel::Result<Stat> {
        let (answer, _) = self.call(Action::Stat { paths: vec![parts.to_vec()] })?;
        match answer.paths()?.into_iter().next() {
            Some(PathItem::Stat(stat)) => Ok(stat),
            Some(PathItem::Failed(failure)) => Err(failure.error().into()),
            _ => Err(Error::index("the host service answered no stat").into()),
        }
    }
    fn open(&self, paths: &[Vec<String>]) -> kernel::Result<Vec<kernel::Result<Opened>>> {
        let mut out = vec![];
        for batch in paths.chunks(MAX_OPEN) {
            let (answer, fds) = self.call(Action::Open { paths: batch.to_vec() })?;
            let fds: Vec<_> = fds.into_iter().map(Arc::new).collect();
            for item in answer.paths()? {
                out.push(match item {
                    PathItem::Opened { fd } => {
                        Ok(Arc::clone(fds.get(fd).ok_or_else(|| Error::index("received file descriptor index out of range"))?))
                    }
                    PathItem::Failed(failure) => Err(failure.error().into()),
                    PathItem::Stat(_) => return Err(Error::value("the host service answered an open with a stat").into()),
                });
            }
        }
        Ok(out)
    }
    fn open_file(&self, parts: &[String]) -> kernel::Result<Opened> {
        self.open(&[parts.to_vec()])?
            .into_iter()
            .next()
            .ok_or_else(|| Error::index("host service returned empty open response"))?
    }
}
/// A run folder: its exports read through the host service (`guest`), the rest directly.
pub struct RunFiles<'a> {
    pub guest: &'a dyn FileTree,
    pub local: &'a dyn FileTree,
}
impl<'a> RunFiles<'a> {
    pub fn new(guest: &'a dyn FileTree, local: &'a dyn FileTree) -> Self {
        Self { guest, local }
    }
    fn side(&self, parts: &[String]) -> &'a dyn FileTree {
        if export_root(parts) > 0 {
            self.guest
        } else {
            self.local
        }
    }
    /// `call` on each side with the items that belong to it, the answers in the items' order.
    fn split<T: Clone, R>(
        &self,
        items: &[T],
        key: impl Fn(&T) -> &[String],
        call: impl Fn(&dyn FileTree, &[T]) -> kernel::Result<Vec<R>>,
    ) -> kernel::Result<Vec<Option<R>>> {
        let mut out = (0..items.len()).map(|_| None).collect::<Vec<_>>();
        for (guest, side) in [(true, self.guest), (false, self.local)] {
            let selected: Vec<usize> = (0..items.len()).filter(|&i| (export_root(key(&items[i])) > 0) == guest).collect();
            if !selected.is_empty() {
                let part = selected.iter().map(|&i| items[i].clone()).collect::<Vec<_>>();
                for (i, r) in selected.into_iter().zip(call(side, &part)?) {
                    out[i] = Some(r);
                }
            }
        }
        Ok(out)
    }
    pub fn listing(&self, dirs: &[Dir], after: Option<&str>, limit: Option<usize>) -> kernel::Result<Listings> {
        Ok(self
            .split(dirs, |d| &d.0, |s, p| s.listing(p, after, limit))?
            .into_iter()
            .map(|p| p.unwrap_or(Ok(None)))
            .collect())
    }
    pub fn stat(&self, parts: &[String]) -> kernel::Result<Stat> {
        self.side(parts).stat(parts)
    }
    pub fn open(&self, paths: &[Vec<String>]) -> kernel::Result<Vec<Option<kernel::Result<Opened>>>> {
        self.split(paths, |p| p, |s, p| s.open(p))
    }
    pub fn open_file(&self, parts: &[String]) -> kernel::Result<Opened> {
        self.side(parts).open_file(parts)
    }
}

/// Plain names only (not empty, ``.`` or ``..``, no ``/`` or NUL): a bad one is EINVAL.
pub fn check_names(parts: &[&str]) -> kernel::Result<()> {
    match parts.iter().find(|n| matches!(**n, "" | "." | "..") || n.contains(['/', '\0'])) {
        Some(bad) => Err(kernel::Error::errno(libc::EINVAL, None).context(format!("invalid path component {bad:?}"))),
        None => Ok(()),
    }
}
