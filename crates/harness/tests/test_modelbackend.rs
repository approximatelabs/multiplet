//! Model-backend seam: local-sglang, remote, vllm, mock, and retry policy.
mod common;
mod profiles_support;

use common::sibling;
use harness::doc::ResolvedModel;
use harness::modelbackend;
use profiles_support::{assert_raises_control, assert_raises_regex, except, fleet_of, j, node_config, over, Env};
use serde_json::{json, Value};

fn as_model(value: &Value) -> ResolvedModel {
    serde_json::from_value(value.clone()).unwrap_or_else(|error| panic!("{error}: {value}"))
}

fn expected(env: &Env, more: &str) -> ResolvedModel {
    as_model(&over(&except(env.current_profile(), &["name"]), &j(more)))
}

mod resolve_tests {
    use super::*;

    #[test]
    fn test_missing_mode_defaults_to_local_sglang() {
        let raw = modelbackend::parse_profile(&json!({"url": "http://x"})).unwrap();
        assert_eq!(modelbackend::mode_of(&raw), modelbackend::LOCAL_SGLANG);
    }

    #[test]
    fn test_local_sglang_keeps_endpoint_settings_and_strips_display_name() {
        let env = Env::new();
        let current = env.current_profile();
        let want = expected(&env, r#"{"retry": {"for_s": "forever"}}"#);
        assert_eq!(crate::common::resolve_model(current).unwrap(), want);
        let explicit = over(current, &json!({"mode": "local-sglang"}));
        let resolved = crate::common::resolve_model(&explicit).unwrap();
        assert_eq!(resolved, want);
        assert!(resolved.name.is_none());
        assert!(serde_json::to_value(&resolved).unwrap().get("mode").is_none());
    }

    #[test]
    fn test_remote_is_same_protocol_at_a_configurable_endpoint() {
        let resolved = crate::common::resolve_model(&json!({"mode": "remote", "name": "example-model", "url": "http://10.0.0.9:30000"})).unwrap();
        assert_eq!(resolved.kind, "sglang");
        assert_eq!(resolved.url.as_deref(), Some("http://10.0.0.9:30000"));
        assert!(resolved.name.is_none());
        assert!(serde_json::to_value(&resolved).unwrap().get("mode").is_none());
        assert!(modelbackend::is_sglang(&resolved));
    }

    #[test]
    fn test_sglang_modes_require_a_url() {
        for mode in ["local-sglang", "remote"] {
            assert_raises_regex(crate::common::resolve_model(&json!({"mode": mode, "name": "m"})), "requires a url");
        }
    }

    #[test]
    fn test_mock_needs_no_gpu_endpoint() {
        let resolved = crate::common::resolve_model(&json!({"mode": "mock", "name": "m"})).unwrap();
        assert_eq!(resolved.kind, modelbackend::MOCK_KIND);
        assert!(!modelbackend::is_sglang(&resolved));
    }

    #[test]
    fn test_unknown_mode_is_rejected() {
        assert_raises_regex(crate::common::resolve_model(&json!({"mode": "openai", "url": "http://x"})), "unknown model backend mode");
        assert_raises_control(crate::common::resolve_model(&json!("not-a-mapping")));
    }
}

mod admission_seam_tests {
    use super::*;

    #[test]
    fn test_only_managed_sglang_has_an_admission_endpoint() {
        let env = Env::new();
        let config = node_config(&json!({"hostRoot": "/tmp/does-not-matter"}));
        let root = |profile: &Value| sibling::endpoint_root(&config, &crate::common::resolve_model(profile).unwrap()).unwrap();
        assert!(root(env.current_profile()).is_some());
        assert!(root(&json!({"mode": "remote", "url": "http://r:1"})).is_some());
        assert!(root(&json!({"mode": "mock"})).is_none());
    }
}

mod harness_seam_tests {
    use super::*;

    fn configure(env: &Env, profile: &Value) -> ResolvedModel {
        let tmp = tempfile::tempdir().unwrap();
        let spec = fleet_of(&j(r#"{
            "model": {"profile": "default"},
            "command": "test",
            "vms": [{"id": "home", "vcpu": 1, "memoryMiB": 512}],
            "agents": [{"id": "a-0", "vm": "home"}]
        }"#));
        let mut config = j(r#"{
            "appView": "session.tsx",
            "tokenizer": "glm.json",
            "maxNewTokens": 2048,
            "models": {"default": null}
        }"#);
        config["models"]["default"] = profile.clone();
        harness::harness::configure(&env.host, tmp.path(), &spec, &serde_json::from_value(json!({"home": {"ip": "10.1.1.2"}})).unwrap(), &node_config(&config), None)
            .unwrap()
            .model
    }

    #[test]
    fn test_default_profile_keeps_serving_settings_without_display_metadata() {
        let env = Env::new();
        let want = expected(&env, r#"{
            "template": "deepseek_v41", "template_options": {"keep_replies": true},
            "retry": {"for_s": "forever"}
        }"#);
        assert_eq!(configure(&env, env.current_profile()), want);
        assert_eq!(configure(&env, &over(env.current_profile(), &json!({"mode": "local-sglang"}))), want);
    }

    #[test]
    fn test_mock_profile_selects_the_mock_backend() {
        let env = Env::new();
        let model = configure(&env, &json!({"mode": "mock", "name": "example-model"}));
        assert_eq!(model.kind, modelbackend::MOCK_KIND);
        assert!(serde_json::to_value(&model).unwrap().get("mode").is_none());
    }
}

mod vllm_mode_tests {
    use super::*;

    #[test]
    fn test_vllm_resolves_to_the_completions_binding_without_admission() {
        let model = crate::common::resolve_model(&j(r#"{"mode": "vllm", "url": "http://h:30002", "name": "dsv41", "ranks": 8,
                                                 "template": "deepseek_v41"}"#)).unwrap();
        assert_eq!(model, as_model(&j(r#"{"url": "http://h:30002", "name": "dsv41", "kind": "completions",
                                          "retry": {"for_s": "forever"}}"#)));
        assert!(!modelbackend::is_sglang(&model));
        assert!(sibling::endpoint_root(&node_config(&json!({"hostRoot": "/tmp"})), &model).unwrap().is_none());
    }

    #[test]
    fn test_vllm_needs_a_url_and_a_served_model_name() {
        for bad in [r#"{"mode": "vllm", "url": "http://h:30002"}"#, r#"{"mode": "vllm", "name": "dsv41"}"#] {
            assert_raises_control(crate::common::resolve_model(&j(bad)));
        }
    }
}

mod retry_policy_tests {
    use super::*;

    const BASE: &str = r#"{"mode": "anthropic", "model": "m", "key_file": "/k"}"#;
    const STATED: &str = r#"{"retry": {"for_s": 60, "refused": 1}}"#;

    #[test]
    fn test_a_hosted_api_gets_about_three_resends_unless_the_profile_says() {
        let base = j(BASE);
        assert_raises_regex(crate::common::resolve_model(&base), "both key_file and key_name");
        assert_raises_regex(crate::common::resolve_model(&over(&base, &j(STATED))), "both key_file and key_name");

        let paired = over(&base, &json!({"key_name": "K"}));
        let resolved = crate::common::resolve_model(&paired).unwrap();
        assert_eq!(resolved.retry.unwrap(), as_model(&json!({"kind": "x", "retry": {"for_s": 7}})).retry.unwrap());
        let stated = crate::common::resolve_model(&over(&paired, &j(STATED))).unwrap();
        assert_eq!(stated.retry.unwrap(), as_model(&json!({"kind": "x", "retry": {"for_s": 60, "refused": 1}})).retry.unwrap());
    }

    #[test]
    fn test_an_unknown_retry_field_or_the_old_count_is_refused() {
        assert_raises_control(crate::common::resolve_model(&json!({"url": "http://x", "retry": {"count": 3}})));
        assert_raises_control(crate::common::resolve_model(&json!({"url": "http://x", "retries": 3})));
    }
}
