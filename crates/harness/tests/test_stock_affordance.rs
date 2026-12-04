mod common;
mod profiles_support;

use profiles_support::stock::{self, current_runtime, launch_argv, stale_runtime};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn stock_ready() -> bool {
    let message = if !stock::available() {
        format!("required runtime inputs: {}, {}, {}", stock::binary().display(), stock::tokenizer().display(), stock::views().display())
    } else if let Err(error) = current_runtime(stock::stale().as_deref()) {
        error
    } else {
        return true;
    };
    if stock::required() { panic!("{message}"); }
    eprintln!("skipped: {message}");
    false
}

mod stale_runtime_tests {
    use super::*;

    fn prepared() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let node = temp.path().to_path_buf();
        std::fs::create_dir_all(node.join("runtime/views/multiplet/tools")).unwrap();
        std::fs::create_dir_all(node.join("apps/affordance/views/multiplet/tools")).unwrap();
        std::fs::create_dir(node.join("release")).unwrap();
        write(&node.join("runtime/affordance.lock.json"), r#"{"tree": "new"}"#);
        write(&node.join("runtime/affordance.provenance.json"), r#"{"upstream_tree": "new"}"#);
        write(&node.join("release/agents.build.json"), r#"{"vendor": {"upstream_tree": "new"}}"#);
        for root in ["apps/affordance", "runtime"] {
            write(&node.join(root).join("views/multiplet/tools/guest.tsx"), "current");
        }
        let binary = node.join("release/agents");
        (temp, node, binary)
    }

    #[test]
    fn test_a_prepared_runtime_of_the_lock_and_current_views_is_current() {
        let (_temp, node, binary) = prepared();
        assert_eq!(stale_runtime(&node, &binary), None);
    }

    #[test]
    fn test_an_older_pin_or_older_views_is_stale() {
        let (_temp, node, binary) = prepared();
        write(&node.join("runtime/affordance.provenance.json"), r#"{"upstream_tree": "old"}"#);
        assert!(stale_runtime(&node, &binary).unwrap().contains("affordance.provenance.json"));
        let (_temp, node, binary) = prepared();
        std::fs::remove_file(node.join("release/agents.build.json")).unwrap();
        assert!(stale_runtime(&node, &binary).unwrap().contains("agents.build.json"));
        let (_temp, node, binary) = prepared();
        std::fs::remove_file(node.join("runtime/views/multiplet/tools/guest.tsx")).unwrap();
        assert!(stale_runtime(&node, &binary).unwrap().contains("guest.tsx"));
        let (_temp, node, binary) = prepared();
        write(&node.join("apps/affordance/views/multiplet/tools/guest.tsx"), "changed");
        assert!(stale_runtime(&node, &binary).unwrap().contains("guest.tsx"));
    }

    #[test]
    fn test_a_stale_runtime_fails_its_stock_classes() {
        assert_eq!(current_runtime(Some("old views")), Err("stale prepared runtime: rebuild the runtime assets (old views)".into()));
    }
}

#[test]
fn test_the_pinned_runtime_is_built() { let _ = stock_ready(); }

mod stock_affordance_tests {
    use super::*;

    fn text(path: &Path) -> String { path.to_str().unwrap().to_string() }
    fn session() -> String { text(&stock::views().join("multiplet/session.tsx")) }
    fn channels() -> String { text(&stock::views().join("multiplet/channels.tsx")) }

    struct Stock { _temp: tempfile::TempDir, root: PathBuf }

    struct Run { machines: Option<Value>, resume: bool, max_wall_s: i64, workers: i64 }
    impl Default for Run {
        fn default() -> Run { Run { machines: None, resume: false, max_wall_s: 8, workers: 1 } }
    }

    impl Stock {
        fn new() -> Stock {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().to_path_buf();
            Stock { _temp: temp, root }
        }

        fn home(&self) -> Value {
            json!({"home": {"kind": "local", "home": text(&self.root)}})
        }

        fn run_app(&self, source: &str, agents: Vec<Value>, run: Run) -> Vec<String> {
            let app = self.root.join("app.tsx");
            write(&app, source);
            let machines = match run.machines {
                Some(value) if multiplet_spec::json::truthy(&value) => value,
                _ => json!({}),
            };
            let config = json!({
                "library": text(&stock::views()),
                "app": {"view": text(&app), "entry": "Main", "tokenizer": text(&stock::tokenizer())},
                "model": {"kind": "sglang", "url": "http://127.0.0.1:1", "retry": {"for_s": "forever"}, "template": "glm53", "context": 131072},
                "machines": machines, "agents": agents, "workers": run.workers, "dir": text(&self.root.join("agents")),
                "max_wall_s": run.max_wall_s, "replay": "strict",
                "env": {"PATH": format!("{}:/usr/bin:/bin", text(&self.root.join("bin")))},
            });
            let path = self.root.join("deployment.json");
            write(&path, &serde_json::to_string(&config).unwrap());
            let mut argv = launch_argv(&path);
            if stock::run_command() {
                let escaped = self.root.join("deployment.run.json");
                let run_file: Value = serde_json::from_str(&std::fs::read_to_string(&escaped).unwrap()).unwrap();
                let expected = common::escaped(&config);
                assert_eq!(run_file, expected);
                assert_eq!(argv, vec![text(&stock::binary()), "run".into(), text(&escaped)]);
            } else {
                assert_eq!(argv, vec![text(&stock::binary()), text(&path)]);
            }
            if run.resume { argv.push("--resume".into()); }
            argv
        }

        fn journal(&self, agent: &str) -> Vec<Value> {
            fn append(row: Value, rows: &mut Vec<Value>) {
                if has(&row, "input", "batch") {
                    for input in row["inputs"].as_array().unwrap() { append(input.clone(), rows); }
                } else { rows.push(row); }
            }
            let mut rows = Vec::new();
            let path = self.root.join("agents").join(agent).join("journal.jsonl");
            for line in std::fs::read_to_string(path).unwrap().lines() { append(serde_json::from_str(line).unwrap(), &mut rows); }
            rows
        }
    }

    fn has(value: &Value, key: &str, expected: &str) -> bool { value.get(key).and_then(Value::as_str) == Some(expected) }

    fn field(value: &Value, key: &str) -> i64 { value.get(key).and_then(Value::as_i64).unwrap() }

    fn stopped<'a>(report: &'a BTreeMap<String, Value>, agent: &str) -> &'a Value {
        report[agent].get("stopped").unwrap()
    }

    fn op_clocks(stock: &Stock) -> Vec<i64> {
        stock.journal("hub").iter().filter(|row| has(row, "name", "channel_op")).map(|row| field(row, "clock_ms")).collect()
    }

    fn timings(clocks: &[i64], periods: usize) -> Vec<f64> {
        let period = clocks.len() / periods;
        clocks.chunks_exact(period).take(periods).map(|chunk| {
            (*chunk.last().unwrap() - chunk[0]) as f64 / (period - 1) as f64
        }).collect()
    }

    fn run_stock(argv: &[String]) -> BTreeMap<String, Value> {
        let deployment = std::fs::read_to_string(&argv[if stock::run_command() { 2 } else { 1 }]).unwrap();
        let config: Value = serde_json::from_str(&deployment).unwrap();
        let wall = config["max_wall_s"].as_i64().unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let output = std::process::Command::new("timeout")
            .arg((wall + 60).to_string())
            .args(argv)
            .env("MULTIPLET_CONFIG_DIR", config_dir.path())
            .env("MULTIPLET_TOKEN_FILE", "/dev/null")
            .env("MULTIPLET_ENDPOINT", "http://127.0.0.1:1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let report: Value = serde_json::from_str(std::str::from_utf8(&output.stdout).unwrap().trim()).unwrap();
        let agents = report["per_agent"].as_array().unwrap();
        assert!(!agents.is_empty());
        agents.iter().map(|result| {
            let id = result["id"].as_str().unwrap().to_string();
            assert!(result.get("error").is_some_and(Value::is_null), "{id}: {result}");
            assert!(result.get("stopped").and_then(|stopped| stopped.get("test_error")).is_none(), "{id}: {result}");
            (id, result.clone())
        }).collect()
    }

    fn product_session(t: &Stock) -> Vec<String> {
        let source = String::from(r##"import {SessionAgent} from "SESSION";
export function Main() {
  return SessionAgent({id: "reader", task: "Read", home_vm: null, messaging: false});
}"##).replace("SESSION", &session());
        t.run_app(&source, vec![json!({"id": "reader"})], Run::default())
    }

    #[test]
    fn test_product_session_renders_and_reaches_stock_model_boundary() {
        if !stock_ready() { return; }
        let stock = Stock::new();
        let report = run_stock(&product_session(&stock));
        assert!(field(&report["reader"], "turns") >= 1);
        assert!(stopped(&report, "reader").is_null());
    }

    fn channels_exchange(t: &Stock) -> Vec<Vec<String>> {
        let source = String::from(r##"import {channelAsk} from "CHANNELS";
export function Main({id}) {
  useEffect(() => {
    const run = async () => {
    if (id == "bob") {
      await channelAsk("hub", "create", {channel: "builders"});
      await harness.send("alice", {text: "ready"}, {event: "ready"});
      const incoming = await harness.wait({ms: 3000, events: ["channel_msg"]});
      if (incoming.payload.text != "hello") throw new Error("missing channel message");
      harness.stop(incoming.payload);
    } else {
      await harness.wait({ms: 3000, events: ["ready"]});
      await channelAsk("hub", "join", {channel: "builders"});
      const sent = await channelAsk("hub", "send", {channel: "builders", text: "hello"});
      if (!sent.ok || sent.recipients != 1) throw new Error(JSON.stringify(sent));
      harness.stop(sent);
    }
    };
    run().catch(e => harness.stop({test_error: e.message}));
  }, []);
  return <box>{id}</box>;
}"##).replace("CHANNELS", &channels());
        let agents = vec![
            json!({"id": "alice", "model": null, "props": {"id": "alice"}}),
            json!({"id": "bob", "model": null, "props": {"id": "bob"}}),
            json!({"id": "hub", "model": null, "app": channels(), "entry": "Hub",
                   "props": {"members": {"full_fleet": ["alice", "bob"]}}}),
        ];
        let first = t.run_app(&source, agents.clone(), Run::default());
        let resumed = t.run_app(&source, agents, Run { resume: true, ..Run::default() });
        assert_eq!(resumed.last().map(String::as_str), Some("--resume"));
        vec![first, resumed]
    }

    #[test]
    fn test_channels_exchange_and_exact_resume_without_native_channels() {
        if !stock_ready() { return; }
        let stock = Stock::new();
        let argv = channels_exchange(&stock);
        let report = run_stock(&argv[0]);
        assert_eq!(field(stopped(&report, "alice"), "recipients"), 1);
        assert!(has(stopped(&report, "bob"), "from_member", "alice"));
        let journals: Vec<_> = report.keys().map(|agent| {
            let path = stock.root.join("agents").join(agent).join("journal.jsonl");
            let bytes = std::fs::read(&path).unwrap();
            (path, bytes)
        }).collect();
        run_stock(&argv[1]);
        for (path, bytes) in journals { assert_eq!(std::fs::read(path).unwrap(), bytes); }
    }

    fn assigned_channels(t: &Stock) -> Vec<String> {
        let source = String::from(r##"import {channelAsk} from "CHANNELS";
export function Main({id}) {
  useEffect(() => {
    const run = async () => {
    const listed = await channelAsk("hub", "list", {});
    if (!listed.ok || JSON.stringify(listed.channels) != JSON.stringify([{channel: "team-1", members: 2}])) throw new Error(JSON.stringify(listed));
    const team = await channelAsk("hub", "list", {channel: "team-1"});
    if (team.members != 2 || team.ids.join() != "alice,bob") throw new Error(JSON.stringify(team));
    const rejoined = await channelAsk("hub", "join", {channel: "team-1"});
    if (!rejoined.ok || rejoined.members != 2 || rejoined.channels) throw new Error(JSON.stringify(rejoined));
    const fleet = await channelAsk("hub", "join", {channel: "full_fleet"});
    if (fleet.ok) throw new Error("full_fleet exists");
    const created = await channelAsk("hub", "create", {channel: "side"});
    if (created.ok || created.error != "create is not allowed in this fleet") throw new Error(JSON.stringify(created));
    if (id == "bob") {
      await harness.send("alice", {text: "ready"}, {event: "ready"});
      const incoming = await harness.wait({ms: 3000, events: ["channel_msg"]});
      harness.stop(incoming.payload);
    } else {
      await harness.wait({ms: 3000, events: ["ready"]});
      const sent = await channelAsk("hub", "send", {channel: "team-1", text: "hello team"});
      if (!sent.ok || sent.recipients != 1) throw new Error(JSON.stringify(sent));
      harness.stop(sent);
    }
    };
    run().catch(e => harness.stop({test_error: e.message}));
  }, []);
  return <box>{id}</box>;
}"##).replace("CHANNELS", &channels());
        let agents = vec![
            json!({"id": "alice", "model": null, "props": {"id": "alice"}}),
            json!({"id": "bob", "model": null, "props": {"id": "bob"}}),
            json!({"id": "hub", "model": null, "app": channels(), "entry": "Hub", "props": {
                "fullFleetChannel": false, "members": {"team-1": ["alice", "bob"]}, "allow": ["list"]
            }}),
        ];
        t.run_app(&source, agents, Run::default())
    }

    #[test]
    fn test_assigned_channels_without_the_fleet_channel() {
        if !stock_ready() { return; }
        let stock = Stock::new();
        let report = run_stock(&assigned_channels(&stock));
        assert_eq!(field(stopped(&report, "alice"), "recipients"), 1);
        assert!(has(stopped(&report, "bob"), "channel", "team-1"));
        assert!(has(stopped(&report, "bob"), "text", "hello team"));
    }

    fn hub_caps_text(t: &Stock) -> Vec<String> {
        let source = String::from(r##"import {channelAsk} from "CHANNELS";
export function Main({id}) {
  useEffect(() => {
    const run = async () => {
      const joined = await channelAsk("hub", "create", {channel: "bobs"});
      if (joined.ok || joined.error != "join is not allowed in this fleet") throw new Error(JSON.stringify(joined));
      const created = await channelAsk("hub", "create", {channel: "fresh"});
      if (!created.ok || created.members != 1) throw new Error(JSON.stringify(created));
      const long = await channelAsk("hub", "send", {channel: "fresh", text: "x".repeat(4001)});
      if (long.ok || long.error != "text is longer than 4000 characters") throw new Error(JSON.stringify(long));
      const sent = await channelAsk("hub", "send", {channel: "fresh", text: "x".repeat(4000)});
      harness.stop({ok: sent.ok});
    };
    run().catch(e => harness.stop({test_error: e.message}));
  }, []);
  return <box>{id}</box>;
}"##).replace("CHANNELS", &channels());
        let agents = vec![
            json!({"id": "alice", "model": null, "props": {"id": "alice"}}),
            json!({"id": "hub", "model": null, "app": channels(), "entry": "Hub", "props": {
                "fullFleetChannel": false, "members": {"bobs": ["bob"]}, "allow": ["create", "list"]
            }}),
        ];
        t.run_app(&source, agents, Run::default())
    }

    #[test]
    fn test_hub_caps_text_and_create_does_not_join_where_join_is_withheld() {
        if !stock_ready() { return; }
        let stock = Stock::new();
        let report = run_stock(&hub_caps_text(&stock));
        assert_eq!(stopped(&report, "alice"), &json!({"ok": true}));
    }

    fn member(id: &str) -> Value {
        json!({"id": id, "model": null, "props": {"id": id}})
    }

    fn hub(dedicated: bool, props: Value) -> Value {
        let mut agent = json!({
            "id": "hub",
            "model": null,
            "app": channels(),
            "entry": "Hub",
            "props": props,
        });
        if dedicated {
            agent.as_object_mut().unwrap().insert("dedicated_worker".into(), json!(true));
        }
        agent
    }

    fn channel_send_fans_out(t: &Stock) -> Vec<String> {
        let source = String::from(r##"import {channelAsk} from "CHANNELS";
export function Main({id}) {
  useEffect(() => {
    const run = async () => {
    if (id == "m00") {
      await harness.wait({ms: 300});
      const sent = await channelAsk("hub", "send", {channel: "team", text: "all"});
      if (!sent.ok) throw new Error(JSON.stringify(sent));
      harness.stop(sent);
    } else {
      const incoming = await harness.wait({ms: 5000, events: ["channel_msg"]});
      harness.stop(incoming.payload || {test_error: "no message"});
    }
    };
    run().catch(e => harness.stop({test_error: e.message}));
  }, []);
  return <box>{id}</box>;
}"##).replace("CHANNELS", &channels());
        let ids: Vec<String> = (0..12).map(|i| format!("m{i:02}")).collect();
        let mut agents: Vec<Value> = ids.iter().map(|i| member(i)).collect();
        agents.push(hub(false, json!({"fullFleetChannel": false, "members": {"team": ids}})));
        t.run_app(&source, agents, Run::default())
    }

    #[test]
    fn test_channel_send_fans_out_to_every_member_at_once() {
        if !stock_ready() { return; }
        let stock = Stock::new();
        let report = run_stock(&channel_send_fans_out(&stock));
        assert_eq!(field(stopped(&report, "m00"), "recipients"), 11);
        for i in 1..12 {
            let message = stopped(&report, &format!("m{i:02}"));
            assert!(has(message, "text", "all") && has(message, "from_member", "m00"));
        }
        let hub = stock.journal("hub");
        let sent: Vec<Value> = hub.iter().filter(|row| has(row, "input", "result"))
            .map(|row| row["outcome"]["value"].clone())
            .filter(|value| !has(value, "to", "m00")).collect();
        assert_eq!(Value::Array(sent), json!([{"delivered": 11, "failed": 0, "undelivered": []}]));
    }

    fn fanout(t: &Stock, n: usize, dedicated: bool) -> (Vec<String>, Vec<String>) {
        let source = String::from(r##"import {channelAsk} from "CHANNELS";
export function Main({id}) {
  useEffect(() => {
    const run = async () => {
    if (id == "m0000") {
      await harness.wait({ms: 500});
      harness.stop(await channelAsk("hub", "send", {channel: "team", text: "all"}));
    } else {
      const incoming = await harness.wait({ms: 20000, events: ["channel_msg"]});
      harness.stop(incoming.payload ? {text: incoming.payload.text} : {test_error: "no message"});
    }
    };
    run().catch(e => harness.stop({test_error: e.message}));
  }, []);
  return <box>{id}</box>;
}"##).replace("CHANNELS", &channels());
        let ids: Vec<String> = (0..n).map(|i| format!("m{i:04}")).collect();
        let mut agents: Vec<Value> = ids.iter().map(|i| member(i)).collect();
        agents.push(hub(dedicated, json!({"fullFleetChannel": false, "members": {"team": ids}})));
        let argv = t.run_app(&source, agents, Run { max_wall_s: 25, ..Run::default() });
        (ids, argv)
    }

    #[test]
    fn test_last_member_of_a_large_channel_waits_for_no_other_member() {
        if !stock_ready() { return; }
        let stock = Stock::new();
        let n: usize = std::env::var("FANOUT_N").ok().map_or(200, |n| n.parse().unwrap());
        let (ids, argv) = fanout(&stock, n, false);
        let report = run_stock(&argv);
        let mut last_received = i64::MIN;
        for id in &ids[1..] {
            assert!(has(stopped(&report, id), "text", "all"));
            for row in stock.journal(id).iter().filter(|row| has(row, "name", "channel_msg")) {
                last_received = last_received.max(field(row, "clock_ms"));
            }
        }
        assert_ne!(last_received, i64::MIN);
        let acknowledgments = stock.journal("hub").iter()
            .filter(|row| has(row, "input", "result") && field(row, "clock_ms") < last_received)
            .filter(|row| !has(&row["outcome"]["value"], "to", "m0000"))
            .count();
        assert!(acknowledgments < n / 100, "{acknowledgments} early acknowledgments");
    }

    fn burst_to_45_member_channels(t: &Stock) -> Vec<String> {
        let source = String::from(r##"import {channelAsk} from "CHANNELS";
export function Main({id, posts, expect}) {
  const [got, setGot] = useState(0, "got");
  useEvent("channel_msg", () => setGot(n => n + 1));
  useEffect(() => { if (got >= expect) harness.stop({got}); }, [got]);
  useEffect(() => {
    if (!posts) return;
    (async () => {
      await harness.wait({ms: 300});
      const sent = await Promise.all(Array.from({length: posts}, (_, i) =>
        channelAsk("hub", "send", {channel: id < "m0045" ? "a" : "b", text: id + " post " + i})));
      for (const s of sent) if (!s.ok || s.recipients != 44) harness.stop({test_error: JSON.stringify(s)});
    })().catch(e => harness.stop({test_error: e.message}));
  }, []);
  return <box>{id}</box>;
}"##).replace("CHANNELS", &channels());
        let ids: Vec<String> = (0..90).map(|i| format!("m{i:04}")).collect();
        let (a, b) = (&ids[..45], &ids[45..]);
        let senders: Vec<&String> = a[..5].iter().chain(b[..5].iter()).collect();
        let expect = |i: &String| 30 - if senders.contains(&i) { 6 } else { 0 };
        let mut agents: Vec<Value> = ids.iter().map(|i| json!({
            "id": i, "model": null,
            "props": {"id": i, "posts": if senders.contains(&i) { 6 } else { 0 }, "expect": expect(i)},
        })).collect();
        agents.push(hub(true, json!({"fullFleetChannel": false, "members": {"a": a, "b": b}})));
        assert_eq!(ids.iter().map(expect).sum::<i32>(), 60 * 44);
        t.run_app(&source, agents, Run { max_wall_s: 60, workers: 8, ..Run::default() })
    }

    #[test]
    fn test_a_burst_to_45_member_channels_delivers_over_100_per_second() {
        if !stock_ready() { return; }
        let stock = Stock::new();
        let report = run_stock(&burst_to_45_member_channels(&stock));
        let ops = op_clocks(&stock);
        assert_eq!(ops.len(), 60);
        let mut received = Vec::new();
        for i in 0..90 {
            let id = format!("m{i:04}");
            assert_eq!(field(stopped(&report, &id), "got"), if i % 45 < 5 { 24 } else { 30 });
            received.extend(stock.journal(&id).iter().filter(|row| has(row, "name", "channel_msg")).map(|row| field(row, "clock_ms")));
        }
        assert_eq!(received.len(), 60 * 44);
        assert!(stock.journal("hub").iter().filter(|row| has(row, "input", "result")).count() <= 2 * ops.len());
        let seconds = (received.iter().copied().max().unwrap() - ops.iter().copied().min().unwrap()).max(1) as f64 / 1000.;
        assert!(received.len() as f64 / seconds > 100., "{} deliveries in {seconds:.2}s", received.len());
    }

    #[test]
    fn test_a_dedicated_hub_worker_delivers_to_every_member() {
        if !stock_ready() { return; }
        let stock = Stock::new();
        let (ids, argv) = fanout(&stock, 200, true);
        let report = run_stock(&argv);
        let worker = &report["hub"]["worker"];
        assert_eq!(field(stopped(&report, "m0000"), "recipients"), 199);
        for id in &ids {
            assert_ne!(&report[id]["worker"], worker);
        }
        for id in &ids[1..] {
            assert!(has(stopped(&report, id), "text", "all"));
            assert_eq!(stock.journal(id).iter().filter(|row| has(row, "name", "channel_msg")).count(), 1);
        }
    }

    fn grid_hub(n: usize) -> (Vec<String>, Vec<(String, Vec<String>)>, Value) {
        let ids: Vec<String> = (0..n).map(|i| format!("m{i:04}")).collect();
        let Value::Object(block) = json!({"enabled": true, "fullFleetChannel": true,
            "groups": [{"name": "grid", "grid": 45}], "allow": ["create", "join", "leave", "list"]}) else { unreachable!("channels block") };
        let starting = multiplet_spec::channels::memberships(&ids, &block).unwrap();
        let members = multiplet_spec::channels::by_channel(&starting);
        let hub = hub(false, json!({"members": members}));
        (ids, starting, hub)
    }

    fn channels_of<'a>(starting: &'a [(String, Vec<String>)], id: &str) -> &'a [String] {
        &starting.iter().find(|(agent, _)| agent == id).unwrap().1
    }

    fn grid_rows(starting: &[(String, Vec<String>)]) -> Vec<String> {
        let mut rows: Vec<String> = starting.iter().flat_map(|(_, names)| names.iter().filter(|name| name.starts_with("grid-r")).cloned()).collect();
        rows.sort();
        rows.dedup();
        rows
    }

    #[test]
    fn grid_hub_has_stable_membership_and_channel_names() {
        let (ids, starting, hub) = grid_hub(2048);
        let (_, _, hub_again) = grid_hub(2048);
        let members = hub.get("props").unwrap().get("members").unwrap();
        assert_eq!(members.as_object().unwrap().len(), 91);
        assert_eq!(channels_of(&starting, &ids[0]).to_vec(), ["full_fleet", "grid-r00", "grid-c00"].map(str::to_string));
        assert_eq!(channels_of(&starting, &ids[1]).to_vec(), ["full_fleet", "grid-r01", "grid-c01"].map(str::to_string));
        assert_eq!(channels_of(&starting, &ids[2]).to_vec(), ["full_fleet", "grid-r02", "grid-c02"].map(str::to_string));
        let rows = grid_rows(&starting);
        assert_eq!(rows.len(), 43);
        assert_eq!(rows.first().map(String::as_str), Some("grid-r00"));
        assert_eq!(rows.last().map(String::as_str), Some("grid-r42"));
        assert_eq!(members, hub_again.get("props").unwrap().get("members").unwrap());
    }

    fn session_agents_start(t: &Stock) -> Vec<String> {
        let (ids, starting, hub) = grid_hub(2048);
        let source = String::from(r##"import {SessionAgent} from "SESSION";
export function Main(props) { return SessionAgent(props); }"##).replace("SESSION", &session());
        let mut agents: Vec<Value> = ids[..3].iter().map(|i| json!({
            "id": i,
            "props": {
                "id": i,
                "task": "Work",
                "home_vm": null,
                "channel_hub": "hub",
                "channels": {"enabled": true, "join": channels_of(&starting, i)},
            },
        })).collect();
        agents.push(hub);
        t.run_app(&source, agents, Run::default())
    }

    #[test]
    fn test_session_agents_start_in_their_assigned_channels_without_asking() {
        if !stock_ready() { return; }
        let stock = Stock::new();
        let report = run_stock(&session_agents_start(&stock));
        assert_eq!(report.len(), 4);
        for (id, agent) in &report {
            if id != "hub" { assert!(field(agent, "turns") >= 1, "{id}: {agent}"); }
        }
        assert!(op_clocks(&stock).is_empty());
    }

    fn hub_op_time_ops_handled(t: &Stock) -> Vec<String> {
        let (ids, starting, hub) = grid_hub(2048);
        let rows = grid_rows(&starting);
        let source = String::from(r##"import {channelAsk} from "CHANNELS";
export function Main({id, rows}) {
  useEffect(() => {
    const run = async () => {
      const ops = [];
      for (let i = 0; i < 10; i++) {
        const op = ["join", "create", "list", "join", "send"][i % 5];
        const channel = op == "create" ? id + "-side-" + i : op == "send" ? id + "-side-1" : op == "list" ? null : rows[i % rows.length];
        ops.push(channelAsk("hub", op, op == "send" ? {channel, text: "hi"} : channel ? {channel} : {}));
      }
      const out = await Promise.all(ops);
      harness.stop({ok: out.filter(r => r.ok).length, sizes: out.map(r => JSON.stringify(r).length)});
    };
    run().catch(e => harness.stop({test_error: e.message}));
  }, []);
  return <box>{id}</box>;
}"##).replace("CHANNELS", &channels());
        let senders = &ids[..40];
        let mut agents: Vec<Value> = senders.iter().enumerate().map(|(j, i)| {
            let at = j % rows.len();
            let rotated: Vec<String> = rows[at..].iter().chain(rows[..at].iter()).cloned().collect();
            json!({"id": i, "model": null, "props": {"id": i, "rows": rotated}})
        }).collect();
        agents.push(hub);
        t.run_app(&source, agents, Run { max_wall_s: 240, ..Run::default() })
    }

    #[test]
    fn test_hub_op_time_does_not_grow_with_ops_handled() {
        if !stock_ready() { return; }
        let stock = Stock::new();
        let report = run_stock(&hub_op_time_ops_handled(&stock));
        assert_eq!(report.len(), 41);
        for id in report.keys().filter(|id| *id != "hub") {
            let outcome = stopped(&report, id);
            assert_eq!(field(outcome, "ok"), 10);
            let sizes = outcome["sizes"].as_array().unwrap();
            assert!(sizes.iter().all(|size| size.as_i64().unwrap() < 4096));
        }
        let clocks = op_clocks(&stock);
        assert_eq!(clocks.len(), 400);
        let times = timings(&clocks, 4);
        assert!((times[3] - times[0]) / 300. < 0.2, "{times:?}");
    }

    fn hub_op_time_history(t: &Stock) -> Vec<String> {
        let (ids, starting, hub) = grid_hub(2048);
        let rows = grid_rows(&starting);
        let source = String::from(r##"import {channelAsk} from "CHANNELS";
export function Main({id, rows}) {
  useEffect(() => {
    const run = async () => {
      const sizes = [];
      let ok = 0;
      for (let i = 0; i < 1600; i++) {
        const op = ["create", "join", "send", "list"][i % 4];
        const channel = op == "create" ? id + "-side-" + i : op == "send" ? id + "-side-0" : rows[i % rows.length];
        const r = await channelAsk("hub", op, op == "send" ? {channel, text: "steady " + i} : {channel});
        if (r.ok) ok += 1;
        if (op == "join") sizes.push(JSON.stringify(r).length);
      }
      harness.stop({ok, first: sizes[0], last: sizes[sizes.length - 1]});
    };
    run().catch(e => harness.stop({test_error: e.message}));
  }, []);
  return <box>{id}</box>;
}"##).replace("CHANNELS", &channels());
        let agents = vec![
            json!({"id": &ids[0], "model": null, "props": {"id": &ids[0], "rows": rows}}),
            hub,
        ];
        t.run_app(&source, agents, Run { max_wall_s: 400, ..Run::default() })
    }

    #[test]
    fn test_hub_op_time_does_not_grow_with_history() {
        if !stock_ready() { return; }
        let stock = Stock::new();
        let report = run_stock(&hub_op_time_history(&stock));
        let id = report.keys().find(|id| *id != "hub").unwrap();
        let outcome = stopped(&report, id);
        assert_eq!(field(outcome, "ok"), 1600);
        assert!((field(outcome, "last") - field(outcome, "first")).abs() < 16);
        let times = timings(&op_clocks(&stock), 10);
        assert!(times[9] < 1.35 * times[0], "{times:?}");
    }

    fn view_image_module(t: &Stock) -> Vec<String> {
        let script = std::fs::read_to_string(stock::node().join("apps/affordance/views/multiplet/tools/view_image.sh")).unwrap();
        let generated = std::fs::read_to_string(stock::views().join("multiplet/tools/view_image_script.tsx")).unwrap();
        let needle = script.lines().map(str::trim).find(|line| line.len() > 24 && line.chars().all(|c| c.is_ascii() && c != '"' && c != '\\')).unwrap();
        assert!(generated.contains("export const script") && generated.contains(needle));
        let source = String::from(r##"import {viewImage} from "VIEW";
export function Main() {
  useEffect(() => {
    const vm = harness.machine.get(harness.machines[0]);
    viewImage(vm)({path: "missing.png"}).then(missing => harness.stop({missing}))
      .catch(e => harness.stop({test_error: e.message}));
  }, []);
  return <box>viewer</box>;
}"##).replace("VIEW", &text(&stock::views().join("multiplet/tools/view_image.tsx")));
        t.run_app(&source, vec![json!({"id": "viewer", "model": null})], Run { machines: Some(t.home()), ..Run::default() })
    }

    #[test]
    fn test_view_image_module_runs_its_shipped_script() {
        if !stock_ready() { return; }
        let stock = Stock::new();
        let report = run_stock(&view_image_module(&stock));
        assert!(has(stopped(&report, "viewer"), "missing", "error: no such file: missing.png"));
    }

    fn guest_process_file_wait(t: &Stock) -> Vec<String> {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir(t.root.join("bin")).unwrap();
        std::fs::copy(stock::node().join("platform/guest/aff-watch"), t.root.join("bin/aff-watch")).unwrap();
        std::fs::set_permissions(t.root.join("bin/aff-watch"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let source = String::from(r##"import {waitGuest} from "GUEST";
export function Main({id}) {
  useEffect(() => {
    const run = async () => {
    const vm = harness.machines.length ? harness.machine.get(harness.machines[0]) : null;
    if (id == "peer") {
      await harness.wait({ms: 5000, events: ["ready"]});
      await harness.wait({ms: 50});
      await harness.send("watcher", {text: "wake"});
      harness.stop("sent");
      return;
    }
    const proc = await harness.machine.call({cmd: "sleep 0.2 >/dev/null 2>&1 & echo $!"});
    const processResult = await waitGuest(vm, `pid ${proc.output.trim()}`, 3);
    if (processResult == "wait timed out" || processResult.startsWith("error:")) throw new Error(processResult);
    await harness.machine.call({cmd: "printf before > watched"});
    const stat = await harness.machine.call({cmd: "aff-watch stat watched"});
    const token = JSON.parse(stat.output).token;
    await harness.machine.call({cmd: "(sleep 0.2; printf after > watched) >/dev/null 2>&1 &"});
    const fileResult = await waitGuest(vm, `file watched --since ${token}`, 3);
    if (fileResult == "wait timed out" || fileResult.startsWith("error:")) throw new Error(fileResult);
    await harness.send("peer", {}, {event: "ready"});
    const wake = await waitGuest(vm, "file never-written --since missing", 3);
    if (wake != "woken by a new message") throw new Error(wake);
    if (await waitGuest(vm, "pid 1", 0) != "wait timed out") throw new Error("timeout failed");
    harness.stop({process: processResult, file: fileResult, wake});
    };
    run().catch(e => harness.stop({test_error: e.message}));
  }, []);
  return <box>{id}</box>;
}"##).replace("GUEST", &text(&stock::views().join("multiplet/tools/guest.tsx")));
        let agents = vec![
            json!({"id": "watcher", "model": null, "props": {"id": "watcher"}}),
            json!({"id": "peer", "model": null, "props": {"id": "peer"}, "machines": []}),
        ];
        t.run_app(&source, agents, Run { machines: Some(t.home()), ..Run::default() })
    }

    #[test]
    fn test_guest_process_file_wait_and_message_wake() {
        if !stock_ready() { return; }
        let stock = Stock::new();
        let report = run_stock(&guest_process_file_wait(&stock));
        assert!(has(stopped(&report, "watcher"), "wake", "woken by a new message"));
    }
}

fn guest_post(root: &Path, call: &Value) -> Value {
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_outbox_post"))
        .arg(root).arg("/shared")
        .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped())
        .spawn().unwrap();
    std::io::Write::write_all(&mut child.stdin.take().unwrap(), &serde_json::to_vec(call).unwrap()).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    serde_json::from_str(std::str::from_utf8(&output.stdout).unwrap()).unwrap()
}

#[test]
fn test_publish_lands_in_outbox_with_reply_to_and_author_stamping() {
    use harness::doc::OperatorRequest;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("outbox");
    let posted = harness::outbox::append_request(&root, "Please inspect metrics", &json!({"targets": ["worker-0"]}), "req-42", "op-key-1").unwrap();
    assert_eq!((posted.seq, posted.duplicate), (1, false));
    let batch = [OperatorRequest { request_id: "req-43".into(), text: "Follow up".into(), targets: vec!["worker-0".into()] }];
    let seqs = harness::outbox::append_operator_requests(&root, &batch, false).unwrap();
    assert_eq!(seqs, vec![2]);
    assert_eq!(seqs, harness::outbox::append_operator_requests(&root, &batch, false).unwrap());
    let call = json!({"client": {"id": "00000000-0000-0000-0000-000000000000", "name": "worker-0"}, "call": "task-1", "args": {"kind": "result", "text": "Metrics inspected", "reply_to": "req-42", "files": ["/shared/report.md"]}});
    let first = guest_post(&root, &call);
    assert_eq!((first["seq"].as_i64(), first["duplicate"].as_bool()), (Some(3), Some(false)));
    let retry = guest_post(&root, &call);
    assert_eq!((retry["seq"].as_i64(), retry["duplicate"].as_bool()), (Some(3), Some(true)));

    let log = std::fs::read_to_string(root.join("log.jsonl")).unwrap();
    let entries: Vec<Value> = log.lines().filter(|line| !line.is_empty()).map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(entries.len(), 3);
    assert_eq!((entries[0]["agent"].as_str(), entries[0]["request_id"].as_str(), entries[0]["text"].as_str(), entries[0]["seq"].as_i64()), (Some("operator"), Some("req-42"), Some("Please inspect metrics"), Some(1)));
    assert_eq!((entries[1]["request_id"].as_str(), entries[1]["seq"].as_i64()), (Some("req-43"), Some(2)));
    assert_eq!((entries[2]["agent"].as_str(), entries[2]["reply_to"].as_str(), entries[2]["text"].as_str(), entries[2]["seq"].as_i64()), (Some("worker-0"), Some("req-42"), Some("Metrics inspected"), Some(3)));

    let spoof = guest_post(&root, &json!({"client": {"id": "00000000-0000-0000-0000-000000000000", "name": "operator"}, "call": "t2", "args": {"kind": "result", "text": "spoof"}}));
    assert!(spoof["error"]["message"].as_str().unwrap_or("").contains("operator"));
    for bad_call in [
        json!({"client": {"id": "00000000-0000-0000-0000-000000000000", "name": "worker-0"}, "call": "t3", "args": {"kind": "request", "text": "spoof"}}),
        json!({"client": {"id": "00000000-0000-0000-0000-000000000000", "name": "worker-0"}, "call": "t4", "args": {"kind": "result", "text": "x", "agent": "someone-else"}}),
        json!({"client": {"id": "00000000-0000-0000-0000-000000000000", "name": "worker-0"}, "call": "t5", "args": {"kind": "result", "text": "x", "files": ["/etc/passwd"]}}),
    ] {
        let res = guest_post(&root, &bad_call);
        assert!(res.get("error").is_some(), "expected refusal for {bad_call}, got {res}");
    }
}
