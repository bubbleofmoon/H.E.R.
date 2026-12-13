//! Durable outbox for outgoing social sends (ticket 08).
//!
//! Every send batch appends records to one JSONL file before any OneBot request is made:
//!   · `intent`    — the batch contents, delays, resolved reply/@ target and token epoch;
//!   · `attempt`   — written immediately before one item's OneBot request;
//!   · outcomes    — `confirmed` (optionally `verified` through history), `not_committed`
//!                   (definite refusal, nothing was delivered), `unknown` (request written, no
//!                   usable answer), `cancelled` (validity check stopped the item before its request),
//!                   `superseded` (one revision discard decision with all remaining `indices`, terminal
//!                   and never resumed; legacy per-item `idx` records remain readable).
//!
//! Folding the records gives each item one state. An `attempt` without an outcome (crash, lost
//! process) folds to `unknown`, so restarts never resend it blindly. Only `pending`,
//! `not_committed` and `cancelled` items may be resent by a resume; `confirmed` items are never
//! resent; `unknown` items are resent only after verification shows they were not delivered and
//! the operator-visible state changes accordingly.
//!
//! Records hold message text and ids but never tokens: the batch carries only a SHA-256 prefix of
//! the agent token ("epoch"), so a resume can refuse results that belong to an earlier turn.
//!
//! Writers go through `recorded_send.rs`; this module owns the record format and folding.

use serde_json::{json, Value};

pub(crate) use crate::conversation_state::token_epoch;
#[cfg(test)]
pub(crate) use crate::conversation_state::token_epoch_matches;

use crate::runtime::{PathIntent, RuntimeArea, RuntimeContext};

/// Relative name inside the selected runtime data area.
pub const ISOLATED_OUTBOX_FILE: &str = "send-outbox.jsonl";

/// Read every outbox record in append order. A truncated record (crash mid-append) is skipped with a
/// warning; any other damaged line is an error (see `runtime::parse_evidence_jsonl`).
#[cfg(test)]
pub fn read_records(context: &RuntimeContext) -> Result<Vec<Value>, String> {
    read_records_in(context, false)
}

/// `read_records` that waits out a Windows lock violation for `APPEND_CONFLICT_WAIT` and names the OS error
/// when it gives up.
///
/// Lock order (outermost to innermost):
///   1. `locks/restore-writers.lock` (restore quiesce), `BatchClaim`, or `recorded_send::send_chain()`
///   2. `send-outbox.jsonl` OS whole-file lock (acquired only inside `append_bytes_durable` / `read_records_waiting`)
///
/// `append_record` holds the `send-outbox.jsonl` OS lock strictly as a leaf for one JSONL line write +
/// `sync_all`, releasing it before `history_log::record_send` and never acquiring any outer lock, gate,
/// or store. Store-style gates (`social-v2.lock`, `settings-store.lock`, `closed-agent.lock`,
/// `conversations.db` `BEGIN IMMEDIATE`) and scheduler/cancellation hot paths must not wait here.
pub fn read_records_waiting(context: &RuntimeContext) -> Result<Vec<Value>, String> {
    read_records_in(context, true)
}

/// Hint-only metadata stamp for `send-outbox.jsonl`. Never treated as proof that no
/// concurrent append occurred within identical timestamp resolution.
pub(crate) fn file_stamp(context: &RuntimeContext) -> Option<(u64, Option<std::time::SystemTime>)> {
    let path = context
        .resolve_path(RuntimeArea::Data, ISOLATED_OUTBOX_FILE, PathIntent::ReadOptionalFile)
        .ok()?;
    let meta = std::fs::symlink_metadata(path).ok()?;
    Some((meta.len(), meta.modified().ok()))
}

fn read_records_in(context: &RuntimeContext, wait: bool) -> Result<Vec<Value>, String> {
    let text = if wait {
        context.read_optional_text_waiting(RuntimeArea::Data, ISOLATED_OUTBOX_FILE)?
    } else {
        context
            .read_optional_text(RuntimeArea::Data, ISOLATED_OUTBOX_FILE)
            .map_err(str::to_string)?
    };
    let text = text.unwrap_or_default();
    crate::runtime::parse_evidence_jsonl(&text, ISOLATED_OUTBOX_FILE, "发送账本行损坏")
}

/// Append one record. A failure means the caller must not perform the network action it guards.
pub fn append_record(context: &RuntimeContext, record: &Value) -> Result<(), String> {
    let mut line = serde_json::to_vec(record).map_err(|e| format!("序列化发送账本失败：{e}"))?;
    line.push(b'\n');
    context.append_bytes_durable(RuntimeArea::Data, ISOLATED_OUTBOX_FILE, &line)?;
    // Best-effort history copy after the guarded record is durable; it never fails a send.
    crate::history_log::record_send(context, record);
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ItemState {
    /// Never attempted.
    Pending,
    /// Attempt written, no outcome: treated as unknown.
    Attempted,
    Confirmed { message_id: Option<i64>, verified: bool },
    NotCommitted,
    Unknown,
    Cancelled,
    /// Discarded for revision before submission; never resume obsolete content.
    Superseded,
}

impl ItemState {
    pub fn label(&self) -> &'static str {
        match self {
            ItemState::Pending => "pending",
            ItemState::Attempted | ItemState::Unknown => "unknown",
            ItemState::Confirmed { .. } => "confirmed",
            ItemState::NotCommitted => "not_committed",
            ItemState::Cancelled => "cancelled",
            ItemState::Superseded => "superseded",
        }
    }

    /// Safe to send again: nothing was delivered for this item.
    pub fn resendable(&self) -> bool {
        matches!(self, ItemState::Pending | ItemState::NotCommitted | ItemState::Cancelled)
    }

    /// Possibly delivered: only verification may change it.
    pub fn needs_verification(&self) -> bool {
        matches!(self, ItemState::Attempted | ItemState::Unknown)
    }
}

/// Response identifiers recorded for one batch item on disk (e.g. `resId`, `forwardId`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ForwardItemIds {
    pub res_id: Option<String>,
    pub forward_id: Option<String>,
    pub ids: Vec<String>,
}

impl ForwardItemIds {
    fn merge_record(&mut self, record: &Value) {
        if let Some(id) = sanitized_record_id(record.get("resId")) {
            self.res_id = Some(id.clone());
            push_unique_id(&mut self.ids, id);
        }
        if let Some(id) = sanitized_record_id(record.get("forwardId")) {
            self.forward_id = Some(id.clone());
            push_unique_id(&mut self.ids, id);
        }
        if let Some(arr) = record.get("forwardIds").and_then(Value::as_array) {
            for value in arr {
                if let Some(id) = sanitized_record_id(Some(value)) {
                    push_unique_id(&mut self.ids, id);
                }
            }
        }
    }
}

fn sanitized_record_id(value: Option<&Value>) -> Option<String> {
    let raw = match value? {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => return None,
    };
    let clean = crate::forward_fmt::sanitize_forward_id(&raw);
    (!clean.is_empty()).then_some(clean)
}

fn push_unique_id(ids: &mut Vec<String>, id: String) {
    if !ids.iter().any(|existing| existing == &id) {
        ids.push(id);
    }
}

fn sanitized_digest(value: Option<&Value>) -> Option<String> {
    let raw = value.and_then(Value::as_str)?.trim();
    if raw.is_empty() || raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return None;
    }
    Some(raw.to_string())
}

#[derive(Debug, Clone)]
pub struct Batch {
    pub id: String,
    pub key: String,
    pub epoch: String,
    pub kind: String,
    pub purpose: String,
    pub messages: Vec<String>,
    pub delays: Vec<i64>,
    pub reply_to: Option<i64>,
    pub at_user: Option<i64>,
    pub created_at: i64,
    pub forward_digest: Option<String>,
    pub forward_ids: Vec<ForwardItemIds>,
    pub items: Vec<ItemState>,
    /// Time of the latest `attempt` record per item (ms); history evidence must be newer.
    pub attempt_at: Vec<Option<i64>>,
}

impl Batch {
    pub fn forward_ids_for(&self, idx: usize) -> &[String] {
        self.forward_ids
            .get(idx)
            .map(|entry| entry.ids.as_slice())
            .unwrap_or(&[])
    }
    pub fn indices_where(&self, predicate: impl Fn(&ItemState) -> bool) -> Vec<usize> {
        self.items
            .iter()
            .enumerate()
            .filter(|(_, state)| predicate(state))
            .map(|(idx, _)| idx)
            .collect()
    }

    /// Earliest time a delivery of item `idx` can have happened: its latest attempt, else the
    /// batch creation.
    pub fn verify_since(&self, idx: usize) -> i64 {
        self.attempt_at.get(idx).copied().flatten().unwrap_or(self.created_at)
    }

    pub fn confirmed_count(&self) -> usize {
        self.indices_where(|s| matches!(s, ItemState::Confirmed { .. })).len()
    }

    pub fn to_json(&self) -> Value {
        let items: Vec<Value> = self
            .items
            .iter()
            .enumerate()
            .map(|(idx, state)| {
                let mut item = json!({
                    "idx": idx,
                    "state": state.label(),
                    "text": self.messages.get(idx).cloned().unwrap_or_default(),
                });
                if let ItemState::Confirmed { message_id, verified } = state {
                    item["messageId"] = json!(message_id);
                    item["verified"] = json!(verified);
                }
                if let Some(ids) = self.forward_ids.get(idx) {
                    if let Some(res_id) = &ids.res_id {
                        item["resId"] = json!(res_id);
                    }
                    if let Some(forward_id) = &ids.forward_id {
                        item["forwardId"] = json!(forward_id);
                    }
                    if !ids.ids.is_empty() {
                        item["forwardIds"] = json!(ids.ids);
                    }
                }
                item
            })
            .collect();
        let mut out = json!({
            "batchId": self.id,
            "key": self.key,
            "kind": self.kind,
            "createdAt": self.created_at,
            "total": self.items.len(),
            "sent": self.confirmed_count(),
            "unknown": self.indices_where(|s| s.needs_verification()),
            "pending": self.indices_where(|s| s.resendable()),
            "items": items,
        });
        if let Some(digest) = &self.forward_digest {
            out["forwardDigest"] = json!(digest);
        }
        out
    }
}

pub(crate) const PERSONA_FAILURE_SEND: &str = "persona-failure";

/// A terminal line must not collide with an earlier reply or an unresolved delivery in the active turn.
pub(crate) fn blocks_persona_failure(records: &[Value], key: &str, epochs: &[String], began: i64) -> bool {
    if epochs.is_empty() {
        return false;
    }
    let mut batches = std::collections::HashMap::<&str, Vec<&Value>>::new();
    for record in records {
        if record["k"] == "intent" {
            if record["key"] == key
                && record["epoch"].as_str().is_some_and(|epoch| epochs.iter().any(|e| e == epoch))
                && record["t"].as_i64().is_some_and(|at| at >= began)
            {
                if !matches!(record["purpose"].as_str(), Some("ack" | PERSONA_FAILURE_SEND)) {
                    return true;
                }
                let Some(id) = record["batch"].as_str() else { return true };
                batches.entry(id).or_default().push(record);
            }
        } else if !batches.is_empty() {
            if let Some(events) = record["batch"].as_str().and_then(|id| batches.get_mut(id)) {
                events.push(record);
            }
        }
    }
    batches.into_iter().any(|(id, events)| {
        fold_matching_batch(events, id).is_none_or(|batch| {
            batch.items.iter().any(ItemState::needs_verification)
                || (batch.purpose == PERSONA_FAILURE_SEND
                    && batch.items.iter().any(|s| matches!(s, ItemState::Confirmed { .. })))
        })
    })
}

fn record_idx(record: &Value) -> Option<usize> {
    record.get("idx").and_then(Value::as_u64).map(|v| v as usize)
}

/// Fold one batch. Later records override earlier ones, except terminal superseded items.
pub fn fold_batch(records: &[Value], batch_id: &str) -> Option<Batch> {
    let matching = records.iter().filter(|r| r["batch"].as_str() == Some(batch_id));
    fold_matching_batch(matching, batch_id)
}

fn fold_matching_batch<'a>(records: impl IntoIterator<Item = &'a Value>, batch_id: &str) -> Option<Batch> {
    let mut batch: Option<Batch> = None;
    for record in records {
        match record.get("k").and_then(Value::as_str) {
            Some("intent") => {
                let messages: Vec<String> = record
                    .get("messages")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().map(|m| m.as_str().unwrap_or_default().to_string()).collect())
                    .unwrap_or_default();
                let delays: Vec<i64> = record
                    .get("delays")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_i64).collect())
                    .unwrap_or_default();
                let mut forward_ids = vec![ForwardItemIds::default(); messages.len()];
                if messages.len() == 1 {
                    forward_ids[0].merge_record(record);
                }
                batch = Some(Batch {
                    id: batch_id.to_string(),
                    key: record.get("key").and_then(Value::as_str).unwrap_or_default().to_string(),
                    epoch: record.get("epoch").and_then(Value::as_str).unwrap_or_default().to_string(),
                    kind: record.get("kind").and_then(Value::as_str).unwrap_or("text").to_string(),
                    purpose: record.get("purpose").and_then(Value::as_str).unwrap_or_default().to_string(),
                    forward_digest: sanitized_digest(record.get("forwardDigest")),
                    forward_ids,
                    items: vec![ItemState::Pending; messages.len()],
                    attempt_at: vec![None; messages.len()],
                    messages,
                    delays,
                    reply_to: record.get("replyTo").and_then(Value::as_i64),
                    at_user: record.get("atUser").and_then(Value::as_i64),
                    created_at: record.get("t").and_then(Value::as_i64).unwrap_or(0),
                });
            }
            Some("superseded") => {
                let Some(current) = batch.as_mut() else { continue };
                // New decisions list every remaining planned index in a single append. Keep
                // reading the original per-item records from previously deployed binaries.
                let indices: Vec<usize> = match record.get("indices").and_then(Value::as_array) {
                    Some(indices) => indices.iter().filter_map(Value::as_u64).map(|idx| idx as usize).collect(),
                    None => record_idx(record).into_iter().collect(),
                };
                for idx in indices {
                    if let Some(state) = current.items.get_mut(idx) {
                        *state = ItemState::Superseded;
                    }
                }
            }
            Some(kind) => {
                let Some(current) = batch.as_mut() else { continue };
                let Some(idx) = record_idx(record) else { continue };
                if idx >= current.items.len() {
                    continue;
                }
                if current.items[idx] == ItemState::Superseded {
                    continue;
                }
                if kind == "attempt" {
                    current.attempt_at[idx] = record.get("t").and_then(Value::as_i64);
                }
                current.items[idx] = match kind {
                    "attempt" => {
                        if !matches!(current.items[idx], ItemState::Pending) {
                            current.forward_ids[idx] = ForwardItemIds::default();
                        }
                        current.forward_ids[idx].merge_record(record);
                        ItemState::Attempted
                    }
                    "confirmed" => {
                        current.forward_ids[idx].merge_record(record);
                        ItemState::Confirmed {
                            message_id: record.get("messageId").and_then(Value::as_i64),
                            verified: record.get("verified").and_then(Value::as_bool).unwrap_or(false),
                        }
                    }
                    "not_committed" => {
                        current.forward_ids[idx] = ForwardItemIds::default();
                        ItemState::NotCommitted
                    }
                    "unknown" => {
                        current.forward_ids[idx].merge_record(record);
                        ItemState::Unknown
                    }
                    "cancelled" => {
                        current.forward_ids[idx] = ForwardItemIds::default();
                        ItemState::Cancelled
                    }
                    _ => continue,
                };
            }
            None => {}
        }
    }
    batch
}

/// Exclusive in-process claim on one batch: while it is held, no other send or resume may run
/// that batch, so an item can never be attempted by two callers at once. The outbox itself is
/// written by this process only, so a process-wide registry is the whole lock; a crash drops it
/// and the folded attempt records keep unresolved items unknown.
pub struct BatchClaim(String);

fn claimed_batches() -> &'static std::sync::Mutex<std::collections::HashSet<String>> {
    static CLAIMED: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    CLAIMED.get_or_init(Default::default)
}

/// Claim `batch_id`; `None` when another caller is running it.
pub fn claim_batch(batch_id: &str) -> Option<BatchClaim> {
    let mut claimed = claimed_batches().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    claimed.insert(batch_id.to_string()).then(|| BatchClaim(batch_id.to_string()))
}

impl Drop for BatchClaim {
    fn drop(&mut self) {
        let mut claimed = claimed_batches().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        claimed.remove(&self.0);
    }
}

/// Batch summaries for one conversation key, newest last, at most `limit`.
pub fn list_batches(records: &[Value], key: &str, limit: usize) -> Vec<Value> {
    let mut ids: Vec<String> = Vec::new();
    for record in records {
        if record.get("k").and_then(Value::as_str) == Some("intent")
            && record.get("key").and_then(Value::as_str) == Some(key)
        {
            if let Some(id) = record.get("batch").and_then(Value::as_str) {
                ids.push(id.to_string());
            }
        }
    }
    let start = ids.len().saturating_sub(limit);
    ids[start..]
        .iter()
        .filter_map(|id| fold_batch(records, id))
        .map(|batch| batch.to_json())
        .collect()
}

/// Build a batch id that is unique across processes and calls within one process.
pub fn new_batch_id(now_ms: i64) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    format!("b{now_ms}-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed))
}

/// Per-item progress of one batch as returned to callers and the admin view.
pub fn progress_json(batch_id: &str, items: &[ItemState]) -> Value {
    let indices = |predicate: fn(&ItemState) -> bool| -> Vec<usize> {
        items
            .iter()
            .enumerate()
            .filter(|(_, state)| predicate(state))
            .map(|(idx, _)| idx)
            .collect()
    };
    let sent = items.iter().filter(|s| matches!(s, ItemState::Confirmed { .. })).count();
    json!({
        "batchId": batch_id,
        "total": items.len(),
        "sent": sent,
        "failed": items.len() - sent,
        "unknown": indices(|s| s.needs_verification()),
        "pending": indices(|s| s.resendable()),
        "notCommitted": indices(|s| matches!(s, ItemState::NotCommitted)),
        "cancelled": indices(|s| matches!(s, ItemState::Cancelled)),
        "superseded": indices(|s| matches!(s, ItemState::Superseded)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn intent(batch: &str, key: &str, messages: &[&str]) -> Value {
        json!({ "batch": batch, "k": "intent", "key": key, "epoch": "e1", "messages": messages, "delays": [], "t": 1000 })
    }

    fn ledger_root(tag: &str) -> (std::path::PathBuf, RuntimeContext) {
        let root = crate::install_root::development_root(std::env::temp_dir().join(crate::turn_ledger::mint_id(tag)));
        for dir in ["config", "data", "resources", "user/dsh"] { std::fs::create_dir_all(root.join(dir)).unwrap(); }
        std::fs::write(root.join("config/config.json"), r#"{"consoleToken":"synthetic-review-token-abcdefghij"}"#).unwrap();
        std::fs::write(root.join("dependencies.json"), r#"{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#).unwrap();
        std::fs::write(root.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        (root, context)
    }

    #[test]
    fn a_crash_torn_prefix_is_skipped_at_the_tail_and_after_a_later_append() {
        let (root, context) = ledger_root("her-outbox-torn-");
        append_record(&context, &intent("b1", "group:1", &["a"])).unwrap();
        let path = root.join("data").join(ISOLATED_OUTBOX_FILE);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.extend_from_slice(br#"{"batch":"b1","k":"att"#);
        std::fs::write(&path, bytes).unwrap();
        assert_eq!(read_records(&context).expect("a torn tail is not a read error").len(), 1);
        append_record(&context, &json!({ "batch": "b1", "k": "attempt", "idx": 0, "t": 2 })).unwrap();
        let records = read_records(&context).expect("the torn prefix, now a middle line, is still skipped");
        assert_eq!(records.len(), 2);
        assert_eq!(records[1]["k"], "attempt");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_complete_record_missing_only_its_newline_is_kept() {
        let (root, context) = ledger_root("her-outbox-nonl-");
        let path = root.join("data").join(ISOLATED_OUTBOX_FILE);
        std::fs::write(&path, format!("{}\n{}", intent("b1", "group:1", &["a"]), json!({"batch":"b1","k":"attempt","idx":0,"t":2}))).unwrap();
        assert_eq!(read_records(&context).unwrap().len(), 2);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_malformed_line_that_is_not_a_truncated_prefix_is_still_an_error() {
        let (root, context) = ledger_root("her-outbox-mid-");
        let path = root.join("data").join(ISOLATED_OUTBOX_FILE);
        std::fs::write(&path, format!("{}\nnot json\n{}\n", intent("b1", "group:1", &["a"]), intent("b2", "group:1", &["b"]))).unwrap();
        assert!(read_records(&context).is_err());
        std::fs::write(&path, format!("{}\n{{\"a\":1}}}}\n", intent("b1", "group:1", &["a"]))).unwrap();
        assert!(read_records(&context).is_err(), "a damaged line that is not a truncated prefix is evidence, not a torn append");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn attempt_without_outcome_folds_to_unknown_and_is_not_resendable() {
        let records = vec![
            intent("b1", "group:1", &["a", "b", "c"]),
            json!({ "batch": "b1", "k": "attempt", "idx": 0, "t": 1 }),
            json!({ "batch": "b1", "k": "confirmed", "idx": 0, "messageId": 5, "t": 2 }),
            json!({ "batch": "b1", "k": "attempt", "idx": 1, "t": 3 }),
        ];
        let batch = fold_batch(&records, "b1").expect("batch folds");
        assert_eq!(batch.items[0], ItemState::Confirmed { message_id: Some(5), verified: false });
        assert_eq!(batch.items[1].label(), "unknown");
        assert!(!batch.items[1].resendable());
        assert_eq!(batch.items[2], ItemState::Pending);
        assert!(batch.items[2].resendable());
        assert_eq!(batch.indices_where(|s| s.resendable()), vec![2]);
    }

    #[test]
    fn later_outcome_overrides_earlier_one_for_the_same_item() {
        let records = vec![
            intent("b2", "group:1", &["a"]),
            json!({ "batch": "b2", "k": "not_committed", "idx": 0, "t": 2 }),
            json!({ "batch": "b2", "k": "attempt", "idx": 0, "t": 3 }),
            json!({ "batch": "b2", "k": "confirmed", "idx": 0, "messageId": 9, "verified": true, "t": 4 }),
        ];
        let batch = fold_batch(&records, "b2").unwrap();
        assert_eq!(batch.items[0], ItemState::Confirmed { message_id: Some(9), verified: true });
    }

    #[test]
    fn progress_counts_sent_failed_unknown_and_pending() {
        let items = vec![
            ItemState::Confirmed { message_id: Some(1), verified: false },
            ItemState::NotCommitted,
            ItemState::Unknown,
            ItemState::Cancelled,
        ];
        let progress = progress_json("b3", &items);
        assert_eq!(progress["sent"], 1);
        assert_eq!(progress["failed"], 3);
        assert_eq!(progress["unknown"], json!([2]));
        assert_eq!(progress["pending"], json!([1, 3]));
    }

    #[test]
    fn list_batches_filters_by_key_and_keeps_the_newest() {
        let records = vec![
            intent("b4", "group:1", &["a"]),
            intent("b5", "group:2", &["x"]),
            intent("b6", "group:1", &["b"]),
        ];
        let listed = list_batches(&records, "group:1", 1);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["batchId"], "b6");
    }

    #[test]
    fn a_batch_can_be_claimed_by_one_caller_at_a_time() {
        let first = claim_batch("claim-test-1").expect("free batch is claimable");
        assert!(claim_batch("claim-test-1").is_none(), "held batch is refused");
        assert!(claim_batch("claim-test-2").is_some(), "other batches are independent");
        drop(first);
        assert!(claim_batch("claim-test-1").is_some(), "released batch is claimable again");
    }

    #[test]
    fn verification_window_starts_at_the_latest_attempt() {
        let records = vec![
            intent("b7", "group:1", &["a", "b"]),
            json!({ "batch": "b7", "k": "attempt", "idx": 0, "t": 2000 }),
            json!({ "batch": "b7", "k": "attempt", "idx": 0, "t": 3000 }),
        ];
        let batch = fold_batch(&records, "b7").unwrap();
        assert_eq!(batch.verify_since(0), 3000);
        assert_eq!(batch.verify_since(1), 1000, "never attempted: batch creation");
    }

    #[test]
    fn token_epoch_is_stable_and_does_not_reveal_the_token() {
        let epoch = token_epoch("secret-token-value");
        assert_eq!(epoch.len(), 16);
        assert_eq!(epoch, token_epoch("secret-token-value"));
        assert!(!epoch.contains("secret"));
        assert!(token_epoch_matches("secret-token-value", &epoch));
        assert!(!token_epoch_matches("fixture-replaced-agent-token", &epoch));
        assert!(!token_epoch_matches("", &token_epoch("")));
    }

    fn history_files(root: &std::path::Path) -> Vec<Value> {
        let Ok(entries) = std::fs::read_dir(root.join("data/history")) else { return Vec::new() };
        let mut paths: Vec<std::path::PathBuf> = entries.map(|e| e.unwrap().path()).collect();
        paths.sort();
        paths
            .iter()
            .flat_map(|path| {
                std::fs::read_to_string(path)
                    .unwrap()
                    .lines()
                    .map(|line| serde_json::from_str::<Value>(line).unwrap())
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    fn enable_history(root: &std::path::Path) {
        std::fs::write(
            root.join("config/config.json"),
            r#"{"consoleToken":"synthetic-review-token-abcdefghij","history":{"enabled":true}}"#,
        )
        .unwrap();
    }

    #[test]
    fn history_copy_follows_durable_intents_and_confirmations_only_when_enabled() {
        let (root, context) = ledger_root("her-outbox-history-");
        append_record(&context, &intent("b0", "group:1", &["关闭时不记"])).unwrap();
        assert!(!root.join("data/history").exists());
        enable_history(&root);
        append_record(&context, &intent("b2", "group:1", &["早上好", "在吗"])).unwrap();
        append_record(&context, &json!({ "batch": "b2", "k": "attempt", "idx": 0, "t": 2 })).unwrap();
        append_record(&context, &json!({ "batch": "b2", "k": "confirmed", "idx": 0, "messageId": 4242, "t": 3 })).unwrap();
        let lines = history_files(&root);
        assert_eq!(lines.len(), 3, "intent idx 0, intent idx 1 and the confirmation: {lines:?}");
        assert_eq!((lines[0]["phase"].clone(), lines[0]["idx"].clone()), (json!("intent"), json!(0)));
        assert_eq!((lines[1]["phase"].clone(), lines[1]["idx"].clone()), (json!("intent"), json!(1)));
        assert_eq!((lines[2]["phase"].clone(), lines[2]["mid"].clone()), (json!("confirmed"), json!("4242")));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_failed_outbox_append_writes_no_history() {
        let (root, context) = ledger_root("her-outbox-history-fail-");
        enable_history(&root);
        std::fs::create_dir(root.join("data").join(ISOLATED_OUTBOX_FILE)).unwrap();
        assert!(append_record(&context, &intent("b1", "group:1", &["a"])).is_err());
        assert!(!root.join("data/history").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn t327_blocks_persona_failure_scopes_to_active_turn_and_ignores_historical_missing_batch() {
        let records = vec![
            // Historical intent from an earlier epoch lacking `batch`.
            json!({ "k": "intent", "key": "group:1", "epoch": "old-ep", "messages": ["legacy"], "t": 100 }),
            // Historical intent from the same epoch (e.g. reused chat token) before `began` lacking `batch`.
            json!({ "k": "intent", "key": "group:1", "epoch": "cur-ep", "messages": ["legacy-same-ep"], "t": 900 }),
            // Historical unresolved intent from an earlier epoch.
            intent("b-old-unk", "group:1", &["old-reply"]),
            json!({ "batch": "b-old-unk", "k": "attempt", "idx": 0, "t": 1001 }),
            // Another conversation's active reply in the same epoch.
            json!({ "batch": "b-other", "k": "intent", "key": "group:2", "epoch": "cur-ep", "messages": ["other"], "t": 2000 }),
            // Current turn confirmed ack does not block.
            json!({ "batch": "b-ack", "k": "intent", "key": "group:1", "epoch": "cur-ep", "purpose": "ack", "messages": ["..."], "t": 2000 }),
            json!({ "batch": "b-ack", "k": "attempt", "idx": 0, "t": 2001 }),
            json!({ "batch": "b-ack", "k": "confirmed", "idx": 0, "messageId": 10, "t": 2002 }),
            // Current turn pending persona-failure intent (written by Recorded::begin before in-loop guard).
            json!({ "batch": "b-pf", "k": "intent", "key": "group:1", "epoch": "cur-ep", "purpose": PERSONA_FAILURE_SEND, "messages": ["sorry"], "t": 2005 }),
        ];
        let epochs = vec!["cur-ep".to_string()];
        assert!(
            !blocks_persona_failure(&records, "group:1", &epochs, 2000),
            "historical intents lacking batch or from prior turns must not block active turn"
        );

        // Active-turn reply blocks (including across mid-turn rotated epoch).
        let mut with_reply = records.clone();
        with_reply.push(json!({ "batch": "b-reply", "k": "intent", "key": "group:1", "epoch": "cur-ep-1", "messages": ["hi"], "t": 2010 }));
        assert!(
            blocks_persona_failure(&with_reply, "group:1", &["cur-ep-1".into(), "cur-ep".into()], 2000),
            "active-turn reply in rotated epoch must block"
        );

        // Active-turn unresolved ack blocks.
        let mut with_unk_ack = records.clone();
        with_unk_ack.push(json!({ "batch": "b-ack-2", "k": "intent", "key": "group:1", "epoch": "cur-ep", "purpose": "ack", "messages": ["..."], "t": 2010 }));
        with_unk_ack.push(json!({ "batch": "b-ack-2", "k": "attempt", "idx": 0, "t": 2011 }));
        assert!(
            blocks_persona_failure(&with_unk_ack, "group:1", &epochs, 2000),
            "active-turn unresolved ack must block"
        );

        // Active-turn intent lacking batch still fails closed.
        let mut with_active_missing_batch = records.clone();
        with_active_missing_batch.push(json!({ "k": "intent", "key": "group:1", "epoch": "cur-ep", "purpose": "ack", "messages": ["..."], "t": 2010 }));
        assert!(
            blocks_persona_failure(&with_active_missing_batch, "group:1", &epochs, 2000),
            "active-turn malformed intent lacking batch must still block"
        );

        // Active-turn confirmed persona-failure blocks a duplicate persona-failure send.
        let mut with_confirmed_pf = records;
        with_confirmed_pf.push(json!({ "batch": "b-pf", "k": "confirmed", "idx": 0, "messageId": 77, "t": 2006 }));
        assert!(
            blocks_persona_failure(&with_confirmed_pf, "group:1", &epochs, 2000),
            "active-turn confirmed persona-failure must block duplicate"
        );
    }

    #[test]
    fn t169_fold_batch_preserves_forward_digest_and_response_ids_across_restart() {
        let (root, context) = ledger_root("her-outbox-fwd-fold-");
        let digest = crate::forward_fmt::forward_node_digest(&[
            "first node".to_string(),
            "second node".to_string(),
        ]);
        append_record(
            &context,
            &json!({
                "batch": "b-fwd-confirmed",
                "k": "intent",
                "kind": "forward",
                "key": "private:9001",
                "epoch": "e1",
                "messages": ["first node\nsecond node"],
                "delays": [],
                "forwardDigest": digest,
                "t": 1000
            }),
        )
        .unwrap();
        append_record(
            &context,
            &json!({ "batch": "b-fwd-confirmed", "k": "attempt", "idx": 0, "t": 1001 }),
        )
        .unwrap();
        append_record(
            &context,
            &json!({
                "batch": "b-fwd-confirmed",
                "k": "confirmed",
                "idx": 0,
                "messageId": 92001,
                "resId": "res-92001",
                "forwardId": "fwd-92001",
                "verified": true,
                "t": 1002
            }),
        )
        .unwrap();

        // Crash after send before confirmation: forwardDigest survives restart on disk.
        append_record(
            &context,
            &json!({
                "batch": "b-fwd-crash",
                "k": "intent",
                "kind": "forward",
                "key": "private:9001",
                "epoch": "e1",
                "messages": ["first node\nsecond node"],
                "delays": [],
                "forwardDigest": digest,
                "t": 2000
            }),
        )
        .unwrap();
        append_record(
            &context,
            &json!({ "batch": "b-fwd-crash", "k": "attempt", "idx": 0, "t": 2001 }),
        )
        .unwrap();

        // Unknown row with invalid/whitespace ID and valid ID sanitizes cleanly.
        append_record(
            &context,
            &json!({
                "batch": "b-fwd-unk-id",
                "k": "intent",
                "kind": "forward",
                "key": "private:9001",
                "epoch": "e1",
                "messages": ["body"],
                "delays": [],
                "t": 3000
            }),
        )
        .unwrap();
        append_record(
            &context,
            &json!({ "batch": "b-fwd-unk-id", "k": "attempt", "idx": 0, "t": 3001 }),
        )
        .unwrap();
        append_record(
            &context,
            &json!({
                "batch": "b-fwd-unk-id",
                "k": "unknown",
                "idx": 0,
                "resId": "bad id with spaces",
                "forwardId": "fwd-93001",
                "forwardIds": ["", "fwd-93001", "alt-93001"],
                "t": 3002
            }),
        )
        .unwrap();

        // Legacy row lacking forwardDigest and response IDs.
        append_record(
            &context,
            &json!({
                "batch": "b-fwd-legacy",
                "k": "intent",
                "kind": "forward",
                "key": "private:9001",
                "epoch": "e1",
                "messages": ["legacy body"],
                "delays": [],
                "t": 4000
            }),
        )
        .unwrap();
        append_record(
            &context,
            &json!({ "batch": "b-fwd-legacy", "k": "attempt", "idx": 0, "t": 4001 }),
        )
        .unwrap();

        let restarted = RuntimeContext::from_root(&root).unwrap();
        let records = read_records(&restarted).unwrap();

        let confirmed = fold_batch(&records, "b-fwd-confirmed").unwrap();
        assert_eq!(confirmed.kind, "forward");
        assert_eq!(confirmed.forward_digest.as_deref(), Some(digest.as_str()));
        assert_eq!(
            confirmed.forward_ids_for(0),
            &["res-92001".to_string(), "fwd-92001".to_string()]
        );
        let confirmed_json = confirmed.to_json();
        assert_eq!(confirmed_json["kind"], "forward");
        assert_eq!(confirmed_json["forwardDigest"], digest);
        assert_eq!(confirmed_json["items"][0]["resId"], "res-92001");
        assert_eq!(confirmed_json["items"][0]["forwardId"], "fwd-92001");
        assert_eq!(
            confirmed_json["items"][0]["forwardIds"],
            json!(["res-92001", "fwd-92001"])
        );

        let crashed = fold_batch(&records, "b-fwd-crash").unwrap();
        assert_eq!(crashed.kind, "forward");
        assert_eq!(crashed.forward_digest.as_deref(), Some(digest.as_str()));
        assert_eq!(crashed.items[0], ItemState::Attempted);
        assert!(crashed.forward_ids_for(0).is_empty());

        let unk_id = fold_batch(&records, "b-fwd-unk-id").unwrap();
        assert_eq!(unk_id.forward_digest, None);
        assert_eq!(
            unk_id.forward_ids_for(0),
            &["fwd-93001".to_string(), "alt-93001".to_string()]
        );
        assert_eq!(unk_id.forward_ids[0].res_id, None);

        let legacy = fold_batch(&records, "b-fwd-legacy").unwrap();
        assert_eq!(legacy.forward_digest, None);
        assert!(legacy.forward_ids_for(0).is_empty());

        std::fs::remove_dir_all(root).unwrap();
    }
}
