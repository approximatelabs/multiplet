use crate::{
    arguments::{
        ApiCommand, Cli, Command, Connection, FleetMutation, Forwarded, ModelCommand, SecretCommand,
    },
    client::{self, is_uuid, quote, redact, Client},
    terminal::{line, progress},
    *,
};
use std::{ffi::OsStr, path::{Path, PathBuf}};
pub(crate) fn emit_json(value: &impl serde::Serialize, token: &str) -> Result<()> {
    let text = serde_json::to_string_pretty(value).map_err(|e| Error::new("InvalidValue", e.to_string()))?;
    line(false, &redact(&ascii_json(text), token))
}
pub fn emit(v: &Value, token: &str) -> Result<()> {
    let text = match v {
        Value::Object(_) | Value::Array(_) => return emit_json(v, token),
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    line(false, &redact(&text, token))
}
pub(crate) fn connect(connection: &Connection) -> Result<Client> {
    // An option given on the command line, else its environment variable; empty is unset.
    let option = |arg: &Option<String>, env: Option<String>| arg.clone().filter(|v| !v.is_empty()).or(env.filter(|v| !v.is_empty()));
    let endpoint = match option(&connection.endpoint, std::env::var("MULTIPLET_ENDPOINT").ok()) {
        Some(endpoint) => Some(endpoint),
        None => config::load()?.endpoint.filter(|v| !v.is_empty()),
    };
    let explicit = option(&connection.token_file, std::env::var("MULTIPLET_TOKEN_FILE").ok());
    let path = match &explicit {
        Some(path) => PathBuf::from(path),
        None => config::token_path()?,
    };
    let stored = explicit.is_none() && path.exists();
    let endpoint = match endpoint {
        Some(endpoint) => endpoint,
        None if stored && client::read_token(&path).is_ok_and(|(token, origin)| {
            match origin {
                Some(origin) => client::origin_of(&origin).is_ok_and(|url| url == client::HOSTED_ORIGIN),
                None => token.starts_with("mpt_"),
            }
        }) => format!("{}/v1", client::HOSTED_ORIGIN),
        None => return Err(Error::client("no endpoint: run `multiplet login URL`, or pass --endpoint", 2)),
    };
    if explicit.is_none() && !stored {
        return Err(Error::client("no token: run `multiplet login URL`, or pass --token-file. The token is never printed.",2));
    }
    let (token, mut origin) = client::read_token(&path)?;
    let c = Client::new(&endpoint, &token)?;
    let mut source = path.display().to_string();
    if origin.is_none() && stored {
        let recorded = match config::load()?.endpoint.filter(|v| !v.is_empty()) {
            Some(endpoint) => client::origin_of(&endpoint)?,
            None => client::HOSTED_ORIGIN.to_owned(),
        };
        config::save_token(&recorded, &c.token)?;
        source += &format!(" (stored before tokens recorded their origin; it counts as issued for {recorded})");
        origin = Some(recorded);
    }
    if let Some(origin) = origin {
        c.check_origin(&origin, &source)?;
    }
    Ok(c)
}
/// The fleet a name or id refers to: `(fleet id, the name looked up)`.
pub(crate) fn fleet_of(c: &Client, name: &str) -> Result<(String, Option<String>)> {
    if is_uuid(name) {
        return Ok((name.to_lowercase(), None));
    }
    let page = c.send::<FleetList>("GET", "/fleets", None, &[("name", Some(name.to_owned())), ("limit", Some("2".into()))])?;
    page.lookup(name)
}

#[derive(serde::Deserialize)]
struct FleetId { fleet_id: String }

#[derive(serde::Deserialize)]
struct FleetList { #[serde(default)] items: Vec<FleetId> }

impl FleetList {
    fn lookup(mut self, name: &str) -> Result<(String, Option<String>)> {
        match self.items.as_mut_slice() {
            [row] => Ok((std::mem::take(&mut row.fleet_id), Some(name.to_owned()))),
            [] => Err(Error::client(format!("no fleet named {name:?}"), 1)),
            _ => Err(Error::client(format!("more than one fleet named {name:?}"), 1)),
        }
    }
}
pub(crate) fn require_yes(yes: bool, what: &str) -> Result<()> {
    if !yes {
        return Err(Error::client(format!("{what} can spend credits or change a fleet. Re-run with --yes (or --dry-run to see the request). validate does not spend and needs neither."),2));
    }
    Ok(())
}
pub(crate) fn dry(method: &str, path: &str) -> serde_json::Map<String, Value> {
    serde_json::Map::from_iter([("dry_run".into(), true.into()), ("method".into(), method.into()), ("path".into(), path.into())])
}
pub(crate) fn request_id(id: Option<String>) -> Result<String> {
    match id.filter(|id| !id.is_empty()) {
        Some(id) => Ok(id),
        None => Ok(multiplet_spec::ids::uuid7(None)?),
    }
}
pub(crate) fn main_os(argv: &[impl AsRef<OsStr>]) -> Result<i32> {
    let Cli {
        connection,
        command,
    } = match Cli::parse(argv) {
        Ok(cli) => cli,
        Err(error) => {
            let stderr = error.use_stderr();
            if let Err(write_error) = terminal::write(stderr, error.to_string().as_bytes(), true) {
                if !stderr && write_error.class == "BrokenPipe" {
                    return Ok(120);
                }
            }
            return Ok(error.exit_code());
        }
    };
    let result = match command {
        Command::Config(args) => return operator("config", args),
        Command::Node(args) => return operator("node", args),
        Command::Archive(args) => return operator("archive", args),
        Command::View(args) => return operator("view", args),
        Command::Login { url, no_verify } => {
            login(&url, connection.token_file.as_deref(), !no_verify)
        }
        Command::Logout => logout(),
        Command::Validate {
            file,
            local,
            dry_run,
        } => fleetfile::validate(&connection, &file, local, dry_run),
        Command::Run {
            file,
            mutation,
            name,
            priority,
            watch,
            interval,
        } => fleetfile::run(&connection,
            &file,
            mutation,
            name,
            priority,
            watch,
            interval,
        ),
        Command::Build {
            mutation,
            setup,
            seed,
            base,
        } => fleetfile::build(&connection, mutation, &setup, seed, base),
        Command::Api(command) => dispatch_api(&connection, command),
    };
    match result {
        Err(x) if x.class == "ClientError" => {
            progress(&redact(&x.message, ""))?;
            Ok(x.code)
        }
        Err(x) if x.is_io() => {
            progress(&x.message)?;
            Ok(1)
        }
        Err(x) if x.class == "BrokenPipe" => Ok(0),
        result => result,
    }
}
/// `archive` and `view` run in this binary; `node` and `config` run the multiplet-node
/// binary installed beside it.
fn operator(group: &str, forwarded: Forwarded) -> Result<i32> {
    let mut argv = forwarded
        .args
        .iter()
        .map(|arg| text::escaped(arg.as_encoded_bytes()))
        .collect::<Vec<_>>();
    match group {
        "archive" => return archive_local::run(&argv),
        "view" => return view_local::run(&argv),
        _ => {}
    }
    let node = std::env::current_exe()?.with_file_name("multiplet-node");
    if node.is_file() {
        let mut header = [0; 4];
        std::io::Read::read_exact(&mut std::fs::File::open(&node)?, &mut header)?;
        if &header != b"\x7fELF" {
            return Err(Error::new("Runtime", "multiplet-node must be an installed native binary"));
        }
        if group == "config" {
            argv.insert(0, "config".into());
        }
        let status = std::process::Command::new(node).args(argv).status()?;
        use std::os::unix::process::ExitStatusExt;
        return Ok(status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(1)));
    }
    if argv == ["--help"] || argv == ["-h"] {
        use clap::CommandFactory;
        let mut cli = Cli::command().mut_args(|arg| arg.global(false));
        cli.build();
        let command = cli.find_subcommand_mut(group).unwrap();
        terminal::write(false, command.render_long_help().to_string().as_bytes(), true)?;
        return Ok(0);
    }
    line(true, &format!("multiplet {group} needs the installed multiplet-node binary"))?;
    Ok(2)
}

fn login(url: &str, file: Option<&str>, verify: bool) -> Result<i32> {
    let file = file.filter(|path| !path.is_empty());
    let (token, origin) = if let Some(path) = file {
        client::read_token(Path::new(path))?
    } else {
        let typed = terminal::input("Token (not echoed): ", true)?;
        let typed = std::str::from_utf8(&typed).map_err(|_| Error::new("InvalidType", "token input must be valid UTF-8"))?;
        (typed.trim().to_owned(), None)
    };
    if token.is_empty() || token.chars().any(char::is_whitespace) {
        return Err(Error::client("no token given", 2));
    }
    let c = Client::new(url, &token)?;
    if let (Some(path), Some(origin)) = (file, origin) {
        c.check_origin(&origin, path)?;
    }
    if verify {
        c.send::<serde::de::IgnoredAny>("GET", "/limits", None, &[])?;
    }
    let p = config::save(&c.url(), &c.origin, &c.token)?;
    emit(&json!({
            "endpoint": c.url(),
            "api": c.kind(),
            "token_file": p.to_string_lossy(),
            "verified": verify,
        }),
        "",
    )?;
    Ok(0)
}

fn logout() -> Result<i32> {
    emit(&json!({
            "token_removed": config::forget()?,
            "token_file": config::token_path()?.to_string_lossy(),
        }),
        "",
    )?;
    Ok(0)
}

fn dispatch_api(connection: &Connection, command: ApiCommand) -> Result<i32> {
    match &command {
        ApiCommand::Ask { target, .. } if !target.mutation.dry_run => {
            require_yes(target.mutation.yes, "ask")?;
        }
        ApiCommand::Delete {
            yes,
            dry_run: false,
            ..
        } => require_yes(*yes, "delete")?,
        _ => {}
    }
    let c = &connect(connection)?;
    let get = |path: &str, query: &[(&str, Option<String>)]| c.send("GET", path, None, query);
    let result = match command {
        ApiCommand::Queue => get("/queue", &[])?,
        ApiCommand::Limits => get("/limits", &[])?,
        ApiCommand::Capacity => {
            if c.hosted {
                return Err(Error::client("capacity exists only on a self-hosted control plane: it shows the operator its nodes. The hosted service places fleets for you; `multiplet limits` shows what your account may use",2));
            }
            get("/capacity", &[])?
        }
        ApiCommand::Account => {
            if !c.hosted {
                return Err(Error::client(format!("account exists only on the hosted service (multiplet.ai). {} is a self-hosted control plane: it has no accounts or credits, and its admin token acts with every scope",c.url()),2));
            }
            get("/me", &[])?
        }
        ApiCommand::List { name, state } => {
            let mut q = vec![
                ("name", name.clone()),
                ("state", state),
            ];
            if name.as_deref().is_none_or(str::is_empty) {
                q.push(("order", Some("desc".into())));
            }
            q.push(("limit", Some("100".into())));
            get("/fleets", &q)?
        }
        ApiCommand::Usage {
            fleet,
            agent,
            limit,
            cursor,
        } => {
            let mut q = vec![("limit", limit.map(|n| n.to_string())), ("cursor", cursor)];
            if let Some(fleet) = fleet.filter(|name| !name.is_empty()) {
                let id = fleet_of(c, &fleet)?.0;
                q.push(("fleet_id", Some(id)));
            }
            if let Some(agent) = agent.filter(|name| !name.is_empty()) {
                q.push(("agent_id", Some(agent.to_owned())));
            }
            get("/usage", &q)?
        }
        ApiCommand::Image { tag } => get(&c.image_route(&tag), &[])?,
        ApiCommand::Model { action } => model(c, action)?,
        ApiCommand::Secret { action } => secret(c, action)?,
        ApiCommand::Dataset { action } => return dataset::command(c, action),
        ApiCommand::Delete { fleet, dry_run, .. } => {
            let (id, base) = fleet_route(c, &fleet)?;
            return interrupted(|| delete(c, &id, &base, dry_run));
        }
        ApiCommand::Status { fleet, live } => {
            let (_, mut base) = fleet_route(c, &fleet)?;
            if live {
                base.push_str("/live");
            }
            get(&base, &[])?
        }
        ApiCommand::Files {
            fleet,
            path,
            volume,
        } => {
            let (_, base) = fleet_route(c, &fleet)?;
            transfer::files(c, &base, &path, volume.as_deref())?
        }
        ApiCommand::Pull {
            fleet,
            path,
            volume,
            out,
        } => {
            let (_, base) = fleet_route(c, &fleet)?;
            return transfer::pull(c, &base, &path, volume.as_deref(), out);
        }
        ApiCommand::Download {
            fleet,
            path,
            volume,
            tar,
            out,
            parallel,
        } => {
            let (id, _) = fleet_route(c, &fleet)?;
            archive_pull::download(
                c,
                id,
                path.as_deref(),
                volume.as_deref(),
                tar,
                out,
                parallel,
            )?
        }
        ApiCommand::Watch { fleet, interval } => {
            return watch(c, &fleet_route(c, &fleet)?.1, interval)
        }
        ApiCommand::BuildLog {
            fleet,
            image,
            tail_bytes,
        } => {
            let (_, base) = fleet_route(c, &fleet)?;
            get(
                &format!("{base}/build-log"),
                &[("image", image), ("tail_bytes", tail_bytes.map(|n| n.to_string()))],
            )?
        }
        ApiCommand::Logs {
            fleet,
            after,
            follow,
            interval,
        } => {
            let (_, base) = fleet_route(c, &fleet)?;
            return interrupted(|| {
                logs(
                    c,
                    &format!("{base}/events"),
                    after,
                    &[("limit", Some("500".into()))],
                    follow,
                    Some(interval),
                )
            });
        }
        ApiCommand::Outbox {
            fleet,
            after,
            agent,
            kind,
            reply_to,
            follow,
        } => {
            let (_, base) = fleet_route(c, &fleet)?;
            let joined = |v: Vec<String>| (!v.is_empty()).then(|| v.join(","));
            let query = [
                ("limit", Some("1000".into())),
                ("agent", joined(agent)),
                ("kind", joined(kind)),
                ("reply_to", reply_to.filter(|id| !id.is_empty())),
                ("wait_s", follow.then(|| "20".into())),
            ];
            return interrupted(|| logs(c, &format!("{base}/outbox"), Some(after), &query, follow, None));
        }
        ApiCommand::Replies {
            fleet,
            request_id,
            follow: stream,
            timeout,
        } => {
            let (_, base) = fleet_route(c, &fleet)?;
            if stream {
                return interrupted(|| follow(c, &base, &request_id, timeout));
            }
            c.send("GET", &format!("{base}/outbox/requests/{}", quote(&request_id)), None, &[])?
        }
        ApiCommand::Stop(target) => return fleet_operation(c, target, "stop", json!({}), None),
        ApiCommand::Resume(target) => return fleet_operation(c, target, "resume", json!({}), None),
        ApiCommand::Prioritize { target, priority } => {
            return fleet_operation(c, target, "prioritize", json!({"priority": priority}), None);
        }
        ApiCommand::Extend { target, seconds } => {
            return fleet_operation(c, target, "extend", json!({"seconds": seconds}), None);
        }
        ApiCommand::Message { target, text, to } => {
            return fleet_operation(c, target, "message", message_fields(text, to), None);
        }
        ApiCommand::Ask {
            target,
            text,
            to,
            timeout,
        } => {
            return fleet_operation(c, target, "message", message_fields(text, to), Some(timeout));
        }
    };
    output(c, &result)
}

pub(crate) fn output(c: &Client, result: &Value) -> Result<i32> {
    emit(result, &c.token)?;
    Ok(0)
}

/// A fleet's id and route.
pub(crate) fn fleet_route(c: &Client, fleet: &str) -> Result<(String, String)> {
    let (id, _) = fleet_of(c, fleet)?;
    let path = format!("/fleets/{}", quote(&id));
    Ok((id, path))
}

fn message_fields(text: String, to: Vec<String>) -> Value {
    let mut fields = json!({"text": text});
    if !to.is_empty() {
        fields["targets"] = json!(to);
    }
    fields
}

fn fleet_operation(
    c: &Client,
    target: FleetMutation,
    operation: &str,
    fields: Value,
    timeout: Option<f64>,
) -> Result<i32> {
    let FleetMutation { fleet, mutation } = target;
    let (id, expect) = if mutation.dry_run && !is_uuid(&fleet) {
        (fleet.clone(), Some(fleet))
    } else {
        fleet_of(c, &fleet)?
    };
    let base = format!("/fleets/{}", quote(&id));
    let rid = request_id(mutation.request_id)?;
    let path = format!("{base}/operations");
    let mut body = if mutation.dry_run { dry("POST", &c.path(&path)) } else { Default::default() };
    body.insert("request_id".into(), rid.as_str().into());
    body.insert("op".into(), operation.into());
    body.insert("args".into(), fields);
    if let Some(expect) = expect.filter(|name| !name.is_empty()) {
        body.insert("expect_display_name".into(), expect.into());
    }
    let body = Value::Object(body);
    if mutation.dry_run { return output(c, &body); }
    require_yes(mutation.yes, operation)?;
    let sent: Value = c.send("POST", &path, Some(&body), &[])?;
    let Some(timeout) = timeout else {
        return output(c, &sent);
    };
    let ack = json!({"request_id": rid, "status": sent.get("status"), "phase": sent["phase"]});
    line(true, &redact(&dump(&ack)?, &c.token))?;
    if sent["phase"] != "queued" && !(timeout <= 0.) {
        return interrupted(|| follow(c, &base, &rid, timeout));
    }
    let mut result = serde_json::Map::from_iter([("request_id".into(), rid.into())]);
    if let Value::Object(fields) = sent { result.extend(fields); }
    output(c, &Value::Object(result))
}

fn delete(c: &Client, fleet: &str, path: &str, preview: bool) -> Result<i32> {
    let query = if preview { vec![("dry_run", Some("1".into()))] } else { vec![] };
    let mut last = String::new();
    loop {
        let receipt = c.send("DELETE", path, None, &query)?;
        let status = if preview { Deletion::Complete } else { Deletion::read(&receipt, fleet)? };
        let (message, failed) = match status {
            Deletion::Complete => { emit(&receipt, &c.token)?; return Ok(0); }
            Deletion::Retry(message) => (message, false),
            Deletion::Failed(message) => (message, true),
        };
        if message != last {
            progress(&redact(&message, &c.token))?;
            last = message;
        }
        if failed { emit(&receipt, &c.token)?; return Ok(1); }
        sleep(2.)?;
    }
}

enum Deletion {
    Complete,
    Retry(String),
    Failed(String),
}

impl Deletion {
    fn read(receipt: &Value, fleet: &str) -> Result<Self> {
        match receipt.get("complete") {
            None | Some(Value::Null | Value::Bool(true)) => return Ok(Self::Complete),
            Some(Value::Bool(false)) => (),
            _ => return Err(Error::new("InvalidType", "expected a boolean deletion receipt")),
        }
        let pending = receipt["pending"].as_array().into_iter().flatten().filter_map(Value::as_str).collect::<Vec<_>>().join(", ");
        let reason = receipt["reason"].as_str().unwrap_or_default();
        let mut message = format!("Deleting {fleet} ({pending})");
        if !reason.is_empty() {
            message.push_str(": ");
            message.push_str(reason);
        }
        // Older receipts describe a verification failure only in the reason.
        Ok(match receipt.get("outcome").and_then(Value::as_str) {
            Some("failed") => Self::Failed(message),
            None if ["verification failed", "cannot verify", "residual bytes", "historical"]
                .iter().any(|hint| reason.contains(hint)) => Self::Failed(message),
            _ => Self::Retry(message),
        })
    }
}

static INTERRUPT_SCOPES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
pub fn catching_interrupt() -> bool {
    INTERRUPT_SCOPES.load(std::sync::atomic::Ordering::Relaxed) != 0
}
fn interrupted(f: impl FnOnce() -> Result<i32>) -> Result<i32> {
    use std::sync::atomic::Ordering;
    INTERRUPT_SCOPES.fetch_add(1, Ordering::Relaxed);
    let result = f();
    INTERRUPT_SCOPES.fetch_sub(1, Ordering::Relaxed);
    match result {
        Err(x) if x.class == "SignalInterrupt" => Ok(130),
        r => r,
    }
}
fn model(c: &Client, action: ModelCommand) -> Result<Value> {
    let ModelCommand::Set {
        name,
        url,
        model,
        mode,
        key,
        context,
        max_new_tokens,
        admission,
        template,
        tokenizer,
        sampling,
        provider_option,
        header,
        strict_tools,
        cache_ttl,
    } = action
    else {
        return match action {
            ModelCommand::List => c.send("GET", "/models", None, &[]),
            ModelCommand::Rm { name } => c.send("DELETE", &format!("/models/{}", quote(&name)), None, &[]),
            ModelCommand::Set { .. } => unreachable!(),
        };
    };
    #[derive(serde::Serialize)]
    struct KeyRef {
        secret: String,
    }
    #[derive(serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    struct ModelEndpointBody {
        #[serde(skip_serializing_if = "Option::is_none")]
        url: Option<String>,
        model: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        mode: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        context: Option<i128>,
        #[serde(skip_serializing_if = "Option::is_none")]
        max_new_tokens: Option<i128>,
        #[serde(skip_serializing_if = "Option::is_none")]
        admission: Option<i128>,
        #[serde(skip_serializing_if = "Option::is_none")]
        template: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        tokenizer: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        strict_tools: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_ttl: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        key: Option<KeyRef>,
        #[serde(skip_serializing_if = "Option::is_none")]
        sampling: Option<serde_json::Map<String, Value>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        provider_options: Option<serde_json::Map<String, Value>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        headers: Option<std::collections::BTreeMap<String, String>>,
    }
    let path = format!("/models/{}", quote(&name));
    let sampling = if sampling.is_empty() {
        None
    } else {
        let mut fields = serde_json::Map::new();
        let bad = || {
            Error::client(
                "--sampling takes NAME=VALUE with a JSON value, e.g. temperature=0.6",
                2,
            )
        };
        for item in sampling {
            let (k, v) = item.split_once('=').ok_or_else(bad)?;
            fields.insert(k.to_owned(), json::parse(v.as_bytes()).map_err(|_| bad())?);
        }
        Some(fields)
    };
    let provider_options = if provider_option.is_empty() {
        None
    } else {
        let mut fields = serde_json::Map::new();
        let bad = || {
            Error::client(
                "--provider-option takes NAME=VALUE with a JSON value, e.g. 'reasoning={\"effort\":\"high\"}'",
                2,
            )
        };
        for item in provider_option {
            let (k, v) = item.split_once('=').ok_or_else(bad)?;
            fields.insert(k.to_owned(), json::parse(v.as_bytes()).map_err(|_| bad())?);
        }
        Some(fields)
    };
    let headers = if header.is_empty() {
        None
    } else {
        let mut fields = std::collections::BTreeMap::new();
        let bad = || Error::client("--header takes NAME=VALUE", 2);
        for item in header {
            let (k, v) = item.split_once('=').filter(|(k, _)| !k.is_empty()).ok_or_else(bad)?;
            fields.insert(k.to_owned(), v.to_owned());
        }
        Some(fields)
    };
    let endpoint = serde_json::to_value(ModelEndpointBody {
        url,
        model,
        mode,
        context,
        max_new_tokens,
        admission,
        template,
        tokenizer,
        strict_tools,
        cache_ttl,
        key: key.filter(|k| !k.is_empty()).map(|secret| KeyRef { secret }),
        sampling,
        provider_options,
        headers,
    })
    .map_err(|e| Error::client(e.to_string(), 1))?;
    let result: Value = c.send("POST", &path, Some(&endpoint), &[])?;
    for warning in result["warnings"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        progress(&format!("warning: {warning}"))?;
    }
    Ok(result)
}

fn secret(c: &Client, action: SecretCommand) -> Result<Value> {
    match action {
        SecretCommand::List => c.send("GET", "/secrets", None, &[]),
        SecretCommand::Rm { name } => c.send("DELETE", &format!("/secrets/{}", quote(&name)), None, &[]),
        SecretCommand::Set { name, from_file } => {
            let path = format!("/secrets/{}", quote(&name));
            let text = if let Some(file) = from_file.filter(|file| !file.as_os_str().is_empty()) {
                config::read_text(&file)?
            } else {
                let typed = terminal::input(&format!("value of {name} (not shown): "), false)?;
                String::from_utf8(typed).map_err(|_| Error::new("InvalidType", "cannot encode str as JSON"))?
            };
            let text = text.trim_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c));
            if text.is_empty() {
                return Err(Error::client("the secret's value is empty", 2));
            }
            c.send("POST", &path, Some(&json!({"value": text})), &[])
        }
    }
}
/// Event and outbox cursors are sequence numbers assigned by the node.
#[derive(serde::Deserialize, Default)]
#[serde(default)]
struct LogPage {
    items: Vec<Value>,
    next_after: Option<i64>,
    head: Option<i64>,
}

impl LogPage {
    fn print(&self, c: &Client) -> Result<()> {
        for item in &self.items { line(false, &redact(&ascii_json(serde_json::to_string(item).map_err(|e| Error::new("InvalidValue", e.to_string()))?), &c.token))?; }
        Ok(())
    }
}

fn logs(c: &Client, path: &str, mut after: Option<i128>, filters: &[(&str, Option<String>)],
    follow: bool, interval: Option<f64>) -> Result<i32> {
    loop {
        let mut query = vec![("after", after.as_ref().map(ToString::to_string))];
        query.extend(filters.iter().cloned());
        let page = c.send::<Option<LogPage>>("GET", path, None, &query)?.unwrap_or_default();
        page.print(c)?;
        let advanced = page.next_after.is_some_and(|n| after != Some(i128::from(n)));
        if let Some(interval) = interval {
            if page.items.is_empty() || !advanced {
                if !follow { return Ok(0); }
                sleep(interval)?;
            }
        } else if !follow && (!advanced || page.next_after >= page.head) {
            return Ok(0);
        }
        if let Some(next) = page.next_after { after = Some(next.into()); }
    }
}
fn follow(c: &Client, base: &str, id: &str, timeout: f64) -> Result<i32> {
    let deadline = multiplet_kernel::clock::monotonic() + timeout;
    let mut after = Some("0".to_owned());
    loop {
        #[derive(serde::Deserialize)]
        struct Answers { answered: u64, targets: u64, replies: Value, pending: Value }
        let view: Answers = c.send("GET", &format!("{base}/outbox/requests/{}", quote(id)), None, &[])?;
        let left = deadline - multiplet_kernel::clock::monotonic();
        let finished = view.answered >= view.targets;
        let settled = finished || left <= 0.;
        let wait = if settled { 0 } else { (left.trunc() as i64).clamp(1, 20) };
        let query = [
            ("after", after.clone()),
            ("reply_to", Some(id.to_owned())),
            ("limit", Some("1000".into())),
            ("wait_s", Some(wait.to_string())),
        ];
        let page = c.send::<Option<LogPage>>("GET", &format!("{base}/outbox"), None, &query)?.unwrap_or_default();
        page.print(c)?;
        if let Some(next) = page.next_after { after = Some(next.to_string()); }
        if settled && page.items.is_empty() {
            let summary = json!({
                "request_id": id,
                "targets": view.targets,
                "answered": view.answered,
                "replies": view.replies,
                "pending": view.pending,
            });
            line(true, &redact(&dump(&summary)?, &c.token))?;
            return Ok(if finished { 0 } else { 3 });
        }
    }
}
// A settled phase cannot advance without an operator. Only requested,
// operator and lifetime stops count as successful fleet completion.
pub(crate) fn watch(c: &Client, base: &str, interval: f64) -> Result<i32> {
    interrupted(|| watch_loop(c, base, interval))
}

#[derive(serde::Deserialize, Default, PartialEq)]
struct Queue { position: Option<u64>, reason: Option<String> }
#[derive(serde::Deserialize, Default)]
struct Stop { reason: Option<String>, error: Option<String> }
#[derive(serde::Deserialize)]
struct Refusal { message: Option<String>, reason: Option<String> }
#[derive(serde::Deserialize)]
struct Storage { tier: Option<String> }
#[derive(serde::Deserialize)]
struct Timings { #[serde(default)] stages: serde_json::Map<String, Value> }

#[derive(serde::Deserialize, Default)]
struct WatchStatus {
    phase: Option<String>, agents: Option<u64>, active_seconds: Option<f64>,
    storage_tier: Option<String>, storage: Option<Storage>, stop: Option<Stop>,
    queue: Option<Queue>, waiting_for: Option<String>, error: Option<String>,
    not_resumable: Option<Refusal>, resumable: Option<bool>, timings: Option<Timings>,
}

/// Fields whose change prints a new status line.
#[derive(PartialEq)]
struct WatchLine {
    shown: String, agents: Option<u64>, queue: Option<Queue>, waiting: Option<String>,
    error: Option<String>, reason: Option<String>, stages: String,
}

fn watch_loop(c: &Client, base: &str, interval: f64) -> Result<i32> {
    let mut last = None;
    loop {
        let status: WatchStatus = c.send("GET", base, None, &[])?;
        if let Some(code) = status.report(&mut last, |msg| line(false, msg))? { return Ok(code); }
        sleep(interval)?
    }
}

impl WatchStatus {
    fn report(self, last: &mut Option<WatchLine>, mut write: impl FnMut(&str) -> Result<()>) -> Result<Option<i32>> {
        let mut times = Vec::new();
        if let Some(timings) = self.timings {
            for (name, mut stage) in timings.stages {
                if let Some(Value::String(at)) = stage.get_mut("at").map(Value::take) { times.push((at, name)); }
            }
        }
        times.sort_by_cached_key(|(at, _)| chrono::DateTime::parse_from_rfc3339(at).ok());
        let stages = times.into_iter().map(|(at, name)| format!(" {name}={at}")).collect();
        let phase = self.phase.as_deref().unwrap_or("null");
        let tier = self.storage_tier.filter(|s| !s.is_empty()).or_else(|| self.storage.and_then(|s| s.tier));
        let shown = match tier.as_deref() { None | Some("hot") => phase.to_owned(), Some(t) => format!("{phase} ({t})") };
        let stop = self.stop.unwrap_or_default();
        let settled = multiplet_spec::phases::SETTLED.contains(&phase);
        let ok = matches!(stop.reason.as_deref(), Some("requested" | "operator" | "lifetime"));
        let state = WatchLine { shown, agents: self.agents, queue: self.queue.filter(|q| *q != Queue::default()),
            waiting: self.waiting_for, error: self.error, reason: stop.reason, stages };
        if last.as_ref() != Some(&state) {
            let suffix = |s: Option<&str>| s.filter(|s| !s.is_empty()).map(|s| format!(": {s}")).unwrap_or_default();
            let detail = if multiplet_spec::phases::state(phase) == Some("stopped") {
                let mut detail = format!(" reason={}{}", state.reason.as_deref().filter(|r| !r.is_empty()).unwrap_or("-"), suffix(stop.error.as_deref()));
                if settled {
                    if let Some(refused) = self.not_resumable {
                        let why = refused.message.filter(|s| !s.is_empty()).or(refused.reason);
                        detail.push_str(&format!("; not resumable: {}", why.as_deref().unwrap_or("null")));
                    } else if self.resumable == Some(true) { detail.push_str("; resume continues it"); }
                }
                detail
            } else if let Some(q) = &state.queue {
                format!(" #{}: {}", q.position.map_or_else(|| "null".into(), |n| n.to_string()), q.reason.as_deref().unwrap_or("null"))
            } else if let Some(wait) = state.waiting.as_ref().filter(|s| !s.is_empty()) {
                format!(" waiting for {wait}")
            } else {
                let agents = state.agents.map_or_else(|| "null".into(), |n| n.to_string());
                let active = self.active_seconds.map_or_else(|| "-".into(), |n| (n.trunc() as i128).to_string());
                format!(" agents={agents} active={active}s{}", suffix(state.error.as_deref()))
            };
            write(&format!("{} {}{detail}{}", stamp(), state.shown, state.stages))?;
            *last = Some(state);
        }
        Ok(settled.then_some(if ok { 0 } else { 1 }))
    }
}

/// The wall-clock time a status line starts with.
fn stamp() -> String {
    chrono::Local::now().format("%H:%M:%S").to_string()
}

#[cfg(test)]
mod fleet_lookup_tests {
    use super::*;

    #[test]
    fn pagination_uses_exact_sequence_numbers() {
        let page: LogPage = serde_json::from_str(r#"{"next_after":9007199254740992,"head":9007199254740993}"#).unwrap();
        assert!(page.next_after < page.head);
        assert!(serde_json::from_str::<LogPage>(r#"{"next_after":"a","head":7}"#).is_err());
        assert!(serde_json::from_str::<LogPage>(r#"{"head":[]}"#).is_err());
    }

    #[test]
    fn watch_emits_for_distinct_raw_values_with_identical_text() {
        let mut last = None;
        let mut count = 0;
        for waiting in [Value::Null, json!(""), json!("")] {
            let status: WatchStatus = serde_json::from_value(json!({"phase":"running","waiting_for":waiting})).unwrap();
            status.report(&mut last, |_| {count += 1; Ok(())}).unwrap();
        }
        for invalid in [json!(false), json!(0)] {
            assert!(serde_json::from_value::<WatchStatus>(json!({"waiting_for":invalid})).is_err());
        }
        assert_eq!(count, 2);
    }

    #[test]
    fn lookup_preserves_the_reported_identifier() {
        assert!(serde_json::from_value::<FleetList>(json!({"items": [{"fleet_id": 12345}]})).is_err());
        let page: FleetList = serde_json::from_value(json!({"items":[{"fleet_id":"00123"}]})).unwrap();
        let (id, name) = page.lookup("alpha").unwrap();
        assert_eq!(id, "00123");
        assert_eq!(name.as_deref(), Some("alpha"));
    }
}
