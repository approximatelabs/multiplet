use hostbase::doc::{DocMapExt as _, DocExt as _};
use hostbase::records::rebind_notice;
use nodecore::{
    apps,
    doc, JsonMap, Error, Value, Result,
};

fn error(e: harness::errors::Error) -> Error {
    Error::new(harness::errors::public_class(&e), e.message.clone())
}
fn node_value(value: &impl serde::Serialize) -> Value {
    serde_json::to_value(value).unwrap()
}

/// The installed app registry (harness::apps::registry).
fn registry(cfg: &Value) -> Result<Value> {
    let config: harness::doc::NodeConfig = serde_json::from_value(cfg.clone()).unwrap();
    harness::apps::registry(&config).map(|apps| node_value(&apps)).map_err(error)
}

#[test]
fn test_rebind_notice_format() {
    assert_eq!(
        rebind_notice(&"worker-0001".into()),
        "Your home VM is now 'worker-0001'. Files were not moved. Check your workspace."
    );
}

#[test]
fn test_session_is_always_offered() {
    let minimal = registry(&doc::loads(r#"{"appView":"s.tsx"}"#).unwrap()).unwrap();
    assert_eq!(minimal.item("session").unwrap().item("view").unwrap().as_str(), Some("s.tsx"));

    let cfg = doc::loads(r#"{"appView":"/app/views/agents/session.tsx","apps":{"reviewer":{"view":"/app/views/reviewer.tsx","machine":"none","description":"Reads."},"builder":{"view":"/app/views/builder.tsx","entry":"Builder","machine":"required"}}}"#).unwrap();
    let advertised = apps::advertised(registry(&cfg).unwrap()).unwrap();
    let names: Vec<&str> = advertised
        .as_list()
        .unwrap()
        .iter()
        .map(|app| app.item("name").unwrap().as_str().unwrap())
        .collect();
    assert_eq!(names, ["builder", "reviewer", "session"]);
    for app in advertised.as_list().unwrap() {
        assert_eq!(app.as_dict().unwrap().len(), 3);
        for key in ["name", "description", "machine"] {
            app.item(key).unwrap();
        }
    }

    for input in [doc::loads(r#"{"capabilities":[]}"#).unwrap(), Value::Null] {
        let offered = apps::offered(&input);
        assert_eq!(offered.as_dict().unwrap().len(), 1);
        offered.item("session").unwrap();
    }
}

#[test]
fn test_platform_apps_are_checked() {
    for (apps, message) in [
        (r#"{"session":{"view":"x.tsx"}}"#, "not be session"),
        (r#"{"Bad":{"view":"x.tsx"}}"#, "must match"),
        (r#"{"a":{}}"#, "view must be"),
        (r#"{"a":{"view":"x.tsx","machine":"maybe"}}"#, "machine must be one of"),
        (r#"{"a":{"view":"x.tsx","props":{}}}"#, "allowed fields"),
    ] {
        let cfg = JsonMap::from_pairs(vec![
            ("appView", "s.tsx".into()),
            ("apps", doc::loads(apps).unwrap()),
        ]);
        let err = registry(&cfg.into()).unwrap_err();
        assert_eq!(err.class, "ControlError");
        assert!(err.to_string().contains(message));
    }
}

/// The apps a driver advertises in its receipt, as bytes; the apps a node offers from a
/// receipt; and the refusals of an agent's app.
#[test]
fn advertised_offered_and_checked_apps() {
    use serde_json::json;
    let cfg = json!({"appView": "/v/session.tsx", "apps": {"reviewer": {"view": "/v/r.tsx", "machine": "none", "description": "Reads."}, "builder": {"view": "/v/b.tsx", "entry": "B", "machine": "required"}}});
    let advertised = apps::advertised(registry(&cfg).unwrap()).unwrap();
    assert_eq!(doc::dumps(&advertised), r#"[{"name": "builder", "machine": "required", "description": ""}, {"name": "reviewer", "machine": "none", "description": "Reads."}, {"name": "session", "machine": "optional", "description": "Long-session agent: notes, todo, branches and messaging; a shell on its home VM when it has one (an agent without a VM has no shell)."}]"#);
    let receipt = json!({"apps": [{"name": "x", "machine": "none", "description": null, "extra": 1}, 5, {"name": 3}, {"machine": "none"}, {"description": "d", "name": "y"}], "v": 1});
    assert_eq!(doc::dumps(&apps::offered(&receipt)), r#"{"x": {"name": "x", "machine": "none", "description": null, "extra": 1}, "y": {"description": "d", "name": "y"}}"#);
    for receipt in [json!(null), json!({}), json!({"apps": {}}), json!([1])] {
        assert_eq!(doc::dumps(&apps::offered(&receipt)), r#"{"session": {"name": "session", "machine": "optional", "description": "Long-session agent: notes, todo, branches and messaging; a shell on its home VM when it has one (an agent without a VM has no shell)."}}"#, "{receipt}");
    }
    let offered = apps::offered(&json!({"apps": [apps::SESSION.clone(), {"name": "solo", "machine": "none"}, {"name": "vm", "machine": "required"}, {"name": "any"}]}));
    let agent = |id: &str, app: &str, vm: serde_json::Value| json!({"id": id, "app": app, "vm": vm});
    let cases = [
        json!({"agents": [agent("a", "session", json!(null)), agent("b", "solo", json!(null)), agent("c", "vm", json!("m")), agent("d", "any", json!("m"))]}),
        json!({"agents": [agent("a", "nope", json!(null))]}),
        json!({"agents": [agent("a", "solo", json!("m"))]}),
        json!({"agents": [agent("a", "vm", json!(null))]}),
        json!({"agents": [], "apps": {"ghost": {"config": {}}}}),
        json!({"agents": "x"}),
    ];
    let expected = ["ok", "Unsupported agent a: app 'nope' is not offered by this node (offers: any, session, solo, vm)", "ControlError agent a: app solo runs without a VM; bind it to vm: null", "ControlError agent a: app vm needs a home VM", "ok", "ok"];
    for (spec, expected) in cases.into_iter().zip(expected) {
        let got: String = match apps::check(&spec, &offered) { Ok(()) => "ok".into(), Err(e) => format!("{} {e}", e.class) };
        assert_eq!(got, expected, "{spec}");
    }
}
