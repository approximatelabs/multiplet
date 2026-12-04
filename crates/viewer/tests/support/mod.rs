//! A generated live run folder in the format Affordance writes (contract 9): each agent's
//! `instance.json`, `journal.jsonl` (replies as token ids, tool results and deliveries in
//! committed batches), `trace.jsonl` (render, generate, reply and tool records), the run's
//! `commit.jsonl`, and every model call captured as `requests/i-<name>/<id>.request.json`
//! (the whole prompt, as sent) and `.response.json`. The prompt grows by each call's reply
//! and tool result and starts again after a compaction, as an agent's context does.
#![allow(dead_code)]
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy)]
pub struct Shape {
    pub agents: usize,
    pub calls: usize,
    /// Bytes of one tool result (the bulk of a journal and of a prompt's growth).
    pub tool_bytes: usize,
    /// Calls between compactions (the prompt starts again).
    pub reset_every: usize,
    /// Seconds between one agent's calls.
    pub spacing: f64,
    /// Some agents' captures in other forms (the shape tests).
    pub variety: bool,
}

pub const T0: f64 = 1_795_550_000.0;
pub const RUN: &str = "5b1e7c2a-0d4e-4f6a-9a51-3c2f0e8d7b10";

pub fn name(a: usize) -> String {
    format!("team/worker-{a:02}")
}
pub fn folder(a: usize) -> String {
    format!("i-team_2fworker-{a:02}")
}
fn instance_dir(a: usize) -> String {
    format!("agents/instances/01a20f36-0000-7000-8000-{a:012x}")
}

struct Words(u64);
impl Words {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0 >> 33
    }
    /// About ``n`` bytes of JSON-safe text: lines of code and tool output, with the
    /// escapes real text has (newlines, quotes, backslashes, non-ASCII).
    fn text(&mut self, n: usize) -> String {
        const W: [&str; 24] = ["the", "build", "agent", "result", "file", "test", "passed", "error", "value", "cargo",
                               "line", "module", "fixed", "check", "output", "src/lib.rs", "\\\"name\\\":", "{", "}", "=>",
                               "fn", "let", "C:\\\\tmp", "caf\\u00e9"];
        let mut s = String::with_capacity(n + 16);
        let mut col = 0;
        while s.len() < n {
            let r = self.next();
            let w = W[(r % 24) as usize];
            s.push_str(w);
            col += w.len() + 1;
            if col > 70 || r % 37 == 0 { s.push_str("\\n"); col = 0; } else { s.push(' '); }
        }
        s
    }
}

pub fn request_id(a: usize, k: usize) -> String {
    format!("{RUN}-{a}-{k}")
}
pub fn call_at(a: usize, k: usize, spacing: f64) -> f64 {
    T0 + a as f64 * 1.3 + k as f64 * spacing
}

fn write(path: &Path, data: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, data).unwrap();
}

/// One agent's calls ``from..to`` (its journal, trace and captures appended to).
pub fn write_calls(root: &Path, shape: &Shape, a: usize, from: usize, to: usize) {
    let mut words = Words(a as u64 * 7919 + 1);
    let dir = root.join(instance_dir(a));
    let captures = root.join("requests").join(folder(a));
    std::fs::create_dir_all(&captures).unwrap();
    let open = |p: PathBuf| std::io::BufWriter::new(std::fs::OpenOptions::new().create(true).append(true).open(p).unwrap());
    let (mut journal, mut trace) = (open(dir.join("journal.jsonl")), open(dir.join("trace.jsonl")));
    let system = format!(r#"{{"role":"system","content":"You are {} on a team. {}"}}"#, name(a), words.text(8000.min(shape.tool_bytes * 3)));
    // the prompt as it stands before call ``from`` (rebuilt: the text is deterministic per call)
    let mut messages: Vec<String> = vec![];
    for k in 0..to {
        if k % shape.reset_every == 0 {
            messages = vec![system.clone(), format!(r#"{{"role":"user","content":"Task {k}: {}"}}"#, words_for(a, k, 600))];
        }
        let at = call_at(a, k, shape.spacing);
        let rid = request_id(a, k);
        let reply_text = words_for(a, k + 100_000, 800);
        let command = format!("cargo test -p crate{} -- case_{k}", k % 7);
        let tool_call = format!(r#"[{{"id":"call_{k}","type":"function","function":{{"name":"bash","arguments":"{{\"cmd\":\"{command}\"}}"}}}}]"#);
        let tool_output = words_for(a, k + 200_000, shape.tool_bytes);
        if k >= from {
            // Variety the viewer must read as it always has: Responses-style `input` items,
            // a first message written with other spacing (the same value, other bytes).
            let key = if shape.variety && a % 3 == 1 { "input" } else { "messages" };
            let mut body = format!(r#"{{"at":{at:.3},"request_id":"{rid}","client":"{}","tag":null,"data":{{"body":{{"model":"hosted-large","{key}":["#, name(a));
            if shape.variety && a % 3 == 2 && k % 5 == 0 {
                let mut spaced = messages.clone();
                spaced[0] = spaced[0].replacen(r#""role":"system","#, r#""role": "system", "#, 1);
                body.push_str(&spaced.join(","));
            } else {
                body.push_str(&messages.join(","));
            }
            body.push_str(r#"],"max_tokens":8192,"tools":[{"type":"function","function":{"name":"bash","parameters":{"type":"object"}}}]},"headers":[["Content-Type","application/json"],["authorization","[redacted]"]]}}"#);
            write_at(&captures.join(format!("{rid}.request.json")), body.as_bytes(), at);
            let prompt_tokens = body.len() / 4;
            let response = format!(r#"{{"at":{:.3},"request_id":"{rid}","client":"{}","tag":null,"data":{{"result":{{"Ok":[200,{{"id":"r{k}","object":"chat.completion","model":"hosted-large","choices":[{{"index":0,"finish_reason":"tool_calls","message":{{"role":"assistant","content":"{reply_text}","tool_calls":{tool_call}}}}}],"usage":{{"prompt_tokens":{prompt_tokens},"completion_tokens":420,"total_tokens":{},"prompt_tokens_details":{{"cached_tokens":{}}}}}}}]}},"seconds":6.0}}}}"#,
                at + 6.0, name(a), prompt_tokens + 420, prompt_tokens * 9 / 10);
            write_at(&captures.join(format!("{rid}.response.json")), response.as_bytes(), at + 6.0);
            let ms = (at * 1000.0) as i64;
            if k > 0 {
                let mut inputs = format!(r#"{{"input":"result","task":{},"outcome":{{"Ok":"{}"}},"clock_ms":{}}}"#, k - 1,
                                         words_for(a, k - 1 + 200_000, shape.tool_bytes), ms - 1000);
                if k % 3 == 0 {
                    inputs.push_str(&format!(r#",{{"input":"event","name":"message","payload":{{"from":"{}","text":"{}"}},"clock_ms":{}}}"#,
                                             name((a + 1) % shape.agents), words_for(a, k + 300_000, 300), ms - 500));
                }
                writeln!(journal, r#"{{"input":"batch","inputs":[{inputs}]}}"#).unwrap();
            }
            let ids: Vec<String> = (0..420).map(|i| ((i * 7919 + k * 31 + a) % 150_000).to_string()).collect();
            writeln!(journal, r#"{{"input":"reply","task":{k},"ids":[{}],"cut_off":false,"clock_ms":{},"prompt":"{:064x}","server":{{"cached_tokens":null,"ms":6000.0,"first_token_ms":400.0,"wall_ms":{}}}}}"#,
                     ids.join(","), ms + 6000, (a * 1_000_003 + k) as u128 * 0x9e3779b97f4a7c15, ms + 6000).unwrap();
            writeln!(trace, r#"{{"t":"clock","at_ms":{ms},"wall_ms":{ms}}}"#).unwrap();
            writeln!(trace, r#"{{"t":"render","turn":{},"prompt_tokens":{prompt_tokens},"screen_tokens":0,"append":null,"render_ms":0.2,"task":{k},"at_ms":{ms}}}"#, k + 1).unwrap();
            writeln!(trace, r#"{{"t":"generate","task":{k},"at_ms":{ms},"prompt_tokens":{prompt_tokens},"tokens":420,"ms":6000.0,"harness_queue_ms":12.5,"request_id":"{rid}","attempts":1}}"#).unwrap();
            writeln!(trace, r#"{{"t":"reply","turn":{},"tokens":420,"calls":1,"cut_off":false,"at_ms":{}}}"#, k + 1, ms + 6000).unwrap();
            writeln!(trace, r#"{{"t":"tool","turn":{},"tool":"bash","ms":3000.0,"status":"ok","at_ms":{}}}"#, k + 1, ms + 6100).unwrap();
        }
        messages.push(format!(r#"{{"role":"assistant","content":"{reply_text}","tool_calls":{tool_call}}}"#));
        messages.push(format!(r#"{{"role":"tool","tool_call_id":"call_{k}","content":"{tool_output}"}}"#));
    }
    journal.flush().unwrap();
    trace.flush().unwrap();
}

/// Deterministic text of call ``k`` (the same each time it is asked for).
fn words_for(a: usize, k: usize, n: usize) -> String {
    Words((a as u64) << 32 | k as u64).text(n)
}

/// The run folder: every agent's first ``calls`` calls.
pub fn write_run(root: &Path, shape: &Shape) {
    write(&root.join("current.json"), br#"{"name":"bigrun","phase":"running","created":"2026-11-25T08:00:00Z"}"#);
    write(&root.join("agents/run.json"), br#"{"contract":9}"#);
    for a in 0..shape.agents {
        let record = format!(r#"{{"id":"{}","props":{{"home_vm":"vm-{a:02}"}},"env":{{}},"max_new":8192,"seed":1,"app":"/app/team.tsx","model":"default","start_ms":{},"pins":{{"contract":9,"app":"edac87f0","tokenizer":null,"model":"0855c859"}},"incarnation":{}}}"#,
                             name(a), (T0 * 1000.0) as i64, 1795551572836000001u64 + a as u64);
        write(&root.join(instance_dir(a)).join("instance.json"), record.as_bytes());
    }
    std::thread::scope(|s| {
        for a in 0..shape.agents {
            s.spawn(move || write_calls(root, shape, a, 0, shape.calls));
        }
    });
    let mut commits = std::io::BufWriter::new(std::fs::File::create(root.join("agents/commit.jsonl")).unwrap());
    for e in 0..shape.agents * shape.calls {
        writeln!(commits, r#"{{"epoch":{e},"journals":{{"{}":[{},{}]}},"stores":{{}}}}"#, name(e % shape.agents), 1795551572836000001u64 + (e % shape.agents) as u64, e * 2600).unwrap();
    }
}

/// Bytes under ``dir``.
pub fn size_of(dir: &Path) -> u64 {
    let mut total = 0;
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let t = e.file_type().unwrap();
        if t.is_dir() { total += size_of(&e.path()); } else { total += e.metadata().unwrap().len(); }
    }
    total
}

/// A capture written at ``at`` (its mtime, as when the call was made).
fn write_at(path: &Path, data: &[u8], at: f64) {
    write(path, data);
    let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs_f64(at);
    std::fs::File::options().write(true).open(path).unwrap().set_modified(when).unwrap();
}
