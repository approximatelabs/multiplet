//! A WebSocket connection for blocking threads, on `tokio-tungstenite`: the node link's two
//! ends (the node dials, `connect`; the control plane answers an upgrade, `accept`).
//!
//! The crate owns the wire: the handshake, TLS, frames, masking, ping and pong, and the
//! size limits. This module runs one connection on a small runtime of its own and gives
//! the link's blocking threads what they use: any thread sends, one receives with a
//! timeout, and either end closes.
//!
//! A connection is two tasks. One writes what the threads queue, each write under a
//! deadline (a peer that takes nothing is gone). The other reads and hands complete
//! messages over. `close` ends both, and with them the socket.
//!
//! A peer is alive while anything arrives from it: its answer to a ping counts, so a
//! link with nothing to say for hours stays up as long as its pings are answered.
/// The extra headers of an upgrade request, in order.
pub type Headers = Vec<(String, String)>;
use futures_util::{future, SinkExt, StreamExt};
use kernel::{Error, Kind, Result};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, OnceLock,
};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::{
    self,
    client::IntoClientRequest,
    http::{HeaderName, HeaderValue},
    protocol::WebSocketConfig,
};

const CLOSED: &str = "closed";
/// How many messages may wait in either direction before the faster side waits.
const QUEUED: usize = 256;
/// How long one write may take: a peer that takes nothing for this long is gone.
const WRITE_LIMIT: Duration = Duration::from_secs(75);
/// How long the closing frame may take to leave.
const CLOSE_LIMIT: Duration = Duration::from_secs(2);

/// The connection is closed (by either side, or broken).
fn closed(why: impl Into<String>) -> Error {
    Error::unavailable(why).with_cause(CLOSED)
}

pub fn is_closed(error: &Error) -> bool {
    error.cause.as_deref() == Some(CLOSED)
}

#[derive(Debug, Clone, PartialEq)]
pub enum Message {
    Text(String),
    Binary(Vec<u8>),
}
impl Message {
    pub fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Text(text) => text.as_bytes(),
            Self::Binary(data) => data,
        }
    }
}

/// The runtime the link's connections run on: one worker, for the life of the process.
fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread().worker_threads(1).thread_name("node-link-io").enable_all().build().expect("the node link's runtime starts")
    })
}

/// One open connection.
pub struct WebSocket {
    outgoing: mpsc::Sender<tungstenite::Message>,
    incoming: Mutex<mpsc::Receiver<Result<Message>>>,
    /// How long `receive` lets the peer stay silent (none: as long as it takes).
    timeout: Mutex<Option<Duration>>,
    /// When the peer was last heard from: any frame, a pong included.
    heard: Arc<Mutex<Instant>>,
    /// A time by which `receive` must have its message whatever the peer sends meanwhile.
    deadline: Mutex<Option<Instant>>,
    /// How many more bytes an accepted connection may deliver (negative: as many as come).
    allowance: Arc<std::sync::atomic::AtomicI64>,
    closed: Arc<AtomicBool>,
    hang_up: watch::Sender<bool>,
}

impl WebSocket {
    /// Run an open connection: its two tasks start on the link's runtime.
    fn over<S>(stream: tokio_tungstenite::WebSocketStream<S>, allowance: Arc<std::sync::atomic::AtomicI64>) -> Self
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        let (mut sink, mut source) = stream.split();
        let (outgoing, mut queued) = mpsc::channel::<tungstenite::Message>(QUEUED);
        let (arrived, incoming) = mpsc::channel::<Result<Message>>(QUEUED);
        let (hang_up, hung_up) = watch::channel(false);
        let over = Arc::new(AtomicBool::new(false));
        let heard = Arc::new(Mutex::new(Instant::now()));

        let (ended, mut stop) = (over.clone(), hung_up.clone());
        runtime().spawn(async move {
            let mut broken = false;
            loop {
                let message = match future::select(Box::pin(queued.recv()), Box::pin(stop.changed())).await {
                    future::Either::Left((Some(message), _)) => message,
                    _ => break,
                };
                if !matches!(tokio::time::timeout(WRITE_LIMIT, sink.send(message)).await, Ok(Ok(()))) {
                    broken = true;
                    break;
                }
            }
            ended.store(true, Ordering::Release);
            // What was queued before the close still goes (a last answer, then goodbye).
            queued.close();
            while let (false, Ok(message)) = (broken, queued.try_recv()) {
                broken = !matches!(tokio::time::timeout(CLOSE_LIMIT, sink.send(message)).await, Ok(Ok(())));
            }
            // The closing frame, if the peer still takes it.
            let _ = tokio::time::timeout(CLOSE_LIMIT, sink.close()).await;
        });

        let (ended, mut stop, last, greeting) = (over.clone(), hung_up, heard.clone(), allowance.clone());
        runtime().spawn(async move {
            loop {
                let item = match future::select(source.next(), Box::pin(stop.changed())).await {
                    future::Either::Left((item, _)) => item,
                    future::Either::Right(_) => break,
                };
                if matches!(item, Some(Ok(_))) {
                    *last.lock().unwrap() = Instant::now();
                }
                let message = match item {
                    Some(Ok(tungstenite::Message::Text(text))) => Ok(Message::Text(text.as_str().to_owned())),
                    Some(Ok(tungstenite::Message::Binary(data))) => Ok(Message::Binary(data.to_vec())),
                    // The crate answers a ping itself; neither is a message of the link's.
                    Some(Ok(tungstenite::Message::Ping(_) | tungstenite::Message::Pong(_) | tungstenite::Message::Frame(_))) => continue,
                    Some(Ok(tungstenite::Message::Close(_))) | None => Err(closed("closed by peer")),
                    Some(Err(e)) => Err(closed(e.to_string())),
                };
                // A message is whole: the allowance was for it (the peer's greeting), and
                // what the peer sends next is not held against it.
                if message.is_ok() {
                    greeting.store(-1, Ordering::Release);
                }
                let last = message.is_err();
                let handed = match future::select(Box::pin(arrived.send(message)), Box::pin(stop.changed())).await {
                    future::Either::Left((handed, _)) => handed.is_ok(),
                    future::Either::Right(_) => false,
                };
                if !handed || last {
                    break;
                }
            }
            ended.store(true, Ordering::Release);
        });

        Self { outgoing, incoming: Mutex::new(incoming), timeout: Mutex::new(None), heard, deadline: Mutex::new(None), allowance, closed: over, hang_up }
    }

    fn queue(&self, message: tungstenite::Message) -> Result<()> {
        if self.closed() {
            return Err(closed("connection closed"));
        }
        if tokio::runtime::Handle::try_current().is_ok() {
            let mut msg = message;
            loop {
                match self.outgoing.try_send(msg) {
                    Ok(()) => return Ok(()),
                    Err(mpsc::error::TrySendError::Closed(_)) => return Err(closed("connection closed")),
                    Err(mpsc::error::TrySendError::Full(m)) => {
                        if self.closed() {
                            return Err(closed("connection closed"));
                        }
                        msg = m;
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
            }
        }
        self.outgoing.blocking_send(message).map_err(|_| closed("connection closed"))
    }

    /// Queue a message to be written. A queue that is full makes the sender wait; a
    /// connection that is closed refuses.
    pub fn send(&self, message: &Message) -> Result<()> {
        self.queue(match message {
            Message::Text(text) => tungstenite::Message::text(text.as_str()),
            Message::Binary(data) => tungstenite::Message::binary(data.clone()),
        })
    }

    pub fn ping(&self) -> Result<()> {
        self.queue(tungstenite::Message::Ping(Default::default()))
    }

    /// The next message. A peer silent for the whole timeout (no message and no frame of
    /// any kind since this call began) is taken for dead and the connection closed; so is
    /// a connection that ended or broke.
    pub fn receive(&self) -> Result<Message> {
        let mut incoming = self.incoming.lock().unwrap();
        let limit = *self.timeout.lock().unwrap();
        let deadline = *self.deadline.lock().unwrap();
        let began = Instant::now();
        // The earlier of: the peer silent for the whole timeout, and the deadline.
        let wait_until = || {
            let silent = limit.map(|limit| (*self.heard.lock().unwrap()).max(began) + limit);
            match (silent, deadline) {
                (Some(silent), Some(deadline)) => Some(silent.min(deadline)),
                (silent, deadline) => silent.or(deadline),
            }
        };
        loop {
            let next = runtime().block_on(async {
                match wait_until() {
                    Some(until) => tokio::time::timeout_at(until.into(), incoming.recv()).await.map_err(drop),
                    None => Ok(incoming.recv().await),
                }
            });
            return match next {
                Ok(Some(Ok(message))) => Ok(message),
                Ok(Some(Err(e))) => {
                    self.close();
                    Err(e)
                }
                Ok(None) => {
                    self.close();
                    Err(closed("connection closed"))
                }
                // Heard from while waiting (a pong): the silence starts again from there.
                Err(()) if wait_until().is_some_and(|until| until > Instant::now()) => continue,
                Err(()) => {
                    self.close();
                    Err(closed("timed out"))
                }
            };
        }
    }

    /// End the connection: nothing more is sent or read, and the socket closes.
    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
        let _ = self.hang_up.send(true);
    }

    pub fn closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// A time by which `receive` must have its message, whatever else the peer sends
    /// meanwhile (none: no such time). For a peer that has yet to prove itself: its pings
    /// do not buy it more time.
    pub fn set_deadline(&self, at: Option<Instant>) {
        *self.deadline.lock().unwrap() = at;
    }

    /// How many bytes an accepted connection may deliver up to and including its next
    /// message (none: as many as come). For a peer that has yet to prove itself: its
    /// greeting must fit, so it cannot make this end hold more than that. The allowance
    /// ends when that message is handed over: what the peer sends once it is answered is
    /// not counted, whenever this end gets round to lifting the limit. A connection this
    /// end dialed is not limited.
    pub fn limit_input(&self, bytes: Option<usize>) {
        self.allowance.store(bytes.map_or(-1, |bytes| bytes as i64), Ordering::Release);
    }

    /// How long `receive` waits for a message, in seconds (none: as long as it takes).
    pub fn settimeout(&self, seconds: Option<f64>) -> Result<()> {
        let limit = seconds.map(|s| Duration::try_from_secs_f64(s).map_err(|e| Error::invalid(format!("timeout {s}: {e}")))).transpose()?;
        *self.timeout.lock().unwrap() = limit;
        Ok(())
    }
}

impl Drop for WebSocket {
    fn drop(&mut self) {
        self.close()
    }
}

/// Open the link: `url` is `ws://` or `wss://`, `headers` go with the upgrade request,
/// and no message may be larger than `max_message` bytes. The whole handshake has
/// `timeout` seconds.
pub fn connect(url: &str, max_message: usize, timeout: f64, headers: &Headers) -> Result<WebSocket> {
    let mut request = url.into_client_request().map_err(|e| Error::invalid(format!("the node link URL {url}: {e}")))?;
    if !matches!(request.uri().scheme_str(), Some("ws" | "wss")) {
        return Err(Error::invalid("a node link URL is ws:// or wss://"));
    }
    for (name, value) in headers {
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|e| Error::invalid(format!("link header {name}: {e}")))?;
        let value = HeaderValue::from_str(value).map_err(|e| Error::invalid(format!("link header {name}: {e}")))?;
        request.headers_mut().append(name, value);
    }
    let limit = Duration::try_from_secs_f64(timeout).map_err(|e| Error::invalid(format!("timeout {timeout}: {e}")))?;
    let config = WebSocketConfig::default().max_message_size(Some(max_message)).max_frame_size(Some(max_message));
    let opened = runtime().block_on(async { tokio::time::timeout(limit, tokio_tungstenite::connect_async_with_config(request, Some(config), true)).await });
    match opened {
        Err(_) => Err(Error::new(Kind::Timeout, "timed out")),
        Ok(Err(tungstenite::Error::Http(response))) => Err(Error::unavailable(format!("the control plane refused the node link: HTTP {}", response.status()))),
        Ok(Err(e)) => Err(Error::unavailable(format!("{url}: {e}"))),
        Ok(Ok((stream, _))) => Ok(WebSocket::over(stream, Arc::new(std::sync::atomic::AtomicI64::new(-1)))),
    }
}

/// The server's end of a connection whose upgrade request has been answered (`101`): `io` is
/// the connection itself, and no message may be larger than `max_message` bytes.
pub fn accept<S>(io: S, max_message: usize) -> WebSocket
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let config = WebSocketConfig::default().max_message_size(Some(max_message)).max_frame_size(Some(max_message));
    let allowance = Arc::new(std::sync::atomic::AtomicI64::new(-1));
    let io = Limited { io, allowance: allowance.clone() };
    let stream = runtime().block_on(tokio_tungstenite::WebSocketStream::from_raw_socket(io, tungstenite::protocol::Role::Server, Some(config)));
    WebSocket::over(stream, allowance)
}

/// The two ends of one connection joined in memory, with no listener and no handshake: the
/// client's, then the server's. For tests of what speaks over a connection.
pub fn pair(max_message: usize) -> (WebSocket, WebSocket) {
    let config = WebSocketConfig::default().max_message_size(Some(max_message)).max_frame_size(Some(max_message));
    let end = |io: tokio::io::DuplexStream, role| {
        let allowance = Arc::new(std::sync::atomic::AtomicI64::new(-1));
        let io = Limited { io, allowance: allowance.clone() };
        WebSocket::over(runtime().block_on(tokio_tungstenite::WebSocketStream::from_raw_socket(io, role, Some(config))), allowance)
    };
    let (client, server) = tokio::io::duplex(64 * 1024);
    (end(client, tungstenite::protocol::Role::Client), end(server, tungstenite::protocol::Role::Server))
}

/// A connection that delivers no more bytes than its allowance (`WebSocket::limit_input`).
struct Limited<S> {
    io: S,
    allowance: Arc<std::sync::atomic::AtomicI64>,
}

impl<S: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for Limited<S> {
    fn poll_read(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>, buf: &mut tokio::io::ReadBuf<'_>) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        let polled = std::pin::Pin::new(&mut this.io).poll_read(cx, buf);
        if let std::task::Poll::Ready(Ok(())) = &polled {
            let read = (buf.filled().len() - before) as i64;
            let left = this.allowance.load(Ordering::Acquire);
            if left >= 0 {
                if read > left {
                    return std::task::Poll::Ready(Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "more arrived than this peer may send before it has proved itself")));
                }
                this.allowance.store(left - read, Ordering::Release);
            }
        }
        polled
    }
}

impl<S: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for Limited<S> {
    fn poll_write(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>, data: &[u8]) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.get_mut().io).poll_write(cx, data)
    }
    fn poll_flush(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().io).poll_flush(cx)
    }
    fn poll_shutdown(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().io).poll_shutdown(cx)
    }
}

/// What a server answers an upgrade request's key with (`Sec-WebSocket-Accept`).
pub fn accept_key(key: &str) -> String {
    tungstenite::handshake::derive_accept_key(key.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    /// A peer on a loopback socket: the standard crate's server side, in a thread.
    fn peer<T: Send + 'static>(serve: impl FnOnce(tungstenite::WebSocket<std::net::TcpStream>) -> T + Send + 'static) -> (String, std::thread::JoinHandle<T>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ws://127.0.0.1:{}/link", listener.local_addr().unwrap().port());
        (url, std::thread::spawn(move || serve(tungstenite::accept(listener.accept().unwrap().0).unwrap())))
    }

    #[test]
    fn a_pair_joined_in_memory_carries_messages_and_a_close_both_ways() {
        let (client, server) = pair(1 << 16);
        client.send(&Message::Text("hello".into())).unwrap();
        assert_eq!(server.receive().unwrap(), Message::Text("hello".into()));
        server.send(&Message::Binary(vec![1, 2, 3])).unwrap();
        assert_eq!(client.receive().unwrap(), Message::Binary(vec![1, 2, 3]));
        // The server's end can hold an unproved peer to an allowance, as an accepted one can.
        server.limit_input(Some(8));
        client.send(&Message::Text("x".repeat(64))).unwrap();
        assert!(is_closed(&server.receive().unwrap_err()));
        assert!(is_closed(&client.receive().unwrap_err()), "the client was not told the connection ended");
    }

    #[test]
    fn messages_cross_in_both_directions_and_a_ping_is_answered() {
        let (url, peer) = peer(|mut ws| {
            ws.send(tungstenite::Message::Ping(Default::default())).unwrap();
            ws.send(tungstenite::Message::text("hello")).unwrap();
            let mut got = vec![];
            while got.len() < 2 {
                match ws.read().unwrap() {
                    tungstenite::Message::Text(text) => got.push(text.as_str().to_owned()),
                    tungstenite::Message::Binary(data) => got.push(format!("{} bytes", data.len())),
                    _ => {}
                }
            }
            got
        });
        let ws = connect(&url, 1 << 20, 5.0, &vec![]).unwrap();
        ws.settimeout(Some(5.0)).unwrap();
        assert_eq!(ws.receive().unwrap(), Message::Text("hello".into()));
        ws.send(&Message::Text("from the node".into())).unwrap();
        ws.send(&Message::Binary(vec![0; 70_000])).unwrap();
        assert_eq!(peer.join().unwrap(), ["from the node", "70000 bytes"]);
    }

    #[test]
    fn what_was_sent_before_a_close_still_arrives() {
        for _ in 0..20 {
            let (url, peer) = peer(|mut ws| {
                let mut got = vec![];
                while let Ok(message) = ws.read() {
                    if let tungstenite::Message::Text(text) = message {
                        got.push(text.as_str().to_owned());
                    }
                }
                got
            });
            let ws = connect(&url, 1 << 20, 5.0, &vec![]).unwrap();
            ws.send(&Message::Text("refused: the reason".into())).unwrap();
            ws.close();
            assert_eq!(peer.join().unwrap(), ["refused: the reason"], "the last message was lost to the close");
        }
    }

    #[test]
    fn a_silent_peer_is_taken_for_dead_and_the_connection_closed() {
        let (url, peer) = peer(|mut ws| while ws.read().is_ok() {});
        let ws = connect(&url, 1 << 20, 5.0, &vec![]).unwrap();
        ws.settimeout(Some(0.2)).unwrap();
        let ended = ws.receive().unwrap_err();
        assert!(is_closed(&ended) && ws.closed(), "{ended}");
        assert!(is_closed(&ws.send(&Message::Text("late".into())).unwrap_err()));
        peer.join().unwrap();
    }

    #[test]
    fn a_peer_that_only_answers_pings_is_alive() {
        let (url, peer) = peer(|mut ws| {
            // Reads (which answer the node's pings) for longer than the node's timeout, then speaks.
            ws.get_ref().set_read_timeout(Some(Duration::from_millis(20))).unwrap();
            let until = Instant::now() + Duration::from_millis(900);
            while Instant::now() < until {
                let _ = ws.read();
                let _ = ws.flush();
            }
            ws.send(tungstenite::Message::text("still here")).unwrap();
            ws.get_ref().set_read_timeout(None).unwrap();
            while ws.read().is_ok() {}
        });
        let ws = Arc::new(connect(&url, 1 << 20, 5.0, &vec![]).unwrap());
        ws.settimeout(Some(0.3)).unwrap();
        let pinging = std::thread::spawn({
            let ws = ws.clone();
            move || {
                while ws.ping().is_ok() {
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        });
        assert_eq!(ws.receive().unwrap(), Message::Text("still here".into()), "three timeouts passed with only pongs arriving");
        ws.close();
        pinging.join().unwrap();
        peer.join().unwrap();
    }

    #[test]
    fn a_message_over_the_cap_ends_the_connection() {
        let (url, peer) = peer(|mut ws| {
            ws.send(tungstenite::Message::binary(vec![0u8; 4096])).unwrap();
            while ws.read().is_ok() {}
        });
        let ws = connect(&url, 1024, 5.0, &vec![]).unwrap();
        ws.settimeout(Some(5.0)).unwrap();
        assert!(is_closed(&ws.receive().unwrap_err()));
        peer.join().unwrap();
    }

    #[test]
    fn a_refusal_and_a_url_that_is_no_link_are_told_apart() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ws://127.0.0.1:{}/link", listener.local_addr().unwrap().port());
        let refusing = std::thread::spawn(move || {
            use std::io::{Read, Write};
            let (mut stream, _) = listener.accept().unwrap();
            let mut head = [0u8; 2048];
            let _ = stream.read(&mut head).unwrap();
            stream.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
        });
        let refused = connect(&url, 1024, 5.0, &vec![]).err().unwrap();
        refusing.join().unwrap();
        assert_eq!((refused.kind, refused.to_string()), (Kind::Unavailable, "the control plane refused the node link: HTTP 403 Forbidden".to_owned()));
        assert_eq!(connect("http://127.0.0.1:1/", 1024, 5.0, &vec![]).err().unwrap().kind, Kind::Invalid);
    }

    #[test]
    fn send_from_within_tokio_runtime_does_not_panic() {
        let (url, peer) = peer(|mut ws| {
            if let Ok(tungstenite::Message::Text(text)) = ws.read() {
                ws.send(tungstenite::Message::text(format!("echo:{text}"))).unwrap();
            }
        });
        let ws = connect(&url, 1024, 5.0, &vec![]).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            ws.send(&Message::Text("from-tokio".into())).unwrap();
        });
        assert_eq!(ws.receive().unwrap(), Message::Text("echo:from-tokio".into()));
        ws.close();
        peer.join().unwrap();
    }
}
