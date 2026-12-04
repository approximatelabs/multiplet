use super::*;

pub(super) fn build_payload(body: &Value) -> Result<controller::effects::BuildRequest<'_>> {
    use controller::effects::BuildRequest;
    let setup = body.get("setup_sha256").filter(|v| !v.is_null()).map(|v|
        v.as_str().filter(|sha| digest_ok(sha)).ok_or_else(|| bad("setup_sha256 must be a sha256 hex digest"))).transpose()?;
    let seeds = BuildRequest::seeds(body.get("seeds").filter(|v| !v.is_null())).map_err(|e| bad(e.text))?;
    let size_mib = body.get("size_mib").filter(|v| !v.is_null()).map(|v|
        v.as_i64().ok_or_else(|| bad("size_mib must be an integer"))).transpose()?;
    let base = item(body, "base")?.as_str().ok_or_else(|| bad("base must be text"))?;
    Ok(BuildRequest { base, setup, size_mib, seeds })
}
pub fn h_post_build(c: &Node, p: &Params, b: &Value) -> JsonReply {
    params(p, &[])?;
    fields(
        b,
        &[
            "request_id",
            "base",
            "setup_sha256",
            "seeds",
            "size_mib",
            "sizing",
            "funded_seconds",
        ],
        &["request_id", "base", "setup_sha256"],
        "body",
    )?;
    let id = uuid_field(b["request_id"].as_str(), "request_id")?;
    if !b["sizing"].is_null() {
        return Err(api_error(Code::Unsupported,
            "custom build sizing is not supported in v1",
            ErrorDetails::Empty {},
        ));
    }
    let request = build_payload(b)?;
    let (v, _) = idempotent(c, &id, None, "build", b, || {
        let funding = b.get("funded_seconds").map(controller::request::<u64>).transpose().map_err(crate::api::from_controller)?;
        let s = c.c.submit_build(&request, Default::default(), funding).map_err(crate::api::from_controller)?;
        Ok((
            build_view(&s)?,
            json!({"tag":s.tag}),
            RequestStatus::Done,
        ))
    })?;
    Ok((202, v))
}
pub fn h_post_build_resolve(c: &Node, p: &Params, b: &Value) -> JsonReply {
    params(p, &[])?;
    fields(
        b,
        &["base", "setup_sha256", "seeds", "size_mib"],
        &["base", "setup_sha256"],
        "body",
    )?;
    Ok((
        200,
        build_view(&c.c.cmd_build_resolve(&build_payload(b)?).map_err(crate::api::from_controller)?)?,
    ))
}
pub fn h_get_build(c: &Node, p: &Params, tag: &str) -> JsonReply {
    params(p, &[])?;
    if !tag.strip_prefix("img-sha256-").is_some_and(digest_ok) {
        return Err(not_found("unknown build"));
    }
    let s = controller::effects::Images::build_status(&c.c.effects, tag, None).map_err(crate::api::from_controller)?;
    if s.phase.is_none() {
        return Err(not_found("unknown build"));
    }
    Ok((200, build_view(&s)?))
}

pub fn h_funding(c: &Node, p: &Params, b: &Value, id: &str) -> JsonReply {
    params(p, &[])?;
    fields(
        b,
        &["request_id", "ceiling_seconds"],
        &["request_id", "ceiling_seconds"],
        "body",
    )?;
    let rid = uuid_field(b["request_id"].as_str(), "request_id")?;
    let fleet = resolve(c, id)?;
    let (v, _) = idempotent(c, &rid, Some(id), "fund", b, || {
        let r = c.command(
            "fund",
            &json!({"name":fleet.name,"ceiling_seconds":b["ceiling_seconds"]}),
        )?;
        Ok((
            json!({"fleet_id":id,"funding":r}),
            json!({}),
            RequestStatus::Recorded,
        ))
    })?;
    Ok((200, v))
}
// ``POST /fleets/{id}/placement {placement}``: the control plane confirms the
// placement it created (placement fencing); the fleet's hold is
// lifted and it starts. 409 ``conflict`` for any other epoch (stale: the fleet is
// not this node's). Confirming again is harmless.
pub fn h_placement(c: &Node, p: &Params, b: &Value, id: &str) -> JsonReply {
    params(p, &[])?;
    fields(b, &["placement"], &["placement"], "body")?;
    let held = c.command(
        "placement",
        &json!({"name":resolve_name(c,id)?,"placement":b["placement"],"action":"confirm"}),
    )?;
    Ok((200, json!({"fleet_id":id,"placement":held})))
}
// Withdraw a create before placing it elsewhere: ``withdrawn``
// leaves a tombstone, so the create is refused if it arrives later;
// ``applied`` means this node has the fleet; 409 ``applying`` means it is being
// applied now (ask again). Never deletes a fleet.
//
// With ``placement`` (placement fencing), ``applied`` means this
// node holds the fleet at that epoch: an unconfirmed copy of an earlier one is not
// it, and that create is tombstoned. ``release`` (the fleet was created on another
// node) also ends an unconfirmed copy here, which never started: ``released``.
//
// Applied, then adopted by a newer epoch (or never this node's placement):
// that create is spent; nothing more of it can happen here.
//
// The release itself runs after the writer lock is let go: the command takes the lock and
// projects the fleet afterwards, which it cannot do under a lock its caller holds.
pub fn h_withdraw(c: &Node, p: &Params, b: &Value, id: &str) -> JsonReply {
    params(p, &[])?;
    fields(
        b,
        &["request_id", "placement", "release"],
        &["request_id"],
        "body",
    )?;
    let rid = uuid_field(b["request_id"].as_str(), "request_id")?;
    uuid_field(Some(id), "fleet_id")?;
    let epoch = &b["placement"];
    let release = b.get("release").unwrap_or(&Value::Bool(false));
    if !epoch.is_null() && !positive_int(epoch) {
        return Err(bad("placement must be a positive integer epoch"));
    }
    if !release.is_boolean() || (*release == true && epoch.is_null()) {
        return Err(bad("release must be a boolean and requires placement"));
    }
    let result = |s: &str| (200, json!({"fleet_id":id,"state":s}));
    let (answer, released) = c.write_lock(||{
        let row = c.request(&rid)?;
        let exists=c.fleet(id)?.is_some();
        let held = if exists && !epoch.is_null() { c.c.placement(id).map_err(crate::api::from_controller)? } else { None };
        if let Some(r) = &row {
            if r.kind != "create" || r.fleet.as_deref() != Some(id) {
                return Err(api_error(Code::Conflict, "request_id names another request", ErrorDetails::Empty {}));
            }
            if r.status == RequestStatus::Applying {
                return Err(api_error(Code::Applying, "the create is being applied; ask again", ErrorDetails::Applying { state: "applying" }));
            }
        }
        if *release == true {
            if let Some(held) = held.as_ref().filter(|h| !h.confirmed) {
                return Ok((result("released"), Some(held.epoch.clone())));
            }
        }
        if row.as_ref().is_some_and(|r| r.status == RequestStatus::Withdrawn) { return Ok((result("withdrawn"), None)); }
        if exists && (epoch.is_null() || match held {
            Some(held) => Num::from_number(&held.epoch)? == numeric(epoch)?,
            None => false,
        }) {
            return Ok((result("applied"), None));
        }
        if row.is_none(){
            c.request_insert(&rid, Some(id), "create", "", RequestStatus::Withdrawn, Some(&encode_json(&result("withdrawn").1)?))?;
        }
        Ok((result("withdrawn"), None))
    })?;
    if let Some(epoch) = released {
        c.command("placement", &json!({"name":id,"placement":epoch,"action":"release"}))?;
    }
    Ok(answer)
}

pub fn h_put_asset(
    c: &Node,
    p: &Params,
    data: &[u8],
    digest: &str,
) -> JsonReply {
    params(p, &[])?;
    if !digest_ok(digest) {
        return Err(bad("asset path must be a sha256 hex digest"));
    }
    if data.len() > nodecore::assets::MAX_INLINE {
        return Err(error_with_status(413, Code::BadRequest,
            "asset exceeds 64 MiB; larger assets are pulled (POST /assets/{sha256}/pull)",
            ErrorDetails::Empty {},
        ));
    }
    if !nodecore::assets::put_asset(c.root(), digest, data).map_err(|e| crate::api::api_error(e.into()))? {
        return Err(bad("asset body does not match its sha256"));
    }
    Ok((200, json!({"sha256":digest,"size":data.len()})))
}
// Fetch an asset from a presigned GET (resuming a partial one) and keep it if
// its digest matches; at once when the node holds it already.
pub fn h_pull_asset(
    c: &Node,
    p: &Params,
    b: &Value,
    digest: &str,
) -> JsonReply {
    params(p, &[])?;
    fields(b, &["url", "size"], &["url", "size"], "body")?;
    if !digest_ok(digest) {
        return Err(bad("asset path must be a sha256 hex digest"));
    }
    let url = b["url"]
        .as_str()
        .filter(|s| s.starts_with("https://") || s.starts_with("http://"))
        .ok_or_else(|| bad("url must be an http(s) URL"))?;
    let size = b["size"].as_i64().ok_or_else(|| bad("size must be an integer"))?;
    let size = nodecore::transfers::pull_asset(c.root(), digest, url, size)
        .map_err(|e| match e.kind {
            kernel::Kind::Invalid => bad(e.message),
            _ => crate::api::typed_api_error(e),
        })
        .map_err(|e| match e {
            Error::External("TransferError", m)
                if m.contains("do not match") || m.starts_with("size") =>
            {
                bad(m)
            }
            Error::External("TransferError", m) => resources::Error::unavailable(m).into(),
            other => other,
        })?;
    Ok((200, json!({"sha256":digest,"size":size})))
}
// One secret value for a fleet about to be created. The body is the
// value sealed to this node's secrets key for this fleet and name; it is opened, written to
// its file, and is in no log, record or answer.
pub fn h_put_secret(
    c: &Node,
    p: &Params,
    data: &[u8],
    id: &str,
    name: &str,
) -> JsonReply {
    params(p, &[])?;
    uuid_field(Some(id), "fleet_id")?;
    nodecore::fleet_secrets::open_sealed(c.root(), id, name, data)
        .and_then(|v| nodecore::fleet_secrets::put(c.root(), id, name, &v))
        .map_err(crate::api::typed_api_error)
        .map_err(|e| if e.is_control() { bad(e.message()) } else { e })?;
    Ok((200, json!({"name":name})))
}
// Reject a customer message before it is recorded or applied.
//
// Lifetime warnings call the controller directly and do not pass through here.
// Text is not rewritten: surrounding spaces on a nonempty message are kept.
pub struct MessageArgs<'a> {
    pub(super) text: &'a str,
    pub(super) targets: Option<Vec<&'a str>>,
    pub(super) reply_id: Option<&'a str>,
}

impl MessageArgs<'_> {
    pub(super) fn intake_item(&self, name: &str, id: &str, digest: String) -> controller::MessageItem {
        controller::MessageItem {
            request_id: id.to_owned(), name: name.to_owned(), text: self.text.to_owned(), digest,
            targets: self.targets.as_ref().map(|ids| ids.iter().map(|id| (*id).to_owned()).collect()),
            reply_id: self.reply_id.map(str::to_owned),
        }
    }

    pub(super) fn command_payload(&self, name: &str, id: &str) -> Value {
        let mut payload = json!({"name":name, "text":self.text, "requestKey":id});
        if let Some(reply) = self.reply_id { payload["replyId"] = reply.into(); }
        if let Some(targets) = &self.targets { payload["targets"] = json!(targets); }
        payload
    }
}

pub fn check_message_args(args: &Value) -> Result<MessageArgs<'_>> {
    let text = get(args, "text")?
        .as_str()
        .ok_or_else(|| bad("message text must be a string"))?;
    if text
        .chars()
        .all(|c| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
    {
        return Err(bad("message text must be nonempty"));
    }
    let most = multiplet_config::get().limits.max_message_chars as usize; // limits.max_message_chars
    if text.chars().count() > most {
        return Err(bad(format!(
            "message text exceeds {most} characters"
        )));
    }
    let targets = args.get("targets").map(|v| {
        let invalid = || bad("message targets must be a nonempty list of agent ids; omit targets to message every agent");
        v.as_array().filter(|v| !v.is_empty()).ok_or_else(invalid)?.iter()
            .map(|id| id.as_str().filter(|id| !id.is_empty()).ok_or_else(invalid)).collect::<Result<_>>()
    }).transpose()?;
    let reply_id = args.get("reply_id").map(|v| {
        static REF: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._:\-]{0,127}(?:\n)?\z").unwrap());
        v.as_str().filter(|s| REF.is_match(s))
            .ok_or_else(|| bad("message reply_id must be a request id (letters, digits, '.', '_', ':', '-'; at most 128)"))
    }).transpose()?;
    Ok(MessageArgs { text, targets, reply_id })
}
pub fn components(path: Option<&str>) -> Result<Vec<String>> {
    let path = path.ok_or_else(|| bad("path must be text"))?;
    let decoded = resources::system::fsencode(path)?;
    let n = decoded.to_str().ok_or_else(|| bad("path is not valid UTF-8"))?.len();
    if n > MAX_PATH_BYTES || path.contains('\0') {
        return Err(bad("path is too long or contains NUL"));
    }
    if path.starts_with('/') {
        return Err(bad("path must be relative to the volume's directory"));
    }
    let parts = path
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .map(str::to_string)
        .collect::<Vec<_>>();
    if parts.iter().any(|s| s == "..") {
        return Err(bad("path must not contain '..'"));
    }
    Ok(parts)
}
pub fn page(p: &Params, total: i64) -> Result<(i64, i64, Option<String>)> {
    let limit = int_param(p, "limit", DEFAULT_PAGE, 1, MAX_PAGE)?;
    let start = if p.get("cursor").is_some_and(|s| !s.is_empty()) {
        int_param(p, "cursor", 0, 0, 1 << 62)?
    } else {
        0
    };
    let end = total.min(start + limit);
    Ok((start, end, (end < total).then(|| end.to_string())))
}


/// A guarded fleet's response is refused as a whole. The incident names the
/// route, never the internal address. The recorded run stays available for diagnosis.
// ``result``, unless the fleet's run is guarded (multiplet_archive.exposure) and the
// answer shows one of this node's internal addresses: then it is refused (500
// ``internal_address``) and an ``incident.internal_address`` names the route, never the
// address. Nothing is cleaned: someone finds where it was written.
pub fn guarded(
    c: &Node,
    name: &str,
    args: &[&str],
    p: &Params,
    result: Answer,
) -> Result<Answer> {
    let fleet = fleet_location(c, args[0])?; // _fleet_location: no spec decode, no meter sample
    if !located_workspace(c, &fleet)?.join("runtime/address-guard.json").is_file() {
        return Ok(result);
    }
    let data = match &result.1 {
        Payload::Raw(r)
            if r.headers
                .get("Content-Encoding")
                .is_some_and(|v| v == "gzip") =>
        {
            gzip_decompress(&r.data)?
        }
        Payload::Raw(r) => r.data.clone(),
        Payload::Json(v) => encode_json(v)?.into_bytes(),
    };
    let detail = p
        .get("path")
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(args.get(1).unwrap_or(&""));
    let source = format!("node /{name} {detail}");
    let source = source.trim();
    match nodecore::exposure::guard(&nodecore::exposure::STATE, c.platform()?, kernel::clock::monotonic())
        .map_err(|e| crate::api::api_error(e.into()))
        .and_then(|guard| guard.scan(&mut std::iter::once(data), source)
            .map_err(|e| Error::InternalAddress { source: source.to_owned(), message: e.to_string() }))
    {
        Err(e @ Error::InternalAddress { .. }) => {
            let Error::InternalAddress {
                source,
                message: msg,
            } = &e
            else {
                unreachable!()
            };
            c.report(&fleet.name, source)?;
            crate::api::fault(&format!("node-api {name}"), &e);
            Err(api_error(Code::InternalAddress,
                format!("{msg}: refused, and the operator alerted"),
                ErrorDetails::Empty {},
            ))
        }
        other => {
            other?;
            Ok(result)
        }
    }
}
// ``(files, parts, missing, reading)``: writable volume ``name``'s directory (``volumes/<name>``
// in the workspace; node/api/SPEC.md "Volumes"), read through the host service, and
// what to say when it is not there yet. ``name`` None is the fleet's default volume
// (its first writable one). A read-only volume is its dataset version already and is
// not exported.
//
// Released: the files are in the run version of the fleet's stop, not here. The
// control plane reads them from there (its files routes and `multiplet download`).
pub fn volume(
    c: &Node,
    fleet: &FleetView,
    name: Option<&str>,
    steps: &mut StepTimer,
) -> Result<(crate::api::NodeGuest, Vec<String>, String, nodecore::run_storage::Reading)> {
    let empty = json!({});
    let doc = if fleet.spec.is_null() { &empty } else { &fleet.spec };
    let spec = get(doc, "spec")?;
    let spec = if spec.is_null() { &empty } else { spec };
    let name = match name {
        Some(s) => s.to_owned(),
        None => multiplet_spec::fleet::default_volume(&spec)
            .ok_or_else(|| not_found("the fleet has no writable volume"))?,
    };
    let volumes = multiplet_spec::fleet::volumes_of(&spec);
    let Some(vol) = volumes.get(&name).filter(|v| !v.is_null()) else {
        return Err(not_found(format!("the fleet has no volume {name}")));
    };
    if (get(vol, "readOnly")?).as_bool() == Some(true) {
        let d = get(item(vol, "seed")?, "digest")?;
        return Err(api_error(Code::Dataset,format!("volume {name} is read-only: it is dataset version {}, which the control plane lists and reads",display_value(d)),ErrorDetails::Dataset { digest: d.clone() }));
    }
    let work = c.c.workspace(&fleet.workspace);
    let stored = nodecore::run_storage::read(&work).map_err(crate::api::typed_api_error)?;
    steps.mark("run record");
    if nodecore::run_storage::tier(&stored) != "hot" {
        let n = stored.saved.map(|s| s.archive.to_string());
        let id = fleet_id(&fleet.name, Some(&fleet.uid))?;
        return Err(api_error(Code::Archived,format!("the fleet's files are in object storage, in its run version fleet-{id}.run-{}: the control plane lists and reads them there, `multiplet download` writes them out, and a resume brings them back to this node",n.as_deref().unwrap_or("null")),
            ErrorDetails::Archived { archive: n }));
    }
    let reading = c.exports_readable(&work, &work.join("volumes").join(&name))?;
    steps.mark("volume readable");
    let guest = c.guest_files(work)?;
    steps.mark("guest files");
    Ok((
        guest,
        vec!["volumes".into(), name.clone()],
        format!("the fleet has no directory for volume {name} (not prepared yet)"),
        reading,
    ))
}
pub(super) fn unreachable_path(e: Error, parts: &[String], missing: &str) -> Error {
    match &e {
        Error::Dependency(e) if e.is(Kind::Unavailable) => Error::Dependency(e.clone()),
        Error::Dependency(e) if e.kind == Kind::NotFound => not_found(if parts.is_empty() {
            missing
        } else {
            "path does not exist"
        }),
        _ => bad("path component is not a directory (symlinks are not followed)"),
    }
}
pub(super) fn file_kind(mode: Option<u32>) -> &'static str {
    match mode.map(|v| v & libc::S_IFMT) {
        Some(libc::S_IFREG) => "file",
        Some(libc::S_IFDIR) => "dir",
        Some(libc::S_IFLNK) => "symlink",
        _ => "other",
    }
}
