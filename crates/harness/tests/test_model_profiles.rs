//! Per-profile tokenizer, template, maxNewTokens, summary, fold, and admission.
mod common;
mod profiles_support;

use common::sibling;
use harness::doc::{Affordance, DeployedAgent, ResolvedModel};
use harness::modelbackend;
use profiles_support::{assert_raises_regex, cap, deepseek, except, j, node_config, over, Env};
use serde_json::{json, Value};

fn as_model(value: &Value) -> ResolvedModel {
    serde_json::from_value(value.clone()).unwrap_or_else(|error| panic!("{error}: {value}"))
}

fn deepseek_with(change: &str) -> Value { over(&deepseek(), &j(change)) }
fn agents(applied: &Affordance) -> &[DeployedAgent] { &applied.agents }

fn client_of(profile: &Value, extra: &str) -> ResolvedModel {
    as_model(&over(&except(profile, &["name"]), &j(extra)))
}

mod profile_tests {
    use super::*;

    #[test]
    fn test_the_default_is_unchanged_by_a_second_profile() {
        let env = Env::new();
        let before = env.configure(&env.platform(&[]), "default").unwrap();
        let after = env.configure(&env.platform(&[("deepseek", deepseek())]), "default").unwrap();
        assert_eq!(before, after);
        let agent = &agents(&before)[0];
        assert!(agent.props.get("template").is_none());
        assert!(agent.props.get("template_options").is_none());
        assert_eq!(before.app.tokenizer, env.gpu_node()["tokenizer"].as_str().unwrap());
        assert_eq!(agent.max_new, env.gpu_node()["maxNewTokens"].as_i64());
        let want = client_of(env.current_profile(), r#"{
            "template": "deepseek_v41", "template_options": {"keep_replies": true},
            "retry": {"for_s": "forever"}
        }"#);
        assert_eq!(before.model, want);
    }

    #[test]
    fn test_deepseek_profile_brings_its_tokenizer_template_and_limits() {
        let env = Env::new();
        let ds = deepseek();
        let applied = env.configure(&env.platform(&[("deepseek", ds.clone())]), "deepseek").unwrap();
        let agent = &agents(&applied)[0];
        let model = &applied.model;
        assert_eq!(applied.app.tokenizer, ds["tokenizer"].as_str().unwrap());
        assert!(applied.app.view.ends_with("/views/multiplet/session.tsx"));
        let options = j(r#"{"keep_replies": true, "reasoning_effort": "high"}"#);
        assert_eq!(model.template.as_deref(), Some("deepseek_v41"));
        assert_eq!(model.template_options.clone().map(Value::Object), Some(options));
        assert!(agent.props.get("template").is_none());
        assert_eq!(agent.props.get("images"), Some(&Value::Bool(true)));
        assert_eq!(agent.max_new, Some(16384));
        let summary = j(r#"{"max_new": 8192, "sampling": {}}"#);
        assert_eq!(agent.props.get("summary"), Some(&summary));
        assert_eq!(model.url.as_deref(), Some("http://127.0.0.1:30001"));
        let sampling = j(r#"{"temperature": 1.0, "top_p": 1.0}"#);
        assert_eq!(model.sampling.clone().map(Value::Object), Some(sampling));
        let listed: Vec<&str> = env.inputs["harness_keys"].as_array().unwrap().iter().map(|item| item.as_str().unwrap()).collect();
        assert_eq!(modelbackend::HARNESS_KEYS.as_slice(), listed.as_slice());
        let client = serde_json::to_value(model).unwrap();
        for key in modelbackend::HARNESS_KEYS.iter().filter(|key| **key != "template") {
            assert!(client.get(*key).is_none(), "{key}");
        }
        assert_eq!(applied.model_inflight, 2.min(256));
    }

    #[test]
    fn test_side_by_side_profiles_get_separate_admission_endpoints_and_caps() {
        let env = Env::new();
        let config = env.platform(&[("deepseek", deepseek())]);
        let parsed = node_config(&config);
        let glm = crate::common::resolve_model(&config["models"]["default"]).unwrap();
        let ds = crate::common::resolve_model(&config["models"]["deepseek"]).unwrap();
        assert_ne!(sibling::endpoint_root(&parsed, &glm).unwrap(), sibling::endpoint_root(&parsed, &ds).unwrap());
        let glm_v = serde_json::to_value(&glm).unwrap();
        let ds_v = serde_json::to_value(&ds).unwrap();
        assert_eq!(cap(&config, Some(&glm_v)).unwrap(), env.gpu_node()["harnessAdmission"].as_i64().unwrap());
        assert_eq!(cap(&config, Some(&ds_v)).unwrap(), 256);
        let slashed = Value::String(format!("{}/", ds.url.as_deref().unwrap()));
        assert_eq!(cap(&config, Some(&slashed)).unwrap(), 256);
        assert_eq!(cap(&config, None).unwrap(), cap(&config, Some(&glm_v)).unwrap());
    }

    #[test]
    fn test_profiles_sharing_an_endpoint_must_share_a_cap() {
        let env = Env::new();
        let url = deepseek()["url"].clone();
        let config = env.platform(&[("a", deepseek_with(r#"{"admission": 300}"#)), ("b", deepseek_with(r#"{"admission": 400}"#))]);
        assert_raises_regex(cap(&config, Some(&url)), "one admission cap");
        let config = env.platform(&[("a", deepseek_with(r#"{"admission": 400}"#)),
                                    ("b", deepseek_with(r#"{"admission": 400}"#))]);
        assert_eq!(cap(&config, Some(&url)).unwrap(), 400);
        assert_raises_regex(cap(&env.platform(&[("x", deepseek_with(r#"{"admission": {"bogus": 1}}"#))]), Some(&url)),
                            "positive integer");
    }

    #[test]
    fn test_invalid_profile_settings_are_rejected() {
        let env = Env::new();
        for (change, message) in [
            (r#"{"template": "llama"}"#, "unknown model template"),
            (r#"{"templateOptions": ["reasoning_effort"]}"#, "expected a map"),
            (r#"{"maxNewTokens": 0}"#, "maxNewTokens must be a positive integer"),
            (r#"{"tokenizer": ""}"#, "tokenizer must be a path"),
            (r#"{"template": "messages"}"#, "hosted chat backend"),
            (r#"{"summary": {"top_k": 5}}"#, "unknown harnessSummary settings"),
            (r#"{"fold": {"c_mid": 1}}"#, r"models entry fold: unknown fields \['c_mid'\]"),
            (r#"{"fold": {"c_hi": 3000, "c_lo": 4000}}"#, r"c_lo \(4000\) must be below"),
            (r#"{"fold": {"keep_recent": 0}}"#, "keep_recent must be an integer from 1 to 64"),
            (r#"{"contextTokens": 16384}"#, "contextTokens must be an integer above maxNewTokens"),
            (r#"{"contextTokens": 131072, "fold": {"c_hi": 120000, "c_lo": 40000}}"#,
             r"c_hi \(120000\) must not exceed contextTokens - maxNewTokens \(114688\)"),
        ] {
            println!("change={change}");
            assert_raises_regex(env.configure(&env.platform(&[("deepseek", deepseek_with(change))]), "deepseek"), message);
        }
    }

    #[test]
    fn test_unknown_profile_is_a_control_error() {
        let env = Env::new();
        assert_raises_regex(env.configure(&env.platform(&[]), "deepseek"), "is not served by this node");
    }

    fn block() -> Value {
        j(r#"{
            "kind": "sglang", "name": "example-model", "url": "http://127.0.0.2:30001", "ranks": 8,
            "stream": false, "request_timeout_s": 5400, "stall_s": 5400,
            "sampling": {"temperature": 1.0, "top_p": 1.0},
            "tokenizer": "/data/multiplet/app/runtime/tokenizers/example-model.json",
            "template": "deepseek_v41", "templateOptions": {"reasoning_effort": "high"},
            "maxNewTokens": 16384, "summary": {"maxNewTokens": 12288, "temperature": 0.2},
            "admission": 4096,
            "fold": {"c_hi": 200000, "c_lo": 40000, "min_freed": 30000, "keep_recent": 3}
        }"#)
    }

    fn block_model() -> ResolvedModel {
        let mut dropped: Vec<&str> = modelbackend::HARNESS_KEYS.to_vec();
        dropped.push("name");
        as_model(&over(&except(&block(), &dropped), &j(r#"{
            "template": "deepseek_v41", "template_options": {"keep_replies": true, "reasoning_effort": "high"},
            "retry": {"for_s": "forever"}
        }"#)))
    }

    fn block_rest(env: &Env, config: &Value, applied: &Affordance) {
        let props = &agents(applied)[0].props;
        assert_eq!(
            (props["c_hi"].as_i64(), props["c_lo"].as_i64(), props["min_freed"].as_i64(), props["keep_recent"].as_i64()),
            (Some(200_000), Some(40_000), Some(30_000), Some(3))
        );
        assert!(props.get("cooldown").is_none());
        let model = serde_json::to_value(&applied.model).unwrap();
        assert_eq!(cap(config, Some(&model)).unwrap(), 4096);
        let url = &config["models"]["default"]["url"];
        assert_eq!(cap(config, Some(url)).unwrap(), env.gpu_node()["harnessAdmission"].as_i64().unwrap());
    }

    #[test]
    fn test_the_gpu_node_deepseek_block_configures() {
        let env = Env::new();
        let config = env.platform(&[("deepseek", block())]);
        let applied = env.configure(&config, "deepseek").unwrap();
        assert_eq!(applied.model, block_model());
        block_rest(&env, &config, &applied);
    }

    #[test]
    fn test_context_tokens_set_the_hard_prompt_ceiling() {
        let env = Env::new();
        let windowed = env.platform(&[("deepseek", deepseek_with(r#"{"contextTokens": 262144}"#))]);
        let applied = env.configure(&windowed, "deepseek").unwrap();
        let agent = &agents(&applied)[0];
        assert_eq!(agent.max_prompt, Some(262144 - 16384));
        let written = env.written("affordance.json");
        let model_agents: Vec<&Value> = written["instances"].as_array().unwrap().iter()
            .filter(|agent| agent["props"].get("n_agents").is_some()).collect();
        assert!(!model_agents.is_empty());
        let ceiling = json!(262144 - 16384);
        assert!(model_agents.iter().all(|agent| agent["max_prompt"] == ceiling));
        assert!(model_agents.iter().all(|agent| agent["props"]["limit"] == ceiling));
        assert_eq!(written["model"]["context"], json!(262144));
        let plain = env.configure(&env.platform(&[("deepseek", deepseek())]), "deepseek").unwrap();
        assert!(plain.model.context.is_none());
        assert!(agents(&plain)[0].props.get("limit").is_none());
        assert!(agents(&plain)[0].max_prompt.is_none());
        let (spec, addresses) = env.spec("spec_count2_fold", "deepseek");
        let tmp = tempfile::tempdir().unwrap();
        assert_raises_regex(harness::harness::configure(&env.host, tmp.path(), &spec, &serde_json::from_value(addresses.clone()).unwrap(), &node_config(&windowed), None),
                            r"fold c_hi \(250000\) must not exceed");
    }
}

mod image_tests {
    use super::*;

    #[test]
    fn test_a_new_deepseek_fleet_has_images_and_keeps_them_on_reconfigure() {
        let env = Env::new();
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("ds");
        let config = env.platform(&[("deepseek", deepseek())]);
        let applied = env.configure_in(&work, &config, "deepseek").unwrap();
        assert!(agents(&applied).iter().all(|agent| agent.props.get("images") == Some(&Value::Bool(true))));
        assert!(!work.join("runtime/features.json").exists());
        let again = env.configure_in(&work, &config, "deepseek").unwrap();
        assert_eq!(again, applied);
    }

    #[test]
    fn test_a_glm_fleet_never_has_images() {
        let env = Env::new();
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("glm");
        let glm = over(env.current_profile(), &json!({"template": "glm53"}));
        let applied = env.configure_in(&work, &env.platform(&[("default", glm)]), "default").unwrap();
        assert!(agents(&applied).iter().all(|agent| agent.props.get("images").is_none()));
        assert!(!work.join("runtime/features.json").exists());
    }
}
