//! Session fold deployment inputs: summary props, context windows, launch commands.
mod common;
mod profiles_support;

use harness::doc::SummaryProps;
use harness::modelbackend;
use profiles_support::stock::{self, launch_argv};
use profiles_support::{j, node_config, over};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

fn text(path: &Path) -> String { path.to_str().unwrap().to_string() }

struct Session {
    _temp: tempfile::TempDir,
    _server: std::net::TcpListener,
    root: PathBuf,
    config: Value,
    argv: [Vec<String>; 2],
}

struct Run { seconds: i64, kind: &'static str, context: Option<i64>, extra_agents: Vec<Value> }
impl Default for Run {
    fn default() -> Run { Run { seconds: 6, kind: "chat", context: None, extra_agents: Vec::new() } }
}

fn run_session(props: &Value, run: Run) -> Session {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().to_path_buf();
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();
    let app = root.join("app.tsx");
    std::fs::write(&app, "import {SessionAgent} from \"SESSION\";\nexport function Main(props) { return SessionAgent(props); }\n"
        .replace("SESSION", &text(&stock::views().join("multiplet/session.tsx")))).unwrap();
    let mut model = json!({
        "kind": run.kind,
        "url": format!("http://127.0.0.1:{port}{}", if run.kind != "anthropic" { "/v1" } else { "" }),
        "model": "fake",
    });
    if run.kind != "chat" { model["retries"] = json!(0); }
    model["context"] = match run.context {
        Some(context) if context != 0 => json!(context),
        _ => json!("none"),
    };
    let counter_props = over(&j(r#"{"id": "counter", "task": "Print numbers.", "messaging": false,
                                    "channels": {"enabled": false, "join": []}, "template": "messages"}"#), props);
    let mut agents = vec![json!({"id": "counter", "max_new": 512, "props": counter_props})];
    agents.extend(run.extra_agents);
    let key = root.join("provider.env");
    std::fs::write(&key, "export FAKE_KEY=unused\n").unwrap();
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    model["key_file"] = json!(text(&key));
    model["key_name"] = json!("FAKE_KEY");
    let config = json!({
        "library": text(&stock::views()),
        "app": {"view": text(&app), "entry": "Main", "tokenizer": text(&stock::tokenizer())},
        "model": model,
        "machines": {"home": {"kind": "local", "home": text(&root)}},
        "agents": agents,
        "workers": 1,
        "dir": text(&root.join("agents")),
        "max_wall_s": run.seconds,
        "replay": "strict",
    });
    std::fs::write(root.join("deployment.json"), serde_json::to_string(&config).unwrap()).unwrap();
    let first = launch_argv(&root.join("deployment.json"));
    let mut resumed = launch_argv(&root.join("deployment.json"));
    resumed.push("--resume".into());
    if stock::run_command() {
        let run_file: Value = serde_json::from_str(&std::fs::read_to_string(root.join("deployment.run.json")).unwrap()).unwrap();
        let expected = common::escaped(&config);
        assert_eq!(run_file, expected);
        assert_eq!(first, vec![text(&stock::binary()), "run".to_string(), text(&root.join("deployment.run.json"))]);
    }
    Session { _temp: temp, _server: server, root, config, argv: [first, resumed] }
}

mod session_fold_tests {
    use super::*;

    fn one_summary_per_fold() -> Session {
        run_session(&j(r#"{"c_hi": 6000, "c_lo": 3000, "min_freed": 1500, "cooldown": 500}"#), Run { seconds: 4, ..Run::default() })
    }

    fn node_summary(mode: &str) -> SummaryProps {
        let config = node_config(&json!({"harnessSummary": {"maxNewTokens": 512}}));
        let profile = modelbackend::parse_profile(&json!({"mode": mode})).unwrap();
        harness::harness::summary_props(&config, Some(&profile)).unwrap()
    }

    fn native_hosted_profiles_fold(kind: &'static str) -> Session {
        let summary = node_summary(kind);
        let choice = if kind == "responses" { json!("none") } else { json!({"type": "none"}) };
        let mut sampling = harness::doc::Obj::new();
        sampling.insert("tool_choice".into(), choice);
        assert_eq!(summary, SummaryProps { max_new: 512, sampling });
        let mut props = j(r#"{"c_hi": 6000, "c_lo": 3000, "min_freed": 1500, "cooldown": 500}"#);
        props.as_object_mut().unwrap().insert("summary".into(), serde_json::to_value(&summary).unwrap());
        let session = run_session(&props, Run { seconds: 4, kind, ..Run::default() });
        assert_eq!(session.config["agents"][0]["props"]["summary"], serde_json::to_value(&summary).unwrap());
        session
    }

    #[test]
    fn test_native_hosted_profiles_fold_without_sampling_parameters() {
        for kind in ["responses", "anthropic"] {
            native_hosted_profiles_fold(kind);
        }
    }

    fn refused_summary() -> Session {
        run_session(&j(r#"{"c_hi": 6000, "c_lo": 3000, "min_freed": 1500, "cooldown": 3000}"#), Run { seconds: 4, kind: "responses", ..Run::default() })
    }

    fn summary_without_text() -> Session {
        run_session(&j(r#"{"c_hi": 6000, "c_lo": 3000, "min_freed": 1500, "cooldown": 3000}"#), Run { seconds: 4, kind: "responses", ..Run::default() })
    }

    fn root_file(name: &str, text: &str) -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(name);
        std::fs::write(&path, text).unwrap();
        (temp, path)
    }

    fn message_burst() -> (tempfile::TempDir, Session) {
        let literal = r##"export function Main({id}) {
  useEffect(() => {
    const run = async () => {
      for (let i = 0; i < 240; i++) {
        await harness.send("counter", {text: `burst ${i}: ` + "measured value ".repeat(140)});
      }
      harness.stop({sent: 240});
    };
    run().catch(e => harness.stop({test_error: e.message}));
  }, []);
  return <box>{id}</box>;
}"##;
        let (temp, sender) = root_file("sender.tsx", literal);
        let session = run_session(
            &j(r#"{"c_hi": 6000, "c_lo": 3000, "min_freed": 1500, "cooldown": 500, "limit": 12000}"#),
            Run { seconds: 12, context: Some(12512), extra_agents: vec![json!({
                "id": "sender", "model": null, "app": text(&sender), "entry": "Main", "props": {"id": "sender"},
            })], ..Run::default() });
        assert_eq!(session.config["model"]["context"], json!(12512));
        (temp, session)
    }

    fn provider_refuses_a_page() -> Session {
        let session = run_session(&j(r#"{"c_hi": 60000, "c_lo": 3000, "min_freed": 1500, "cooldown": 500}"#), Run { seconds: 12, ..Run::default() });
        assert_eq!(session.config["model"]["context"], json!("none"));
        session
    }

    fn refusal_while_a_summary_is_in_flight() -> Session {
        run_session(&j(r#"{"c_hi": 2000, "c_lo": 1000, "min_freed": 500, "cooldown": 200}"#), Run { seconds: 25, ..Run::default() })
    }

    fn finished_branch() -> Session {
        run_session(&j(r#"{"c_hi": 60000}"#), Run { seconds: 6, ..Run::default() })
    }

    #[test]
    fn every_fold_test_generates_its_deployment() {
        use std::os::unix::fs::PermissionsExt;
        let (_sender, burst) = message_burst();
        let sessions = [
            ("one_summary_per_fold", "chat", one_summary_per_fold()),
            ("native_hosted_profiles_fold responses", "responses", native_hosted_profiles_fold("responses")),
            ("native_hosted_profiles_fold anthropic", "anthropic", native_hosted_profiles_fold("anthropic")),
            ("refused_summary", "responses", refused_summary()),
            ("summary_without_text", "responses", summary_without_text()),
            ("message_burst", "chat", burst),
            ("provider_refuses_a_page", "chat", provider_refuses_a_page()),
            ("refusal_while_a_summary_is_in_flight", "chat", refusal_while_a_summary_is_in_flight()),
            ("finished_branch", "chat", finished_branch()),
        ];
        for (name, kind, session) in &sessions {
            let written: Value = serde_json::from_str(&std::fs::read_to_string(session.root.join("deployment.json")).unwrap()).unwrap();
            assert_eq!(written, session.config, "{name}");
            let model = &written["model"];
            assert_eq!(model["kind"].as_str(), Some(*kind), "{name}");
            assert_eq!(model["url"].as_str().unwrap().ends_with("/v1"), *kind != "anthropic", "{name}");
            assert_eq!(model.get("retries").is_some(), *kind != "chat", "{name}");
            assert_eq!(model["key_name"].as_str(), Some("FAKE_KEY"), "{name}");
            let key = std::fs::metadata(session.root.join("provider.env")).unwrap();
            assert_eq!(key.permissions().mode() & 0o777, 0o600, "{name}");
            assert_eq!(session.argv[0][0], text(&stock::binary()), "{name}");
            assert_eq!(session.argv[1][..session.argv[1].len() - 1], session.argv[0][..], "{name}");
            assert_eq!(session.argv[1].last().map(String::as_str), Some("--resume"), "{name}");
        }
    }
}
