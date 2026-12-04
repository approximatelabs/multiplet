//! A read-only browser view of a local run or archive.

use crate::{Error, Result};
use clap::Parser;
use multiplet_archive::reader::Archive;
use multiplet_viewer::viewer::{self, metrics, Reply, Viewer};
use std::collections::BTreeSet;
use multiplet_kernel::http::{self, Request, Response};
use std::io::{self, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// A request head has 30 s to arrive and a response 30 s to be taken; past 64 open
/// connections a new one is closed.
const LIMITS: http::Limits = http::Limits { head: Duration::from_secs(30), stall: Duration::from_secs(30), connections: 64 };

#[derive(Parser)]
#[command(name = "multiplet view")]
struct Arguments {
    #[arg(value_name = "RUN")]
    path: PathBuf,
    #[arg(long)]
    live: bool,
    #[arg(long)]
    compare: Vec<PathBuf>,
    #[arg(long)]
    tokenizers: Vec<PathBuf>,
    #[arg(long, default_value = "127.0.0.1")]
    host: String,
    #[arg(long, default_value_t = 8300)]
    port: u16,
    #[arg(long)]
    allow_host: Vec<String>,
}

fn view_error(error: multiplet_kernel::Error) -> Error {
    Error::new(error.class(), error.to_string())
}

fn comparison(path: &Path) -> Result<metrics::Comparison> {
    let folder = path.file_name().unwrap_or_default().to_string_lossy();
    if path.join("manifest.json").is_file() {
        let archive = Archive::open_local(path)?;
        let manifest = archive.manifest()?;
        let run = manifest.get("run").map(|run| run.as_object().ok_or_else(|| Error::new("MissingAttribute", "expected an object"))).transpose()?;
        let name = run.and_then(|r| r.get("name")).map(multiplet_spec::json::display).unwrap_or_else(|| folder.into_owned());
        let start = run.and_then(|r| r.get("first_call")).and_then(serde_json::Value::as_f64).unwrap_or_default();
        let store = metrics::MetricStore::from_archive(&archive).map_err(view_error)?;
        return Ok(metrics::Comparison { name, start, store });
    }
    #[derive(serde::Deserialize)]
    struct Current { name: String }
    let name = std::fs::read(path.join("current.json"))
        .ok()
        .filter(|bytes| bytes.trim_ascii_start().starts_with(b"{"))
        .and_then(|bytes| serde_json::from_slice::<Current>(&bytes).ok())
        .map(|record| record.name)
        .unwrap_or_else(|| folder.into_owned());
    let store = metrics::MetricStore::from_run(path).map_err(view_error)?;
    let start = store.first_time().unwrap_or_default();
    Ok(metrics::Comparison { name, start, store })
}

struct LocalView {
    viewer: Viewer,
    assets: PathBuf,
    hosts: BTreeSet<String>,
}

fn error(status: u16, message: &str) -> Reply {
    Reply {
        status,
        body: serde_json::json!({ "error": message })
            .to_string()
            .into_bytes(),
        content_type: "application/json".into(),
        headers: Vec::new(),
        compressed: false,
    }
}

fn mime(path: &Path) -> &str {
    match path.extension().and_then(|name| name.to_str()) {
        Some("html") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("woff2") => "font/woff2",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

impl LocalView {
    fn host_allowed(&self, value: &str) -> bool {
        let Ok(url) = url::Url::parse(&format!("http://{value}")) else {
            return false;
        };
        if url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return false;
        }
        match url.host() {
            Some(url::Host::Domain(name)) => self.hosts.contains(&name.to_ascii_lowercase()),
            Some(url::Host::Ipv4(_) | url::Host::Ipv6(_)) => true,
            None => false,
        }
    }

    fn static_page(&self, path: &str) -> io::Result<Reply> {
        let path = self
            .assets
            .join(path.trim_start_matches('/'))
            .canonicalize()
            .ok()
            .filter(|file| file.starts_with(&self.assets) && file.is_file())
            .unwrap_or_else(|| self.assets.join("index.html"));
        Ok(Reply {
            status: 200,
            body: std::fs::read(&path)?,
            content_type: mime(&path).into(),
            headers: Vec::new(),
            compressed: false,
        })
    }

    fn api(&self, name: &str, query: &str, gzip: bool) -> Result<Reply> {
        let params = url::form_urlencoded::parse(query.as_bytes())
            .into_owned()
            .filter(|(_, value)| !value.is_empty())
            .collect::<viewer::Query>();
        viewer::respond(&self.viewer, name, &params, gzip).map_err(view_error)
    }

    fn answer(&self, request: &Request) -> Response {
        let values = |name: &'static str| request.headers.iter().filter(move |(header, _)| header.eq_ignore_ascii_case(name)).map(|(_, value)| value.as_str());
        let mut hosts = values("host");
        let host = hosts.next();
        let gzip = values("accept-encoding").any(|value| value.contains("gzip"));
        let (target, query) = (request.path(), request.query());
        let response = if hosts.next().is_some() || !host.is_some_and(|host| self.host_allowed(host)) {
            error(403, "this viewer answers requests addressed to it")
        } else if !matches!(request.method.as_str(), "GET" | "HEAD") {
            error(405, "use GET or HEAD")
        } else if !target.starts_with('/') || target.starts_with("//") {
            error(400, "invalid request target")
        } else if let Some(name) = target.strip_prefix("/api/") {
            self.api(name, query, gzip).unwrap_or_else(|err| error(404, &err.message))
        } else {
            self.static_page(target).unwrap_or_else(|_| error(503, "the viewer's pages cannot be read"))
        };
        send(response, gzip)
    }
}

fn send(mut response: Reply, gzip: bool) -> Response {
    let has = |response: &Reply, name: &str| response.headers.iter().any(|(header, _)| header.eq_ignore_ascii_case(name));
    if gzip && !response.compressed && response.body.len() > 1024 && !has(&response, "Content-Disposition") {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(5));
        if let Ok(body) = encoder.write_all(&response.body).and_then(|()| encoder.finish()) {
            response.body = body;
            response.compressed = true;
        }
    }
    let mut headers = vec![("Cache-Control", "no-cache")];
    if response.compressed {
        headers.push(("Content-Encoding", "gzip"));
    }
    for (name, value) in [("Content-Security-Policy", "default-src 'self'"), ("X-Content-Type-Options", "nosniff"), ("X-Frame-Options", "DENY")] {
        if !has(&response, name) {
            headers.push((name, value));
        }
    }
    let mut reply = Response::bytes(response.status, &response.content_type, response.body);
    reply.headers.extend(headers.into_iter().map(|(name, value)| (name.to_owned(), value.to_owned())));
    reply.headers.extend(response.headers);
    reply
}

pub fn run(argv: &[String]) -> Result<i32> {
    let args = match Arguments::try_parse_from(
        std::iter::once("multiplet view").chain(argv.iter().map(String::as_str)),
    ) {
        Ok(args) => args,
        Err(error) => {
            let code = error.exit_code();
            error.print()?;
            return Ok(code);
        }
    };
    // The release puts the viewer's assets beside bin/; a source build reads them in the tree.
    let installed = std::env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.parent()?.join("viewer/static")));
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../viewer/static");
    let assets = installed
        .into_iter()
        .chain([source])
        .find(|path| path.join("index.html").is_file())
        .ok_or_else(|| {
            Error::new(
                "NotFound",
                "the installed viewer assets are missing",
            )
        })?
        .canonicalize()?;
    let live = args.live
        || (!args.path.join("manifest.json").exists()
            && ["agents", "requests"]
                .iter()
                .any(|name| args.path.join(name).is_dir()));
    let mut viewer = if live {
        Viewer::open_live(&args.path, args.tokenizers, None)
    } else {
        Viewer::open(&args.path)
    }
    .map_err(view_error)?;
    viewer.comparisons = args
        .compare
        .iter()
        .map(|path| comparison(path))
        .collect::<Result<_>>()?;
    let hosts = args
        .allow_host
        .into_iter()
        .chain(["localhost".into(), args.host.clone()])
        .map(|name| name.to_ascii_lowercase())
        .collect();
    let server = Arc::new(LocalView {
        viewer,
        assets,
        hosts,
    });
    let listener = TcpListener::bind((args.host.as_str(), args.port))?;
    eprintln!(
        "{} {} at http://{}/",
        if live { "following" } else { "viewing" },
        args.path.display(),
        listener.local_addr()?
    );
    let _serving = http::serve(listener, LIMITS, move |request| server.answer(&request))?;
    loop {
        std::thread::park();
    }
}
