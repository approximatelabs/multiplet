//! The local dashboard (US-21): `/dashboard/`, three small pages of its own (`viewer/static/dashboard/`)
//! that call the public API with the admin token the tab keeps, and the run viewer
//! (`viewer/static`, the pages `multiplet view` serves) for each run of a
//! fleet at `/dashboard/fleets/{id}/{source}/`. The viewer's data API there is the node's run
//! view; it reads with the session cookie the sign-in sets (the viewer sends no bearer).
use super::{error, internal, not_found, Answer, Ctx, Reply};
use nodecore::api::PublicReply;
use std::path::PathBuf;

const INDEX: &str = include_str!("../../../../viewer/static/dashboard/index.html");
const SCRIPT: &str = include_str!("../../../../viewer/static/dashboard/dashboard.js");
const STYLE: &str = include_str!("../../../../viewer/static/dashboard/dashboard.css");
const COOKIE: &str = "multiplet-view";
const DASHBOARD_CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; connect-src 'self'; frame-ancestors 'none'; base-uri 'self'";

fn page(content_type: &str, body: &str) -> Answer {
    let mut r = PublicReply::bytes(200, content_type, body.as_bytes().to_vec());
    if content_type.starts_with("text/html") {
        r.headers.push(("Content-Security-Policy".into(), DASHBOARD_CSP.into()));
    }
    Ok(Reply::Raw(r))
}
fn redirect(to: &str) -> Answer {
    let mut r = PublicReply::bytes(302, "text/plain", vec![]);
    r.headers.push(("Location".into(), to.into()));
    Ok(Reply::Raw(r))
}

fn valid_segment(s: &str) -> bool {
    !s.is_empty() && s != "." && s != ".." && !s.contains('/') && !s.contains('\\') && !s.contains('\0')
}

/// The run viewer's pages: beside `bin/` in a release, else in the source tree.
fn viewer_assets() -> Option<PathBuf> {
    let installed = std::env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.parent()?.join("viewer/static")));
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../viewer/static");
    installed.into_iter().chain([source]).find(|p| p.join("index.html").is_file())
}

fn signed_in(c: &Ctx) -> bool {
    let prefix = format!("{COOKIE}=");
    let value = c.request.header("Cookie").and_then(|h| h.split(';').map(str::trim).find_map(|p| p.strip_prefix(prefix.as_str())));
    let (expires, key) = value.and_then(|v| v.split_once('.')).unzip();
    super::verify(c.root, "/dashboard", expires, key)
}

pub fn route(c: &Ctx, path: &[&str]) -> Answer {
    match (c.method, path) {
        ("GET", []) => redirect("/dashboard/"),
        ("GET", ["dashboard"]) if !c.request.target.ends_with('/') => redirect("/dashboard/"),
        ("GET", ["dashboard"]) => page("text/html; charset=utf-8", INDEX),
        ("GET", ["dashboard", "dashboard.js"]) => page("text/javascript; charset=utf-8", SCRIPT),
        ("GET", ["dashboard", "dashboard.css"]) => page("text/css; charset=utf-8", STYLE),
        ("POST", ["dashboard", "session"]) => {
            let token = c.json()?.get("token").and_then(|t| t.as_str()).unwrap_or_default().to_string();
            if !nodecore::api::bearer_matches(&format!("Bearer {token}"), &read_token(c)) {
                return Err(error(401, "unauthorized", "that is not this node's admin token"));
            }
            let session_s = multiplet_config::get().api.dashboard_session_s;
            let expires = super::store::now() as u64 + session_s;
            let key = super::sign(c.root, "/dashboard", expires).ok_or_else(|| internal("the node's capability key cannot be read"))?;
            let mut r = PublicReply::bytes(204, "text/plain", vec![]);
            r.headers.push((
                "Set-Cookie".into(),
                format!("{COOKIE}={expires}.{key}; Path=/dashboard; Max-Age={session_s}; HttpOnly; SameSite=Strict"),
            ));
            Ok(Reply::Raw(r))
        }
        ("POST", ["dashboard", "logout"]) => {
            let mut r = PublicReply::bytes(204, "text/plain", vec![]);
            r.headers.push((
                "Set-Cookie".into(),
                format!("{COOKIE}=; Path=/dashboard; Max-Age=0; HttpOnly; SameSite=Strict"),
            ));
            Ok(Reply::Raw(r))
        }
        ("GET", ["dashboard", "fleets", id, source, "api", name @ ..]) if !name.is_empty() => {
            if !signed_in(c) {
                return Err(error(401, "unauthorized", "sign in to the dashboard first"));
            }
            if !valid_segment(id) || !valid_segment(source) {
                return Err(super::bad("invalid fleet or run source"));
            }
            super::fleets::known(c, id)?;
            let path = format!("/fleets/{id}/view/{source}/api/{}", name.join("/"));
            Ok(c.node().call("GET", &path, c.raw_query, b"")?.reply())
        }
        ("GET", ["dashboard", "fleets", id, source])
            if !c.request.target.split('?').next().unwrap_or_default().ends_with('/') =>
        {
            if !valid_segment(id) || !valid_segment(source) {
                return Err(super::bad("invalid fleet or run source"));
            }
            let raw_path = c.request.target.split('?').next().unwrap_or_default();
            let trimmed = raw_path.trim_start_matches('/');
            redirect(&format!("/{trimmed}/"))
        }
        ("GET", ["dashboard", "fleets", id, source, asset @ ..]) => {
            if !valid_segment(id) || !valid_segment(source) {
                return Err(super::bad("invalid fleet or run source"));
            }
            let dir = viewer_assets().ok_or_else(|| internal("the run viewer's pages are missing from this release"))?;
            let rel = if asset.is_empty() { "index.html".to_string() } else { asset.join("/") };
            if rel.split('/').any(|p| p == ".." || p.is_empty()) {
                return Err(not_found("no such page"));
            }
            let file = dir.join(&rel);
            let data = std::fs::read(&file).map_err(|_| not_found("no such page"))?;
            let kind = match file.extension().and_then(|e| e.to_str()) {
                Some("html") => "text/html; charset=utf-8",
                Some("js") => "text/javascript; charset=utf-8",
                Some("css") => "text/css; charset=utf-8",
                Some("woff2") => "font/woff2",
                Some("svg") => "image/svg+xml",
                Some("png") => "image/png",
                _ => "application/octet-stream",
            };
            let mut r = PublicReply::bytes(200, kind, data);
            if kind.starts_with("text/html") {
                r.headers.push(("Content-Security-Policy".into(), DASHBOARD_CSP.into()));
            }
            Ok(Reply::Raw(r))
        }
        _ => Err(not_found("unknown page")),
    }
}

/// The admin token; an unreadable file is no token (bearer_matches refuses one under its
/// minimum length), so a sign-in fails closed.
fn read_token(c: &Ctx) -> String {
    std::fs::read_to_string(c.root.join("admin.token")).map(|t| t.trim().to_string()).unwrap_or_default()
}
