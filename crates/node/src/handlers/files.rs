use super::*;

// One directory of a writable volume (``volume``, default the fleet's first), in
// name order, a page at a time.
//
// ``limit`` (1..MAX_DIR_ENTRIES, default MAX_DIR_ENTRIES) entries after ``cursor``
// (the last name of the previous page, exclusive); ``next_cursor`` is null on the
// last page and ``truncated`` says whether more remain. Without a cursor this is
// the first MAX_DIR_ENTRIES names. A name cursor stays valid while the directory
// changes: entries added or removed before it are skipped, not repeated.
pub fn h_files(c: &Node, p: &Params, id: &str, steps: &mut StepTimer) -> JsonReply {
    params(p, &["volume", "path", "cursor", "limit"])?;
    let f = resolve(c, id)?;
    steps.mark("fleet");
    let (files, mut base, missing, _reading) = volume(c, &f, p.get("volume").map(String::as_str), steps)?;
    let parts = components(Some(p.get("path").map_or("", String::as_str)))?;
    let limit = int_param(p, "limit", MAX_DIR_ENTRIES, 1, MAX_DIR_ENTRIES)?;
    let cursor = p
        .get("cursor")
        .map(String::as_str)
        .filter(|s| !s.is_empty());
    base.extend_from_slice(&parts);
    let listed = files
        .listing(&base, cursor, limit)?
        .map_err(|e| unreachable_path(e, &parts, &missing))?;
    steps.mark("listing");
    let mut entries = Vec::new();
    for entry in listed.entries {
        let t = file_kind(entry.mode);
        let mtime = iso(entry.mode.and(entry.mtime_ns).map(|ns| ns as f64 / 1e9))?;
        entries.push(json!({"name":entry.name,"type":t,"size":if t=="file"{entry.size}else{None},"mtime":mtime}));
    }
    let next = entries
        .last()
        .filter(|_| listed.more)
        .map(|v| v["name"].clone());
    Ok((
        200,
        json!({"path":parts.join("/"),"items":entries,"truncated":listed.more,"next_cursor":next}),
    ))
}
pub fn h_file_content(c: &Node, p: &Params, id: &str, steps: &mut StepTimer) -> Result<Answer> {
    use std::os::unix::fs::FileExt;
    params(p, &["volume", "path", "offset", "length"])?;
    let f = resolve(c, id)?;
    steps.mark("fleet");
    let (files, mut base, _, _reading) = volume(c, &f, p.get("volume").map(String::as_str), steps)?;
    let parts = components(Some(p.get("path").map_or("", String::as_str)))?;
    if parts.is_empty() {
        return Err(bad("path must name a file"));
    }
    let offset = int_param(p, "offset", 0, 0, 1 << 62)?;
    let length = int_param(p, "length", MAX_CONTENT, 0, MAX_CONTENT)?;
    base.extend_from_slice(&parts);
    let file = files.open_file(&base).map_err(|e| match e {
        crate::api::FileOpen::NotRegular(kind) => bad(format!("path is a {kind}, not a regular file")),
        crate::api::FileOpen::Failed(e, strerror) => match &e {
            Error::Dependency(p) if p.kind == Kind::Denied => bad("file cannot be opened: permission denied"),
            Error::Dependency(p)
                if p.is(Kind::Unavailable)
                    || p.kind == Kind::NotFound
                    || matches!(p.errno, Some(libc::ELOOP | libc::ENOTDIR)) =>
            {
                unreachable_path(e, &parts, "path does not exist")
            }
            Error::Dependency(p) if p.is(Kind::Io) => {
                bad(format!("file cannot be opened: {}", strerror.as_deref().unwrap_or("None")))
            }
            _ => e,
        },
    })?;
    steps.mark("open");
    let failed = |e: std::io::Error| Error::from(resources::Error::from(e));
    let size = file.metadata().map_err(failed)?.len();
    let mut data = vec![0; length as usize];
    let n = if length == 0 { 0 } else { file.read_at(&mut data, offset as u64).map_err(failed)? };
    data.truncate(n);
    steps.mark("read");
    Ok((
        200,
        Payload::Raw(Raw {
            data,
            headers: indexmap::IndexMap::from([
                ("Content-Type".into(), "application/octet-stream".into()),
                ("Content-Disposition".into(), "attachment".into()),
                ("X-Multiplet-File-Size".into(), size.to_string()),
                ("X-Multiplet-Offset".into(), offset.to_string()),
            ]),
        }),
    ))
}
pub fn phase(c: &Node, fleet: &FleetView) -> Result<String> {
    Ok(c.c.lifecycle(fleet, None).map_err(|e| crate::api::from_controller(e.into()))?.phase.into())
}

// A fleet released to object storage has no run here to show: 404, so the control
// plane serves the run from its stored archive copy.
pub fn not_released(work: &Path) -> Result<()> {
    let current = nodecore::run_storage::read(work).map_err(crate::api::typed_api_error)?;
    if nodecore::run_storage::tier(&current) != "hot" {
        return Err(not_found(format!(
            "the run is archived in object storage (archive {})",
            current.saved.map_or_else(|| "null".to_owned(), |s| s.archive.to_string())
        )));
    }
    Ok(())
}
pub(super) fn update_dict(v: &mut Value, other: Value) -> Result<()> {
    let Value::Object(d) = other else {
        return Err(resources::Error::invalid("expected a JSON object").into());
    };
    v.as_object_mut().unwrap().extend(d);
    Ok(())
}
pub fn h_view(c: &Node, p: &Params, id: &str) -> JsonReply {
    params(p, &[])?;
    let fleet = resolve(c, id)?;
    not_released(&c.c.workspace(&fleet.workspace))?;
    let mut v = json!({"fleet_id":fleet_id(&fleet.name, Some(&fleet.uid))?});
    update_dict(&mut v, serde_json::to_value(c.view_sources(&fleet, phase(c, &fleet)? == "stopped")?).map_err(json_error)?)?;
    Ok((200, v))
}
pub fn h_view_api(
    c: &Node,
    p: &Params,
    b: &Value,
    id: &str,
    source: &str,
    name: &str,
) -> Result<Answer> {
    use std::io::Write;
    params(
        p,
        &[
            "since", "wait", "level", "a0", "a1", "b0", "b1", "metric", "limit", "blocks", "c0",
            "c1", "labels", "t0", "t1", "id", "offset", "scope", "from", "to", "q", "agent",
            "seq0", "seq1", "brief", "path", "full", "after", "kind", "reply_to",
        ],
    )?;
    let fleet = fleet_location(c, id)?;
    let work = located_workspace(c, &fleet)?;
    not_released(&work)?;
    let mut stopped = fleet.phase.as_deref().and_then(Phase::parse) == Some(Phase::Stopped);
    if source == "default" && stopped {
        stopped = phase(c, &c.get(&fleet.name)?)? == "stopped";
    }
    let run = crate::viewing::ViewFleet { root: c.root().to_owned(), name: fleet.name, work };
    let v = c.viewer(run, stopped, source)
        .map_err(|e| match e {
            Error::External("NoSource", msg) => not_found(msg),
            other => other,
        })?;
    let gzip = (item(b, "gzip")?).as_bool() == Some(true);
    let mut r = crate::viewer::respond(&v, name, p, gzip).map_err(|e| crate::api::api_error(e.into()))?;
    if !r.compressed && gzip && r.body.len() > 1024 {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(5));
        encoder
            .write_all(&r.body)
            .map_err(|e| resources::Error::io(e.to_string()))?;
        r.body = encoder
            .finish()
            .map_err(|e| resources::Error::io(e.to_string()))?;
        r.compressed = true;
    }
    let mut headers = indexmap::IndexMap::from_iter([("Content-Type".into(), r.content_type)]);
    headers.extend(r.headers);
    if r.compressed {
        headers.insert("Content-Encoding".into(), "gzip".into());
    }
    Ok((
        r.status,
        Payload::Raw(Raw {
            data: r.body,
            headers,
        }),
    ))
}
pub fn h_transcript(c: &Node, p: &Params, id: &str, agent: &str) -> JsonReply {
    params(p, &["tail_bytes"])?;
    let tail = int_param(p, "tail_bytes", 32768, 1024, 65536)?;
    let f = resolve(c, id)?;
    if !c.has_agent(&f.name, agent)? {
        return Err(not_found("unknown agent"));
    }
    let transcript = nodecore::inspection::transcript(&c.c.workspace(&f.workspace), agent, tail).map_err(crate::api::typed_api_error)?;
    Ok((200, serde_json::to_value(transcript).map_err(json_error)?))
}
pub fn h_agent_media(c: &Node, p: &Params, id: &str, agent: &str, task: &str) -> JsonReply {
    params(p, &[])?;
    let f = resolve(c, id)?;
    if !c.has_agent(&f.name, agent)? {
        return Err(not_found("unknown agent"));
    }
    let image = nodecore::transcript_media::load(&c.c.workspace(&f.workspace), agent, task)
        .map_err(crate::api::typed_api_error)
        .map_err(|e| match &e {
            Error::Dependency(p) if p.is(Kind::Io) => {
                not_found("stored image result is unavailable")
            }
            Error::Dependency(p) if p.kind == Kind::Invalid => {
                api_error(Code::InvalidMedia, &p.message, ErrorDetails::Empty {})
            }
            _ => e,
        })?;
    Ok((200, serde_json::to_value(image).map_err(json_error)?))
}
/// An event body as the tenant sees it: its free text as readable reasons that say nothing
/// of the node (the event log keeps the text as recorded). A stored provider refusal is
/// worded by who owns the model binding; an
/// older agent-loss event's ``detail`` repeated the response body, so it follows.
pub(super) fn public_body(v: &Value, spec: Option<&Value>) -> Value {
    let mut view = nodecore::failures::FAILURES.public(v);
    let Some(spec) = spec.filter(|s| nonempty_object(s)) else { return view };
    let Value::Object(body) = v else { return view };
    let reason = body.get("reason").unwrap_or(&Value::Null);
    let refusal = matches!(reason, Value::Null) || reason == "loop_error" || reason == "model_provider";
    let error = body.get("error").unwrap_or(&Value::Null);
    if let Some(text) = error.as_str().filter(|s| refusal && driver::refusals::stored_fact(s).is_some()) {
        view["error"] = nodecore::failures::FAILURES.reason_for(text, Some(spec), body.get("agent").and_then(Value::as_str)).into();
        if view.get("detail").is_some() {
            view["detail"] = view["error"].clone();
        }
    }
    view
}
#[derive(Serialize)]
pub(super) struct Event {
    pub(super) seq: i64,
    pub(super) kind: String,
    pub(super) at: Option<String>,
    pub(super) body: Value,
}

pub fn h_events(c: &Node, p: &Params, id: &str) -> JsonReply {
    params(p, &["after", "limit"])?;
    let f = resolve(c, id)?;
    let after = int_param(p, "after", 0, 0, 1 << 62)?;
    let limit = int_param(p, "limit", DEFAULT_EVENTS, 1, MAX_EVENTS)?;
    let rows = c.events_after(&f.name, after, limit)?;
    let mut next_after = after;
    let mut items = Vec::with_capacity(rows.len());
    for event in rows {
        let spec = item(&f.spec, "spec")?;
        let body = serde_json::from_str(&event.body).map_err(json_error)?;
        next_after = event.seq;
        items.push(Event {
            seq: event.seq,
            kind: event.kind,
            at: iso(Some(event.at))?,
            body: public_body(&body, Some(spec)),
        });
    }
    Ok((200, json!({"items": items, "next_after": next_after})))
}

pub(super) fn available(budget: &controller::admission::CapacityStatus, dimension: fn(controller::orchestration::reservations::Resources) -> f64) -> Num {
    let amount = |r| {
        let n = dimension(r);
        if n.fract() == 0.0 && n.abs() < 9.0e15 { Num::I(n as i64) } else { Num::F(n) }
    };
    let nodes = budget.headroom.iter().flat_map(|nodes| nodes.values()).fold(Num::I(0), |sum, r| sum.add(amount(*r)));
    let free = amount(budget.capacity.totals()).sub(amount(budget.committed));
    let low = if free < nodes { free } else { nodes };
    if low > Num::I(0) { low } else { Num::F(0.0) }
}
