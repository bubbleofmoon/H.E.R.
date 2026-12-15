//! Loopback model captures shared by the evaluator and its process fixtures.
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::path::Path;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StreamMode {
    NonStreaming,
    Streaming,
    Invalid,
}

#[derive(Clone, Debug)]
pub(super) struct CapturedModelRequest {
    pub model: String,
    pub joined_text: String,
    #[allow(dead_code)]
    pub tool_results: Vec<(String, String)>,
    pub is_summary: bool,
    stream: StreamMode,
}

impl CapturedModelRequest {
    pub(super) fn read(body: &Value) -> Self {
        let (joined_text, tool_results, is_summary) = extract_messages_joined_text(body);
        let stream = match body.get("stream") {
            None | Some(Value::Null | Value::Bool(false)) => StreamMode::NonStreaming,
            Some(Value::Bool(true)) => StreamMode::Streaming,
            Some(_) => StreamMode::Invalid,
        };
        Self {
            model: body
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("eval-model")
                .to_string(),
            joined_text,
            tool_results,
            is_summary,
            stream,
        }
    }

    pub(super) fn matches_expected_stream(&self) -> bool {
        if self.is_summary {
            self.stream == StreamMode::NonStreaming
        } else {
            self.stream == StreamMode::Streaming
        }
    }
}

fn extract_messages_joined_text(body: &Value) -> (String, Vec<(String, String)>, bool) {
    let mut parts = Vec::new();
    let mut tool_results = Vec::new();
    let mut is_summary = false;
    if let Some(messages) = body.get("messages").and_then(Value::as_array) {
        for msg in messages {
            let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
            if let Some(s) = msg.get("content").and_then(Value::as_str) {
                if role == "system" && s.contains("较早的聊天记录") {
                    is_summary = true;
                }
                if role == "tool" {
                    if let Some(id) = msg.get("tool_call_id").and_then(Value::as_str) {
                        tool_results.push((id.to_string(), s.to_string()));
                    }
                }
                parts.push(s.to_string());
            } else if let Some(arr) = msg.get("content").and_then(Value::as_array) {
                for item in arr {
                    if let Some(t) = item.get("text").and_then(Value::as_str) {
                        if role == "system" && t.contains("较早的聊天记录") {
                            is_summary = true;
                        }
                        parts.push(t.to_string());
                    }
                }
            }
        }
    }
    (parts.join("\n"), tool_results, is_summary)
}

/// Summary calls use the nonstreaming chat endpoint. Ordinary turns keep SSE.
pub(super) fn summary_reply(model: &str, marker: &str) -> Value {
    serde_json::json!({
        "id":"eval-summary",
        "object":"chat.completion",
        "created":1,
        "model":model,
        "choices":[{"index":0, "message":{"role":"assistant", "content":marker},"finish_reason":"stop"}],
        "usage":{"prompt_tokens":200,"completion_tokens":16,"total_tokens":216}
    })
}

/// Only disposable scenario databases are inspected. A budget checkpoint may
/// be clipped from a tiny window. A rotation has room for the saved summary
/// and must carry it in the model request immediately following the handover.
pub(super) fn check_checkpoint(
    path: &Path,
    key: &str,
    purpose: &str,
    requests: &[CapturedModelRequest],
    marker: &str,
) -> Result<(), String> {
    let index = requests
        .iter()
        .position(|r| r.is_summary)
        .ok_or_else(|| format!("{purpose} did not request a summary"))?;
    if requests
        .iter()
        .any(|r| r.is_summary && r.stream != StreamMode::NonStreaming)
    {
        return Err(format!("{purpose} requested a streamed summary"));
    }
    if requests
        .iter()
        .any(|r| !r.is_summary && r.stream != StreamMode::Streaming)
    {
        return Err(format!("{purpose} requested a non-streaming turn"));
    }
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| "cannot read fixture checkpoints")?;
    db.busy_timeout(Duration::from_secs(5))
        .map_err(|_| "cannot read fixture checkpoints")?;
    let mut stmt = db
        .prepare(
            "SELECT e.kind,e.payload FROM events e JOIN sessions s ON e.session_id=s.id
         WHERE s.conversation=?1 AND e.kind IN ('checkpoint','checkpoint_failed') ORDER BY e.seq",
        )
        .map_err(|_| "cannot inspect fixture checkpoints")?;
    let mut rows = stmt
        .query([key])
        .map_err(|_| "cannot select fixture checkpoints")?;
    let mut stored = false;
    while let Some(row) = rows
        .next()
        .map_err(|_| "cannot enumerate fixture checkpoints")?
    {
        let kind: String = row.get(0).map_err(|_| "invalid checkpoint kind")?;
        let raw: String = row.get(1).map_err(|_| "invalid checkpoint payload")?;
        let item: Value = serde_json::from_str(&raw).map_err(|_| "malformed checkpoint payload")?;
        if kind == "checkpoint_failed" {
            return Err(format!("{purpose} checkpoint failed ({})", item["class"]));
        }
        if item["purpose"] == purpose
            && item["through"].as_u64().is_some_and(|v| v > 0)
            && item["summary"]
                .as_str()
                .is_some_and(|text| text.contains(marker))
        {
            stored = true;
        }
    }
    if !stored {
        return Err(format!("{purpose} did not persist its summary"));
    }
    if purpose == "rotation"
        && !requests.get(index + 1).is_some_and(|r| {
            !r.is_summary && r.stream == StreamMode::Streaming && r.joined_text.contains(marker)
        })
    {
        return Err("the first model turn after rotation omitted its summary".into());
    }
    Ok(())
}
