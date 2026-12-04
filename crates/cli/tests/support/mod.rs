//! The real `multiplet` binary run as a subprocess against a stub HTTP server, with a
//! temporary home directory and a made-up token.
#![allow(dead_code)]
use serde_json::Value;
use std::{
    collections::VecDeque,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
};

pub const ID: &str = "01900000-0000-7000-8000-000000000001";
/// A made-up hosted API key: the stub is on loopback, where plain http is allowed.
pub const TOKEN: &str = "mpt_aaaaaaaaaaaaaaaaaaaaaaaaaa";
/// A made-up control-plane admin token.
pub const ADMIN: &str = "admin-token-for-tests";

/// What the stub answers to one request.
pub struct Answer {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

pub fn ok(v: Value) -> Answer {
    status(200, v)
}

pub fn status(status: u16, v: Value) -> Answer {
    Answer { status, headers: vec![], body: serde_json::to_vec(&v).unwrap() }
}

pub fn bytes(status: u16, body: &[u8]) -> Answer {
    Answer { status, headers: vec![], body: body.to_vec() }
}

/// One request the stub received.
#[derive(Clone, Debug)]
pub struct Seen {
    pub method: String,
    /// The path and query.
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// The stub's own URL, for answers that point back at it.
    pub base: String,
}

impl Seen {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }
    /// The target without its query.
    pub fn path(&self) -> &str {
        self.target.split('?').next().unwrap()
    }
}

/// A loopback HTTP server. Each connection carries one request; with no answer the
/// connection is closed without a reply.
pub struct Stub {
    pub url: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Stub {
    /// Answers in order, one per request.
    pub fn new(answers: Vec<Answer>) -> Self {
        let answers = Mutex::new(VecDeque::from(answers));
        Self::serve(move |_| answers.lock().unwrap().pop_front())
    }

    pub fn serve(answer: impl Fn(&Seen) -> Option<Answer> + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(vec![]));
        let answer = Arc::new(answer);
        let (log, base) = (seen.clone(), url.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let (log, base, answer) = (log.clone(), base.clone(), answer.clone());
                std::thread::spawn(move || {
                    let _ = handle(stream?, &log, base, &*answer);
                    std::io::Result::Ok(())
                });
            }
        });
        Self { url, seen }
    }

    pub fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

fn handle(
    mut stream: TcpStream,
    log: &Mutex<Vec<Seen>>,
    base: String,
    answer: &(dyn Fn(&Seen) -> Option<Answer> + Send + Sync),
) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let mut words = line.split_whitespace();
    let (method, target) = (words.next().unwrap_or("").to_owned(), words.next().unwrap_or("").to_owned());
    let mut headers = vec![];
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header)? == 0 || header == "\r\n" {
            break;
        }
        if let Some((k, v)) = header.split_once(':') {
            headers.push((k.to_owned(), v.trim().to_owned()));
        }
    }
    let length = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .map_or(0, |(_, v)| v.parse().unwrap());
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    let seen = Seen { method, target, headers, body, base };
    log.lock().unwrap().push(seen.clone());
    if let Some(a) = answer(&seen) {
        write!(stream, "HTTP/1.0 {} Stub\r\nContent-Length: {}\r\n", a.status, a.body.len())?;
        for (k, v) in &a.headers {
            write!(stream, "{k}: {v}\r\n")?;
        }
        stream.write_all(b"\r\n")?;
        stream.write_all(&a.body)?;
    }
    Ok(())
}

/// An endpoint where nothing listens.
pub fn unreachable() -> String {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    format!("http://{}", listener.local_addr().unwrap())
}

/// What a run of the binary produced.
#[derive(Debug)]
pub struct Run {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Run {
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.stdout).unwrap_or_else(|e| panic!("{e}: {self:?}"))
    }
}

/// A temporary home directory (also the working directory) holding a token file. The
/// environment is cleared, so nothing from the real home or configuration is read.
pub struct Home {
    pub dir: tempfile::TempDir,
}

impl Home {
    pub fn new() -> Self {
        let home = Self { dir: tempfile::tempdir().unwrap() };
        home.write("token", format!("{TOKEN}\n"));
        home.write("admin.token", format!("{ADMIN}\n"));
        home
    }

    pub fn path(&self, name: impl AsRef<Path>) -> PathBuf {
        self.dir.path().join(name)
    }

    pub fn write(&self, name: impl AsRef<Path>, data: impl AsRef<[u8]>) {
        let path = self.path(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, data).unwrap();
    }

    /// The binary with an empty environment but for HOME, PATH and `no_proxy`.
    pub fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_multiplet"));
        command
            .env_clear()
            .env("HOME", self.dir.path())
            .env("PATH", "/usr/bin:/bin")
            .env("no_proxy", "*")
            .current_dir(self.dir.path());
        command
    }

    /// `multiplet ARGS` against `endpoint` with the hosted test key.
    pub fn run(&self, endpoint: &str, args: &[&str]) -> Run {
        self.run_as("token", endpoint, args, b"")
    }

    /// `multiplet ARGS` against `endpoint` with the token file `token` and standard input `stdin`.
    pub fn run_as(&self, token: &str, endpoint: &str, args: &[&str], stdin: &[u8]) -> Run {
        let mut command = self.command();
        command.env("MULTIPLET_ENDPOINT", endpoint).env("MULTIPLET_TOKEN_FILE", self.path(token)).args(args);
        output(&mut command, stdin)
    }
}

pub fn output(command: &mut Command, stdin: &[u8]) -> Run {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _ = child.stdin.take().unwrap().write_all(stdin);
    let done = child.wait_with_output().unwrap();
    use std::os::unix::process::ExitStatusExt;
    Run {
        code: done.status.code().unwrap_or_else(|| 128 + done.status.signal().unwrap()),
        stdout: String::from_utf8_lossy(&done.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&done.stderr).into_owned(),
    }
}
