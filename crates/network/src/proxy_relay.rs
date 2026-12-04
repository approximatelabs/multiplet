//! Bounded, bidirectional relay after a validated WebSocket upgrade.

use crate::proxy_http::Buffered;
use openssl::ssl::{ErrorCode, SslStream};
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

pub(crate) enum Step {
    Bytes(usize),
    Wait(i16),
}

pub(crate) trait Io: Read + Write {
    fn socket(&self) -> &TcpStream;
    fn read_step(&mut self, bytes: &mut [u8]) -> io::Result<Step>;
    fn write_step(&mut self, bytes: &[u8]) -> io::Result<Step>;
}

fn tcp_step(result: io::Result<usize>, event: i16) -> io::Result<Step> {
    match result {
        Ok(size) => Ok(Step::Bytes(size)),
        Err(err) if err.kind() == io::ErrorKind::WouldBlock => Ok(Step::Wait(event)),
        Err(err) => Err(err),
    }
}

impl Io for TcpStream {
    fn socket(&self) -> &TcpStream {
        self
    }
    fn read_step(&mut self, bytes: &mut [u8]) -> io::Result<Step> {
        tcp_step(self.read(bytes), libc::POLLIN)
    }
    fn write_step(&mut self, bytes: &[u8]) -> io::Result<Step> {
        tcp_step(self.write(bytes), libc::POLLOUT)
    }
}

fn tls_step(result: Result<usize, openssl::ssl::Error>) -> io::Result<Step> {
    match result {
        Ok(size) => Ok(Step::Bytes(size)),
        Err(err) => match err.code() {
            ErrorCode::ZERO_RETURN => Ok(Step::Bytes(0)),
            ErrorCode::WANT_READ => Ok(Step::Wait(libc::POLLIN)),
            ErrorCode::WANT_WRITE => Ok(Step::Wait(libc::POLLOUT)),
            _ => Err(io::Error::other(err)),
        },
    }
}

impl<T: Io> Io for SslStream<T> {
    fn socket(&self) -> &TcpStream {
        self.get_ref().socket()
    }
    fn read_step(&mut self, bytes: &mut [u8]) -> io::Result<Step> {
        tls_step(self.ssl_read(bytes))
    }
    fn write_step(&mut self, bytes: &[u8]) -> io::Result<Step> {
        tls_step(self.ssl_write(bytes))
    }
}

impl Io for Box<dyn Io> {
    fn socket(&self) -> &TcpStream {
        self.as_ref().socket()
    }
    fn read_step(&mut self, bytes: &mut [u8]) -> io::Result<Step> {
        self.as_mut().read_step(bytes)
    }
    fn write_step(&mut self, bytes: &[u8]) -> io::Result<Step> {
        self.as_mut().write_step(bytes)
    }
}

impl<T: Io> Io for Buffered<T> {
    fn socket(&self) -> &TcpStream {
        self.stream().socket()
    }
    fn read_step(&mut self, bytes: &mut [u8]) -> io::Result<Step> {
        if self.has_pending() {
            return self.read(bytes).map(Step::Bytes);
        }
        self.stream_mut().read_step(bytes)
    }
    fn write_step(&mut self, bytes: &[u8]) -> io::Result<Step> {
        self.stream_mut().write_step(bytes)
    }
}

struct Direction {
    buffer: [u8; 16 * 1024],
    start: usize,
    end: usize,
    closed: bool,
    moved: u64,
}

impl Direction {
    fn new() -> Self {
        Self {
            buffer: [0; 16 * 1024],
            start: 0,
            end: 0,
            closed: false,
            moved: 0,
        }
    }

    fn step(&mut self, source: &mut impl Io, target: &mut impl Io) -> io::Result<(bool, i16, i16)> {
        if self.closed {
            return Ok((false, 0, 0));
        }
        if self.start == self.end {
            self.start = 0;
            self.end = 0;
            match source.read_step(&mut self.buffer)? {
                Step::Bytes(0) => self.closed = true,
                Step::Bytes(size) => self.end = size,
                Step::Wait(event) => return Ok((false, event, 0)),
            }
            return Ok((true, 0, 0));
        }
        match target.write_step(&self.buffer[self.start..self.end])? {
            Step::Bytes(0) => Err(io::ErrorKind::WriteZero.into()),
            Step::Bytes(size) => {
                self.start += size;
                self.moved += size as u64;
                Ok((true, 0, 0))
            }
            Step::Wait(event) => Ok((false, 0, event)),
        }
    }
}

pub(crate) fn websocket(
    client: &mut impl Io,
    upstream: &mut impl Io,
    idle: Duration,
) -> io::Result<()> {
    splice(client, upstream, idle).map(|_| ())
}

/// Relay both ways until both ends are done or `idle` passes without a byte; answers the
/// bytes sent (client to upstream) and received.
pub(crate) fn splice(
    client: &mut impl Io,
    upstream: &mut impl Io,
    idle: Duration,
) -> io::Result<(u64, u64)> {
    client.socket().set_nonblocking(true)?;
    upstream.socket().set_nonblocking(true)?;
    let mut left = Direction::new();
    let mut right = Direction::new();
    let mut last = Instant::now();
    loop {
        let (send, read_client, write_upstream) = left.step(client, upstream)?;
        let (receive, read_upstream, write_client) = right.step(upstream, client)?;
        if (left.closed || right.closed) && left.start == left.end && right.start == right.end {
            return Ok((left.moved, right.moved));
        }
        if send || receive {
            last = Instant::now();
            continue;
        }
        let mut fds = [
            libc::pollfd {
                fd: client.socket().as_raw_fd(),
                events: read_client | write_client,
                revents: 0,
            },
            libc::pollfd {
                fd: upstream.socket().as_raw_fd(),
                events: read_upstream | write_upstream,
                revents: 0,
            },
        ];
        let remaining = idle.saturating_sub(last.elapsed());
        let milliseconds = remaining.as_millis().min(i32::MAX as u128) as i32;
        // Both descriptors belong to the streams above and stay open during poll.
        match unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, milliseconds) } {
            0 => return Err(io::ErrorKind::TimedOut.into()),
            -1 => {
                let err = io::Error::last_os_error();
                if err.kind() != io::ErrorKind::Interrupted {
                    return Err(err);
                }
            }
            _ => (),
        }
    }
}
