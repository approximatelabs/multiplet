use kernel::{Kind, Result};
use nodecore::model_endpoints as m;
use serde_json::{json, Value};
use std::path::Path;

fn lowered(groups: Value) -> multiplet_spec::Result<Value> {
    use multiplet_spec::{fleet, v1};
    let doc = json!({"apiVersion":"fleet/v1","kind":"Fleet","metadata":{"name":"t"},"spec":{"command":"x","agents":groups}});
    let (out, _) = v1::lower(&doc)?;
    Ok(fleet::normalize(&out, false)?["spec"].clone())
}

fn spec(model: Value) -> Value {
    let groups = json!([{"name":"a","count":2,"model":model}]);
    lowered(groups).unwrap()
}

fn base(root: &Path) -> Value {
    json!({"hostRoot": root.join("host"), "controlRoot": root, "models": {"local": {"mode": "local-sglang"}}})
}

fn allow(conf: &mut Value, cidr: &str) {
    conf["modelEndpoints"] = json!({"allow": [cidr]});
}

/// The profile of the spec's one endpoint in a merged config.
fn profile<'a>(config: &'a Value, input: &Value) -> &'a Value {
    let key = input["endpoints"].as_object().unwrap().keys().next().unwrap();
    &config["models"][key]
}

fn reply(body: &str, status: &str, location: &str) -> (String, std::thread::JoinHandle<String>) {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let url = format!(
        "http://127.0.0.1:{}/v1",
        listener.local_addr().unwrap().port()
    );
    let data = format!(
        "HTTP/1.0 {status}\r\nContent-Length: {}\r\n{location}\r\n{body}",
        body.len()
    );
    let handle = std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut r = BufReader::new(&s);
        let mut head = String::new();
        r.read_line(&mut head).unwrap();
        let mut line = String::new();
        loop {
            line.clear();
            if r.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                break;
            }
        }
        s.write_all(data.as_bytes()).unwrap();
        head.split_whitespace().nth(1).unwrap().into()
    });
    (url, handle)
}
#[test]
fn an_inline_endpoint_lowers_once_and_hybrid_groups_keep_their_profiles() {
    use multiplet_spec::{endpoints, fleet};
    let ep = json!({"url":"http://192.0.2.5:8001/v1","model":"m","context":131072});
    let input = lowered(json!([
        {"name":"a","count":2,"model":ep},
        {"name":"b","count":1,"model":"local"},
        {"name":"c","count":1,"model":ep}
    ]))
    .unwrap();
    let eps = input["endpoints"].as_object().unwrap();
    assert_eq!(eps.len(), 1);
    let name = Value::from(eps.keys().next().unwrap().as_str());
    assert!(endpoints::is_name(&name));
    let profiles = fleet::profiles_of(&input);
    assert_eq!(profiles.len(), 2);
    assert!(profiles.contains(&name));
    assert!(profiles.iter().any(|v| v == "local"));
}

#[test]
fn a_bad_endpoint_is_a_spec_error() {
    for ep in [
        json!({"url":"ftp://h/v1","model":"m"}),
        json!({"url":"http://u:p@h/v1","model":"m"}),
        json!({"url":"http://h/v1"}),
        json!({"url":"http://h/v1","model":"m","key":"x"}),
    ] {
        assert_eq!(
            lowered(json!([{"name":"a","count":2,"model":ep}]))
                .unwrap_err()
                .kind,
            "SpecError"
        )
    }
}


#[test]
fn a_fleet_without_endpoints_keeps_the_node_config() {
    let cfg = json!({"models": {}});
    let s = spec("local".into());
    assert!(s.get("endpoints").is_none());
    assert_eq!(m::merged(&cfg, s.as_object().unwrap(), None).unwrap(), cfg);
}

#[test]
fn the_window_comes_from_the_server_and_private_addresses_need_the_operator() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = base(tmp.path());
    let (url, h) = reply(r#"{"data":[{"id":"m","max_model_len":262144}]}"#, "200 OK", "");
    let s = spec(json!({"url": url, "model": "m"}));
    let e = m::merged(&cfg, s.as_object().unwrap(), None).unwrap_err();
    assert_eq!(e.kind, Kind::Control);
    assert!(e.to_string().contains("127.0.0.1 is not a public address"));
    allow(&mut cfg, "127.0.0.1/32");
    let merged = m::merged(&cfg, s.as_object().unwrap(), None).unwrap();
    let p = profile(&merged, &s);
    for (k, v) in [("mode", json!("openai-chat")), ("url", json!(url)), ("model", json!("m")), ("contextTokens", json!(262144)), ("maxNewTokens", json!(8192))] {
        assert_eq!(p[k], v, "{k}")
    }
    assert!(merged["models"].get("local").is_some());
    assert!(Path::new(p["key_file"].as_str().unwrap()).is_file());
    assert_eq!(h.join().unwrap(), "/v1/models")
}

#[test]
fn the_window_probe_follows_no_redirect() {
    let (inner, h) = reply(r#"{"data":[{"id":"m","max_model_len":31337}]}"#, "200 OK", "");
    let (outer, o) = reply("", "302 Found", &format!("Location: {inner}/models\r\n"));
    let window = |url: String| m::window(&url, "m", Some("127.0.0.1"));
    assert_eq!(window(outer), None);
    assert_eq!(o.join().unwrap(), "/v1/models");
    assert_eq!(window(inner), Some(31337));
    assert_eq!(h.join().unwrap(), "/v1/models")
}

#[test]
fn the_window_probe_connects_to_the_address_that_was_checked() {
    let (inner, h) = reply(r#"{"data":[{"id":"m","max_model_len":32768}]}"#, "200 OK", "");
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = base(tmp.path());
    allow(&mut cfg, "127.0.0.1/32");
    // A name, resolved here to the loopback address the probe then dials.
    let input = spec(json!({"url": inner.replace("127.0.0.1", "localhost"), "model": "m"}));
    let out = m::merged(&cfg, input.as_object().unwrap(), None).unwrap();
    assert_eq!(profile(&out, &input)["contextTokens"], 32768);
    assert_eq!(h.join().unwrap(), "/v1/models")
}

#[test]
fn a_server_without_a_window_needs_the_file_to_state_one() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = base(tmp.path());
    allow(&mut cfg, "192.0.2.0/24");
    let mut ep = json!({"url": "http://192.0.2.5:1/v1", "model": "m"});
    let err = m::merged(&cfg, spec(ep.clone()).as_object().unwrap(), None).unwrap_err();
    assert_eq!(err.kind, Kind::Control);
    assert!(err.to_string().contains("state it in the fleet file"));
    ep["context"] = 32768.into();
    let s = spec(ep);
    let out = m::merged(&cfg, s.as_object().unwrap(), None).unwrap();
    let p = profile(&out, &s);
    assert_eq!(p["contextTokens"], 32768);
    assert!(p["fold"]["c_hi"].as_i64().unwrap() < 32768 - p["maxNewTokens"].as_i64().unwrap())
}

#[test]
fn an_address_is_judged_by_where_it_really_goes() {
    for host in [
        "[::ffff:127.0.0.1]", "[::ffff:10.0.0.5]", "[::ffff:169.254.169.254]", "[::127.0.0.1]", "[::ffff:100.99.1.2]",
        "[64:ff9b::7f00:1]", "[64:ff9b::a00:1]", "[2002:7f00:1::]", "[2001:0:a00:1::]", "198.18.0.1", "192.0.0.8",
        "2130706433", "[fd00::1]", "[::1]", "0.0.0.0",
    ] {
        let e = m::check_address(&format!("http://{host}:8001/v1"), &[]).unwrap_err();
        assert_eq!(e.kind, Kind::Control);
        assert!(e.to_string().contains("is not a public address"), "{host}: {e}")
    }
    for (host, allow, want) in [
        ("93.184.216.34", vec![], "93.184.216.34"),
        ("[64:ff9b::5db8:d822]", vec![], "64:ff9b::5db8:d822"),
        ("[::ffff:127.0.0.1]", vec!["127.0.0.0/8".to_string()], "::ffff:127.0.0.1"),
    ] {
        assert_eq!(m::check_address(&format!("http://{host}/v1"), &allow).unwrap().as_deref(), Some(want));
    }
}

#[test]
fn a_refusal_names_the_url_as_written_never_what_its_host_resolves_to() {
    let url = "http://localhost:8001/v1";
    let e = m::check_address(url, &[]).unwrap_err();
    assert_eq!(e.kind, Kind::Control);
    assert!(e.to_string().contains("localhost is not a public address"));
    assert!(!e.to_string().contains("127.0.0.1"));
    // .invalid never resolves (RFC 6761).
    let url = "http://nowhere.invalid:8001/v1";
    let e = m::check_address(url, &[]).unwrap_err();
    assert_eq!(e.kind, Kind::Control);
    assert_eq!(e.to_string(), format!("model endpoint {url}: its host does not resolve"))
}

#[test]
fn endpoint_admission_is_one_dial_never_lowered_silently() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = base(tmp.path());
    allow(&mut cfg, "192.0.2.0/24");
    let admission = |s: &Value| -> Result<Value> {
        let profiles = m::profiles(s.as_object().unwrap(), &cfg, None)?;
        Ok(profiles.values().next().unwrap()["admission"].clone())
    };
    let endpoint = |admission: Option<u64>| {
        let mut ep = json!({"url": "http://192.0.2.5:8001/v1", "model": "m", "context": 131072});
        if let Some(a) = admission {
            ep["admission"] = a.into();
        }
        spec(ep)
    };

    // Default published max_endpoint_admission is 256; requesting 256 succeeds, 257 is refused.
    multiplet_config::set_thread(multiplet_config::config_with(json!({})));
    assert_eq!(m::published_limits()["max_endpoint_admission"], 256);
    assert_eq!(admission(&endpoint(Some(256))).unwrap(), 256);
    assert_eq!(admission(&endpoint(Some(257))).unwrap_err().kind, Kind::Control);

    // The operator's maxAdmission (limits.max_endpoint_admission) is at most 4096: a larger one
    // is refused at import. Omitted admission defaults to 64.
    let refused = multiplet_config::from_platform(&json!({"modelEndpoints": {"maxAdmission": 100000}})).1;
    assert!(refused.iter().any(|e| e.contains("max_endpoint_admission")), "{refused:?}");
    multiplet_config::set_thread(multiplet_config::config_with(json!({"limits.max_endpoint_admission": 4096})));
    assert_eq!(m::published_limits()["max_endpoint_admission"], 4096);
    assert_eq!(admission(&endpoint(None)).unwrap(), 64);
}

#[test]
fn endpoint_chat_format_and_tokenizer_reach_the_harness_settings() {
    let tmp = tempfile::tempdir().unwrap();
    let tokenizer = tmp.path().join("custom.json");
    std::fs::write(&tokenizer, "{}").unwrap();
    let mut cfg = base(tmp.path());
    cfg["tokenizer"] = json!(tmp.path().join("default.json"));
    allow(&mut cfg, "127.0.0.1/32");
    let input = spec(json!({"url": "https://127.0.0.1:9/v1", "model": "m", "context": 32768, "template": "messages", "tokenizer": "custom.json"}));
    let merged = m::merged(&cfg, input.as_object().unwrap(), None).unwrap();
    let model = profile(&merged, &input);
    assert_eq!(model["template"], "messages");
    let model = model.clone();
    let config: harness::doc::NodeConfig = serde_json::from_value(merged.clone()).unwrap();
    let settings = harness::modelbackend::harness_settings(&model, &config).unwrap();
    assert_eq!(settings.tokenizer.as_str(), tokenizer.to_str().unwrap());
    assert_eq!(settings.template, "messages");
}

#[test]
fn inline_endpoints_reject_unsupported_chat_formats() {
    for template in [
        json!("glm53"),
        json!(null),
        json!(1),
    ] {
        let endpoint =
            json!({"url":"https://models.test/v1","model":"m","template":template});
        let error =
            lowered(json!([{"name":"a","count":2,"model":endpoint}])).unwrap_err();
        assert_eq!(error.kind, "SpecError");
        assert!(
            error.message.contains(".template must be messages"),
            "{error}"
        );
    }
}

#[test]
fn hosted_responses_and_anthropic_endpoints_resolve_through_modelbackend() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = base(tmp.path());
    allow(&mut cfg, "127.0.0.1/32");

    // OpenAI Responses mode (with providerOptions & strictTools)
    let resp_input = spec(json!({
        "mode": "responses",
        "url": "https://127.0.0.1:9443/v1",
        "model": "gpt-4.1",
        "context": 200000,
        "providerOptions": {"reasoning": {"effort": "high"}},
        "strictTools": true
    }));
    let resp_merged = m::merged(&cfg, resp_input.as_object().unwrap(), None).unwrap();
    let resp_prof = profile(&resp_merged, &resp_input);
    assert_eq!(resp_prof["mode"], "responses");
    assert_eq!(resp_prof["strict_tools"], true);
    assert_eq!(resp_prof["provider_options"]["reasoning"]["effort"], "high");
    let raw_resp = harness::modelbackend::parse_profile(resp_prof).unwrap();
    let resolved_resp = harness::modelbackend::resolve(&raw_resp).unwrap();
    assert_eq!(resolved_resp.kind, "responses");
    assert_eq!(resolved_resp.strict_tools, Some(true));

    // Anthropic Messages mode (with cacheTtl & custom beta header)
    let anth_input = spec(json!({
        "mode": "anthropic",
        "url": "https://127.0.0.1:9444",
        "model": "claude-opus-4-6",
        "context": 200000,
        "cacheTtl": "1h",
        "headers": {"anthropic-beta": "extended-thinking-example"},
        "providerOptions": {"thinking": {"type": "adaptive"}}
    }));
    let anth_merged = m::merged(&cfg, anth_input.as_object().unwrap(), None).unwrap();
    let anth_prof = profile(&anth_merged, &anth_input);
    assert_eq!(anth_prof["mode"], "anthropic");
    assert_eq!(anth_prof["cache_ttl"], "1h");
    assert_eq!(anth_prof["headers"]["anthropic-beta"], "extended-thinking-example");
    let raw_anth = harness::modelbackend::parse_profile(anth_prof).unwrap();
    let resolved_anth = harness::modelbackend::resolve(&raw_anth).unwrap();
    assert_eq!(resolved_anth.kind, "anthropic");
    assert_eq!(resolved_anth.cache_ttl.as_deref(), Some("1h"));
}
