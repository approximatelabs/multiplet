//! Search text shared by live and saved model calls.
use serde_json::Value;

fn text(value: &Value) -> String {
    if let Some(text) = value.as_str() {
        text.to_owned()
    } else if value.is_null() {
        String::new()
    } else {
        value.to_string()
    }
}

/// The prompt messages and reply text that form the archive's full-text index.
pub fn search_text(messages: &[Value], response: impl IntoIterator<Item = String>, error: &Value) -> String {
    let mut parts = Vec::new();
    for message in messages {
        let content = &message["content"];
        let content = match content.as_array() {
            Some(chunks) => chunks
                .iter()
                .filter(|chunk| chunk.is_object())
                .map(|chunk| text(&chunk["text"]))
                .collect::<Vec<_>>()
                .join("\n"),
            None => text(content),
        };
        if !content.is_empty() {
            parts.push(content);
        }
        parts.extend(message["tool_calls"].as_array().into_iter().flatten().map(Value::to_string));
    }
    parts.extend(response.into_iter().filter(|part| !part.is_empty()));
    if !error.is_null() { parts.push(error.to_string()); }
    parts.join("\n")
}

/// Saved calls may include provider-defined reply and tool fields.
pub fn searchable(record: &Value) -> String {
    let reply = &record["reply"];
    let response = ["reasoning", "text"].map(|k| text(&reply[k])).into_iter()
        .chain(reply["tool_calls"].as_array().into_iter().flatten().map(Value::to_string));
    search_text(record["prompt"]["messages"].as_array().map(Vec::as_slice).unwrap_or_default(), response, &record["error"])
}
