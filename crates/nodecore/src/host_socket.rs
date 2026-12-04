//! The host agent's length-prefixed Unix socket protocol. The listener grants
//! access to its service account before a connection reaches this handler.

use crate::{deletion_fence, guest_files, Error, Result};
use serde_json::Value;
use std::{
    ffi::CString,
    fs,
    io::{self, Read, Write},
    mem::{size_of, zeroed},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::{
            ffi::OsStrExt,
            net::{UnixListener, UnixStream},
        },
    },
    path::Path,
    time::Duration,
};

/// Bind before starting the listener's request threads. `umask` is process-wide.
/// The socket must be private from its creation because a caller queued before
/// a subsequent chmod would otherwise be served by the privileged listener.
pub fn bind_socket(path: &Path, uid: u32, gid: u32) -> Result<UnixListener> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| Error::io(e, Some(parent)))?;
    }
    match fs::remove_file(path) {
        Ok(()) => (),
        Err(err) if err.kind() == io::ErrorKind::NotFound => (),
        Err(err) => return Err(Error::io(err, Some(path))),
    }
    let name = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| Error::value("embedded null byte"))?;
    // SAFETY: this is called in the listener startup path before request threads,
    // and the previous process mask is restored even if bind fails.
    let previous = unsafe { libc::umask(0o177) };
    let listener = UnixListener::bind(path);
    unsafe { libc::umask(previous) };
    let listener = listener.map_err(|err| Error::io(err, Some(path)))?;
    // SAFETY: name is NUL terminated and refers to the just-bound socket.
    if unsafe { libc::chown(name.as_ptr(), uid, gid) } != 0 {
        let failure = Error::last_os(Some(path));
        let _ = fs::remove_file(path);
        return Err(failure);
    }
    Ok(listener)
}

pub fn peer_uid(socket: &UnixStream) -> Result<u32> {
    // SAFETY: the kernel initializes this ucred on a successful getsockopt.
    let mut credential: libc::ucred = unsafe { zeroed() };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(socket.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED,
            (&mut credential as *mut libc::ucred).cast(), &mut len)
    };
    if rc != 0 {
        return Err(Error::last_os(None));
    }
    if len as usize != size_of::<libc::ucred>() {
        return Err(Error::control("host socket returned incomplete peer credentials"));
    }
    Ok(credential.uid)
}

/// Serve one driver request per connection, or reuse it for guest file reads.
pub fn serve_connection(
    mut socket: UnixStream,
    control_root: &Path,
    guest: impl Fn(&guest_files::Request) -> Result<guest_files::Reply>,
    dispatch: impl Fn(&Value) -> Result<Value>,
) -> Result<()> {
    socket
        .set_read_timeout(Some(Duration::from_secs_f64(multiplet_config::get().driver.host_request_timeout_s)))
        .map_err(io_error)?;
    socket
        .set_write_timeout(Some(Duration::from_secs_f64(multiplet_config::get().driver.host_request_timeout_s)))
        .map_err(io_error)?;
    while let Some(request) = read_request(&mut socket) {
        let is_guest = request
            .as_ref()
            .ok()
            .and_then(|req| req.get("operation")?.as_str())
            == Some(guest_files::OPERATION);
        let answer = request.and_then(|req| {
            if is_guest {
                let req = guest_files::Request::parse(&req)?;
                let (answer, fds) = guest(&req)?;
                Ok((serde_json::to_value(answer).map_err(|e| Error::value(e.to_string()))?, fds))
            } else {
                dispatch_fenced(control_root, &req, &dispatch).map(|body| (body, Vec::new()))
            }
        });
        let (body, fds) = answer.unwrap_or_else(|err| {
            (serde_json::json!({"error": err.to_string()}), Vec::new())
        });
        if let Err(err) = write_answer(&mut socket, &body, &fds) {
            if matches!(err.errno, Some(libc::EPIPE | libc::ECONNRESET)) {
                return Ok(());
            }
            return Err(err);
        }
        if !is_guest {
            break;
        }
    }
    Ok(())
}

fn read_request(socket: &mut UnixStream) -> Option<Result<Value>> {
    let mut len = [0; 4];
    match socket.read_exact(&mut len[..1]) {
        Ok(()) => (),
        // A timed-out idle connection or a peer closing it ends the conversation.
        Err(_) => return None,
    }
    if let Err(err) = socket.read_exact(&mut len[1..]) {
        return Some(Err(if err.kind() == io::ErrorKind::UnexpectedEof {
            Error::new("error", "short length prefix: expected 4 bytes")
        } else {
            io_error(err)
        }));
    }
    let size = u32::from_be_bytes(len) as usize;
    if size == 0 || size >= guest_files::LIMIT {
        return Some(Err(Error::value("invalid message size")));
    }
    let mut body = Vec::new();
    // Grow with bytes actually delivered. A frame header alone does not reserve 90 MiB.
    match socket.take(size as u64).read_to_end(&mut body) {
        Ok(n) if n == size => Some(serde_json::from_slice(&body).map_err(|err| Error::value(err.to_string()))),
        Ok(_) => Some(Err(Error::value("incomplete host request"))),
        Err(err) => Some(Err(io_error(err))),
    }
}

fn dispatch_fenced(
    control_root: &Path,
    req: &Value,
    dispatch: &impl Fn(&Value) -> Result<Value>,
) -> Result<Value> {
    let fields = req.as_object().ok_or_else(|| Error::type_error("a host request is a JSON object"))?;
    if fields.get("operation").and_then(Value::as_str) == Some("storage")
        && matches!(
            fields.get("action").and_then(Value::as_str),
            Some("forget" | "verify-forget")
        )
    {
        return dispatch(req);
    }
    let Some(work) = fields.get("workspace").and_then(Value::as_str) else {
        return dispatch(req);
    };
    let work = hostbase::system::resolve(&hostbase::system::lexical(Path::new(work)))?;
    let projects = hostbase::system::resolve(control_root)?.join("projects");
    if work.starts_with(&projects) {
        deletion_fence::writer(&work, || dispatch(req))
    } else {
        dispatch(req)
    }
}

fn io_error(err: io::Error) -> Error {
    Error::io(err, None)
}

fn write_answer(socket: &mut UnixStream, body: &Value, fds: &[OwnedFd]) -> Result<()> {
    let body = hostbase::doc::try_dumps(body)?;
    let size = u32::try_from(body.len()).map_err(|_| Error::value("host answer too large"))?;
    if fds.is_empty() {
        socket.write_all(&size.to_be_bytes()).map_err(io_error)?;
        return socket.write_all(body.as_bytes()).map_err(io_error);
    }
    if fds.len() > guest_files::MAX_OPEN {
        return Err(Error::value("too many guest file descriptors"));
    }
    let mut frame = size.to_be_bytes().to_vec();
    frame.extend_from_slice(body.as_bytes());
    let bytes = (fds.len() * size_of::<libc::c_int>()) as u32;
    // SAFETY: CMSG_SPACE accepts this bounded descriptor byte count. The buffer
    // uses usize alignment, sufficient for the Linux ancillary-data header.
    let space = unsafe { libc::CMSG_SPACE(bytes) } as usize;
    let mut control = vec![0usize; space.div_ceil(size_of::<usize>())];
    let mut data = libc::iovec {
        iov_base: frame.as_mut_ptr().cast(),
        iov_len: frame.len(),
    };
    // SAFETY: a zeroed msghdr is valid with an empty address. All buffers stay
    // live until sendmsg returns, and fds are owned by the caller throughout.
    let mut message: libc::msghdr = unsafe { zeroed() };
    message.msg_iov = &mut data;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    message.msg_controllen = space;
    let sent = unsafe {
        let header = libc::CMSG_FIRSTHDR(&message);
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = libc::CMSG_LEN(bytes) as usize;
        let descriptors = libc::CMSG_DATA(header).cast::<libc::c_int>();
        for (index, fd) in fds.iter().enumerate() {
            descriptors.add(index).write_unaligned(fd.as_raw_fd());
        }
        loop {
            let sent = libc::sendmsg(socket.as_raw_fd(), &message, libc::MSG_NOSIGNAL);
            if sent > 0 {
                break sent as usize;
            }
            if sent == 0 {
                return Err(io_error(io::ErrorKind::WriteZero.into()));
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(io_error(err));
            }
        }
    };
    // Ancillary data accompanied the first successful send. Finish a partial
    // send without attaching the descriptors again.
    socket.write_all(&frame[sent..]).map_err(io_error)
}
