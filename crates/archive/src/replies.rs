//! Keep protocol fields of hosted replies in saved runs. The node retains the
//! original captures, which may identify an upstream provider.

use multiplet_kernel::run_layout;
use multiplet_spec::{json::read_capture, Result};
use serde_json::{Map, Value};
use std::borrow::Cow;
use std::io::{BufRead, BufReader, Read, Write};

const BODY: &[&str] = &[
    "id",
    "object",
    "created",
    "model",
    "choices",
    "usage",
    "system_fingerprint",
    "service_tier",
    "type",
    "role",
    "content",
    "stop_reason",
    "stop_sequence",
    "container",
    "created_at",
    "status",
    "output",
    "incomplete_details",
    "error",
];
const USAGE: &[&str] = &[
    "prompt_tokens",
    "completion_tokens",
    "total_tokens",
    "prompt_tokens_details",
    "completion_tokens_details",
    "input_tokens",
    "output_tokens",
    "input_tokens_details",
    "output_tokens_details",
    "cache_creation_input_tokens",
    "cache_read_input_tokens",
    "cache_creation",
    "server_tool_use",
    "cost_microdollars",
    "total_cost_microdollars",
];
const DETAILS: &[&str] = &[
    "prompt_tokens_details",
    "completion_tokens_details",
    "input_tokens_details",
    "output_tokens_details",
    "cache_creation",
    "server_tool_use",
];

fn keep(object: &mut Map<String, Value>, fields: &[&str]) -> bool {
    let before = object.len();
    object.retain(|key, _| fields.contains(&key.as_str()));
    object.len() != before
}

fn reduce(object: &mut Map<String, Value>, name: Option<&str>) -> bool {
    let mut changed = false;
    if let Some(usage) = object.get_mut("usage").and_then(Value::as_object_mut) {
        changed |= keep(usage, USAGE);
        for field in DETAILS {
            if let Some(details) = usage.get_mut(*field) {
                if let Some(counts) = details.as_object_mut() {
                    let before = counts.len();
                    counts.retain(|_, value| value.is_number());
                    changed |= counts.len() != before;
                } else if !details.is_null() {
                    *details = Value::Null;
                    changed = true;
                }
            }
        }
    }
    if let (Some(name), Some(model)) = (name, object.get_mut("model")) {
        if model.as_str() != Some(name) { *model = name.into(); changed = true; }
    }
    changed
}

/// Keep the public fields of a provider reply. Return its protocol and whether it changed.
pub fn redact(body: &mut Map<String, Value>, name: Option<&str>) -> (bool, bool) {
    let tag = body.get("type").and_then(Value::as_str);
    if body.get("choices").is_some_and(|c| !c.is_null()) || tag == Some("message")
        || body.get("object").and_then(Value::as_str) == Some("response") {
        let removed = keep(body, BODY);
        return (true, reduce(body, name) || removed);
    }
    let typed = tag == Some("error");
    let Some(error) = body.get_mut("error") else { return (false, false) };
    let trimmed = error.as_object_mut().is_some_and(|fields| keep(fields, &["message", "type", "code"]));
    if trimmed || body.len() != 1 + usize::from(typed) {
        let error = body.shift_remove("error").unwrap_or_default();
        body.clear();
        if typed { body.insert("type".into(), "error".into()); }
        body.insert("error".into(), error);
        return (false, true);
    }
    (false, false)
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum Kind {
    Response,
    Event,
    Trace,
}

/// Whether a run path is a capture or trace whose replies are reduced, and the directory that
/// holds it (an instance's, `agents/instances/<id>` or `agents/<name>`, or a capture folder).
pub fn carries(path: &str) -> Option<(&str, Kind)> {
    if let Some((dir, file)) = run_layout::instance_file(path) {
        return (file == "trace.jsonl").then_some((dir, Kind::Trace));
    }
    let (dir, file) = path.rsplit_once('/')?;
    dir.strip_prefix("requests/").filter(|f| !f.is_empty() && !f.contains('/'))?;
    if file.ends_with(".response.json") {
        return Some((dir, Kind::Response));
    }
    let (_, number) = file.strip_suffix(".json")?.rsplit_once(".event-")?;
    (!number.is_empty() && number.bytes().all(|n| n.is_ascii_digit())).then_some((dir, Kind::Event))
}

fn encode(record: &Value) -> Result<Vec<u8>> {
    serde_json::to_vec(record)
        .map_err(|err| multiplet_spec::Error::new("DataError", err.to_string()))
}

fn capture<'a>(raw: &'a [u8], kind: Kind, name: Option<&str>) -> Result<Cow<'a, [u8]>> {
    let Ok(mut record) = read_capture(raw) else {
        return Ok(Cow::Borrowed(b"null\n"));
    };
    let Some(data) = record.get_mut("data").and_then(Value::as_object_mut) else {
        return Ok(Cow::Borrowed(raw));
    };
    let body = if kind == Kind::Event {
        &mut record["data"]
    } else {
        let Some(pair) = data
            .get_mut("result")
            .and_then(|result| result.get_mut("Ok"))
            .and_then(Value::as_array_mut)
            .filter(|pair| pair.len() == 2)
        else {
            return Ok(Cow::Borrowed(raw));
        };
        &mut pair[1]
    };
    if !body.as_object_mut().is_some_and(|body| redact(body, name).1) {
        return Ok(Cow::Borrowed(raw));
    }
    Ok(Cow::Owned(encode(&record)?))
}

fn trace<'a>(raw: &'a [u8], name: Option<&str>) -> Result<Cow<'a, [u8]>> {
    let Ok(mut record) = read_capture(raw) else {
        return Ok(Cow::Borrowed(b""));
    };
    let Some(model) = record.get_mut("model_meta").and_then(Value::as_object_mut) else {
        return Ok(Cow::Borrowed(raw));
    };
    if !model.get("usage").is_some_and(Value::is_object) {
        return Ok(Cow::Borrowed(raw));
    }
    if !reduce(model, name) {
        return Ok(Cow::Borrowed(raw));
    }
    let mut output = encode(&record)?;
    let trailing = raw.iter().rev().take_while(|&&byte| byte == b'\n').count();
    output.extend_from_slice(&raw[raw.len() - trailing..]);
    Ok(Cow::Owned(output))
}

pub fn copy(
    source: impl Read,
    output: &mut impl Write,
    kind: Kind,
    name: Option<&str>,
    progress: impl Fn(),
) -> Result<bool> {
    let io_error = |err: std::io::Error| multiplet_spec::Error::new("IoError", err.to_string());
    let mut source = BufReader::new(source);
    let mut raw = Vec::new();
    if kind != Kind::Trace {
        source.read_to_end(&mut raw).map_err(io_error)?;
        let kept = capture(&raw, kind, name)?;
        output.write_all(&kept).map_err(io_error)?;
        return Ok(kept.as_ref() != raw);
    }
    let mut changed = false;
    while source.read_until(b'\n', &mut raw).map_err(io_error)? != 0 {
        progress();
        let kept = trace(&raw, name)?;
        changed |= kept.as_ref() != raw;
        output.write_all(&kept).map_err(io_error)?;
        raw.clear();
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captures_and_traces_are_found_in_both_layouts() {
        let trace = "agents/instances/01a2/trace.jsonl";
        assert!(matches!(carries(trace), Some(("agents/instances/01a2", Kind::Trace))));
        assert!(matches!(carries("agents/worker/trace.jsonl"), Some(("agents/worker", Kind::Trace))));
        assert!(matches!(carries("requests/i-root_2fa/x.response.json"), Some(("requests/i-root_2fa", Kind::Response))));
        assert!(matches!(carries("requests/w/x.event-3.json"), Some(("requests/w", Kind::Event))));
        assert!(carries("requests/w/x.request.json").is_none());
        assert!(carries("agents/instances/01a2/journal.jsonl").is_none());
        assert!(crate::runfolder::rewritten("agents/instances/01a2/instance.json"));
        assert!(crate::runfolder::rewritten("agents/w/agent.json"));
    }

    #[test]
    fn hosted_capture_keeps_protocol_fields_and_masks_provider_details() {
        let input = br#"{"data":{"result":{"Ok":[200,{"model":"provider/model","provider":"upstream","choices":[{"message":{"content":"hello\ud800"}}],"usage":{"prompt_tokens":17,"provider_hint":"region","prompt_tokens_details":{"cached_tokens":3,"upstream":"region","bool":true}}}]}}}"#;
        let output = capture(input, Kind::Response, Some("public-model")).unwrap();
        let text = std::str::from_utf8(&output).unwrap();
        assert!(text.contains("public-model"));
        assert!(text.contains("hello�"));
        assert!(text.contains("cached_tokens"));
        assert!(!text.contains("provider"));
        assert!(!text.contains("region"));
        assert!(!text.contains("bool"));
    }

    #[test]
    fn filters_stream_events_and_trace_metadata_with_lone_surrogates() {
        let event = br#"{"data":{"type":"message","model":"private","content":"\udfff","provider":"secret"}}"#;
        let output = capture(event, Kind::Event, Some("public")).unwrap();
        let result: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(
            result["data"],
            serde_json::json!({"type":"message", "model":"public", "content":"�"})
        );

        let input = br#"{"model_\u006deta":{"model":"private","usage":{"output_tokens":3,"provider":"secret"}},"text":"\udc00"}
"#;
        let mut output = Vec::new();
        assert!(copy(
            input.as_slice(),
            &mut output,
            Kind::Trace,
            Some("public"),
            || {}
        )
        .unwrap());
        let result: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(
            result["model_meta"],
            serde_json::json!({"model":"public", "usage":{"output_tokens":3}})
        );
        assert_eq!(result["text"], "�");
        assert!(output.ends_with(b"\n"));
    }

    #[test]
    fn malformed_reply_records_fail_closed() {
        let invalid = br#"{"data":{"choices":[],"provider":"secret"}"#;
        for kind in [Kind::Response, Kind::Event] {
            let mut output = Vec::new();
            assert!(copy(invalid.as_slice(), &mut output, kind, None, || {}).unwrap());
            assert_eq!(output, b"null\n");
        }
        let input =
            b"{\"model_meta\":{\"model\":\"secret\"}\n{\"model_meta\":\"secret\"\xff}\n{}\n";
        let mut output = Vec::new();
        assert!(copy(input.as_slice(), &mut output, Kind::Trace, None, || {}).unwrap());
        assert_eq!(output, b"{}\n");
    }
}
