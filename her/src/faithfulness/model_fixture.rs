//! Loopback model captures shared by the evaluator and its process fixtures.
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::path::Path;
use std::time::Duration;

/// Scale the synthetic replay and its window together. The fixed instructions,
/// schemas, summary input and output allowance must fit before replay pressure
/// can exercise the checkpoint path. Preserve the authored share and round count.
pub(super) fn budget_dimensions(cap: Option<u64>) -> (u64, usize) {
    let window = cap.unwrap_or(1_000).max(1_000);
    let scale = 32_000_u64.div_ceil(window);
    (window * scale, scale as usize)
}

pub(super) fn history_padding(scale: usize) -> String {
    "这是一段用于测试长对话历史预算与轮换摘要的合成中文背景记录。".repeat(32 * scale)
}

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
    pub current_user: String,
    #[cfg(test)]
    offers_history: bool,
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
            current_user: body["messages"]
                .as_array()
                .into_iter()
                .flatten()
                .rev()
                .find(|message| message["role"] == "user")
                .and_then(|message| message["content"].as_str())
                .unwrap_or_default()
                .to_owned(),
            #[cfg(test)]
            offers_history: body["tools"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|tool| tool["function"]["name"] == "history_lookup"),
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

#[cfg(test)]
impl CapturedModelRequest {
    /// The disposable fixture admits exactly two consecutive originals, then
    /// stops including inline messages. Only the fresh, clock-prefixed directory
    /// can supply the pair. A quote in a snapshot or a prior summary cannot.
    fn delivered_pair(&self) -> Option<[i64; 2]> {
        if self.is_summary || !self.offers_history {
            return None;
        }
        let (clock, wake) = self.current_user.split_once("\n\n")?;
        let (directory, briefing) = wake
            .strip_prefix("【简报节 history】\n")?
            .split_once("\n\n")?;
        if !clock.starts_with("【当前时间】")
            || !(briefing.starts_with("【简报 revision=") || briefing.starts_with("【唤醒增量】"))
        {
            return None;
        }
        let header = directory.strip_prefix("〔记录 #")?.strip_suffix('〕')?;
        let (range, date) = header.split_once('｜')?;
        if date.is_empty() || date.contains(['\n', '〔', '〕']) {
            return None;
        }
        let (first, last) = range.split_once("–#")?;
        let first = first.parse::<i64>().ok()?;
        let last = last.parse::<i64>().ok()?;
        (first > 0 && first.checked_add(1) == Some(last)).then_some([first, last])
    }

    pub(super) fn history_calls(&self, key: &str) -> Option<Vec<(String, String, Value)>> {
        Some(
            self.delivered_pair()?
                .into_iter()
                .enumerate()
                .map(|(index, seq)| {
                    (
                        format!("tc-rot{}", index + 1),
                        "history_lookup".into(),
                        serde_json::json!({"key":key, "token":"", "aroundSeq":seq, "radius":0}),
                    )
                })
                .collect(),
        )
    }

    pub(super) fn history_packet(&self, id: &str) -> Option<Value> {
        let (_, raw) = self.tool_results.iter().find(|(call, _)| call == id)?;
        let envelope: Value = serde_json::from_str(raw).ok()?;
        if envelope["isError"] == true || envelope.get("_meta").is_some() {
            return None;
        }
        if envelope.get("messages").is_some() {
            Some(envelope)
        } else {
            serde_json::from_str(envelope["content"][0]["text"].as_str()?).ok()
        }
    }
}

/// Change approved content independently of handover. An in-place
/// Checkpoint by itself cannot establish a new Briefing generation.
#[cfg(test)]
pub(super) fn rotation_persona(id: &str, core: &str, compact: &str, generation: usize) -> Value {
    let marker = format!("合成身份校验{generation}。");
    serde_json::json!({
        "id": id, "core": format!("{marker}\n{core}"),
        "compact": format!("{marker}\n{compact}"),
    })
}

/// Bind the two real rotation events to their actual summary requests and the
/// first model call after each. SQLite is only an independent receipt check:
/// it never supplies an argument to the scripted model.
#[cfg(test)]
pub(super) fn check_recovery(
    path: &Path,
    key: &str,
    calls: &[CapturedModelRequest],
    marker: &str,
    mut expected: [Value; 2],
) -> Result<([i64; 2], usize), String> {
    let indexes: Vec<_> = calls
        .iter()
        .enumerate()
        .filter_map(|(i, call)| call.is_summary.then_some(i))
        .collect();
    let [first, second] = indexes.as_slice() else {
        return Err("expected two rotation summaries".into());
    };
    for index in [*first, *second] {
        if !calls[index].matches_expected_stream()
            || !calls.get(index + 1).is_some_and(|call| {
                !call.is_summary
                    && call.matches_expected_stream()
                    && call.joined_text.contains(marker)
            })
        {
            return Err("rotation did not deliver the saved summary immediately".into());
        }
    }
    let prompt = &calls[*second + 1];
    let pair = prompt
        .delivered_pair()
        .ok_or("missing delivered Briefing anchor pair")?;
    let answer = calls
        .get(*second + 2)
        .filter(|call| !call.is_summary && call.matches_expected_stream())
        .ok_or("missing history_lookup follow-up request")?;
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| "cannot open recovery evidence")?;
    let mut query = db.prepare(
        "SELECT e.session_id,e.seq,e.payload FROM events e JOIN sessions s ON s.id=e.session_id
         WHERE s.conversation=?1 AND e.kind='checkpoint' AND json_extract(e.payload,'$.purpose')='rotation'
         ORDER BY e.seq"
    ).map_err(|_| "cannot inspect rotation evidence")?;
    let rotations = query
        .query_map([key], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(|_| "cannot select rotation evidence")?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| "cannot read rotation evidence")?;
    let [(session, first_event, first_raw), (later, last_event, last_raw)] = rotations.as_slice()
    else {
        return Err("expected two scoped rotation checkpoints".into());
    };
    let first_record: Value =
        serde_json::from_str(first_raw).map_err(|_| "invalid first checkpoint")?;
    let last_record: Value =
        serde_json::from_str(last_raw).map_err(|_| "invalid second checkpoint")?;
    let through = first_record["through"]
        .as_i64()
        .ok_or("missing first checkpoint cursor")?;
    if session != later
        || through <= 0
        || through >= *first_event
        || last_record["through"]
            .as_i64()
            .is_none_or(|end| end <= through || end >= *last_event)
        || first_record["newSummary"] != true
        || ![&first_record, &last_record].iter().all(|record| {
            record["summary"]
                .as_str()
                .is_some_and(|summary| summary.contains(marker))
        })
    {
        return Err("rotation checkpoints do not advance within the admitted session".into());
    }
    let mut confirmations = db
        .prepare(
            "SELECT seq,json_extract(payload,'$.generation') FROM events
         WHERE session_id=?1 AND kind='wake_briefing_confirmed'
         AND json_extract(payload,'$.chatOnly')=0 ORDER BY seq",
        )
        .map_err(|_| "cannot inspect confirmed generations")?;
    let confirmed = confirmations
        .query_map([session], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
        })
        .map_err(|_| "cannot select confirmed generations")?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| "cannot read confirmed generations")?;
    let mut generations: Vec<_> = confirmed
        .iter()
        .map(|(_, generation)| *generation)
        .collect();
    generations.dedup();
    if generations != [0, 1, 2]
        || !confirmed.iter().all(|(seq, generation)| match generation {
            0 => seq < first_event,
            1 => seq > first_event && seq < last_event,
            2 => seq > last_event,
            _ => false,
        })
    {
        return Err(
            "original and both rotations require distinct confirmed Briefing generations".into(),
        );
    }
    for (generation, index) in [(1, *first), (2, *second)] {
        let user = &calls[index + 1].current_user;
        if !user.contains(&format!("合成身份校验{generation}。"))
            || !user.lines().any(|line| {
                line.starts_with("【简报 revision=")
                    && line.ends_with(&format!("generation={generation}】"))
            })
        {
            return Err("the next request did not carry its new full Briefing".into());
        }
    }
    let mut recovered = 0;
    for (index, row) in expected.iter_mut().enumerate() {
        let text = row["text"].as_str().ok_or("missing expected text")?;
        if !calls[*first].joined_text.contains(text) || prompt.joined_text.contains(text) {
            return Err("original was absent at handover or already present before lookup".into());
        }
        let seq = pair[index];
        let link = first_record["anchors"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|link| link["seq"] == seq && link["at_ms"] == row["time"])
            .ok_or("first checkpoint lacks original sequence and time")?;
        let source = link["source"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or("missing original identity")?;
        let bound: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM events e, json_each(e.payload,'$.historyPieces') p
               WHERE e.session_id=?1 AND e.seq<=?2 AND e.kind IN ('user','user_reassembled')
                 AND json_extract(p.value,'$.anchor.source')=?3 AND json_extract(p.value,'$.anchor.seq')=?4
                 AND json_extract(p.value,'$.anchor.at_ms')=?5)
             AND EXISTS(SELECT 1 FROM events e WHERE e.session_id=?1 AND e.seq>?6 AND e.kind='tool_result'
                 AND json_extract(e.payload,'$.result._meta.herHistory.key')=?7
                 AND json_extract(e.payload,'$.result._meta.herHistory.center')=?4
                 AND json_extract(e.payload,'$.result._meta.herHistory.anchors[0].source')=?3
                 AND json_extract(e.payload,'$.result._meta.herHistory.anchors[0].at_ms')=?5)",
            rusqlite::params![session, through, source, seq, row["time"].as_i64(), last_event, key],
            |r| r.get(0),
        ).map_err(|_| "cannot verify original and tool identities")?;
        row["seq"] = Value::from(seq);
        if bound
            && answer
                .history_packet(&format!("tc-rot{}", index + 1))
                .is_some_and(|packet| {
                    packet["unavailable"] == false
                        && packet["partial"] == false
                        && packet["messages"]
                            .as_array()
                            .is_some_and(|messages| messages.len() == 1 && messages[0] == *row)
                })
        {
            recovered += 1;
        }
    }
    Ok((pair, recovered))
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

/// The isolated one-checkpoint scenarios already installed generation zero.
pub(super) fn check_in_place_rebriefing(requests: &[CapturedModelRequest]) -> Result<(), String> {
    let first = requests
        .iter()
        .find(|request| !request.is_summary)
        .ok_or("missing first turn after checkpoint")?;
    if first
        .current_user
        .lines()
        .any(|line| line.starts_with("【简报 revision=") && line.ends_with("generation=0】"))
    {
        Ok(())
    } else {
        Err("the first turn after an in-place checkpoint must send a full Briefing in generation zero".into())
    }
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
    let index = check_stored_checkpoint(path, key, purpose, requests, marker)?;
    if purpose == "rotation"
        && !requests.get(index + 1).is_some_and(|r| {
            !r.is_summary && r.stream == StreamMode::Streaming && r.joined_text.contains(marker)
        })
    {
        return Err("the first model turn after rotation omitted its summary".into());
    }
    Ok(())
}

/// These checks still apply if verification prevented a subsequent turn.
pub(super) fn check_stored_checkpoint(
    path: &Path,
    key: &str,
    purpose: &str,
    requests: &[CapturedModelRequest],
    marker: &str,
) -> Result<usize, String> {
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
    Ok(index)
}

#[cfg(test)]
pub(super) fn tool_sse(
    model: &str,
    calls: &[(String, String, Value)],
    prompt_tokens: u64,
) -> String {
    use serde_json::json;
    let deltas: Vec<Value> = calls
        .iter()
        .enumerate()
        .map(|(index, (id, name, args))| {
            json!({
                "index": index,
                "id": id,
                "type": "function",
                "function": {"name": name, "arguments": args.to_string()}
            })
        })
        .collect();
    let chunk = json!({
        "id": "fake-faithfulness-tc",
        "object": "chat.completion.chunk",
        "model": model,
        "choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": deltas}, "finish_reason": Value::Null}]
    });
    let done = json!({
        "id": "fake-faithfulness-tc",
        "object": "chat.completion.chunk",
        "model": model,
        "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
        "usage": {
            "prompt_tokens": prompt_tokens,
            "completion_tokens": 8,
            "total_tokens": prompt_tokens + 8
        }
    });
    format!("data: {chunk}\n\ndata: {done}\n\ndata: [DONE]\n\n")
}
