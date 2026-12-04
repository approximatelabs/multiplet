//! The node's storage readiness, and a bounded NFS RPC NULL probe.
//!
//! Every fleet has its own NFS server; the node is ready when it can start one. `probe`
//! checks one server's responsiveness (nfs.serve waits on it), never by entering an NFS
//! mount or control file: RPC NULL establishes service responsiveness, not export
//! correctness or durable guest writes.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use multiplet_kernel::clock::{monotonic, wall_time};
use multiplet_kernel::{Error, Result};
use serde::Serialize;

/// The NFS server each fleet's exports are served by.
pub const GANESHA: &str = "/usr/bin/ganesha.nfsd";

/// One readiness check: what was checked, when, and its verdict.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Health {
    pub kind: &'static str,
    pub check: &'static str,
    pub checked_at: f64,
    pub ready: bool,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<f64>,
}

static CACHE: Mutex<Option<(Health, f64)>> = Mutex::new(None);

fn io(error: std::io::Error) -> Error {
    Error::os(&error, None)
}

/// One RPC NULL call to NFSv4 at `address`, answered within `deadline`.
fn exchange(stream: &mut TcpStream, deadline: Instant, xid: u32) -> Result<()> {
    let left = || deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())
        .ok_or_else(|| Error::new(multiplet_kernel::Kind::Timeout, "NFS RPC deadline exceeded"));
    // CALL, RPCv2, NFS program, NFSv4, NULL, AUTH_NULL credential/verifier, one fragment.
    let mut message = (0x8000_0000u32 | 40).to_be_bytes().to_vec();
    for word in [xid, 0, 2, 100003, 4, 0, 0, 0, 0, 0] {
        message.extend_from_slice(&word.to_be_bytes());
    }
    stream.set_write_timeout(Some(left()?)).map_err(io)?;
    stream.write_all(&message).map_err(io)?;
    let mut receive = |count: usize| -> Result<Vec<u8>> {
        let mut buffer = vec![0u8; count];
        let mut filled = 0;
        while filled < count {
            stream.set_read_timeout(Some(left()?)).map_err(io)?;
            match stream.read(&mut buffer[filled..]) {
                Ok(0) => return Err(Error::new(multiplet_kernel::Kind::Io, "NFS RPC closed without a complete reply")),
                Ok(read) => filled += read,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(io(e)),
            }
        }
        Ok(buffer)
    };
    let mut reply: Vec<u8> = Vec::new();
    loop {
        let marker = u32::from_be_bytes(receive(4)?.try_into().unwrap());
        let length = (marker & 0x7fff_ffff) as usize;
        if reply.len() + length > 4096 {
            return Err(Error::invalid("oversized NFS RPC reply"));
        }
        reply.extend(receive(length)?);
        if marker & 0x8000_0000 != 0 {
            break;
        }
    }
    if reply.len() < 24 {
        return Err(Error::invalid("short NFS RPC reply"));
    }
    let word = |at: usize| u32::from_be_bytes(reply[at..at + 4].try_into().unwrap());
    let (rxid, kind, accepted, verifier_length) = (word(0), word(4), word(8), word(16));
    let offset = 20 + ((verifier_length as u64 + 3) & !3u64);
    if (rxid, kind, accepted) != (xid, 1, 0) || offset + 4 > reply.len() as u64 {
        return Err(Error::invalid("invalid or rejected NFS RPC reply"));
    }
    match word(offset as usize) {
        0 => Ok(()),
        status => Err(Error::invalid(format!("NFSv4 RPC NULL rejected ({status})"))),
    }
}

/// Connect to the first of `host`'s addresses that answers, within the deadline.
fn connect(host: &str, port: u16, deadline: Instant) -> Result<TcpStream> {
    let mut last = Error::new(multiplet_kernel::Kind::Io, format!("{host} has no address"));
    for address in (host, port).to_socket_addrs().map_err(io)? {
        let Some(left) = deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero()) else { break };
        match TcpStream::connect_timeout(&address, left) {
            Ok(stream) => return Ok(stream),
            Err(e) => last = io(e),
        }
    }
    Err(last)
}

/// Whether the NFSv4 server at `host:port` answers an RPC NULL within `timeout` seconds.
pub fn probe(host: &str, port: u16, timeout: f64) -> Health {
    let started = monotonic();
    let deadline = Instant::now() + Duration::from_secs_f64(timeout.max(0.0));
    let mut xid = [0u8; 4];
    unsafe { libc::getrandom(xid.as_mut_ptr().cast(), xid.len(), 0) };
    let answered = connect(host, port, deadline).and_then(|mut stream| exchange(&mut stream, deadline, u32::from_be_bytes(xid)));
    let (ready, detail) = match answered {
        Ok(()) => (true, "NFSv4 service responds; exports are checked per operation".to_string()),
        Err(error) => (false, format!("NFSv4 service unavailable: {error}")),
    };
    let elapsed_ms = ((monotonic() - started) * 10_000.0).round() / 10.0;
    Health { kind: "nfs4", check: "rpc-null", checked_at: wall_time(), ready, detail, elapsed_ms: Some(elapsed_ms) }
}

/// Whether the NFS server program at `ganesha` is installed.
pub fn installed_at(ganesha: &str) -> Health {
    use std::os::unix::fs::PermissionsExt;
    let executable = std::fs::metadata(ganesha).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0);
    let detail = if executable {
        "each fleet's NFS server starts with it (NFS-Ganesha)".to_string()
    } else {
        format!("{ganesha} is missing: install nfs-ganesha and nfs-ganesha-vfs (node/docs/operations.md, Shared storage)")
    };
    Health { kind: "nfs4", check: "nfs-ganesha", checked_at: wall_time(), ready: executable, detail, elapsed_ms: None }
}

/// The node's readiness, checked at most once a second.
pub fn status() -> Health {
    let mut cache = CACHE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let now = monotonic();
    match cache.as_ref() {
        Some((health, expires)) if now < *expires => health.clone(),
        _ => cache.insert((installed_at(GANESHA), now + 1.0)).0.clone(),
    }
}

/// Unavailable with the readiness's detail unless it is ready.
pub fn require_of(health: &Health) -> Result<()> {
    if !health.ready {
        return Err(Error::unavailable(health.detail.clone()));
    }
    Ok(())
}

pub fn require() -> Result<()> {
    require_of(&status())
}
