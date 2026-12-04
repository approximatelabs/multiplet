//! OpenAI-compatible chat profiles: validation, binding generation, credentials.
mod common;
mod profiles_support;

use common::sibling;
use harness::doc::{NodeConfig, ResolvedModel};
use harness::modelbackend;
use profiles_support::{assert_raises_control, assert_raises_regex, chat_profile, chmod, j, node_config, without, Env, SECRET};
use serde_json::{json, Value};

fn profile(env: &Env) -> Value { chat_profile(&env.key, &json!({})) }
fn tokenizer() -> NodeConfig { node_config(&json!({"tokenizer": "t.json"})) }

fn as_model(value: &Value) -> ResolvedModel {
    serde_json::from_value(value.clone()).unwrap_or_else(|error| panic!("{error}: {value}"))
}

fn expected(env: &Env) -> ResolvedModel {
    let mut value = j(r#"{
        "kind": "chat", "url": "https://openrouter.ai/api/v1", "model": "z-ai/glm-4.6",
        "key_name": "OPENROUTER_API_KEY", "request_timeout_s": 300,
        "sampling": {"temperature": 0.6, "top_p": 0.95},
        "provider_options": {"provider": {"order": ["z-ai"], "allow_fallbacks": false}},
        "retry": {"for_s": "forever"}
    }"#);
    value["key_file"] = Value::String(env.key.clone());
    as_model(&value)
}

fn check(env: &Env, path: &str) -> harness::errors::Result<()> {
    let model = crate::common::resolve_model(&chat_profile(path, &json!({}))).unwrap();
    harness::harness::check_model_configuration(&env.runtime_config(), &model, false)
}

mod resolve_chat_tests {
    use super::*;

    #[test]
    fn test_profile_resolves_to_the_stock_chat_binding() {
        let env = Env::chat();
        let model = crate::common::resolve_model(&profile(&env)).unwrap();
        assert_eq!(model, expected(&env));
        assert!(!modelbackend::is_sglang(&model));
        assert!(sibling::endpoint_root(&node_config(&json!({"hostRoot": "/tmp"})), &model).unwrap().is_none());
        let raw = modelbackend::parse_profile(&profile(&env)).unwrap();
        assert_eq!(modelbackend::display_name(&raw).unwrap(), "z-ai/glm-4.6");
    }

    #[test]
    fn test_non_secret_headers_pass_to_the_stock_binding() {
        let env = Env::chat();
        let headers = j(r#"{"HTTP-Referer": "https://multiplet.ai", "X-Title": "Multiplet"}"#);
        let model = crate::common::resolve_model(&chat_profile(&env.key, &json!({"headers": headers, "stream": true}))).unwrap();
        assert_eq!(model.headers.as_ref(), headers.as_object());
        assert_eq!(model.stream, Some(true));
    }

    #[test]
    fn test_local_vllm_openai_server_is_the_same_mode() {
        let env = Env::chat();
        let model = crate::common::resolve_model(&json!({
            "mode": "openai-chat", "url": "http://127.0.0.1:8000/v1", "model": "Qwen/Qwen3-32B",
            "key_file": env.key, "key_name": "VLLM_API_KEY",
        })).unwrap();
        assert_eq!(model.kind, "chat");
        assert_eq!(model.url.as_deref(), Some("http://127.0.0.1:8000/v1"));
    }

    #[test]
    fn test_required_fields() {
        let env = Env::chat();
        for key in ["url", "model", "key_file", "key_name"] {
            let profile = without(&profile(&env), key);
            assert_raises_regex(crate::common::resolve_model(&profile), key);
        }
    }

    #[test]
    fn test_invalid_values_are_rejected() {
        let env = Env::chat();
        let secret = format!(r#"{{"api_key": "{SECRET}"}}"#);
        for (change, message) in [
            (r#"{"headers": {"Authorization": "Bearer x"}}"#, "cannot set Authorization"),
            (r#"{"headers": {"bad name": "x"}}"#, "header names"),
            (r#"{"price_in": 0.0000006}"#, "does not accept field\\(s\\) price_in"),
            (r#"{"budget_usd": 25}"#, "does not accept field\\(s\\) budget_usd"),
            (r#"{"name": "display"}"#, "does not accept field\\(s\\) name"),
            (secret.as_str(), "does not accept field\\(s\\) api_key"),
            (r#"{"ranks": 2}"#, "does not accept field\\(s\\) ranks"),
            (r#"{"kind": "completions"}"#, "uses kind chat"),
            (r#"{"url": "ftp://host/v1"}"#, "http\\(s\\) base URL"),
            (r#"{"url": "https://user:pw@host/v1"}"#, "credentials, a query"),
            (r#"{"url": "https://host/v1?x=1"}"#, "credentials, a query"),
            (r#"{"url": "https://host/v1/chat/completions"}"#, "omit the /chat/completions"),
            (r#"{"model": " "}"#, "requires model"),
            (r#"{"request_timeout_s": 0}"#, "request_timeout_s"),
            (r#"{"key_file": "relative/key.env"}"#, "absolute path"),
            (r#"{"key_name": "has space"}"#, "key_name"),
            (r#"{"sampling": [1]}"#, "expected a map"),
            (r#"{"provider_options": "x"}"#, "expected a map"),
        ] {
            println!("change={change}");
            assert_raises_regex(crate::common::resolve_model(&chat_profile(&env.key, &j(change))), message);
        }
    }

    #[test]
    fn test_credentials_are_a_pair() {
        let env = Env::chat();
        let profile = without(&profile(&env), "key_name");
        assert_raises_regex(crate::common::resolve_model(&profile), "both key_file and key_name");
    }

    #[test]
    fn test_native_modes_reject_unknown_fields_too() {
        for profile in [r#"{"mode": "remote", "url": "http://h:1", "headers": {}}"#,
                        r#"{"url": "http://h:1", "model": "x"}"#,
                        r#"{"mode": "vllm", "url": "http://h:1", "name": "m", "budget_usd": 1}"#,
                        r#"{"mode": "mock", "url": "http://h:1"}"#,
                        r#"{"mode": "local-sglang", "url": "http://h:1", "kind": "chat"}"#] {
            println!("profile={profile}");
            assert_raises_control(crate::common::resolve_model(&j(profile)));
        }
    }
}

mod chat_harness_settings_tests {
    use super::*;

    #[test]
    fn test_chat_implies_the_messages_template() {
        let env = Env::chat();
        let settings = modelbackend::harness_settings(&profile(&env), &tokenizer()).unwrap();
        assert_eq!(settings.template, "messages");
        assert!(settings.template_options.is_empty());
        assert!(settings.props.is_empty());
        let explicit = modelbackend::harness_settings(&chat_profile(&env.key, &json!({"template": "messages"})), &tokenizer()).unwrap();
        assert_eq!(explicit, settings);
    }

    #[test]
    fn test_chat_rejects_native_templates_and_their_options() {
        let env = Env::chat();
        assert_raises_regex(modelbackend::harness_settings(&chat_profile(&env.key, &json!({"template": "glm53"})), &tokenizer()),
                            "renders only template messages");
        assert_raises_regex(
            modelbackend::harness_settings(&chat_profile(&env.key, &json!({"templateOptions": {"reasoning_effort": "high"}})), &tokenizer()),
            "templateOptions do not apply");
    }

    #[test]
    fn test_messages_template_needs_the_chat_mode() {
        for mode in ["vllm", "remote"] {
            println!("mode={mode}");
            let profile = json!({"mode": mode, "url": "http://h:1", "name": "m", "template": "messages"});
            assert_raises_regex(modelbackend::harness_settings(&profile, &tokenizer()), "hosted chat backend");
        }
    }

    #[test]
    fn test_chat_profiles_cannot_offer_lora_adapters() {
        let env = Env::chat();
        let raw = modelbackend::parse_profile(&chat_profile(&env.key, &json!({"adapters": {"a": "b"}}))).unwrap();
        assert_raises_regex(modelbackend::adapter_bindings(&raw, &[]), "named adapters require an SGLang");
    }
}

mod chat_binding_generation_tests {
    use super::*;

    #[test]
    fn test_configure_writes_the_binding_without_the_secret() {
        let env = Env::chat();
        let config = env.platform(&[("openrouter", profile(&env))]);
        let applied = env.configure(&config, "openrouter").unwrap();
        let mut model = crate::common::resolve_model(&profile(&env)).unwrap();
        model.template = Some("messages".into());
        model.context = Some(1_048_576);
        assert_eq!(applied.model, model);
        assert!(applied.models.is_empty());
        for agent in &applied.agents {
            assert!(agent.props.get("template").is_none());
            assert!(agent.props.get("images").is_none());
            assert_eq!(agent.max_new, Some(8192));
        }
        assert_eq!(applied.model_inflight, 2);
        let text = env.written_text("affordance.json");
        assert!(!text.contains(SECRET));
        assert!(!env.written_text("models.json").contains(SECRET));
        assert!(!env.written_text("bindings.json").contains(SECRET));
        assert!(text.contains(&env.key));
        assert_eq!(env.written("affordance.json")["model"]["key_name"], json!("OPENROUTER_API_KEY"));
        assert_eq!(env.written("affordance.json")["model"]["key_file"], json!(env.key));
    }

    #[test]
    fn test_the_default_glm_profile_is_unchanged_by_a_chat_profile() {
        let env = Env::chat();
        assert_eq!(env.configure(&env.platform(&[]), "default").unwrap(),
                   env.configure(&env.platform(&[("openrouter", profile(&env))]), "default").unwrap());
    }

    #[test]
    fn test_several_named_chat_endpoints_are_selected_by_profile() {
        let env = Env::chat();
        let config = env.platform(&[
            ("openrouter", profile(&env)),
            ("vllm_chat", chat_profile(&env.key, &j(r#"{"url": "http://127.0.0.1:8000/v1", "model": "Qwen/Qwen3-32B",
                                                         "key_name": "VLLM_API_KEY", "provider_options": {}}"#)))]);
        assert_eq!(env.configure(&config, "openrouter").unwrap().model.url.as_deref(), Some("https://openrouter.ai/api/v1"));
        assert_eq!(env.configure(&config, "vllm_chat").unwrap().model.model.as_deref(), Some("Qwen/Qwen3-32B"));
        assert_raises_regex(env.configure(&config, "missing"), "missing is not served by this node");
    }

    #[test]
    fn test_chat_needs_the_qualified_model_configuration_runtime() {
        let env = Env::new(); // a runtime without provider options
        assert_raises_regex(env.configure(&env.platform(&[("openrouter", profile(&env))]), "openrouter"), "missing provider options");
    }
}

mod credential_source_tests {
    use super::*;
    use std::os::fd::{AsRawFd, FromRawFd};

    #[test]
    fn test_private_key_files_are_accepted_without_being_read() {
        let env = Env::chat();
        chmod(&env.key, 0o640);
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        assert!(fd >= 0);
        let notify = unsafe { std::fs::File::from_raw_fd(fd) };
        let path = std::ffi::CString::new(env.key.as_str()).unwrap();
        assert!(unsafe { libc::inotify_add_watch(notify.as_raw_fd(), path.as_ptr(), libc::IN_OPEN | libc::IN_ACCESS) } >= 0);
        check(&env, &env.key).unwrap();
        let mut events = [0u8; 256];
        let error = std::io::Read::read(&mut &notify, &mut events).expect_err("the node opened or read the credential");
        assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
    }

    #[test]
    fn test_missing_world_readable_or_non_file_sources_are_rejected() {
        let env = Env::chat();
        assert_raises_regex(check(&env, &format!("{}.missing", env.key)), "unavailable");
        chmod(&env.key, 0o644);
        assert_raises_regex(check(&env, &env.key), "other users");
        assert_raises_regex(check(&env, env.tmp_name()), "regular file");
    }

    #[test]
    fn test_errors_never_contain_the_secret() {
        let env = Env::chat();
        chmod(&env.key, 0o604);
        let caught = assert_raises_control(check(&env, &env.key));
        assert!(!caught.message.contains(SECRET));
    }

    #[test]
    fn test_wire_api_key_is_delivered_only_in_authorization_header() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&stream);
            let mut lines = Vec::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
                lines.push(line);
            }
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{{}}").unwrap();
            lines
        });

        let url = format!("http://127.0.0.1:{port}/v1/models");
        let auth = format!("Bearer {SECRET}");
        let body = harness::http_client::http_get(&url, Some(&auth), 5.0).unwrap();
        assert_eq!(body, b"{}");

        let lines = server.join().unwrap();
        let request_line = &lines[0];
        assert!(request_line.starts_with("GET /v1/models HTTP/1.1"), "{request_line}");
        assert!(!request_line.contains(SECRET), "secret leaked into request line/query");
        assert!(
            lines.iter().skip(1).any(|h| h.eq_ignore_ascii_case(&format!("Authorization: Bearer {SECRET}\r\n"))),
            "missing Authorization header in {lines:?}"
        );
    }
}
