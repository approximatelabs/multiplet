//! A fleet starts only when the KV its agents are expected to hold fits beside the fleets
//! already on the endpoint. Admission runs for real through tests/common/sibling.rs.
mod common;

use common::sibling;
use harness::host::Host;
use harness::doc::{Affordance, Fleet, NodeConfig, ResolvedModel};
use harness::errors::{Error, Kind, Result};
use harness::harness::{cache_admit, cache_release, configure};
use harness::{model_cache, modelbackend};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::path::{Path, PathBuf};

const URL: &str = "http://127.0.0.1:1";
const POOL: i64 = 70481408;
fn budget() -> i64 { (POOL as f64 * 0.9) as i64 }

fn platform(root: &Path, cache: &[(&str, Value)]) -> NodeConfig { platform_at(root, URL, cache) }

fn platform_at(root: &Path, url: &str, cache: &[(&str, Value)]) -> NodeConfig {
    let mut settings = json!({"tokensPerRank": POOL, "prefixTailsPerRank": 4096});
    for (key, value) in cache {
        settings.as_object_mut().unwrap().insert((*key).to_string(), value.clone());
    }
    serde_json::from_value(json!({
        "appView": "session.tsx",
        "tokenizer": "glm.json",
        "hostRoot": root.to_string_lossy(),
        "models": {"default": {
            "mode": "remote", "kind": "sglang", "name": "glm", "url": url, "ranks": 8, "cache": settings
        }}
    })).unwrap()
}

fn fleet(name: &str, n: usize, c_hi: Option<i64>) -> Fleet {
    let agents: Vec<_> = (0..n).map(|i| json!({"id": format!("{name}-{i:04}")})).collect();
    let mut body = json!({"model": {"profile": "default"}, "command": "test", "agents": agents});
    if let Some(c_hi) = c_hi.filter(|c| *c != 0) {
        body["apps"] = json!({"session": {"config": {"fold": {"c_hi": c_hi}}}});
    }
    serde_json::from_value(body).unwrap()
}

fn host(root: &Path) -> Host { common::host(root).0 }

fn model() -> ResolvedModel {
    serde_json::from_value(json!({"kind": "sglang", "url": URL, "ranks": 8})).unwrap()
}

struct Node {
    root: PathBuf,
    config: NodeConfig,
    model: ResolvedModel,
    endpoint: PathBuf,
    host: Host,
}

impl Node {
    fn new(root: &Path, cache: &[(&str, Value)]) -> Node {
        let config = platform(&root.join("host"), cache);
        let model = model();
        let endpoint = sibling::endpoint_root(&config, &model).unwrap().unwrap();
        Node { root: root.to_path_buf(), config, model, endpoint, host: host(root) }
    }

    fn start(&self, name: &str, n: usize, c_hi: Option<i64>) -> Result<Affordance> {
        let work = self.root.join("projects").join(name);
        std::fs::create_dir_all(work.join("runtime")).unwrap();
        let spec = fleet(name, n, c_hi);
        cache_admit(name, &work, &spec, &self.config)?;
        let applied = configure(&self.host, &work, &spec, &Default::default(), &self.config, None)?;
        sibling::prepare(name, &work, &self.config, &applied, None)?;
        Ok(applied)
    }

    fn registry(&self) -> Value {
        harness::system::read_json(&self.endpoint.join("registry.json")).unwrap().unwrap()
    }

    fn write_registry(&self, registry: &Value) {
        harness::system::atomic_json(&self.endpoint.join("registry.json"), registry).unwrap();
    }

    fn end(&self, name: &str) {
        let mut registry = self.registry();
        registry["members"].as_object_mut().unwrap().remove(name).expect("a member");
        self.write_registry(&registry);
    }

    fn charged(&self) -> Vec<i64> {
        sibling::rank_load(&self.config, &self.model, None).unwrap().unwrap()
    }
}

fn capacity(outcome: Result<impl std::fmt::Debug>) -> Error {
    let error = outcome.expect_err("a capacity refusal was expected");
    assert!(harness::errors::is_capacity(&error), "{error}");
    assert_eq!(error.kind, Kind::Control, "{error}");
    error
}

fn control(outcome: Result<impl std::fmt::Debug>) -> Error {
    let error = outcome.expect_err("a control error was expected");
    assert!(error.is_control(), "{error}");
    error
}

fn expected(c_hi: Option<i64>, max_prompt: Option<i64>, fraction: f64) -> i64 {
    model_cache::expected(c_hi.map(|n| n as f64), max_prompt, fraction)
}

mod estimate_tests {
    use super::*;

    #[test]
    fn test_expected_context_is_a_fraction_of_the_fold_threshold() {
        assert_eq!(model_cache::Settings::default().context_fraction, model_cache::DEFAULT_CONTEXT_FRACTION);
        let default = model_cache::DEFAULT_CONTEXT_FRACTION;
        assert_eq!(expected(Some(200000), None, default), 170000);
        assert_eq!(expected(Some(64000), None, default), 54400);
        assert_eq!(expected(None, None, default), 54400);
        assert_eq!(expected(Some(200000), Some(100000), default), (0.85 * 75000.0) as i64);
        assert_eq!(expected(Some(200000), None, 0.9), 180000);
    }

    #[test]
    fn test_settings_are_checked_and_shared_by_the_profiles_at_one_url() {
        let root = Path::new("/nonexistent");
        let mut config = platform(root, &[("share", json!(0.8))]);
        let model: ResolvedModel = serde_json::from_value(json!({"kind": "sglang", "url": format!("{URL}/"), "ranks": 8})).unwrap();
        let settings = model_cache::settings(&config, Some(&model)).unwrap().unwrap();
        assert_eq!(settings.share, 0.8);
        assert_eq!(settings.buffer, 0.10);
        let mut local = config.models.get("default").unwrap().as_object().unwrap().clone();
        local.insert("cache".into(), json!({"share": 0.5}));
        config.models.insert("local".into(), Value::Object(local));
        let refused = control(model_cache::settings(&config, Some(&model)));
        assert!(refused.message.contains("one cache setting"), "{}", refused.message);
        let chat: ResolvedModel = serde_json::from_value(json!({"kind": "chat", "url": URL})).unwrap();
        assert_eq!(model_cache::settings(&config, Some(&chat)).unwrap(), None);
        for bad in [
            json!({"share": 0}), json!({"share": 1.5}), json!({"buffer": 1}), json!({"contextFraction": true}),
            json!({"tokensPerRank": 0}), json!({"tailsPerAgent": -1}), json!({"enabled": "yes"}), json!({"budget": 1}), json!([]),
        ] {
            let mut invalid = platform(root, &[]);
            invalid.models["default"]["cache"] = bad.clone();
            let outcome = model_cache::settings(&invalid, Some(&model));
            assert!(outcome.as_ref().is_err_and(|e| e.is_control()), "{bad}: {outcome:?}");
        }
        let hosted = json!({"mode": "openai-chat", "url": "https://example.com/v1", "model": "m", "key_file": "/k", "key_name": "K", "cache": {"share": 1}});
        let refused = control(crate::common::resolve_model(&hosted));
        assert!(refused.message.contains("SGLang endpoint"), "{}", refused.message);
        crate::common::resolve_model(&json!({"mode": "remote", "url": URL, "cache": {"share": 0.2}})).unwrap();
    }

    #[test]
    fn test_a_keyed_server_is_asked_with_the_profiles_key() {
        let tmp = tempfile::tempdir().unwrap();
        let keys = tmp.path().join("server.env");
        std::fs::write(&keys, "OTHER=x\nSERVER_KEY=k-123\n").unwrap();
        let server = common::stub(|_| (200, br#"{"max_total_num_tokens": 100, "attn_dp_size": 2}"#.to_vec()));
        let model: ResolvedModel = serde_json::from_value(json!({
            "kind": "sglang", "url": server.url, "key_file": keys.to_string_lossy(), "key_name": "SERVER_KEY"
        })).unwrap();
        assert_eq!(modelbackend::model_key(&model).unwrap(), Some("k-123".to_string()));
        let plain: ResolvedModel = serde_json::from_value(json!({"kind": "sglang", "url": URL})).unwrap();
        assert_eq!(modelbackend::model_key(&plain).unwrap(), None);
        let got: RefCell<Vec<Option<String>>> = RefCell::default();
        let fetch = |url: &str, key: Option<&str>| {
            got.borrow_mut().push(key.map(str::to_string));
            model_cache::fetch(url, key)
        };
        let settings = model_cache::Settings::default();
        model_cache::pools(tmp.path(), &model, &settings, Some(&fetch), 1000.0).unwrap();
        assert_eq!(*got.borrow(), vec![Some("k-123".to_string())]);
        let asked: Vec<(String, Option<String>)> = server.requests.lock().unwrap().iter().map(|r| (r.path.clone(), r.authorization.clone())).collect();
        assert_eq!(asked, vec![("/get_server_info".to_string(), Some("Bearer k-123".to_string()))]);
    }

    #[test]
    fn test_the_pool_comes_from_the_server_and_its_last_answer_is_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let s = model_cache::Settings::default();
        let model: ResolvedModel = serde_json::from_value(json!({"kind": "sglang", "url": URL})).unwrap();
        let calls: RefCell<Vec<String>> = RefCell::default();
        let fetch = |url: &str, _key: Option<&str>| {
            calls.borrow_mut().push(url.to_string());
            Ok(model_cache::ServerPools { tokens_per_rank: Some(POOL), prefix_tails_per_rank: Some(4096), ranks: Some(8) })
        };
        let pool = model_cache::pools(root, &model, &s, Some(&fetch), 1000.0).unwrap().unwrap();
        assert_eq!((pool.tokens_per_rank, pool.prefix_tails_per_rank, pool.source.as_str()), (POOL, Some(4096), "server"));
        model_cache::pools(root, &model, &s, Some(&fetch), 1030.0).unwrap();
        assert_eq!(calls.borrow().len(), 1);

        let down = |_url: &str, _key: Option<&str>| -> Result<model_cache::ServerPools> {
            Err(Error::new(Kind::Io, "connection refused"))
        };
        assert_eq!(model_cache::pools(root, &model, &s, Some(&down), 5000.0).unwrap().unwrap().tokens_per_rank, POOL);
        let own = serde_json::from_value::<model_cache::Settings>(json!({"tokensPerRank": 5, "tailsPerAgent": 0})).unwrap().checked().unwrap();
        assert_eq!(model_cache::pools(root, &model, &own, Some(&down), 0.0).unwrap().unwrap().tokens_per_rank, 5);
        let empty = tempfile::tempdir().unwrap();
        assert_eq!(model_cache::pools(empty.path(), &model, &s, Some(&down), 0.0).unwrap(), None);
        assert_eq!(model_cache::budget(&pool, &s), (budget(), Some(1843)));
        let shared = serde_json::from_value::<model_cache::Settings>(json!({"share": 0.8})).unwrap().checked().unwrap();
        assert_eq!(model_cache::budget(&pool, &shared).0, (POOL as f64 * 0.9 * 0.8) as i64);
    }

    #[test]
    fn a_model_server_that_does_not_answer_fails_at_once_naming_it() {
        let tmp = tempfile::tempdir().unwrap();
        let silent = common::stub(|_| (0, Vec::new())); // takes the request, never answers
        let s = model_cache::Settings::default();
        let model: ResolvedModel = serde_json::from_value(json!({"kind": "sglang", "url": silent.url, "name": "default"})).unwrap();
        let error = model_cache::pools(tmp.path(), &model, &s, None, 1000.0).unwrap_err();
        assert_eq!(error.message, format!("model server default at {} did not answer in 5 s (GET /get_server_info)", silent.url));
        assert!(!error.is_common());
        assert!(nodecore::failures::is_model_server_silent(&error.message));
    }
}

fn pin(work: &Path, model: &ResolvedModel, name: &str, n: usize) {
    let agents: Vec<_> = (0..n).map(|i| json!({"id": format!("{name}-{i:04}"), "rank": 0})).collect();
    let previous = json!({
        "app": {"view": "session.tsx", "entry": "Main", "tokenizer": "glm.json"},
        "model": model,
        "machines": {},
        "agents": agents,
        "dir": "agents",
        "workers": 1, "model_threads": 1, "exec_threads": 1, "model_inflight": 1,
        "max_wall_s": 1, "call_timeout_s": 1, "replay": "strict", "restore_concurrency": 1
    });
    std::fs::create_dir_all(work.join("runtime")).unwrap();
    harness::system::atomic_json(&work.join("runtime/affordance.json"), &previous).unwrap();
}

mod admission_tests {
    use super::*;

    #[test]
    fn test_fleets_start_while_they_fit_and_the_next_waits_with_the_reason() {
        // 256 agents at c_hi 200k: 32 per rank, 5.44M tokens. Eleven fit 63.4M; the twelfth waits.
        let tmp = tempfile::tempdir().unwrap();
        let node = Node::new(tmp.path(), &[]);
        for i in 0..11 { node.start(&format!("review{i:02}"), 256, Some(200000)).unwrap(); }
        assert_eq!(node.charged(), vec![11 * 32 * 170000; 8]);
        let refused = capacity(node.start("review11", 256, Some(200000)));
        assert!(refused.message.contains("model cache budget"), "{}", refused.message);
        assert!(refused.message.contains("256 agents x 170k expected context"), "{}", refused.message);
        assert!(node.registry().get("reservations").and_then(|r| r.get("review11")).is_none());
        node.end("review03");
        node.start("review11", 256, Some(200000)).unwrap();
        node.end("review04");
        node.start("discovery", 256, Some(64000)).unwrap();
        assert!(*node.charged().iter().max().unwrap() <= budget());
    }

    #[test]
    fn test_a_fleet_that_can_never_fit_is_refused_not_queued() {
        let tmp = tempfile::tempdir().unwrap();
        let node = Node::new(tmp.path(), &[]);
        let refused = control(node.start("huge", 4096, Some(200000)));
        assert!(regex::Regex::new("this fleet alone .* needs more than the endpoint's budget").unwrap().is_match(&refused.message), "{}", refused.message);
        assert!(nodecore::failures::is_fleet_over_model_budget(&refused.message), "a fleet over the budget by itself fails its start once");
        assert!(!harness::errors::is_capacity(&refused), "{refused}");
        assert_eq!(refused.kind, Kind::Control);
    }

    #[test]
    fn test_ranks_are_packed_by_expected_tokens_and_each_rank_is_its_own_budget() {
        {
            let tmp = tempfile::tempdir().unwrap();
            let node = Node::new(tmp.path(), &[]);
            node.start("wide", 4, Some(200000)).unwrap();
            let applied = node.start("narrow", 12, Some(64000)).unwrap();
            let on_wide: Vec<i64> = node.charged().iter().enumerate().filter(|(_, t)| **t >= 170000).map(|(r, _)| r as i64).collect();
            let first: Vec<i64> = applied.agents.iter().take(4).map(|agent| agent.rank.unwrap()).collect();
            assert!(first.iter().all(|r| !on_wide.contains(r)), "{first:?} {on_wide:?}");
            let charged = node.charged();
            assert!(charged.iter().max().unwrap() - charged.iter().min().unwrap() <= 170000);
        }
        let tmp = tempfile::tempdir().unwrap();
        let node = Node::new(tmp.path(), &[("tokensPerRank", json!(1000000))]);
        for (name, n) in [("a", 10), ("b", 8)] {
            pin(&tmp.path().join("projects").join(name), &node.model, name, n);
        }
        node.start("a", 10, None).unwrap();
        assert_eq!(node.charged()[0], 10 * 54400);
        let refused = capacity(node.start("b", 8, None));
        assert!(regex::Regex::new("rank 0 would hold 1.0M of its 0.9M budget").unwrap().is_match(&refused.message), "{}", refused.message);
        assert_eq!(node.charged().iter().sum::<i64>(), 10 * 54400);
    }

    #[test]
    fn test_two_nodes_on_one_server_each_admit_within_their_share() {
        let tmp = tempfile::tempdir().unwrap();
        let gpu_node = Node::new(&tmp.path().join("gpu-node"), &[("share", json!(0.8))]);
        let work = Node::new(&tmp.path().join("test-node"), &[("share", json!(0.2))]);
        let mut started = [0usize, 0usize];
        for (at, (name, node)) in [("gpu-node", &gpu_node), ("test-node", &work)].into_iter().enumerate() {
            loop {
                match node.start(&format!("{name}{:02}", started[at]), 256, Some(200000)) {
                    Err(exc) if harness::errors::is_capacity(&exc) => {
                        assert!(exc.message.contains("model cache budget"), "{}", exc.message);
                        break;
                    }
                    other => { other.unwrap(); }
                }
                started[at] += 1;
            }
        }
        assert_eq!(started, [9, 2]);
        let server: Vec<i64> = gpu_node.charged().iter().zip(work.charged()).map(|(x, y)| x + y).collect();
        assert!(*server.iter().max().unwrap() <= budget());
        assert_eq!(model_cache::settings(&platform(tmp.path(), &[]), Some(&gpu_node.model)).unwrap().unwrap().share, 1.0);
    }

    #[test]
    fn test_a_fleet_running_above_its_estimate_is_charged_what_it_holds() {
        let tmp = tempfile::tempdir().unwrap();
        let node = Node::new(tmp.path(), &[("tokensPerRank", json!(10000000))]);
        let applied = node.start("drift", 256, Some(64000)).unwrap();
        assert_eq!(node.charged(), vec![32 * 54400; 8]);
        let next = tmp.path().join("projects/next");
        cache_admit("next", &next, &fleet("next", 256, Some(200000)), &node.config).unwrap();
        cache_release("next", &[node.endpoint.clone()]).unwrap();
        for agent in &applied.agents {
            let trace = tmp.path().join("projects/drift/agents").join(&agent.id).join("trace.jsonl");
            std::fs::create_dir_all(trace.parent().unwrap()).unwrap();
            let render = serde_json::to_string(&json!({"t": "render", "prompt_tokens": 150000})).unwrap();
            let summary = serde_json::to_string(&json!({"t": "generate", "tag": "summary", "prompt_tokens": 9})).unwrap();
            std::fs::write(&trace, format!("{render}\n{summary}\n{}", r#"{"t": "tool", "torn"#)).unwrap();
        }
        sibling::refresh_observed(&node.endpoint).unwrap();
        assert_eq!(node.charged(), vec![32 * 150000; 8]);
        let refused = capacity(cache_admit("next", &next, &fleet("next", 256, Some(200000)), &node.config));
        assert!(refused.message.contains("4.8M already charged"), "{}", refused.message);
        node.start("drift", 256, Some(64000)).unwrap();
        let registry = node.registry();
        let members = sibling::live_members(&registry["members"], harness::system::wall_time()).unwrap();
        let state = sibling::cache_state(&registry, &members).unwrap();
        assert_eq!(state["cache"]["budget_per_rank"].as_i64(), Some(9000000));
    }

    #[test]
    fn test_a_start_reserves_its_room_until_it_registers_or_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let node = Node::new(tmp.path(), &[("tokensPerRank", json!(10000000))]);
        let work = tmp.path().join("projects/first");
        let reserved = cache_admit("first", &work, &fleet("first", 256, Some(200000)), &node.config).unwrap();
        assert_eq!(reserved, vec![node.endpoint.clone()]);
        let second = tmp.path().join("projects/second");
        let refused = capacity(cache_admit("second", &second, &fleet("second", 256, Some(200000)), &node.config));
        assert!(refused.message.contains("model cache budget"), "{}", refused.message);
        cache_release("first", &reserved).unwrap();
        cache_admit("second", &second, &fleet("second", 256, Some(200000)), &node.config).unwrap();
        std::fs::create_dir_all(second.join("runtime")).unwrap();
        let spec = fleet("second", 256, Some(200000));
        let applied = configure(&node.host, &second, &spec, &Default::default(), &node.config, None).unwrap();
        sibling::prepare("second", &second, &node.config, &applied, None).unwrap();
        let registry = node.registry();
        assert_eq!(registry["reservations"], json!({}));
        let tokens = registry["members"]["second"]["rank_tokens"].as_array().unwrap();
        assert_eq!(tokens.iter().map(|t| t.as_i64().unwrap()).sum::<i64>(), 256 * 170000);
    }

    #[test]
    fn test_fleets_registered_before_the_budget_are_charged_from_their_configuration() {
        let tmp = tempfile::tempdir().unwrap();
        let node = Node::new(tmp.path(), &[("tokensPerRank", json!(10000000))]);
        node.start("old", 256, Some(200000)).unwrap();
        let mut registry = node.registry();
        registry["members"]["old"].as_object_mut().unwrap().remove("rank_tokens").expect("rank_tokens");
        node.write_registry(&registry);
        assert_eq!(node.charged(), vec![32 * 170000; 8]);
        let refused = capacity(node.start("new", 256, Some(200000)));
        assert!(refused.message.contains("model cache budget"), "{}", refused.message);
        node.start("old", 256, Some(200000)).unwrap();
        let registry = node.registry();
        let members = sibling::live_members(&registry["members"], harness::system::wall_time()).unwrap();
        let state = sibling::cache_state(&registry, &members).unwrap();
        let charged: Vec<i64> = state["cache"]["charged"].as_array().unwrap().iter().map(|t| t.as_i64().unwrap()).collect();
        assert_eq!(charged, vec![32 * 170000; 8]);
    }

    #[test]
    fn test_off_or_unknown_means_no_budget() {
        let tmp = tempfile::tempdir().unwrap();
        let config = platform(&tmp.path().join("host"), &[("enabled", json!(false))]);
        let work = tmp.path().join("projects/x");
        assert_eq!(cache_admit("x", &work, &fleet("x", 4096, Some(200000)), &config).unwrap(), Vec::<PathBuf>::new());
        let mut config = platform(&tmp.path().join("host"), &[]);
        config.models.get_mut("default").unwrap().as_object_mut().unwrap().remove("cache").expect("cache");
        // A connection failure (nothing listens at URL) is an I/O error, so an unread
        // server turns the budget off.
        assert_eq!(cache_admit("x", &work, &fleet("x", 4096, Some(200000)), &config).unwrap(), Vec::<PathBuf>::new());
    }
}

/// The start's serving probe (model_cache::serving): a server that answers its status
/// endpoints but whose completions hang is refused; a busy one is started.
mod serving_tests {
    use super::*;

    const METRICS_IDLE: &str = "# TYPE sglang:num_running_reqs gauge\nsglang:num_running_reqs{dp_rank=\"0\",model_name=\"m\"} 0.0\nsglang:num_running_reqs{dp_rank=\"1\",model_name=\"m\"} 0.0\nsglang:num_queue_reqs{dp_rank=\"1\",model_name=\"m\"} 9.0\n";
    const METRICS_BUSY: &str = "sglang:num_running_reqs{dp_rank=\"0\"} 0.0\nsglang:num_running_reqs{dp_rank=\"1\"} 37.0\n";

    /// What a rank's completion gets: an answer, or a 5xx (a server that does not serve).
    #[derive(Clone, Copy, PartialEq)]
    enum Probe { Answer, Fail }

    /// A model server: `answer(rank)` for each completion, `metrics` for its status.
    fn probed(answer: impl Fn(i64) -> Probe + Send + Sync + 'static, metrics: &'static str) -> common::Stub {
        common::stub(move |request| {
            if request.path == "/metrics" { return (200, metrics.as_bytes().to_vec()); }
            assert_eq!(request.path, "/generate");
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            match answer(body["routed_dp_rank"].as_i64().unwrap_or(0)) {
                Probe::Answer => (200, b"{}".to_vec()),
                Probe::Fail => (503, b"busy".to_vec()),
            }
        })
    }

    fn at(server: &common::Stub) -> ResolvedModel {
        serde_json::from_value(json!({"kind": "sglang", "url": server.url, "ranks": 8})).unwrap()
    }

    fn completions(server: &common::Stub) -> Vec<Value> {
        server.requests.lock().unwrap().iter().filter(|r| r.path == "/generate").map(|r| serde_json::from_slice(&r.body).unwrap()).collect()
    }

    #[test]
    fn running_requests_sum_over_ranks() {
        assert_eq!(model_cache::running_requests(METRICS_IDLE), Some(0.0));
        assert_eq!(model_cache::running_requests(METRICS_BUSY), Some(37.0));
        assert_eq!(model_cache::running_requests("sglang:num_running_reqs_total 3\nother 1\n"), None);
        assert_eq!(model_cache::running_requests(""), None);
    }

    #[test]
    fn every_rank_gets_a_one_token_completion() {
        let server = probed(|_| Probe::Answer, METRICS_IDLE);
        assert_eq!(model_cache::serving(&at(&server)).unwrap(), model_cache::Serving::Answered);
        let bodies = completions(&server);
        let ranks: Vec<_> = bodies.iter().map(|b| b["routed_dp_rank"].as_i64().unwrap()).collect();
        assert_eq!(ranks, (0..8).collect::<Vec<_>>());
        assert_eq!(bodies[0]["sampling_params"]["max_new_tokens"], 1);
    }

    #[test]
    fn a_rank_that_fails_with_nothing_running_is_not_serving() {
        let server = probed(|rank| if rank == 3 { Probe::Fail } else { Probe::Answer }, METRICS_IDLE);
        let error = model_cache::serving(&at(&server)).unwrap_err();
        assert!(error.message.contains(&format!("model server (unnamed) at {} is not serving: a 1-token completion on rank 3 did not answer in 20 s and it runs no requests", server.url)), "{}", error.message);
        assert!(nodecore::failures::is_model_server_silent(&error.message));
        assert_eq!(completions(&server).len(), 4, "probing stops at the first rank that fails");
    }

    #[test]
    fn a_rank_that_fails_while_requests_run_is_busy() {
        let server = probed(|_| Probe::Fail, METRICS_BUSY);
        assert_eq!(model_cache::serving(&at(&server)).unwrap(), model_cache::Serving::Busy { rank: 0, running: 37.0 });
    }

    #[test]
    fn a_server_that_refuses_the_connection_is_left_to_the_health_check() {
        // Nothing listens at URL.
        assert!(matches!(model_cache::serving(&model()).unwrap(), model_cache::Serving::Unknown(e) if e.to_lowercase().contains("refused")));
    }

    #[test]
    fn a_start_on_a_server_that_is_not_serving_fails_naming_it() {
        let tmp = tempfile::tempdir().unwrap();
        let wedged = probed(|_| Probe::Fail, METRICS_IDLE);
        let mut node = Node::new(tmp.path(), &[]);
        node.config = platform_at(&tmp.path().join("host"), &wedged.url, &[]);
        node.model = at(&wedged);
        node.endpoint = sibling::endpoint_root(&node.config, &node.model).unwrap().unwrap();
        let error = node.start("wedged", 2, None).unwrap_err();
        assert!(error.message.contains("is not serving"), "{}", error.message);
        // Busy: the start goes on.
        let busy = probed(|_| Probe::Fail, METRICS_BUSY);
        node.config = platform_at(&tmp.path().join("host"), &busy.url, &[]);
        node.start("busy", 2, None).unwrap();
    }
}

#[test]
fn placement_fails_before_estimating_the_current_fleet() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let config = platform(root, &[]);
    let model: ResolvedModel = serde_json::from_value(json!({"kind":"sglang","mode":"remote","url":URL})).unwrap();
    let own = harness::system::path_str(&harness::system::resolve(root).unwrap());
    let members = |_: &Value, _: f64| Ok(serde_json::Map::from_iter([("current".into(), json!({"work":own}))]));
    let error = model_cache::admit("current", root, &config, root, &model, &[("a".into(), 1)],
        &|_, _, _| Err(Error::control("placement refused")), &members, None, Some(100.0),
        Some(&|_| Err(Error::control("estimate refused")))).unwrap_err();
    assert_eq!(error.message, "placement refused");
}

#[test]
fn admission_prunes_a_starter_that_exits_during_placement() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let config = platform(root, &[]);
    let model = serde_json::from_value(json!({"kind":"sglang","url":URL})).unwrap();
    let child = RefCell::new(std::process::Command::new("sleep").arg("60").spawn().unwrap());
    let starter = harness::doc::ProcessId::of(i64::from(child.borrow().id())).unwrap();
    let path = root.join("registry.json");
    harness::system::atomic_json(&path, &json!({"reservations":{"other":{
        "work":"/other","starter":starter,"rank_tokens":[10],"until":101
    }}})).unwrap();
    let place = |_: &[String], load: &[i64], _: Option<&std::collections::BTreeMap<String, i64>>| {
        let mut child = child.borrow_mut();
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(load[0], 10);
        Ok(std::collections::BTreeMap::from([("a".to_owned(), 0)]))
    };
    model_cache::admit("current", root, &config, root, &model, &[("a".into(), 1)],
        &place, &|_, _| Ok(Default::default()), None, Some(100.0), None).unwrap().unwrap();
    let registry: Value = harness::system::read_json(&path).unwrap().unwrap();
    assert!(registry["reservations"].get("other").is_none());
    assert!(registry["reservations"].get("current").is_some());
}
