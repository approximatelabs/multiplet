mod common;
use harness::doc::{Fleet, NodeConfig};
use serde_json::Value;

fn parse<T: serde::de::DeserializeOwned>(text: &str) -> T {
    serde_json::from_str(text).unwrap()
}

#[test]
fn a_mock_fleet_is_configured() {
    let tmp = tempfile::tempdir().unwrap();
    let (host, _) = common::host(tmp.path());
    let spec: Fleet = parse(r#"{"model":{"profile":"default"},"command":"test","vms":[{"id":"home","vcpu":1,"memoryMiB":512}],"agents":[{"id":"a-0","vm":"home"}]}"#);
    let config: NodeConfig = parse(&format!(r#"{{"hostRoot":"{}","appView":"session.tsx","tokenizer":"example.json","maxNewTokens":2048,"models":{{"default":{{"mode":"mock","name":"example-model","admission":1024}}}}}}"#, tmp.path().join("host").display()));
    let addresses: Value = parse(r#"{"home":{"ip":"10.1.1.2"}}"#);
    let applied = harness::harness::configure(&host, tmp.path(), &spec, &serde_json::from_value(addresses.clone()).unwrap(), &config, None).unwrap();
    assert_eq!(applied.model.kind, "mock");
}

#[test]
fn an_inline_app_uses_the_installed_affordance_view_tree() {
    let state = tempfile::tempdir().unwrap();
    let views = state.path().join("views");
    std::fs::create_dir(&views).unwrap();
    std::fs::write(views.join("shared.tsx"), "export const shared = 1;").unwrap();
    let config: NodeConfig = serde_json::from_value(serde_json::json!({ "appView": views.join("session.tsx").display().to_string() })).unwrap();
    let app: harness::doc::InlineApp = serde_json::from_value(serde_json::json!({
        "code": "import { shared } from \"@affordance/shared.tsx\";\nexport const Main = shared;"
    })).unwrap();
    let path = harness::host::materialize(Some(state.path()), &app, &config).unwrap();
    let text = std::fs::read_to_string(path).unwrap();
    assert!(text.contains(&format!("from \"{}/shared.tsx\"", views.display())));
    assert!(text.ends_with("export const Main = shared;"));
}
