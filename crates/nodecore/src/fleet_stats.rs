//! Canonical harness states.

/// Canonical categories, in display order, from the dashboard requirements.
pub const STATE_CATEGORIES: &[&str] = &[
    "in_model",
    "queued_for_admission",
    "tool",
    "wait",
    "folding",
    "paused",
    "stopped",
    "failed",
    "starting",
    "other",
];

/// The category of a raw harness state; unknown states are "other".
pub fn canonical(raw: &str) -> &'static str {
    match raw.trim().to_lowercase().replace(['-', ' '], "_").as_str() {
        "decode" | "decoding" | "in_model" | "model" | "generate" | "generating" | "inference" | "running" => "in_model",
        "queued" | "queued_for_admission" | "admission" | "admitting" | "queued_for_model" | "pending" => {
            "queued_for_admission"
        }
        "tool" | "exec" | "command" | "vm_command" | "shell" | "running_tool" | "tool_call" => "tool",
        "wait" | "waiting" | "idle" => "wait",
        "fold" | "folding" | "summary" | "summarize" | "summarizing" => "folding",
        "paused" | "pause" => "paused",
        "stopped" | "stop" | "done" | "complete" | "completed" => "stopped",
        "failed" | "fail" | "error" | "not_resumable" => "failed",
        "starting" | "start" | "startup" | "initializing" | "init" | "preparing" => "starting",
        _ => "other",
    }
}
