//! Native hosted profiles: anthropic and responses bindings, prices, admission.
mod common;
mod profiles_support;

use harness::doc::{NodeConfig, ResolvedModel};
use harness::modelbackend;
use profiles_support::{anthropic_profile, assert_raises_regex, cap, chat_profile, chmod, j, node_config, responses_profile, without, Env, SECRET};
use serde_json::{json, Value};

fn tokenizer() -> NodeConfig { node_config(&json!({"tokenizer": "t.json"})) }
fn anthropic(env: &Env) -> Value { anthropic_profile(&env.key, &json!({})) }
fn responses(env: &Env) -> Value { responses_profile(&env.key, &json!({})) }

fn responses_current(env: &Env, changes: &Value) -> Value {
    let profile = responses_profile(&env.key, changes);
    if changes.get("retries").is_some() { profile } else { without(&profile, "retries") }
}

fn as_model(value: &Value) -> ResolvedModel {
    serde_json::from_value(value.clone()).unwrap_or_else(|error| panic!("{error}: {value}"))
}

fn model_value(profile: &Value) -> Value {
    serde_json::to_value(crate::common::resolve_model(profile).unwrap()).unwrap()
}

const ROUTER_3: &str = r#"{"url": "https://gw.test", "model": "m", "admission": 3}"#;
const ROUTER_5: &str = r#"{"url": "https://gw.test", "model": "m", "admission": 5}"#;

mod resolve_anthropic_tests {
    use super::*;
    use common::sibling;

    fn expected(env: &Env) -> ResolvedModel {
        let mut value = j(r#"{
            "kind": "anthropic", "url": "https://api.anthropic.com", "model": "claude-sonnet-4-5",
            "key_name": "OPENROUTER_API_KEY",
            "headers": {"anthropic-beta": "extended-thinking-example"},
            "provider_options": {"thinking": {"type": "adaptive", "block_binding": {"prefix_mismatch_behavior": "drop_block"}},
                                 "output_config": {"effort": "high"}},
            "cache_ttl": "5m",
            "retry": {"for_s": 7}
        }"#);
        value["key_file"] = Value::String(env.key.clone());
        as_model(&value)
    }

    const GATEWAY: &str = r#"{"url": "https://gateway.test/anthropic", "retries": 5}"#;

    #[test]
    fn test_profile_resolves_to_the_stock_anthropic_binding_at_the_public_api() {
        let env = Env::anthropic();
        let model = crate::common::resolve_model(&anthropic(&env)).unwrap();
        assert_eq!(model, expected(&env));
        assert!(!modelbackend::is_sglang(&model));
        assert!(sibling::endpoint_root(&node_config(&json!({"hostRoot": "/tmp"})), &model).unwrap().is_none());
        let raw = modelbackend::parse_profile(&anthropic(&env)).unwrap();
        assert_eq!(modelbackend::display_name(&raw).unwrap(), "claude-sonnet-4-5");
        let e = assert_raises_regex(crate::common::resolve_model(&anthropic_profile(&env.key, &j(GATEWAY))), "does not accept field\\(s\\) retries");
        assert!(e.message.contains("anthropic"), "{e}");
    }

    #[test]
    fn test_invalid_values_are_rejected() {
        let env = Env::anthropic();
        let secret = format!(r#"{{"headers": {{"x-api-key": "{SECRET}"}}}}"#);
        for (change, message) in [
            (secret.as_str(), "cannot set Authorization"),
            (r#"{"headers": {"anthropic-version": "2024-01-01"}}"#, "Anthropic-Version"),
            (r#"{"headers": {"X-Title": "a\r\nX-Injected: 1"}}"#, "control characters"),
            (r#"{"headers": {"X-Title": "a", "x-title": "b"}}"#, "one header twice"),
            (r#"{"cache_ttl": "10m"}"#, "cache_ttl"),
            (r#"{"retries": -1}"#, "retries"),
            (r#"{"url": "https://api.anthropic.com/v1/messages"}"#, "omit the /v1/messages"),
            (r#"{"name": "display"}"#, "does not accept field\\(s\\) name"),
            (r#"{"sessions": true}"#, "does not accept field\\(s\\) sessions"),
            (r#"{"kind": "chat"}"#, "uses kind anthropic"),
        ] {
            println!("change={change}");
            assert_raises_regex(crate::common::resolve_model(&anthropic_profile(&env.key, &j(change))), message);
        }
        for key in ["model", "key_file"] {
            println!("missing={key}");
            let profile = without(&anthropic(&env), key);
            assert_raises_regex(crate::common::resolve_model(&profile), key);
        }
    }

    #[test]
    fn test_messages_template_is_implied_and_required() {
        let env = Env::anthropic();
        let settings = modelbackend::harness_settings(&anthropic(&env), &tokenizer()).unwrap();
        assert_eq!(settings.template, "messages");
        assert_eq!(settings.max_new, 16000);
        assert_raises_regex(modelbackend::harness_settings(&anthropic_profile(&env.key, &json!({"template": "glm53"})), &tokenizer()),
                            "renders only template messages");
    }
}

mod anthropic_binding_generation_tests {
    use super::*;

    #[test]
    fn test_configure_writes_the_binding_without_the_secret() {
        let env = Env::anthropic();
        let applied = env.configure(&env.platform(&[("claude", anthropic(&env))]), "claude").unwrap();
        let mut model = crate::common::resolve_model(&anthropic(&env)).unwrap();
        model.template = Some("messages".into());
        model.context = Some(1_000_000);
        assert_eq!(applied.model, model);
        for agent in &applied.agents {
            assert_eq!(agent.max_new, Some(16000));
        }
        assert_eq!(applied.model_inflight, 2);
        let text = env.written_text("affordance.json");
        assert!(!text.contains(SECRET));
        assert_eq!(env.written("affordance.json")["model"]["kind"], json!("anthropic"));
    }

    #[test]
    fn test_admission_keeps_providers_and_models_apart() {
        let env = Env::anthropic();
        let config = env.platform(&[
            ("claude", anthropic_profile(&env.key, &json!({"admission": 3}))),
            ("haiku", anthropic_profile(&env.key, &json!({"model": "claude-haiku-4-5", "admission": 5}))),
            ("openrouter", chat_profile(&env.key, &json!({})))]);
        for (name, initial) in [("claude", 3), ("haiku", 5)] {
            let model = model_value(&config["models"][name]);
            assert_eq!(cap(&config, Some(&model)).unwrap(), initial);
        }
    }

    #[test]
    fn test_anthropic_needs_a_runtime_with_the_binding() {
        let env = Env::with(&profiles_support::all_but("model_anthropic_messages"));
        assert_raises_regex(env.configure(&env.platform(&[("claude", anthropic(&env))]), "claude"), "missing the anthropic model binding");
        let env = Env::with(&profiles_support::all_but("model_provider_options"));
        assert_raises_regex(env.configure(&env.platform(&[("claude", anthropic(&env))]), "claude"), "missing provider options");
    }

    #[test]
    fn test_the_key_file_must_be_private() {
        let env = Env::anthropic();
        chmod(&env.key, 0o644);
        let model = crate::common::resolve_model(&anthropic(&env)).unwrap();
        let caught = assert_raises_regex(
            harness::harness::check_model_configuration(&env.runtime_config(), &model, false),
            "other users");
        assert!(!caught.message.contains(SECRET));
    }
}

mod resolve_responses_tests {
    use super::*;

    const INVALID: [(&str, &str); 9] = [
        (r#"{"url": "https://api.openai.com/v1/responses"}"#, "omit the /responses"),
        (r#"{"strict_tools": "yes"}"#, "expected a boolean"),
        (r#"{"cache_ttl": "5m"}"#, "does not accept field\\(s\\) cache_ttl"),
        (r#"{"retries": true}"#, "retries"),
        (r#"{"headers": {"Authorization": "Bearer x"}}"#, "cannot set Authorization"),
        (r#"{"prices": {"input": 1}}"#, "need input and output"),
        (r#"{"prices": {"input": 1, "output": 2, "cached": 0.1}}"#, "prices take"),
        (r#"{"prices": {"input": -1, "output": 2}}"#, "nonnegative"),
        (r#"{"prices": {"input": 1, "output": 2, "longContext": {"input": 2}}}"#, "needs above"),
    ];

    fn both(profile: &Value) -> harness::errors::Result<()> {
        crate::common::resolve_model(profile)?;
        modelbackend::harness_settings(profile, &tokenizer())?;
        Ok(())
    }

    #[test]
    fn test_profile_resolves_to_the_stock_responses_binding_at_the_public_api() {
        let env = Env::anthropic();
        let legacy = crate::common::resolve_model(&responses(&env)).unwrap_err();
        assert!(legacy.message.contains("does not accept field(s) retries"));
        let profile = responses_current(&env, &json!({}));
        let model = crate::common::resolve_model(&profile).unwrap();
        let mut expected = j(r#"{
            "kind": "responses", "url": "https://api.openai.com/v1", "model": "gpt-4.1",
            "key_name": "OPENROUTER_API_KEY", "retry": {"for_s": 7}
        }"#);
        expected["key_file"] = Value::String(env.key.clone());
        expected["provider_options"] = profile["provider_options"].clone();
        assert_eq!(model, as_model(&expected));
        let raw = modelbackend::parse_profile(&profile).unwrap();
        assert_eq!(modelbackend::display_name(&raw).unwrap(), "gpt-4.1");
        let strict = crate::common::resolve_model(&responses_current(&env, &json!({"strict_tools": true}))).unwrap();
        assert_eq!(strict.strict_tools, Some(true));
    }

    #[test]
    fn test_invalid_values_are_rejected() {
        let env = Env::anthropic();
        for (change, error) in INVALID {
            assert_raises_regex(both(&responses_current(&env, &j(change))), error);
        }
    }

    #[test]
    fn test_configure_records_prices_for_observation_only() {
        let env = Env::anthropic();
        let profile = responses_current(&env, &json!({}));
        let applied = env.configure(&env.platform(&[("gpt", profile.clone())]), "gpt").unwrap();
        assert_eq!(applied.model.kind, "responses");
        assert!(serde_json::to_value(&applied.model).unwrap().get("prices").is_none());
        let record = env.written("models.json");
        let gpt = &record["profiles"]["gpt"];
        assert_eq!(gpt["prices"], profile["prices"]);
        assert_eq!(gpt["backend"], json!("responses"));
        assert!(!env.written_text("models.json").contains(SECRET));
        assert_eq!(applied.model.key_file.as_deref(), Some(env.key.as_str()));
        assert_eq!(applied.model.key_name.as_deref(), Some("OPENROUTER_API_KEY"));
    }

    #[test]
    fn test_responses_needs_a_runtime_with_the_binding() {
        let env = Env::with(&profiles_support::all_but("model_openai_responses"));
        let config = env.platform(&[("gpt", responses_current(&env, &json!({})))]);
        assert_raises_regex(env.configure(&config, "gpt"), "missing the responses model binding");
        assert!(!env.work.path().join("fleet/runtime/affordance.json").exists());
        env.configure(&env.platform(&[("claude", anthropic(&env))]), "claude").unwrap();
    }

    #[test]
    fn test_one_router_url_keeps_kinds_apart_in_admission() {
        let env = Env::anthropic();
        let config = env.platform(&[
            ("claude", anthropic_profile(&env.key, &j(ROUTER_3))),
            ("gpt", responses_current(&env, &j(ROUTER_5))),
        ]);
        for (name, size) in [("claude", 3), ("gpt", 5)] {
            let model = model_value(&config["models"][name]);
            assert_eq!(cap(&config, Some(&model)).unwrap(), size);
        }
    }
}

mod runtime_feature_tests {
    use super::*;
    use harness::runtime_inputs;
    use sha2::{Digest, Sha256};

    #[test]
    fn test_features_come_from_the_matching_build_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let binary = tmp.path().join("agents");
        std::fs::write(&binary, b"binary").unwrap();
        let sidecar = binary.with_file_name("agents.build.json");
        let config = node_config(&json!({"harnessBinary": binary.to_str().unwrap()}));
        let features = ["model_provider_options", "model_anthropic_messages", "model_openai_responses"];
        let digest: String = Sha256::digest(b"binary").iter().map(|b| format!("{b:02x}")).collect();
        let record = |sha: &str| serde_json::to_string(&json!({"binary_sha256": sha, "vendor": {"runtime_features": features}})).unwrap();
        std::fs::write(&sidecar, record(&digest)).unwrap();
        assert!(runtime_inputs::supports_feature(&config, "model_anthropic_messages").unwrap());
        assert!(runtime_inputs::supports_feature(&config, "model_openai_responses").unwrap());
        assert!(runtime_inputs::supports_provider_options(&config).unwrap());
        std::fs::write(&sidecar, record(&"0".repeat(64))).unwrap();
        assert!(!runtime_inputs::supports_feature(&config, "model_anthropic_messages").unwrap());
        assert_eq!(runtime_inputs::runtime_features(&NodeConfig::default()).unwrap(), Vec::<String>::new());
    }
}
