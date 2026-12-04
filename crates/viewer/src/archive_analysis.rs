//! Derive searchable calls, usage, metrics and the saved fleet map from a stopped run.

use multiplet_kernel::filetree;
use multiplet_spec::{Error, Result};
use std::fs::{self, File};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

fn driver_error(err: multiplet_kernel::Error) -> Error {
    Error::new("DataError", err.to_string())
}

pub(crate) fn run_file(root: &Path, path: &str) -> Result<Option<File>> {
    let parts = path.split('/').map(|part| {
        if matches!(part, "" | "." | "..") || part.contains('\0') {
            return Err(Error::new("DataError", "invalid run path component"));
        }
        Ok(std::ffi::OsString::from(part))
    }).collect::<Result<Vec<_>>>()?;
    let root = match fs::OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY).open(root) {
        Ok(root) => root,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(Error::from_io(err)),
    };
    match filetree::Walker::new(root.as_raw_fd()).open_regular(&parts) {
        Ok(file) => Ok(Some(file.into())),
        Err(err)
            if err
                .errno
                .is_some_and(|n| n == libc::ENOENT || n == libc::ENOTDIR) =>
        {
            Ok(None)
        }
        Err(err) if err.not_regular_kind().is_some() => Ok(None),
        Err(err) => Err(driver_error(err)),
    }
}


#[cfg(feature = "pack")]
mod pack_impl {
    use super::{driver_error, run_file};
    use crate::json::{self as codec, Json};
    use crate::viewer::{calls, mapbuilder::{self, Member}, metrics, tokenizer::Tokenizer};
    use multiplet_archive::runpack::{Analysis, Pack};
    use multiplet_archive::{layout, store};
    use multiplet_kernel::run_layout;
    use multiplet_spec::{Error, Result};
    use rusqlite::{params, Connection};
    use serde::Deserialize;
    use serde_json::{Number, json};
    use sha2::{Digest, Sha256};
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs::{self, File};
    use std::io::{BufRead, BufReader, Read, Seek, Write};
    use std::path::{Path, PathBuf};

fn capture(root: &Path, path: &str) -> Result<Option<Json>> {
    let Some(file) = run_file(root, path)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.take(128 << 20)
        .read_to_end(&mut bytes)
        .map_err(Error::from_io)?;
    Ok(codec::load_bytes(&bytes)
        .ok()
        .filter(|v| v.as_object().is_some_and(|fields| !fields.is_empty())))
}

fn visit_lines(file: File, mut visit: impl FnMut(i64, &[u8]) -> Result<()>) -> Result<()> {
    let mut reader = BufReader::new(file);
    let mut buffer = Vec::new();
    let mut line = 0;
    loop {
        buffer.clear();
        if reader
            .read_until(b'\n', &mut buffer)
            .map_err(Error::from_io)?
            == 0
        {
            return Ok(());
        }
        line += 1;
        visit(line, &buffer)?;
    }
}

fn captures(writer: &Pack<'_>, root: &Path, folder: &str) -> Result<Vec<(f64, String)>> {
    let dir = root.join(folder);
    if !dir.symlink_metadata().is_ok_and(|info| info.is_dir()) {
        return Ok(Vec::new());
    }
    let mut request_order = Vec::new();
    for entry in fs::read_dir(dir).map_err(Error::from_io)? {
        let entry = entry.map_err(Error::from_io)?;
        let name = entry.file_name();
        let Some(id) = name.to_str().and_then(|n| n.strip_suffix(".request.json")) else {
            continue;
        };
        writer.pulse();
        let path = format!("{folder}/{id}.request.json");
        if let Some(request) = capture(root, &path)? {
            request_order.push((request["at"].as_f64().filter(|n| n.is_finite()).unwrap_or(0.0), id.to_owned()));
        }
    }
    request_order.sort_by(|left, right| {
        left.0
            .total_cmp(&right.0)
            .then_with(|| left.1.cmp(&right.1))
    });
    Ok(request_order)
}

#[derive(Default)]
struct Usage {
    calls: i64,
    input: i64,
    cached: i64,
    output: i64,
    cost: i64,
}

impl Usage {
    fn add(&mut self, other: &Self) {
        self.calls += other.calls;
        self.input += other.input;
        self.cached += other.cached;
        self.output += other.output;
        self.cost += other.cost;
    }

    fn write(&self, target: &mut Json) -> Result<()> {
        let target = target.as_object_mut().ok_or_else(|| Error::new("InvalidType", "usage is written into a mapping"))?;
        for (key, value) in [("calls", self.calls), ("input_tokens", self.input), ("cached_tokens", self.cached),
            ("output_tokens", self.output), ("cost_microdollars", self.cost)] {
            target.insert(key.into(), value.into());
        }
        Ok(())
    }
}

fn index_call(db: &Connection, path: &str, record: &calls::CallRecord) -> Result<Usage> {
    use calls::Tokens::*;
    let whole = |n: &Option<Number>| n.as_ref().and_then(Number::as_i64);
    let (input, cached, output) = match &record.tokens {
        Cached { input, cached, output, .. } => (i64::try_from(*input).ok(), i64::try_from(*cached).ok(), whole(output)),
        Counted { input, cached, output, .. } => (whole(input), whole(cached), whole(output)),
        Replied { output } => (None, None, i64::try_from(*output).ok()),
        Unknown {} => (None, None, None),
    };
    let cost = whole(&record.cost_microdollars);
    let real = |n: &Option<Number>| n.as_ref().and_then(Number::as_f64).filter(|n| n.is_finite());
    db.execute(
        "INSERT INTO calls(agent,seq,at,seconds,model,status,finish,input_tokens,cached_tokens,
         output_tokens,cost_microdollars,tool_calls,path,line,profile) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        params![record.agent, record.seq as i64, real(&record.at), real(&record.seconds), record.model, record.status, record.finish,
            input, cached, output, cost, record.reply.as_ref().map_or(0, |r| r.tool_calls.len()), path, record.seq as i64,
            record.profile.as_ref().and_then(Json::as_str)],
    ).map_err(store::sql_error)?;
    db.execute("INSERT INTO calls_text(rowid,content) VALUES(?,?)", params![db.last_insert_rowid(), record.search_text().map_err(|e| Error::new("DataError", e.to_string()))?])
        .map_err(store::sql_error)?;
    Ok(Usage { calls: 1, input: input.unwrap_or(0), cached: cached.unwrap_or(0), output: output.unwrap_or(0), cost: cost.unwrap_or(0) })
}

fn agent_calls(
    writer: &mut Pack<'_>,
    root: &Path,
    member: &Member,
    map: &mut mapbuilder::MapBuilder,
    tokenizers: &BTreeMap<String, Tokenizer>,
) -> Result<Option<Usage>> {
    let (Member { id, profile, tokenizer, .. }, dir) = (member, member.dir());
    // A name that is not a file name (contract 9 has `root/alice`) names its calls file escaped.
    let calls_file = if id.is_empty() || id == "." || id == ".." || id.contains(['/', '\0']) {
        run_layout::capture_folder(&id)
    } else {
        id.clone()
    };
    let mut trace = calls::ToolTrace::default();
    if let Some(file) = run_file(root, &format!("{dir}/trace.jsonl"))? {
        visit_lines(file, |_, line| {
            trace.feed(line);
            writer.pulse();
            Ok(())
        })?;
    }
    for (clock, at) in &trace.clocks {
        map.clock(&id, *clock, *at);
    }
    let journal_path = format!("{dir}/journal.jsonl");
    let journal = run_file(root, &journal_path)?;
    let folder = run_layout::captures_rel(root, &id);
    let requests = captures(writer, root, &folder)?;
    if journal.is_none() && requests.is_empty() {
        return Ok(None);
    }
    let prices = writer.profile(&codec::display(&profile)).and_then(|p| calls::Profile::deserialize(p).ok()?.prices);
    let tokenizer = tokenizer.as_deref().and_then(|digest| tokenizers.get(digest));
    let calls_path = format!("{}/{calls_file}.jsonl", layout::CALLS);
    let mut output = writer.scratch()?;
    let mut usage = Usage::default();
    let mut emit = |mut record: calls::CallRecord| -> Result<()> {
        trace.attach(&mut record);
        record.model = record.model.take().or_else(|| profile.as_str().map(str::to_owned));
        record.profile = Some(profile.clone());
        map.add(&id, &record);
        usage.add(&index_call(writer.index(), &calls_path, &record)?);
        serde_json::to_writer(&mut output, &record).map_err(|e| Error::new("DataError", e.to_string()))?;
        output.write_all(b"\n").map_err(Error::from_io)?;
        writer.pulse();
        Ok(())
    };
    let from_requests = !requests.is_empty();
    if from_requests {
        let mut prior = Vec::new();
        for (seq, (_, stem)) in requests.into_iter().enumerate() {
            let request_path = format!("{folder}/{stem}.request.json");
            let Some(request) = capture(root, &request_path)? else {
                continue;
            };
            let response_path = format!("{folder}/{stem}.response.json");
            let response = capture(root, &response_path)?.map(|r| calls::Response::deserialize(r).unwrap_or_default());
            let mut request = calls::Request::deserialize(request).unwrap_or_default();
            let messages = request.data.as_mut().and_then(|d| d.body.as_mut()).and_then(|b| {
                let value = if b.messages.is_null() { &mut b.input } else { &mut b.messages };
                value.as_array_mut().map(std::mem::take)
            }).unwrap_or_default();
            let prompt = calls::prompt_delta(&prior, &messages);
            prior = messages;
            let source = json!({"request":request_path, "response":response.as_ref().map(|_| response_path)});
            emit(calls::capture_record(
                &id, seq as i128 + 1, request, response, prompt, source,
                prices.as_ref(),
                profile.as_str(),
            ))?;
        }
    }
    if let Some(journal) = journal.filter(|_| !from_requests) {
        let mut seq = 0;
        visit_lines(journal, |line, raw| {
            writer.pulse();
            let Ok(entry) = codec::load_bytes(raw).map(|v| calls::JournalReply::deserialize(v).unwrap_or_default()) else {
                return Ok(());
            };
            if entry.input.as_deref() == Some("reply") {
                seq += 1;
                emit(calls::journal_record(&id, seq, entry, tokenizer, &journal_path, line.into()))?;
            }
            Ok(())
        })?;
    }
    let size = output.metadata().map_err(Error::from_io)?.len();
    output.rewind().map_err(Error::from_io)?;
    writer.derived(&calls_path, &mut output, size)?;
    Ok(Some(usage))
}

fn pack_tokenizers(
    writer: &mut Pack<'_>,
    members: &[Member],
    directories: &[PathBuf],
) -> Result<(serde_json::Map<String, Json>, BTreeMap<String, Tokenizer>)> {
    let mut wanted = BTreeMap::<String, usize>::new();
    for digest in members.iter().filter_map(|m| m.tokenizer.as_deref()) {
        *wanted.entry(digest.to_owned()).or_default() += 1;
    }
    let mut found = BTreeMap::new();
    let mut candidates = BTreeSet::new();
    for dir in directories {
        if let Ok(entries) = fs::read_dir(dir) {
            candidates.extend(
                entries
                    .flatten()
                    .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
                    .map(|e| e.path())
                    .filter(|p| p.extension().is_some_and(|ext| ext == "json")),
            );
        }
    }
    let mut result = serde_json::Map::new();
    let mut paths_used = BTreeSet::new();
    for candidate in candidates {
        if found.len() == wanted.len() {
            break;
        }
        writer.pulse();
        let Some(name) = candidate.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let bytes = fs::read(&candidate).map_err(Error::from_io)?;
        let digest = format!("{:x}", Sha256::digest(&bytes));
        let Some(&users) = wanted.get(&digest) else {
            continue;
        };
        if found.contains_key(&digest) {
            continue;
        }
        let tokenizer = Tokenizer::from_bytes(&bytes)
            .map_err(|err| Error::new("DataError", err.to_string()))?;
        found.insert(digest.clone(), tokenizer);
        let mut path = format!("{}/{name}.json", layout::TOKENIZERS);
        if !paths_used.insert(path.clone()) {
            path = format!("{}/{digest}.json", layout::TOKENIZERS);
            paths_used.insert(path.clone());
        }
        writer.derived(&path, &mut bytes.as_slice(), bytes.len() as u64)?;
        result.insert(digest, json!({"path":path,"name":name,"agents":users}));
    }
    for (digest, users) in wanted {
        if !found.contains_key(&digest) {
            result.insert(digest, json!({"path":null,"agents":users}));
        }
    }
    Ok((result, found))
}

fn model_usage(writer: &Pack<'_>) -> Result<Json> {
    let mut query = writer.index().prepare(
        "SELECT coalesce(profile,model,'unknown'), max(profile), max(model), count(DISTINCT agent), count(*),
         coalesce(sum(input_tokens),0),coalesce(sum(cached_tokens),0),coalesce(sum(output_tokens),0),
         coalesce(sum(cost_microdollars),0) FROM calls GROUP BY 1 ORDER BY 5 DESC, 1",
    ).map_err(store::sql_error)?;
    let rows = query.query_map([], |row| {
        let key: String = row.get(0)?;
        let profile: Option<String> = row.get(1)?;
        let model: Option<String> = row.get(2)?;
        let info = writer.profile(&key);
        let name = info.and_then(|p| p.get("name"));
        let mut stats = serde_json::Map::new();
        stats.insert("profile".into(), profile.into());
        stats.insert("model".into(), name.cloned().unwrap_or_else(|| model.into()));
        stats.insert("backend".into(), info.and_then(|p| p.get("backend")).cloned().unwrap_or_default());
        stats.insert("agents".into(), row.get::<_, i64>(3)?.into());
        let usage = Usage { calls: row.get(4)?, input: row.get(5)?, cached: row.get(6)?, output: row.get(7)?, cost: row.get(8)? };
        Ok((key, Json::Object(stats), usage))
    }).map_err(store::sql_error)?;
    let mut totals = serde_json::Map::new();
    for row in rows {
        let (key, mut stats, usage) = row.map_err(store::sql_error)?;
        usage.write(&mut stats)?;
        totals.insert(key, stats);
    }
    Ok(Json::Object(totals))
}

pub fn analyze(
    writer: &mut Pack<'_>,
    root: &Path,
    agents: &mut Json,
    run: &mut Json,
    totals: &mut Json,
    tokenizer_dirs: &[PathBuf],
) -> Result<Analysis> {
    let agents = agents.as_array_mut().ok_or_else(|| Error::new("InvalidType", "the agents are a list"))?;
    let members = agents.iter().map(Member::deserialize).collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|error| Error::new("MissingKey", error.to_string()))?;
    let (tokenizers, decoding) = pack_tokenizers(writer, &members, tokenizer_dirs)?;
    let volumes = {
        let mut query = writer.index().prepare(
            "SELECT path,size,mtime FROM files WHERE path >= 'volumes/' AND path < 'volumes0' AND kind='file' AND mtime IS NOT NULL ORDER BY mtime"
        ).map_err(store::sql_error)?;
        let rows = query
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, u64>(1)? as f64,
                    row.get::<_, f64>(2)?,
                ))
            })
            .map_err(store::sql_error)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(store::sql_error)?
    };
    let mut map = mapbuilder::MapBuilder::new(&members, volumes);
    let mut usage = Usage::default();
    for (member, agent) in members.iter().zip(agents.iter_mut()) {
        if let Some(agent_usage) = agent_calls(writer, root, member, &mut map, &decoding)? {
            agent_usage.write(agent)?;
            usage.add(&agent_usage);
        }
    }
    for member in &members {
        if let Some(journal) = run_file(root, &format!("{}/journal.jsonl", member.dir()))? {
            visit_lines(journal, |_, raw| {
                for value in calls::deliveries(std::iter::once(raw)) {
                    map.delivery(&member.id, &value);
                }
                writer.pulse();
                Ok(())
            })?;
        }
    }
    usage.write(totals)?;
    let (first, last) = writer
        .index()
        .query_row("SELECT min(at),max(at) FROM calls", [], |row| {
            Ok((row.get::<_, Option<f64>>(0)?, row.get::<_, Option<f64>>(1)?))
        })
        .map_err(store::sql_error)?;
    run["first_call"] = json!(first);
    run["last_call"] = json!(last);
    let models = model_usage(writer)?;
    let mut metrics = metrics::MetricStore::default();
    if let Some(log) = run_file(root, metrics::LOG)? {
        visit_lines(log, |_, line| {
            metrics.add_log(line);
            writer.pulse();
            Ok(())
        })?;
    }
    metrics.write_index(writer.index())?;
    for (at, aid, label) in metrics.markers(0) {
        map.metric(at, aid, label);
    }
    for (name, bytes) in map
        .build(
            writer.index(),
            run,
            totals,
            &models,
            &metrics.counts(),
        )
        .map_err(driver_error)?
    {
        writer.derived(&name, &mut bytes.as_slice(), bytes.len() as u64)?;
    }
    Ok(Analysis { tokenizers: Json::Object(tokenizers), models })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use multiplet_archive::{reader::Archive, runpack};

    #[test]
    fn packs_searchable_calls_metrics_and_a_saved_map() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("run");
        for dir in [
            "agents/worker",
            "agents/peer",
            "requests/worker",
            "runtime",
            "outbox",
        ] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        for agent in ["worker", "peer"] {
            fs::write(
                root.join(format!("agents/{agent}/agent.json")),
                format!(r#"{{"id":"{agent}","props":{{"home_vm":null}},"model":"primary"}}"#,),
            )
            .unwrap();
        }
        fs::write(
            root.join("current.json"),
            br#"{"name":"example","created":1000,"phase":"stopped"}"#,
        )
        .unwrap();
        fs::write(root.join("runtime/models.json"),
            br#"{"bindings":{"primary":"small"},"profiles":{"small":{"name":"model","backend":"openai"}}}"#,
        ).unwrap();
        fs::write(root.join("requests/worker/request.request.json"),
            br#"{"at":1001,"request_id":"req","data":{"body":{"model":"model","messages":[{"role":"user","content":"qualification prompt"}]}}}"#,
        ).unwrap();
        fs::write(root.join("requests/worker/request.response.json"),
            br#"{"data":{"seconds":1,"result":{"Ok":[200,{"model":"model","choices":[{"message":{"role":"assistant","content":"searchable reply \ud800 \uD83D\uDE00 \\udfff \udc00"},"finish_reason":"stop"}],"usage":{"prompt_tokens":7,"completion_tokens":3}}]}}}"#,
        ).unwrap();
        fs::write(
            root.join("agents/peer/journal.jsonl"),
            [
                br#"{"input":"reply","clock_ms":1002000,"ids":[1,2]}"#.as_slice(), b"\n",
                br#"{"input":"batch","inputs":[{"input":"result","task":1,"outcome":{"Ok":null},"clock_ms":1003000},{"input":"event","name":"message","payload":{"from":"worker","text":"saved greeting"},"clock_ms":1003000}]}"#,
                b"\n{\xff",
            ].concat(),
        )
        .unwrap();
        fs::write(root.join(metrics::LOG),
            b"{\"kind\":\"metric\",\"agent\":\"worker\",\"seq\":1,\"at\":1002,\"data\":{\"metric\":\"accuracy\",\"value\":0.5,\"better\":\"higher\"}}\n",
        ).unwrap();
        let out = temp.path().join("version");
        runpack::pack(
            &root,
            &out,
            &runpack::Options::default(),
            &|| {},
            |w, root, agents, run, totals| analyze(w, root, agents, run, totals, &[]),
        )
        .unwrap();
        let archive = Archive::open_local(&out).unwrap();
        let manifest = archive.manifest().unwrap();
        assert_eq!(manifest["totals"]["calls"], 2);
        assert_eq!(manifest["totals"]["output_tokens"], 5);
        let hits = archive
            .calls(Some("worker"), Some("searchable reply"), Some(10), |hit| hit)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].row["profile"], "small");
        let record = hits[0].record.as_ref().unwrap();
        assert_eq!(
            record["reply"]["text"],
            "searchable reply � 😀 \\udfff �"
        );
        assert!(archive.reader
            .stat(&format!("{}/summary.json", layout::MAP))
            .unwrap()
            .is_some());
        assert_eq!(
            metrics::MetricStore::from_archive(&archive).unwrap().len(),
            1
        );
        check_saved_greeting(&out);

        let legacy = temp.path().join("legacy");
        runpack::pack(
            &root,
            &legacy,
            &runpack::Options::default(),
            &|| {},
            |w, _, agents, _, _| {
                for row in agents.as_array_mut().into_iter().flatten() {
                    row["role"] = "service".into();
                }
                let summary = br#"{"agents":[],"map":{"derivation":2}}"#;
                w.derived(&format!("{}/summary.json", layout::MAP), &mut summary.as_slice(), summary.len() as u64)?;
                Ok(Analysis { tokenizers: json!({}), models: json!({}) })
            },
        )
        .unwrap();
        check_saved_greeting(&legacy);
    }

    fn check_saved_greeting(path: &Path) {
        let viewer = crate::viewer::Viewer::open(path).unwrap();
        let query = [("scope".into(), "direct".into()), ("q".into(), "greeting".into())].into();
        let messages = crate::viewer::respond(&viewer, "map/messages", &query, false).unwrap();
        assert_eq!(messages.status, 200);
        let parsed: serde_json::Value = serde_json::from_slice(&messages.body).unwrap();
        assert_eq!(parsed["total"], 1);
        assert_eq!(parsed["rows"][0][1], "worker");
        assert_eq!(parsed["rows"][0][2], "peer");
        assert_eq!(parsed["rows"][0][3], "saved greeting");
        let lines = crate::viewer::respond(&viewer, "map/lines", &query, false).unwrap();
        assert_eq!(&lines.body[..8], b"MPL1\x01\0\0\0");
    }

    /// A real run of Affordance harness contract 9 (kernel/tests/data/contract9-run).
    pub(crate) fn contract9_run(into: &Path) -> PathBuf {
        let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/../kernel/tests/data/contract9-run");
        let root = into.join("run");
        assert!(std::process::Command::new("cp").arg("-r").arg(fixture).arg(&root).status().unwrap().success());
        root
    }

    #[test]
    fn usage_updates_preserve_existing_key_order() {
        let mut stats = json!({"output_tokens":3, "other":true, "calls":0});
        Usage { calls: 1, input: 10, output: -1, ..Default::default() }.write(&mut stats).unwrap();
        assert_eq!(stats.to_string(), r#"{"output_tokens":-1,"other":true,"calls":1,"input_tokens":10,"cached_tokens":0,"cost_microdollars":0}"#);
    }

    #[test]
    fn signed_completion_counts_reach_the_archive_totals() {
        let temp = tempfile::tempdir().unwrap();
        let root = contract9_run(temp.path());
        let mut expected = 0;
        for requests in fs::read_dir(root.join("requests")).unwrap() {
            for file in fs::read_dir(requests.unwrap().path()).unwrap() {
                let path = file.unwrap().path();
                if !path.to_string_lossy().ends_with(".response.json") { continue; }
                let mut response: Json = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                response["data"]["result"]["Ok"][1]["usage"] = json!({"prompt_tokens":10, "completion_tokens":-1});
                fs::write(path, response.to_string()).unwrap();
                expected -= 1;
            }
        }
        let out = temp.path().join("version");
        let result = runpack::pack(&root, &out, &Default::default(), &|| {},
            |w, root, agents, run, totals| analyze(w, root, agents, run, totals, &[])).unwrap();
        assert!(expected < 0);
        assert_eq!(result["totals"]["output_tokens"], expected);
        assert_eq!(Archive::open_local(&out).unwrap().manifest().unwrap()["totals"]["output_tokens"], expected);
    }

    #[test]
    fn packs_the_calls_of_a_contract9_run() {
        let temp = tempfile::tempdir().unwrap();
        let root = contract9_run(temp.path());
        let out = temp.path().join("version");
        runpack::pack(&root, &out, &runpack::Options::default(), &|| {},
            |w, root, agents, run, totals| analyze(w, root, agents, run, totals, &[])).unwrap();
        let archive = Archive::open_local(&out).unwrap();
        let manifest = archive.manifest().unwrap();
        let rows: Vec<(String, String)> = manifest["agents"].as_array().unwrap().iter().map(|a| (codec::display(&a["id"]).into_owned(), codec::display(&a["role"]).into_owned())).collect();
        assert_eq!(rows, [("alice".into(), "agent".into()), ("alice/kid".into(), "service".into()), ("team.b_1".into(), "agent".into())]);
        assert_eq!(manifest["totals"]["calls"], 3);
        let hits = archive.calls(Some("alice/kid"), Some("hello"), Some(10), |hit| hit).unwrap();
        assert_eq!(hits.len(), 1);
        let record = hits[0].record.as_ref().unwrap();
        let request = codec::display(&record["source"]["request"]).into_owned();
        assert!(request.starts_with("requests/i-alice_2fkid/"), "{request}");
        assert_eq!(record["reply"]["text"], "hello");
        let viewer = crate::viewer::Viewer::open(&out).unwrap();
        let query = [("scope".into(), "direct".into())].into();
        assert_eq!(crate::viewer::respond(&viewer, "map/messages", &query, false).unwrap().status, 200);
    }
}

}
#[cfg(feature = "pack")]
pub use pack_impl::analyze;
#[cfg(all(test, feature = "pack"))]
pub(crate) use pack_impl::tests;
