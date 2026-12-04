//! The Rust node's command line: `multiplet-node --state DIR ACTION [PAYLOAD-JSON]`,
//! one controller command as the CLI runs it (caller `local`), its result as JSON.
fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("usage: multiplet-node --state DIR ACTION [PAYLOAD-JSON]   (FLEET_STATE names DIR too)");
        println!("       multiplet-node --state DIR init --platform FILE [--if-needed]");
        println!("       multiplet-node --state DIR join CONTROL_URL TOKEN [--key FILE] | unlink");
        println!("{}", node::config_cmd::USAGE);
        return;
    }
    // `multiplet config --state DIR list`: a --state given after the action names the node too.
    if let Some(i) = args.iter().position(|a| a == "--state").filter(|&i| i > 0 && i + 1 < args.len()) {
        let pair: Vec<String> = args.drain(i..i + 2).collect();
        args.splice(0..0, pair);
    }
    if !args.first().is_some_and(|arg| arg == "--state") {
        if let Ok(state) = std::env::var("FLEET_STATE") {
            args.splice(0..0, ["--state".into(), state]);
        } else if args.first().map(String::as_str) == Some("config") {
            if let Some(state) = default_config_state() {
                args.splice(0..0, ["--state".into(), state]);
            }
        }
    }
    let (state, rest) = match args.as_slice() {
        [flag, state, rest @ ..] if flag == "--state" => (state.clone(), rest.to_vec()),
        _ => { eprintln!("usage: multiplet-node --state DIR ACTION [PAYLOAD-JSON]"); std::process::exit(2) }
    };
    let Some(action) = rest.first() else { eprintln!("an action"); std::process::exit(2) };
    if action == "config" {
        reply(node::config_cmd::run(std::path::Path::new(&state), &rest[1..]).map(|text| text.trim_end_matches('\n').to_owned()));
        return;
    }
    if action == "usage" {
        let mut fleet: Option<&str> = None;
        let mut agent: Option<&str> = None;
        let mut i = 1;
        while i < rest.len() {
            if rest[i] == "--agent" {
                agent = rest.get(i + 1).map(String::as_str);
                i += 2;
            } else if !rest[i].starts_with('-') && fleet.is_none() {
                fleet = Some(rest[i].as_str());
                i += 1;
            } else {
                i += 1;
            }
        }
        match node::api::usage_json(std::path::Path::new(&state), fleet, agent) {
            Ok(v) => println!("{}", serde_json::to_string_pretty(&v).unwrap_or_else(|_| v.to_string())),
            Err(e) => { eprintln!("{e}"); std::process::exit(1) }
        }
        return;
    }
    if action == "forget" {
        // Delete a fleet the node holds but no control plane knows (a fleet made before the
        // node joined one): the same erasure and verification as a delete through the API.
        let (name, mode) = match rest.as_slice() {
            [_, name, mode] if mode == "--dry-run" || mode == "--yes" => (name, mode),
            _ => { eprintln!("usage: multiplet-node --state DIR forget FLEET --dry-run|--yes"); std::process::exit(2) }
        };
        let result = node::env::NodeEnv::open(std::path::Path::new(&state))
            .map_err(|e| e.text)
            .and_then(|env| {
                let c = node::env::controller(env);
                let forget = node::forget::Forget { c: &c };
                if mode == "--dry-run" {
                    return forget.forget(name, true, false, &[]).map_err(|e| e.to_string());
                }
                // The request commits the work list; this program erases it itself, as the
                // service's lane does (either may hold it), repeated until the node has verified
                // the erasure (the fence reads V), then acknowledges, as the API's DELETE then
                // DELETE ?ack=1 do.
                let work = std::path::Path::new(&state).join("projects").join(name);
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
                let unless_pending = |result: driver::errors::Result<serde_json::Value>| match result {
                    Err(e) if e.class == "VerificationPending" => Ok(None),
                    other => other.map(Some).map_err(|e| e.to_string()),
                };
                let mut receipt = unless_pending(forget.forget(name, false, false, &[]))?;
                while nodecore::deletion_fence::status(&work).map_err(|e| e.to_string())?.as_slice() != b"V" {
                    if std::time::Instant::now() > deadline {
                        return Err(format!("{name}: erasure not verified after 600 s; run again"));
                    }
                    if unless_pending(forget.erase(name).map(|()| serde_json::Value::Null))?.is_none() {
                        std::thread::sleep(std::time::Duration::from_secs(2));
                    }
                    receipt = unless_pending(forget.forget(name, false, false, &[]))?;
                }
                let receipt = receipt.unwrap_or(serde_json::Value::Null);
                forget.forget(name, false, true, &[]).map_err(|e| e.to_string())?;
                Ok(receipt)
            });
        match result {
            Ok(v) => println!("{}", driver::doc::try_dumps(&v).unwrap_or_else(|e| format!("{e:?}"))),
            Err(e) => { eprintln!("{e}"); std::process::exit(1) }
        }
        return;
    }
    if action == "init" {
        let [_, flag, platform, tail @ ..] = rest.as_slice() else { usage() };
        if flag != "--platform" { usage() }
        let if_needed = match tail {
            [] => false,
            [flag] if flag == "--if-needed" => true,
            _ => usage(),
        };
        reply(node::init::initialize(std::path::Path::new(&state), std::path::Path::new(platform), if_needed).and_then(|v| Ok::<_, kernel::Error>(serde_json::to_string(&v)?)));
        return;
    }
    if action == "join" || action == "unlink" {
        use std::io::Read;
        use std::path::Path;

        let root = Path::new(&state);
        let result = match rest.as_slice() {
            [action] if action == "unlink" => node::link::unlink(root).and_then(|r| Ok(serde_json::to_string(&r)?)),
            [action, url, token, key @ ..] if action == "join" => {
                let key = match key {
                    [] => nodecore::dialin::DEFAULT_KEY,
                    [flag, key] if flag == "--key" => key,
                    _ => usage(),
                };
                let mut stdin = String::new();
                let token = if token == "-" {
                    if let Err(error) = std::io::stdin().take(4096).read_to_string(&mut stdin) {
                        eprintln!("join token: {error}");
                        std::process::exit(1);
                    }
                    stdin.trim()
                } else {
                    token.as_str()
                };
                if token.is_empty() {
                    eprintln!("join: no token");
                    std::process::exit(1);
                }
                node::link::join(root, url, token, Path::new(key)).and_then(|r| Ok(serde_json::to_string(&r)?))
            }
            _ => usage(),
        };
        reply(result);
        return;
    }
    if action == "serve" {
        // multiplet-node --state DIR serve [ADDRESS [PORT]]
        let address = rest.get(1).map(String::as_str).unwrap_or("127.0.0.1");
        let port = rest.get(2).and_then(|p| p.parse().ok()).unwrap_or(8118);
        if let Err(e) = node::serve::serve(&state, address, port) {
            eprintln!("{}: {e}", e.class);
            std::process::exit(1)
        }
        return;
    }
    if action == "verify-deleted" {
        // multiplet-node --state DIR verify-deleted FLEET_ID [--uid UID] [--marker TEXT]:
        // the read-only audit of a deleted fleet; exit 0 only when nothing was found.
        let flag = |name: &str| rest.iter().position(|a| a == name).and_then(|i| rest.get(i + 1)).map(String::as_str);
        let Some(fleet) = rest.get(1).filter(|f| !f.starts_with("--")) else {
            eprintln!("usage: multiplet-node --state DIR verify-deleted FLEET_ID [--uid UID] [--marker TEXT]");
            std::process::exit(2)
        };
        let env = node::env::NodeEnv::open(&state).unwrap_or_else(|e| { eprintln!("{}: {}", e.class, e.text); std::process::exit(1) });
        let report = env
            .platform_config()
            .map_err(|e| driver::errors::Error::new(&e.class, e.text))
            .and_then(|config| node::host_forget::audit(config, fleet, flag("--uid").unwrap_or(""), flag("--marker")));
        let clean = report.as_ref().is_ok_and(|r| r.get("clean") == Some(&true.into()));
        reply(report.and_then(|r| driver::doc::try_dumps(&r)));
        std::process::exit(if clean { 0 } else { 1 });
    }
    if action == "api" {
        // multiplet-node --state DIR api METHOD PATH [QUERY [BODY-JSON]]: one node API
        // request as the control plane sends it over the dial-in link.
        let method = rest.get(1).map(String::as_str).unwrap_or("GET");
        let path = rest.get(2).map(String::as_str).unwrap_or("/v1/info");
        let query = rest.get(3).map(String::as_str).unwrap_or("");
        // BODY-JSON, or @FILE for raw bytes (application/octet-stream).
        let (body, content_type) = match rest.get(4) {
            Some(arg) if arg.starts_with('@') => (std::fs::read(&arg[1..]).expect("a body file"), "application/octet-stream"),
            Some(arg) => (arg.as_bytes().to_vec(), "application/json"),
            None => (vec![], ""),
        };
        let body = body.as_slice();
        match node::api::handle(std::path::Path::new(&state), method, path, query, body, content_type) {
            Ok((status, _, data)) => {
                println!("{status} {}", String::from_utf8_lossy(&data));
                if status >= 400 { std::process::exit(1) }
            }
            Err(e) => { eprintln!("{e:?}"); std::process::exit(1) }
        }
        return;
    }
    if rest.first().map(String::as_str) == Some("hold") {
        match rest.as_slice() {
            [_, sub] if sub == "status" => match node::hold::read_state_dir(std::path::Path::new(&state)) {
                Ok(status) => {
                    println!("{}", serde_json::to_string(&status).expect("json"));
                    return;
                }
                Err(e) => {
                    eprintln!("hold status: {e}");
                    std::process::exit(1);
                }
            },
            [_, sub] if sub == "acquire" => match node::hold::acquire_if_unheld(std::path::Path::new(&state)) {
                Ok(outcome) => {
                    println!("{}", serde_json::to_string(&outcome).expect("json"));
                    return;
                }
                Err(e) => {
                    eprintln!("hold acquire: {e}");
                    std::process::exit(1);
                }
            },
            [_, sub, token] if sub == "release-if" => {
                match node::hold::release_if_unchanged(std::path::Path::new(&state), token) {
                    Ok(outcome) => {
                        println!("{}", serde_json::to_string(&outcome).expect("json"));
                        return;
                    }
                    Err(e) => {
                        eprintln!("hold release-if: {e}");
                        std::process::exit(1);
                    }
                }
            }
            _ => (),
        }
    }
    let simple = match rest.as_slice() {
        [action, toggle] if action == "hold" && matches!(toggle.as_str(), "on" | "off") =>
            Some(serde_json::json!({"enabled": toggle == "on"})),
        [action, name] if matches!(action.as_str(),
            "get" | "resume" | "prepare" | "events" | "operations" | "summary" |
            "project" | "inspect" | "restart-harness" |
            "authority-reconcile" | "losses" | "run-next") && !name.starts_with('{') =>
            Some(serde_json::json!({"name": name})),
        [action, name] if action == "stop" && !name.starts_with('{') =>
            Some(serde_json::json!({"name": name, "reason": "requested"})),
        _ => None,
    };
    let payload = if simple.is_some() { simple } else { match rest.get(1) {
        Some(text) => {
            Some(driver::doc::loads(text).unwrap_or_else(|e| { eprintln!("payload: {e}"); std::process::exit(2) }))
        }
        None => None,
    } };
    let env = node::env::NodeEnv::open(&state).unwrap_or_else(|e| { eprintln!("{}: {}", e.class, e.text); std::process::exit(1) });
    let c = node::env::controller(env);
    match node::env::command(&c, &action, payload.as_ref(), Some("local")) {
        Ok(result) => println!("{}", driver::doc::try_dumps(&result).unwrap_or_else(|e| format!("{e:?}"))),
        Err(e) => {
            let code = command_failure(e, |result| reply(driver::doc::try_dumps(&result)), |message| eprintln!("{message}"));
            std::process::exit(code);
        }
    }
}

fn command_failure(
    failure: controller::effects::FleetError,
    result: impl FnOnce(controller::Value),
    mut diagnostic: impl FnMut(&str),
) -> i32 {
    let error = failure.error;
    if error.class == "FleetFailures" {
        if !failure.result.is_null() {
            result(failure.result);
        }
        if let Some(failures) = failure.failures.filter(|entries| !entries.is_empty()) {
            let what = error.attrs.get("what").and_then(|v| v.as_str()).unwrap_or("command failed");
            for (name, reason) in &failures {
                let reason = reason.as_str().map_or_else(|| reason.to_string(), Into::into);
                diagnostic(&format!("multiplet node: {what}: fleet {name}: {reason}"));
            }
        } else {
            diagnostic(&error.text);
        }
        return 3;
    }
    diagnostic(&format!("{}: {}", error.class, error.text));
    match error.class.as_str() {
        "NotAuthority" | "ResumeNotAuthority" => 2,
        "SignalInterrupt" => 130,
        _ if error.is_control() || error.is_value() => 2,
        _ => 1,
    }
}

#[cfg(test)]
#[test]
fn prints_partial_results_and_fleet_failures_with_exit_3() {
    let mut failures = serde_json::Map::new();
    failures.insert("fleet-a".into(), "disk full".into());
    failures.insert("fleet-b".into(), serde_json::json!({"code": 1}));
    let failure = controller::fleet_failure(
        "maintenance",
        failures,
        serde_json::json!({"queue_hold": true}),
    );
    let mut output = None;
    let mut messages = Vec::new();
    let code = command_failure(failure, |value| output = Some(value), |line| messages.push(line.to_owned()));
    assert_eq!(code, 3);
    assert_eq!(output.unwrap()["queue_hold"], true);
    assert_eq!(messages, ["multiplet node: maintenance: fleet fleet-a: disk full", r#"multiplet node: maintenance: fleet fleet-b: {"code":1}"#]);
}

fn usage() -> ! {
    eprintln!("usage: multiplet-node --state DIR init --platform FILE");
    eprintln!("usage: multiplet-node --state DIR join CONTROL_URL TOKEN [--key FILE]");
    eprintln!("       multiplet-node --state DIR unlink");
    std::process::exit(2);
}

/// Locate the node's control directory from the installed binary layout
/// (`<root>/app/bin/multiplet-node` or `<root>/releases/<ver>/bin/multiplet-node`)
/// when `multiplet config` is invoked without `--state` or `FLEET_STATE`.
fn default_config_state() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    default_config_state_from(&exe)
}

fn default_config_state_from(exe: &std::path::Path) -> Option<String> {
    let bin_dir = exe.parent()?;
    for ancestor in bin_dir.ancestors().skip(1).take(3) {
        let candidate = ancestor.join("control");
        if candidate.is_dir() && (candidate.join("config.db").exists() || candidate.join("platform.json").exists() || candidate.join("projects").is_dir()) {
            return Some(candidate.to_string_lossy().into_owned());
        }
    }
    None
}

#[test]
fn default_config_state_finds_installed_release_layout() {
    let root = tempfile::tempdir().unwrap();
    let control = root.path().join("control");
    std::fs::create_dir_all(control.join("projects")).unwrap();
    let app_bin = root.path().join("app/bin/multiplet-node");
    let rel_bin = root.path().join("releases/20261126/bin/multiplet-node");
    assert_eq!(default_config_state_from(&app_bin), Some(control.to_string_lossy().into_owned()));
    assert_eq!(default_config_state_from(&rel_bin), Some(control.to_string_lossy().into_owned()));
    let unrelated = tempfile::tempdir().unwrap();
    assert_eq!(default_config_state_from(&unrelated.path().join("target/debug/multiplet-node")), None);
}

/// A command's JSON on stdout, or its error on stderr (exit 1).
fn reply<E: std::fmt::Display>(out: Result<String, E>) {
    use std::io::Write;
    match out {
        Ok(text) => {
            if let Err(error) = writeln!(std::io::stdout().lock(), "{text}") {
                if error.kind() != std::io::ErrorKind::BrokenPipe {
                    eprintln!("{error}");
                    std::process::exit(1);
                }
            }
        }
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(1);
        }
    }
}
