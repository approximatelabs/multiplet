//! HTTP/1.1 serving for blocking handlers, on hyper: every listener in the product
//! (the node's API and dashboard, `multiplet view`) is one `serve` call.
//!
//! hyper owns the wire (request heads, bodies, chunking, `Date`, HEAD); this module adds
//! the limits a small local server needs (a deadline for each request head, a cap on
//! open connections, idle limits on request bodies and on responses nobody takes) and runs
//! each handler on a blocking thread, so handlers are plain functions from `Request` to
//! `Response`.

use std::convert::Infallible;
use std::future::Future;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

/// The longest any one request body may take to arrive (96 MiB at ~200 KiB/s).
const BODY_DEADLINE: Duration = Duration::from_secs(600);

use bytes::Bytes;
use http_body_util::{combinators::UnsyncBoxBody, BodyExt, Full};
use hyper::body::{Body, Frame, Incoming, SizeHint};
use hyper::header::{HeaderName, HeaderValue, CONTENT_LENGTH, TRANSFER_ENCODING};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::runtime::{Builder, Handle, Runtime};
use tokio::sync::Semaphore;
use tokio::task::{spawn_blocking, JoinHandle};

/// The size of one read of a streamed response body.
const CHUNK: usize = 1 << 20;
/// Smaller chunk size for live chunked / SSE streams so each event flushes promptly.
const CHUNK_LIVE: usize = 16 << 10;

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// How long a connection may take to send a whole request head.
    pub head: Duration,
    /// How long a peer may leave a response untaken before its connection is dropped.
    pub stall: Duration,
    /// Connections open at once; one more is closed as soon as it is accepted.
    pub connections: usize,
}

/// A request whose head has arrived. The body stays on the wire until `body` asks for
/// it, so a handler can refuse a caller without reading what it sent.
pub struct Request {
    pub method: String,
    /// Path and query, as sent.
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub peer: SocketAddr,
    body: Incoming,
    runtime: Handle,
    upgrade: Option<hyper::upgrade::OnUpgrade>,
    slot: Slot,
}

/// A connection's place among `Limits::connections`, given back when the connection ends
/// or when a protocol that took the connection over says it no longer counts.
type Slot = Arc<std::sync::Mutex<Option<tokio::sync::OwnedSemaphorePermit>>>;

/// The body of a request as it arrives (`Request::reader`).
pub struct BodyReader<'a> {
    body: &'a mut Incoming,
    runtime: &'a Handle,
    idle: Duration,
    pending: Bytes,
    ended: bool,
}

impl Read for BodyReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.pending.is_empty() && !self.ended {
            let (body, idle) = (&mut *self.body, self.idle);
            match self.runtime.block_on(async { tokio::time::timeout(idle, body.frame()).await }) {
                Err(_) => return Err(io::Error::new(io::ErrorKind::TimedOut, "the request body stalled")),
                Ok(None) => self.ended = true,
                Ok(Some(Ok(frame))) => self.pending = frame.into_data().unwrap_or_default(),
                Ok(Some(Err(e))) => return Err(io::Error::other(e)),
            }
        }
        let n = buf.len().min(self.pending.len());
        buf[..n].copy_from_slice(&self.pending[..n]);
        bytes::Buf::advance(&mut self.pending, n);
        Ok(n)
    }
}

/// The connection of a request that asked to switch protocols (`Request::upgrade`), for
/// the answer that switches (`Response::switching`).
pub struct Upgrade {
    on: hyper::upgrade::OnUpgrade,
    slot: Slot,
}

/// A connection that has left HTTP: the bytes in both directions belong to whoever serves
/// it now.
pub struct Upgraded {
    io: TokioIo<hyper::upgrade::Upgraded>,
    slot: Slot,
}

impl Upgraded {
    /// The connection no longer counts among `Limits::connections` (a peer that has
    /// proved who it is and stays connected for hours is not one of the open requests).
    pub fn uncounted(&self) {
        *self.slot.lock().unwrap() = None;
    }
    /// The connection's place among `Limits::connections`, to give back later (once the
    /// connection itself has been handed to whoever serves it).
    pub fn counted(&self) -> Counted {
        Counted(self.slot.clone())
    }
    /// Pipe this upgraded connection bidirectionally to a blocking reader and writer
    /// (for example a multiplexed TCP tunnel to a guest VM), returning when both sides end.
    pub fn bridge<R, W>(self, mut reader: R, mut writer: W)
    where
        R: Read + Send + 'static,
        W: Write + Send + 'static,
    {
        let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
            return;
        };
        let (mut client_r, mut client_w) = tokio::io::split(self);
        let (tx_to_client, mut rx_to_client) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
        let (tx_to_peer, rx_to_peer) = std::sync::mpsc::sync_channel::<Vec<u8>>(64);

        let peer_r = std::thread::Builder::new()
            .name("http-bridge-r".into())
            .spawn(move || {
                let mut buf = vec![0u8; 16 * 1024];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if tx_to_client.blocking_send(buf[..n].to_vec()).is_err() {
                                break;
                            }
                        }
                    }
                }
            })
            .ok();

        let peer_w = std::thread::Builder::new()
            .name("http-bridge-w".into())
            .spawn(move || {
                while let Ok(chunk) = rx_to_peer.recv() {
                    if writer.write_all(&chunk).is_err() {
                        break;
                    }
                }
            })
            .ok();

        rt.block_on(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let c2p = async {
                let mut buf = vec![0u8; 16 * 1024];
                loop {
                    match client_r.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if tx_to_peer.send(buf[..n].to_vec()).is_err() {
                                break;
                            }
                        }
                    }
                }
                drop(tx_to_peer);
            };
            let p2c = async move {
                while let Some(chunk) = rx_to_client.recv().await {
                    if client_w.write_all(&chunk).await.is_err() {
                        break;
                    }
                    let _ = client_w.flush().await;
                }
                let _ = client_w.shutdown().await;
            };
            let p2c_task = tokio::spawn(p2c);
            c2p.await;
            let _ = p2c_task.await;
        });

        if let Some(h) = peer_r {
            let _ = h.join();
        }
        if let Some(h) = peer_w {
            let _ = h.join();
        }
    }
}

/// A switched connection's place among `Limits::connections` (`Upgraded::counted`).
pub struct Counted(Slot);

impl Counted {
    /// The connection no longer counts.
    pub fn uncounted(&self) {
        *self.0.lock().unwrap() = None;
    }
}

impl tokio::io::AsyncRead for Upgraded {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut tokio::io::ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for Upgraded {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, data: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().io).poll_write(cx, data)
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_flush(cx)
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_shutdown(cx)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum BodyError {
    /// The body is, or grew, larger than the handler allows.
    TooLarge,
    /// The connection ended or stalled before the whole body arrived.
    Incomplete,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
    pub fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or_default()
    }
    pub fn query(&self) -> &str {
        self.target.split_once('?').map_or("", |(_, query)| query)
    }
    /// The body as it arrives, for a handler that stores it as it comes and never holds it
    /// whole (an upload): a pause longer than `idle` is an error, and its end reads as 0.
    pub fn reader(&mut self, idle: Duration) -> BodyReader<'_> {
        BodyReader { body: &mut self.body, runtime: &self.runtime, idle, pending: Bytes::new(), ended: false }
    }
    /// The connection itself, for a request that asks to switch protocols (once: a second
    /// call has none). It is handed over after the `Response::switching` that takes it.
    pub fn upgrade(&mut self) -> Option<Upgrade> {
        Some(Upgrade { on: self.upgrade.take()?, slot: self.slot.clone() })
    }
    /// The whole body: at most `max` bytes, with no pause longer than `idle`, and all of it
    /// within `BODY_DEADLINE` (a body trickled a byte per pause cannot hold a slot forever).
    pub fn body(&mut self, max: usize, idle: Duration) -> Result<Vec<u8>, BodyError> {
        let until = tokio::time::Instant::now() + BODY_DEADLINE;
        if self.body.size_hint().lower() > max as u64 {
            return Err(BodyError::TooLarge);
        }
        let body = &mut self.body;
        self.runtime.block_on(async {
            let mut data = Vec::with_capacity((body.size_hint().lower() as usize).min(max).min(64 << 10));
            loop {
                let left = until.saturating_duration_since(tokio::time::Instant::now());
                match tokio::time::timeout(idle.min(left), body.frame()).await {
                    Ok(None) => return Ok(data),
                    Ok(Some(Ok(frame))) => {
                        let chunk = frame.into_data().unwrap_or_default();
                        if data.len() + chunk.len() > max {
                            return Err(BodyError::TooLarge);
                        }
                        data.extend_from_slice(&chunk);
                    }
                    _ => return Err(BodyError::Incomplete),
                }
            }
        })
    }
}

pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    content: Content,
}

enum Content {
    Bytes(Vec<u8>),
    Stream(Box<dyn Read + Send>, u64),
    Chunked(Box<dyn Read + Send>),
    /// No body: the connection changes protocol, and this serves it from then on.
    Switch(Upgrade, Box<dyn FnOnce(Upgraded) + Send>),
}

impl Response {
    pub fn bytes(status: u16, content_type: &str, body: Vec<u8>) -> Self {
        Response { status, headers: vec![("Content-Type".into(), content_type.into())], content: Content::Bytes(body) }
    }
    /// `101 Switching Protocols` with `headers`: once it has been sent, `serve` runs with
    /// the connection, on a thread of its own, for as long as it likes.
    pub fn switching(headers: Vec<(String, String)>, upgrade: Upgrade, serve: impl FnOnce(Upgraded) + Send + 'static) -> Self {
        Response { status: 101, headers, content: Content::Switch(upgrade, Box::new(serve)) }
    }
    /// `{"error": message}` and the like: any serde value as a JSON body.
    pub fn json(status: u16, value: &impl serde::Serialize) -> Self {
        Self::bytes(status, "application/json", serde_json::to_vec(value).unwrap_or_default())
    }
    /// `length` bytes read from `body` as the connection takes them (a body of one chunk
    /// is read here, on the handler's thread). `headers` apply only if the body succeeds;
    /// a short or failing read falls back to a 500 JSON error with `application/json`.
    pub fn stream(status: u16, headers: Vec<(String, String)>, mut body: Box<dyn Read + Send>, length: u64) -> Self {
        if length <= CHUNK as u64 {
            let mut bytes = Vec::with_capacity(length as usize);
            if body.by_ref().take(length).read_to_end(&mut bytes).is_ok_and(|n| n as u64 == length) {
                return Response { status, headers, content: Content::Bytes(bytes) };
            }
            return Self::json(500, &serde_json::json!({"error": "the response body could not be read"}));
        }
        Response { status, headers, content: Content::Stream(Box::new(body.take(length)), length) }
    }
    /// Stream an unknown-length body (e.g. SSE or HTTP proxy) with chunked transfer encoding.
    pub fn chunked(status: u16, headers: Vec<(String, String)>, body: Box<dyn Read + Send>) -> Self {
        Response { status, headers, content: Content::Chunked(body) }
    }
    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }
    /// Add `name: value` only if no header with `name` (case-insensitively) is already set.
    pub fn default_header(mut self, name: &str, value: &str) -> Self {
        if !self.headers.iter().any(|(k, _)| k.eq_ignore_ascii_case(name)) {
            self.headers.push((name.into(), value.into()));
        }
        self
    }
}

/// A connection's stream with its slot of `Limits::connections`. The slot is given back
/// before the connection is shut down or closed (`slot` is dropped before `stream`): a
/// client that sees its connection close and connects again finds the slot free.
struct Slotted<S> {
    slot: Slot,
    stream: std::pin::Pin<Box<S>>,
}

impl<S> Drop for Slotted<S> {
    fn drop(&mut self) {
        *self.slot.lock().unwrap() = None;
    }
}

impl<S: tokio::io::AsyncRead> tokio::io::AsyncRead for Slotted<S> {
    fn poll_read(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>, buf: &mut tokio::io::ReadBuf<'_>) -> std::task::Poll<io::Result<()>> {
        self.get_mut().stream.as_mut().poll_read(cx, buf)
    }
}

impl<S: tokio::io::AsyncWrite> tokio::io::AsyncWrite for Slotted<S> {
    fn poll_write(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>, data: &[u8]) -> std::task::Poll<io::Result<usize>> {
        self.get_mut().stream.as_mut().poll_write(cx, data)
    }
    fn poll_flush(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<io::Result<()>> {
        self.get_mut().stream.as_mut().poll_flush(cx)
    }
    fn poll_shutdown(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<io::Result<()>> {
        let this = self.get_mut();
        *this.slot.lock().unwrap() = None;
        this.stream.as_mut().poll_shutdown(cx)
    }
}

/// A running server; dropping it closes the listener and its connections.
pub struct Server {
    pub address: SocketAddr,
    runtime: Option<Runtime>,
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

/// Serve `handler` on `listener` from now on, on threads of its own.
pub fn serve(listener: TcpListener, limits: Limits, handler: impl Fn(Request) -> Response + Send + Sync + 'static) -> io::Result<Server> {
    let address = listener.local_addr()?;
    listener.set_nonblocking(true)?;
    let runtime = Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(limits.connections.max(1))
        .thread_name("http")
        .enable_all()
        .build()?;
    let (handle, handler, slots) = (runtime.handle().clone(), Arc::new(handler), Arc::new(Semaphore::new(limits.connections)));
    let listener = {
        let _in_runtime = runtime.enter();
        tokio::net::TcpListener::from_std(listener)?
    };
    runtime.spawn(async move {
        loop {
            let Ok((stream, peer)) = listener.accept().await else {
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            };
            let Ok(slot) = slots.clone().try_acquire_owned() else { continue };
            let _ = stream.set_nodelay(true);
            let mut stream = tokio_io_timeout::TimeoutWriter::new(stream);
            stream.set_timeout(Some(limits.stall));
            let (handle, handler) = (handle.clone(), handler.clone());
            tokio::spawn(async move {
                let slot: Slot = Arc::new(std::sync::Mutex::new(Some(slot)));
                let counted = slot.clone();
                let service = hyper::service::service_fn(move |request| answer(handle.clone(), handler.clone(), counted.clone(), peer, request));
                let stream = Slotted { slot, stream: Box::pin(stream) };
                let _ = hyper::server::conn::http1::Builder::new()
                    .timer(TokioTimer::new())
                    .header_read_timeout(limits.head)
                    // One request to a connection: `answer` says `Connection: close` on every
                    // answer but the one that switches protocols (hyper, told to keep no
                    // connection alive, would say it on that one too).
                    .keep_alive(true)
                    .title_case_headers(true)
                    .max_buf_size(CHUNK)
                    .serve_connection(TokioIo::new(stream), service)
                    .with_upgrades()
                    .await;
            });
        }
    });
    Ok(Server { address, runtime: Some(runtime) })
}

type Wire = hyper::Response<UnsyncBoxBody<Bytes, io::Error>>;

async fn answer<H: Fn(Request) -> Response + Send + Sync + 'static>(runtime: Handle, handler: Arc<H>, slot: Slot, peer: SocketAddr, mut request: hyper::Request<Incoming>) -> Result<Wire, Infallible> {
    let upgrade = request.headers().contains_key(hyper::header::UPGRADE).then(|| hyper::upgrade::on(&mut request));
    let (head, body) = request.into_parts();
    let request = Request {
        method: head.method.as_str().to_owned(),
        target: head.uri.path_and_query().map_or_else(|| head.uri.to_string(), |target| target.as_str().to_owned()),
        headers: head.headers.iter().map(|(k, v)| (k.as_str().to_owned(), String::from_utf8_lossy(v.as_bytes()).into_owned())).collect(),
        peer,
        body,
        runtime,
        upgrade,
        slot,
    };
    // A handler that panicked answers 500; the server keeps serving.
    let response = spawn_blocking(move || handler(request))
        .await
        .unwrap_or_else(|_| Response::json(500, &serde_json::json!({"error": "internal error"})));
    let (length, body) = match response.content {
        Content::Bytes(bytes) => (Some(bytes.len() as u64), Full::new(Bytes::from(bytes)).map_err(|never| match never {}).boxed_unsync()),
        Content::Stream(reader, length) => (Some(length), Stream { length: Some(length), chunk_size: CHUNK, state: Some(State::Idle(reader)) }.boxed_unsync()),
        Content::Chunked(reader) => (None, Stream { length: None, chunk_size: CHUNK_LIVE, state: Some(State::Idle(reader)) }.boxed_unsync()),
        Content::Switch(upgrade, serve) => {
            // The connection is handed over once hyper has sent this answer.
            tokio::spawn(async move {
                if let Ok(upgraded) = upgrade.on.await {
                    let io = Upgraded { io: TokioIo::new(upgraded), slot: upgrade.slot };
                    // A thread of its own: the connection may live for hours, and the
                    // handlers' threads are as many as the connections that may be open.
                    let _ = std::thread::Builder::new().name("http-switched".into()).spawn(move || serve(io));
                }
            });
            (Some(0), Full::new(Bytes::new()).map_err(|never| match never {}).boxed_unsync())
        }
    };
    let mut wire = hyper::Response::new(body);
    *wire.status_mut() = hyper::StatusCode::from_u16(response.status).unwrap_or(hyper::StatusCode::INTERNAL_SERVER_ERROR);
    // An answer that switches protocols has no body to measure, and keeps its connection.
    if response.status != 101 {
        if let Some(length) = length {
            wire.headers_mut().insert(CONTENT_LENGTH, length.into());
        }
        wire.headers_mut().insert(hyper::header::CONNECTION, HeaderValue::from_static("close"));
    }
    for (name, value) in &response.headers {
        // A name or value that is not a legal header (a line break, say) is left out;
        // framing headers belong to hyper and the exact length above.
        if let (Ok(name), Ok(value)) = (HeaderName::from_bytes(name.as_bytes()), HeaderValue::from_str(value)) {
            if name != CONTENT_LENGTH && name != TRANSFER_ENCODING {
                wire.headers_mut().append(name, value);
            }
        }
    }
    Ok(wire)
}

/// A blocking reader as a response body: each chunk is read on a blocking thread when
/// the connection is ready for it.
struct Stream {
    length: Option<u64>,
    chunk_size: usize,
    state: Option<State>,
}

enum State {
    Idle(Box<dyn Read + Send>),
    Reading(JoinHandle<(Box<dyn Read + Send>, io::Result<Vec<u8>>)>),
}

impl Body for Stream {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
        loop {
            match self.state.take() {
                None => return Poll::Ready(None),
                Some(State::Idle(mut reader)) => {
                    let size = self.chunk_size;
                    self.state = Some(State::Reading(spawn_blocking(move || {
                        let mut chunk = vec![0; size];
                        let read = reader.read(&mut chunk).map(|n| {
                            chunk.truncate(n);
                            chunk
                        });
                        (reader, read)
                    })));
                }
                Some(State::Reading(mut reading)) => match Pin::new(&mut reading).poll(cx) {
                    Poll::Pending => {
                        self.state = Some(State::Reading(reading));
                        return Poll::Pending;
                    }
                    Poll::Ready(Ok((reader, Ok(chunk)))) if !chunk.is_empty() => {
                        self.state = Some(State::Idle(reader));
                        return Poll::Ready(Some(Ok(Frame::data(chunk.into()))));
                    }
                    Poll::Ready(Ok((_, Ok(_)))) => return Poll::Ready(None),
                    Poll::Ready(Ok((_, Err(error)))) => return Poll::Ready(Some(Err(error))),
                    Poll::Ready(Err(error)) => return Poll::Ready(Some(Err(io::Error::other(error)))),
                },
            }
        }
    }

    fn size_hint(&self) -> SizeHint {
        match self.length {
            Some(length) => SizeHint::with_exact(length),
            None => SizeHint::default(),
        }
    }
}
