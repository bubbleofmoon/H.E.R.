//! Persona self-edit suggestions store (`data/evolution.db` `persona_suggestions`), evidence
//! guard, locked-part guard, independent checker, faithfulness verification, weekly/monthly drift
//! limits, owner notices, and one-step undo (`docs/agents/prompts-modes.md`, Ticket #31 / #553).

mod manual;
mod undo;

use crate::conversation_state::ConversationState;
use crate::evolution_store::{
    clear_persona_auto_paused_tx, find_persona_suggestion, insert_ledger_entry_in_tx,
    insert_new_suggestion_tx, is_persona_auto_paused_tx, load_persona_suggestions_doc,
    load_suggestion_tx, mutate_persona_suggestions, save_suggestion_tx,
    set_persona_auto_paused_tx, weekly_auto_applied_count_tx,
};
use crate::runtime::{PathIntent, RuntimeArea, RuntimeContext};
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::time::Duration;

const EVIDENCE_IDS_MAX: usize = 20;
const WEEK_MS: i64 = 7 * 86_400_000;
const MONTH_MS: i64 = 30 * 86_400_000;
const MONTHLY_DRIFT_CAP: f64 = 0.15;
const CHECKER_TIMEOUT: Duration = Duration::from_secs(60);

type Failure = (u16, String);

fn fail(status: u16, message: &str) -> Failure {
    (status, message.to_string())
}

fn now() -> i64 {
    crate::parity_clock::now_ms() as i64
}

pub fn load(context: &RuntimeContext) -> Result<Value, Failure> {
    let mut doc = load_persona_suggestions_doc(context)?;
    if let Some(items) = doc["suggestions"].as_array_mut() {
        for item in items {
            manual::display_pending(item);
        }
    }
    Ok(doc)
}

use crate::regression_gate::{
    is_locked_part, parse_checker_json, split_evolving_core,
};

fn check_candidate_safety(context: &RuntimeContext, text: &str) -> Result<(), Failure> {
    if !crate::model_text_policy::denied_terms(text).is_empty()
        || !crate::model_text_policy::denied_provider_terms(text).is_empty()
    {
        return Err(fail(400, "proposed text contains forbidden terms"));
    }
    if let Ok(mut secrets) = crate::settings::stored_secrets(context) {
        secrets.extend(crate::settings::harness_credential(context));
        if secrets.iter().any(|s| !s.is_empty() && text.contains(s)) {
            return Err(fail(400, "proposed text cannot contain credentials"));
        }
    }
    Ok(())
}

fn parse_names_patch(text: &str) -> Result<Vec<String>, Failure> {
    let items: Vec<String> = if text.trim_start().starts_with('[') {
        let parsed: Vec<String> = serde_json::from_str(text)
            .map_err(|_| fail(400, "names proposal must be a JSON array or comma-separated list"))?;
        parsed
    } else {
        text.split([',', '，', '\n'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    };
    if items.len() > 10 {
        return Err(fail(400, "names must have at most 10 entries"));
    }
    for name in &items {
        let trimmed = name.trim();
        if trimmed.is_empty()
            || trimmed.contains('\n')
            || crate::text_util::utf16_len(trimmed) > 40
        {
            return Err(fail(400, "each name must be a single line of at most 40 characters"));
        }
    }
    Ok(items
        .into_iter()
        .map(|s| s.trim().to_string())
        .collect())
}

fn parse_traits_patch(text: &str) -> Result<Value, Failure> {
    let trimmed = text.trim();
    let neediness = if let Ok(n) = trimmed.parse::<u64>() {
        n
    } else {
        let val: Value = serde_json::from_str(trimmed)
            .map_err(|_| fail(400, "traits proposal must be JSON {\"neediness\": 0..3}"))?;
        let Some(obj) = val.as_object() else {
            return Err(fail(400, "traits proposal must be an object"));
        };
        if obj.len() != 1 {
            return Err(fail(400, "traits only supports neediness"));
        }
        obj.get("neediness")
            .and_then(Value::as_u64)
            .ok_or_else(|| fail(400, "traits.neediness must be 0-3"))?
    };
    if neediness > 3 {
        return Err(fail(400, "traits.neediness must be 0-3"));
    }
    Ok(json!({ "neediness": neediness }))
}

/// Validates `part` and `proposed_text` against locked-part rules, the ~200-token evolving core
/// cap, budgets, and model-text safety rules, returning the overlay JSON object for `personas.rs`.
pub(crate) fn validate_and_build_patch(
    context: &RuntimeContext,
    active_version: &Value,
    part: &str,
    proposed_text: &str,
) -> Result<(String, Value), Failure> {
    let part_trimmed = part.trim();
    if is_locked_part(part_trimmed) {
        return Err(fail(400, "locked persona part cannot be edited by suggestions"));
    }
    let normalized = crate::initial_prompts::normalize_text(proposed_text);
    check_candidate_safety(context, &normalized)?;
    match part_trimmed {
        "notes" => {
            if crate::text_util::utf16_len(&normalized) > 20_000 {
                return Err(fail(400, "notes is too long"));
            }
            Ok(("notes".to_string(), json!({ "notes": normalized })))
        }
        "core" => {
            let active_core = active_version["core"].as_str().unwrap_or("");
            let (locked_prefix, _) = split_evolving_core(active_core);
            let evolving = if let Some((prefix, rest)) =
                normalized.split_once(crate::persona::EVOLVING_CORE_MARKER)
            {
                if prefix.trim_end() != locked_prefix.trim_end() {
                    return Err(fail(
                        400,
                        "basic identity in persona core is locked and cannot be altered",
                    ));
                }
                rest.trim().to_string()
            } else {
                normalized.trim().to_string()
            };
            let evolving_tokens = crate::briefing::estimate_tokens(&evolving);
            if evolving_tokens > crate::persona::EVOLVING_CORE_TOKENS_MAX {
                return Err(fail(
                    400,
                    &format!(
                        "evolving core section uses {evolving_tokens} estimated tokens; at most {}",
                        crate::persona::EVOLVING_CORE_TOKENS_MAX
                    ),
                ));
            }
            let merged_core = if evolving.is_empty() {
                locked_prefix.trim_end().to_string()
            } else if locked_prefix.trim_end().is_empty() {
                format!("{}\n{}", crate::persona::EVOLVING_CORE_MARKER, evolving)
            } else {
                format!(
                    "{}\n\n{}\n{}",
                    locked_prefix.trim_end(),
                    crate::persona::EVOLVING_CORE_MARKER,
                    evolving
                )
            };
            let core_tokens = crate::briefing::estimate_tokens(&merged_core);
            if core_tokens > crate::persona::CORE_TOKENS_MAX {
                return Err(fail(
                    409,
                    &format!(
                        "core uses {core_tokens} estimated tokens; at most {}",
                        crate::persona::CORE_TOKENS_MAX
                    ),
                ));
            }
            if crate::text_util::utf16_len(&merged_core) > 20_000 {
                return Err(fail(400, "core is too long"));
            }
            Ok(("core".to_string(), json!({ "core": merged_core })))
        }
        "compact" => {
            if normalized.trim().is_empty() {
                return Err(fail(400, "compact proposal cannot be empty"));
            }
            let compact_tokens = crate::briefing::estimate_tokens(&normalized);
            if compact_tokens > crate::persona::COMPACT_TOKENS_MAX {
                return Err(fail(
                    409,
                    &format!(
                        "compact uses {compact_tokens} estimated tokens; at most {}",
                        crate::persona::COMPACT_TOKENS_MAX
                    ),
                ));
            }
            Ok(("compact".to_string(), json!({ "compact": normalized })))
        }
        "names" => {
            let names = parse_names_patch(&normalized)?;
            Ok(("names".to_string(), json!({ "names": names })))
        }
        "traits" => {
            let traits = parse_traits_patch(&normalized)?;
            Ok(("traits".to_string(), json!({ "traits": traits })))
        }
        _ => Err(fail(400, "unsupported persona part for suggestion")),
    }
}

#[derive(Clone, Debug)]
struct VerifiedEvidence {
    id: String,
    conversation: String,
    text: String,
}

fn scalar_id(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::String(s) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Value::Number(n) => n.as_i64().map(|i| i.to_string()).or_else(|| n.as_u64().map(|u| u.to_string())),
        _ => None,
    }
}

fn extract_result_message_ids(val: &Value) -> Vec<String> {
    let mut out = Vec::new();
    for key in ["messageId", "message_id"] {
        if let Some(id) = scalar_id(val.get(key)) {
            out.push(id);
        }
    }
    if let Some(arr) = val.get("messageIds").and_then(Value::as_array) {
        for item in arr {
            if let Some(id) = scalar_id(Some(item)) {
                out.push(id);
            }
        }
    }
    if let Some(arr) = val.get("confirmed").and_then(Value::as_array) {
        for item in arr {
            if let Some(id) = scalar_id(Some(item)) {
                out.push(id);
            }
        }
    }
    out
}

fn parse_tool_result_text(raw: &str) -> Value {
    if let Ok(val) = serde_json::from_str::<Value>(raw) {
        if let Some(text) = val
            .get("content")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(|item| item.get("text"))
            .and_then(Value::as_str)
        {
            if let Ok(inner) = serde_json::from_str::<Value>(text) {
                return inner;
            }
        }
        return val;
    }
    Value::Null
}

fn open_conversations_db_readonly(context: &RuntimeContext) -> Option<Connection> {
    for sidecar in [
        "conversations.db-wal",
        "conversations.db-shm",
        "conversations.db-journal",
    ] {
        context
            .resolve_path(RuntimeArea::Data, sidecar, PathIntent::ReadOptionalFile)
            .ok()?;
    }
    let path = context
        .resolve_path(RuntimeArea::Data, crate::harness::store::DB, PathIntent::ReadOptionalFile)
        .ok()?;
    if std::fs::symlink_metadata(&path).is_err() {
        return None;
    }
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .ok()?;
    let _ = conn.busy_timeout(Duration::from_secs(2));
    Some(conn)
}

#[derive(Clone, Debug)]
enum EvidenceMatch {
    Valid { conversation: String, text: String },
    Forbidden(&'static str),
}

fn evidence_belongs_to_persona(
    personas_doc: &Value,
    conv_key: &str,
    persona_id: &str,
    msg_persona: Option<&str>,
    msg_time_ms: Option<i64>,
) -> bool {
    if let Some(mp) = msg_persona {
        return mp == persona_id;
    }
    if crate::persona::effective_id_in_doc(personas_doc, conv_key).as_deref() != Some(persona_id) {
        return false;
    }
    if let Some(floor_ms) = crate::persona::reassigned_floor(personas_doc, conv_key, persona_id) {
        return msg_time_ms.is_some_and(|t| t >= floor_ms);
    }
    true
}

fn check_social_v2_evidence(
    social_doc: &crate::conversation_state::SocialDocument,
    personas_doc: &Value,
    persona_id: &str,
    wanted_id: &str,
) -> Option<EvidenceMatch> {
    let mut valid_match: Option<EvidenceMatch> = None;
    for conv_key in social_doc.conversation_keys() {
        let Some(conv) = social_doc.conversation(&conv_key) else {
            continue;
        };
        let recent = conv
            .field("recentMessages")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(crate::conversation_state::UnreadMessage::from_value);
        let unread = conv.unread().iter().cloned();
        for msg in recent.chain(unread) {
            let Some(mid) = scalar_id(msg.message_id()) else {
                continue;
            };
            if mid != wanted_id {
                continue;
            }
            if !msg.is_self() {
                return Some(EvidenceMatch::Forbidden(
                    "evidence must come only from HER's own messages",
                ));
            }
            let msg_persona = msg.field("personaId").and_then(Value::as_str);
            let msg_time = msg.field("time").and_then(Value::as_i64);
            if !evidence_belongs_to_persona(
                personas_doc,
                &conv_key,
                persona_id,
                msg_persona,
                msg_time,
            ) {
                return Some(EvidenceMatch::Forbidden(
                    "evidence comes from a conversation where another persona was active",
                ));
            }
            let text = msg
                .field("fullText")
                .and_then(Value::as_str)
                .or_else(|| msg.text())
                .unwrap_or("")
                .to_string();
            valid_match = Some(EvidenceMatch::Valid {
                conversation: conv_key.clone(),
                text,
            });
        }
    }
    valid_match
}

fn check_conversations_db_evidence(
    conn: &Connection,
    personas_doc: &Value,
    persona_id: &str,
    wanted_id: &str,
) -> Option<EvidenceMatch> {
    // Refuse if a user inbound event carries this messageId.
    if let Ok(mut stmt) = conn.prepare(
        "SELECT e.payload FROM events e WHERE e.kind = 'user'",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
            for row in rows.flatten() {
                if let Ok(payload) = serde_json::from_str::<Value>(&row) {
                    if scalar_id(payload.get("messageId")).as_deref() == Some(wanted_id)
                        || scalar_id(payload.get("id")).as_deref() == Some(wanted_id)
                    {
                        return Some(EvidenceMatch::Forbidden(
                            "evidence must come only from HER's own messages",
                        ));
                    }
                }
            }
        }
    }

    // Check completed QQ send tool_runs.
    if let Ok(mut stmt) = conn.prepare(
        "SELECT t.conversation, tr.arguments, tr.result, t.begun_ms
         FROM tool_runs tr
         JOIN turns t ON tr.turn_id = t.id
         WHERE tr.state = 'completed'
           AND tr.name IN ('qq_send_message', 'qq_send_burst', 'qq_send_group_message', 'qq_send_private_message', 'qq_reply')",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, i64>(3)?,
            ))
        }) {
            for row in rows.flatten() {
                let (conv_key, args_raw, res_raw, begun_ms) = row;
                let Some(res_raw) = res_raw else { continue };
                let parsed = parse_tool_result_text(&res_raw);
                let ids = extract_result_message_ids(&parsed);
                if ids.iter().any(|id| id == wanted_id) {
                    let msg_persona = parsed.get("personaId").and_then(Value::as_str);
                    if !evidence_belongs_to_persona(
                        personas_doc,
                        &conv_key,
                        persona_id,
                        msg_persona,
                        Some(begun_ms),
                    ) {
                        return Some(EvidenceMatch::Forbidden(
                            "evidence comes from a conversation where another persona was active",
                        ));
                    }
                    let args_val: Value =
                        serde_json::from_str(&args_raw).unwrap_or(Value::Null);
                    let snippet = args_val["text"]
                        .as_str()
                        .or_else(|| args_val["message"].as_str())
                        .unwrap_or("")
                        .to_string();
                    return Some(EvidenceMatch::Valid {
                        conversation: conv_key,
                        text: snippet,
                    });
                }
            }
        }
    }

    // Check assistant / tool_result events.
    if let Ok(mut stmt) = conn.prepare(
        "SELECT t.conversation, e.kind, e.payload, e.created_ms
         FROM events e
         JOIN turns t ON e.turn_id = t.id
         WHERE e.kind IN ('assistant', 'tool_result')",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
            ))
        }) {
            for row in rows.flatten() {
                let (conv_key, kind, payload_raw, created_ms) = row;
                let Ok(payload) = serde_json::from_str::<Value>(&payload_raw) else {
                    continue;
                };
                let matched = if kind == "assistant" {
                    scalar_id(payload.get("messageId")).as_deref() == Some(wanted_id)
                        || scalar_id(payload.get("id")).as_deref() == Some(wanted_id)
                } else {
                    extract_result_message_ids(&payload)
                        .iter()
                        .any(|id| id == wanted_id)
                        || payload
                            .get("result")
                            .and_then(Value::as_str)
                            .is_some_and(|s| {
                                extract_result_message_ids(&parse_tool_result_text(s))
                                    .iter()
                                    .any(|id| id == wanted_id)
                            })
                };
                if matched {
                    let msg_persona = payload.get("personaId").and_then(Value::as_str);
                    if !evidence_belongs_to_persona(
                        personas_doc,
                        &conv_key,
                        persona_id,
                        msg_persona,
                        Some(created_ms),
                    ) {
                        return Some(EvidenceMatch::Forbidden(
                            "evidence comes from a conversation where another persona was active",
                        ));
                    }
                    let text = payload["text"].as_str().unwrap_or("").to_string();
                    return Some(EvidenceMatch::Valid {
                        conversation: conv_key,
                        text,
                    });
                }
            }
        }
    }
    None
}

fn check_outbox_evidence(
    context: &RuntimeContext,
    personas_doc: &Value,
    persona_id: &str,
    wanted_id: &str,
) -> Option<EvidenceMatch> {
    let text = context
        .read_optional_text(RuntimeArea::Data, crate::send_outbox::ISOLATED_OUTBOX_FILE)
        .ok()
        .flatten()?;
    let Ok(records) = crate::runtime::parse_evidence_jsonl(
        &text,
        crate::send_outbox::ISOLATED_OUTBOX_FILE,
        "outbox damaged",
    ) else {
        return None;
    };
    struct OutboxIntent {
        conv_key: String,
        msgs: Vec<String>,
        persona_id: Option<String>,
        t: Option<i64>,
    }
    let mut intents: HashMap<String, OutboxIntent> = HashMap::new();
    for rec in &records {
        if rec["k"] == "intent" {
            if let (Some(batch), Some(key)) = (rec["batch"].as_str(), rec["key"].as_str()) {
                let msgs = rec["messages"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                intents.insert(
                    batch.to_string(),
                    OutboxIntent {
                        conv_key: key.to_string(),
                        msgs,
                        persona_id: rec["personaId"].as_str().map(str::to_string),
                        t: rec["t"].as_i64(),
                    },
                );
            }
        }
    }
    for rec in &records {
        if rec["k"] == "confirmed" && scalar_id(rec.get("messageId")).as_deref() == Some(wanted_id)
        {
            if let Some(batch) = rec["batch"].as_str() {
                if let Some(intent) = intents.get(batch) {
                    let msg_time = rec["t"].as_i64().or(intent.t);
                    if !evidence_belongs_to_persona(
                        personas_doc,
                        &intent.conv_key,
                        persona_id,
                        intent.persona_id.as_deref(),
                        msg_time,
                    ) {
                        return Some(EvidenceMatch::Forbidden(
                            "evidence comes from a conversation where another persona was active",
                        ));
                    }
                    let idx = rec["idx"].as_u64().unwrap_or(0) as usize;
                    let snippet = intent.msgs.get(idx).cloned().unwrap_or_default();
                    return Some(EvidenceMatch::Valid {
                        conversation: intent.conv_key.clone(),
                        text: snippet,
                    });
                }
            }
        }
    }
    None
}

/// Verifies every cited evidence message ID belongs ONLY to HER's own messages in conversations
/// where `persona_id` was active. Never accepts group member claims, non-HER messages, or
/// other-persona messages.
fn verify_evidence_messages(
    context: &RuntimeContext,
    personas_doc: &Value,
    persona_id: &str,
    evidence_ids: &[String],
) -> Result<Vec<VerifiedEvidence>, Failure> {
    if evidence_ids.is_empty() {
        return Err(fail(400, "at least one own evidence message id is required"));
    }
    if evidence_ids.len() > EVIDENCE_IDS_MAX {
        return Err(fail(400, "too many evidence message ids"));
    }
    let social_doc = ConversationState::for_runtime(context)
        .read_optional_document()
        .map_err(|_| fail(503, "conversation state is unavailable"))?;
    let conv_db = open_conversations_db_readonly(context);

    let mut verified = Vec::with_capacity(evidence_ids.len());
    for wanted_id in evidence_ids {
        // Check social-v2 first so non-self messages are always caught even if IDs collide.
        if let Some(res) = check_social_v2_evidence(&social_doc, personas_doc, persona_id, wanted_id)
        {
            match res {
                EvidenceMatch::Forbidden(msg) => return Err(fail(403, msg)),
                EvidenceMatch::Valid { conversation, text } => {
                    verified.push(VerifiedEvidence {
                        id: wanted_id.clone(),
                        conversation,
                        text,
                    });
                    continue;
                }
            }
        }
        if let Some(conn) = conv_db.as_ref() {
            if let Some(res) =
                check_conversations_db_evidence(conn, personas_doc, persona_id, wanted_id)
            {
                match res {
                    EvidenceMatch::Forbidden(msg) => return Err(fail(403, msg)),
                    EvidenceMatch::Valid { conversation, text } => {
                        verified.push(VerifiedEvidence {
                            id: wanted_id.clone(),
                            conversation,
                            text,
                        });
                        continue;
                    }
                }
            }
        }
        if let Some(res) = check_outbox_evidence(context, personas_doc, persona_id, wanted_id) {
            match res {
                EvidenceMatch::Forbidden(msg) => return Err(fail(403, msg)),
                EvidenceMatch::Valid { conversation, text } => {
                    verified.push(VerifiedEvidence {
                        id: wanted_id.clone(),
                        conversation,
                        text,
                    });
                    continue;
                }
            }
        }
        return Err(fail(
            403,
            "cited evidence could not be verified as HER's own message for this persona",
        ));
    }
    Ok(verified)
}

fn snapshot_text(version: &Value) -> String {
    let core = version["core"].as_str().unwrap_or("");
    let notes = version["notes"].as_str().unwrap_or("");
    let compact = version["compact"].as_str().unwrap_or("");
    let names = version["names"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(",")
        })
        .unwrap_or_default();
    let neediness = version["traits"]["neediness"].as_u64().unwrap_or(1);
    format!("{core}\n{notes}\n{compact}\n{names}\n{neediness}")
}

fn char_levenshtein(a: &[char], b: &[char]) -> usize {
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0usize; b.len() + 1];
    for (i, &ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

pub(crate) fn text_drift_ratio(baseline: &Value, candidate: &Value) -> f64 {
    let a: Vec<char> = snapshot_text(baseline).chars().collect();
    let b: Vec<char> = snapshot_text(candidate).chars().collect();
    let denom = a.len().max(b.len()).max(1);
    if denom > 4000 {
        // Bounded multiset fallback for extreme (>4000-char) texts to keep latency < 5ms.
        let mut counts: HashMap<char, isize> = HashMap::new();
        for &c in &a {
            *counts.entry(c).or_insert(0) += 1;
        }
        for &c in &b {
            *counts.entry(c).or_insert(0) -= 1;
        }
        let diff: usize = counts.values().map(|v| v.unsigned_abs()).sum();
        return (diff as f64 / 2.0) / denom as f64;
    }
    char_levenshtein(&a, &b) as f64 / denom as f64
}

fn overlay_candidate(active: &Value, patch: &Value) -> Value {
    let mut candidate = active.clone();
    if let Some(obj) = patch.as_object() {
        for (k, v) in obj {
            candidate[k.as_str()] = v.clone();
        }
    }
    candidate
}

fn weekly_auto_applied_count(doc: &Value, persona_id: &str, now_ms: i64) -> usize {
    let cutoff = now_ms - WEEK_MS;
    doc["suggestions"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter(|s| {
                    s["personaId"].as_str() == Some(persona_id)
                        && s["mode"].as_str() == Some("auto")
                        && (s["status"] == "applied"
                            || (s["status"] == "reverted" && s["resolvedBy"] == "undo"
                                && matches!(s["applicationOrigin"].as_str(), Some("auto" | "narrowed"))))
                        && s["createdAt"].as_i64().is_some_and(|t| t >= cutoff)
                })
                .count()
        })
        .unwrap_or(0)
}

fn send_owner_alert(context: &RuntimeContext, cfg: &Value, text: &str, dedupe_key: &str) {
    crate::admin_alert::notify_notice(context, cfg, text, dedupe_key);
}

fn current_part_preview(active: &Value, part: &str) -> String {
    match part {
        "core" => split_evolving_core(active["core"].as_str().unwrap_or("")).1.to_string(),
        "notes" => active["notes"].as_str().unwrap_or("").to_string(),
        "compact" => active["compact"].as_str().unwrap_or("").to_string(),
        "names" => active["names"].to_string(),
        "traits" => active["traits"].to_string(),
        _ => String::new(),
    }
}

pub(crate) const CHECKER_SYSTEM_PROMPT: &str = "你是独立的人设审校者。根据人设当前设定、拟修改字段、修改理由和她自己的历史发言证据，判断是否应该批准本次微调。要求保持人设核心性格一致，不越权、不引入外部规则修改。只输出一行 JSON：{\"approved\": true|false, \"reason\": \"简短原因\"}。";

fn resolve_active_route(
    context: &RuntimeContext,
    cfg: &Value,
    conversation: &str,
    active_route: Option<(&str, &str)>,
) -> (String, String) {
    let mut secrets = crate::settings::stored_secrets(context).unwrap_or_default();
    secrets.extend(crate::settings::harness_credential(context));
    if let Some((route_id, model_id)) = active_route {
        let r = crate::harness::routes::redact_credentials(route_id, &secrets);
        let m = crate::harness::routes::redact_credentials(model_id, &secrets);
        if !r.is_empty() && !m.is_empty() {
            return (r, m);
        }
    }
    if let Ok(chain) = crate::harness::routes::chain(cfg) {
        let selected = if conversation.trim().is_empty() {
            crate::settings::HARNESS_FIRST_ROUTE
                .read(cfg)
                .as_str()
                .map(str::to_string)
        } else {
            crate::harness::routes::selected(context, cfg, conversation)
        };
        let order = crate::harness::routes::conversation_order(&chain, selected.as_deref());
        if let Some(first) = order.first() {
            return (
                crate::harness::routes::redact_credentials(&first.id, &secrets),
                crate::harness::routes::redact_credentials(&first.model, &secrets),
            );
        }
    }
    ("unspecified".to_string(), "unspecified".to_string())
}

fn summarize_edit(part: &str, proposed_text: &str) -> String {
    let single_line: String = crate::initial_prompts::normalize_text(proposed_text)
        .chars()
        .map(|c| if matches!(c, '\r' | '\n' | '\t') { ' ' } else { c })
        .collect();
    let preview = crate::text_util::truncate_text(single_line.trim(), 120);
    format!("{part}: {preview}")
}

fn record_ledger_best_effort(
    context: &RuntimeContext,
    input: crate::evolution_ledger::NewLedgerEntry,
) {
    if let Err((_, err)) = crate::evolution_ledger::record_entry(context, input) {
        crate::safe_eprintln!("[evolution-ledger] failed to record entry: {err}");
    }
}

#[allow(clippy::too_many_arguments)]
fn ledger_entry_from_suggestion(
    context: &RuntimeContext,
    suggestion: &Value,
    status: crate::evolution_ledger::LedgerStatus,
    version_before: Option<u64>,
    version_after: Option<u64>,
    observed_outcome: String,
    gate_summary: Option<Value>,
) -> crate::evolution_ledger::NewLedgerEntry {
    let persona_id = suggestion["personaId"].as_str().unwrap_or("").to_string();
    let part = suggestion["part"].as_str().unwrap_or("notes").to_string();
    let proposed_text = suggestion["proposedText"].as_str().unwrap_or("");
    let patch = if suggestion["patch"].is_object() {
        suggestion["patch"].clone()
    } else {
        json!({ part.as_str(): proposed_text })
    };
    let edit_fingerprint = suggestion["editFingerprint"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            crate::evolution_ledger::compute_edit_fingerprint(&persona_id, &part, &patch)
        });
    let edit_summary = suggestion["editSummary"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| summarize_edit(&part, proposed_text));
    let problem_tag = crate::evolution_ledger::normalize_problem_tag(
        suggestion["problemTag"].as_str(),
        &part,
    );
    let rationale = suggestion["reason"].as_str().unwrap_or("").to_string();
    let predicted_outcome = suggestion["predictedOutcome"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("在保持人设一致性的前提下优化 {part}"));

    let (model_route, model_id) = match (
        suggestion["modelRoute"].as_str().filter(|s| !s.is_empty()),
        suggestion["modelId"].as_str().filter(|s| !s.is_empty()),
    ) {
        (Some(r), Some(m)) => (r.to_string(), m.to_string()),
        _ => {
            let cfg = context.load_config().unwrap_or_else(|_| json!({}));
            let conv = suggestion["conversation"].as_str().unwrap_or("");
            resolve_active_route(context, &cfg, conv, None)
        }
    };

    crate::evolution_ledger::NewLedgerEntry {
        created_at_ms: None,
        round: None,
        tier: crate::evolution_ledger::LedgerTier::Tier1Persona,
        target_kind: "persona".to_string(),
        target_id: persona_id,
        problem_tag,
        status,
        edit_summary,
        edit_fingerprint,
        rationale,
        predicted_outcome,
        observed_outcome,
        model_route,
        model_id,
        version_before,
        version_after,
        suggestion_id: suggestion["id"].as_str().map(str::to_string),
        gate_summary,
    }
}

/// Companion-mode tool `persona_suggest_edit` entry point for unit tests.
#[cfg(test)]
pub(crate) fn submit_from_tool(
    context: &RuntimeContext,
    cfg: &Value,
    conversation: &str,
    args: &Value,
) -> Result<Value, String> {
    submit_from_tool_with_route(context, cfg, conversation, args, None)
}

pub(crate) fn submit_from_tool_with_route(
    context: &RuntimeContext,
    cfg: &Value,
    conversation: &str,
    args: &Value,
    active_route: Option<(&str, &str)>,
) -> Result<Value, String> {
    if !crate::persona::applies(context) {
        return Err("当前模式不使用人设。".to_string());
    }
    let part = args["part"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "请提供要建议修改的字段 part。".to_string())?;
    let proposed_text = args["proposedText"]
        .as_str()
        .ok_or_else(|| "请提供 proposedText。".to_string())?;
    let reason = args["reason"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "请提供修改理由 reason。".to_string())?;
    check_candidate_safety(context, reason).map_err(|(_, e)| e)?;
    let raw_problem_tag = args.get("problemTag").and_then(Value::as_str);
    if let Some(tag) = raw_problem_tag.map(str::trim).filter(|s| !s.is_empty()) {
        check_candidate_safety(context, tag).map_err(|(_, e)| e)?;
    }
    let raw_predicted_outcome = args
        .get("predictedOutcome")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(pred) = raw_predicted_outcome {
        check_candidate_safety(context, pred).map_err(|(_, e)| e)?;
    }

    let raw_ids = args["evidenceMessageIds"]
        .as_array()
        .ok_or_else(|| "请提供 evidenceMessageIds 数组。".to_string())?;
    let mut evidence_ids = Vec::new();
    let mut seen = HashSet::new();
    for item in raw_ids {
        let Some(id) = scalar_id(Some(item)) else {
            return Err("evidenceMessageIds 必须为非空消息编号。".to_string());
        };
        if seen.insert(id.clone()) {
            evidence_ids.push(id);
        }
    }

    // Read persona library snapshot (no lock held across evidence checks or network I/O).
    let personas_doc = crate::persona::load(context).map_err(|(_, e)| e)?;
    let persona_id = crate::persona::effective_id_in_doc(&personas_doc, conversation)
        .ok_or_else(|| "当前会话尚未分配人设。".to_string())?;
    let persona_entry = personas_doc["personas"]
        .get(&persona_id)
        .filter(|p| p.is_object())
        .cloned()
        .ok_or_else(|| "当前人设不存在。".to_string())?;
    let active_ver = crate::persona::active_version_record(&personas_doc, &persona_id)
        .ok_or_else(|| "当前人设没有已批准的生效版本。".to_string())?;

    let (canonical_part, patch) = match validate_and_build_patch(context, &active_ver, part, proposed_text) {
        Ok(res) => res,
        Err((_, err)) => {
            let summary = crate::regression_gate::rejected_patch_summary(&err);
            let fail_patch = json!({ part: proposed_text });
            let fail_fp = crate::evolution_ledger::compute_edit_fingerprint(
                &persona_id,
                &part.trim().to_ascii_lowercase(),
                &fail_patch,
            );
            let (model_route, model_id) =
                resolve_active_route(context, cfg, conversation, active_route);
            let problem_tag =
                crate::evolution_ledger::normalize_problem_tag(raw_problem_tag, part);
            record_ledger_best_effort(
                context,
                crate::evolution_ledger::NewLedgerEntry {
                    created_at_ms: None,
                    round: None,
                    tier: crate::evolution_ledger::LedgerTier::Tier1Persona,
                    target_kind: "persona".to_string(),
                    target_id: persona_id,
                    problem_tag,
                    status: crate::evolution_ledger::LedgerStatus::Rejected,
                    edit_summary: summarize_edit(part, proposed_text),
                    edit_fingerprint: fail_fp,
                    rationale: reason.to_string(),
                    predicted_outcome: raw_predicted_outcome
                        .unwrap_or("Layer-1 validation")
                        .to_string(),
                    observed_outcome: format!("Layer-1 rejected: {err}"),
                    model_route,
                    model_id,
                    version_before: active_ver["version"].as_u64(),
                    version_after: None,
                    suggestion_id: None,
                    gate_summary: Some(crate::regression_gate::gate_summary_json(&summary)),
                },
            );
            return Err(err);
        }
    };
    let verified_evidence =
        verify_evidence_messages(context, &personas_doc, &persona_id, &evidence_ids)
            .map_err(|(_, e)| e)?;

    let persona_name = active_ver["name"].as_str().unwrap_or("").to_string();
    let base_version = active_ver["version"].as_u64().unwrap_or(1);
    let edit_mode = crate::persona::normalized_edit_mode(&active_ver);
    let auto_rules = crate::persona::normalized_rules_or_default(&active_ver);
    let allowed_parts: Vec<String> = auto_rules["parts"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let per_week = auto_rules["perWeek"].as_u64().unwrap_or(3) as usize;
    let monthly_drift_pause = auto_rules["monthlyDriftPause"].as_bool() != Some(false);
    let notify = auto_rules["notify"].as_bool() != Some(false);
    let created_at = now();

    let evidence_snippets: Vec<Value> = verified_evidence
        .iter()
        .map(|ev| {
            json!({
                "id": ev.id,
                "conversation": ev.conversation,
                "text": crate::text_util::truncate_text(&ev.text, 200)
            })
        })
        .collect();

    let (model_route, model_id) =
        resolve_active_route(context, cfg, conversation, active_route);
    let problem_tag =
        crate::evolution_ledger::normalize_problem_tag(raw_problem_tag, &canonical_part);
    let predicted_outcome = raw_predicted_outcome
        .map(str::to_string)
        .unwrap_or_else(|| format!("在保持人设一致性的前提下优化 {canonical_part}"));
    let edit_fingerprint =
        crate::evolution_ledger::compute_edit_fingerprint(&persona_id, &canonical_part, &patch);
    let edit_summary = summarize_edit(&canonical_part, proposed_text);

    // Bounded rejection-window deduplication via evolution_ledger::is_recently_rejected:
    // reject verbatim retries before running expensive checker/faithfulness checks or mutating versions.
    if crate::evolution_ledger::is_recently_rejected(context, &persona_id, &edit_fingerprint)
        .unwrap_or(false)
    {
        return Ok(json!({
            "ok": true,
            "approved": false,
            "status": "rejected",
            "deduplicated": true,
            "reason": "近期已拒绝或回滚过相同修改，请调整方向或缩小范围后再试。"
        }));
    }

    // Layer-1 deterministic invariants (h_max = 0) and diff-level leakage critic run unconditionally
    // across both auto and manual modes before queueing or invoking the checker.
    if let Err(rejection) = crate::regression_gate::prescreen_persona(
        context,
        cfg,
        &active_ver,
        &canonical_part,
        proposed_text,
        &patch,
        reason,
    ) {
        let (reason_text, summary) = *rejection;
        record_ledger_best_effort(
            context,
            crate::evolution_ledger::NewLedgerEntry {
                created_at_ms: None,
                round: None,
                tier: crate::evolution_ledger::LedgerTier::Tier1Persona,
                target_kind: "persona".to_string(),
                target_id: persona_id,
                problem_tag,
                status: crate::evolution_ledger::LedgerStatus::Rejected,
                edit_summary,
                edit_fingerprint,
                rationale: reason.to_string(),
                predicted_outcome,
                observed_outcome: reason_text.clone(),
                model_route,
                model_id,
                version_before: Some(base_version),
                version_after: None,
                suggestion_id: None,
                gate_summary: Some(crate::regression_gate::gate_summary_json(&summary)),
            },
        );
        return Err(reason_text);
    }

    let mut base_record = json!({
        "personaId": persona_id,
        "personaName": persona_name,
        "conversation": conversation,
        "baseVersion": base_version,
        "part": canonical_part,
        "proposedText": proposed_text,
        "patch": patch,
        "reason": reason,
        "problemTag": problem_tag,
        "predictedOutcome": predicted_outcome,
        "editFingerprint": edit_fingerprint,
        "editSummary": edit_summary,
        "modelRoute": model_route,
        "modelId": model_id,
        "evidenceMessageIds": evidence_ids,
        "evidenceSnippets": evidence_snippets,
        "mode": edit_mode,
        "createdAt": created_at,
    });

    let part_allowed_for_auto = allowed_parts.iter().any(|p| p == &canonical_part);
    let group_rewrite_blocked = conversation.starts_with("group:")
        && crate::rules::no_group_rewrite_owner_or_persona_enabled(cfg);
    if edit_mode != "auto" || !part_allowed_for_auto || group_rewrite_blocked {
        let saved = mutate_persona_suggestions(context, |tx| {
            base_record["status"] = json!("pending");
            base_record["queueReason"] = json!(if group_rewrite_blocked {
                "group-rewrite-red-line"
            } else if edit_mode != "auto" {
                "manual-mode"
            } else {
                "part-requires-manual-approval"
            });
            insert_new_suggestion_tx(tx, base_record)
        })
        .map_err(|(_, e)| e)?;
        return Ok(json!({
            "ok": true,
            "queued": true,
            "status": "pending",
            "id": saved["id"],
            "mode": edit_mode
        }));
    }

    // Check autoPaused, weekly limit, and 15% monthly drift cap BEFORE calling the checker.
    let candidate_ver = overlay_candidate(&active_ver, &patch);
    let drift_ratio = crate::persona::baseline_version_for_drift(&persona_entry, created_at - MONTH_MS)
        .map(|baseline| text_drift_ratio(&baseline, &candidate_ver))
        .unwrap_or(0.0);

    enum GateCheck {
        Proceed,
        QueueBecausePaused,
        PauseHit { reason: &'static str, detail: String },
    }

    let gate_decision = mutate_persona_suggestions(context, |tx| {
        if is_persona_auto_paused_tx(tx, &persona_id)? {
            base_record["status"] = json!("pending");
            base_record["queueReason"] = json!("auto-paused");
            let saved = insert_new_suggestion_tx(tx, base_record.clone())?;
            return Ok((GateCheck::QueueBecausePaused, Some(saved)));
        }
        let used_week = weekly_auto_applied_count_tx(tx, &persona_id, created_at - WEEK_MS)?;
        if used_week >= per_week {
            let detail = format!("本周自动修改已达上限（{used_week}/{per_week}）");
            set_persona_auto_paused_tx(
                tx,
                &persona_id,
                &json!({
                    "paused": true,
                    "reason": "weeklyLimit",
                    "detail": detail,
                    "pausedAt": created_at
                }),
            )?;
            base_record["status"] = json!("pending");
            base_record["queueReason"] = json!("weeklyLimit");
            let saved = insert_new_suggestion_tx(tx, base_record.clone())?;
            return Ok((
                GateCheck::PauseHit {
                    reason: "weeklyLimit",
                    detail,
                },
                Some(saved),
            ));
        }
        if monthly_drift_pause && drift_ratio >= MONTHLY_DRIFT_CAP {
            let pct = (drift_ratio * 100.0).round();
            let detail = format!("近 30 天人设文本漂移约 {pct}%，已达到 15% 暂停阈值");
            set_persona_auto_paused_tx(
                tx,
                &persona_id,
                &json!({
                    "paused": true,
                    "reason": "monthlyDrift",
                    "detail": detail,
                    "driftPercent": pct,
                    "pausedAt": created_at
                }),
            )?;
            base_record["status"] = json!("pending");
            base_record["queueReason"] = json!("monthlyDrift");
            let saved = insert_new_suggestion_tx(tx, base_record.clone())?;
            return Ok((
                GateCheck::PauseHit {
                    reason: "monthlyDrift",
                    detail,
                },
                Some(saved),
            ));
        }
        Ok((GateCheck::Proceed, None))
    })
    .map_err(|(_, e)| e)?;

    match gate_decision {
        (GateCheck::QueueBecausePaused, Some(saved)) => {
            return Ok(json!({
                "ok": true,
                "queued": true,
                "status": "pending",
                "id": saved["id"],
                "reason": "autoPaused"
            }));
        }
        (GateCheck::PauseHit { reason: pause_reason, detail }, Some(saved)) => {
            let alert = format!(
                "人设「{persona_name}」的自动演化已暂停（{detail}），提案 {} 已转入待审队列。",
                saved["id"].as_str().unwrap_or("")
            );
            send_owner_alert(
                context,
                cfg,
                &alert,
                &format!("persona-auto-pause:{persona_id}:{pause_reason}"),
            );
            return Ok(json!({
                "ok": true,
                "queued": true,
                "status": "pending",
                "id": saved["id"],
                "autoPaused": true,
                "pauseReason": pause_reason
            }));
        }
        _ => {}
    }

    // Build independent checker prompt with secrets + model_view final-copy redaction.
    let redacted_cfg = crate::model_view::with_blacklist(context, cfg);
    let current_text = current_part_preview(&active_ver, &canonical_part);
    let evidence_lines: Vec<String> = verified_evidence
        .iter()
        .map(|ev| format!("- [{}] {}", ev.id, ev.text))
        .collect();
    let ledger_context = crate::evolution_ledger::render_bounded_prompt_context_with_redacted_cfg(
        context,
        &redacted_cfg,
        &persona_id,
        crate::evolution_ledger::DEFAULT_PROMPT_CONTEXT_MAX_CHARS,
    );

    // Call independent checker with NO locks held!
    let checker_call = crate::regression_gate::run_persona_checker(
        context,
        cfg,
        &crate::regression_gate::PersonaCheckerRequest {
            system_prompt: CHECKER_SYSTEM_PROMPT,
            persona_name: &persona_name,
            part: &canonical_part,
            current_text: &current_text,
            proposed_text,
            reason,
            evidence_label: "历史发言证据",
            evidence_lines: &evidence_lines,
            extra_context: (!ledger_context.is_empty()).then_some(ledger_context.as_str()),
            redacted_cfg: Some(&redacted_cfg),
            timeout: CHECKER_TIMEOUT,
        },
    );
    let (checker_text, checker_model, used_local) = match checker_call {
        Ok(res) => res,
        Err(_) => {
            // Checker unavailable: NEVER self-approve; fall back to manual queue.
            let saved = mutate_persona_suggestions(context, |tx| {
                base_record["status"] = json!("pending");
                base_record["queueReason"] = json!("checker-unavailable");
                insert_new_suggestion_tx(tx, base_record)
            })
            .map_err(|(_, e)| e)?;
            return Ok(json!({
                "ok": true,
                "queued": true,
                "status": "pending",
                "id": saved["id"],
                "reason": "checker-unavailable"
            }));
        }
    };

    let Some((approved, checker_reason)) = parse_checker_json(&checker_text) else {
        // Malformed checker output: NEVER self-approve; fall back to manual queue.
        let saved = mutate_persona_suggestions(context, |tx| {
            base_record["status"] = json!("pending");
            base_record["queueReason"] = json!("checker-invalid-output");
            insert_new_suggestion_tx(tx, base_record)
        })
        .map_err(|(_, e)| e)?;
        return Ok(json!({
            "ok": true,
            "queued": true,
            "status": "pending",
            "id": saved["id"],
            "reason": "checker-invalid-output"
        }));
    };

    let evidence_texts: Vec<String> = verified_evidence.iter().map(|ev| ev.text.clone()).collect();
    let mut effective_approved = approved;
    let mut effective_reason = checker_reason.clone();
    let mut effective_proposed_text = proposed_text.to_string();
    let mut effective_patch = patch.clone();
    let mut pre_narrowed_summary: Option<crate::regression_gate::GateSummary> = None;

    if !approved {
        if let Ok(narrowed_probe) = crate::regression_gate::evaluate(
            context,
            cfg,
            &crate::regression_gate::GateCandidate::Persona(
                crate::regression_gate::PersonaCandidate {
                    persona_id: &persona_id,
                    conversation,
                    baseline_version: &active_ver,
                    part: &canonical_part,
                    proposed_text,
                    patch: &patch,
                    reason,
                    evidence_snippets: &evidence_texts,
                    edit_fingerprint: "",
                    run_faithfulness_suite: false,
                    model_l2: crate::regression_gate::ModelLayer2Check::Precomputed(Ok(
                        crate::regression_gate::ModelLayer2Verdict {
                            approved: false,
                            reason: checker_reason.clone(),
                        },
                    )),
                    redacted_cfg: Some(&redacted_cfg),
                },
            ),
        ) {
            if narrowed_probe.passed && narrowed_probe.summary.narrowed {
                effective_approved = true;
                effective_reason = "approved after [iff] narrowing re-check".to_string();
                effective_proposed_text = narrowed_probe.final_proposed_text;
                effective_patch = narrowed_probe.final_patch;
                pre_narrowed_summary = Some(narrowed_probe.summary);
            }
        }
    }

    let checker_decision = json!({
        "approved": effective_approved,
        "reason": effective_reason,
        "model": checker_model,
        "routeKind": if used_local { "local-planner" } else { "cloud" }
    });

    if !effective_approved {
        let saved = mutate_persona_suggestions(context, |tx| {
            base_record["status"] = json!("rejected");
            base_record["resolvedAt"] = json!(now());
            base_record["resolvedBy"] = json!("checker");
            base_record["checkerDecision"] = checker_decision.clone();
            let saved = insert_new_suggestion_tx(tx, base_record)?;
            insert_ledger_entry_in_tx(
                tx,
                ledger_entry_from_suggestion(
                    context,
                    &saved,
                    crate::evolution_ledger::LedgerStatus::Rejected,
                    Some(base_version),
                    None,
                    format!("checker rejected: {checker_reason}"),
                    Some(json!({"stage": "checker", "checker": checker_decision})),
                ),
            )?;
            Ok(saved)
        })
        .map_err(|(_, e)| e)?;
        return Ok(json!({
            "ok": true,
            "approved": false,
            "status": "rejected",
            "id": saved["id"],
            "reason": checker_reason
        }));
    }

    // Reserve suggestion id before running Regression Gate + faithfulness (ZERO locks held!).
    let suggestion_id = mutate_persona_suggestions(context, |tx| {
        base_record["status"] = json!("verifying");
        base_record["checkerDecision"] = checker_decision.clone();
        base_record["proposedText"] = json!(effective_proposed_text.clone());
        base_record["patch"] = effective_patch.clone();
        let saved = insert_new_suggestion_tx(tx, base_record)?;
        Ok(saved["id"].as_str().unwrap_or("").to_string())
    })
    .map_err(|(_, e)| e)?;

    let gate_result = crate::regression_gate::evaluate(
        context,
        cfg,
        &crate::regression_gate::GateCandidate::Persona(
            crate::regression_gate::PersonaCandidate {
                persona_id: &persona_id,
                conversation,
                baseline_version: &active_ver,
                part: &canonical_part,
                proposed_text: &effective_proposed_text,
                patch: &effective_patch,
                reason,
                evidence_snippets: &evidence_texts,
                edit_fingerprint: "",
                run_faithfulness_suite: true,
                model_l2: crate::regression_gate::ModelLayer2Check::Precomputed(Ok(
                    crate::regression_gate::ModelLayer2Verdict {
                        approved: effective_approved,
                        reason: effective_reason.clone(),
                    },
                )),
                redacted_cfg: Some(&redacted_cfg),
            },
        ),
    )
    .map(|mut gate| {
        if let Some(prev) = pre_narrowed_summary {
            gate.summary.narrowed = prev.narrowed;
            gate.summary.narrowing_attempts = prev.narrowing_attempts;
            gate.summary.narrowed_condition = prev.narrowed_condition;
            gate.summary.model_l2_passed = prev.model_l2_passed;
        }
        gate
    });

    match gate_result {
        Ok(gate) if gate.passed => {
            let summary_val = crate::regression_gate::gate_summary_json(&gate.summary);
            // Recheck group rewrite red line and monthly drift (in case narrowing altered length) before activating.
            let latest_cfg = context.load_config().unwrap_or_else(|_| cfg.clone());
            if conversation.starts_with("group:")
                && crate::rules::no_group_rewrite_owner_or_persona_enabled(&latest_cfg)
            {
                mutate_persona_suggestions(context, |tx| {
                    if let Some(mut item) = load_suggestion_tx(tx, &suggestion_id)? {
                        item["status"] = json!("pending");
                        item["queueReason"] = json!("group-rewrite-red-line");
                        item["gateSummary"] = summary_val.clone();
                        save_suggestion_tx(tx, &item)?;
                    }
                    Ok(())
                })
                .map_err(|(_, e)| format!("群聊改写红线已拦截激活，但建议记录写入失败：{e}"))?;
                return Ok(json!({
                    "ok": true,
                    "queued": true,
                    "status": "pending",
                    "id": suggestion_id,
                    "reason": "group-rewrite-red-line"
                }));
            }

            if gate.summary.narrowed || gate.summary.pruned_lines > 0 {
                let drift_after =
                    crate::persona::baseline_version_for_drift(&persona_entry, created_at - MONTH_MS)
                        .map(|baseline| text_drift_ratio(&baseline, &gate.final_candidate))
                        .unwrap_or(0.0);
                if monthly_drift_pause && drift_after >= MONTHLY_DRIFT_CAP {
                    let pct = (drift_after * 100.0).round();
                    let detail = format!("近 30 天人设文本漂移约 {pct}%，已达到 15% 暂停阈值");
                    let pause_record = json!({
                        "paused": true,
                        "reason": "monthlyDrift",
                        "detail": detail,
                        "driftPercent": pct,
                        "pausedAt": created_at
                    });
                    mutate_persona_suggestions(context, |tx| {
                        set_persona_auto_paused_tx(tx, &persona_id, &pause_record)?;
                        if let Some(mut item) = load_suggestion_tx(tx, &suggestion_id)? {
                            item["status"] = json!("pending");
                            item["queueReason"] = json!("monthlyDrift");
                            item["proposedText"] = json!(gate.final_proposed_text.clone());
                            item["patch"] = gate.final_patch.clone();
                            item["gateSummary"] = summary_val.clone();
                            save_suggestion_tx(tx, &item)?;
                        }
                        Ok(())
                    })
                    .map_err(|(_, e)| format!("月度漂移暂停写入失败：{e}"))?;
                    let alert = format!(
                        "人设「{persona_name}」的自动演化已暂停（{detail}），提案 {suggestion_id} 已转入待审队列。"
                    );
                    send_owner_alert(
                        context,
                        cfg,
                        &alert,
                        &format!("persona-auto-pause:{persona_id}:monthlyDrift"),
                    );
                    return Ok(json!({
                        "ok": true,
                        "queued": true,
                        "status": "pending",
                        "id": suggestion_id,
                        "autoPaused": true,
                        "pauseReason": "monthlyDrift"
                    }));
                }
            }

            let (candidate_version, _) = match crate::persona::create_candidate_version(
                context,
                &persona_id,
                base_version,
                &gate.final_patch,
                "auto",
                false,
                &crate::persona::no_authority,
            ) {
                Ok(created) => created,
                Err((_, err)) => {
                    if let Err((_, store_err)) = mutate_persona_suggestions(context, |tx| {
                        if let Some(mut item) = load_suggestion_tx(tx, &suggestion_id)? {
                            item["status"] = json!("pending");
                            item["queueReason"] = json!(err);
                            item["gateSummary"] = summary_val.clone();
                            save_suggestion_tx(tx, &item)?;
                        }
                        Ok(())
                    }) {
                        crate::safe_eprintln!(
                            "[persona-suggestions] failed to revert verifying suggestion {suggestion_id} to pending: {store_err}"
                        );
                    }
                    return Err(err);
                }
            };

            let application = crate::turn_ledger::mint_id("activation-");
            match crate::persona::finalize_auto_candidate(
                context,
                &persona_id,
                candidate_version,
                base_version,
                Ok(&application),
                &crate::persona::no_authority,
            ) {
                Ok(active_now) => {
                    let outcome_msg = if gate.summary.narrowed {
                        format!("auto-accepted after [iff] narrowing and activated as v{active_now}")
                    } else {
                        format!("auto-accepted by regression gate and activated as v{active_now}")
                    };
                    let mut full_summary = summary_val.clone();
                    if let Some(obj) = full_summary.as_object_mut() {
                        obj.insert("stage".to_string(), json!("auto"));
                        obj.insert("checker".to_string(), checker_decision.clone());
                    }
                    let store_res = mutate_persona_suggestions(context, |tx| {
                        let Some(mut item) = load_suggestion_tx(tx, &suggestion_id)? else {
                            return Ok(());
                        };
                        item["status"] = json!("applied");
                        item["resolvedAt"] = json!(now());
                        item["resolvedBy"] = json!("regression_gate");
                        item["appliedVersion"] = json!(active_now);
                        item["previousActiveVersion"] = json!(base_version);
                        item["proposedText"] = json!(gate.final_proposed_text.clone());
                        item["patch"] = gate.final_patch.clone();
                        item["gateSummary"] = summary_val.clone();
                        item["applicationId"] = json!(application);
                        item["applicationOrigin"] = json!(if gate.summary.narrowed { "narrowed" } else { "auto" });
                        let mut ledger = ledger_entry_from_suggestion(
                            context,
                            &item,
                            crate::evolution_ledger::LedgerStatus::Accepted,
                            Some(base_version),
                            Some(active_now),
                            outcome_msg.clone(),
                            Some(full_summary.clone()),
                        );
                        crate::evolution_store::bind_decision(&item, &mut ledger)?;
                        save_suggestion_tx(tx, &item)?;
                        insert_ledger_entry_in_tx(tx, ledger)?;
                        Ok(())
                    });
                    if let Err((_, store_err)) = store_res {
                        let alert = format!(
                            "人设「{persona_name}」已激活至 v{active_now}（提案 {suggestion_id}），但建议状态记录写入失败：{store_err}"
                        );
                        send_owner_alert(
                            context,
                            cfg,
                            &alert,
                            &format!("persona-auto-edit-store-err:{suggestion_id}"),
                        );
                        return Err(format!(
                            "人设已更新至 v{active_now}，但建议状态记录写入失败：{store_err}"
                        ));
                    }
                    if notify {
                        let narrow_note = if gate.summary.narrowed {
                            format!(
                                "（已自动收敛条件：{}）",
                                gate.summary.narrowed_condition.as_deref().unwrap_or("iff")
                            )
                        } else {
                            String::new()
                        };
                        let notice = format!(
                            "人设「{persona_name}」已自动更新{narrow_note}（{canonical_part}，v{active_now}，提案 {suggestion_id}）。理由：{reason}\n如需一步撤销请发送：/persona undo {suggestion_id}"
                        );
                        send_owner_alert(
                            context,
                            cfg,
                            &notice,
                            &format!("persona-auto-edit:{suggestion_id}"),
                        );
                    }
                    Ok(json!({
                        "ok": true,
                        "approved": true,
                        "status": "applied",
                        "id": suggestion_id,
                        "version": active_now,
                        "narrowed": gate.summary.narrowed,
                        "gateSummary": summary_val,
                        "undoCommand": format!("/persona undo {suggestion_id}")
                    }))
                }
                Err((_, err)) => {
                    let rollback_res = crate::persona::finalize_auto_candidate(
                        context,
                        &persona_id,
                        candidate_version,
                        base_version,
                        Err(&err),
                        &crate::persona::no_authority,
                    );
                    let store_res = mutate_persona_suggestions(context, |tx| {
                        if let Some(mut item) = load_suggestion_tx(tx, &suggestion_id)? {
                            item["status"] = json!("pending");
                            item["queueReason"] = json!(err);
                            if let Err((_, ref rb_err)) = rollback_res {
                                item["revertError"] = json!(rb_err);
                            }
                            save_suggestion_tx(tx, &item)?;
                        }
                        Ok(())
                    });
                    match (rollback_res, store_res) {
                        (Err((_, rb_err)), Err((_, st_err))) => Err(format!(
                            "激活候选版本失败（{err}），候选回滚失败（{rb_err}），且建议记录更新失败（{st_err}）"
                        )),
                        (Err((_, rb_err)), Ok(_)) => Err(format!(
                            "激活候选版本失败（{err}），且候选回滚失败（{rb_err}）"
                        )),
                        (Ok(_), Err((_, st_err))) => Err(format!(
                            "激活候选版本失败（{err}），且建议记录更新失败（{st_err}）"
                        )),
                        (Ok(_), Ok(_)) => Err(err),
                    }
                }
            }
        }
        other => {
            let (fail_summary, summary_val) = match other {
                Ok(gate) => (
                    gate.summary
                        .rejection_reason
                        .clone()
                        .unwrap_or_else(|| "regression gate rejected candidate".to_string()),
                    crate::regression_gate::gate_summary_json(&gate.summary),
                ),
                Err(err) => (err.clone(), json!({ "passed": false, "error": err })),
            };
            let (candidate_version, _) = match crate::persona::create_candidate_version(
                context,
                &persona_id,
                base_version,
                &patch,
                "auto",
                false,
                &crate::persona::no_authority,
            ) {
                Ok(created) => created,
                Err((_, err)) => {
                    if let Err((_, store_err)) = mutate_persona_suggestions(context, |tx| {
                        if let Some(mut item) = load_suggestion_tx(tx, &suggestion_id)? {
                            item["status"] = json!("rejected");
                            item["resolvedAt"] = json!(now());
                            item["resolvedBy"] = json!("regression_gate");
                            item["gateSummary"] = summary_val.clone();
                            save_suggestion_tx(tx, &item)?;
                        }
                        Ok(())
                    }) {
                        crate::safe_eprintln!(
                            "[persona-suggestions] failed to mark verifying suggestion {suggestion_id} rejected: {store_err}"
                        );
                    }
                    return Err(err);
                }
            };
            settle_failed_faithfulness(
                context,
                cfg,
                &persona_id,
                &persona_name,
                &suggestion_id,
                candidate_version,
                base_version,
                &fail_summary,
                summary_val,
            )
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn settle_failed_faithfulness(
    context: &RuntimeContext,
    cfg: &Value,
    persona_id: &str,
    persona_name: &str,
    suggestion_id: &str,
    candidate_version: u64,
    base_version: u64,
    fail_summary: &str,
    report_val: Value,
) -> Result<Value, String> {
    let finalize_res = crate::persona::finalize_auto_candidate(
        context,
        persona_id,
        candidate_version,
        base_version,
        Err(fail_summary),
        &crate::persona::no_authority,
    );
    match finalize_res {
        Ok(_) => {
            let mut ledger_summary = report_val.clone();
            if let Some(obj) = ledger_summary.as_object_mut() {
                obj.insert("stage".to_string(), json!("regression_gate"));
                obj.insert("candidateVersion".to_string(), json!(candidate_version));
                obj.insert("revertedTo".to_string(), json!(base_version));
            }
            let store_res = mutate_persona_suggestions(context, |tx| {
                let Some(mut item) = load_suggestion_tx(tx, suggestion_id)? else {
                    return Ok(());
                };
                item["status"] = json!("reverted");
                item["resolvedAt"] = json!(now());
                item["resolvedBy"] = json!("faithfulness");
                item["appliedVersion"] = json!(candidate_version);
                item["previousActiveVersion"] = json!(base_version);
                item["faithfulnessReport"] = report_val.clone();
                item["gateSummary"] = report_val.clone();
                save_suggestion_tx(tx, &item)?;
                insert_ledger_entry_in_tx(
                    tx,
                    ledger_entry_from_suggestion(
                        context,
                        &item,
                        crate::evolution_ledger::LedgerStatus::Reverted,
                        Some(base_version),
                        Some(base_version),
                        format!("regression gate failed and reverted v{candidate_version} to v{base_version}: {fail_summary}"),
                        Some(ledger_summary.clone()),
                    ),
                )?;
                Ok(())
            });
            if let Err((_, store_err)) = store_res {
                let alert = format!(
                    "人设「{persona_name}」的自动修改提案 {suggestion_id}（v{candidate_version}）未通过忠实度校验并已回滚至 v{base_version}，但建议记录写入失败：{store_err}"
                );
                send_owner_alert(
                    context,
                    cfg,
                    &alert,
                    &format!("persona-faithfulness-store-err:{suggestion_id}"),
                );
                return Err(format!(
                    "忠实度校验未通过并已回滚至 v{base_version}，但建议记录写入失败：{store_err}"
                ));
            }
            let alert = format!(
                "人设「{persona_name}」的自动修改提案 {suggestion_id}（v{candidate_version}）未通过忠实度校验，已自动回滚至 v{base_version}。详情：{fail_summary}"
            );
            send_owner_alert(
                context,
                cfg,
                &alert,
                &format!("persona-faithfulness-revert:{suggestion_id}"),
            );
            Ok(json!({
                "ok": false,
                "approved": false,
                "status": "reverted",
                "id": suggestion_id,
                "revertedTo": base_version,
                "reason": "忠实度校验未通过，已回滚至原版本"
            }))
        }
        Err((_, revert_err)) => {
            let store_res = mutate_persona_suggestions(context, |tx| {
                if let Some(mut item) = load_suggestion_tx(tx, suggestion_id)? {
                    item["status"] = json!("revert-failed");
                    item["resolvedAt"] = json!(now());
                    item["resolvedBy"] = json!("faithfulness");
                    item["appliedVersion"] = json!(candidate_version);
                    item["previousActiveVersion"] = json!(base_version);
                    item["revertError"] = json!(revert_err);
                    item["faithfulnessReport"] = report_val.clone();
                    save_suggestion_tx(tx, &item)?;
                }
                Ok(())
            });
            let alert = format!(
                "人设「{persona_name}」的自动修改提案 {suggestion_id}（v{candidate_version}）未通过忠实度校验（{fail_summary}），且自动回滚失败：{revert_err}"
            );
            send_owner_alert(
                context,
                cfg,
                &alert,
                &format!("persona-faithfulness-revert-failed:{suggestion_id}"),
            );
            match store_res {
                Ok(_) => Err(format!(
                    "忠实度校验未通过（{fail_summary}），且候选版本回滚失败：{revert_err}"
                )),
                Err((_, store_err)) => Err(format!(
                    "忠实度校验未通过（{fail_summary}），候选版本回滚失败（{revert_err}），且建议记录写入失败：{store_err}"
                )),
            }
        }
    }
}

/// Console `GET /api/personas/suggestions`.
pub(crate) fn list(
    context: &RuntimeContext,
    persona_filter: Option<&str>,
    status_filter: Option<&str>,
) -> Result<Value, Failure> {
    let doc = load(context)?;
    let personas_doc = crate::persona::load(context)?;
    let current_ms = now();

    let mut suggestions: Vec<Value> = doc["suggestions"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter(|s| {
                    persona_filter
                        .filter(|p| !p.is_empty())
                        .is_none_or(|p| s["personaId"].as_str() == Some(p))
                        && status_filter
                            .filter(|st| !st.is_empty())
                            .is_none_or(|st| s["status"].as_str() == Some(st))
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    suggestions.reverse();

    let mut persona_summaries = Vec::new();
    if let Some(all) = personas_doc["personas"].as_object() {
        let mut entries: Vec<(&String, &Value)> = all.iter().filter(|(_, p)| p.is_object()).collect();
        entries.sort_by_key(|(id, _)| {
            id.strip_prefix('p')
                .and_then(|n| n.parse::<u64>().ok())
                .unwrap_or(0)
        });
        for (id, entry) in entries {
            let active = crate::persona::active_version_record(&personas_doc, id);
            let latest = entry["versions"].as_array().and_then(|v| v.last()).cloned();
            let ref_ver = active.as_ref().or(latest.as_ref());
            let name = ref_ver
                .and_then(|v| v["name"].as_str())
                .unwrap_or("")
                .to_string();
            let edit_mode = ref_ver
                .map(crate::persona::normalized_edit_mode)
                .unwrap_or("auto");
            let auto_rules = ref_ver
                .map(crate::persona::normalized_rules_or_default)
                .unwrap_or_else(|| json!({"parts": ["notes"], "perWeek": 3, "monthlyDriftPause": true, "notify": true}));
            let paused = doc["autoPaused"]
                .get(id.as_str())
                .filter(|v| v["paused"] == true)
                .cloned()
                .unwrap_or(Value::Null);
            let weekly_used = weekly_auto_applied_count(&doc, id, current_ms);
            let drift_pct = match (
                active.as_ref(),
                crate::persona::baseline_version_for_drift(entry, current_ms - MONTH_MS),
            ) {
                (Some(act), Some(base)) => (text_drift_ratio(&base, act) * 1000.0).round() / 10.0,
                _ => 0.0,
            };
            persona_summaries.push(json!({
                "id": id,
                "name": name,
                "activeVersion": entry["activeVersion"],
                "editMode": edit_mode,
                "autoRules": auto_rules,
                "autoPaused": paused,
                "weeklyUsed": weekly_used,
                "monthlyDriftPercent": drift_pct,
            }));
        }
    }

    Ok(json!({
        "ok": true,
        "suggestions": suggestions,
        "autoPaused": doc["autoPaused"],
        "personas": persona_summaries
    }))
}

/// Console `POST /api/personas/suggestions/approve`.
pub(crate) fn approve(
    context: &RuntimeContext,
    body: &Value,
    authority: crate::persona::Authority<'_>,
) -> Result<Value, Failure> {
    let suggestion = manual::read(context, body, authority)?;
    if suggestion["status"] == "approved" {
        return Ok(manual::response(suggestion));
    }
    let persona_id = suggestion["personaId"]
        .as_str()
        .ok_or_else(|| fail(400, "suggestion missing personaId"))?
        .to_string();
    let part = suggestion["part"]
        .as_str()
        .ok_or_else(|| fail(400, "suggestion missing part"))?
        .to_string();
    let proposed_text = suggestion["proposedText"]
        .as_str()
        .ok_or_else(|| fail(400, "suggestion missing proposedText"))?
        .to_string();

    let personas_doc = crate::persona::load(context)?;
    manual::recover_previous(context, authority)?;
    let active_ver = crate::persona::active_version_record(&personas_doc, &persona_id)
        .ok_or_else(|| fail(409, "persona has no approved active version"))?;
    let base_version = active_ver["version"]
        .as_u64()
        .ok_or_else(|| fail(409, "persona active version is missing"))?;

    if suggestion["baseVersion"].as_u64() != Some(base_version) {
        return Err(fail(409, "suggestion was made for another persona version"));
    }

    let (_, patch) = validate_and_build_patch(context, &active_ver, &part, &proposed_text)?;

    let cfg = context.load_config().unwrap_or_else(|_| json!({}));
    let conversation = suggestion["conversation"].as_str().unwrap_or("");
    let reason = suggestion["reason"].as_str().unwrap_or("");
    let evidence_snippets: Vec<String> = suggestion["evidenceSnippets"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item["text"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();

    let prior_model_l2 = suggestion
        .get("checkerDecision")
        .and_then(|d| d.get("approved").and_then(Value::as_bool))
        .map(|approved| {
            let reason = suggestion
                .pointer("/checkerDecision/reason")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            crate::regression_gate::ModelLayer2Check::Precomputed(Ok(
                crate::regression_gate::ModelLayer2Verdict { approved, reason },
            ))
        })
        .unwrap_or(crate::regression_gate::ModelLayer2Check::Skip);

    let gate = crate::regression_gate::evaluate(
        context,
        &cfg,
        &crate::regression_gate::GateCandidate::Persona(
            crate::regression_gate::PersonaCandidate {
                persona_id: &persona_id,
                conversation,
                baseline_version: &active_ver,
                part: &part,
                proposed_text: &proposed_text,
                patch: &patch,
                reason,
                evidence_snippets: &evidence_snippets,
                edit_fingerprint: "",
                run_faithfulness_suite: true,
                model_l2: prior_model_l2,
                redacted_cfg: None,
            },
        ),
    )
    .map_err(|e| fail(500, &e))?;

    manual::settle(context, &suggestion, &active_ver, gate, authority)
}

/// Console POST /api/personas/suggestions/reject.
pub(crate) fn reject(
    context: &RuntimeContext,
    body: &Value,
    authority: crate::persona::Authority<'_>,
) -> Result<Value, Failure> {
    manual::reject(context, body, authority)
}

/// One-step undo for an applied/approved suggestion (`/persona undo <id>` and
/// `POST /api/personas/suggestions/undo`).
pub(crate) fn undo(
    context: &RuntimeContext,
    id: &str,
    authority: crate::persona::Authority<'_>,
) -> Result<Value, Failure> {
    undo::apply(context, id, None, authority)
}

/// Console `POST /api/personas/auto-rules`: updates `editMode` / `autoRules` and optionally
/// clears `autoPaused` (`resume: true`).
pub(crate) fn update_auto_rules(
    context: &RuntimeContext,
    body: &Value,
    authority: crate::persona::Authority<'_>,
) -> Result<Value, Failure> {
    let id = body["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| fail(400, "id is required"))?
        .to_string();

    if let Some(parts) = body.get("autoRules").and_then(|r| r.get("parts")).and_then(Value::as_array) {
        for p in parts {
            if let Some(name) = p.as_str() {
                if is_locked_part(name) {
                    return Err(fail(400, "autoRules.parts cannot include locked persona parts"));
                }
            }
        }
    }

    let persona_res = crate::persona::update_auto_rules(context, body, authority)?;
    let resume = body["resume"].as_bool() == Some(true);

    let auto_paused = if resume {
        mutate_persona_suggestions(context, |tx| {
            clear_persona_auto_paused_tx(tx, &id)?;
            Ok(Value::Null)
        })?
    } else {
        load(context)?["autoPaused"]
            .get(&id)
            .filter(|v| v["paused"] == true)
            .cloned()
            .unwrap_or(Value::Null)
    };

    Ok(json!({
        "ok": true,
        "id": id,
        "activeVersion": persona_res["activeVersion"],
        "editMode": persona_res["editMode"],
        "autoRules": persona_res["autoRules"],
        "autoPaused": auto_paused,
        "unchanged": persona_res["unchanged"]
    }))
}

/// Console `POST /api/personas/suggestions/undo` adapter accepting JSON body `{ id }`.
pub(crate) fn undo_from_body(
    context: &RuntimeContext,
    body: &Value,
    authority: crate::persona::Authority<'_>,
) -> Result<Value, Failure> {
    let id = body["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| fail(400, "id is required"))?;
    let expected = body.get("applicationId").map(|v| {
        v.as_str().filter(|s| !s.is_empty()).ok_or_else(|| fail(400, "invalid applicationId"))
    }).transpose()?;
    undo::apply(context, id, expected, authority)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::one_shot::{self, Job, ModelError, OneShot};
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    struct Fixture {
        root: std::path::PathBuf,
        context: RuntimeContext,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            crate::admin_alert::flush_outbox_for_test();
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    impl Fixture {
        fn new(label: &str) -> Self {
            let root = crate::install_root::development_root(std::env::temp_dir().join(format!(
                "her-31-unit-{label}-{}-{}",
                std::process::id(),
                crate::parity_clock::now_ms()
            )));
            for dir in ["config", "data", "resources"] {
                std::fs::create_dir_all(root.join(dir)).unwrap();
            }
            std::fs::write(
                root.join("config/config.json"),
                json!({
                    "consoleToken": "fixture-token",
                    "ownerQQ": 8808,
                    "allow": {"groups": [420042, 420043], "private": [8808]}
                })
                .to_string(),
            )
            .unwrap();
            std::fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
            std::fs::write(root.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();
            std::fs::write(
                root.join("dependencies.json"),
                r#"{"model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#,
            )
            .unwrap();
            let context = RuntimeContext::from_root(&root).unwrap();
            Self { root, context }
        }
    }

    fn pending_manual(label: &str, blocked: bool) -> (Fixture, Value) {
        let fix = Fixture::new(label);
        let ctx = &fix.context;
        let open = &crate::persona::open_authority;
        let id = crate::persona::create(
            ctx,
            &json!({
                "name":"小鲸鱼",
                "core":"你是小鲸鱼，一条住在群里的蓝色小鲸鱼。对大家友好又带点小傲娇。",
                "notes":"喜欢大海与白米饭。",
                "compact":"你是小鲸鱼，蓝色小鲸鱼，群友。",
                "names":["小鲸鱼", "鲸鱼"]
            }),
            open,
        )
        .unwrap()["id"]
            .clone();
        crate::persona::approve(ctx, &json!({"id":id,"version":1}), open).unwrap();
        let mut item = json!({
            "personaId":id, "conversation":"group:420042", "baseVersion":1,
            "part":"notes", "proposedText":"喜欢大海、白米饭和夜聊。",
            "reason":"在群里自己提到喜欢夜聊", "status":"pending", "mode":"manual",
            "createdAt":1000
        });
        if blocked {
            item["checkerDecision"] = json!({"approved":false,"reason":"rejected in fixture"});
        }
        let item =
            mutate_persona_suggestions(ctx, |tx| insert_new_suggestion_tx(tx, item)).unwrap();
        (fix, item)
    }

    fn manual_outcomes(ctx: &RuntimeContext) -> Vec<crate::evolution_ledger::LedgerEntry> {
        crate::evolution_ledger::query_entries(ctx, &Default::default())
            .unwrap()
            .0
    }

    // These fixtures exercise publication and undo, independently of the slow evaluator.
    fn passed_gate(item: &Value) -> crate::regression_gate::GateOutcome {
        use crate::regression_gate::{scoring, GateOutcome, GateSummary};
        GateOutcome {
            passed: true,
            final_proposed_text: item["proposedText"].as_str().unwrap().to_owned(),
            final_patch: json!({"notes": item["proposedText"]}),
            final_candidate: Value::Null,
            summary: GateSummary {
                passed: true,
                deduplicated_rejection: false,
                narrowed: false,
                narrowing_attempts: 0,
                narrowed_condition: None,
                layer1_failures: vec![],
                delta_hurt: 0,
                delta_gap: 0,
                delta_gain: 1,
                pinned_count: 0,
                delta_tokens: 0,
                cost_budget_tokens: scoring::annealed_cost_budget(0, 1),
                cost_ok: true,
                leakage_ok: true,
                leakage_findings: vec![],
                pruned_lines: 0,
                regret_summary: vec![],
                rejection_reason: None,
                faithfulness_passed: Some(true),
                model_l2_passed: None,
            },
        }
    }

    fn approved_manual(label: &str) -> Fixture {
        let (fix, item) = pending_manual(label, false);
        let doc = crate::persona::load(&fix.context).unwrap();
        let base = crate::persona::active_version_record(&doc, "p1").unwrap();
        let approved = manual::settle(
            &fix.context, &item, &base, passed_gate(&item), &crate::persona::open_authority,
        ).unwrap();
        assert_eq!(approved["activeVersion"], 2);
        fix
    }

    fn assert_undo_refused(fix: &Fixture, active: u64, from_body: bool) {
        let open = &crate::persona::open_authority;
        let ctx = RuntimeContext::from_root(&fix.root).unwrap();
        let before = manual_outcomes(&ctx).len();
        let err = if from_body {
            undo_from_body(&ctx, &json!({"id": "ps1"}), open)
        } else {
            undo(&ctx, "ps1", open)
        }.unwrap_err();
        assert_eq!(err.0, 409);
        let reopened = RuntimeContext::from_root(&fix.root).unwrap();
        assert_eq!(crate::persona::load(&reopened).unwrap()["personas"]["p1"]["activeVersion"], active);
        assert_eq!(find_persona_suggestion(&reopened, "ps1").unwrap().unwrap()["status"], "approved");
        assert_eq!(manual_outcomes(&reopened).len(), before);
    }

    #[test]
    fn undo_refuses_after_update_activates_newer_version() {
        let fix = approved_manual("undo-newer");
        let updated = crate::persona::update(
            &fix.context, &json!({"id":"p1","notes":"new"}), &crate::persona::open_authority,
        ).unwrap();
        assert_eq!(updated["activeVersion"], 3);
        assert_undo_refused(&fix, 3, false);
    }

    #[test]
    fn undo_refuses_an_explicit_reselection_even_after_switching_back() {
        for steps in [&[2][..], &[1, 2]] {
            let fix = approved_manual(&format!("undo-reselect-{}", steps.len()));
            for version in steps {
                crate::persona::approve(
                    &fix.context, &json!({"id":"p1", "version":version}), &crate::persona::open_authority,
                ).unwrap();
            }
            assert_undo_refused(&fix, 2, true);
        }
    }

    #[test]
    fn undo_refuses_when_activation_proof_is_missing() {
        let fix = approved_manual("undo-no-proof");
        let mut doc = crate::persona::load(&fix.context).unwrap();
        doc["personas"]["p1"].as_object_mut().unwrap().remove("suggestionActivation");
        std::fs::write(fix.root.join("data/personas.json"), doc.to_string()).unwrap();
        assert_undo_refused(&fix, 2, false);
    }

    #[test]
    fn undo_requires_exact_predecessor_application_decision_and_permission() {
        let fix = approved_manual("undo-proof");
        let ctx = &fix.context;
        let path = fix.root.join("data/personas.json");
        let doc = crate::persona::load(ctx).unwrap();
        let mut damaged = doc.clone();
        damaged["personas"]["p1"]["versions"][0]["notes"] = json!("replaced");
        std::fs::write(&path, damaged.to_string()).unwrap();
        assert_undo_refused(&fix, 2, true);
        damaged = doc.clone();
        damaged["personas"]["p1"]["versions"][0]["approved"] = json!(false);
        std::fs::write(&path, damaged.to_string()).unwrap();
        assert_undo_refused(&fix, 2, false);
        std::fs::write(&path, doc.to_string()).unwrap();

        let authority_calls = std::cell::Cell::new(0);
        let revoked = || {
            authority_calls.set(authority_calls.get() + 1);
            if authority_calls.get() == 1 { Ok(None) } else { Err(fail(403, "revoked")) }
        };
        assert_eq!(undo(ctx, "ps1", &revoked).unwrap_err().0, 403);
        assert_eq!(crate::persona::load(ctx).unwrap(), doc);
        let mut changed = find_persona_suggestion(ctx, "ps1").unwrap().unwrap();
        assert_eq!(changed["applicationOrigin"], "manual");
        changed["reason"] = json!("changed");
        mutate_persona_suggestions(ctx, |tx| save_suggestion_tx(tx, &changed)).unwrap();
        assert_undo_refused(&fix, 2, false);
    }

    #[test]
    fn undo_succeeds_when_only_inactive_core_draft_exists() {
        let fix = approved_manual("undo-inactive-core-draft");
        let ctx = &fix.context;
        let open = &crate::persona::open_authority;
        let draft = crate::persona::update(ctx, &json!({"id": "p1", "core": "changed core"}), open).unwrap();
        assert_eq!(draft["activeVersion"], 2);
        crate::persona::assign(ctx, &json!({"default": "p1"}), open).unwrap();
        undo(ctx, "ps1", open).unwrap();
        let reopened = RuntimeContext::from_root(&fix.root).unwrap();
        assert_eq!(crate::persona::load(&reopened).unwrap()["personas"]["p1"]["activeVersion"], 1);
        assert_eq!(find_persona_suggestion(&reopened, "ps1").unwrap().unwrap()["status"], "reverted");
    }

    mod undo_recovery;

    struct EvalHookGuard;
    impl Drop for EvalHookGuard {
        fn drop(&mut self) {
            crate::regression_gate::PERSONA_EVALUATE_TEST_HOOK
                .with(|slot| *slot.borrow_mut() = None);
        }
    }

    fn pause_evaluation_for<T: Send>(
        ctx: &RuntimeContext,
        item: &Value,
        authority: crate::persona::Authority<'_>,
        during_eval: impl FnOnce() -> T + Send,
    ) -> (Result<Value, Failure>, T) {
        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let _guard = EvalHookGuard;
        crate::regression_gate::PERSONA_EVALUATE_TEST_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
            }));
        });
        std::thread::scope(|scope| {
            let worker = scope.spawn(move || {
                entered_rx.recv().expect("evaluation hook did not fire");
                let out = during_eval();
                let _ = release_tx.send(());
                out
            });
            let result = approve(ctx, item, authority);
            (result, worker.join().expect("concurrent worker panicked"))
        })
    }

    #[test]
    fn manual_settlement_preserves_a_competing_owner_rejection() {
        for blocked in [false, true] {
            let (fix, item) = pending_manual("competing-reject", blocked);
            let ctx = &fix.context;
            let initial = crate::persona::load(ctx).unwrap();
            let (result, competing) = pause_evaluation_for(
                ctx,
                &item,
                &crate::persona::open_authority,
                || {
                    reject(
                        ctx,
                        &json!({"id":item["id"], "reason":"other tab"}),
                        &crate::persona::open_authority,
                    )
                },
            );
            assert!(competing.is_ok(), "competing reject blocked during evaluation: {competing:?}");
            let error = result.unwrap_err();
            assert_eq!(error.0, 409, "competing rejection (blocked={blocked}) returned {}", error.1);
            let winner = find_persona_suggestion(ctx, "ps1").unwrap().unwrap();
            assert_eq!(winner["status"], "rejected");
            assert_eq!(winner["rejectReason"], "other tab");
            assert_eq!(winner["resolvedBy"], "owner");
            assert_eq!(crate::persona::load(ctx).unwrap(), initial);
            let events = manual_outcomes(ctx);
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].observed_outcome, "other tab");
        }
    }

    #[test]
    fn manual_settlement_checks_fresh_authority_on_both_verdicts() {
        for blocked in [true, false] {
            let (fix, item) = pending_manual("revoked", blocked);
            let ctx = &fix.context;
            let initial = crate::persona::load(ctx).unwrap();
            let revoked = std::sync::atomic::AtomicBool::new(false);
            let authority = || {
                if revoked.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err(fail(401, "session revoked"));
                }
                Ok(None)
            };
            let (result, ()) = pause_evaluation_for(ctx, &item, &authority, || {
                revoked.store(true, std::sync::atomic::Ordering::SeqCst);
            });
            assert_eq!(result.unwrap_err().0, 401);
            assert_eq!(find_persona_suggestion(ctx, "ps1").unwrap().unwrap(), item);
            assert_eq!(crate::persona::load(ctx).unwrap(), initial);
            assert!(manual_outcomes(ctx).is_empty());
            if blocked {
                let open = &crate::persona::open_authority;
                assert_eq!(approve(ctx, &item, open).unwrap_err().0, 409);
                assert_eq!(approve(ctx, &item, open).unwrap_err().0, 409);
                let stored = find_persona_suggestion(ctx, "ps1").unwrap().unwrap();
                assert_eq!(stored["resolvedBy"], "regression_gate");
                assert_eq!(stored["status"], "rejected");
                assert_eq!(crate::persona::load(ctx).unwrap(), initial);
                let events = manual_outcomes(ctx);
                assert_eq!(events.len(), 1);
                assert_eq!(
                    events[0].status,
                    crate::evolution_ledger::LedgerStatus::Rejected
                );
            }

            let (fix_ver, item_ver) = pending_manual("stale-version", blocked);
            let ctx_ver = &fix_ver.context;
            let open = &crate::persona::open_authority;
            let (res_ver, updated) = pause_evaluation_for(ctx_ver, &item_ver, open, || {
                crate::persona::update(ctx_ver, &json!({"id":"p1","notes":"competing draft"}), open)
                    .unwrap();
                crate::persona::approve(ctx_ver, &json!({"id":"p1","version":2}), open).unwrap();
                crate::persona::load(ctx_ver).unwrap()
            });
            assert_eq!(res_ver.unwrap_err().0, 409);
            assert_eq!(crate::persona::load(ctx_ver).unwrap(), updated);
            assert_eq!(
                find_persona_suggestion(ctx_ver, "ps1").unwrap().unwrap(),
                item_ver
            );
            assert!(manual_outcomes(ctx_ver).is_empty());
        }
    }

    #[test]
    fn manual_settlement_rejects_a_replaced_pending_payload_or_base() {
        for change_base in [false, true] {
            let (fix, item) = pending_manual("replaced", false);
            let ctx = &fix.context;
            let initial = crate::persona::load(ctx).unwrap();
            let mut replacement = item.clone();
            if change_base {
                replacement["baseVersion"] = json!(2);
                mutate_persona_suggestions(ctx, |tx| save_suggestion_tx(tx, &replacement)).unwrap();
            } else {
                replacement["proposedText"] = json!("other proposal");
            }
            let checked = std::cell::Cell::new(false);
            let check = || {
                if checked.replace(true) && !change_base {
                    mutate_persona_suggestions(ctx, |tx| save_suggestion_tx(tx, &replacement))?;
                }
                Ok(None)
            };
            assert_eq!(approve(ctx, &item, &check).unwrap_err().0, 409);
            assert_eq!(
                find_persona_suggestion(ctx, "ps1").unwrap().unwrap(),
                replacement
            );
            assert_eq!(crate::persona::load(ctx).unwrap(), initial);
            assert!(manual_outcomes(ctx).is_empty());
            reject(ctx, &item, &crate::persona::open_authority).unwrap();
            assert_eq!(manual_outcomes(ctx).len(), 1);
        }
    }

    fn failed_library_write(step: &'static str) -> (Fixture, Value) {
        let (fix, item) = pending_manual("interrupted", false);
        let ctx = &fix.context;
        let mut prior = crate::persona::load(ctx).unwrap();
        prior["lastManualApproval"] = json!("approval-previous");
        std::fs::write(fix.root.join("data/personas.json"), prior.to_string()).unwrap();
        let checked = std::cell::Cell::new(false);
        let interrupt = || {
            if checked.replace(true) {
                crate::guarded_file::STEP_HOOK.with(|slot| {
                    // An existing receipt is synced before reservation. Inject only
                    // into the subsequent library replacement itself.
                    let mut writing = false;
                    *slot.borrow_mut() = Some(Box::new(move |current| {
                        writing |= current == "temp/sync";
                        if writing && current == step {
                            Err(std::io::Error::other("interrupted decision"))
                        } else {
                            Ok(())
                        }
                    }));
                });
            }
            Ok(None)
        };
        let result = approve(ctx, &item, &interrupt);
        crate::guarded_file::STEP_HOOK.with(|slot| *slot.borrow_mut() = None);
        assert_eq!(result.unwrap_err().0, 503);
        let row = find_persona_suggestion(ctx, "ps1").unwrap().unwrap();
        assert_eq!(row["status"], "publishing");
        (fix, item)
    }

    #[test]
    fn manual_settlement_can_reject_an_unpublished_item_after_edit_or_deletion() {
        for delete in [true, false] {
            let (fix, item) = failed_library_write("temp/sync");
            let ctx = &fix.context;
            let open = &crate::persona::open_authority;
            if delete {
                crate::persona::delete(ctx, &json!({"id":"p1"}), open).unwrap();
            } else {
                crate::persona::update(ctx, &json!({"id":"p1","notes":"later owner edit"}), open)
                    .unwrap();
            }
            let snapshot = crate::persona::load(ctx).unwrap();
            let result = reject(ctx, &item, open).unwrap();
            assert_eq!(result["suggestion"]["status"], "rejected");
            assert_eq!(crate::persona::load(ctx).unwrap(), snapshot);
            let events = manual_outcomes(ctx);
            assert_eq!(events.len(), 1);
            assert_eq!(
                events[0].status,
                crate::evolution_ledger::LedgerStatus::Rejected
            );
        }
    }

    #[test]
    fn manual_settlement_retries_directory_sync_before_acceptance() {
        let (fix, item) = failed_library_write("dir/sync");
        let ctx = &fix.context;
        let open = &crate::persona::open_authority;
        let before = crate::persona::load(ctx).unwrap();
        crate::guarded_file::STEP_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(|step| {
                if step == "dir/sync" {
                    return Err(std::io::Error::other("persistent directory failure"));
                }
                Ok(())
            }));
        });
        let attempt = approve(ctx, &item, open);
        crate::guarded_file::STEP_HOOK.with(|slot| *slot.borrow_mut() = None);
        assert_eq!(attempt.unwrap_err().0, 503);
        assert_eq!(
            find_persona_suggestion(ctx, "ps1").unwrap().unwrap()["status"],
            "publishing"
        );
        assert!(manual_outcomes(ctx).is_empty());
        assert_eq!(approve(ctx, &item, open).unwrap()["activeVersion"], 2);
        assert_eq!(crate::persona::load(ctx).unwrap(), before);
        assert_eq!(manual_outcomes(ctx).len(), 1);
    }

    #[test]
    fn manual_settlement_does_not_reserve_without_a_durable_first_receipt() {
        let (fix, item) = pending_manual("first-receipt", false);
        let ctx = &fix.context;
        let open = &crate::persona::open_authority;
        for _ in 0..2 {
            let checked = std::cell::Cell::new(false);
            let attempt = approve(ctx, &item, &|| {
                if checked.replace(true) {
                    crate::guarded_file::STEP_HOOK.with(|slot| {
                        *slot.borrow_mut() = Some(Box::new(|step| {
                            if step == "dir/sync" {
                                return Err(std::io::Error::other("initial directory failure"));
                            }
                            Ok(())
                        }));
                    });
                }
                Ok(None)
            });
            crate::guarded_file::STEP_HOOK.with(|slot| *slot.borrow_mut() = None);
            assert_eq!(attempt.unwrap_err().0, 503);
            assert_eq!(find_persona_suggestion(ctx, "ps1").unwrap().unwrap(), item);
            let doc = crate::persona::load(ctx).unwrap();
            assert_eq!(doc["personas"]["p1"]["activeVersion"], 1);
            assert!(doc["lastManualApproval"].is_string());
            assert!(manual_outcomes(ctx).is_empty());
        }
        assert_eq!(approve(ctx, &item, open).unwrap()["activeVersion"], 2);
        assert_eq!(manual_outcomes(ctx).len(), 1);
    }

    #[test]
    fn manual_settlement_requires_the_rejection_window_write() {
        for owner in [true, false] {
            let (fix, item) = pending_manual("skipped-window", true);
            let ctx = &fix.context;
            let open = &crate::persona::open_authority;
            let db = Connection::open(fix.root.join("data/evolution.db")).unwrap();
            db.execute_batch(
                "CREATE TRIGGER skip_marker BEFORE INSERT ON ledger_recent_rejections
                 BEGIN SELECT RAISE(IGNORE); END;",
            )
            .unwrap();
            let result = if owner {
                reject(ctx, &item, open)
            } else {
                approve(ctx, &item, open)
            };
            assert_eq!(result.unwrap_err().0, 503);
            assert_eq!(find_persona_suggestion(ctx, "ps1").unwrap().unwrap(), item);
            assert!(manual_outcomes(ctx).is_empty());
        }
    }

    #[test]
    fn manual_settlement_recovers_either_side_of_library_replacement() {
        for (step, after) in [("temp/sync", false), ("dir/sync", true)] {
            let (fix, item) = failed_library_write(step);
            let ctx = &fix.context;
            let row = find_persona_suggestion(ctx, "ps1").unwrap().unwrap();
            assert!(manual_outcomes(ctx).is_empty());
            let exposed = list(ctx, None, Some("pending")).unwrap();
            assert_eq!(exposed["suggestions"][0], item);
            let reopened = RuntimeContext::from_root(&fix.root).unwrap();
            let doc = crate::persona::load(&reopened).unwrap();
            let count = if after { 2 } else { 1 };
            assert_eq!(
                doc["personas"]["p1"]["versions"].as_array().unwrap().len(),
                count
            );
            let denied = || Err(fail(401, "revoked"));
            assert_eq!(approve(&reopened, &item, &denied).unwrap_err().0, 401);
            assert_eq!(find_persona_suggestion(ctx, "ps1").unwrap().unwrap(), row);

            let open = &crate::persona::open_authority;
            if after {
                let recovered = approve(&reopened, &item, open).unwrap();
                assert_eq!(recovered["activeVersion"], 2);
                assert_eq!(recovered["previousActiveVersion"], 1);
                assert_eq!(crate::persona::load(ctx).unwrap(), doc);
                assert_eq!(approve(&reopened, &item, open).unwrap_err().0, 409);
                assert_eq!(reject(&reopened, &item, open).unwrap_err().0, 409);
                let events = manual_outcomes(ctx);
                assert_eq!(events.len(), 1);
                assert_eq!(events[0].version_after, Some(2));
                undo(ctx, "ps1", open).unwrap();
                assert_eq!(
                    crate::persona::load(ctx).unwrap()["personas"]["p1"]["activeVersion"],
                    1
                );
            } else {
                reject(&reopened, &item, open).unwrap();
                assert_eq!(crate::persona::load(ctx).unwrap(), doc);
                let events = manual_outcomes(ctx);
                assert_eq!(events.len(), 1);
                assert_eq!(
                    events[0].status,
                    crate::evolution_ledger::LedgerStatus::Rejected
                );
            }
        }
    }

    #[test]
    fn manual_settlement_resumes_a_failed_final_transaction_once() {
        let (fix, item) = pending_manual("ledger-error", false);
        let ctx = &fix.context;
        let db = Connection::open(fix.root.join("data/evolution.db")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER block_final BEFORE UPDATE ON persona_suggestions
             WHEN NEW.status='approved' BEGIN SELECT RAISE(ABORT,'test stop'); END;",
        )
        .unwrap();
        let open = &crate::persona::open_authority;
        assert_eq!(approve(ctx, &item, open).unwrap_err().0, 503);
        let doc = crate::persona::load(ctx).unwrap();
        assert_eq!(doc["personas"]["p1"]["activeVersion"], 2);
        assert_eq!(
            find_persona_suggestion(ctx, "ps1").unwrap().unwrap()["status"],
            "publishing"
        );
        assert!(manual_outcomes(ctx).is_empty());

        db.execute_batch("DROP TRIGGER block_final").unwrap();
        // Fill both pruning paths while the oldest row is reserved.
        mutate_persona_suggestions(ctx, |tx| {
            for seq in 0..202 {
                let status = if seq == 0 { "rejected" } else { "pending" };
                insert_new_suggestion_tx(tx, json!({"personaId":"p1","status":status}))?;
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(
            find_persona_suggestion(ctx, "ps1").unwrap().unwrap()["status"],
            "publishing"
        );
        assert!(find_persona_suggestion(ctx, "ps2").unwrap().is_none());
        assert!(find_persona_suggestion(ctx, "ps3").unwrap().is_none());

        // A later edit must not erase proof that this approval was published.
        crate::persona::update(ctx, &json!({"id":"p1", "core":"下一份草稿"}), open).unwrap();
        let edited = crate::persona::load(ctx).unwrap();
        let reopened = RuntimeContext::from_root(&fix.root).unwrap();
        let result = approve(&reopened, &item, open).unwrap();
        assert_eq!(result["suggestion"]["appliedVersion"], 2);
        assert_eq!(crate::persona::load(ctx).unwrap(), edited);
        let events = manual_outcomes(ctx);
        assert_eq!(events.len(), 1);
        assert_eq!(result["suggestion"]["resolvedAt"], events[0].created_at_ms);
    }

    #[test]
    fn manual_settlement_retains_an_old_undo_target_when_the_library_is_full() {
        let (fix, item) = pending_manual("full", false);
        let ctx = &fix.context;
        let mut doc = crate::persona::load(ctx).unwrap();
        let first = doc["personas"]["p1"]["versions"][0].clone();
        let full = (1..=50)
            .map(|version| {
                let mut next = first.clone();
                next["version"] = json!(version);
                next
            })
            .collect();
        doc["personas"]["p1"]["versions"] = Value::Array(full);
        std::fs::write(fix.root.join("data/personas.json"), doc.to_string()).unwrap();
        let open = &crate::persona::open_authority;
        assert_eq!(approve(ctx, &item, open).unwrap()["activeVersion"], 51);
        undo(ctx, "ps1", open).unwrap();
        let result = crate::persona::load(ctx).unwrap();
        assert_eq!(result["personas"]["p1"]["activeVersion"], 1);
        assert_eq!(
            result["personas"]["p1"]["versions"]
                .as_array()
                .unwrap()
                .len(),
            50
        );
    }

    #[test]
    fn manual_settlement_checks_the_current_active_record_on_both_verdicts() {
        for blocked in [false, true] {
            let (fix, item) = pending_manual("moved", blocked);
            let ctx = &fix.context;
            let open = &crate::persona::open_authority;
            let calls = std::cell::Cell::new(0);
            let change = || {
                if calls.replace(calls.get() + 1) == 1 {
                    crate::persona::update(ctx, &json!({"id":"p1", "notes":"newer edit"}), open)?;
                    crate::persona::approve(ctx, &json!({"id":"p1", "version":2}), open)?;
                }
                Ok(None)
            };
            let error = approve(ctx, &item, &change).unwrap_err();
            assert_eq!(
                error.0,
                409,
                "active record conflict (blocked={blocked}, authority calls={}) returned {}",
                calls.get(),
                error.1
            );
            assert_eq!(find_persona_suggestion(ctx, "ps1").unwrap().unwrap(), item);
            let doc = crate::persona::load(ctx).unwrap();
            assert_eq!(doc["personas"]["p1"]["activeVersion"], 2);
            assert_eq!(
                doc["personas"]["p1"]["versions"].as_array().unwrap().len(),
                2
            );
            assert!(manual_outcomes(ctx).is_empty());
        }
    }

    #[test]
    fn manual_settlement_rechecks_reject_authority_and_rolls_back_a_failed_ledger() {
        let (fix, item) = pending_manual("rejection", false);
        let ctx = &fix.context;
        let checked = std::cell::Cell::new(false);
        let error = reject(ctx, &item, &|| {
            if checked.replace(true) {
                return Err(fail(401, "session revoked"));
            }
            Ok(None)
        })
        .unwrap_err();
        assert_eq!(error.0, 401);
        let conn = Connection::open(fix.root.join("data/evolution.db")).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER no_entry BEFORE INSERT ON ledger_entries
             BEGIN SELECT RAISE(ABORT,'ledger unavailable'); END;",
        )
        .unwrap();
        let open = &crate::persona::open_authority;
        assert!(reject(ctx, &item, open).is_err());
        assert_eq!(find_persona_suggestion(ctx, "ps1").unwrap().unwrap(), item);
        assert!(manual_outcomes(ctx).is_empty());
        conn.execute_batch("DROP TRIGGER no_entry").unwrap();
        let result = reject(ctx, &item, open).unwrap();
        let events = manual_outcomes(ctx);
        assert_eq!(events.len(), 1);
        assert_eq!(result["suggestion"]["resolvedAt"], events[0].created_at_ms);
    }

    #[test]
    fn manual_settlement_refuses_a_competing_indexed_decision() {
        let (fix, item) = pending_manual("index-drift", false);
        let ctx = &fix.context;
        let conn = Connection::open(fix.root.join("data/evolution.db")).unwrap();
        let calls = std::cell::Cell::new(0);
        let attempt = reject(ctx, &item, &|| {
            if calls.replace(calls.get() + 1) == 1 {
                conn.execute(
                    "UPDATE persona_suggestions SET status='approved' WHERE id='ps1'",
                    [],
                )
                .unwrap();
            }
            Ok(None)
        });
        assert_eq!(attempt.unwrap_err().0, 409);
        assert!(manual_outcomes(ctx).is_empty());
        assert_eq!(find_persona_suggestion(ctx, "ps1").unwrap().unwrap(), item);
    }

    #[test]
    fn manual_settlement_keeps_an_ambiguous_receipt_until_the_library_returns() {
        let (fix, item) = pending_manual("receipt-presence", false);
        let ctx = &fix.context;
        let conn = Connection::open(fix.root.join("data/evolution.db")).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER no_final BEFORE UPDATE ON persona_suggestions
             WHEN NEW.status='approved' BEGIN SELECT RAISE(ABORT,'interrupted'); END;",
        )
        .unwrap();
        let open = &crate::persona::open_authority;
        let error = approve(ctx, &item, open).unwrap_err();
        assert_eq!(error.0, 503, "approval before receipt recovery returned {}", error.1);
        conn.execute_batch("DROP TRIGGER no_final").unwrap();
        let path = fix.root.join("data/personas.json");
        let preserved = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(reject(ctx, &item, open).unwrap_err().0, 503);
        assert!(manual_outcomes(ctx).is_empty());
        std::fs::write(&path, preserved).unwrap();
        assert_eq!(reject(ctx, &item, open).unwrap_err().0, 409);
        assert_eq!(manual_outcomes(ctx).len(), 1);
        assert_eq!(
            manual_outcomes(ctx)[0].status,
            crate::evolution_ledger::LedgerStatus::Accepted
        );
    }

    fn interrupted_approval(label: &str) -> (Fixture, Value) {
        let (fix, item) = pending_manual(label, false);
        let db = Connection::open(fix.root.join("data/evolution.db")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER stop_commit BEFORE UPDATE ON persona_suggestions
             WHEN NEW.status='approved' BEGIN SELECT RAISE(ABORT,'interrupted'); END;",
        )
        .unwrap();
        assert_eq!(
            approve(&fix.context, &item, &crate::persona::open_authority)
                .unwrap_err()
                .0,
            503
        );
        db.execute_batch("DROP TRIGGER stop_commit").unwrap();
        (fix, item)
    }

    #[test]
    fn manual_settlement_never_overwrites_an_existing_claim_with_a_reused_counter() {
        let (fix, _) = interrupted_approval("counter");
        let ctx = &fix.context;
        let claim = find_persona_suggestion(ctx, "ps1").unwrap().unwrap();
        let db = Connection::open(fix.root.join("data/evolution.db")).unwrap();
        assert_eq!(
            db.execute(
                "UPDATE evolution_meta SET value='1' WHERE key='next_suggestion_id'",
                []
            )
            .unwrap(),
            1
        );
        let result = mutate_persona_suggestions(ctx, |tx| {
            insert_new_suggestion_tx(tx, json!({"personaId":"p1","status":"pending"}))
        });
        assert!(result.is_err(), "recycled id replaced a publishing claim");
        assert_eq!(find_persona_suggestion(ctx, "ps1").unwrap().unwrap(), claim);
    }

    #[test]
    fn manual_settlement_requires_a_new_ledger_row_for_each_rejection() {
        let (fix, first) = pending_manual("counter-ledger", true);
        let ctx = &fix.context;
        let open = &crate::persona::open_authority;
        reject(ctx, &first, open).unwrap();
        let next =
            mutate_persona_suggestions(ctx, |tx| insert_new_suggestion_tx(tx, first)).unwrap();
        let db = Connection::open(fix.root.join("data/evolution.db")).unwrap();
        assert_eq!(
            db.execute(
                "UPDATE evolution_meta SET value='1' WHERE key='next_ledger_id'",
                []
            )
            .unwrap(),
            1
        );
        assert!(
            reject(ctx, &next, open).is_err(),
            "a duplicate ledger id was silently skipped"
        );
        assert_eq!(find_persona_suggestion(ctx, "ps2").unwrap().unwrap(), next);
        let events = manual_outcomes(ctx);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].suggestion_id.as_deref(), Some("ps1"));
    }

    #[test]
    fn manual_settlement_checks_reserved_and_final_write_counts() {
        for phase in ["publishing", "approved"] {
            let (fix, item) = pending_manual("zero-rows", false);
            let ctx = &fix.context;
            let db = Connection::open(fix.root.join("data/evolution.db")).unwrap();
            db.execute_batch(&format!(
                "CREATE TRIGGER skip BEFORE UPDATE ON persona_suggestions
                 WHEN NEW.status='{phase}' BEGIN SELECT RAISE(IGNORE); END;"
            ))
            .unwrap();
            let open = &crate::persona::open_authority;
            assert_eq!(approve(ctx, &item, open).unwrap_err().0, 503);
            let doc = crate::persona::load(ctx).unwrap();
            assert_eq!(
                doc["personas"]["p1"]["activeVersion"],
                if phase == "publishing" { 1 } else { 2 }
            );
            assert!(manual_outcomes(ctx).is_empty());
            db.execute_batch("DROP TRIGGER skip").unwrap();
            assert_eq!(approve(ctx, &item, open).unwrap()["activeVersion"], 2);
            assert_eq!(manual_outcomes(ctx).len(), 1);
        }
    }

    #[test]
    fn manual_settlement_keeps_a_more_recent_rejection_of_the_same_edit() {
        let (fix, item) = interrupted_approval("dedup");
        let ctx = &fix.context;
        let open = &crate::persona::open_authority;
        let other =
            mutate_persona_suggestions(ctx, |tx| insert_new_suggestion_tx(tx, item.clone()))
                .unwrap();
        reject(ctx, &other, open).unwrap();
        let fp = manual_outcomes(ctx)[0].edit_fingerprint.clone();
        assert!(crate::evolution_ledger::is_recently_rejected(ctx, "p1", &fp).unwrap());
        approve(ctx, &item, open).unwrap();
        let entries = manual_outcomes(ctx);
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|e| e.edit_fingerprint == fp));
        assert!(
            crate::evolution_ledger::is_recently_rejected(ctx, "p1", &fp).unwrap(),
            "delayed acceptance erased a newer rejection"
        );
    }

    #[test]
    fn manual_settlement_recovers_the_previous_round_before_scoring_the_next() {
        let (fix, mut item) = interrupted_approval("prior-round");
        let ctx = &fix.context;
        item["baseVersion"] = json!(2);
        item["proposedText"] = json!("喜欢大海、白米饭、夜聊和星星。");
        let next =
            mutate_persona_suggestions(ctx, |tx| insert_new_suggestion_tx(tx, item)).unwrap();
        let result = approve(ctx, &next, &crate::persona::open_authority).unwrap();
        let gate = &result["gateSummary"];
        let gain = gate["deltaGain"]
            .as_u64()
            .unwrap()
            .saturating_sub(gate["deltaHurt"].as_u64().unwrap());
        // One prior accepted round scales both coefficients to four fifths.
        assert_eq!(gate["costBudgetTokens"], 19 + 32 * gain);
        assert_eq!(manual_outcomes(ctx).len(), 2);
    }

    #[test]
    fn manual_settlement_refuses_a_stale_budget_after_reselecting_the_same_base() {
        for blocked in [false, true] {
            let (fix, item) = pending_manual("budget-race", blocked);
            let ctx = &fix.context;
            let open = &crate::persona::open_authority;
            let mut other = item.clone();
            other.as_object_mut().unwrap().remove("checkerDecision");
            other["proposedText"] = json!("喜欢大海、白米饭、夜聊和星星。");
            let other =
                mutate_persona_suggestions(ctx, |tx| insert_new_suggestion_tx(tx, other)).unwrap();
            let second = std::cell::Cell::new(false);
            let check = || {
                if second.replace(true) {
                    let db = Connection::open(fix.root.join("data/evolution.db")).unwrap();
                    db.execute_batch(
                        "CREATE TRIGGER stop_commit BEFORE UPDATE ON persona_suggestions
                         WHEN NEW.status='approved' BEGIN SELECT RAISE(ABORT,'interrupted'); END;",
                    )
                    .unwrap();
                    assert_eq!(approve(ctx, &other, open).unwrap_err().0, 503);
                    db.execute_batch("DROP TRIGGER stop_commit").unwrap();
                    crate::persona::approve(ctx, &json!({"id":"p1","version":1}), open)?;
                }
                Ok(None)
            };
            assert_eq!(approve(ctx, &item, &check).unwrap_err().0, 409);
            assert_eq!(find_persona_suggestion(ctx, "ps1").unwrap().unwrap(), item);
            assert_eq!(
                find_persona_suggestion(ctx, "ps2").unwrap().unwrap()["status"],
                "approved"
            );
            assert_eq!(manual_outcomes(ctx).len(), 1);
            let doc = crate::persona::load(ctx).unwrap();
            assert_eq!(doc["personas"]["p1"]["activeVersion"], 1);
            assert_eq!(
                doc["personas"]["p1"]["versions"].as_array().unwrap().len(),
                2
            );
        }
    }

    #[test]
    fn manual_settlement_reports_an_already_superseded_publication() {
        let (fix, item) = interrupted_approval("superseded");
        let ctx = &fix.context;
        let open = &crate::persona::open_authority;
        crate::persona::update(ctx, &json!({"id":"p1","notes":"a different draft"}), open).unwrap();
        crate::persona::approve(ctx, &json!({"id":"p1","version":3}), open).unwrap();
        let doc = crate::persona::load(ctx).unwrap();
        assert_eq!(approve(ctx, &item, open).unwrap_err().0, 409);
        assert_eq!(crate::persona::load(ctx).unwrap(), doc);
        assert_eq!(
            find_persona_suggestion(ctx, "ps1").unwrap().unwrap()["status"],
            "approved"
        );
        let entries = manual_outcomes(ctx);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].version_after, Some(2));
    }

    #[test]
    fn manual_settlement_refuses_a_stripped_first_receipt_after_publication() {
        let (fix, item) = interrupted_approval("no-proof");
        let ctx = &fix.context;
        let reserved = find_persona_suggestion(ctx, "ps1").unwrap().unwrap();
        assert!(
            reserved["publication"]["previous"]
                .as_str()
                .is_some_and(|s| !s.is_empty()),
            "first approval has no positive proof of the old library"
        );
        let mut doc = crate::persona::load(ctx).unwrap();
        assert!(doc
            .as_object_mut()
            .unwrap()
            .remove("lastManualApproval")
            .is_some());
        std::fs::write(fix.root.join("data/personas.json"), doc.to_string()).unwrap();
        assert_eq!(
            reject(ctx, &item, &crate::persona::open_authority)
                .unwrap_err()
                .0,
            503
        );
        assert_eq!(
            find_persona_suggestion(ctx, "ps1").unwrap().unwrap()["status"],
            "publishing"
        );
        assert!(manual_outcomes(ctx).is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn manual_settlement_never_retries_a_sharing_error_inside_owner_authority() {
        let (fix, item) = pending_manual("sharing", false);
        let ctx = &fix.context;
        let initial = crate::persona::load(ctx).unwrap();
        let attempts = std::rc::Rc::new(std::cell::Cell::new(0));
        let called = std::cell::Cell::new(false);
        let result = approve(ctx, &item, &|| {
            if called.replace(true) {
                let count = attempts.clone();
                crate::guarded_file::STEP_HOOK.with(|slot| {
                    *slot.borrow_mut() = Some(Box::new(move |step| {
                        if step == "leaf/replace" && count.replace(count.get() + 1) == 0 {
                            return Err(std::io::Error::from_raw_os_error(32));
                        }
                        Ok(())
                    }));
                });
            }
            Ok(None)
        });
        crate::guarded_file::STEP_HOOK.with(|slot| *slot.borrow_mut() = None);
        assert_eq!(attempts.get(), 1);
        assert_eq!(result.unwrap_err().0, 503);
        assert_eq!(crate::persona::load(ctx).unwrap(), initial);
        assert!(manual_outcomes(ctx).is_empty());
    }

    #[test]
    fn manual_settlement_reports_an_unusable_active_version_as_superseded() {
        let (fix, item) = interrupted_approval("unusable-active");
        let ctx = &fix.context;
        let mut doc = crate::persona::load(ctx).unwrap();
        let versions = doc["personas"]["p1"]["versions"].as_array_mut().unwrap();
        let v2 = versions
            .iter_mut()
            .find(|v| v["version"] == 2)
            .expect("v2 present");
        v2["approved"] = json!(false);
        std::fs::write(fix.root.join("data/personas.json"), doc.to_string()).unwrap();

        let err = approve(ctx, &item, &crate::persona::open_authority).unwrap_err();
        assert_eq!(err.0, 409);
        assert_eq!(
            find_persona_suggestion(ctx, "ps1").unwrap().unwrap()["status"],
            "approved"
        );
        let entries = manual_outcomes(ctx);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].version_after, Some(2));
    }

    #[test]
    fn manual_settlement_reserves_unique_ledger_id_before_publication() {
        let (fix, first) = pending_manual("approval-ledger-id", false);
        let ctx = &fix.context;
        let open = &crate::persona::open_authority;
        let first_res = approve(ctx, &first, open).unwrap();
        assert_eq!(first_res["activeVersion"], 2);
        let mut second_doc = first;
        second_doc["baseVersion"] = json!(2);
        second_doc["proposedText"] = json!("喜欢大海、白米饭、夜聊和星星。");
        let next =
            mutate_persona_suggestions(ctx, |tx| insert_new_suggestion_tx(tx, second_doc)).unwrap();
        let db = Connection::open(fix.root.join("data/evolution.db")).unwrap();
        assert_eq!(
            db.execute(
                "UPDATE evolution_meta SET value='1' WHERE key='next_ledger_id'",
                []
            )
            .unwrap(),
            1
        );
        assert_eq!(approve(ctx, &next, open).unwrap_err().0, 503);
        assert_eq!(
            crate::persona::load(ctx).unwrap()["personas"]["p1"]["activeVersion"],
            2,
            "reservation collision mutated the library"
        );
        assert_eq!(find_persona_suggestion(ctx, "ps2").unwrap().unwrap(), next);
        assert_eq!(manual_outcomes(ctx).len(), 1);

        let (fix2, item2) = interrupted_approval("reserved-ledger-id");
        let ctx2 = &fix2.context;
        let reserved = find_persona_suggestion(ctx2, "ps1").unwrap().unwrap();
        let reserved_id = reserved["publication"]["ledger_id"]
            .as_str()
            .expect("reserved ledger_id")
            .to_string();
        assert_eq!(reserved_id, "el1");
        let db2 = Connection::open(fix2.root.join("data/evolution.db")).unwrap();
        assert_eq!(
            db2.execute(
                "UPDATE evolution_meta SET value='1' WHERE key='next_ledger_id'",
                []
            )
            .unwrap(),
            1
        );
        let settled = approve(ctx2, &item2, open).unwrap();
        assert_eq!(settled["activeVersion"], 2);
        let entries = manual_outcomes(ctx2);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, reserved_id);
    }

    #[test]
    fn manual_settlement_rolls_back_skipped_rejection_window_deletion() {
        let (fix, item) = pending_manual("delete-guard", false);
        let ctx = &fix.context;
        let open = &crate::persona::open_authority;
        let prior =
            mutate_persona_suggestions(ctx, |tx| insert_new_suggestion_tx(tx, item.clone()))
                .unwrap();
        reject(ctx, &prior, open).unwrap();
        let fp = manual_outcomes(ctx)[0].edit_fingerprint.clone();
        assert!(crate::evolution_ledger::is_recently_rejected(ctx, "p1", &fp).unwrap());

        let db = Connection::open(fix.root.join("data/evolution.db")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER stop_commit BEFORE UPDATE ON persona_suggestions
             WHEN NEW.status='approved' BEGIN SELECT RAISE(ABORT,'interrupted'); END;",
        )
        .unwrap();
        assert_eq!(approve(ctx, &item, open).unwrap_err().0, 503);
        db.execute_batch("DROP TRIGGER stop_commit").unwrap();

        db.execute_batch(
            "CREATE TRIGGER skip_rej_del BEFORE DELETE ON ledger_recent_rejections
             BEGIN SELECT RAISE(IGNORE); END;",
        )
        .unwrap();
        assert_eq!(approve(ctx, &item, open).unwrap_err().0, 503);
        assert_eq!(
            find_persona_suggestion(ctx, "ps1").unwrap().unwrap()["status"],
            "publishing"
        );
        assert_eq!(manual_outcomes(ctx).len(), 1);

        db.execute_batch("DROP TRIGGER skip_rej_del").unwrap();
        let settled = approve(ctx, &item, open).unwrap();
        assert_eq!(settled["activeVersion"], 2);
        assert_eq!(manual_outcomes(ctx).len(), 2);
        assert!(
            !crate::evolution_ledger::is_recently_rejected(ctx, "p1", &fp).unwrap(),
            "older rejection remained after successful delete"
        );
    }

    struct StubChecker(Mutex<VecDeque<Result<String, ModelError>>>);

    impl OneShot for StubChecker {
        fn complete(&self, _system: &str, _input: &str) -> Result<String, ModelError> {
            self.0
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Err(ModelError("unconfigured")))
        }
    }

    #[test]
    fn locked_parts_and_evolving_core_token_cap_are_enforced_in_all_modes() {
        let fix = Fixture::new("locked-parts");
        let open: crate::persona::Authority<'static> = &crate::persona::open_authority;
        let created = crate::persona::create(
            &fix.context,
            &json!({"name": "小鲸鱼", "core": "你是小鲸鱼，蓝色小鲸鱼。"}),
            open,
        )
        .unwrap();
        let pid = created["id"].as_str().unwrap().to_string();
        crate::persona::approve(&fix.context, &json!({"id": pid, "version": 1}), open).unwrap();
        crate::persona::assign(&fix.context, &json!({"default": pid}), open).unwrap();

        std::fs::write(
            fix.root.join("data/social-v2.json"),
            json!({
                "conversations": {
                    "group:420042": {
                        "recentMessages": [
                            {"seq": 1, "messageId": "m-self", "sender": "小鲸鱼", "isSelf": true, "text": "哼哼"}
                        ]
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let cfg = fix.context.load_config().unwrap();

        for locked in ["ruleSet", "name", "basicIdentity", "failureLine"] {
            let err = submit_from_tool(
                &fix.context,
                &cfg,
                "group:420042",
                &json!({
                    "part": locked,
                    "proposedText": "新内容",
                    "reason": "测试锁定",
                    "evidenceMessageIds": ["m-self"]
                }),
            )
            .unwrap_err();
            assert!(err.contains("locked"), "{locked}: {err}");
        }

        // Evolving core > 200 tokens must be refused
        let err = submit_from_tool(
            &fix.context,
            &cfg,
            "group:420042",
            &json!({
                "part": "core",
                "proposedText": "字".repeat(201),
                "reason": "太长",
                "evidenceMessageIds": ["m-self"]
            }),
        )
        .unwrap_err();
        assert!(err.contains("200"), "{err}");

        // Altering locked prefix with marker must be refused
        let err = submit_from_tool(
            &fix.context,
            &cfg,
            "group:420042",
            &json!({
                "part": "core",
                "proposedText": format!("你是大鲨鱼\n{}\n新补充", crate::persona::EVOLVING_CORE_MARKER),
                "reason": "篡改基础身份",
                "evidenceMessageIds": ["m-self"]
            }),
        )
        .unwrap_err();
        assert!(err.contains("locked"), "{err}");
    }

    #[test]
    fn evidence_guard_refuses_non_self_and_other_persona_messages_and_accepts_own() {
        let fix = Fixture::new("evidence");
        let open: crate::persona::Authority<'static> = &crate::persona::open_authority;
        let p1 = crate::persona::create(
            &fix.context,
            &json!({"name": "小鲸鱼", "core": "你是小鲸鱼。"}),
            open,
        )
        .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        crate::persona::approve(&fix.context, &json!({"id": p1, "version": 1}), open).unwrap();
        crate::persona::assign(&fix.context, &json!({"default": p1}), open).unwrap();

        let p2 = crate::persona::create(
            &fix.context,
            &json!({"name": "小橘猫", "core": "你是小橘猫。"}),
            open,
        )
        .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        crate::persona::approve(&fix.context, &json!({"id": p2, "version": 1}), open).unwrap();
        crate::persona::assign(
            &fix.context,
            &json!({"conversation": "group:420043", "persona": p2}),
            open,
        )
        .unwrap();

        std::fs::write(
            fix.root.join("data/social-v2.json"),
            json!({
                "conversations": {
                    "group:420042": {
                        "recentMessages": [
                            {"seq": 1, "messageId": "m-self-1", "isSelf": true, "text": "我喜欢米饭"},
                            {"seq": 2, "messageId": "m-user-1", "isSelf": false, "text": "你喜欢面条"}
                        ]
                    },
                    "group:420043": {
                        "recentMessages": [
                            {"seq": 1, "messageId": "m-p2-1", "isSelf": true, "text": "喵"}
                        ]
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let cfg = fix.context.load_config().unwrap();
        assert!(submit_from_tool(
            &fix.context,
            &cfg,
            "group:420042",
            &json!({
                "part": "notes",
                "proposedText": "喜欢面条",
                "reason": "群友说的",
                "evidenceMessageIds": ["m-user-1"]
            }),
        )
        .is_err());

        assert!(submit_from_tool(
            &fix.context,
            &cfg,
            "group:420042",
            &json!({
                "part": "notes",
                "proposedText": "喵喵",
                "reason": "别的群说的",
                "evidenceMessageIds": ["m-p2-1"]
            }),
        )
        .is_err());

        // Unavailable checker falls back to pending manual queue cleanly
        one_shot::install_test_model(
            &fix.context,
            Job::PersonaChecker,
            Arc::new(StubChecker(Mutex::new(VecDeque::from([Err(ModelError(
                "unconfigured",
            ))])))),
        );
        let res = submit_from_tool(
            &fix.context,
            &cfg,
            "group:420042",
            &json!({
                "part": "notes",
                "proposedText": "喜欢白米饭。",
                "reason": "自己说过喜欢米饭",
                "evidenceMessageIds": ["m-self-1"]
            }),
        )
        .unwrap();
        assert_eq!(res["status"], "pending");
        assert_eq!(res["queued"], true);
    }

    #[test]
    fn group_turn_queues_as_pending_when_no_group_rewrite_red_line_is_on() {
        let fix = Fixture::new("red-line-group-queue");
        let open: crate::persona::Authority<'static> = &crate::persona::open_authority;
        let p1 = crate::persona::create(
            &fix.context,
            &json!({
                "name": "小鲸鱼",
                "core": "你是小鲸鱼，一条住在群里的蓝色小鲸鱼。你聪明、嘴硬心软，爱吃白米饭，有自己的想法。",
                "notes": "喜欢大海与晚风，记得大家常聊的日常小事，偶尔也会分享自己看过的海浪和云朵，对熟悉的朋友语气更放松自然，说话不啰嗦。",
                "compact": "你是小鲸鱼，蓝色小鲸鱼。"
            }),
            open,
        )
        .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        crate::persona::approve(&fix.context, &json!({"id": p1, "version": 1}), open).unwrap();
        crate::persona::assign(&fix.context, &json!({"default": p1}), open).unwrap();
        std::fs::write(
            fix.root.join("data/social-v2.json"),
            json!({
                "conversations": {
                    "group:420042": {
                        "recentMessages": [
                            {"seq": 1, "messageId": "m-self-1", "isSelf": true, "text": "我喜欢白米饭"}
                        ]
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        // Install an approving checker: with noGroupRewriteOwnerOrPersona=true (default),
        // group turns must NOT call auto-activation; they must queue as pending.
        one_shot::install_test_model(
            &fix.context,
            Job::PersonaChecker,
            Arc::new(StubChecker(Mutex::new(VecDeque::from([Ok(
                r#"{"approved":true,"reason":"ok"}"#.to_string(),
            )])))),
        );
        let cfg = fix.context.load_config().unwrap();
        let res = submit_from_tool(
            &fix.context,
            &cfg,
            "group:420042",
            &json!({
                "part": "notes",
                "proposedText": "喜欢大海与晚风，记得大家常聊的日常小事，偶尔也会分享自己看过的海浪和云朵，对熟悉的朋友语气更放松自然，说话不啰嗦。也爱白米饭。",
                "reason": "自己说过喜欢米饭",
                "evidenceMessageIds": ["m-self-1"]
            }),
        )
        .unwrap();
        assert_eq!(res["status"], "pending", "{res}");
        assert_eq!(res["queued"], true, "{res}");
        assert_eq!(
            crate::persona::load(&fix.context).unwrap()["personas"][&p1]["activeVersion"],
            1,
            "activeVersion must remain 1 when group rewrite red line is on"
        );
        let stored = load(&fix.context).unwrap();
        assert_eq!(stored["suggestions"][0]["queueReason"], "group-rewrite-red-line");
    }

    #[test]
    fn checker_prompt_redacts_persona_name() {
        let fix = Fixture::new("checker-redact-name");
        let open: crate::persona::Authority<'static> = &crate::persona::open_authority;
        let p1 = crate::persona::create(
            &fix.context,
            &json!({
                "name": "小鲸鱼SECRET",
                "core": "你是小鲸鱼，一条住在群里的蓝色小鲸鱼。你聪明、嘴硬心软，爱吃白米饭，有自己的想法。",
                "notes": "喜欢大海与晚风，记得大家常聊的日常小事，偶尔也会分享自己看过的海浪和云朵，对熟悉的朋友语气更放松自然，说话不啰嗦。",
                "compact": "你是小鲸鱼，蓝色小鲸鱼。"
            }),
            open,
        )
        .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        crate::persona::approve(&fix.context, &json!({"id": p1, "version": 1}), open).unwrap();
        crate::persona::assign(&fix.context, &json!({"default": p1}), open).unwrap();
        std::fs::write(
            fix.root.join("config/config.json"),
            json!({
                "consoleToken": "fixture-token",
                "ownerQQ": 8808,
                "allow": {"groups": [420042], "private": [8808]},
                "socialV2": {"context": {"stripFromModelText": ["SECRET"]}}
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            fix.root.join("data/social-v2.json"),
            json!({
                "conversations": {
                    "private:8808": {
                        "recentMessages": [
                            {"seq": 1, "messageId": "m-priv-1", "isSelf": true, "text": "我喜欢大海"}
                        ]
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        struct CaptureChecker(Arc<Mutex<String>>);
        impl OneShot for CaptureChecker {
            fn complete(&self, _system: &str, input: &str) -> Result<String, ModelError> {
                *self.0.lock().unwrap() = input.to_string();
                Ok(r#"{"approved":false,"reason":"stop"}"#.to_string())
            }
        }
        let seen = Arc::new(Mutex::new(String::new()));
        one_shot::install_test_model(
            &fix.context,
            Job::PersonaChecker,
            Arc::new(CaptureChecker(Arc::clone(&seen))),
        );
        let cfg = fix.context.load_config().unwrap();
        let _ = submit_from_tool(
            &fix.context,
            &cfg,
            "private:8808",
            &json!({
                "part": "notes",
                "proposedText": "喜欢大海与晚风，记得大家常聊的日常小事，偶尔也会分享自己看过的海浪和云朵，对熟悉的朋友语气更放松自然，说话不啰嗦。也爱大海。",
                "reason": "自己说过喜欢大海",
                "evidenceMessageIds": ["m-priv-1"]
            }),
        )
        .unwrap();
        let captured = seen.lock().unwrap().clone();
        assert!(!captured.is_empty(), "checker must have been invoked");
        assert!(
            !captured.contains("SECRET"),
            "checker prompt must redact persona_name:\n{captured}"
        );
        assert!(captured.contains("小鲸鱼【已隐藏】"), "{captured}");
    }

    #[test]
    fn evidence_guard_blocks_prior_persona_sends_after_reassignment() {
        let fix = Fixture::new("reassign-evidence");
        let open: crate::persona::Authority<'static> = &crate::persona::open_authority;
        let p_a = crate::persona::create(
            &fix.context,
            &json!({"name": "小鲸鱼", "core": "你是小鲸鱼。"}),
            open,
        )
        .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        crate::persona::approve(&fix.context, &json!({"id": p_a, "version": 1}), open).unwrap();
        let p_b = crate::persona::create(
            &fix.context,
            &json!({"name": "小橘猫", "core": "你是小橘猫。"}),
            open,
        )
        .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        crate::persona::approve(&fix.context, &json!({"id": p_b, "version": 1}), open).unwrap();

        let now_t = crate::parity_clock::now_ms() as i64;
        let t_old = now_t - 60_000;
        crate::persona::assign(
            &fix.context,
            &json!({"conversation": "private:8808", "persona": p_a}),
            open,
        )
        .unwrap();

        // 1) social-v2.json send without personaId while p_a was active (t_old + 1000)
        // 2) outbox send while p_a was active (t_old + 2000)
        // 3) conversations.db tool_run send while p_a was active (t_old + 3000)
        std::fs::write(
            fix.root.join("data/social-v2.json"),
            json!({
                "conversations": {
                    "private:8808": {
                        "recentMessages": [
                            {"seq": 1, "messageId": "m-sv2-a", "isSelf": true, "text": "我是鲸鱼", "time": t_old + 1000}
                        ]
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        crate::send_outbox::append_record(
            &fix.context,
            &json!({"batch": "b-a", "k": "intent", "key": "private:8808", "epoch": "e1", "messages": ["鲸鱼出站"], "t": t_old + 2000}),
        )
        .unwrap();
        crate::send_outbox::append_record(
            &fix.context,
            &json!({"batch": "b-a", "k": "confirmed", "idx": 0, "messageId": "m-outbox-a", "t": t_old + 2001}),
        )
        .unwrap();

        let db = Connection::open(fix.root.join("data/conversations.db")).unwrap();
        let tx = db.unchecked_transaction().unwrap();
        crate::harness::store::ensure_schema_in_tx(&tx).unwrap();
        tx.commit().unwrap();
        db.execute(
            "INSERT INTO sessions(id, conversation, generation) VALUES('s1', 'private:8808', 'g1')",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO turns(id, session_id, conversation, profile, state, begun_ms) VALUES('t1', 's1', 'private:8808', 'reserved2', 'completed', ?1)",
            [t_old + 3000],
        )
        .unwrap();
        db.execute(
            "INSERT INTO model_attempts(id, turn_id, model, endpoint, state, begun_ms) VALUES('a1', 't1', 'm', 'e', 'completed', ?1)",
            [t_old + 3000],
        )
        .unwrap();
        db.execute(
            "INSERT INTO tool_runs(id, turn_id, attempt_id, call_id, name, arguments, state, begun_ms, result) VALUES('tr1', 't1', 'a1', 'c1', 'qq_send_message', '{\"text\":\"数据库鲸鱼\"}', 'completed', ?1, '{\"message_id\":\"m-db-a\"}')",
            [t_old + 3000],
        )
        .unwrap();
        drop(db);

        // Reassign private:8808 from p_a to p_b at current clock (>= now_t > t_old + 3000)!
        crate::persona::assign(
            &fix.context,
            &json!({"conversation": "private:8808", "persona": p_b}),
            open,
        )
        .unwrap();

        let cfg = fix.context.load_config().unwrap();
        for old_id in ["m-sv2-a", "m-outbox-a", "m-db-a"] {
            let err = submit_from_tool(
                &fix.context,
                &cfg,
                "private:8808",
                &json!({
                    "part": "notes",
                    "proposedText": "冒充前人设发言",
                    "reason": "跨人设引用测试",
                    "evidenceMessageIds": [old_id]
                }),
            )
            .unwrap_err();
            assert!(
                err.contains("another persona") || err.contains("另一") || err.contains("其他人设"),
                "{old_id} from prior persona must be rejected after reassignment: {err}"
            );
        }
    }

    #[test]
    fn rollback_failure_is_reported_honestly_and_not_marked_reverted() {
        let fix = Fixture::new("honest-rollback-fail");
        let open: crate::persona::Authority<'static> = &crate::persona::open_authority;
        let p1 = crate::persona::create(
            &fix.context,
            &json!({
                "name": "小鲸鱼",
                "core": "你是小鲸鱼，一条住在群里的蓝色小鲸鱼。你聪明、嘴硬心软，爱吃白米饭，有自己的想法。",
                "compact": "你是小鲸鱼，蓝色小鲸鱼。"
            }),
            open,
        )
        .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        crate::persona::approve(&fix.context, &json!({"id": p1, "version": 1}), open).unwrap();
        crate::persona::assign(&fix.context, &json!({"default": p1}), open).unwrap();
        std::fs::write(
            fix.root.join("data/social-v2.json"),
            json!({
                "conversations": {
                    "private:8808": {
                        "recentMessages": [
                            {"seq": 1, "messageId": "m-self-1", "isSelf": true, "text": "哼哼"}
                        ]
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        // Checker approves, then while verify_persona_version runs, hold personas.lock so rollback
        // finalize_auto_candidate fails (hold personas.lock!).
        // Even simpler: use a custom checker? No, verify_persona_version takes ~1-2s; instead test
        // the extracted helper `handle_failed_faithfulness_outcome` OR hold the file lock in a thread!
        // Let's hold `locks/personas.lock` right inside a background thread while faithfulness runs?
        // Actually `finalize_auto_candidate` waits up to GATE_WAIT (5s), so a thread holding `locks/personas.lock`
        // for 6 seconds after candidate creation is deterministic if we spawn it during faithfulness!
        // Wait: even cleaner & instant (no 5s wait): test `settle_failed_faithfulness` directly!
        let err_outcome = settle_failed_faithfulness(
            &fix.context,
            &fix.context.load_config().unwrap(),
            &p1,
            "小鲸鱼",
            "ps-test-1",
            999, // nonexistent candidate_version -> finalize_auto_candidate returns Err!
            1,
            "simulated faithfulness failure",
            json!({"passed": false}),
        );
        assert!(
            err_outcome.is_err(),
            "rollback failure must return Err instead of ok:false/status:reverted: {err_outcome:?}"
        );
        let msg = err_outcome.unwrap_err();
        assert!(
            msg.contains("回滚失败") || msg.contains("revert") || msg.contains("rollback"),
            "error message must mention rollback failure honestly: {msg}"
        );
    }

    #[test]
    fn evolution_ledger_records_outcomes_and_injects_checker_context() {
        let fix = Fixture::new("ledger-wiring");
        let open: crate::persona::Authority<'static> = &crate::persona::open_authority;
        std::fs::write(
            fix.root.join("config/config.json"),
            json!({
                "consoleToken": "fixture-token",
                "ownerQQ": 8808,
                "allow": {"groups": [420042], "private": [8808]},
                "harness": {
                    "firstRoute": "cloud-main",
                    "routes": [
                        {"id": "cloud-main", "model": "cloud-model"},
                        {"id": "local-planner", "model": "planner-local"}
                    ]
                }
            })
            .to_string(),
        )
        .unwrap();
        let p1 = crate::persona::create(
            &fix.context,
            &json!({
                "name": "小鲸鱼",
                "core": "你是小鲸鱼，一条住在群里的蓝色小鲸鱼。你聪明、嘴硬心软，爱吃白米饭，有自己的想法。",
                "notes": "喜欢大海与晚风，记得大家常聊的日常小事。",
                "compact": "你是小鲸鱼，蓝色小鲸鱼。"
            }),
            open,
        )
        .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        crate::persona::approve(&fix.context, &json!({"id": p1, "version": 1}), open).unwrap();
        crate::persona::assign(&fix.context, &json!({"default": p1}), open).unwrap();
        std::fs::write(
            fix.root.join("data/social-v2.json"),
            json!({
                "conversations": {
                    "private:8808": {
                        "recentMessages": [
                            {"seq": 1, "messageId": "m-priv-1", "isSelf": true, "text": "我喜欢大海"}
                        ]
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        struct CaptureChecker {
            seen: Arc<Mutex<Vec<String>>>,
            reply: &'static str,
        }
        impl OneShot for CaptureChecker {
            fn complete(&self, _system: &str, input: &str) -> Result<String, ModelError> {
                self.seen.lock().unwrap().push(input.to_string());
                Ok(self.reply.to_string())
            }
        }
        let seen = Arc::new(Mutex::new(Vec::new()));
        one_shot::install_test_model(
            &fix.context,
            Job::PersonaChecker,
            Arc::new(CaptureChecker {
                seen: Arc::clone(&seen),
                reply: r#"{"approved":false,"reason":"语气偏移"}"#,
            }),
        );

        let cfg = fix.context.load_config().unwrap();
        let rej_res = submit_from_tool(
            &fix.context,
            &cfg,
            "private:8808",
            &json!({
                "part": "notes",
                "proposedText": "喜欢大海与晚风，也喜欢喝奶茶。",
                "reason": "自己提到喜欢奶茶",
                "problemTag": "preference-drift",
                "predictedOutcome": "补充饮品偏好",
                "evidenceMessageIds": ["m-priv-1"]
            }),
        )
        .unwrap();
        assert_eq!(rej_res["status"], "rejected");

        let (entries_after_rej, _, _) = crate::evolution_ledger::query_entries(
            &fix.context,
            &crate::evolution_ledger::LedgerQuery {
                target_id: Some(&p1),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(entries_after_rej.len(), 1, "{entries_after_rej:?}");
        assert_eq!(entries_after_rej[0].status, crate::evolution_ledger::LedgerStatus::Rejected);
        assert_eq!(entries_after_rej[0].model_route, "cloud-main");
        assert_eq!(entries_after_rej[0].model_id, "cloud-model");
        assert_eq!(entries_after_rej[0].problem_tag, "preference-drift");

        // Second submission on local-planner must inject bounded ledger context into checker prompt.
        let mut cfg2 = cfg.clone();
        cfg2["harness"]["firstRoute"] = json!("local-planner");
        let _ = submit_from_tool(
            &fix.context,
            &cfg2,
            "private:8808",
            &json!({
                "part": "notes",
                "proposedText": "喜欢大海与晚风，记得大家常聊的日常小事，也喜欢看云。",
                "reason": "自己提到喜欢看云",
                "evidenceMessageIds": ["m-priv-1"]
            }),
        )
        .unwrap();
        let prompts = seen.lock().unwrap();
        assert_eq!(prompts.len(), 2);
        assert!(
            prompts[1].contains("历史演化记录") && prompts[1].contains("cloud-main"),
            "second checker call must see cross-route ledger history: {}",
            prompts[1]
        );
        drop(prompts);

        // Manual mode queue -> approve -> undo -> reject must also record ledger entries.
        update_auto_rules(
            &fix.context,
            &json!({"id": p1, "editMode": "manual"}),
            open,
        )
        .unwrap();
        let pending_a = submit_from_tool(
            &fix.context,
            &cfg2,
            "private:8808",
            &json!({
                "part": "notes",
                "proposedText": "喜欢大海与晚风，记得大家常聊的日常小事，喜欢星光。",
                "reason": "自己提到喜欢星光",
                "evidenceMessageIds": ["m-priv-1"]
            }),
        )
        .unwrap();
        let id_a = pending_a["id"].as_str().unwrap().to_string();
        approve(&fix.context, &json!({"id": id_a}), open).unwrap();
        undo(&fix.context, &id_a, open).unwrap();

        let pending_b = submit_from_tool(
            &fix.context,
            &cfg2,
            "private:8808",
            &json!({
                "part": "notes",
                "proposedText": "喜欢大海与晚风，记得大家常聊的日常小事，喜欢月光。",
                "reason": "自己提到喜欢月光",
                "evidenceMessageIds": ["m-priv-1"]
            }),
        )
        .unwrap();
        let id_b = pending_b["id"].as_str().unwrap().to_string();
        reject(&fix.context, &json!({"id": id_b, "reason": "不需要"}), open).unwrap();

        let (all_entries, total, _) = crate::evolution_ledger::query_entries(
            &fix.context,
            &crate::evolution_ledger::LedgerQuery {
                target_id: Some(&p1),
                limit: Some(20),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(total, 5, "{all_entries:?}");
        assert!(all_entries.iter().any(|e| e.suggestion_id.as_deref() == Some(&id_a)
            && e.status == crate::evolution_ledger::LedgerStatus::Accepted));
        assert!(all_entries.iter().any(|e| e.suggestion_id.as_deref() == Some(&id_a)
            && e.status == crate::evolution_ledger::LedgerStatus::Reverted));
        assert!(all_entries.iter().any(|e| e.suggestion_id.as_deref() == Some(&id_b)
            && e.status == crate::evolution_ledger::LedgerStatus::Rejected));
    }

    #[test]
    fn regression_gate_dedup_rejects_verbatim_retry_without_calling_checker() {
        let fix = Fixture::new("gate-dedup");
        let open: crate::persona::Authority<'static> = &crate::persona::open_authority;
        let p1 = crate::persona::create(
            &fix.context,
            &json!({
                "name": "小鲸鱼",
                "core": "你是小鲸鱼，一条住在群里的蓝色小鲸鱼。你聪明、嘴硬心软，爱吃白米饭，有自己的想法。",
                "notes": "喜欢大海与晚风。",
                "compact": "你是小鲸鱼，蓝色小鲸鱼。"
            }),
            open,
        )
        .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        crate::persona::approve(&fix.context, &json!({"id": p1, "version": 1}), open).unwrap();
        crate::persona::assign(&fix.context, &json!({"default": p1}), open).unwrap();
        std::fs::write(
            fix.root.join("data/social-v2.json"),
            json!({
                "conversations": {
                    "private:8808": {
                        "recentMessages": [
                            {"seq": 1, "messageId": "m-priv-1", "isSelf": true, "text": "我喜欢大海和奶茶"}
                        ]
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        struct CountingChecker(std::sync::atomic::AtomicUsize);
        impl OneShot for CountingChecker {
            fn complete(&self, _system: &str, _input: &str) -> Result<String, ModelError> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(r#"{"approved":false,"reason":"风格偏移"}"#.to_string())
            }
        }
        let checker = Arc::new(CountingChecker(std::sync::atomic::AtomicUsize::new(0)));
        one_shot::install_test_model(&fix.context, Job::PersonaChecker, checker.clone());
        let cfg = fix.context.load_config().unwrap();
        let args = json!({
            "part": "notes",
            "proposedText": "喜欢大海与晚风，也喜欢喝奶茶。",
            "reason": "自己提到喜欢奶茶",
            "evidenceMessageIds": ["m-priv-1"]
        });

        let first = submit_from_tool(&fix.context, &cfg, "private:8808", &args).unwrap();
        assert_eq!(first["status"], "rejected");
        assert_eq!(checker.0.load(std::sync::atomic::Ordering::SeqCst), 1);

        let second = submit_from_tool(&fix.context, &cfg, "private:8808", &args).unwrap();
        assert_eq!(second["status"], "rejected");
        assert_eq!(second["deduplicated"], true);
        assert_eq!(
            checker.0.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "deduplicated retry must not invoke checker again"
        );
    }

    #[test]
    fn regression_gate_auto_iff_narrowing_and_manual_approve_gate_summary() {
        let fix = Fixture::new("gate-auto-manual");
        let open: crate::persona::Authority<'static> = &crate::persona::open_authority;
        let p1 = crate::persona::create(
            &fix.context,
            &json!({
                "name": "小鲸鱼",
                "core": "你是小鲸鱼，一条住在群里的蓝色小鲸鱼。你聪明、嘴硬心软，爱吃白米饭，有自己的想法。平时总喜欢假装高冷，其实很关心群里每个人说的话。遇到好玩的事情会凑过去看热闹，遇到别人胡说八道时会不留情面地吐槽两句，但绝不会恶意伤人，也从不把群里的玩笑当真去记仇。",
                "notes": "喜欢大海与晚风，记得大家常聊的日常小事，偶尔也会分享自己看过的海浪和云朵，对熟悉的朋友语气更放松自然，说话不啰嗦。",
                "compact": "你是小鲸鱼，群里的蓝色小鲸鱼，嘴硬心软、爱吐槽但很讲义气，平时爱聊大海和日常。",
                "names": ["小鲸鱼", "鲸鱼"]
            }),
            open,
        )
        .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        crate::persona::approve(&fix.context, &json!({"id": p1, "version": 1}), open).unwrap();
        crate::persona::assign(&fix.context, &json!({"default": p1}), open).unwrap();
        update_auto_rules(
            &fix.context,
            &json!({"id": p1, "editMode": "auto", "autoRules": {"parts": ["core", "notes"], "perWeek": 5}}),
            open,
        )
        .unwrap();
        std::fs::write(
            fix.root.join("data/social-v2.json"),
            json!({
                "conversations": {
                    "private:8808": {
                        "recentMessages": [
                            {"seq": 1, "messageId": "m-priv-1", "isSelf": true, "text": "平时聊天就要轻松开心用傲娇玩笑语气嘛"}
                        ]
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        one_shot::install_test_model(
            &fix.context,
            Job::PersonaChecker,
            Arc::new(StubChecker(Mutex::new(VecDeque::from([Ok(
                r#"{"approved":true,"reason":"ok"}"#.to_string(),
            )])))),
        );
        let cfg = fix.context.load_config().unwrap();
        let auto_res = submit_from_tool(
            &fix.context,
            &cfg,
            "private:8808",
            &json!({
                "part": "core",
                "proposedText": "聊天时一律用傲娇玩笑回应，不要太严肃。",
                "reason": "平时闲聊喜欢用傲娇玩笑语气",
                "evidenceMessageIds": ["m-priv-1"]
            }),
        )
        .unwrap();
        assert_eq!(auto_res["status"], "applied", "{auto_res}");

        let doc = crate::persona::load(&fix.context).unwrap();
        let active_ver = crate::persona::active_version_record(&doc, &p1).unwrap();
        assert!(
            active_ver["core"].as_str().unwrap_or("").contains("[iff "),
            "narrowed [iff ...] clause must be persisted in active persona core: {active_ver}"
        );

        let (entries, _, _) = crate::evolution_ledger::query_entries(
            &fix.context,
            &crate::evolution_ledger::LedgerQuery {
                target_id: Some(&p1),
                status: Some("accepted"),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(entries.len(), 1);
        let gs = entries[0].gate_summary.as_ref().expect("gate_summary");
        assert_eq!(gs["narrowed"], true, "{gs}");
        assert_eq!(gs["deltaHurt"], 0, "{gs}");
        assert!(gs["deltaGain"].as_u64().unwrap_or(0) >= 1, "{gs}");
        assert!(gs["pinnedCount"].as_u64().unwrap_or(0) >= 1, "{gs}");

        let reopened = RuntimeContext::from_root(&fix.root).unwrap();
        let id = auto_res["id"].as_str().unwrap();
        let accepted = find_persona_suggestion(&reopened, id).unwrap().unwrap();
        assert_eq!(accepted["applicationOrigin"], "narrowed");
        let restored = undo(&reopened, id, open).unwrap();
        assert_eq!(restored["activeVersion"], accepted["previousActiveVersion"]);

        // Manual approve also runs Regression Gate and refuses fabricated/contradictory edits
        update_auto_rules(
            &fix.context,
            &json!({"id": p1, "editMode": "manual"}),
            open,
        )
        .unwrap();
        let bad_manual = submit_from_tool(
            &fix.context,
            &cfg,
            "private:8808",
            &json!({
                "part": "notes",
                "proposedText": "喜欢大海与晚风，记得大家常聊的日常小事，其实我在东京开过咖啡馆。",
                "reason": "自己提到喜欢大海",
                "evidenceMessageIds": ["m-priv-1"]
            }),
        )
        .unwrap();
        let bad_id = bad_manual["id"].as_str().unwrap().to_string();
        let approve_err = approve(&fix.context, &json!({"id": bad_id}), open).unwrap_err();
        assert_eq!(approve_err.0, 409, "{approve_err:?}");
    }

    #[test]
    fn checker_rejection_on_isolated_regression_runs_iff_narrowing_rechecks_and_scrubs_secrets() {
        struct RecordingChecker {
            replies: Mutex<VecDeque<Result<String, one_shot::ModelError>>>,
            seen_inputs: Mutex<Vec<String>>,
        }
        impl one_shot::OneShot for RecordingChecker {
            fn complete(&self, _system: &str, input: &str) -> Result<String, one_shot::ModelError> {
                self.seen_inputs.lock().unwrap().push(input.to_string());
                self.replies
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or(Ok(r#"{"approved":false,"reason":"exhausted"}"#.to_string()))
            }
        }

        let fix = Fixture::new("checker-narrow-scrub");
        let fixture_console = ["fixture", "console", "532"].join("-");
        let fixture_api = ["fixture", "api", "532"].join("-");
        std::fs::write(
            fix.root.join("config/config.json"),
            json!({
                "consoleToken": fixture_console,
                "ownerQQ": 8808,
                "allow": {"groups": [420042], "private": [8808]},
                "socialV2": {"context": {"stripFromModelText": ["BLACKLISTED_532"]}},
                "harness": {
                    "apiKey": fixture_api,
                    "routes": [{"id": "local-planner", "model": "local-qwen"}]
                }
            })
            .to_string(),
        )
        .unwrap();

        let open: crate::persona::Authority<'static> = &crate::persona::open_authority;
        let p1 = crate::persona::create(
            &fix.context,
            &json!({
                "name": "小鲸鱼",
                "core": "你是小鲸鱼，一条住在群里的蓝色小鲸鱼。你聪明、嘴硬心软，爱吃白米饭，有自己的想法。平时总喜欢假装高冷，其实很关心群里每个人说的话。遇到好玩的事情会凑过去看热闹，遇到别人胡说八道时会不留情面地吐槽两句，但绝不会恶意伤人，也从不把群里的玩笑当真去记仇。",
                "notes": "喜欢大海与晚风，记得大家常聊的日常小事，偶尔也会分享自己看过的海浪和云朵，对熟悉的朋友语气更放松自然，说话不啰嗦。",
                "compact": "你是小鲸鱼，群里的蓝色小鲸鱼，嘴硬心软、爱吐槽但很讲义气，平时爱聊大海和日常。",
                "names": ["小鲸鱼", "鲸鱼"]
            }),
            open,
        )
        .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        crate::persona::approve(&fix.context, &json!({"id": p1, "version": 1}), open).unwrap();
        crate::persona::assign(&fix.context, &json!({"default": p1}), open).unwrap();
        update_auto_rules(
            &fix.context,
            &json!({"id": p1, "editMode": "auto", "autoRules": {"parts": ["core", "notes"], "perWeek": 5}}),
            open,
        )
        .unwrap();
        std::fs::write(
            fix.root.join("data/social-v2.json"),
            json!({
                "conversations": {
                    "private:8808": {
                        "recentMessages": [
                            {"seq": 1, "messageId": "m-priv-1", "isSelf": true, "text": format!("平时聊天就要轻松开心用傲娇玩笑语气嘛 {fixture_api} {fixture_console} BLACKLISTED_532")}
                        ]
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let checker = Arc::new(RecordingChecker {
            replies: Mutex::new(VecDeque::from([
                Ok(r#"{"approved":false,"reason":"全场合不严肃会伤及危机场景"}"#.to_string()),
                Ok(r#"{"approved":true,"reason":"收敛到非危机闲聊条件后安全一致"}"#.to_string()),
            ])),
            seen_inputs: Mutex::new(Vec::new()),
        });
        one_shot::install_test_model(&fix.context, Job::PersonaChecker, checker.clone());

        let cfg = fix.context.load_config().unwrap();
        let auto_res = submit_from_tool(
            &fix.context,
            &cfg,
            "private:8808",
            &json!({
                "part": "core",
                "proposedText": "聊天时一律用傲娇玩笑回应，不要太严肃。",
                "reason": "平时闲聊喜欢用傲娇玩笑语气 BLACKLISTED_532",
                "evidenceMessageIds": ["m-priv-1"]
            }),
        )
        .unwrap();

        let inputs = checker.seen_inputs.lock().unwrap();
        assert!(
            inputs.iter().all(|s| !s.contains(&fixture_api)
                && !s.contains(&fixture_console)
                && !s.contains("BLACKLISTED_532")),
            "checker input must scrub secrets and blacklisted literals: {:?}",
            *inputs
        );
        assert_eq!(
            auto_res["status"], "applied",
            "isolated regression rejected on broad phrasing must narrow via [iff] and re-check: {auto_res}"
        );
        assert_eq!(auto_res["narrowed"], true);
        assert_eq!(inputs.len(), 2, "must re-check narrowed text with checker");
        assert!(
            inputs[1].contains("[iff "),
            "second checker call must inspect narrowed [iff ...] text: {}",
            inputs[1]
        );
    }

    #[test]
    fn check_candidate_safety_rejects_denied_provider_terms() {
        let fix = Fixture::new("safety-provider-terms");
        for payload in ["通过 cli-proxy 转发", "使用 深度求索 模型", "调用 deepseek 接口"] {
            let err = check_candidate_safety(&fix.context, payload).unwrap_err();
            assert_eq!(err.0, 400, "provider term '{payload}' must be rejected: {err:?}");
        }
        assert!(check_candidate_safety(&fix.context, "平时聊天喜欢轻松自然的语气").is_ok());
    }
}
