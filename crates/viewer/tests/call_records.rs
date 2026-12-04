//! What the run view answers about a live run, byte for byte, from captures in each
//! provider's shape (chat completions, Anthropic Messages, OpenAI Responses, a local
//! server's `meta_info`, errors, cancellations, no response), an agent known only by its
//! journal, the tools, clocks and admission waits its trace records, the deliveries its
//! journal records, a run folder as an older release wrote it (captures only), and the
//! archive packed from the run:
//! ``CALL_RECORDS_RECORD=1`` writes them again.
use multiplet_viewer::viewer::{respond, Query, Viewer};
use std::path::Path;

const RECORDED: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/call_records.txt");
const T0: f64 = 1_795_550_000.0;

fn replies() -> Vec<&'static str> {
    vec![
        r#"{"Ok":[200,{"id":"c1","object":"chat.completion","model":"hosted-large","choices":[{"index":0,"message":{"role":"assistant","content":"café ✓ 日本","reasoning_content":"think \"quoted\"","tool_calls":[{"id":"t1","type":"function","function":{"name":"bash","arguments":"{\"cmd\":\"ls -la\"}"}},{"id":"t2","type":"function","function":{"name":"edit","arguments":"not json"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":1200,"completion_tokens":30,"prompt_tokens_details":{"cached_tokens":1000,"cache_write_tokens":5},"cost_microdollars":42}}]}"#,
        r#"{"Ok":[200,{"object":"chat.completion","model":"","choices":[{"message":{"content":"","reasoning":"r"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":2}}]}"#,
        r#"{"Ok":[200,{"choices":[{"message":{"content":"hi"},"finish_reason":"length"}]}]}"#,
        r#"{"Ok":[200,{"choices":[],"model":"m","usage":{}}]}"#,
        r#"{"Ok":[200,{"choices":[{"message":{"content":"x"},"finish_reason":"stop"}],"usage":{"prompt_tokens":200000,"completion_tokens":100,"prompt_tokens_details":{"cached_tokens":150000}}}]}"#,
        r#"{"Ok":[200,{"choices":[{"message":{"content":"y","tool_calls":[{"function":{"name":"bash","arguments":{"cmd":"pwd"}}}]}}],"usage":{"prompt_tokens":3,"cache_read_input_tokens":9,"completion_tokens":1.0}}]}"#,
        r#"{"Ok":[200,{"type":"message","model":"claude-x","content":[{"type":"thinking","thinking":"plan"},{"type":"text","text":"first"},{"type":"tool_use","id":"u1","name":"read","input":{"path":"/tmp/é"}},{"type":"text","text":"second"}],"stop_reason":"tool_use","usage":{"input_tokens":10,"cache_creation_input_tokens":100,"cache_read_input_tokens":1000,"output_tokens":5}}]}"#,
        r#"{"Ok":[200,{"type":"message","content":[],"stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":1,"total_cost_microdollars":7}}]}"#,
        r#"{"Ok":[200,{"type":"message","content":[{"type":"text","text":"z"}],"stop_reason":"end_turn","usage":{"cache_read_input_tokens":0,"input_tokens":null}}]}"#,
        r#"{"Ok":[200,{"object":"response","model":"gpt-x","status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[{"type":"reasoning","summary":[{"type":"summary_text","text":"s1"},{"type":"summary_text","text":"s2"}]},{"type":"message","content":[{"type":"output_text","text":"answer"},{"type":"refusal","text":"no"}]},{"type":"function_call","name":"grep","arguments":"{\"q\":\"x\"}"}],"usage":{"input_tokens":2000,"input_tokens_details":{"cached_tokens":1800},"output_tokens":50}}]}"#,
        r#"{"Ok":[200,{"object":"response","status":"completed","output":[{"type":"reasoning","summary":[],"content":[{"type":"reasoning_text","text":"deep"}]},"junk"],"usage":{"input_tokens":5,"output_tokens":1,"input_tokens_details":null}}]}"#,
        r#"{"Ok":[200,{"object":"response","status":"incomplete","output":[]}]}"#,
        r#"{"Ok":[200,{"text":"local reply","meta_info":{"finish_reason":{"type":"length","length":512},"prompt_tokens":700,"cached_tokens":600,"completion_tokens":512,"queue_time":0.12345}}]}"#,
        r#"{"Ok":[200,{"text":"q","meta_info":{"finish_reason":"stop","prompt_tokens":7,"completion_tokens":1,"queue_time":9.5}}]}"#,
        r#"{"Ok":[200,{"meta_info":{"queue_time":-1}}]}"#,
        r#"{"Ok":[429,{"error":{"message":"rate limited","type":"rate_limit"}}]}"#,
        r#"{"Ok":[502,"bad gateway"]}"#,
        r#"{"Err":"cancelled: the fleet stopped "}"#,
        r#"{"Err":{"kind":"timeout","after_s":600}}"#,
        r#"{"Err":"connection reset"}"#,
        r#"{"Something":1}"#,
        r#"{}"#,
        r#"{"Ok":[200,{"text":"later ✓","meta_info":{"finish_reason":"stop","prompt_tokens":9,"completion_tokens":2,"queue_time":0.5}}]}"#,
    ]
}

fn write(path: &Path, data: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, data).unwrap();
}

fn write_at(path: &Path, data: &[u8], at: f64) {
    write(path, data);
    let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs_f64(at);
    std::fs::File::options().write(true).open(path).unwrap().set_modified(when).unwrap();
}

/// One agent's captures, one per reply shape, then a request with no response; the prompt
/// grows by a message each call (chat ``messages``, or Responses ``input`` when asked).
fn write_captures(dir: &Path, client: &str, input_key: &str) {
    let mut messages = vec![r#"{"role":"system","content":"you are ü"}"#.to_string()];
    let shapes = replies();
    for k in 0..=shapes.len() {
        messages.push(format!(r#"{{"role":"user","content":"step {k} é"}}"#));
        let at = T0 + k as f64 * 10.0;
        let rid = format!("rq-{k:02}");
        let model = match k % 4 { 3 => "", 1 => r#""model":{"n":"ü"},"#, _ => r#""model":"asked-model","# };
        let body = format!(r#"{{"at":{at:.3},"request_id":"{rid}","client":"{client}","tag":{},"data":{{"body":{{{model}"{input_key}":[{}]}}}}}}"#,
                           if k == 1 { r#""summary""# } else { "null" }, messages.join(","));
        write_at(&dir.join(format!("{rid}.request.json")), body.as_bytes(), at);
        if let Some(result) = shapes.get(k) {
            let response = format!(r#"{{"at":{:.3},"request_id":"{rid}","data":{{"seconds":6.25,"result":{result}}}}}"#, at + 6.25);
            write_at(&dir.join(format!("{rid}.response.json")), response.as_bytes(), at + 6.25);
        }
    }
}

/// A run folder as Affordance writes it (contract 9): two agents with instances, one with
/// captures and a trace, one known only by its journal's replies; profile prices.
fn write_run(root: &Path) {
    write(&root.join("current.json"), r#"{"name":"pinrun","phase":"running","created":"2026-11-25T08:00:00Z"}"#.as_bytes());
    write(&root.join("agents/run.json"), br#"{"contract":9}"#);
    write(&root.join("runtime/models.json"), br#"{"profiles":{"big":{"prices":{"input":3,"cacheRead":0.3,"cacheWrite":3.75,"output":15,"longContext":{"above":100000,"input":6,"output":22.5}}},"free":{}},"agents":{"team/worker-01":"big"},"bindings":{"default":"free"}}"#);
    let names = ["team/worker-01", "team/worker-02"];
    for (a, name) in names.iter().enumerate() {
        let dir = root.join(format!("agents/instances/01a20f36-0000-7000-8000-00000000000{a}"));
        let record = format!(r#"{{"id":"{name}","props":{{"home_vm":"vm-0{a}"}},"env":{{}},"max_new":8192,"seed":1,"app":"/app/team.tsx","model":"default","start_ms":{},"pins":{{"contract":9,"app":"edac87f0","tokenizer":null,"model":"0855c859"}},"incarnation":{}}}"#,
                             (T0 * 1000.0) as i64, 1795551572836000001u64 + a as u64);
        write(&dir.join("instance.json"), record.as_bytes());
        let mut journal = String::new();
        let mut trace = String::new();
        for k in 0..6u64 {
            let ms = (T0 * 1000.0) as u64 + k * 10_000;
            journal.push_str(&format!(r#"{{"input":"batch","inputs":[{{"input":"result","task":{k},"outcome":{{"Ok":"done"}},"clock_ms":{ms}}},{{"input":"event","name":"message","payload":{{"from":"{}","text":"hello {k} ✓"}},"clock_ms":{}}}]}}"#, names[1 - a], ms + 1));
            journal.push('\n');
            if k == 2 {
                journal.push_str(&format!(r#"{{"input":"event","name":"channel_msg","payload":{{"channel":"all","text":"note"}},"clock_ms":{}}}"#, ms + 2));
                journal.push('\n');
            }
            journal.push_str(&format!(r#"{{"input":"reply","task":{k},"ids":[1,2,3],"cut_off":{},"clock_ms":{},"prompt":"{:064x}"}}"#, k == 4, ms + 6000, k + 1));
            journal.push('\n');
            if k == 1 {
                // a reply with no clock and no prompt hash; an aborted one with the server's timing
                journal.push_str("{\"input\":\"reply\",\"task\":99,\"ids\":[],\"cut_off\":false,\"clock_ms\":0}\n");
                journal.push_str(&format!("{{\"input\":\"reply\",\"task\":98,\"ids\":[7],\"cut_off\":true,\"clock_ms\":{},\"aborted\":true,\"server\":{{\"cached_tokens\":null,\"ms\":5,\"wall_ms\":{}}}}}\n", ms + 6500, ms + 6505));
            }
            let turn = k + 1;
            trace.push_str(&format!("{{\"t\":\"clock\",\"at_ms\":{ms},\"wall_ms\":{}}}\n", ms + 5));
            trace.push_str(&format!("{{\"t\":\"render\",\"turn\":{turn},\"task\":{k},\"at_ms\":{ms}}}\n"));
            let queue = if k % 2 == 0 { format!(r#","harness_queue_ms":{}"#, 1500 + k) } else { String::new() };
            trace.push_str(&format!("{{\"t\":\"generate\",\"task\":{k},\"at_ms\":{ms}{queue},\"request_id\":\"rq-{k:02}\"}}\n"));
            trace.push_str(&format!("{{\"t\":\"tool\",\"turn\":{turn},\"tool\":\"bash\",\"ms\":250,\"status\":\"ok\",\"at_ms\":{}}}\n", ms + 7000));
            if k == 0 {
                trace.push_str(&format!("{{\"t\":\"tool\",\"turn\":{turn},\"tool\":\"edit\",\"status\":{{\"error\":\"denied\"}},\"at_ms\":{}}}\n", ms + 6500));
            }
            if k == 3 {
                // odd lines: a list, a clock with no number, a tool with a string time, a
                // fractional clock, a negative queue
                trace.push_str("[\"tool\",\"render\"]\n{\"t\":\"clock\",\"at_ms\":1,\"wall_ms\":\"soon\"}\n");
                trace.push_str(&format!("{{\"t\":\"tool\",\"turn\":{turn},\"tool\":\"grep ü\",\"ms\":\"x\",\"at_ms\":{}.5}}\n", ms + 6800));
                trace.push_str(&format!("{{\"t\":\"generate\",\"task\":{k},\"at_ms\":{ms}.25,\"harness_queue_ms\":-3,\"request_id\":\"rq-{k:02}\"}}\n"));
            }
        }
        // two local server replies (their own queue time) with the trace's clock and tool,
        // and for the first an admission wait as well
        for k in [12u64, 22] {
            let ms = (T0 * 1000.0) as u64 + k * 10_000;
            let queue = if k == 12 { r#","harness_queue_ms":2500"# } else { "" };
            trace.push_str(&format!("{{\"t\":\"render\",\"turn\":{},\"task\":{k},\"at_ms\":{ms}}}\n", k + 1));
            trace.push_str(&format!("{{\"t\":\"generate\",\"task\":{k},\"at_ms\":{ms}{queue},\"request_id\":\"rq-{k}\"}}\n"));
            trace.push_str(&format!("{{\"t\":\"tool\",\"turn\":{},\"tool\":\"bash\",\"ms\":250,\"status\":\"ok\",\"at_ms\":{}}}\n", k + 1, ms + 7000));
        }
        write(&dir.join("journal.jsonl"), journal.as_bytes());
        write(&dir.join("trace.jsonl"), trace.as_bytes());
    }
    write_captures(&root.join("requests/i-team_2fworker-01"), names[0], "messages");
    let commits: String = (0..4).map(|e| format!("{{\"epoch\":{e},\"journals\":{{\"team/worker-0{}\":[{},{}]}},\"stores\":{{}}}}\n", e % 2 + 1, 1795551572836000001u64 + e % 2, e * 100)).collect();
    write(&root.join("agents/commit.jsonl"), commits.as_bytes());
    // the harness's observation, taken as the test runs (fresh; its time written at a fixed width, so the
    // run folder's byte count does not move with the clock's last digits): states for the run's agents,
    // one not on the map, one with no state
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
    write(&root.join("agents/observed.json"), format!(r#"{{"at":{now:.7},"agents":[{{"id":"team/worker-01","state":"tool","outstanding":1}},{{"id":"team/worker-02","state":"stopped"}},{{"id":"nobody","state":"model"}},{{"id":"wörker"}}]}}"#).as_bytes());
}

/// A run folder as an older release wrote it: captures only, no instances.
fn write_old_run(root: &Path) {
    write_captures(&root.join("requests/i-old_2fagent"), "old/agent", "input");
    // a run record with an empty name (the folder's is shown), a numeric created time, no phase
    write(&root.join("current.json"), format!(r#"{{"name":"","created":{},"uid":"ü"}}"#, T0 - 9.75).as_bytes());
    // an observation with no time (the file's is taken) and an agent with no state
    write(&root.join("agents/observed.json"), br#"{"at":0,"agents":[{"id":"old/agent"}]}"#);
}

/// Answers that count up to the time they were asked (a live run's ``now``, its duration
/// and agent hours so far, its chunks) read 0; its telemetry, the chunks the run spans; its
/// message offsets (one entry per chunk up to the time asked), without the repeats of the last.
fn untimed(value: &mut serde_json::Value) -> bool {
    let mut timed = false;
    match value {
        serde_json::Value::Object(d) => for (k, v) in d.iter_mut() {
            if k == "message_offsets" {
                if let Some(items) = v.as_array_mut() {
                    while items.len() > 1 && items[items.len() - 1] == items[items.len() - 2] {
                        items.pop();
                        timed = true;
                    }
                }
            } else if k == "telemetry" {
                // one entry per chunk up to the time asked: the run lies in the first
                for series in v.as_object_mut().into_iter().flat_map(|t| t.values_mut()) {
                    if let Some(items) = series.as_array_mut().filter(|s| s.len() > 2) {
                        items.truncate(2);
                        timed = true;
                    }
                }
            } else if matches!(k.as_str(), "now" | "duration" | "agentHours" | "chunks") && v.is_number() {
                *v = 0.into();
                timed = true;
            } else {
                timed |= untimed(v);
            }
        },
        serde_json::Value::Array(items) => for v in items { timed |= untimed(v); },
        _ => {}
    }
    timed
}

fn answers(viewer: &Viewer, agents: &[&str]) -> String {
    let q = |pairs: &[(&str, &str)]| -> Query { pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect() };
    let mut asks = vec![("live", q(&[("since", "0")])), ("map/summary", q(&[])), ("metrics", q(&[])), ("map/matrix", q(&[])),
                        ("map/messages", q(&[])), ("search", q(&[("q", "café")])), ("search", q(&[("q", "step 3")]))];
    for agent in agents {
        asks.push(("map/agent", q(&[("id", agent)])));
        asks.push(("map/transcript", q(&[("agent", agent), ("seq0", "0")])));
        asks.push(("map/transcript", q(&[("agent", agent), ("seq0", "3"), ("seq1", "9"), ("brief", "1")])));
        asks.push(("map/transcript", q(&[("agent", agent), ("t0", "50"), ("t1", "150")])));
    }
    asks.push(("map/tiles", q(&[("blocks", "0, 1,x,0"), ("c0", "0"), ("c1", "1"), ("labels", "1")])));
    asks.push(("map/tiles", q(&[("blocks", "0"), ("c0", "-3"), ("c1", "0")])));
    if viewer.live.is_none() {
        asks.push(("map/texture", q(&[("level", "256"), ("a0", "0"), ("a1", "1")])));
        asks.push(("map/texture", q(&[("level", "256"), ("b0", "2"), ("b1", "9")])));
    }
    let mut text = String::new();
    for (name, q) in asks {
        let r = respond(viewer, name, &q, false).unwrap();
        let key: Vec<String> = q.iter().map(|(k, v)| format!("{k}={v}")).collect();
        let mut body = String::from_utf8_lossy(&r.body).into_owned();
        if let Ok(mut d) = serde_json::from_str(&body) {
            if untimed(&mut d) {
                body = serde_json::to_string(&d).unwrap();
            }
        }
        if r.content_type == "application/octet-stream" {
            body = format!("{:?} {}", r.headers, r.body.iter().map(|b| format!("{b:02x}")).collect::<String>());
        }
        text.push_str(&format!("{name}?{} {}\t{body}\n", key.join("&"), r.status));
    }
    text
}

/// A packed run's index rows of its calls and its saved files (the calls, the map), byte
/// for byte, its agents' usage, and the map rebuilt from the archive as for one packed by
/// a release that saved no map: what the console reads.
fn index_and_map(path: &Path) -> String {
    let archive = multiplet_archive::reader::Archive::open_local(path).unwrap();
    let manifest = archive.manifest().unwrap();
    let mut text = format!("agents {} totals {}\n", manifest["agents"], manifest["totals"]);
    let rows = archive.with_db(|db| multiplet_archive::reader::rows(db, "SELECT * FROM calls ORDER BY rowid", &[])).unwrap();
    text.extend(rows.iter().map(|row| format!("calls\t{row}\n")));
    let saved = archive.reader.entries(".multiplet/derived/").map(|row| row.unwrap())
        .filter(|entry| entry.get("kind").is_none_or(|k| k == "file"))
        .map(|entry| (entry["path"].to_string(), archive.reader.read(&entry, None).unwrap()));
    let rebuilt = multiplet_viewer::viewer::mapbuilder::from_archive(&archive).unwrap().into_iter().map(|(p, data)| (format!("rebuilt {p}"), data));
    for (file, data) in saved.collect::<Vec<_>>().into_iter().chain(rebuilt) {
        let body = match std::str::from_utf8(&data) {
            Ok(utf8) => format!("{utf8:?}"),
            Err(_) => format!("sha256 {:x}", <sha2::Sha256 as sha2::Digest>::digest(&data)),
        };
        text.push_str(&format!("{file} {}\t{body}\n", data.len()));
    }
    text
}

/// The fleet map's short form of calls as the live view, journals and archives hold them:
/// content that is not text, messages with no role, non-ASCII text past the cut, no prompt,
/// no reply, empty records.
fn briefs(root: &Path, folder: &Path) -> String {
    let long = "é✓日x".repeat(600);
    let records = [
        r#"{}"#.to_string(),
        format!(r#"{{"seq":3,"agent":"a/ü","request_id":"r","at":1795550000.000,"seconds":6.250,"model":"m","status":"200","tokens":{{"input":3,"cached":null,"output":1}},"cost_microdollars":1.0,"error":null,"prompt":{{"from":1,"total":6,"messages":[{{"role":"user","content":[{{"type":"text","text":"x"}}]}},{{"role":"assistant","content":null,"tool_calls":[{{"id":"c"}}]}},{{"content":"no role ü"}},{{"type":"function_call_output","output":"o"}},{{"role":"user","content":"{long}"}},{{"role":"tool","content":7}}]}},"reply":{{"text":"hi ✓","reasoning":"r","tool_calls":[{{"name":"bash","arguments":{{"cmd":"ls"}}}}]}},"source":{{"path":"p"}}}}"#),
        r#"{"seq":2,"agent":"j","at":1.0,"seconds":null,"tokens":{"output":2,"input":5,"cache_write":3,"cached":1},"error":null,"prompt":{"sha256":"ab"},"reply":{"text":"t","tool_calls":[]}}"#.to_string(),
        r#"{"seq":4,"agent":"n","at":0,"status":"no_response","tokens":{},"error":{"kind":"timeout","after_s":600},"prompt":null,"reply":null}"#.to_string(),
        r#"{"agent":"e","at":1e3,"tokens":{"input":1},"prompt":{"messages":[]},"reply":{"text":null}}"#.to_string(),
        r#"{"seq":5,"prompt":{"from":0,"total":1,"messages":[{"role":"system","content":""}]},"reply":{"text":"","tool_calls":null},"error":"connection reset"}"#.to_string(),
    ];
    let agent = "team/worker-01";
    let path = ".multiplet/derived/test-briefs.jsonl";
    multiplet_archive::runpack::pack(root, folder, &Default::default(), &|| {}, |writer, root, agents, run, totals| {
        let analysis = multiplet_viewer::archive_analysis::analyze(writer, root, agents, run, totals, &[])?;
        let input = records.join("\n");
        writer.derived(path, &mut input.as_bytes(), input.len() as u64)?;
        for line in 1..=records.len() {
            writer.index().execute("INSERT INTO calls(agent,seq,path,line) VALUES(?,?,?,?)", rusqlite::params![agent, 10000 + line, path, line]).unwrap();
        }
        Ok(analysis)
    }).unwrap();
    let viewer = Viewer::open(folder).unwrap();
    let q = [("agent", agent), ("brief", "1"), ("seq0", "10001"), ("seq1", "10006")].map(|(k,v)| (k.into(), v.into())).into();
    let reply = respond(&viewer, "map/transcript", &q, false).unwrap();
    assert_eq!(reply.status, 200);
    let rows: Vec<serde_json::Value> = serde_json::from_slice(&reply.body).unwrap();
    rows.iter().map(|row| format!("brief {row}\n")).collect()
}

/// What the fleet map reads from a call's prompt, call by call of one agent: the messages it
/// received, its context compactions and summaries, and the events it drew.
fn prompt_reads() -> String {
    use multiplet_viewer::viewer::{calls::CallRecord, mapbuilder::{MapBuilder, Member}};
    let prompts = [
        r#"{"from":0,"total":10,"messages":[{"role":"user","content":"[message from b] hi [message from c] é"},{"role":"system","content":"[message from s]"}]}"#,
        r#"{"from":3,"total":5,"messages":[{"role":"user","content":[{"type":"text","text":"[message from x]"}]},{"role":"assistant","content":"[Context maintenance] ü"}]}"#,
        r#"{"from":null,"total":0,"maintenance":true,"messages":[]}"#,
        r#"{"sha256":"ab"}"#,
        r#"null"#,
        r#"{"from":4,"total":6,"messages":[{"content":"[message from z]"},{"role":"user","content":"[message from y] ✓"}]}"#,
        r#"{"from":1,"total":3,"messages":[{"role":"user","content":[{"type":"text","text":"[Context maintenance]"}]}]}"#,
    ];
    let mut map = MapBuilder::new(&[Member { id: "a".into(), ..Default::default() }], vec![]);
    let mut out = String::new();
    for (k, prompt) in prompts.iter().enumerate() {
        let reply = match k { 4 => "null".into(), 5 => r#"{"text":"t","tool_calls":[{"name":"bash","arguments":{"cmd":"ls"}}]}"#.into(), _ => format!(r#"{{"text":"reply {k}","tool_calls":[]}}"#) };
        let record = format!(r#"{{"seq":{},"agent":"a","at":{},"seconds":1.5,"status":"200","prompt":{prompt},"reply":{reply}}}"#, k + 1, 1000 + k * 10);
        map.add("a", &serde_json::from_str::<CallRecord>(&record).unwrap());
        let p = &map.by["a"];
        out.push_str(&format!("map {k} {} {} {} {} {:?}\n", p.received, p.compactions, p.summaries, p.previous_total, p.labels));
    }
    out
}

/// What the fleet map takes from journal deliveries as the harness writes them (a direct
/// message, a channel post fanned out to members with its request or an older release's
/// ``_msg``, events in a batch), and those it skips: a missing text, sender or clock, a
/// sender that uses tools, a recipient not on the map, other events and lines.
fn delivery_reads() -> String {
    use multiplet_viewer::viewer::{calls::deliveries, mapbuilder::{MapBuilder, Member}};
    let ids = ["a", "b", "c", "t"];
    let mut map = MapBuilder::new(&ids.map(|id| Member { id: id.into(), ..Default::default() }), vec![]);
    map.by.get_mut("t").unwrap().uses_tools = true;
    let long = "é✓日".repeat(300);
    let lines = [
        ("a", r#"{"input":"event","name":"message","payload":{"from":"b","text":"héllo ✓ 日本"},"clock_ms":1795550000123}"#.to_string()),
        ("a", r#"{"input":"event","name":"message","payload":{"from":"b"},"clock_ms":1795550001000}"#.into()),
        ("a", r#"{"input":"event","name":"message","payload":{"from":"b","text":7},"clock_ms":1795550001000}"#.into()),
        ("a", r#"{"input":"event","name":"message","payload":{"text":"no sender"},"clock_ms":1795550001000}"#.into()),
        ("a", r#"{"input":"event","name":"message","payload":{"from":"b","text":"no clock"}}"#.into()),
        ("a", r#"{"input":"event","name":"message","payload":{"from":"b","text":"zero clock"},"clock_ms":0}"#.into()),
        ("a", r#"{"input":"event","name":"message","payload":"text","clock_ms":1795550001000}"#.into()),
        ("a", r#"{"input":"event","name":"message","payload":{"from":"t","text":"from a tool user"},"clock_ms":1795550001000}"#.into()),
        ("x", r#"{"input":"event","name":"message","payload":{"from":"b","text":"to nobody"},"clock_ms":1795550001000}"#.into()),
        ("a", r#"{"input":"event","name":"wake","payload":{"from":"b","text":"other event"},"clock_ms":1795550001000}"#.into()),
        ("a", r#"{"input":"reply","name":"message","payload":{"from":"b","text":"not an event"},"clock_ms":1795550001000}"#.into()),
        ("a", format!(r#"{{"input":"event","name":"channel_msg","payload":{{"channel":"équipe","text":"{long}","from_member":"b","request":"17.5","from":"hub"}},"clock_ms":1795550002000.5}}"#)),
        ("c", format!(r#"{{"input":"event","name":"channel_msg","payload":{{"channel":"équipe","text":"{long}","from_member":"b","request":"17.5","from":"hub"}},"clock_ms":1795550002100}}"#)),
        ("b", r#"{"input":"event","name":"channel_msg","payload":{"channel":"all","text":"old post","from_member":"a","_msg":"hub:1","from":"hub"},"clock_ms":1795550003000}"#.into()),
        ("c", r#"{"input":"event","name":"channel_msg","payload":{"channel":"all","text":"old post","from_member":"a","_msg":"hub:1","from":"hub"},"clock_ms":1795550003000}"#.into()),
        ("b", r#"{"input":"event","name":"channel_msg","payload":{"channel":"all","text":"no id","from_member":"a","from":"hub"},"clock_ms":1795550003500}"#.into()),
        ("c", r#"{"input":"event","name":"channel_msg","payload":{"channel":"all","text":"no id","from_member":"a","from":"hub"},"clock_ms":1795550003500}"#.into()),
        ("a", r#"{"input":"event","name":"channel_msg","payload":{"channel":"all","text":"no member","from":"hub","request":"18"},"clock_ms":1795550004000}"#.into()),
        ("b", r#"{"input":"batch","inputs":[{"input":"result","task":3,"outcome":{"Ok":"done"},"clock_ms":1795550005000},{"input":"event","name":"message","payload":{"from":"c","text":"in a batch"},"clock_ms":1795550005001},{"input":"event","name":"channel_msg","payload":{"channel":"all","text":"batched post","from_member":"c","request":"19"},"clock_ms":1795550005002}]}"#.into()),
        ("b", r#"{"input":"batch","inputs":{"input":"event","name":"message"}}"#.into()),
        ("b", r#"{"input":"event","name":"message","payload":{"from":"c","text":"cut"#.into()),
        ("b", String::new()),
    ];
    for (to, line) in &lines {
        for entry in deliveries(std::iter::once(line.as_bytes())) {
            map.delivery(to, &entry);
        }
    }
    let mut out: String = map.msgs.iter().map(|m| format!("delivered {m:?}\n")).collect();
    for (name, c) in &map.channels {
        out.push_str(&format!("channel {name} {} {:?} {:?}\n", c.messages, c.members, c.created_by));
    }
    for id in ids {
        out.push_str(&format!("sender {id} {} {}\n", map.by[id].sent, serde_json::json!(map.by[id].peers.0)));
    }
    out
}

/// The fleet outbox as the harness writes it (``outbox::log_line``: seq, its time rounded
/// to the millisecond, the author, kind, reply_to, text, data, files), with metric data as
/// agents publish it: one record, several numeric fields, declarations, its own time in
/// each form, labels, non-ASCII names and notes, and entries with no number.
fn write_outbox(root: &Path) {
    let data = [
        ("team/worker-01", "metric", r#"{"metric":"error_cm","value":9.8,"note":"bigger batch"}"#.to_string()),
        ("team/worker-02", "metric", r#"{"metric":"error_cm","value":"7.5%","note":"  two\n spaces  ü ","labels":{"file":"silesia","level":3,"nested":{"a":1},"none":null}}"#.into()),
        ("team/worker-01", "result", r#"{"metric":"error_cm","value":1}"#.into()),
        ("team/worker-01", "metric", r#"{"throughput_mb_s":412,"ratio":2.9,"ok":true,"label":"x","list":[1],"agent":"someone","note":"café run"}"#.into()),
        ("team/worker-02", "metric", r#"{"metric":"error_cm","better":"lower","unit":"cm","description":"mean error","reference":12,"reference_label":"baseline run"}"#.into()),
        ("team/worker-02", "metric", r#"{"name":"ratio","direction":" MAX ","baseline":"3.1"}"#.into()),
        ("team/worker-01", "metric", r#"{"metric":"latency_ms","value":120,"t":"2026-11-25T08:01:00Z","by":"other"}"#.into()),
        ("team/worker-01", "metric", format!(r#"{{"metric":"latency_ms","value":110,"ts":{}}}"#, (T0 * 1000.0) as u64 + 30_500)),
        ("team/worker-02", "metric", format!(r#"{{"metric":"latency_ms","value":"105","time":"{}"}}"#, T0 + 40.0)),
        ("team/worker-02", "metric", r#"{"metric":"latency_ms","value":100,"t":null,"at":"2026-11-25"}"#.into()),
        ("team/worker-02", "metric", r#"{"metric":"size_bytes","value":1e6,"unit":"B","better":"min","note":null,"labels":{}}"#.into()),
        ("team/worker-01", "metric", format!(r#"{{"metric":"ошибка_{}","value":false,"labels":{{"{}":"{}"}}}}"#, "é".repeat(130), "ключ".repeat(12), "ü".repeat(90))),
        ("team/worker-01", "metric", r#"{"metric":"error_cm","value":"n/a"}"#.into()),
        ("team/worker-02", "metric", "[1,2]".into()),
        ("team/worker-02", "metric", "null".into()),
        ("team/worker-01", "metric", r#"{"note":"nothing measured","flag":"yes"}"#.into()),
        ("operator", "request", r#"{"metric":"error_cm","value":0}"#.into()),
    ];
    let log: String = data.iter().enumerate().map(|(n, (agent, kind, data))| {
        let text = if data == "null" { r#""done""# } else { "null" };
        format!("{{\"seq\":{},\"at\":{:.3},\"agent\":\"{agent}\",\"kind\":\"{kind}\",\"reply_to\":null,\"text\":{text},\"data\":{data},\"files\":[]}}\n",
                n + 1, T0 + 10.0 * n as f64 + 0.125)
    }).collect();
    write(&root.join("outbox/log.jsonl"), log.as_bytes());
}

/// What the run view answers about the metrics the outbox holds.
fn metric_answers(viewer: &Viewer) -> String {
    let q = |pairs: &[(&str, &str)]| -> Query { pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect() };
    let long = format!("ошибка_{}", "é".repeat(113));
    let mut asks = vec![("metrics", q(&[])), ("metrics/recent", q(&[])), ("metrics/recent", q(&[("limit", "2")]))];
    for metric in ["error_cm", "ratio", "latency_ms", "throughput_mb_s", "ok", "size_bytes", long.as_str(), "none"] {
        asks.push(("metrics/series", q(&[("metric", metric)])));
    }
    for agent in ["team/worker-01", "team/worker-02"] {
        asks.push(("map/agent", q(&[("id", agent)])));
    }
    asks.push(("map/tiles", q(&[("blocks", "0"), ("c0", "0"), ("c1", "0"), ("labels", "1")])));
    let mut text = String::new();
    for (name, q) in asks {
        let r = respond(viewer, name, &q, false).unwrap();
        let key: Vec<String> = q.iter().map(|(k, v)| format!("{k}={v}")).collect();
        text.push_str(&format!("outbox {name}?{} {}\t{}\n", key.join("&"), r.status, String::from_utf8_lossy(&r.body)));
    }
    text
}

/// The writable volumes as agents leave them (results under ``results/<agent>/``, nested
/// folders, an empty file, a symlink, non-ASCII names, a private volume's per-VM folder),
/// packed: the map's volume tree, hot files and per-agent VM files, saved and rebuilt.
fn volume_map(temp: &Path) -> String {
    let root = temp.join("volumes");
    write_run(&root);
    let shared = root.join("volumes/shared");
    for (path, data) in [("notes.md", "n".repeat(10)), ("résumé ü.txt", "é".into()), ("results/worker-01/out.txt", "x".repeat(7)),
                         ("results/worker-01/deep/x.bin", "y".repeat(2049)), ("results/team/worker-01/a.txt", "z".into()),
                         ("results/ok", String::new()), ("empty", String::new())] {
        write(&shared.join(path), data.as_bytes());
    }
    std::os::unix::fs::symlink("results/7", shared.join("latest")).unwrap();
    std::fs::create_dir_all(shared.join("dir/inner")).unwrap();
    write(&root.join("volumes/private/vms/vm-00/scratch.txt"), b"abc");
    let packed = temp.join("volumes.multiplet");
    multiplet_archive::runpack::pack(&root, &packed, &Default::default(), &|| {},
        |w, root, agents, run, totals| multiplet_viewer::archive_analysis::analyze(w, root, agents, run, totals, &[])).unwrap();
    let archive = multiplet_archive::reader::Archive::open_local(&packed).unwrap();
    let saved = archive.read(".multiplet/derived/map/summary.json").unwrap();
    let rebuilt = multiplet_viewer::viewer::mapbuilder::from_archive(&archive).unwrap().into_iter()
        .find(|(p, _)| p.ends_with("/summary.json")).unwrap().1;
    let mut text = String::new();
    for (name, data) in [("saved", saved), ("rebuilt", rebuilt)] {
        let d: serde_json::Value = serde_json::from_slice(&data).unwrap();
        let agents: Vec<_> = d["agents"].as_array().unwrap().iter().map(|a| (&a["id"], &a["results"], &a["vm_files"], &a["vm_bytes"])).collect();
        text.push_str(&format!("volumes {name} {} {} {:?}\n", d["volumes"], d["hot_files"], agents));
    }
    text
}

/// Each VM's disk as the node leaves it (an ext4 overlay disk: ``work/`` and the changed
/// files under ``root/``), both VMs having changed the same source file differently, after
/// the run began: the packed run's map, saved and rebuilt (hot files, VM files per agent).
fn vm_files_map(temp: &Path) -> (String, Vec<serde_json::Value>) {
    let root = temp.join("vmfiles");
    write_run(&root);
    for (n, vm) in ["vm-00", "vm-01"].iter().enumerate() {
        let tree = temp.join(format!("tree-{vm}"));
        std::fs::create_dir_all(tree.join("work/work")).unwrap();
        for (path, data) in [("root/home/agent/src/main.rs", format!("fn main() {{ {n} }}")), ("root/home/agent/notes.txt", "é".repeat(n + 1)),
                             ("root/tmp/scratch.py", "x".into()), ("root/home/agent/.cache/pip/x.py", "y".into())] {
            write_at(&tree.join(path), data.as_bytes(), T0 + 600.0);
        }
        let disk = root.join(format!("vms/{vm}/upper.ext4"));
        std::fs::create_dir_all(disk.parent().unwrap()).unwrap();
        std::fs::File::create(&disk).unwrap().set_len(8 << 20).unwrap();
        assert!(std::process::Command::new("mkfs.ext4").args(["-q", "-F", "-O", "extents", "-d"]).arg(&tree).arg(&disk).status().unwrap().success());
        write(&root.join(format!("vms/{vm}/console.log")), b"booted\n");
    }
    let packed = temp.join("vmfiles.multiplet");
    multiplet_archive::runpack::pack(&root, &packed, &Default::default(), &|| {},
        |w, root, agents, run, totals| multiplet_viewer::archive_analysis::analyze(w, root, agents, run, totals, &[])).unwrap();
    let archive = multiplet_archive::reader::Archive::open_local(&packed).unwrap();
    let rebuilt = multiplet_viewer::viewer::mapbuilder::from_archive(&archive).unwrap().into_iter()
        .find(|(p, _)| p.ends_with("/summary.json")).unwrap().1;
    let mut text = String::new();
    let mut summaries = vec![];
    for (name, data) in [("saved", archive.read(".multiplet/derived/map/summary.json").unwrap()), ("rebuilt", rebuilt)] {
        let d: serde_json::Value = serde_json::from_slice(&data).unwrap();
        let agents: Vec<_> = d["agents"].as_array().unwrap().iter().map(|a| (&a["id"], &a["vm_files"], &a["vm_bytes"])).collect();
        text.push_str(&format!("vm files {name} {} {:?}\n", d["hot_files"], agents));
        summaries.push(d);
    }
    (text, summaries)
}

#[test]
fn a_packed_runs_map_shows_the_source_files_its_vms_changed_differently() {
    let temp = tempfile::tempdir().unwrap();
    let (_, summaries) = vm_files_map(temp.path());
    for d in summaries {
        assert_eq!(d["hot_files"], serde_json::json!([{"name": "agent/src/main.rs", "vms": 2, "versions": 2, "path": "/home/agent/src/main.rs"},
            {"name": "home/agent/notes.txt", "vms": 2, "versions": 2, "path": "/home/agent/notes.txt"}]), "{}", d["hot_files"]);
    }
}

/// Captures whose head the live view cannot read the time from (it comes after a long
/// field, or is null, or absent), read whole; responses with no duration (the time between
/// the request's and the response's, or none when the response has no time).
fn capture_heads(root: &Path) -> String {
    write(&root.join("current.json"), br#"{"name":"heads","created":"2026-11-25T08:00:00Z"}"#);
    let dir = root.join("requests/i-old_2fagent");
    let pad = "x".repeat(5000);
    let ok = r#"{"Ok":[200,{"choices":[{"message":{"content":"done é"},"finish_reason":"stop"}],"usage":{"prompt_tokens":4,"completion_tokens":2}}]}"#;
    let calls = [
        (format!(r#"{{"request_id":"rq-a","client":"old/agent","tag":"summary","data":{{"body":{{"pad":"{pad}","messages":[{{"role":"user","content":"é"}}]}}}},"at":{T0}.5}}"#),
         format!(r#"{{"at":{}.75,"request_id":"rq-a","data":{{"result":{ok}}}}}"#, T0 + 3.0)),
        (r#"{"at":null,"request_id":"rq-b","tag":null,"data":{"body":{"messages":[{"role":"user","content":"b"}]}}}"#.to_string(),
         format!(r#"{{"at":null,"request_id":"rq-b","data":{{"result":{ok}}}}}"#)),
        (r#"{"client":"old/agent","data":{"body":{"input":[{"role":"user","content":"c ✓"}]}}}"#.to_string(),
         format!(r#"{{"at":{},"data":{{"result":{ok}}}}}"#, T0 + 30.0)),
    ];
    for (k, (request, response)) in calls.iter().enumerate() {
        let at = T0 + 10.0 * k as f64;
        write_at(&dir.join(format!("rq-{k}.request.json")), request.as_bytes(), at);
        write_at(&dir.join(format!("rq-{k}.response.json")), response.as_bytes(), at + 1.0);
    }
    let viewer = opened(root, calls.len());
    let q: Query = [("agent", "i-old_2fagent"), ("seq0", "0")].iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    let body = String::from_utf8_lossy(&respond(&viewer, "map/transcript", &q, false).unwrap().body).into_owned();
    let mut summary: serde_json::Value = serde_json::from_slice(&respond(&viewer, "map/summary", &Query::new(), false).unwrap().body).unwrap();
    untimed(&mut summary);
    viewer.close();
    format!("heads map/transcript {body}\nheads map/summary {summary}\n")
}

/// A run folder of files only (fixed times): non-ASCII names, a binary file, an image, a
/// file past the preview, a folder.
fn write_files(root: &Path) {
    let files: [(&str, Vec<u8>); 7] = [("current.json", br#"{"name":"files","phase":"running","created":"2026-11-25T08:00:00Z"}"#.into()),
                                      ("agents/run.json", br#"{"contract":9}"#.into()), ("notes/é ü\"q\".txt", "café ✓\n".into()), ("bin.dat", vec![1, 0, 2]), ("img.PNG", vec![137, 80, 78, 71]),
                                      ("big.txt", vec![b'x'; (2 << 20) + 5]), ("notes/inner/a.txt", b"a".to_vec())];
    for (k, (path, data)) in files.iter().enumerate() {
        write_at(&root.join(path), data, T0 + k as f64);
        std::fs::set_permissions(root.join(path), std::os::unix::fs::PermissionsExt::from_mode(0o644)).unwrap();
    }
    for (k, dir) in ["notes/inner", "notes", "agents", ""].iter().enumerate() {
        let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs_f64(T0 + 100.0 + k as f64);
        std::fs::File::open(root.join(dir)).unwrap().set_modified(when).unwrap();
    }
}

/// The folder and file answers: listings, entries, previews and downloads with their headers.
fn file_answers(viewer: &Viewer) -> String {
    let mut text = String::new();
    for (name, path, full) in [("ls", "agents", ""), ("ls", "notes", ""), ("ls", "notes/é ü\"q\".txt", ""), ("ls", "missing", ""), ("file", "notes/é ü\"q\".txt", ""),
                               ("file", "notes/é ü\"q\".txt", "1"), ("file", "bin.dat", ""), ("file", "bin.dat", "1"), ("file", "img.PNG", ""),
                               ("file", "big.txt", ""), ("file", "notes", ""), ("file", "notes", "1"), ("file", "missing", "")] {
        let q: Query = [("path", path), ("full", full)].iter().filter(|(_, v)| !v.is_empty()).map(|(k, v)| (k.to_string(), v.to_string())).collect();
        match respond(viewer, name, &q, false) {
            Ok(r) => {
                let body = String::from_utf8_lossy(&r.body);
                let body = if r.body.len() > 4000 { format!("{} bytes", r.body.len()) } else if r.content_type == "application/json" { body.into_owned() } else { format!("{body:?}") };
                text.push_str(&format!("{name}?{path}&{full} {} {} {:?}\t{body}\n", r.status, r.content_type, r.headers));
            }
            Err(e) => text.push_str(&format!("{name}?{path}&{full} error {e:?}\n")),
        }
    }
    text
}

fn opened(root: &Path, calls: usize) -> Viewer {
    let viewer = Viewer::open_live(root, vec![], None).unwrap();
    let run = viewer.live.as_ref().unwrap();
    assert!(run.wait_ready(60.0));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while run.indexed_calls() < calls {
        assert!(std::time::Instant::now() < deadline, "{} calls indexed", run.indexed_calls());
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    viewer
}

#[test]
fn live_run_answers_are_unchanged() {
    let temp = tempfile::tempdir().unwrap();
    let (root, old) = (temp.path().join("run"), temp.path().join("old"));
    write_run(&root);
    write_old_run(&old);
    let calls = replies().len(); // indexed: those with a response
    let viewer = opened(&root, calls);
    let mut text = answers(&viewer, &["team/worker-01", "team/worker-02", "nobody"]);
    viewer.close();
    let viewer = opened(&old, calls);
    text.push_str(&answers(&viewer, &["i-old_2fagent", "old/agent"]));
    viewer.close();
    let packed = temp.path().join("run.multiplet");
    multiplet_archive::runpack::pack(&root, &packed, &Default::default(), &|| {},
        |w, root, agents, run, totals| multiplet_viewer::archive_analysis::analyze(w, root, agents, run, totals, &[])).unwrap();
    let viewer = Viewer::open(&packed).unwrap();
    text.push_str(&answers(&viewer, &["team/worker-01", "team/worker-02"]));
    viewer.close();
    text.push_str(&briefs(&root, &temp.path().join("briefs.multiplet")));
    text.push_str(&prompt_reads());
    let files = temp.path().join("files");
    write_files(&files);
    let viewer = opened(&files, 0);
    text.push_str(&file_answers(&viewer));
    viewer.close();
    let packed = temp.path().join("files.multiplet");
    multiplet_archive::runpack::pack(&files, &packed, &Default::default(), &|| {},
        |w, root, agents, run, totals| multiplet_viewer::archive_analysis::analyze(w, root, agents, run, totals, &[])).unwrap();
    let viewer = Viewer::open(&packed).unwrap();
    *viewer.download_limit.lock().unwrap() = Some(5);
    text.push_str(&file_answers(&viewer));
    viewer.close();
    text.push_str(&index_and_map(&temp.path().join("run.multiplet")));
    text.push_str(&delivery_reads());
    // the run as the node and the launcher write it when the run record has no name, phase or
    // creation time, and the observation (``observed_shape``) when the status has no wall time
    let nulls = temp.path().join("nulls");
    write_run(&nulls);
    write(&nulls.join("current.json"), br#"{"name":null,"phase":null,"created":null}"#);
    write(&nulls.join("agents/observed.json"), br#"{"agents":[{"id":"team/worker-01","state":"model","retrying":null,"turns":3,"generated_tokens":0,"handler_errors":0},{"id":"team/worker-02","state":"stopped","retrying":{"failures":2,"error":"x"}}],"at":null,"model_active":0,"model_queued":0,"quiescing":false}"#);
    let viewer = opened(&nulls, calls);
    for name in ["live", "map/summary"] {
        let q: Query = if name == "live" { [("since".to_string(), "0".to_string())].into_iter().collect() } else { Query::new() };
        let mut d: serde_json::Value = serde_json::from_slice(&respond(&viewer, name, &q, false).unwrap().body).unwrap();
        untimed(&mut d);
        text.push_str(&format!("nulls {name} {d}\n"));
    }
    viewer.close();
    text.push_str(&capture_heads(&temp.path().join("heads")));
    let outbox = temp.path().join("outbox");
    write_run(&outbox);
    write_outbox(&outbox);
    let viewer = opened(&outbox, calls);
    text.push_str(&metric_answers(&viewer));
    viewer.close();
    let packed = temp.path().join("outbox.multiplet");
    multiplet_archive::runpack::pack(&outbox, &packed, &Default::default(), &|| {},
        |w, root, agents, run, totals| multiplet_viewer::archive_analysis::analyze(w, root, agents, run, totals, &[])).unwrap();
    let viewer = Viewer::open(&packed).unwrap();
    text.push_str(&metric_answers(&viewer));
    viewer.close();
    text.push_str(&volume_map(temp.path()));
    text.push_str(&vm_files_map(temp.path()).0);
    if std::env::var_os("CALL_RECORDS_RECORD").is_some() {
        std::fs::write(RECORDED, &text).unwrap();
        return;
    }
    let recorded = std::fs::read_to_string(RECORDED).unwrap();
    for (n, (got, want)) in text.lines().zip(recorded.lines()).enumerate() {
        assert!(got == want, "answer {n} differs:\n got  {got}\n want {want}");
    }
    assert_eq!(text.lines().count(), recorded.lines().count());
}

/// The fields an agent's trace adds to its calls (the tools each reply asked for, the
/// clock anchor, the admission wait and the whole queue time), by call.
fn trace_fields(viewer: &Viewer, agent: &str) -> Vec<String> {
    let q: Query = [("agent", agent), ("seq0", "0")].iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    let body = respond(viewer, "map/transcript", &q, false).unwrap().body;
    let calls: Vec<serde_json::Value> = serde_json::from_slice(&body).unwrap();
    calls.iter().map(|c| format!("{} {} {} {} {}", c["seq"], c["tools"], c["clock_ms"], c["admission_s"], c["queue_s"])).collect()
}

#[test]
fn an_archived_transcript_shows_what_the_trace_added_as_the_live_one_does() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("run");
    write_run(&root);
    let live = opened(&root, replies().len());
    let packed = temp.path().join("run.multiplet");
    multiplet_archive::runpack::pack(&root, &packed, &Default::default(), &|| {},
        |w, root, agents, run, totals| multiplet_viewer::archive_analysis::analyze(w, root, agents, run, totals, &[])).unwrap();
    let archived = Viewer::open(&packed).unwrap();
    let (want, got) = (trace_fields(&live, "team/worker-01"), trace_fields(&archived, "team/worker-01"));
    live.close();
    archived.close();
    assert!(want.iter().any(|c| c.contains("\"bash\"")), "the live transcript shows the trace's tools: {want:?}");
    // the archive also lists the call still awaiting its response, which the live view does not yet
    assert_eq!(got[..want.len()], want[..]);
}

#[test]
fn archived_prompts_and_source_keep_unknown_fields_and_number_spelling() {
    use multiplet_viewer::viewer::{calls::CallRecord, mapbuilder::{MapBuilder, Member}};
    let source = r#"{"uri":"old","line":3.00}"#;
    let prompt = r#"{"total":5,"messages":null,"extra":1.500}"#;
    let record: CallRecord = serde_json::from_str(&format!(r#"{{"prompt":{prompt},"source":{source}}}"#)).unwrap();
    let wire = serde_json::to_string(&record).unwrap();
    assert!(wire.contains(&format!(r#""prompt":{prompt}"#)));
    assert!(wire.contains(&format!(r#""source":{source}"#)));
    let archived = r#"{"prompt":{"sha256":"abc","extra":1},"source":{"journal":"agents/peer/journal.jsonl","line":1}}"#;
    let journal: CallRecord = serde_json::from_str(archived).unwrap();
    let retained = serde_json::to_value(journal).unwrap();
    assert_eq!(retained["prompt"], serde_json::json!({"sha256":"abc","extra":1}));
    assert_eq!(retained["source"], serde_json::json!({"journal":"agents/peer/journal.jsonl","line":1}));
    let mut map = MapBuilder::new(&[Member { id: "a".into(), ..Default::default() }], vec![]);
    map.add("a", &record);
    map.add("a", &serde_json::from_str(r#"{"prompt":{"from":0}}"#).unwrap());
    assert_eq!(map.by["a"].compactions, 0);
}

#[test]
fn role_and_trace_discriminators_require_strings() {
    use multiplet_viewer::viewer::{calls::ToolTrace, mapbuilder::{Member, Role}};
    let member: Member = serde_json::from_str(r#"{"id":"a","role":"observer"}"#).unwrap();
    assert_eq!(member.role, Some(Role::Other));
    assert!(serde_json::from_str::<Member>(r#"{"id":"a","role":{"agent":null}}"#).is_err());
    let mut trace = ToolTrace::default();
    trace.feed(b"{\"t\":{\"clock\":null},\"at_ms\":1,\"wall_ms\":2}\n");
    assert!(trace.clocks.is_empty());
}

#[test]
fn comparisons_extend_the_checked_primary_series() {
    use multiplet_viewer::viewer::metrics::{Comparison, MetricStore};
    use serde_json::{json, Value};

    let tmp = tempfile::tempdir().unwrap();
    write_run(tmp.path());
    write(&tmp.path().join("runtime/address-guard.json"), b"{}");
    let mut viewer = Viewer::open_live(tmp.path(), vec![], None).unwrap();
    let mut store = MetricStore::default();
    store.add_entry(br#"{"kind":"metric","agent":"a","data":{"name":"cost","value":12,"note":"sample"}}"#);
    viewer.comparisons.push(Comparison { name: "second".into(), start: 0., store });
    let query = [("metric".into(), "cost".into())].into();
    let reply = respond(&viewer, "metrics/series", &query, false).unwrap();
    let page: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(page["compare"][0]["run"], "second");
    assert_eq!(page["compare"][0]["note"], json!(["sample"]));
    let reply = respond(&viewer, "metrics", &query, false).unwrap();
    let summary: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(summary["compare"], json!(["second"]));
    let query = [("metric".into(), "100.64.0.1".into())].into();
    let denied = respond(&viewer, "metrics/series", &query, false).unwrap();
    assert_eq!(denied.status, 500);
    assert!(!String::from_utf8(denied.body).unwrap().contains("second"));
    viewer.close();
}
