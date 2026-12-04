//! The run view's transcript answers, byte for byte, on a small live run (recorded from the
//! viewer before its transcript read only what each call added): ``VIEW_SHAPES_RECORD=1``
//! writes them again.
mod support;

use multiplet_viewer::viewer::{respond, Query, Viewer};
use support::Shape;

const RECORDED: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/view_shapes.txt");

pub fn small_shape() -> Shape {
    Shape { agents: 3, calls: 30, tool_bytes: 300, reset_every: 7, spacing: 120.0, variety: true }
}

fn queries(shape: &Shape) -> Vec<Query> {
    let q = |pairs: &[(&str, String)]| -> Query { pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect() };
    let chunks = (shape.calls as f64 * shape.spacing / 900.0) as usize + 1;
    let mut out = vec![];
    for a in 0..shape.agents {
        let agent = support::name(a);
        for c in 0..chunks {
            let t0 = if c == 0 { -1e9 } else { c as f64 * 900.0 };
            let t1 = if c + 1 < chunks { (c + 1) as f64 * 900.0 } else { 1e12 };
            out.push(q(&[("agent", agent.clone()), ("t0", t0.to_string()), ("t1", t1.to_string()), ("brief", "1".into())]));
        }
        out.push(q(&[("agent", agent.clone()), ("t0", "900".into()), ("t1", "1800".into())]));
        for (lo, hi) in [(5, 9), (1, 12), (8, 8), (25, 40)] {
            out.push(q(&[("agent", agent.clone()), ("seq0", lo.to_string()), ("seq1", hi.to_string())]));
        }
        out.push(q(&[("agent", agent.clone()), ("seq0", "3".into())]));
    }
    out.push(q(&[("agent", "nobody".into()), ("seq0", "1".into())]));
    out
}

fn answers(viewer: &Viewer, shape: &Shape) -> String {
    let mut text = String::new();
    for q in queries(shape) {
        let r = respond(viewer, "map/transcript", &q, false).unwrap();
        let key: Vec<String> = q.iter().map(|(k, v)| format!("{k}={v}")).collect();
        text.push_str(&format!("{} {}\t{}\n", key.join("&"), r.status, String::from_utf8(r.body).unwrap()));
    }
    text
}

#[test]
fn transcript_answers_are_unchanged() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("run");
    let shape = small_shape();
    support::write_run(&root, &shape);
    // asked at once: each call read whole, its index made then
    let viewer = Viewer::open_live(&root, vec![], None).unwrap();
    assert!(viewer.live.as_ref().unwrap().wait_ready(60.0));
    let text = answers(&viewer, &shape);
    // asked once every call is indexed: only each call's new messages read
    let indexed = Viewer::open_live(&root, vec![], None).unwrap();
    let run = indexed.live.as_ref().unwrap();
    assert!(run.wait_ready(60.0));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while run.indexed_calls() < shape.agents * shape.calls {
        assert!(std::time::Instant::now() < deadline, "{} calls indexed", run.indexed_calls());
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(answers(&indexed, &shape) == text, "the indexed answers differ");
    indexed.close();
    // asked again: answered from what the first answers read, the same
    assert!(answers(&viewer, &shape) == text, "a second asking answered otherwise");
    viewer.close();
    if std::env::var_os("VIEW_SHAPES_RECORD").is_some() {
        std::fs::create_dir_all(std::path::Path::new(RECORDED).parent().unwrap()).unwrap();
        std::fs::write(RECORDED, &text).unwrap();
        return;
    }
    let recorded = std::fs::read_to_string(RECORDED).unwrap();
    for (n, (got, want)) in text.lines().zip(recorded.lines()).enumerate() {
        assert!(got == want, "answer {n} differs:\n got  {}\n want {}", &got[..got.len().min(600)], &want[..want.len().min(600)]);
    }
    assert_eq!(text.lines().count(), recorded.lines().count());
}

#[test]
fn live_summary_preserves_supplied_totals_and_empty_defaults() {
    use multiplet_viewer::viewer::{live_map::LiveState, mapbuilder::MapBuilder, metrics::MetricStore};
    use serde_json::{json, Value};

    let mut map = MapBuilder::new(&[], Vec::new());
    let mut live = LiveState::new(100.0, Default::default());
    live.frozen = Some(102.0);
    map.live = Some(live);
    let counts = serde_json::to_value(MetricStore::default().counts()).unwrap();
    let summary = map.write_live_summary(serde_json::value::Serializer, &json!({"cost":-1}), None::<&serde_json::Map<String, Value>>, None::<&multiplet_viewer::viewer::metrics::MetricCounts>).unwrap();
    assert_eq!(summary["totals"], json!({"cost":-1}));
    assert_eq!(summary["metrics"], counts);
    assert_eq!(summary["live"], json!({}));
    let exact = map.write_live_summary(serde_json::value::Serializer, &Value::Null, Some(&json!({"phase":"custom"})), Some(&json!({"records":2,"extra":1}))).unwrap();
    assert_eq!(exact["metrics"], json!({"records":2,"extra":1}));
    assert_eq!(exact["live"], json!({"phase":"custom"}));
    let wide: Value = serde_json::from_str(&"9".repeat(400)).unwrap();
    let result = map.write_live_summary(serde_json::value::Serializer, &wide, None::<&Value>, Some(&counts)).unwrap();
    assert_eq!(result["totals"], wide);
}

#[test]
fn map_files_keep_column_order_and_integer_sentinels() {
    use multiplet_viewer::viewer::{live_map::LiveState, mapbuilder::{EventKind, MapBuilder, Member}};
    let mut map = MapBuilder::new(&[Member { id: "a".into(), ..Default::default() }], vec![]);
    map.call_on("a", 10.0, 0.125, 1, EventKind::Think, (3, 0, 1), 0, -1.0);
    map.call_on("a", 12.0, 1.0, 2, EventKind::Wait, (4, 0, 2), 0, 0.0);
    map.by["a"].notes = Some((11.0, "Δ".into()));
    map.live = Some(LiveState::new(10.0, Default::default()));
    let bytes = String::from_utf8(map.live_agent_bytes("a").unwrap().unwrap()).unwrap();
    assert!(bytes.ends_with(r#""notes":[1.0,"Δ"],"todo":null,"peers":{}},"calls":{"t":[0.0,2.0],"d":[0.12,1.0],"s":[1,2],"k":[4,6],"i":[3,4],"o":[1,2],"q":[-1,0.0]}}"#), "{bytes}");
    assert_eq!(map.live_matrix_bytes().unwrap(), br#"{"agents":1,"channels":[],"cells":[]}"#);
}

#[test]
fn map_metadata_preserves_writer_order_and_historical_reader_defaults() {
    use multiplet_viewer::viewer::{fleetmap::FleetMap, live_map::LiveState, mapbuilder::MapBuilder};
    use serde_json::{json, Value};

    let mut map = MapBuilder::new(&[], vec![]);
    let mut live = LiveState::new(100.0, Default::default());
    live.frozen = Some(102.0);
    map.live = Some(live);
    let summary = map.write_live_summary(serde_json::value::Serializer, &Value::Null, None::<&serde_json::Map<String, Value>>, None::<&multiplet_viewer::viewer::metrics::MetricCounts>).unwrap();
    let meta = &summary["map"];
    let keys: Vec<_> = meta.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys, ["levels", "block", "chunk", "blocks", "chunks", "max_call", "kinds", "bits",
        "cell", "derivation", "message_offsets", "horizon"]);

    let read = |layout: Value| {
        let bytes = serde_json::to_vec(&json!({"agents":[], "map":layout})).unwrap();
        FleetMap::new(Box::new(move |_| Ok(Some(bytes.clone())))).unwrap()
    };
    let current = read(meta.clone());
    assert_eq!(current.meta.levels, [256, 1024, 4096]);
    assert_eq!(current.cell(), 3);
    let old = read(json!({"levels":[32], "max_call":{}, "horizon":"archived", "bits":false}));
    assert_eq!(old.meta.levels, [32]);
    assert_eq!(old.cell(), 2);
    assert_eq!(old.meta.derivation, None);
    let positional = read(json!([4, [8], [0, 9], 1, 2, 3]));
    assert_eq!(positional.cell(), 4);
    assert_eq!(positional.meta.levels, [8]);
    assert_eq!(positional.meta.message_offsets, [0, 9]);
}
