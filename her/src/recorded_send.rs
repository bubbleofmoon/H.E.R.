//! The recorded send (issue #70): the one owner of the send outbox protocol.
//!
//! Every chat, tool, voice and sticker send goes through here:
//!   · `send_chain` — the process-wide send order (JS `sendChain`); callers hold it from their
//!     last validity check through the gateway answer and the unknown-outcome check; async
//!     callers wait for it through `off_worker` (issue #82);
//!   · `Recorded::begin` / `resume` — claim the batch (one runner per batch) and, for a new
//!     batch, durably record its intent before any request;
//!   · `attempt`, `cancelled`, `superseded` — the records around one item's request;
//!   · `settle` — the item's outcome. An unknown outcome is recorded, then checked against the
//!     gateway history; only evidence there turns it into a verified confirmation. Nothing here
//!     sends again: an unknown item stays unknown until history proves it.
//!
//! Record format and folding stay in `send_outbox.rs`; reply classification stays in
//! `onebot::classify_send_reply`.

use std::sync::{Mutex, MutexGuard};

use serde_json::{json, Map, Value};

use crate::harness::store::verbatim;
use crate::onebot::{OneBot, SendError};
use crate::runtime::RuntimeContext;
use crate::send_outbox::{
    append_record, claim_batch, new_batch_id, read_records_waiting, BatchClaim, ItemState,
};
#[cfg(test)]
use crate::send_outbox::read_records;

/// Refusal for a batch another caller is running.
pub const BATCH_BUSY: &str = "该批次正在进行中，请稍后再试";

static SEND_CHAIN: Mutex<()> = Mutex::new(());

/// The process-wide send order. Poisoning cannot corrupt it: it guards no data.
pub fn send_chain() -> MutexGuard<'static, ()> {
    SEND_CHAIN
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Take transport authority after the send chain and durable attempt. No social
/// write or outbox append may run under this guard. A rejected guard means no
/// request started. Once transmission begins, preserve its transport classification.
/// The caller reads the response and checks history after authority is released.
pub(crate) fn guarded_submission(
    context: &RuntimeContext,
    check: impl FnOnce() -> Result<(), (u16, String)>,
    transmit: impl FnOnce() -> Result<crate::onebot::PendingResponse, SendError>,
) -> Result<Result<crate::onebot::PendingResponse, SendError>, (u16, String)> {
    let _authority = context.authority_gate()
        .map_err(|_| (503, "selected runtime authority is busy".to_string()))?;
    check()?;
    Ok(transmit())
}

/// Run a send that may wait for the chain (and then on the gateway) without holding a tokio
/// worker (issue #82). On a multi-thread runtime the worker first hands its other tasks to
/// another thread (`block_in_place`), so ingress keeps running while the send waits. On a plain
/// thread, a blocking-pool thread or a current-thread runtime (where `block_in_place` panics)
/// it runs inline. The chain itself, and so the send order, is unchanged.
pub fn off_worker<R>(f: impl FnOnce() -> R) -> R {
    use tokio::runtime::{Handle, RuntimeFlavor};
    match Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(f)
        }
        _ => f(),
    }
}

/// A OneBot message id, sent as a number or a numeric string.
pub fn message_id(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// What proves delivery of an unknown item: our own message after the attempt with this text
/// (compared in canonical face form), with a typed non-forward segment (`record`, `image`), or
/// a forward message correlated by gateway forward/res ID or verified `get_forward_msg` node digest.
#[derive(Clone, Copy, Debug)]
pub enum Proof<'a> {
    Text(&'a str),
    LiteralText(&'a str),
    Segment(&'static str),
    Forward {
        digest: &'a str,
        forward_ids: &'a [&'a str],
    },
}

/// The conversation whose recent history is searched.
pub struct History<'a> {
    pub ob: &'a OneBot,
    /// `group` or `private`.
    pub kind: &'a str,
    pub id_s: &'a str,
}

#[derive(Debug)]
pub enum BeginError {
    /// Another caller holds this batch.
    Busy,
    /// The intent could not be recorded; nothing may be sent.
    Intent(String),
    /// The group is muted (#46); the text is the model-facing refusal.
    Muted(String),
}

/// One item's settled outcome.
#[derive(Debug)]
pub struct Settled {
    pub state: ItemState,
    /// Gateway failure detail of a not-committed or unknown request, kept when history later
    /// proves delivery.
    pub error: Option<String>,
    /// The first outcome record that could not be appended.
    pub record_error: Option<String>,
    /// Gateway reply of a request it confirmed itself.
    pub data: Option<Value>,
}

static RETRY_HISTORY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Take this signal *before* reading the outbox so a concurrent failure cannot be lost.
pub(crate) fn history_pending() -> bool {
    RETRY_HISTORY.swap(false, std::sync::atomic::Ordering::AcqRel)
}

pub(crate) fn mark_history_pending() {
    RETRY_HISTORY.store(true, std::sync::atomic::Ordering::Release);
}

pub(crate) fn recover_history(context: &RuntimeContext, records: &[Value]) -> Result<(), String> {
    if !records
        .iter()
        .any(|r| r["k"] == "confirmed" && r["historyEpoch"].as_str().is_some())
    {
        return Ok(());
    }
    let receipts = verbatim::Receipts::open_waiting(context)?;
    let mut intents = std::collections::HashMap::new();
    for record in records {
        let Some(batch) = record["batch"].as_str() else {
            continue;
        };
        if record["k"] == "intent" {
            intents.insert(batch, record);
            continue;
        }
        if record["k"] != "confirmed" {
            continue;
        }
        // Pre-v4 outbox evidence remains evidence. It cannot backfill old chat.
        let Some(epoch) = record["historyEpoch"].as_str() else {
            continue;
        };
        let intent = intents.get(batch).ok_or("missing confirmed reply intent")?;
        if !is_companion_purpose(intent) {
            continue;
        }
        let key = intent["key"]
            .as_str()
            .filter(|k| !k.is_empty())
            .ok_or("missing confirmed conversation")?;
        let _ = intent["messages"]
            .as_array()
            .ok_or("missing confirmed reply messages")?;
        if intent["historyEpoch"].as_str().unwrap_or_default() != epoch {
            return Err("confirmed reply scope mismatch".into());
        }
        let idx = record["idx"]
            .as_u64()
            .and_then(|i| usize::try_from(i).ok())
            .ok_or("invalid reply index")?;
        let id = message_id(record.get("messageId"));
        if receipts.needs_reply(key, epoch, &format!("out:{batch}:{idx}"), id)? {
            let at = record["t"].as_i64().ok_or("invalid reply time")?;
            publish_reply(context, intent, idx, at, id, epoch)?;
        }
    }
    Ok(())
}

fn is_companion_purpose(intent: &Value) -> bool {
    matches!(
        intent["purpose"].as_str(),
        Some("reply" | "approved-group" | crate::send_outbox::PERSONA_FAILURE_SEND)
    )
}

fn companion_reply(intent: &Value) -> bool {
    is_companion_purpose(intent)
        && intent["key"].is_string()
        && intent["messages"].is_array()
}

fn publish_reply(
    context: &RuntimeContext,
    intent: &Value,
    idx: usize,
    at_ms: i64,
    id: Option<i64>,
    epoch: &str,
) -> Result<(), String> {
    let key = intent["key"].as_str().ok_or("missing reply conversation")?;
    let text = intent["messages"][idx]
        .as_str()
        .ok_or("missing reply item")?;
    let batch = intent["batch"].as_str().ok_or("missing reply batch")?;
    let message_id = id.map(|id| id.to_string());
    verbatim::confirmed_reply(
        context,
        key,
        epoch,
        verbatim::Entry {
            identity: &format!("out:{batch}:{idx}"),
            message_id: message_id.as_deref(),
            sender_id: None,
            sender: "我",
            text,
            at_ms,
            direction: "outbound",
        },
    )
}

/// A claimed batch; the claim is released on drop.
pub struct Recorded<'a> {
    context: &'a RuntimeContext,
    clock: fn() -> i64,
    batch_id: String,
    /// The conversation key, so a mute refusal at settle time is learned (#46).
    key: Option<String>,
    intent: Option<Value>,
    _claim: BatchClaim,
}

impl<'a> Recorded<'a> {
    /// Claim a new batch and durably record its intent. `fields` holds the batch-specific intent
    /// fields (key, epoch, messages, and as the caller needs kind, purpose, delays, replyTo,
    /// atUser, turnScope); `t` defaults to `created_at`.
    pub fn begin(
        context: &'a RuntimeContext,
        clock: fn() -> i64,
        created_at: i64,
        fields: Value,
    ) -> Result<Self, BeginError> {
        let key = fields.get("key").and_then(Value::as_str).map(str::to_owned);
        if let Some(mute) = key.as_deref().and_then(|k| crate::group_mute::active(context, k)) {
            let cfg = context.load_config().unwrap_or_default();
            return Err(BeginError::Muted(mute.refusal_text(crate::parity_clock::now_ms(), &cfg)));
        }
        let batch_id = new_batch_id(created_at);
        let claim = claim_batch(&batch_id).ok_or(BeginError::Busy)?;
        let mut intent = Map::new();
        intent.insert("batch".into(), json!(batch_id));
        intent.insert("k".into(), json!("intent"));
        if let Value::Object(fields) = fields {
            intent.extend(fields);
        }
        if !intent.contains_key("personaId") {
            if let Some(pid) = key
                .as_deref()
                .and_then(|k| crate::persona::active_id_for_conversation(context, k))
            {
                intent.insert("personaId".into(), json!(pid));
            }
        }
        intent.entry("t").or_insert_with(|| json!(created_at));
        let mut intent = Value::Object(intent);
        let reply = companion_reply(&intent);
        if let Some(key) = key.as_deref().filter(|_| reply) {
            intent["historyEpoch"] =
                json!(verbatim::begin_reply(context, key).map_err(BeginError::Intent)?);
        }
        append_record(context, &intent).map_err(BeginError::Intent)?;
        Ok(Self {
            context,
            clock,
            batch_id,
            key,
            intent: reply.then_some(intent),
            _claim: claim,
        })
    }

    /// Claim an existing batch to resume it; `None` while another caller runs it.
    pub fn resume(context: &'a RuntimeContext, clock: fn() -> i64, batch_id: &str) -> Option<Self> {
        let claim = claim_batch(batch_id)?;
        Some(Self {
            context,
            clock,
            batch_id: batch_id.to_string(),
            key: None,
            intent: None,
            _claim: claim,
        })
    }

    /// The conversation of a resumed batch, so a mute refusal during the resume is learned too.
    pub fn with_key(mut self, key: &str) -> Self {
        self.key = Some(key.to_string());
        self
    }

    /// Only after the caller has validated the resumed batch, scope and generation.
    pub fn with_intent(mut self, records: &[Value]) -> Self {
        self.intent = records
            .iter()
            .find(|r| {
                r["k"] == "intent"
                    && r["batch"] == self.batch_id
                    && r["key"].as_str() == self.key.as_deref()
                    && companion_reply(r)
            })
            .cloned();
        self
    }

    pub fn batch_id(&self) -> &str {
        &self.batch_id
    }

    fn append(&self, kind: &str, idx: usize, extra: &[(&str, Value)]) -> Result<i64, String> {
        let t = (self.clock)();
        let mut record = Map::new();
        record.insert("batch".into(), json!(self.batch_id));
        record.insert("k".into(), json!(kind));
        record.insert("idx".into(), json!(idx));
        for (name, value) in extra {
            record.insert((*name).into(), value.clone());
        }
        record.insert("t".into(), json!(t));
        append_record(self.context, &Value::Object(record)).map(|()| t)
    }

    /// Record the attempt right before the request; returns its time (history evidence must not
    /// be older). A failure means the request must not be made.
    pub fn attempt(&self, idx: usize, turn_scope: Option<&str>) -> Result<i64, String> {
        match turn_scope {
            Some(scope) => self.append("attempt", idx, &[("turnScope", json!(scope))]),
            None => self.append("attempt", idx, &[]),
        }
    }

    pub fn cancelled(&self, idx: usize, error: Option<&str>) -> Result<(), String> {
        match error {
            Some(error) => self.append("cancelled", idx, &[("error", json!(error))]),
            None => self.append("cancelled", idx, &[]),
        }
        .map(|_| ())
    }

    /// One revision discard decision covering every remaining planned index.
    pub fn superseded(&self, indices: &[usize], error: &str) -> Result<(), String> {
        let record = json!({ "batch": self.batch_id, "k": "superseded", "indices": indices, "error": error, "t": (self.clock)() });
        append_record(self.context, &record)
    }

    fn confirmed(&self, idx: usize, message_id: Option<i64>, verified: bool) -> Result<(), String> {
        self.confirmed_with_forward_ids(idx, message_id, None, None, verified)
    }

    fn confirmed_with_forward_ids(
        &self,
        idx: usize,
        message_id: Option<i64>,
        res_id: Option<&str>,
        forward_id: Option<&str>,
        verified: bool,
    ) -> Result<(), String> {
        let mut extra = vec![("messageId", json!(message_id))];
        if verified {
            extra.push(("verified", json!(true)));
        }
        if let Some(res_id) = res_id.filter(|s| !s.is_empty()) {
            extra.push(("resId", json!(res_id)));
        }
        if let Some(forward_id) = forward_id.filter(|s| !s.is_empty()) {
            extra.push(("forwardId", json!(forward_id)));
        }
        let epoch = self
            .intent
            .as_ref()
            .map(|intent| intent["historyEpoch"].as_str().unwrap_or_default());
        if let Some(epoch) = epoch {
            extra.push(("historyEpoch", json!(epoch)));
        }
        let at_ms = self.append("confirmed", idx, &extra)?;
        if let (Some(intent), Some(epoch)) = (&self.intent, epoch) {
            if let Err(error) = publish_reply(self.context, intent, idx, at_ms, message_id, epoch) {
                RETRY_HISTORY.store(true, std::sync::atomic::Ordering::Release);
                // A projection failure must never be reported as a send failure.
                println!("[her] 已确认送达，历史记录待恢复：{error}");
            }
        }
        Ok(())
    }

    /// Look for proof that item `idx`, attempted at `since_ms`, was delivered. One history message
    /// proves one item: every confirmed id is excluded; any confirmation without an id, an unreadable
    /// outbox, or an unresolved send from another batch in the last 24 hours leaves the item
    /// unproven. Proof appends a verified confirmation (its append result is returned with the id).
    pub fn confirm_from_history(
        &self,
        idx: usize,
        since_ms: i64,
        history: &History<'_>,
        proof: Proof<'_>,
        exclude: &[i64],
    ) -> Option<(i64, Result<(), String>)> {
        let (claimed, claimed_forwards, unidentified) = confirmed_since(self.context)?;
        if unidentified || other_unresolved_recent(self.context, &self.batch_id, (self.clock)())? {
            return None;
        }
        let mut exclude = exclude.to_vec();
        exclude.extend(claimed);
        let found = history_evidence_with_excludes(
            history,
            since_ms,
            &exclude,
            &claimed_forwards,
            proof,
        )?;
        Some((found, self.confirmed(idx, Some(found), true)))
    }

    /// Record one request's outcome. An unknown outcome is recorded first and then checked
    /// against history; it is never sent again from here.
    pub fn settle(
        &self,
        idx: usize,
        attempt_ms: i64,
        outcome: Result<Value, SendError>,
        history: &History<'_>,
        proof: Proof<'_>,
        exclude: &[i64],
    ) -> Settled {
        match outcome {
            Ok(data) => {
                let id = message_id(data.get("message_id"));
                let res_id = data
                    .get("res_id")
                    .and_then(Value::as_str)
                    .map(crate::forward_fmt::sanitize_forward_id)
                    .filter(|s| !s.is_empty());
                let forward_id = data
                    .get("forward_id")
                    .and_then(Value::as_str)
                    .map(crate::forward_fmt::sanitize_forward_id)
                    .filter(|s| !s.is_empty());
                let record_error = self
                    .confirmed_with_forward_ids(
                        idx,
                        id,
                        res_id.as_deref(),
                        forward_id.as_deref(),
                        false,
                    )
                    .err();
                if let Some(key) = &self.key {
                    crate::group_mute::note_send_confirmed(self.context, key);
                }
                Settled {
                    state: ItemState::Confirmed {
                        message_id: id,
                        verified: false,
                    },
                    error: None,
                    record_error,
                    data: Some(data),
                }
            }
            Err(SendError::NotCommitted(error)) => {
                if crate::onebot::is_mute_refusal(&error) {
                    if let Some(key) = &self.key {
                        crate::group_mute::learn_from_refusal(self.context, key);
                    }
                }
                let record_error = self
                    .append("not_committed", idx, &[("error", json!(error))])
                    .err();
                Settled {
                    state: ItemState::NotCommitted,
                    error: Some(error),
                    record_error,
                    data: None,
                }
            }
            Err(SendError::Unknown(error)) => {
                let mut record_error = self
                    .append("unknown", idx, &[("error", json!(error))])
                    .err();
                let state =
                    match self.confirm_from_history(idx, attempt_ms, history, proof, exclude) {
                        Some((found, recorded)) => {
                            if record_error.is_none() {
                                record_error = recorded.err();
                            }
                            if let Some(key) = &self.key {
                                crate::group_mute::note_send_confirmed(self.context, key);
                            }
                            ItemState::Confirmed {
                                message_id: Some(found),
                                verified: true,
                            }
                        }
                        None => ItemState::Unknown,
                    };
                Settled {
                    state,
                    error: Some(error),
                    record_error,
                    data: None,
                }
            }
        }
    }
}

/// Message ids and forward ids of every `confirmed` record in the outbox, and whether one of them
/// has neither an integer message id nor a forward/res id (cannot be excluded). `None` when the
/// outbox cannot be read: nothing is then proven.
fn confirmed_since(context: &RuntimeContext) -> Option<(Vec<i64>, Vec<String>, bool)> {
    let records = read_records_waiting(context).ok()?;
    let confirmed: Vec<&Value> = records.iter().filter(|r| r["k"] == "confirmed").collect();
    let mut ids = Vec::new();
    let mut forward_ids = Vec::new();
    let mut unidentified = false;
    for r in confirmed {
        let msg_id = r["messageId"].as_i64();
        let res_id = r
            .get("resId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let fwd_id = r
            .get("forwardId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        if let Some(id) = msg_id {
            ids.push(id);
        }
        if let Some(s) = res_id {
            forward_ids.push(s.to_string());
        }
        if let Some(s) = fwd_id {
            forward_ids.push(s.to_string());
        }
        if msg_id.is_none() && res_id.is_none() && fwd_id.is_none() {
            unidentified = true;
        }
    }
    Some((ids, forward_ids, unidentified))
}

/// Whether a send from another batch is still unresolved (attempted or unknown, with no later
/// outcome) and its latest attempt is within the last 24 hours. Items of `batch_id` itself are not
/// counted: they share the target and the send, so one history message proves at most one of them.
/// `None` when the outbox cannot be read.
fn other_unresolved_recent(context: &RuntimeContext, batch_id: &str, now_ms: i64) -> Option<bool> {
    let records = read_records_waiting(context).ok()?;
    let mut batch_ids: Vec<&str> = records.iter().filter_map(|r| r["batch"].as_str()).collect();
    batch_ids.sort_unstable();
    batch_ids.dedup();
    let threshold = now_ms - 86_400_000;
    let unresolved = batch_ids
        .into_iter()
        .filter(|id| *id != batch_id)
        .filter_map(|id| crate::send_outbox::fold_batch(&records, id))
        .any(|batch| {
            batch.items.iter().enumerate().any(|(item, state)| {
                state.needs_verification()
                    && batch
                        .attempt_at
                        .get(item)
                        .copied()
                        .flatten()
                        .is_some_and(|at| at >= threshold)
            })
        });
    Some(unresolved)
}

/// Our own message in the target's recent history, dated at or after `since_ms`, that matches
/// `proof` and is not excluded. Exactly one such message is proof; zero or several is not proven,
/// and an unreadable history is not proven either.
fn history_evidence_with_excludes(
    history: &History<'_>,
    since_ms: i64,
    exclude: &[i64],
    exclude_forward_ids: &[String],
    proof: Proof<'_>,
) -> Option<i64> {
    let ob = history.ob;
    let login = ob.request("get_login_info", json!({}))?;
    let me = message_id(login.get("data")?.get("user_id"))?;
    let id: i64 = history.id_s.parse().ok()?;
    let (action, params) = if history.kind == "group" {
        (
            "get_group_msg_history",
            json!({ "group_id": id, "count": 30 }),
        )
    } else {
        (
            "get_friend_msg_history",
            json!({ "user_id": id, "count": 30 }),
        )
    };
    let response = ob.request(action, params)?;
    let messages = response.get("data")?.get("messages")?.as_array()?;
    // Evidence must be dated at or after the attempt (QQ message times are whole seconds): an
    // identical older message is not proof. Clock skew can only turn a delivered item into
    // "unknown", which is never resent, so the window errs towards no duplicate.
    let threshold_s = since_ms / 1000;
    let mut candidates = messages.iter().rev().filter_map(|m| {
        let sender = message_id(
            m.get("sender")
                .and_then(|s| s.get("user_id"))
                .or(m.get("user_id")),
        )?;
        let time = m.get("time").and_then(Value::as_i64).unwrap_or(0);
        let found = message_id(m.get("message_id"))?;
        (sender == me
            && time >= threshold_s
            && proof_matches_with_ob(ob, m, proof, exclude_forward_ids)
            && !exclude.contains(&found))
        .then_some(found)
    });
    let first = candidates.next()?;
    candidates.next().is_none().then_some(first)
}

#[cfg(test)]
fn proof_matches(message: &Value, proof: Proof<'_>) -> bool {
    let ob = OneBot::new("http://127.0.0.1:1", String::new());
    proof_matches_with_ob(&ob, message, proof, &[])
}

fn forward_ids_of_message(message: &Value) -> Vec<String> {
    let mut ids = Vec::new();
    let top = crate::forward_fmt::forward_id_from_data(message);
    if !top.is_empty() {
        ids.push(top);
    }
    if let Some(segments) = message.get("message").and_then(Value::as_array) {
        for seg in segments {
            if seg.get("type").and_then(Value::as_str) == Some("forward") {
                if let Some(data) = seg.get("data") {
                    let id = crate::forward_fmt::forward_id_from_data(data);
                    if !id.is_empty() && !ids.contains(&id) {
                        ids.push(id);
                    }
                }
            }
        }
    }
    ids
}

fn proof_matches_with_ob(
    ob: &OneBot,
    message: &Value,
    proof: Proof<'_>,
    exclude_forward_ids: &[String],
) -> bool {
    match proof {
        Proof::Text(text) => history_text_matches(message, text),
        Proof::LiteralText(text) => {
            let expected = crate::onebot::escape_cq(text);
            match message.get("message").and_then(Value::as_array) {
                Some(segments) => segments.len() == 1
                    && segments[0]["type"] == "text"
                    && segments[0]["data"]["text"].as_str() == Some(expected.as_str()),
                None => plain_text_of_message(message) == expected,
            }
        }
        Proof::Segment(kind) => {
            if kind == "forward" {
                return false;
            }
            message
                .get("message")
                .and_then(Value::as_array)
                .is_some_and(|segments| {
                    segments
                        .iter()
                        .any(|s| s.get("type").and_then(Value::as_str) == Some(kind))
                })
        }
        Proof::Forward { digest, forward_ids } => {
            let candidate_ids = forward_ids_of_message(message);
            if candidate_ids.is_empty() {
                return false;
            }
            if candidate_ids
                .iter()
                .any(|id| exclude_forward_ids.iter().any(|ex| ex == id))
            {
                return false;
            }
            if candidate_ids
                .iter()
                .any(|id| forward_ids.iter().any(|expected| *expected == id))
            {
                return true;
            }
            for fid in candidate_ids {
                let Some(reply) = ob.request("get_forward_msg", json!({ "id": fid })) else {
                    continue;
                };
                if reply.get("status").and_then(Value::as_str) != Some("ok")
                    || reply.get("retcode").and_then(Value::as_i64) != Some(0)
                {
                    continue;
                }
                let data = reply.get("data").unwrap_or(&Value::Null);
                if let Some(texts) = crate::forward_fmt::extract_forward_node_texts(data) {
                    if crate::forward_fmt::forward_node_digest(&texts) == digest {
                        return true;
                    }
                }
            }
            false
        }
    }
}

pub fn history_text_matches(message: &Value, text: &str) -> bool {
    let expected = crate::outbound_message::normalize(text);
    !expected.is_empty()
        && crate::outbound_message::normalize(&plain_text_of_message(message)) == expected
}

/// Plain text of a history record (text segments, or the raw string forms).
fn plain_text_of_message(message: &Value) -> String {
    match message.get("message") {
        Some(Value::Array(segments)) => segments
            .iter()
            .filter_map(|s| match s["type"].as_str() {
                Some("text") => s["data"]["text"].as_str().map(str::to_owned),
                Some("face") => Some(format!(
                    "[表情{}]",
                    crate::social_state::js_string(&s["data"]["id"])
                )),
                _ => None,
            })
            .collect(),
        Some(Value::String(text)) => text.clone(),
        _ => message
            .get("raw_message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    }
}

#[cfg(test)]
pub(crate) mod service_fixture {
    use crate::runtime::{tests::FixtureRoot, RuntimeContext};
    use serde_json::{json, Value};
    use std::time::Duration;

    pub(crate) const TOKEN: &str = "fixture-live-send";

    pub(crate) fn group(id: u64, mode: crate::config::Mode) -> (FixtureRoot, RuntimeContext, String) {
        let key = format!("group:{id}");
        let root = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("her-live-send-")),
            &json!({
                "consoleToken":"fixture-live-console", "allow":{"groups":[id]},
                "rollout":{"rustGroups":[key]}, "socialV2":{"send":{"firstGapEnabled":false}}
            }),
            &json!({"model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}),
        );
        std::fs::write(root.0.join("data/mode.json"), json!({"mode":mode}).to_string()).unwrap();
        let state = json!({"conversations":{(key.clone()):{
            "agentToken":TOKEN, "unread":[], "recentMessages":[], "sendTimes":[]
        }}});
        std::fs::write(root.0.join("data/social-v2.json"), state.to_string()).unwrap();
        let context = RuntimeContext::from_root(&root.0).unwrap();
        (root, context, key)
    }

    /// Publish the service withdrawal between the last pre-attempt check and the
    /// durable append. Only the separate sender holds the outbox lock.
    pub(crate) fn withdraw_during_attempt<T: Send>(
        context: &RuntimeContext,
        index: usize,
        send: impl FnOnce() -> T + Send,
    ) -> T {
        let (entered, locked) = std::sync::mpsc::channel();
        let (release, published) = std::sync::mpsc::channel();
        let timeout = Duration::from_secs(10);
        std::thread::scope(|scope| {
            let sender = scope.spawn(move || {
                let mut paused = false;
                crate::runtime::APPEND_TEST_HOOK.with(|hook| {
                    *hook.borrow_mut() = Some(Box::new(move |stage, bytes| {
                        if !paused && stage == "locked" {
                            let row: Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
                            if row["k"] == "attempt" && row["idx"] == index {
                                paused = true;
                                entered.send(()).map_err(|e| e.to_string())?;
                                published.recv_timeout(timeout).map_err(|e| e.to_string())?;
                            }
                        }
                        Ok(())
                    }));
                });
                let result = send();
                crate::runtime::APPEND_TEST_HOOK.with(|hook| hook.borrow_mut().take());
                result
            });
            locked.recv_timeout(timeout).expect("sender reached the selected durable attempt");
            let saved = {
                let _gate = crate::social_state::acquire_gate(context).unwrap();
                crate::settings::reset(context, "rollout.rustGroups", "administrator")
            };
            release.send(()).unwrap();
            let result = sender.join().unwrap();
            saved.unwrap();
            assert_eq!(context.load_config().unwrap()["rollout"]["rustGroups"], json!([]));
            result
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root(tag: &str) -> (std::path::PathBuf, RuntimeContext) {
        let root = crate::install_root::development_root(
            std::env::temp_dir().join(crate::turn_ledger::mint_id(tag)),
        );
        for dir in ["config", "data", "resources", "user/dsh"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(
            root.join("config/config.json"),
            r#"{"consoleToken":"synthetic-review-token-abcdefghij"}"#,
        )
        .unwrap();
        std::fs::write(root.join("dependencies.json"), r#"{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#).unwrap();
        std::fs::write(root.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        (root, context)
    }

    fn clock() -> i64 {
        5_000
    }

    fn unreachable() -> OneBot {
        OneBot::new("http://127.0.0.1:1", String::new())
    }

    #[test]
    fn verbatim_only_confirmed_her_replies_get_sequences_including_verified_and_idless() {
        use crate::harness::store::verbatim::read::Reader;
        let (root, context) = root("her-verbatim-send-");
        let key = "group:1";
        std::fs::write(
            root.join("data/social-v2.json"),
            json!({"conversations":{key:{"lastReadThroughSeq":35}}}).to_string(),
        )
        .unwrap();
        let (ob, mem) = history_gateway(json!([same_text(11, 1000)]));
        let history = History {
            ob: &ob,
            kind: "group",
            id_s: "1",
        };
        {
            let r = same_text_intent(&context, clock_a, clock_a());
            let outcome = r.settle(
                0,
                r.attempt(0, None).unwrap(),
                Err(SendError::Unknown("lost".into())),
                &history,
                Proof::Text("same"),
                &[],
            );
            assert_eq!(
                outcome.state,
                ItemState::Confirmed {
                    message_id: Some(11),
                    verified: true
                }
            );
            assert!(outcome.record_error.is_none());
        }
        for purpose in ["ack", "owner-interaction", "reply", "reply"] {
            let r=Recorded::begin(&context,clock_b,clock_b(),json!({"key":key,"epoch":"e","purpose":purpose,"messages":["same","same","refused","unknown","cancelled"]})).unwrap();
            for idx in [0, 1] {
                let settled = r.settle(
                    idx,
                    r.attempt(idx, None).unwrap(),
                    Ok(json!({})),
                    &history,
                    Proof::Text("same"),
                    &[],
                );
                assert!(settled.record_error.is_none());
            }
            r.settle(
                2,
                r.attempt(2, None).unwrap(),
                Err(SendError::NotCommitted("no".into())),
                &history,
                Proof::Text("refused"),
                &[],
            );
            r.settle(
                3,
                r.attempt(3, None).unwrap(),
                Err(SendError::Unknown("lost".into())),
                &history,
                Proof::Text("unknown"),
                &[],
            );
            r.cancelled(4, None).unwrap();
        }
        let cfg = json!({});
        let reopened = RuntimeContext::from_root(&root).unwrap();
        let rows = Reader::open(&reopened, key, &cfg)
            .unwrap()
            .range(36, 50, 20)
            .unwrap()
            .messages;
        assert_eq!(
            rows.len(),
            5,
            "only proved companion deliveries are history"
        );
        assert_eq!(rows[0].message_id.as_deref(), Some("11"));
        assert!(rows[1..].iter().all(|m| m.message_id.is_none()));
        for (i, message) in rows.iter().enumerate() {
            assert_eq!(message.seq, 36 + i as i64);
            assert_eq!(message.direction, "outbound");
            assert_eq!(message.text, "same");
            assert_eq!(message.at_ms, if i == 0 { clock_a() } else { clock_b() });
        }
        assert!(mem
            .calls()
            .iter()
            .all(|request| !request.action.starts_with("send")));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn begin_refuses_a_muted_group_before_any_record() {
        let (root, context) = root("her-recorded-muted-");
        let mut groups = serde_json::Map::new();
        groups.insert("group:1".to_string(), json!({"personalUntil": crate::parity_clock::now_ms() + 600_000, "wholeGroup": false, "rev": 1, "noticedRev": 1, "seq": 1}));
        std::fs::write(root.join("data/group-mutes.json"), json!({"v": 1, "groups": groups}).to_string()).unwrap();
        let result = Recorded::begin(&context, clock, 1_000, json!({"key":"group:1","epoch":"e","messages":["a"]}));
        assert!(matches!(result, Err(BeginError::Muted(_))), "a muted group is refused");
        assert!(read_records(&context).unwrap().is_empty(), "no intent is recorded");
        // A group that is not muted still begins.
        assert!(Recorded::begin(&context, clock, 1_000, json!({"key":"group:2","epoch":"e","messages":["a"]})).is_ok());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn begin_claims_the_batch_and_records_the_intent_first() {
        let (root, context) = root("her-recorded-begin-");
        let recorded = Recorded::begin(
            &context,
            clock,
            1_000,
            json!({"key":"group:1","epoch":"e","messages":["a"]}),
        )
        .unwrap();
        assert!(
            Recorded::resume(&context, clock, recorded.batch_id()).is_none(),
            "one runner per batch"
        );
        let records = read_records(&context).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["k"], "intent");
        assert_eq!(records[0]["batch"], recorded.batch_id());
        assert_eq!(records[0]["t"], 1_000);
        assert_eq!(records[0]["messages"], json!(["a"]));
        let id = recorded.batch_id().to_string();
        drop(recorded);
        assert!(
            Recorded::resume(&context, clock, &id).is_some(),
            "the claim is released on drop"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn records_fold_to_the_states_the_outbox_expects() {
        let (root, context) = root("her-recorded-fold-");
        let ob = unreachable();
        let history = History {
            ob: &ob,
            kind: "group",
            id_s: "1",
        };
        let recorded = Recorded::begin(
            &context,
            clock,
            1_000,
            json!({"key":"group:1","epoch":"e","messages":["a","b","c"]}),
        )
        .unwrap();
        assert_eq!(recorded.attempt(0, Some("scope")).unwrap(), 5_000);
        let ok = recorded.settle(
            0,
            5_000,
            Ok(json!({"message_id":"7"})),
            &history,
            Proof::Text("a"),
            &[],
        );
        assert_eq!(
            ok.state,
            ItemState::Confirmed {
                message_id: Some(7),
                verified: false
            }
        );
        recorded.attempt(1, None).unwrap();
        let refused = recorded.settle(
            1,
            5_000,
            Err(SendError::NotCommitted("no".into())),
            &history,
            Proof::Text("b"),
            &[],
        );
        assert_eq!(
            (refused.state, refused.error.as_deref()),
            (ItemState::NotCommitted, Some("no"))
        );
        recorded.cancelled(2, None).unwrap();
        let records = read_records(&context).unwrap();
        assert_eq!(records[1]["turnScope"], "scope");
        assert!(records[5].get("error").is_none());
        let batch = crate::send_outbox::fold_batch(&records, recorded.batch_id()).unwrap();
        assert_eq!(
            batch.items,
            vec![
                ItemState::Confirmed {
                    message_id: Some(7),
                    verified: false
                },
                ItemState::NotCommitted,
                ItemState::Cancelled
            ]
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_unknown_outcome_without_history_evidence_stays_unknown() {
        let (root, context) = root("her-recorded-unknown-");
        let ob = unreachable();
        let history = History {
            ob: &ob,
            kind: "group",
            id_s: "1",
        };
        let recorded = Recorded::begin(
            &context,
            clock,
            1_000,
            json!({"key":"group:1","epoch":"e","messages":["a"]}),
        )
        .unwrap();
        let at = recorded.attempt(0, None).unwrap();
        let settled = recorded.settle(
            0,
            at,
            Err(SendError::Unknown("lost".into())),
            &history,
            Proof::Text("a"),
            &[],
        );
        assert_eq!(
            (
                settled.state,
                settled.error.as_deref(),
                settled.record_error
            ),
            (ItemState::Unknown, Some("lost"), None)
        );
        let kinds: Vec<String> = read_records(&context)
            .unwrap()
            .iter()
            .filter_map(|r| r["k"].as_str().map(str::to_string))
            .collect();
        assert_eq!(kinds, ["intent", "attempt", "unknown"]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn proofs_match_canonical_text_and_typed_segments() {
        let face = json!({"message":[{"type":"face","data":{"id":28}}]});
        assert!(proof_matches(&face, Proof::Text("[表情028]")));
        assert!(!proof_matches(&face, Proof::Segment("record")));
        assert!(proof_matches(
            &json!({"message":[{"type":"record","data":{}}]}),
            Proof::Segment("record")
        ));
        assert!(
            !proof_matches(&json!({"message":[]}), Proof::Text("")),
            "empty text never proves delivery"
        );
    }

    fn clock_a() -> i64 {
        1_000_000
    }

    fn clock_b() -> i64 {
        1_000_900
    }

    fn same_text(id: i64, time: i64) -> Value {
        json!({"message_id": id, "time": time, "sender": {"user_id": 10001},
            "message": [{"type": "text", "data": {"text": "same"}}]})
    }

    /// A gateway that answers login (user 10001) and history reads with `messages`.
    fn history_gateway(messages: Value) -> (OneBot, std::sync::Arc<crate::onebot::MemoryOneBot>) {
        let mem = crate::onebot::MemoryOneBot::new();
        mem.set_default_reply(
            "get_group_msg_history",
            crate::onebot::MemoryReply::Ok(json!({ "messages": messages })),
        );
        (OneBot::in_memory(mem.clone()), mem)
    }

    fn gateway_paths(mem: &crate::onebot::MemoryOneBot) -> Vec<String> {
        mem.calls()
            .into_iter()
            .map(|call| format!("/{}", call.action))
            .collect()
    }

    fn same_text_intent(
        context: &RuntimeContext,
        clock: fn() -> i64,
        created_at: i64,
    ) -> Recorded<'_> {
        Recorded::begin(
            context,
            clock,
            created_at,
            json!({"key": "group:1", "epoch": "e", "purpose": "reply", "messages": ["same"]}),
        )
        .unwrap()
    }

    #[test]
    fn an_earlier_confirmation_in_the_same_qq_second_claims_its_message() {
        let (root, context) = root("her-recorded-claim-a-");
        let (ob, mem) = history_gateway(json!([same_text(11, 1000)]));
        let history = History {
            ob: &ob,
            kind: "group",
            id_s: "1",
        };
        let a = same_text_intent(&context, clock_a, 1_000_000);
        a.attempt(0, None).unwrap();
        let first = a.settle(
            0,
            1_000_000,
            Ok(json!({"message_id": 11})),
            &history,
            Proof::Text("same"),
            &[],
        );
        assert_eq!(
            first.state,
            ItemState::Confirmed {
                message_id: Some(11),
                verified: false
            }
        );
        drop(a);
        let b = same_text_intent(&context, clock_b, 1_000_900);
        let at = b.attempt(0, None).unwrap();
        let second = b.settle(
            0,
            at,
            Err(SendError::Unknown("lost".into())),
            &history,
            Proof::Text("same"),
            &[],
        );
        let paths = gateway_paths(&mem);
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(
            second.state,
            ItemState::Unknown,
            "batch A already claims message 11: {paths:?}"
        );
    }

    #[test]
    fn a_confirmation_without_a_message_id_leaves_a_later_unknown_unproven() {
        let (root, context) = root("her-recorded-claim-b-");
        let (ob, mem) = history_gateway(json!([same_text(11, 1000)]));
        let history = History {
            ob: &ob,
            kind: "group",
            id_s: "1",
        };
        let a = same_text_intent(&context, clock_a, 1_000_000);
        a.attempt(0, None).unwrap();
        let first = a.settle(
            0,
            1_000_000,
            Ok(json!({})),
            &history,
            Proof::Text("same"),
            &[],
        );
        assert_eq!(
            first.state,
            ItemState::Confirmed {
                message_id: None,
                verified: false
            }
        );
        drop(a);
        let b = same_text_intent(&context, clock_b, 1_000_900);
        let at = b.attempt(0, None).unwrap();
        let second = b.settle(
            0,
            at,
            Err(SendError::Unknown("lost".into())),
            &history,
            Proof::Text("same"),
            &[],
        );
        let paths = gateway_paths(&mem);
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(
            second.state,
            ItemState::Unknown,
            "an unidentified confirmation cannot exclude its message: {paths:?}"
        );
    }

    #[test]
    fn two_own_matching_messages_after_the_attempt_prove_nothing() {
        let (root, context) = root("her-recorded-several-");
        let (ob, mem) = history_gateway(json!([same_text(21, 1000), same_text(22, 1000)]));
        let history = History {
            ob: &ob,
            kind: "group",
            id_s: "1",
        };
        let b = same_text_intent(&context, clock_b, 1_000_900);
        let at = b.attempt(0, None).unwrap();
        let settled = b.settle(
            0,
            at,
            Err(SendError::Unknown("lost".into())),
            &history,
            Proof::Text("same"),
            &[],
        );
        let paths = gateway_paths(&mem);
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(
            settled.state,
            ItemState::Unknown,
            "two candidates cannot say which one is ours: {paths:?}"
        );
    }

    #[test]
    fn an_unreadable_outbox_proves_nothing() {
        let (root, context) = root("her-recorded-unreadable-");
        let (ob, mem) = history_gateway(json!([same_text(11, 1000)]));
        let history = History {
            ob: &ob,
            kind: "group",
            id_s: "1",
        };
        std::fs::write(
            root.join("data")
                .join(crate::send_outbox::ISOLATED_OUTBOX_FILE),
            "not json\n",
        )
        .unwrap();
        let b = same_text_intent(&context, clock_b, 1_000_900);
        let at = b.attempt(0, None).unwrap();
        let settled = b.settle(
            0,
            at,
            Err(SendError::Unknown("lost".into())),
            &history,
            Proof::Text("same"),
            &[],
        );
        let paths = gateway_paths(&mem);
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(
            settled.state,
            ItemState::Unknown,
            "the exclusion list cannot be read, so nothing is proven: {paths:?}"
        );
    }

    fn clock_far() -> i64 {
        100_000_000_000
    }

    #[test]
    fn a_confirmation_eleven_minutes_old_still_claims_its_message() {
        let (root, context) = root("her-recorded-skew-");
        // The gateway clock runs ahead: its history message is dated at B's attempt second.
        let (ob, mem) = history_gateway(json!([same_text(11, 1000)]));
        let history = History {
            ob: &ob,
            kind: "group",
            id_s: "1",
        };
        crate::send_outbox::append_record(&context, &json!({"batch": "a-batch", "k": "intent", "key": "group:1", "epoch": "e", "messages": ["same"], "t": 340_000})).unwrap();
        crate::send_outbox::append_record(
            &context,
            &json!({"batch": "a-batch", "k": "attempt", "idx": 0, "t": 340_500}),
        )
        .unwrap();
        crate::send_outbox::append_record(
            &context,
            &json!({"batch": "a-batch", "k": "confirmed", "idx": 0, "messageId": 11, "t": 340_900}),
        )
        .unwrap();
        let b = same_text_intent(&context, clock_b, 1_000_900);
        let at = b.attempt(0, None).unwrap();
        let settled = b.settle(
            0,
            at,
            Err(SendError::Unknown("lost".into())),
            &history,
            Proof::Text("same"),
            &[],
        );
        let paths = gateway_paths(&mem);
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(settled.state, ItemState::Unknown, "batch A's confirmation of message 11 is older than ten minutes but still claims it: {paths:?}");
    }

    #[test]
    fn another_unresolved_send_in_the_last_day_blocks_history_proof() {
        let (root, context) = root("her-recorded-competing-");
        let (ob, mem) = history_gateway(json!([same_text(11, 1000)]));
        let history = History {
            ob: &ob,
            kind: "group",
            id_s: "1",
        };
        // Batch A attempted one second before B and ended unknown: its message may be the one in history.
        crate::send_outbox::append_record(&context, &json!({"batch": "a-batch", "k": "intent", "key": "group:1", "epoch": "e", "messages": ["same"], "t": 999_000})).unwrap();
        crate::send_outbox::append_record(
            &context,
            &json!({"batch": "a-batch", "k": "attempt", "idx": 0, "t": 999_900}),
        )
        .unwrap();
        crate::send_outbox::append_record(
            &context,
            &json!({"batch": "a-batch", "k": "unknown", "idx": 0, "error": "lost", "t": 999_900}),
        )
        .unwrap();
        let b = same_text_intent(&context, clock_b, 1_000_900);
        let at = b.attempt(0, None).unwrap();
        let settled = b.settle(
            0,
            at,
            Err(SendError::Unknown("lost".into())),
            &history,
            Proof::Text("same"),
            &[],
        );
        let paths = gateway_paths(&mem);
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(
            settled.state,
            ItemState::Unknown,
            "an unresolved earlier send may own the message: {paths:?}"
        );
    }

    #[test]
    fn an_unresolved_send_older_than_a_day_does_not_block_proof() {
        let (root, context) = root("her-recorded-stale-");
        let (ob, mem) = history_gateway(json!([same_text(12, 100_000_000)]));
        let history = History {
            ob: &ob,
            kind: "group",
            id_s: "1",
        };
        // Batch A was attempted 25 hours before B and never resolved; its message is not in history.
        crate::send_outbox::append_record(&context, &json!({"batch": "a-batch", "k": "intent", "key": "group:1", "epoch": "e", "messages": ["other"], "t": 99_900_000_000i64})).unwrap();
        crate::send_outbox::append_record(
            &context,
            &json!({"batch": "a-batch", "k": "attempt", "idx": 0, "t": 99_910_000_000i64}),
        )
        .unwrap();
        let b = same_text_intent(&context, clock_far, 100_000_000_000);
        let at = b.attempt(0, None).unwrap();
        let settled = b.settle(
            0,
            at,
            Err(SendError::Unknown("lost".into())),
            &history,
            Proof::Text("same"),
            &[],
        );
        let paths = gateway_paths(&mem);
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(
            settled.state,
            ItemState::Confirmed {
                message_id: Some(12),
                verified: true
            },
            "{paths:?}"
        );
    }

    #[test]
    fn in_memory_onebot_send_covers_confirmed_refusal_mute_and_history_verification() {
        use crate::onebot::{is_mute_refusal, MemoryOneBot, MemoryReply, Target};
        let (root, context) = root("her-recorded-mem-");
        let mem = MemoryOneBot::new();
        let ob = OneBot::in_memory(mem.clone());
        let history = History {
            ob: &ob,
            kind: "group",
            id_s: "1",
        };
        let target = Target::Group(1);

        let batch = Recorded::begin(
            &context,
            clock_far,
            100_000_000_000,
            json!({"key": "group:1", "epoch": "e", "messages": ["ok", "refused", "muted", "same"]}),
        )
        .unwrap();

        // 0. Confirmed send via MemoryOneBot default incrementing message_id (91000).
        let at0 = batch.attempt(0, None).unwrap();
        let outcome0 = ob.send_one_outcome(&target, "ok", None, None);
        let s0 = batch.settle(0, at0, outcome0, &history, Proof::Text("ok"), &[]);
        assert_eq!(
            s0.state,
            ItemState::Confirmed {
                message_id: Some(91000),
                verified: false,
            }
        );

        // 1. Definite NotCommitted refusal (retcode 1404).
        mem.push_reply(
            "send_group_msg",
            MemoryReply::Envelope(json!({"status": "failed", "retcode": 1404, "wording": "unknown action"})),
        );
        let at1 = batch.attempt(1, None).unwrap();
        let outcome1 = ob.send_one_outcome(&target, "refused", None, None);
        assert!(matches!(outcome1, Err(SendError::NotCommitted(_))));
        let s1 = batch.settle(1, at1, outcome1, &history, Proof::Text("refused"), &[]);
        assert_eq!(s1.state, ItemState::NotCommitted);

        // 2. Definite NotCommitted group-mute refusal (retcode 100 + result=120).
        mem.push_reply(
            "send_group_msg",
            MemoryReply::Envelope(json!({"status": "failed", "retcode": 100, "message": "sendMsg failed: result=120"})),
        );
        let at2 = batch.attempt(2, None).unwrap();
        let outcome2 = ob.send_one_outcome(&target, "muted", None, None);
        match &outcome2 {
            Err(SendError::NotCommitted(msg)) => assert!(is_mute_refusal(msg), "{msg}"),
            other => panic!("expected mute NotCommitted, got {other:?}"),
        }
        let s2 = batch.settle(2, at2, outcome2, &history, Proof::Text("muted"), &[]);
        assert_eq!(s2.state, ItemState::NotCommitted);

        // 3. Unknown outcome verified against in-memory group history.
        mem.push_reply(
            "send_group_msg",
            MemoryReply::TimeoutUnknown("read timed out".into()),
        );
        mem.set_default_reply(
            "get_group_msg_history",
            MemoryReply::Ok(json!({ "messages": [same_text(91500, 100_000_000)] })),
        );
        let at3 = batch.attempt(3, None).unwrap();
        let outcome3 = ob.send_one_outcome(&target, "same", None, None);
        assert!(matches!(outcome3, Err(SendError::Unknown(_))));
        let s3 = batch.settle(3, at3, outcome3, &history, Proof::Text("same"), &[]);
        assert_eq!(
            s3.state,
            ItemState::Confirmed {
                message_id: Some(91500),
                verified: true,
            }
        );

        assert_eq!(mem.count("send_group_msg"), 4);
        assert_eq!(mem.count("get_login_info"), 1);
        assert_eq!(mem.count("get_group_msg_history"), 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn t169_forward_proof_correlates_by_node_digest_forbids_generic_segment_and_excludes_claimed() {
        use crate::onebot::{MemoryOneBot, MemoryReply, Target};
        let (root, context) = root("her-recorded-fwd-");
        let mem = MemoryOneBot::new();
        let ob = OneBot::in_memory(mem.clone());
        let history = History {
            ob: &ob,
            kind: "group",
            id_s: "1",
        };
        let target = Target::Group(1);

        let parts = vec!["part one".to_string(), "part two [表情28]".to_string()];
        let digest = crate::forward_fmt::forward_node_digest(&parts);
        let nodes = crate::forward_fmt::build_forward_nodes(&parts, "10001", "HER");

        // Generic Proof::Segment("forward") must NEVER prove delivery.
        let forward_hist = json!({
            "message_id": 92001,
            "user_id": 10001,
            "time": 100_000_000,
            "message": [{"type": "forward", "data": {"id": "fwd-92001"}}]
        });
        assert!(!proof_matches(&forward_hist, Proof::Segment("forward")));

        // 1. Confirmed forward records resId/forwardId so later unknown batches exclude it.
        let batch = Recorded::begin(
            &context,
            clock_far,
            100_000_000_000,
            json!({"key": "group:1", "epoch": "e", "kind": "forward", "messages": ["part one\npart two [表情28]"]}),
        )
        .unwrap();
        mem.push_reply(
            "send_group_forward_msg",
            MemoryReply::Ok(json!({
                "message_id": 92001,
                "res_id": "res-92001",
                "forward_id": "fwd-92001"
            })),
        );
        let at0 = batch.attempt(0, None).unwrap();
        let (out0, fwd_rej0) = ob.send_forward_outcome(&target, &nodes);
        assert!(!fwd_rej0);
        let s0 = batch.settle(
            0,
            at0,
            out0,
            &history,
            Proof::Forward {
                digest: &digest,
                forward_ids: &[],
            },
            &[],
        );
        assert_eq!(
            s0.state,
            ItemState::Confirmed {
                message_id: Some(92001),
                verified: false,
            }
        );
        drop(batch);

        // 2. Unknown outcome with matching get_forward_msg digest on a NEW message confirms as verified,
        // while the already-claimed fwd-92001 message is excluded.
        let batch2 = Recorded::begin(
            &context,
            clock_far,
            100_000_000_000,
            json!({"key": "group:1", "epoch": "e", "kind": "forward", "messages": ["part one\npart two [表情28]"]}),
        )
        .unwrap();
        mem.push_reply(
            "send_group_forward_msg",
            MemoryReply::TimeoutUnknown("read timed out".into()),
        );
        mem.set_default_reply(
            "get_group_msg_history",
            MemoryReply::Ok(json!({
                "messages": [
                    forward_hist,
                    {
                        "message_id": 92002,
                        "user_id": 10001,
                        "time": 100_000_001,
                        "message": [{"type": "forward", "data": {"id": "fwd-92002"}}]
                    }
                ]
            })),
        );
        mem.push_reply(
            "get_forward_msg",
            MemoryReply::Ok(json!({ "messages": nodes })),
        );
        let at1 = batch2.attempt(0, None).unwrap();
        let (out1, fwd_rej1) = ob.send_forward_outcome(&target, &nodes);
        assert!(!fwd_rej1);
        let s1 = batch2.settle(
            0,
            at1,
            out1,
            &history,
            Proof::Forward {
                digest: &digest,
                forward_ids: &[],
            },
            &[],
        );
        assert_eq!(
            s1.state,
            ItemState::Confirmed {
                message_id: Some(92002),
                verified: true,
            }
        );
        drop(batch2);

        // 3. Uncorrelatable forward (get_forward_msg unavailable) stays Unknown.
        let batch3 = Recorded::begin(
            &context,
            clock_far,
            100_000_000_000,
            json!({"key": "group:1", "epoch": "e", "kind": "forward", "messages": ["part one\npart two [表情28]"]}),
        )
        .unwrap();
        mem.push_reply(
            "send_group_forward_msg",
            MemoryReply::TimeoutUnknown("read timed out".into()),
        );
        mem.set_default_reply(
            "get_group_msg_history",
            MemoryReply::Ok(json!({
                "messages": [{
                    "message_id": 92003,
                    "user_id": 10001,
                    "time": 100_000_002,
                    "message": [{"type": "forward", "data": {"id": "fwd-92003"}}]
                }]
            })),
        );
        mem.push_reply(
            "get_forward_msg",
            MemoryReply::Envelope(json!({"status": "failed", "retcode": 100, "wording": "missing"})),
        );
        let at2 = batch3.attempt(0, None).unwrap();
        let (out2, fwd_rej2) = ob.send_forward_outcome(&target, &nodes);
        assert!(!fwd_rej2);
        let s2 = batch3.settle(
            0,
            at2,
            out2,
            &history,
            Proof::Forward {
                digest: &digest,
                forward_ids: &[],
            },
            &[],
        );
        assert_eq!(s2.state, ItemState::Unknown);

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn t169_forward_recovery_after_folded_restart_distinguishes_digest_id_unrelated_and_legacy() {
        use crate::onebot::{MemoryOneBot, MemoryReply};

        let (root, context) = root("her-recorded-fwd-restart-");
        let mem = MemoryOneBot::new();
        let ob = OneBot::in_memory(mem.clone());
        let history = History {
            ob: &ob,
            kind: "group",
            id_s: "1",
        };
        let parts = vec!["alpha node".to_string(), "beta node [表情28]".to_string()];
        let digest = crate::forward_fmt::forward_node_digest(&parts);
        let nodes = crate::forward_fmt::build_forward_nodes(&parts, "10001", "HER");
        let wrong_nodes =
            crate::forward_fmt::build_forward_nodes(&["wrong content".to_string()], "10001", "HER");
        let epoch = crate::send_outbox::token_epoch("tok-fwd-restart");

        // Prior confirmed batch whose messageId/resId/forwardId must remain excluded across restart.
        crate::send_outbox::append_record(
            &context,
            &json!({
                "batch": "b-prev",
                "k": "intent",
                "kind": "forward",
                "key": "group:1",
                "epoch": epoch,
                "messages": ["alpha node\nbeta node [表情28]"],
                "forwardDigest": digest,
                "t": 99_999_000_000i64
            }),
        )
        .unwrap();
        crate::send_outbox::append_record(
            &context,
            &json!({ "batch": "b-prev", "k": "attempt", "idx": 0, "t": 99_999_000_100i64 }),
        )
        .unwrap();
        crate::send_outbox::append_record(
            &context,
            &json!({
                "batch": "b-prev",
                "k": "confirmed",
                "idx": 0,
                "messageId": 94001,
                "resId": "res-94001",
                "forwardId": "fwd-94001",
                "t": 99_999_000_200i64
            }),
        )
        .unwrap();

        // Batch 1: crashed right after attempt before confirmation.
        crate::send_outbox::append_record(
            &context,
            &json!({
                "batch": "b-crash-digest",
                "k": "intent",
                "kind": "forward",
                "key": "group:1",
                "epoch": epoch,
                "messages": ["alpha node\nbeta node [表情28]"],
                "forwardDigest": digest,
                "t": 100_000_000_000i64
            }),
        )
        .unwrap();
        crate::send_outbox::append_record(
            &context,
            &json!({ "batch": "b-crash-digest", "k": "attempt", "idx": 0, "t": 100_000_001_000i64 }),
        )
        .unwrap();

        let restarted = RuntimeContext::from_root(&root).unwrap();
        let records = read_records(&restarted).unwrap();
        let folded = crate::send_outbox::fold_batch(&records, "b-crash-digest").unwrap();
        assert_eq!(folded.forward_digest.as_deref(), Some(digest.as_str()));

        // Similarly-shaped unrelated messages must NEVER confirm:
        // - earlier own forward (claimed + older than attempt)
        // - other user's forward with matching digest
        // - generic forward segment without verifiable ID
        // - own plain-text message with identical text
        // - own forward with mismatched digest
        mem.set_default_reply(
            "get_group_msg_history",
            MemoryReply::Ok(json!({
                "messages": [
                    {
                        "message_id": 94001,
                        "user_id": 10001,
                        "time": 99_999_000,
                        "message": [{"type": "forward", "data": {"id": "fwd-94001"}}]
                    },
                    {
                        "message_id": 94002,
                        "user_id": 20002,
                        "time": 100_000_002,
                        "message": [{"type": "forward", "data": {"id": "fwd-other-user"}}]
                    },
                    {
                        "message_id": 94003,
                        "user_id": 10001,
                        "time": 100_000_002,
                        "message": [{"type": "forward", "data": {}}]
                    },
                    {
                        "message_id": 94004,
                        "user_id": 10001,
                        "time": 100_000_002,
                        "message": [{"type": "text", "data": {"text": "alpha node\nbeta node [表情28]"}}]
                    },
                    {
                        "message_id": 94005,
                        "user_id": 10001,
                        "time": 100_000_002,
                        "message": [{"type": "forward", "data": {"id": "fwd-wrong-digest"}}]
                    }
                ]
            })),
        );
        mem.push_reply(
            "get_forward_msg",
            MemoryReply::Ok(json!({ "messages": wrong_nodes })),
        );
        let rec = Recorded::resume(&restarted, clock_far, "b-crash-digest").unwrap();
        assert!(
            rec.confirm_from_history(
                0,
                folded.verify_since(0),
                &history,
                Proof::Forward {
                    digest: folded.forward_digest.as_deref().unwrap_or(""),
                    forward_ids: &[],
                },
                &[],
            )
            .is_none(),
            "unrelated/mismatched messages must leave crashed forward unconfirmed"
        );

        // Positive digest match confirms and persists verified confirmation.
        mem.set_default_reply(
            "get_group_msg_history",
            MemoryReply::Ok(json!({
                "messages": [
                    {
                        "message_id": 94006,
                        "user_id": 10001,
                        "time": 100_000_003,
                        "message": [{"type": "forward", "data": {"id": "fwd-94006"}}]
                    }
                ]
            })),
        );
        mem.push_reply(
            "get_forward_msg",
            MemoryReply::Ok(json!({ "messages": nodes })),
        );
        let (mid, res) = rec
            .confirm_from_history(
                0,
                folded.verify_since(0),
                &history,
                Proof::Forward {
                    digest: folded.forward_digest.as_deref().unwrap_or(""),
                    forward_ids: &[],
                },
                &[],
            )
            .expect("matching digest confirms crashed forward batch");
        assert_eq!(mid, 94006);
        assert!(res.is_ok());
        drop(rec);

        // Positive and mismatched response IDs preserved across restart when get_forward_msg fails.
        crate::send_outbox::append_record(
            &restarted,
            &json!({
                "batch": "b-unk-id",
                "k": "intent",
                "kind": "forward",
                "key": "group:1",
                "epoch": epoch,
                "messages": ["id only"],
                "t": 100_000_010_000i64
            }),
        )
        .unwrap();
        crate::send_outbox::append_record(
            &restarted,
            &json!({ "batch": "b-unk-id", "k": "attempt", "idx": 0, "t": 100_000_011_000i64 }),
        )
        .unwrap();
        crate::send_outbox::append_record(
            &restarted,
            &json!({
                "batch": "b-unk-id",
                "k": "unknown",
                "idx": 0,
                "forwardId": "fwd-94007",
                "t": 100_000_012_000i64
            }),
        )
        .unwrap();
        let records2 = read_records(&restarted).unwrap();
        let folded2 = crate::send_outbox::fold_batch(&records2, "b-unk-id").unwrap();
        let id_refs: Vec<&str> = folded2
            .forward_ids_for(0)
            .iter()
            .map(String::as_str)
            .collect();
        assert_eq!(id_refs, vec!["fwd-94007"]);
        mem.set_default_reply(
            "get_group_msg_history",
            MemoryReply::Ok(json!({
                "messages": [
                    {
                        "message_id": 94007,
                        "user_id": 10001,
                        "time": 100_000_013,
                        "message": [{"type": "forward", "data": {"id": "fwd-mismatch"}}]
                    }
                ]
            })),
        );
        let rec2 = Recorded::resume(&restarted, clock_far, "b-unk-id").unwrap();
        assert!(
            rec2.confirm_from_history(
                0,
                folded2.verify_since(0),
                &history,
                Proof::Forward {
                    digest: folded2.forward_digest.as_deref().unwrap_or(""),
                    forward_ids: &id_refs,
                },
                &[],
            )
            .is_none(),
            "mismatched forwardId must not confirm"
        );
        mem.set_default_reply(
            "get_group_msg_history",
            MemoryReply::Ok(json!({
                "messages": [
                    {
                        "message_id": 94007,
                        "user_id": 10001,
                        "time": 100_000_013,
                        "message": [{"type": "forward", "data": {"id": "fwd-94007"}}]
                    }
                ]
            })),
        );
        let (mid2, res2) = rec2
            .confirm_from_history(
                0,
                folded2.verify_since(0),
                &history,
                Proof::Forward {
                    digest: folded2.forward_digest.as_deref().unwrap_or(""),
                    forward_ids: &id_refs,
                },
                &[],
            )
            .expect("matching persisted forwardId confirms even without get_forward_msg");
        assert_eq!(mid2, 94007);
        assert!(res2.is_ok());

        // Legacy row lacking digest and IDs never matches Proof::Forward.
        assert!(!proof_matches(
            &json!({
                "message_id": 94008,
                "user_id": 10001,
                "time": 100_000_020,
                "message": [{"type": "forward", "data": {"id": "fwd-94008"}}]
            }),
            Proof::Forward {
                digest: "",
                forward_ids: &[],
            },
        ));

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn wave_d_recover_history_indexes_all_intents_and_filters_companion_reply() {
        use crate::harness::store::verbatim::read::Reader;
        let (root, context) = root("wave-d-recover-");
        let key = "group:101";
        let epoch = crate::harness::store::verbatim::begin_reply(&context, key).unwrap();

        // Append all intents BEFORE their confirmed records (outbox replay order: intents first).
        for (batch, purpose, text) in [
            ("b-none", None, "legacy-no-purpose"),
            ("b-approved", Some("approved-group"), "approved-text"),
            ("b-closed", Some("closed-agent"), "closed-text"),
            ("b-stopped", Some("stopped"), "stopped-text"),
            ("b-reply", Some("reply"), "real-companion-reply"),
        ] {
            let mut intent = json!({
                "batch": batch,
                "k": "intent",
                "key": key,
                "epoch": "e1",
                "historyEpoch": epoch,
                "messages": [text],
                "t": 1000
            });
            if let Some(p) = purpose {
                intent["purpose"] = json!(p);
            }
            append_record(&context, &intent).unwrap();
        }
        // Only one confirmed record exists for each batch.
        for (i, batch) in ["b-none", "b-approved", "b-closed", "b-stopped", "b-reply"]
            .iter()
            .enumerate()
        {
            append_record(
                &context,
                &json!({
                    "batch": batch,
                    "k": "confirmed",
                    "idx": 0,
                    "messageId": 900 + i as i64,
                    "historyEpoch": epoch,
                    "t": 2000 + i as i64
                }),
            )
            .unwrap();
        }

        let records = read_records(&context).unwrap();
        recover_history(&context, &records).unwrap();

        let rows = Reader::open(&context, key, &Value::Null)
            .unwrap()
            .range(1, 20, 20)
            .unwrap()
            .messages;
        assert_eq!(rows.len(), 2, "only reply and approved-group enter verbatim history: {rows:?}");
        assert_eq!(rows[0].text, "approved-text");
        assert_eq!(rows[1].text, "real-companion-reply");

        // R10: malformed eligible companion intent fails recovery instead of silently skipping.
        append_record(
            &context,
            &json!({"batch": "b-bad-key", "k": "intent", "purpose": "reply", "historyEpoch": epoch, "messages": ["hi"], "t": 2005}),
        )
        .unwrap();
        append_record(
            &context,
            &json!({"batch": "b-bad-key", "k": "confirmed", "idx": 0, "messageId": 999, "historyEpoch": epoch, "t": 2006}),
        )
        .unwrap();
        let bad_records = read_records(&context).unwrap();
        assert!(recover_history(&context, &bad_records).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
}
