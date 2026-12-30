//! Storage and transaction boundary for persisted conversation state (`social-v2.json`) behind
//! the social gate (`locks/social-v2.lock`).

use crate::console_auth::{credential_digest, credential_eq, decode_digest, digests_equal};
use crate::runtime::{runtime_io_error, PathIntent, RuntimeArea, RuntimeContext};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::path::Path;
use std::time::{Duration, Instant};

pub(crate) const FILE: &str = "social-v2.json";

const CONVERSATIONS: &str = "conversations";
const AGENT_TOKEN: &str = "agentToken";
const UNREAD: &str = "unread";
const MODEL_SEEN_SEQS: &str = "modelSeenSeqs";
const WAKE_CONFIG: &str = "wakeConfig";
const ENGAGED_AT: &str = "engagedAt";
const PRE_SLEEP_WAIT_SATISFIED_AT: &str = "preSleepWaitSatisfiedAt";
const PRE_SLEEP_WAIT_OBSERVED_AT: &str = "preSleepWaitObservedAt";
const PRE_SLEEP_WAIT_ACCUM_MS: &str = "preSleepWaitAccumMs";
const WAKE_TIMES: &str = "wakeTimes";
const DIRECTED_WAKE_TIMES: &str = "directedWakeTimes";
const LAST_WAKE_REASON: &str = "lastWakeReason";
const BOOTSTRAP_SENT: &str = "bootstrapSent";
const LAST_ACTION_AT: &str = "lastActionAt";
const LAST_AI_REPLY_AT: &str = "lastAiReplyAt";
const TURN_BUDGET_ENDED: &str = "turnBudgetEnded";
const CLOSING_SEEN_CONFIRMED_AT: &str = "closingSeenConfirmedAt";
const CLOSING_MISSES: &str = "closingMisses";
const PENDING_WAKE_ROLLBACK: &str = "pendingWakeRollback";
const PENDING_WAKE_REPAIR: &str = "pendingWakeRepair";
const UNANSWERED_REACH_OUTS: &str = "unansweredReachOuts";
const LAST_REACH_OUT_TARGET: &str = "lastReachOutTarget";
const REACH_OUT_PENDING: &str = "reachOutPending";

const WAKE_LIFECYCLE_FIELDS: [&str; 18] = [
    ENGAGED_AT,
    PRE_SLEEP_WAIT_SATISFIED_AT,
    PRE_SLEEP_WAIT_OBSERVED_AT,
    PRE_SLEEP_WAIT_ACCUM_MS,
    WAKE_TIMES,
    DIRECTED_WAKE_TIMES,
    LAST_WAKE_REASON,
    BOOTSTRAP_SENT,
    LAST_ACTION_AT,
    LAST_AI_REPLY_AT,
    TURN_BUDGET_ENDED,
    CLOSING_SEEN_CONFIRMED_AT,
    CLOSING_MISSES,
    PENDING_WAKE_ROLLBACK,
    PENDING_WAKE_REPAIR,
    UNANSWERED_REACH_OUTS,
    LAST_REACH_OUT_TARGET,
    REACH_OUT_PENDING,
];

pub(crate) const SOCIAL_STATE_GATE: &str = "locks/social-v2.lock";
/// Upper bound on how long a writer queues for `locks/social-v2.lock` before returning 503.
///
/// Lock order:
/// 1. `closed_agent::lock` (outermost, when held by access/owner handlers)
/// 2. Per-request unique `locks/observation-wait-*.lock` (`WaitLease::live` in `console.rs`,
///    acquired before `WaitLease::publish` enters `update_document`; unique per wait generation
///    so no writer blocks on it, and `observation_wait_turn` only performs a non-blocking probe)
/// 3. `SOCIAL_STATE_GATE` (`locks/social-v2.lock`). Trait migration takes the migration
///    and shared restore gates first, drops its memory connection, then tries this gate once.
/// 4. Selected store/coordination locks and in-process leaf mutexes: `locks/authority.lock`,
///    `locks/settings-store.lock`, `locks/personas.lock`, `data/evolution.db`,
///    `locks/schedule.lock`, `wait_leases()` (inspected only as a non-I/O
///    leaf check via `WaitLease::still_current()` inside `WaitLease::publish`; `WaitLease::drop`
///    drops both `live` and the social gate before taking `wait_leases()`), and in-process agent
///    receipt/grant mutexes (`receipt_store`, `snapshot_grants`, `urgent_delivery_store`).
///
/// Work performed under `SOCIAL_STATE_GATE`: `acquire_social_state_lock` reads runtime config
/// (`load_console_proof_config`) and rechecks `console_authority`; document updates perform `social-v2.json`
/// read/atomic-replace and lower-ranked selected store reads/writes (such as session/turn-ledger
/// cleanup on reset). Nothing acquires an outer lock, sleeps, waits on channels, or performs
/// network/gateway I/O while holding `SOCIAL_STATE_GATE`.
pub(crate) const SOCIAL_STATE_GATE_WAIT: Duration = Duration::from_secs(5);

fn is_reserved_typed_field(name: &str) -> bool {
    matches!(
        name,
        AGENT_TOKEN | UNREAD | MODEL_SEEN_SEQS | WAKE_CONFIG
    ) || WAKE_LIFECYCLE_FIELDS.contains(&name)
}

fn reorder_map(order: &[String], mut entries: Map<String, Value>) -> Map<String, Value> {
    if order.is_empty() {
        return entries;
    }
    let mut out = Map::with_capacity(entries.len());
    for key in order {
        if let Some(value) = entries.remove(key) {
            out.insert(key.clone(), value);
        }
    }
    for (key, value) in entries {
        out.insert(key, value);
    }
    out
}

fn strip_receipts_in_map(conversations: &mut Map<String, Value>) {
    for conversation in conversations.values_mut().filter_map(Value::as_object_mut) {
        conversation.remove(MODEL_SEEN_SEQS);
    }
}

pub(crate) type Failure = (u16, String);

const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

/// Parse a JSON number as a JS safe integer (`-(2^53 - 1)..=(2^53 - 1)`), accepting whole floats
/// such as `1.0`.
pub(crate) fn js_safe_integer(value: &Value) -> Option<i64> {
    if let Some(integer) = value.as_i64() {
        return (-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER)
            .contains(&integer)
            .then_some(integer);
    }
    if let Some(integer) = value.as_u64() {
        return (integer <= MAX_SAFE_INTEGER as u64).then_some(integer as i64);
    }
    value.as_f64().and_then(|number| {
        (number.is_finite()
            && number.fract() == 0.0
            && number >= -(MAX_SAFE_INTEGER as f64)
            && number <= MAX_SAFE_INTEGER as f64)
            .then_some(number as i64)
    })
}

pub(crate) fn str_of(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

pub(crate) fn num_of(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok().map(|f| f as i64).unwrap_or(0),
        _ => 0,
    }
}

/// Non-reversible identity stored in turn and send records.
pub(crate) fn token_epoch(token: &str) -> String {
    let digest = Sha256::digest(token.as_bytes());
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// Non-reversible ownership marker persisted when recovery or turn cancellation rotates a token.
pub(crate) fn wake_repair_marker(turn_id: &str, new_epoch: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(format!("her-wake-repair:v1:{turn_id}:{new_epoch}").as_bytes());
    hasher.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn token_epoch_matches(token: &str, epoch: &str) -> bool {
    !token.is_empty()
        && decode_digest::<8>(epoch).is_some_and(|expected| {
            let digest = credential_digest(token);
            digests_equal(&expected, digest.first_chunk::<8>().unwrap())
        })
}

/// A fresh agent token from two OS-seeded ids.
pub(crate) fn fresh_agent_token() -> String {
    format!(
        "{}{}",
        crate::turn_ledger::mint_id(""),
        crate::turn_ledger::mint_id("")
    )
}

/// Typed unread message entry inside a conversation's `unread` array, preserving all stored and
/// unknown fields (including numeric spellings such as `1.0` or unsafe seqs) across round-trips.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct UnreadMessage {
    fields: Map<String, Value>,
}

impl UnreadMessage {
    pub(crate) fn from_value(value: &Value) -> Option<Self> {
        value.as_object().cloned().map(|fields| Self { fields })
    }

    pub(crate) fn to_value(&self) -> Value {
        Value::Object(self.fields.clone())
    }

    pub(crate) fn safe_seq(&self) -> Option<i64> {
        self.fields.get("seq").and_then(js_safe_integer)
    }

    pub(crate) fn raw_i64_seq(&self) -> Option<i64> {
        self.fields
            .get("seq")
            .and_then(|seq| seq.as_i64().or_else(|| js_safe_integer(seq)))
    }

    pub(crate) fn sender(&self) -> Option<&str> {
        self.fields.get("sender").and_then(Value::as_str)
    }

    pub(crate) fn user_id_scalar(&self) -> Option<String> {
        self.fields
            .get("userId")
            .filter(|v| !v.is_null())
            .map(|v| str_of(Some(v)))
            .filter(|s| !s.is_empty())
    }

    pub(crate) fn text(&self) -> Option<&str> {
        self.fields.get("text").and_then(Value::as_str)
    }

    pub(crate) fn time(&self) -> Option<i64> {
        self.fields.get("time").map(|v| num_of(Some(v)))
    }

    pub(crate) fn is_self(&self) -> bool {
        self.fields.get("isSelf").and_then(Value::as_bool) == Some(true)
    }

    pub(crate) fn message_id(&self) -> Option<&Value> {
        self.fields.get("messageId")
    }

    pub(crate) fn media(&self) -> Option<&[Value]> {
        self.fields
            .get("media")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
    }

    pub(crate) fn forward_ids(&self) -> Option<&[Value]> {
        self.fields
            .get("forwardIds")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
    }

    pub(crate) fn field(&self, name: &str) -> Option<&Value> {
        self.fields.get(name)
    }

    pub(crate) fn set_field(&mut self, name: &str, value: Value) {
        self.fields.insert(name.to_string(), value);
    }

    pub(crate) fn remove_field(&mut self, name: &str) {
        self.fields.remove(name);
    }

    pub(crate) fn remove_full_text(&mut self) {
        self.fields.remove("fullText");
    }
}

/// A principal must be the exact decimal spelling that the bridge uses for QQ ids.
pub(crate) fn canonical_member_id(id: &str) -> bool {
    !id.starts_with('0')
        && id.bytes().all(|b| b.is_ascii_digit())
        && id.parse::<i64>().is_ok_and(|n| (1..=MAX_SAFE_INTEGER).contains(&n))
}

/// Reach-out keeps only the most recently observed ids and times, independent of affinity.
pub(crate) fn record_member_seen(fields: &mut Map<String, Value>, id: &str, at: i64) {
    if !canonical_member_id(id) || at <= 0 {
        return;
    }
    let Some(seen) = fields
        .entry("memberLastSeenAt")
        .or_insert_with(|| json!({}))
        .as_object_mut()
    else {
        return;
    };
    if seen.get(id).and_then(Value::as_i64).is_none_or(|prev| prev < at) {
        seen.insert(id.to_string(), json!(at));
    }
    while seen.len() > 50 {
        let Some(oldest) = seen.iter().min_by_key(|(_, at)| at.as_i64()).map(|(id, _)| id.clone()) else {
            break;
        };
        seen.shift_remove(&oldest);
    }
}

/// Durable pending wake rollback payload stored on a conversation when a rollback cannot be
/// applied immediately (or recovered across restarts).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PendingWakeRollback {
    pub at: i64,
    pub previous: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retire_token: Option<String>,
}

/// Typed `wakeConfig.triggers` record preserving unknown keys, numeric spellings, and key order.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct WakeTriggersRecord {
    fields: Map<String, Value>,
}

impl WakeTriggersRecord {
    pub(crate) fn from_value(value: &Value) -> Option<Self> {
        value.as_object().cloned().map(|fields| Self { fields })
    }

    pub(crate) fn to_value(&self) -> Value {
        Value::Object(self.fields.clone())
    }

    fn bool_flag(&self, name: &str) -> bool {
        self.fields
            .get(name)
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    pub(crate) fn at_mention(&self) -> bool {
        self.bool_flag("atMention")
    }

    pub(crate) fn name_mention(&self) -> bool {
        self.bool_flag("nameMention")
    }

    pub(crate) fn question(&self) -> bool {
        self.bool_flag("question")
    }

    pub(crate) fn poke(&self) -> bool {
        self.bool_flag("poke")
    }

    pub(crate) fn any_message(&self) -> bool {
        self.bool_flag("anyMessage")
    }

    pub(crate) fn probability(&self) -> f64 {
        self.fields
            .get("probability")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
    }

    pub(crate) fn keywords(&self) -> Vec<String> {
        self.fields
            .get("keywords")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(crate) fn keywords_raw(&self) -> Value {
        self.fields.get("keywords").cloned().unwrap_or(Value::Null)
    }

    pub(crate) fn set_keywords_raw(&mut self, value: Value) {
        self.fields.insert("keywords".to_string(), value);
    }

    #[cfg(test)]
    pub(crate) fn drop_names(&self) -> Vec<String> {
        self.fields
            .get("dropNames")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(crate) fn drop_names_raw(&self) -> Value {
        self.fields.get("dropNames").cloned().unwrap_or(Value::Null)
    }

    pub(crate) fn set_drop_names_raw(&mut self, value: Value) {
        self.fields.insert("dropNames".to_string(), value);
    }

    pub(crate) fn speaker_ids(&self) -> Vec<i64> {
        self.fields
            .get("speakerIds")
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(Value::as_i64).collect())
            .unwrap_or_default()
    }

    pub(crate) fn speaker_id_count(&self) -> usize {
        self.fields
            .get("speakerIds")
            .and_then(Value::as_array)
            .map_or(0, Vec::len)
    }

    pub(crate) fn has_any_trigger(&self) -> bool {
        self.at_mention()
            || self.name_mention()
            || self.poke()
            || self.question()
            || self.any_message()
            || !self
                .fields
                .get("keywords")
                .and_then(Value::as_array)
                .is_none_or(Vec::is_empty)
            || self.probability() > 0.0
            || self.speaker_id_count() > 0
    }
}

/// Typed `wakeConfig` record for a reserved2 conversation, preserving unknown fields, `null` vs
/// omitted distinctions, numeric spellings, and key insertion order across JSON round-trips.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct WakeConfigRecord {
    fields: Map<String, Value>,
}

impl WakeConfigRecord {
    pub(crate) fn from_value(value: &Value) -> Option<Self> {
        value.as_object().cloned().map(|fields| Self { fields })
    }

    pub(crate) fn to_value(&self) -> Value {
        Value::Object(self.fields.clone())
    }

    pub(crate) fn mode(&self) -> Option<&str> {
        self.fields.get("mode").and_then(Value::as_str)
    }

    pub(crate) fn is_active(&self) -> bool {
        self.mode() == Some("active")
    }

    pub(crate) fn infinite(&self) -> Option<bool> {
        self.fields.get("infinite").and_then(Value::as_bool)
    }

    pub(crate) fn is_infinite(&self) -> bool {
        self.infinite().unwrap_or(true)
    }

    pub(crate) fn is_infinite_false(&self) -> bool {
        self.infinite() == Some(false)
    }

    pub(crate) fn set_infinite(&mut self, value: bool) {
        self.fields
            .insert("infinite".to_string(), Value::Bool(value));
    }

    pub(crate) fn sleep_until(&self) -> Option<&str> {
        self.fields.get("sleepUntil").and_then(Value::as_str)
    }

    pub(crate) fn sleep_until_ms(&self) -> Option<i64> {
        self.sleep_until().and_then(crate::wake::parse_iso_ms)
    }

    pub(crate) fn sleep_until_is_null(&self) -> bool {
        self.fields.get("sleepUntil").is_none_or(Value::is_null)
    }

    pub(crate) fn sleep_until_is_string(&self) -> bool {
        self.fields.get("sleepUntil").is_some_and(Value::is_string)
    }

    pub(crate) fn sleep_until_raw(&self) -> Value {
        self.fields
            .get("sleepUntil")
            .cloned()
            .unwrap_or(Value::Null)
    }

    pub(crate) fn set_sleep_until(&mut self, iso: impl Into<String>) {
        self.fields
            .insert("sleepUntil".to_string(), Value::String(iso.into()));
    }

    pub(crate) fn set_sleep_until_null(&mut self) {
        self.fields.insert("sleepUntil".to_string(), Value::Null);
    }

    pub(crate) fn set_sleep_until_raw(&mut self, value: Value) {
        self.fields.insert("sleepUntil".to_string(), value);
    }

    pub(crate) fn sleep_retired(&self) -> bool {
        self.fields.get("sleepRetired").and_then(Value::as_bool) == Some(true)
    }

    pub(crate) fn set_sleep_retired(&mut self, retired: bool) {
        self.fields
            .insert("sleepRetired".to_string(), Value::Bool(retired));
    }

    pub(crate) fn clear_sleep_retired(&mut self) {
        self.fields.remove("sleepRetired");
    }

    pub(crate) fn triggers(&self) -> WakeTriggersRecord {
        self.fields
            .get("triggers")
            .and_then(WakeTriggersRecord::from_value)
            .unwrap_or_default()
    }

    pub(crate) fn set_triggers(&mut self, triggers: WakeTriggersRecord) {
        self.fields
            .insert("triggers".to_string(), triggers.to_value());
    }

    pub(crate) fn mutate_triggers(&mut self, f: impl FnOnce(&mut WakeTriggersRecord)) {
        let mut tr = self.triggers();
        f(&mut tr);
        self.set_triggers(tr);
    }

    pub(crate) fn last_wake_at(&self) -> Option<i64> {
        self.fields.get("lastWakeAt").and_then(Value::as_i64)
    }

    pub(crate) fn last_wake_at_raw(&self) -> Value {
        self.fields
            .get("lastWakeAt")
            .cloned()
            .unwrap_or(Value::Null)
    }

    pub(crate) fn set_last_wake_at(&mut self, at: i64) {
        self.fields.insert("lastWakeAt".to_string(), json!(at));
    }

    pub(crate) fn set_last_wake_at_raw(&mut self, value: Value) {
        self.fields.insert("lastWakeAt".to_string(), value);
    }

    #[cfg(test)]
    pub(crate) fn wake_count(&self) -> i64 {
        self.fields
            .get("wakeCount")
            .and_then(Value::as_i64)
            .unwrap_or(0)
    }

    pub(crate) fn wake_count_raw(&self) -> Value {
        self.fields.get("wakeCount").cloned().unwrap_or(Value::Null)
    }

    pub(crate) fn set_wake_count(&mut self, count: i64) {
        self.fields.insert("wakeCount".to_string(), json!(count));
    }

    pub(crate) fn set_wake_count_raw(&mut self, value: Value) {
        self.fields.insert("wakeCount".to_string(), value);
    }

    pub(crate) fn no_action_count(&self) -> u64 {
        self.fields
            .get("noActionCount")
            .and_then(Value::as_u64)
            .unwrap_or(0)
    }

    pub(crate) fn no_action_count_truthy_value(&self) -> Value {
        self.fields
            .get("noActionCount")
            .filter(|v| crate::social_state::js_truthy(v))
            .cloned()
            .unwrap_or_else(|| json!(0))
    }

    pub(crate) fn set_no_action_count(&mut self, count: u64) {
        self.fields
            .insert("noActionCount".to_string(), json!(count));
    }

    pub(crate) fn confirmed_at(&self) -> Option<i64> {
        self.fields.get("confirmedAt").and_then(Value::as_i64)
    }

    pub(crate) fn confirmed_at_raw(&self) -> Value {
        self.fields
            .get("confirmedAt")
            .cloned()
            .unwrap_or(Value::Null)
    }

    pub(crate) fn set_confirmed_at(&mut self, at: i64) {
        self.fields.insert("confirmedAt".to_string(), json!(at));
    }

    pub(crate) fn confirmed_by(&self) -> Option<&str> {
        self.fields.get("confirmedBy").and_then(Value::as_str)
    }

    pub(crate) fn set_confirmed_by(&mut self, by: impl Into<String>) {
        self.fields
            .insert("confirmedBy".to_string(), Value::String(by.into()));
    }

    pub(crate) fn batch_window_ms(&self) -> Option<i64> {
        self.fields.get("batchWindowMs").and_then(Value::as_i64)
    }

    pub(crate) fn remove_inherits_keywords(&mut self) {
        self.fields.remove("inheritsKeywords");
    }

    pub(crate) fn set_custom_keywords_for(&mut self, value: Value) {
        self.fields.insert("customKeywordsFor".to_string(), value);
    }

    pub(crate) fn is_sleeping(&self) -> bool {
        !(self.is_active() || self.triggers().any_message())
    }

    pub(crate) fn to_wake_config(&self) -> crate::wake::WakeConfig {
        let tr = self.triggers();
        crate::wake::WakeConfig {
            mode_active: self.is_active(),
            infinite: self.is_infinite(),
            sleep_until: self.sleep_until().map(str::to_string),
            at_mention: tr.at_mention(),
            name_mention: tr.name_mention(),
            question_boolean: tr.question(),
            poke: tr.poke(),
            any_message: tr.any_message(),
            probability: tr.probability(),
            keywords: tr.keywords(),
            speaker_ids: tr.speaker_ids(),
            batch_window_ms: self.batch_window_ms(),
        }
    }
}

/// Typed reserved2 conversation-level wake and engagement lifecycle state, preserving omitted vs
/// explicit `0`/`null` values and numeric spellings across JSON round-trips.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct WakeLifecycleState {
    fields: Map<String, Value>,
}

impl WakeLifecycleState {
    fn from_conversation_map(obj: &mut Map<String, Value>) -> Self {
        let mut fields = Map::new();
        for key in WAKE_LIFECYCLE_FIELDS {
            if let Some(value) = obj.remove(key) {
                fields.insert(key.to_string(), value);
            }
        }
        Self { fields }
    }

    fn write_into_map(&self, out: &mut Map<String, Value>) {
        for (key, value) in &self.fields {
            out.insert(key.clone(), value.clone());
        }
    }

    pub(crate) fn engaged_at(&self) -> i64 {
        self.fields
            .get(ENGAGED_AT)
            .and_then(Value::as_i64)
            .unwrap_or(0)
    }

    pub(crate) fn set_engaged_at(&mut self, at: i64) {
        self.fields.insert(ENGAGED_AT.to_string(), json!(at));
    }

    pub(crate) fn pre_sleep_wait_satisfied_at(&self) -> i64 {
        self.fields
            .get(PRE_SLEEP_WAIT_SATISFIED_AT)
            .and_then(Value::as_i64)
            .unwrap_or(0)
    }

    pub(crate) fn set_pre_sleep_wait_satisfied_at(&mut self, at: i64) {
        self.fields
            .insert(PRE_SLEEP_WAIT_SATISFIED_AT.to_string(), json!(at));
    }

    pub(crate) fn pre_sleep_wait_observed_at(&self) -> i64 {
        self.fields
            .get(PRE_SLEEP_WAIT_OBSERVED_AT)
            .and_then(Value::as_i64)
            .unwrap_or(0)
    }

    pub(crate) fn set_pre_sleep_wait_observed_at(&mut self, at: i64) {
        self.fields
            .insert(PRE_SLEEP_WAIT_OBSERVED_AT.to_string(), json!(at));
    }

    pub(crate) fn set_pre_sleep_wait_accum_ms(&mut self, ms: i64) {
        self.fields
            .insert(PRE_SLEEP_WAIT_ACCUM_MS.to_string(), json!(ms));
    }

    pub(crate) fn reset_pre_sleep_wait(&mut self) {
        self.set_pre_sleep_wait_satisfied_at(0);
        self.set_pre_sleep_wait_observed_at(0);
        self.set_pre_sleep_wait_accum_ms(0);
    }

    pub(crate) fn reset_pre_sleep_and_engagement(&mut self) {
        self.reset_pre_sleep_wait();
        self.set_engaged_at(0);
    }

    fn int_list(&self, key: &str) -> Vec<i64> {
        self.fields
            .get(key)
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(Value::as_i64).collect())
            .unwrap_or_default()
    }

    pub(crate) fn wake_times(&self) -> Vec<i64> {
        self.int_list(WAKE_TIMES)
    }

    pub(crate) fn set_wake_times(&mut self, times: Vec<i64>) {
        self.fields.insert(
            WAKE_TIMES.to_string(),
            Value::Array(times.into_iter().map(|t| json!(t)).collect()),
        );
    }

    pub(crate) fn directed_wake_times(&self) -> Vec<i64> {
        self.int_list(DIRECTED_WAKE_TIMES)
    }

    pub(crate) fn set_directed_wake_times(&mut self, times: Vec<i64>) {
        self.fields.insert(
            DIRECTED_WAKE_TIMES.to_string(),
            Value::Array(times.into_iter().map(|t| json!(t)).collect()),
        );
    }

    pub(crate) fn record_wake_time(&mut self, directed: bool, now: i64) {
        let field = if directed {
            DIRECTED_WAKE_TIMES
        } else {
            WAKE_TIMES
        };
        let mut times = self.int_list(field);
        times.push(now);
        times.retain(|at| now - *at < 3_600_000);
        if times.len() > 200 {
            times.drain(..times.len() - 200);
        }
        self.fields.insert(
            field.to_string(),
            Value::Array(times.into_iter().map(|t| json!(t)).collect()),
        );
    }

    pub(crate) fn remove_wake_time(&mut self, at: i64) {
        for field in [WAKE_TIMES, DIRECTED_WAKE_TIMES] {
            if let Some(mut times) = self.fields.get(field).and_then(Value::as_array).cloned() {
                if let Some(idx) = times.iter().rposition(|v| v.as_i64() == Some(at)) {
                    times.remove(idx);
                }
                self.fields.insert(field.to_string(), Value::Array(times));
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn last_wake_reason(&self) -> Option<&str> {
        self.fields.get(LAST_WAKE_REASON).and_then(Value::as_str)
    }

    pub(crate) fn last_wake_reason_value(&self) -> Value {
        self.fields
            .get(LAST_WAKE_REASON)
            .cloned()
            .unwrap_or(Value::Null)
    }

    pub(crate) fn set_last_wake_reason(&mut self, reason: impl Into<String>) {
        self.fields
            .insert(LAST_WAKE_REASON.to_string(), Value::String(reason.into()));
    }

    pub(crate) fn set_last_wake_reason_value(&mut self, value: Value) {
        self.fields.insert(LAST_WAKE_REASON.to_string(), value);
    }

    pub(crate) fn bootstrap_sent(&self) -> bool {
        self.fields.get(BOOTSTRAP_SENT).and_then(Value::as_bool) == Some(true)
    }

    pub(crate) fn set_bootstrap_sent(&mut self, sent: bool) {
        self.fields
            .insert(BOOTSTRAP_SENT.to_string(), Value::Bool(sent));
    }

    pub(crate) fn last_action_at(&self) -> i64 {
        self.fields
            .get(LAST_ACTION_AT)
            .and_then(Value::as_i64)
            .unwrap_or(0)
    }

    pub(crate) fn set_last_action_at(&mut self, at: i64) {
        self.fields.insert(LAST_ACTION_AT.to_string(), json!(at));
    }

    pub(crate) fn last_ai_reply_at(&self) -> i64 {
        self.fields
            .get(LAST_AI_REPLY_AT)
            .and_then(Value::as_i64)
            .unwrap_or(0)
    }

    pub(crate) fn set_last_ai_reply_at(&mut self, at: i64) {
        self.fields.insert(LAST_AI_REPLY_AT.to_string(), json!(at));
    }

    pub(crate) fn turn_budget_ended(&self) -> Option<&str> {
        self.fields.get(TURN_BUDGET_ENDED).and_then(Value::as_str)
    }

    pub(crate) fn set_turn_budget_ended(&mut self, turn: impl Into<String>) {
        self.fields
            .insert(TURN_BUDGET_ENDED.to_string(), Value::String(turn.into()));
    }

    pub(crate) fn closing_seen_confirmed_at(&self) -> Option<&Value> {
        self.fields.get(CLOSING_SEEN_CONFIRMED_AT)
    }

    pub(crate) fn set_closing_seen_confirmed_at(&mut self, confirmed_at: Value) {
        self.fields
            .insert(CLOSING_SEEN_CONFIRMED_AT.to_string(), confirmed_at);
    }

    pub(crate) fn closing_misses(&self) -> u32 {
        self.fields
            .get(CLOSING_MISSES)
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(0)
    }

    pub(crate) fn set_closing_misses(&mut self, misses: u32) {
        if misses == 0 {
            self.fields.remove(CLOSING_MISSES);
        } else {
            self.fields
                .insert(CLOSING_MISSES.to_string(), json!(misses));
        }
    }

    pub(crate) fn pending_wake_rollback(&self) -> Option<PendingWakeRollback> {
        self.fields
            .get(PENDING_WAKE_ROLLBACK)
            .and_then(|v| serde_json::from_value(v.clone()).ok())
    }

    pub(crate) fn set_pending_wake_rollback(&mut self, pending: Option<PendingWakeRollback>) {
        match pending {
            Some(entry) => {
                if let Ok(value) = serde_json::to_value(entry) {
                    self.fields.insert(PENDING_WAKE_ROLLBACK.to_string(), value);
                }
            }
            None => {
                self.fields.remove(PENDING_WAKE_ROLLBACK);
            }
        }
    }

    pub(crate) fn pending_wake_repair(&self) -> Option<&str> {
        self.fields
            .get(PENDING_WAKE_REPAIR)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    }

    pub(crate) fn set_pending_wake_repair(&mut self, marker: Option<String>) {
        match marker.filter(|s| !s.is_empty()) {
            Some(marker) => {
                self.fields
                    .insert(PENDING_WAKE_REPAIR.to_string(), Value::String(marker));
            }
            None => {
                self.fields.remove(PENDING_WAKE_REPAIR);
            }
        }
    }

    pub(crate) fn unanswered_reach_outs(&self) -> u32 {
        self.fields
            .get(UNANSWERED_REACH_OUTS)
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(0)
    }

    pub(crate) fn set_unanswered_reach_outs(&mut self, count: u32) {
        if count == 0 {
            self.fields.remove(UNANSWERED_REACH_OUTS);
        } else {
            self.fields
                .insert(UNANSWERED_REACH_OUTS.to_string(), json!(count));
        }
    }

    pub(crate) fn last_reach_out_target(&self) -> Option<&str> {
        self.fields
            .get(LAST_REACH_OUT_TARGET)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    }

    pub(crate) fn set_last_reach_out_target(&mut self, target: Option<String>) {
        match target.filter(|s| !s.is_empty()) {
            Some(target) => {
                self.fields
                    .insert(LAST_REACH_OUT_TARGET.to_string(), Value::String(target));
            }
            None => {
                self.fields.remove(LAST_REACH_OUT_TARGET);
            }
        }
    }

    pub(crate) fn reach_out_pending(&self) -> bool {
        self.fields.get(REACH_OUT_PENDING).and_then(Value::as_bool) == Some(true)
    }

    pub(crate) fn set_reach_out_pending(&mut self, pending: bool) {
        if pending {
            self.fields
                .insert(REACH_OUT_PENDING.to_string(), Value::Bool(true));
        } else {
            self.fields.remove(REACH_OUT_PENDING);
        }
    }
}

/// Typed conversation record from `social-v2.json` owning `token` (`agentToken`), `generation`
/// (SHA-256 token epoch), `unread` (`unread`), `wake_config`
/// (`wakeConfig`), and `wake_lifecycle` (wake/engagement timestamps and counters), while preserving
/// every other field and insertion order on atomic write.
#[derive(Debug, Clone, Default)]
pub(crate) struct Conversation {
    token_raw: Option<Value>,
    unread: Vec<UnreadMessage>,
    unread_dirty: bool,
    unread_raw: Option<Value>,
    wake_config: Option<WakeConfigRecord>,
    wake_config_dirty: bool,
    wake_config_raw: Option<Value>,
    wake_lifecycle: WakeLifecycleState,
    extra: Map<String, Value>,
    key_order: Vec<String>,
}

impl PartialEq for Conversation {
    fn eq(&self, other: &Self) -> bool {
        self.token_raw == other.token_raw
            && self.unread == other.unread
            && self.unread_dirty == other.unread_dirty
            && self.unread_raw == other.unread_raw
            && self.wake_config == other.wake_config
            && self.wake_config_dirty == other.wake_config_dirty
            && self.wake_config_raw == other.wake_config_raw
            && self.wake_lifecycle == other.wake_lifecycle
            && self.extra == other.extra
    }
}

impl Conversation {
    /// Parse a stored conversation JSON object tolerantly. Non-object values return `None`.
    pub(crate) fn from_value(value: &Value) -> Option<Self> {
        let obj_ref = value.as_object()?;
        let key_order: Vec<String> = obj_ref
            .keys()
            .filter(|k| k.as_str() != MODEL_SEEN_SEQS)
            .cloned()
            .collect();
        let mut obj = obj_ref.clone();
        obj.remove(MODEL_SEEN_SEQS);
        let token_raw = obj.remove(AGENT_TOKEN);
        let unread_raw = obj.remove(UNREAD);
        let unread = unread_raw
            .as_ref()
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(UnreadMessage::from_value)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let wake_config_raw = obj.remove(WAKE_CONFIG);
        let wake_config = wake_config_raw
            .as_ref()
            .and_then(WakeConfigRecord::from_value);
        let wake_lifecycle = WakeLifecycleState::from_conversation_map(&mut obj);
        Some(Self {
            token_raw,
            unread,
            unread_dirty: false,
            unread_raw,
            wake_config,
            wake_config_dirty: false,
            wake_config_raw,
            wake_lifecycle,
            extra: obj,
            key_order,
        })
    }

    pub(crate) fn to_value(&self) -> Value {
        let mut out = self.extra.clone();
        out.remove(MODEL_SEEN_SEQS);
        if let Some(token) = &self.token_raw {
            out.insert(AGENT_TOKEN.to_string(), token.clone());
        }
        if self.unread_dirty {
            out.insert(
                UNREAD.to_string(),
                Value::Array(self.unread.iter().map(UnreadMessage::to_value).collect()),
            );
        } else if let Some(raw) = &self.unread_raw {
            out.insert(UNREAD.to_string(), raw.clone());
        }
        if self.wake_config_dirty {
            if let Some(wc) = &self.wake_config {
                out.insert(WAKE_CONFIG.to_string(), wc.to_value());
            } else if let Some(raw) = &self.wake_config_raw {
                out.insert(WAKE_CONFIG.to_string(), raw.clone());
            }
        } else if let Some(raw) = &self.wake_config_raw {
            out.insert(WAKE_CONFIG.to_string(), raw.clone());
        }
        self.wake_lifecycle.write_into_map(&mut out);
        Value::Object(reorder_map(&self.key_order, out))
    }

    /// A fresh v2 conversation record with default wake configuration, empty message windows and a
    /// new agent token.
    pub(crate) fn new_default(context: &RuntimeContext) -> Self {
        let cfg = context.load_config().unwrap_or_else(|_| json!({}));
        Self::new_with_config(&cfg)
    }

    pub(crate) fn new_with_config(cfg: &Value) -> Self {
        let random = u64::from_str_radix(&crate::turn_ledger::mint_id("")[..8], 16).unwrap_or(0)
            as f64
            / 4_294_967_296.0;
        let wake_config = WakeConfigRecord::from_value(&crate::wake::default_wake_config(
            cfg,
            crate::turn_ledger::now_ms(),
            random,
        ));
        let mut wake_lifecycle = WakeLifecycleState::default();
        wake_lifecycle.set_last_wake_reason("");
        wake_lifecycle.set_last_ai_reply_at(0);
        wake_lifecycle.set_last_action_at(0);
        wake_lifecycle.set_bootstrap_sent(false);
        wake_lifecycle.set_wake_times(Vec::new());
        wake_lifecycle.set_directed_wake_times(Vec::new());
        let mut extra = Map::new();
        extra.insert("recentMessages".to_string(), json!([]));
        extra.insert("sendTimes".to_string(), json!([]));
        Self {
            token_raw: Some(Value::String(fresh_agent_token())),
            unread: Vec::new(),
            unread_dirty: true,
            unread_raw: None,
            wake_config,
            wake_config_dirty: true,
            wake_config_raw: None,
            wake_lifecycle,
            extra,
            key_order: Vec::new(),
        }
    }

    pub(crate) fn has_valid_wake_config_shape(&self) -> bool {
        self.wake_config_raw.is_none() || self.wake_config.is_some()
    }

    pub(crate) fn wake_config(&self) -> Option<&WakeConfigRecord> {
        self.wake_config.as_ref()
    }

    pub(crate) fn wake_config_mut(&mut self) -> &mut WakeConfigRecord {
        self.wake_config_dirty = true;
        self.wake_config
            .get_or_insert_with(WakeConfigRecord::default)
    }

    pub(crate) fn wake_config_value(&self) -> Value {
        self.wake_config
            .as_ref()
            .map(WakeConfigRecord::to_value)
            .unwrap_or_else(|| json!({}))
    }

    pub(crate) fn set_wake_config(&mut self, wc: WakeConfigRecord) {
        self.wake_config = Some(wc);
        self.wake_config_dirty = true;
        self.clear_pending_wake_repair();
    }

    pub(crate) fn set_wake_config_value(&mut self, value: Value) {
        self.wake_config = WakeConfigRecord::from_value(&value);
        self.wake_config_raw = Some(value);
        self.wake_config_dirty = true;
        self.clear_pending_wake_repair();
    }

    pub(crate) fn pending_wake_repair(&self) -> Option<&str> {
        self.wake_lifecycle.pending_wake_repair()
    }

    pub(crate) fn set_pending_wake_repair(&mut self, marker: Option<String>) {
        self.wake_lifecycle.set_pending_wake_repair(marker);
    }

    pub(crate) fn clear_pending_wake_repair(&mut self) {
        self.wake_lifecycle.set_pending_wake_repair(None);
    }

    pub(crate) fn wake_lifecycle(&self) -> &WakeLifecycleState {
        &self.wake_lifecycle
    }

    pub(crate) fn wake_lifecycle_mut(&mut self) -> &mut WakeLifecycleState {
        &mut self.wake_lifecycle
    }

    pub(crate) fn unanswered_reach_outs(&self) -> u32 {
        self.wake_lifecycle.unanswered_reach_outs()
    }

    #[cfg(test)]
    pub(crate) fn set_unanswered_reach_outs(&mut self, count: u32) {
        self.wake_lifecycle.set_unanswered_reach_outs(count);
    }

    pub(crate) fn last_reach_out_target(&self) -> Option<&str> {
        self.wake_lifecycle.last_reach_out_target()
    }

    #[cfg(test)]
    pub(crate) fn set_last_reach_out_target(&mut self, target: Option<String>) {
        self.wake_lifecycle.set_last_reach_out_target(target);
    }

    /// Active nonempty agent token, treating missing, `null`, non-string, and `""` uniformly as
    /// `None`.
    pub(crate) fn token(&self) -> Option<&str> {
        self.token_raw
            .as_ref()
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
    }

    /// The token's SHA-256 generation epoch, if an active token is present.
    pub(crate) fn generation(&self) -> Option<String> {
        self.token().map(token_epoch)
    }

    pub(crate) fn matches_token(&self, presented: &str) -> bool {
        self.token()
            .is_some_and(|expected| credential_eq(expected, presented))
    }

    pub(crate) fn matches_generation(&self, epoch: &str) -> bool {
        epoch.is_empty()
            || self
                .token()
                .is_some_and(|token| token_epoch_matches(token, epoch))
    }

    pub(crate) fn rotate_token(&mut self) -> String {
        let token = fresh_agent_token();
        self.token_raw = Some(Value::String(token.clone()));
        self.clear_pending_wake_repair();
        self.remove_field("revocationFence");
        token
    }

    #[cfg(test)]
    pub(crate) fn set_token(&mut self, token: impl Into<String>) {
        self.token_raw = Some(Value::String(token.into()));
        self.remove_field("revocationFence");
    }

    pub(crate) fn ensure_token(&mut self) -> String {
        match self.token() {
            Some(token) => token.to_string(),
            None => self.rotate_token(),
        }
    }

    pub(crate) fn unread(&self) -> &[UnreadMessage] {
        &self.unread
    }

    pub(crate) fn unread_count(&self) -> usize {
        self.unread.len()
    }

    pub(crate) fn unread_values(&self) -> Vec<Value> {
        self.unread.iter().map(UnreadMessage::to_value).collect()
    }

    pub(crate) fn unread_mut(&mut self) -> &mut Vec<UnreadMessage> {
        self.unread_dirty = true;
        &mut self.unread
    }

    pub(crate) fn push_unread(&mut self, mut message: UnreadMessage, limit: usize) {
        message.remove_full_text();
        let list = self.unread_mut();
        list.push(message);
        if list.len() > limit {
            let excess = list.len() - limit;
            list.drain(..excess);
        }
    }

    pub(crate) fn clear_unread(&mut self) {
        self.unread_dirty = true;
        self.unread.clear();
    }

    /// Drop unread items with `safe_seq <= through` (or all items when `through` is `None`).
    /// Items without a valid safe-integer `seq` are kept when `through` is `Some`, matching JS.
    pub(crate) fn acknowledge_unread(&mut self, through: Option<i64>) -> usize {
        let before = self.unread.len();
        let last_unread = self
            .extra
            .get("lastUnreadSeq")
            .and_then(js_safe_integer)
            .unwrap_or(0);
        match through {
            None => {
                self.clear_unread();
                self.extra
                    .insert("lastReadThroughSeq".to_string(), json!(last_unread));
            }
            Some(seq) => {
                self.unread_mut()
                    .retain(|m| m.safe_seq().map(|s| s > seq).unwrap_or(true));
                let previous = self
                    .extra
                    .get("lastReadThroughSeq")
                    .and_then(js_safe_integer)
                    .unwrap_or(0);
                self.extra
                    .insert("lastReadThroughSeq".to_string(), json!(previous.max(seq)));
            }
        }
        before.saturating_sub(self.unread.len())
    }

    pub(crate) fn member_last_seen(&self) -> impl Iterator<Item = (&str, i64)> {
        self.extra
            .get("memberLastSeenAt")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .filter_map(|(id, time)| {
                let at = time.as_i64()?;
                (canonical_member_id(id) && at > 0).then_some((id.as_str(), at))
            })
    }

    pub(crate) fn note_member_seen(&mut self, id: &str, at: i64) {
        record_member_seen(&mut self.extra, id, at);
    }

    pub(crate) fn field(&self, name: &str) -> Option<&Value> {
        if is_reserved_typed_field(name) {
            return None;
        }
        self.extra.get(name)
    }

    #[cfg(test)]
    pub(crate) fn try_set_field(
        &mut self,
        name: impl Into<String>,
        value: Value,
    ) -> Result<(), Failure> {
        let name = name.into();
        if is_reserved_typed_field(&name) {
            return Err((
                500,
                format!("reserved conversation field `{name}` must use typed accessors"),
            ));
        }
        self.extra.insert(name, value);
        Ok(())
    }

    pub(crate) fn set_field(&mut self, name: impl Into<String>, value: Value) {
        let name = name.into();
        if is_reserved_typed_field(&name) {
            return;
        }
        self.extra.insert(name, value);
    }

    pub(crate) fn remove_field(&mut self, name: &str) -> Option<Value> {
        if is_reserved_typed_field(name) {
            return None;
        }
        self.extra.remove(name)
    }
}

/// Whole `social-v2.json` document preserving top-level unknown fields, key insertion order, and
/// non-migrated keys.
#[derive(Debug, Clone)]
pub(crate) struct SocialDocument {
    paused_raw: Option<Value>,
    reset_epoch_raw: Option<Value>,
    conversations: Map<String, Value>,
    extra: Map<String, Value>,
    key_order: Vec<String>,
}

impl SocialDocument {
    pub(crate) fn empty() -> Self {
        Self {
            paused_raw: None,
            reset_epoch_raw: None,
            conversations: Map::new(),
            extra: Map::new(),
            key_order: Vec::new(),
        }
    }

    pub(crate) fn from_value(value: Value) -> Result<Self, Failure> {
        let Value::Object(mut obj) = value else {
            return Err((500, "runtime data is invalid".to_string()));
        };
        let key_order: Vec<String> = obj.keys().cloned().collect();
        let paused_raw = obj.remove("paused");
        let reset_epoch_raw = obj.remove("resetEpoch");
        let conversations = match obj.remove(CONVERSATIONS) {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(mut map)) => {
                strip_receipts_in_map(&mut map);
                map
            }
            Some(_) => return Err((500, "runtime data is invalid".to_string())),
        };
        Ok(Self {
            paused_raw,
            reset_epoch_raw,
            conversations,
            extra: obj,
            key_order,
        })
    }

    pub(crate) fn into_value(self) -> Value {
        let mut out = self.extra;
        if let Some(paused) = self.paused_raw {
            out.insert("paused".to_string(), paused);
        }
        if let Some(reset_epoch) = self.reset_epoch_raw {
            out.insert("resetEpoch".to_string(), reset_epoch);
        }
        out.insert(CONVERSATIONS.to_string(), Value::Object(self.conversations));
        Value::Object(reorder_map(&self.key_order, out))
    }

    pub(crate) fn pause_from_raw(raw: Option<&Value>) -> Option<bool> {
        match raw {
            None => Some(false),
            Some(value) => value.as_bool(),
        }
    }

    pub(crate) fn verified_pause(&self) -> Result<bool, Failure> {
        Self::pause_from_raw(self.paused_raw.as_ref())
            .ok_or_else(|| (503, "暂停状态无效".to_string()))
    }

    pub(crate) fn paused(&self) -> bool {
        self.paused_raw.as_ref().and_then(Value::as_bool) == Some(true)
    }

    pub(crate) fn set_paused(&mut self, paused: bool) {
        self.paused_raw = Some(Value::Bool(paused));
    }

    pub(crate) fn reset_epoch(&self) -> Value {
        self.reset_epoch_raw.clone().unwrap_or(Value::Null)
    }

    pub(crate) fn has_conversation(&self, key: &str) -> bool {
        self.conversations.contains_key(key)
    }

    pub(crate) fn conversation(&self, key: &str) -> Option<Conversation> {
        self.conversations
            .get(key)
            .and_then(Conversation::from_value)
    }

    pub(crate) fn conversation_or_new_default(
        &self,
        context: &RuntimeContext,
        key: &str,
    ) -> Result<Conversation, Failure> {
        match self.conversations.get(key) {
            None | Some(Value::Null) => Ok(Conversation::new_default(context)),
            Some(existing) => Conversation::from_value(existing)
                .ok_or_else(|| (503, "selected runtime social state is invalid".to_string())),
        }
    }

    pub(crate) fn conversations(&self) -> impl Iterator<Item = (&str, Conversation)> {
        self.conversations
            .iter()
            .filter_map(|(k, v)| Conversation::from_value(v).map(|c| (k.as_str(), c)))
    }

    pub(crate) fn conversation_keys(&self) -> Vec<String> {
        self.conversations.keys().cloned().collect()
    }

    pub(crate) fn is_empty_conversations(&self) -> bool {
        self.conversations.is_empty()
    }

    pub(crate) fn set_conversation(&mut self, key: impl Into<String>, conv: Conversation) {
        self.conversations.insert(key.into(), conv.to_value());
    }

    fn checked_generation(value: &Value) -> Result<Option<String>, String> {
        let conv = value.as_object().ok_or("invalid conversation state")?;
        match conv.get(AGENT_TOKEN) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(token)) => Ok((!token.is_empty()).then(|| token_epoch(token))),
            Some(_) => Err("invalid conversation token".into()),
        }
    }

    /// Partial access repair can still select valid siblings. Never treat
    /// malformed state as evidence that this key had no credential.
    pub(crate) fn session_generation(&self, key: &str) -> Result<Option<String>, String> {
        match self.conversations.get(key) {
            Some(value) => Self::checked_generation(value),
            None => Ok(None),
        }
    }

    /// Inventory reads must not treat a malformed conversation or token as a revoked one.
    pub(crate) fn session_generations(&self) -> Result<std::collections::BTreeMap<String, String>, String> {
        let mut generations = std::collections::BTreeMap::new();
        for (key, value) in &self.conversations {
            if let Some(epoch) = Self::checked_generation(value)? {
                generations.insert(key.clone(), epoch);
            }
        }
        Ok(generations)
    }

    pub(crate) fn active_tokens(&self) -> Vec<String> {
        self.conversations.values()
            .filter_map(|v| v.get(AGENT_TOKEN).and_then(Value::as_str))
            .filter(|token| !token.is_empty())
            .map(str::to_owned)
            .collect()
    }

    pub(crate) fn rotate_all_tokens(&mut self) {
        let keys: Vec<String> = self.conversations.keys().cloned().collect();
        for key in keys {
            if let Some(mut conv) = self.conversation(&key) {
                conv.rotate_token();
                self.set_conversation(key, conv);
            }
        }
    }

    pub(crate) fn replace_all_with_reset(&mut self, kept: Map<String, Value>, reset_epoch: String) {
        self.paused_raw = None;
        self.reset_epoch_raw = Some(Value::String(reset_epoch));
        self.conversations = kept;
        self.extra.clear();
    }
}

/// Typed interface to a runtime's persisted conversation state (`social-v2.json`), serialized
/// under the social gate (`locks/social-v2.lock`).
pub(crate) struct ConversationState<'a> {
    context: &'a RuntimeContext,
}

impl<'a> ConversationState<'a> {
    pub(crate) fn for_runtime(context: &'a RuntimeContext) -> Self {
        Self { context }
    }

    pub(crate) fn read(&self, key: &str) -> Result<Option<Conversation>, Failure> {
        let doc = self.read_document()?;
        Ok(doc.conversation(key))
    }

    /// Browser admission excludes the required agent header and updates the settings
    /// store. For explicit credentials follow restore's credential -> writers -> social
    /// order. Release the social lock before the caller checks the selected database.
    pub(crate) fn read_preview(
        &self,
        key: &str,
        cfg: &Value,
        deadline: Instant,
    ) -> Result<(Option<Conversation>, Option<File>), Failure> {
        let context = self.context;
        let ((_credential, restore), _social) = acquire_after(context, deadline, || {
            let credential = if let Some(proof) = &context.console_authority {
                if matches!(proof, crate::console_auth::ConsoleAuthority::Browser { .. }) {
                    return Err((403, "memory preview requires an agent token".into()));
                }
                let guard = crate::console_auth::credential_mutation_gate(context)
                    .map_err(|error| (503, error))?;
                let current =
                    crate::console_auth::raw_token_config(context).map_err(|error| (503, error))?;
                if current["consoleToken"] != cfg["consoleToken"] {
                    return Err((401, "console credential was revoked".into()));
                }
                proof.recheck(context, &current)?;
                Some(guard)
            } else {
                None
            };
            let restore = crate::restore::writer_gate_shared_within(context, Instant::now())
                .map_err(|error| (503, error))?;
            if crate::restore::recovery_pending(context) {
                return Err((503, crate::restore::RECOVERY_REASON.into()));
            }
            Ok((credential, restore))
        })?;
        Ok((self.read(key)?, restore))
    }

    pub(crate) fn read_document(&self) -> Result<SocialDocument, Failure> {
        let value = read_console_document(self.context)?;
        SocialDocument::from_value(value)
    }

    /// Read `social-v2.json` tolerantly, returning an empty `SocialDocument` when the file is absent.
    pub(crate) fn read_optional_document(&self) -> Result<SocialDocument, Failure> {
        let value = read_optional_document(self.context).map_err(|e| (500, e))?;
        SocialDocument::from_value(value)
    }

    /// Update `key` (creating a minimal empty record if absent) atomically under the social gate.
    pub(crate) fn update<T>(
        &self,
        key: &str,
        f: impl FnOnce(&mut Conversation) -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        self.update_inner(&acquire(self.context)?, key, Conversation::default, f)
    }

    /// Update `key` (initializing with `Conversation::new_default` if absent) atomically under the
    /// social gate.
    pub(crate) fn update_or_init<T>(
        &self,
        key: &str,
        f: impl FnOnce(&mut Conversation) -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        self.update_inner(&acquire(self.context)?, key, || Conversation::new_default(self.context), f)
    }

    pub(crate) fn update_or_init_locked<T>(
        &self,
        gate: &Gate,
        cfg: &Value,
        key: &str,
        f: impl FnOnce(&mut Conversation) -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        self.update_inner(gate, key, || Conversation::new_with_config(cfg), f)
    }

    /// A skipped wake must not republish the document. Only an explicit
    /// administrator request can initialize a missing conversation here.
    pub(crate) fn update_wake_locked<T>(
        &self,
        gate: &Gate,
        key: &str,
        initialize: Option<&Value>,
        f: impl FnOnce(&SocialDocument, Option<&mut Conversation>) -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        let context = self.context.without_read_retries();
        let mut doc = ConversationState::for_runtime(&context).read_document()?;
        let before = match doc.conversations.get(key) {
            None | Some(Value::Null) => None,
            Some(value) => Some(Conversation::from_value(value)
                .ok_or_else(|| (500, "runtime data is invalid".to_string()))?),
        };
        let mut conv = before.clone().or_else(|| initialize.map(Conversation::new_with_config));
        let result = f(&doc, conv.as_mut())?;
        if let Some(updated) = conv.filter(|updated| Some(updated) != before.as_ref()) {
            doc.set_conversation(key, updated);
            let bytes = console_document_bytes(&doc.into_value()).map_err(|error| (500, error))?;
            context.write_social_once(gate, &bytes)
                .map_err(|error| (503, format!("social-state/write: {error}")))?;
        }
        Ok(result)
    }

    fn update_inner<T>(
        &self,
        gate: &Gate,
        key: &str,
        init: impl FnOnce() -> Conversation,
        f: impl FnOnce(&mut Conversation) -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        self.update_document_locked(gate, |doc| {
            let mut conv = match doc.conversations.get(key) {
                None | Some(Value::Null) => init(),
                Some(existing) => Conversation::from_value(existing)
                    .ok_or_else(|| (500, "runtime data is invalid".to_string()))?,
            };
            let result = f(&mut conv)?;
            doc.set_conversation(key, conv);
            Ok(result)
        })
    }

    /// Update `key` only if it already exists as a conversation object, atomically under the
    /// social gate. Returns `Ok(None)` without writing when absent.
    pub(crate) fn update_existing<T>(
        &self,
        key: &str,
        f: impl FnOnce(&mut Conversation) -> Result<T, Failure>,
    ) -> Result<Option<T>, Failure> {
        let _gate = acquire(self.context)?;
        let value = read_console_document(self.context)?;
        let mut doc = SocialDocument::from_value(value)?;
        let Some(mut conv) = doc.conversation(key) else {
            return Ok(None);
        };
        let result = f(&mut conv)?;
        doc.set_conversation(key, conv);
        write_console_document(self.context, &doc.into_value())
            .map_err(|error| (500, format!("social-state/write: {error}")))?;
        Ok(Some(result))
    }

    /// Update the whole `social-v2.json` document atomically under the social gate.
    pub(crate) fn update_document<T>(
        &self,
        f: impl FnOnce(&mut SocialDocument) -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        let gate = acquire(self.context)?;
        self.update_document_locked(&gate, f)
    }

    /// Update the whole `social-v2.json` document under a social gate already held by the caller.
    pub(crate) fn update_document_locked<T>(
        &self,
        _gate: &Gate,
        f: impl FnOnce(&mut SocialDocument) -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        let value = read_console_document(self.context)?;
        let mut doc = SocialDocument::from_value(value)?;
        let result = f(&mut doc)?;
        write_console_document(self.context, &doc.into_value())
            .map_err(|error| (500, format!("social-state/write: {error}")))?;
        Ok(result)
    }
}

// ---------------------------------------------------------------------------
// Token/generation helpers backed by ConversationState
// ---------------------------------------------------------------------------

/// Read the active token using the console's read policy.
pub(crate) fn read_agent_token(
    context: &RuntimeContext,
    key: &str,
) -> Result<Option<String>, String> {
    let conv = ConversationState::for_runtime(context)
        .read(key)
        .map_err(|(_, message)| message)?;
    Ok(conv.and_then(|c| c.token().map(str::to_string)))
}

/// Compare and rotate under the same gate. Return the replacement only when the token matched.
pub(crate) fn revoke_agent_token_if_current(
    context: &RuntimeContext,
    key: &str,
    expected: &str,
) -> Result<Option<String>, String> {
    revoke_agent_token_if_current_for_repair(context, key, expected, None)
}

pub(crate) fn retry_pending_read_outside_gate<T, E>(
    context: &RuntimeContext,
    mut attempt: impl FnMut() -> Result<T, (bool, E)>,
) -> Result<T, E> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
    loop {
        match attempt() {
            Ok(value) => return Ok(value),
            Err((true, _))
                if context.retries_file_reads() && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Err((_, error)) => return Err(error),
        }
    }
}

/// Compare and rotate under the same gate, optionally persisting a one-shot wake repair marker
/// bound to `repair_turn_id` and the newly minted token epoch.
pub(crate) fn apply_token_rotation_for_repair(
    context: &RuntimeContext,
    key: &str,
    conv: &mut Conversation,
    rotating_epoch: &str,
    repair_turn_id: Option<&str>,
    stamp_fence: bool,
) -> Result<String, crate::social_state::access::PendingCheckError> {
    let matched = crate::social_state::access::pending_revokes_epoch(context, key, rotating_epoch)?;
    let replacement = conv.rotate_token();
    match matched {
        crate::social_state::access::PendingEpochMatch::Revoked { pending_ledger_id } => {
            conv.wake_lifecycle_mut().set_bootstrap_sent(false);
            conv.remove_field("engineHandover");
            if stamp_fence {
                if let Some(entry_id) = pending_ledger_id {
                    conv.set_field(
                        "revocationFence",
                        json!({ "id": entry_id, "epoch": token_epoch(&replacement) }),
                    );
                }
            }
        }
        crate::social_state::access::PendingEpochMatch::None => {
            if let Some(turn_id) = repair_turn_id.filter(|id| !id.is_empty()) {
                conv.set_pending_wake_repair(Some(wake_repair_marker(
                    turn_id,
                    &token_epoch(&replacement),
                )));
            }
        }
    }
    Ok(replacement)
}

pub(crate) fn revoke_agent_token_if_current_for_repair(
    context: &RuntimeContext,
    key: &str,
    expected: &str,
    repair_turn_id: Option<&str>,
) -> Result<Option<String>, String> {
    let rotating_epoch = token_epoch(expected);
    retry_pending_read_outside_gate(context, || {
        let mut transient = false;
        let result = ConversationState::for_runtime(context).update_existing(key, |conv| {
            if !conv.matches_token(expected) {
                return Ok(None);
            }
            apply_token_rotation_for_repair(
                context,
                key,
                conv,
                &rotating_epoch,
                repair_turn_id,
                true,
            )
            .map(Some)
            .map_err(|error| {
                transient = error.is_transient();
                (503, error.message())
            })
        });
        result.map_err(|error| (transient, error))
    })
    .map(Option::flatten)
    .map_err(|(_, message)| message)
}

/// Return the token now in force, initializing a missing record or rotating when requested.
pub(crate) fn ensure_or_rotate_agent_token(
    context: &RuntimeContext,
    key: &str,
    rotate: bool,
) -> Result<String, String> {
    retry_pending_read_outside_gate(context, || {
        let mut transient = false;
        let result = ConversationState::for_runtime(context).update_or_init(key, |conv| {
            if rotate {
                if let Some(rotating_epoch) = conv.generation() {
                    apply_token_rotation_for_repair(
                        context,
                        key,
                        conv,
                        &rotating_epoch,
                        None,
                        false,
                    )
                    .map_err(|error| {
                        transient = error.is_transient();
                        (503, error.message())
                    })
                } else {
                    Ok(conv.rotate_token())
                }
            } else {
                Ok(conv.ensure_token())
            }
        });
        result.map_err(|error| (transient, error))
    })
    .map_err(|(_, message)| message)
}

pub(crate) fn read_active_tokens(context: &RuntimeContext) -> Result<Vec<String>, Failure> {
    Ok(ConversationState::for_runtime(context)
        .read_document()?
        .active_tokens())
}

// ---------------------------------------------------------------------------
// Document I/O, startup validation, and gate
// ---------------------------------------------------------------------------

fn read_text(context: &RuntimeContext) -> Result<String, String> {
    let path = context.resolve_path_detailed(RuntimeArea::Data, FILE, PathIntent::ReadFile)?;
    if context.resolve_path_detailed(RuntimeArea::Data, FILE, PathIntent::ReadFile)? != path {
        return Err("path changed class=leaf".into());
    }
    let bytes = fs::read(path).map_err(|e| runtime_io_error("leaf/read", &e))?;
    String::from_utf8(bytes).map_err(|_| "kind=InvalidData class=encoding".to_string())
}

pub(crate) fn validate_startup_document(path: &Path) -> Result<(), &'static str> {
    let text = fs::read_to_string(path).map_err(|_| "runtime data is unavailable")?;
    let state: Value = serde_json::from_str(&text).map_err(|_| "runtime data is invalid")?;
    if !state.is_object() {
        return Err("runtime data is invalid");
    }
    Ok(())
}

pub(crate) const PENDING_HISTORY_CLEAR: &str = "pendingHistoryClear";
pub(crate) const PENDING_GLOBAL_RESET: &str = "pendingGlobalReset";

pub(crate) struct ResetBoundary<'a> {
    pub prior_root: &'a str,
    pub ledger: crate::turn_ledger::GlobalResetSnapshot,
    pub receipt_cutoff: i64,
    pub journal_id: Option<&'a str>,
    pub journal_file: Option<&'a str>,
}

const BOUND_RESET: &str = "reset-j1-";
const FILE_BOUND_RESET: &str = "reset-j2-";
const DECISION_BOUND_RESET: &str = "reset-j3-";

// The ledger stores the epoch independently of the social document. Use a
// typed tuple so key ordering and the mutable publication phase cannot affect
// the commitment. Include the prior decision even when only reset rows remain.
pub(crate) fn bound_reset_prefix(
    prior_root: &str,
    prior: &crate::turn_ledger::GlobalResetSnapshot,
    cutoff: i64,
    journal_id: &str,
    file: Option<&str>,
) -> Result<String, String> {
    let binding = serde_json::to_vec(&(
        prior_root,
        &prior.latest,
        prior.max_seq,
        prior.had_ledger,
        cutoff,
        journal_id,
        file,
    )).map_err(|_| "invalid global reset boundary")?;
    let digest = format!("{:x}", Sha256::digest(binding));
    Ok(format!("{DECISION_BOUND_RESET}{}-", &digest[..24]))
}

// Pending j1 and j2 decisions committed only the journal selection.
fn legacy_reset_prefix(cutoff: i64, journal_id: &str, file: Option<&str>) -> String {
    let (version, binding) = match file {
        Some(file) => (FILE_BOUND_RESET, format!("{cutoff}:{journal_id}:{file}")),
        None => (BOUND_RESET, format!("{cutoff}:{journal_id}")),
    };
    let digest = format!("{:x}", Sha256::digest(binding));
    format!("{version}{}-", &digest[..24])
}

pub(crate) struct PendingReset<'a> {
    pub boundary: Option<ResetBoundary<'a>>,
    pub epoch: &'a str,
    pub at: i64,
    pub wiped: bool,
}

pub(crate) fn pending_reset(state: &Value) -> Result<Option<PendingReset<'_>>, String> {
    let Some(marker) = state.get(PENDING_GLOBAL_RESET) else {
        return Ok(None);
    };
    const INVALID: &str = "invalid global reset marker";
    let epoch = marker["resetEpoch"]
        .as_str()
        .filter(|epoch| !epoch.trim().is_empty())
        .ok_or(INVALID)?;
    let at = marker["resetAt"].as_i64().filter(|at| *at > 0).ok_or(INVALID)?;
    let wiped = match marker.get("wiped") {
        None => false,
        Some(value) => value.as_bool().ok_or(INVALID)?,
    };
    if wiped && state["resetEpoch"].as_str() != Some(epoch) {
        return Err(INVALID.into());
    }
    let boundary = if let Some(value) = marker.get("boundaryV1") {
        let prior_root = value["priorRoot"].as_str().ok_or(INVALID)?;
        let had_ledger = value["hadLedger"].as_bool().ok_or(INVALID)?;
        let max_seq = value["priorGlobalSeq"].as_i64().filter(|n| *n >= 0).ok_or(INVALID)?;
        let receipt_cutoff = value["receiptCutoff"].as_i64().filter(|n| *n >= 0).ok_or(INVALID)?;
        let valid_file = |s: &str| s.strip_prefix("file-").is_some_and(|v| decode_digest::<32>(v).is_some());
        let journal_file = match value.get("journalFile") {
            Some(value) => Some(value.as_str().filter(|s| valid_file(s)).ok_or(INVALID)?),
            None => None,
        };
        let journal_id = match value.get("journalId") {
            Some(value) => {
                let id = value.as_str().ok_or(INVALID)?;
                let tagged = id.strip_prefix("journal-").is_some_and(|s| decode_digest::<12>(s).is_some());
                if (journal_file.is_some() && !tagged)
                    || !(tagged || valid_file(id) || (id == "absent" && receipt_cutoff == 0))
                {
                    return Err(INVALID.into());
                }
                Some(id)
            }
            None if journal_file.is_none() => None,
            None => return Err(INVALID.into()),
        };
        let prior = &value["priorDecision"];
        let latest = if prior.as_bool() == Some(false) {
            None
        } else {
            let id = prior["epoch"].as_str().filter(|v| !v.trim().is_empty() && *v != epoch).ok_or(INVALID)?;
            let seq = prior["seq"].as_i64().filter(|n| *n > 0 && *n == max_seq).ok_or(INVALID)?;
            Some((seq, id.to_owned()))
        };
        if prior_root == epoch || (!had_ledger && max_seq != 0) {
            return Err(INVALID.into());
        }
        let ledger = crate::turn_ledger::GlobalResetSnapshot { latest, max_seq, had_ledger };
        if let Some(id) = journal_id {
            let prefix = if epoch.starts_with(DECISION_BOUND_RESET) {
                bound_reset_prefix(prior_root, &ledger, receipt_cutoff, id, journal_file)?
            } else {
                legacy_reset_prefix(receipt_cutoff, id, journal_file)
            };
            if !epoch.strip_prefix(&prefix).is_some_and(|suffix| decode_digest::<12>(suffix).is_some()) {
                return Err(INVALID.into());
            }
        }
        Some(ResetBoundary {
            prior_root,
            ledger,
            receipt_cutoff,
            journal_id,
            journal_file,
        })
    } else {
        None
    };
    if (epoch.starts_with(BOUND_RESET)
        || epoch.starts_with(FILE_BOUND_RESET)
        || epoch.starts_with(DECISION_BOUND_RESET))
        && boundary.as_ref().is_none_or(|b| b.journal_id.is_none())
    {
        return Err(INVALID.into());
    }
    Ok(Some(PendingReset { epoch, at, wiped, boundary }))
}

fn published(state: Value) -> Result<Value, String> {
    if state.get(PENDING_HISTORY_CLEAR).is_some() {
        return Err("history clear is still in progress".into());
    }
    if pending_reset(&state)?.is_some_and(|pending| !pending.wiped) {
        return Err("global reset is still in progress".into());
    }
    Ok(state)
}

pub(crate) fn read_document(context: &RuntimeContext) -> Result<Value, String> {
    let text = read_text(context)?;
    serde_json::from_str(&text).map_err(|e| {
        format!(
            "social-state/parse kind=InvalidData line={} column={}",
            e.line(),
            e.column()
        )
    }).and_then(published)
}

pub(crate) fn read_optional_document(context: &RuntimeContext) -> Result<Value, String> {
    pending_clear_document(context).and_then(published)
}

/// Only the clear recovery path may inspect an unpublished projection.
pub(crate) fn pending_clear_document(context: &RuntimeContext) -> Result<Value, String> {
    match context.read_optional_text(RuntimeArea::Data, FILE)? {
        Some(text) => serde_json::from_str(&text).map_err(|e| e.to_string()),
        None => Ok(empty_document()),
    }
}

#[cfg(test)]
pub(crate) fn new_conversation(context: &RuntimeContext) -> Value {
    Conversation::new_default(context).to_value()
}

fn empty_document() -> Value {
    json!({ CONVERSATIONS: {} })
}

pub(crate) fn read_console_document(context: &RuntimeContext) -> Result<Value, Failure> {
    let mut state = read_document(context).map_err(|e| (500, format!("social-state/read: {e}")))?;
    if !state.is_object() {
        return Err((500, "runtime data is invalid".to_string()));
    }
    strip_receipts(&mut state);
    Ok(state)
}

pub(crate) fn strip_receipts(state: &mut Value) {
    if let Some(conversations) = state.get_mut(CONVERSATIONS).and_then(Value::as_object_mut) {
        strip_receipts_in_map(conversations);
    }
}

pub(crate) fn write_console_document(
    context: &RuntimeContext,
    state: &Value,
) -> Result<(), String> {
    context.write_atomic(RuntimeArea::Data, FILE, &console_document_bytes(state)?)
}

pub(crate) fn console_document_bytes(state: &Value) -> Result<Vec<u8>, String> {
    let mut state = state.clone();
    strip_receipts(&mut state);
    serde_json::to_vec_pretty(&state).map_err(|e| format!("序列化失败：{e}"))
}

/// Social gate guard for one runtime root (`locks/social-v2.lock`).
pub(crate) struct Gate {
    _file: File,
}

impl std::fmt::Debug for Gate {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Gate").finish_non_exhaustive()
    }
}

#[cfg(test)]
thread_local! {
    static ON_GATE_CONTENTION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn on_gate_contention(notify: impl FnOnce() + 'static) {
    ON_GATE_CONTENTION.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(notify));
    });
}

/// Retry only social contention. Drop every outer guard before waiting and
/// revalidate the complete admission on each attempt against the same deadline.
pub(crate) fn acquire_after<T>(
    context: &RuntimeContext,
    deadline: Instant,
    prepare: impl Fn() -> Result<T, Failure>,
) -> Result<(T, Gate), Failure> {
    let (outer, gate) = acquire_raw_after(context, deadline, prepare)?;
    if gate._file.metadata().map_err(|_| marker_error())?.len() != 0 {
        gate._file.set_len(0).map_err(|_| marker_error())?;
    }
    Ok((outer, gate))
}

fn acquire_raw_after<T>(
    context: &RuntimeContext,
    deadline: Instant,
    prepare: impl Fn() -> Result<T, Failure>,
) -> Result<(T, Gate), Failure> {
    loop {
        let outer = prepare()?;
        match context.open_locked_file(RuntimeArea::Data, SOCIAL_STATE_GATE) {
            Ok(file) => return Ok((outer, Gate { _file: file })),
            Err(error) if error == "runtime file is already locked" => {
                drop(outer);
                #[cfg(test)]
                ON_GATE_CONTENTION.with(|hook| {
                    if let Some(notify) = hook.take() {
                        notify();
                    }
                });
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err((503, "selected runtime social state is busy".into()));
                }
                std::thread::sleep(remaining.min(Duration::from_millis(5)));
            }
            Err(error) => return Err((503, format!("social-state/gate: {error}"))),
        }
    }
}

fn lock_social_state_file(context: &RuntimeContext, wait: Duration) -> Result<File, Failure> {
    let (_, gate) = acquire_after(context, Instant::now() + wait, || Ok(()))?;
    Ok(gate._file)
}

/// Acquire `locks/social-v2.lock` with bounded retry. If `context.console_authority` is present,
/// recheck it under the gate so a request whose credential rotated while waiting commits nothing.
fn acquire_social_state_lock(context: &RuntimeContext, wait: Duration) -> Result<File, Failure> {
    let file = lock_social_state_file(context, wait)?;
    if let Some(proof) = &context.console_authority {
        let cfg = context
            .load_console_proof_config()
            .map_err(|_| (503, "runtime config is unavailable".to_string()))?;
        proof.recheck(context, &cfg)?;
    }
    Ok(file)
}

/// Acquire the selected runtime's social gate (`locks/social-v2.lock`).
pub(crate) fn acquire(context: &RuntimeContext) -> Result<Gate, Failure> {
    let file = acquire_social_state_lock(context, SOCIAL_STATE_GATE_WAIT)?;
    Ok(Gate { _file: file })
}

/// A short read of settings must not hold restore or social locks. The
/// existing social gate serializes configuration writers and revocation.
/// Place a one-use marker in that gate before reading. Any intervening writer
/// invalidates it, even if the writer finishes during the read.
/// No process holds the file while waiting on SQLite.
pub(crate) struct PolicyRead {
    marker: Vec<u8>,
    config: crate::runtime::ConfigStamp,
    browser: Option<std::ops::Range<i64>>,
}

impl PolicyRead {
    pub(crate) fn begin(
        context: &RuntimeContext,
        deadline: Instant,
        read: impl FnOnce() -> Result<Value, Failure>,
    ) -> Result<(Self, Value), Failure> {
        use std::io::{Read, Write};
        // Readers of the same policy share the marker. Otherwise simultaneous
        // preflights could keep invalidating each other without a single write.
        let mut marker = crate::turn_ledger::mint_id("read-").into_bytes();
        {
            let (_, mut gate) = acquire_raw_after(context, deadline, || Ok(()))?;
            match gate._file.metadata().map_err(|_| marker_error())?.len() {
                0 => gate._file.write_all(&marker).map_err(|_| marker_error())?,
                size if size == marker.len() as u64 => {
                    gate._file.read_exact(&mut marker).map_err(|_| marker_error())?;
                }
                _ => return Err(marker_error()),
            }
        }
        let config = context.config_stamp().map_err(|e| (503, e.into()))?;
        let cfg = read()?;
        let browser = match &context.console_authority {
            Some(proof) => proof.recheck_for_preflight(context, &cfg)?,
            None => None,
        };
        Ok((Self { marker, config, browser }, cfg))
    }

    /// Called after restore exclusion. Never wait here. A competing writer
    /// forces a complete retry after releasing all guards.
    pub(crate) fn try_finish(
        self,
        context: &RuntimeContext,
    ) -> Result<Option<Gate>, Failure> {
        use std::io::Read;
        let mut file = match context.open_locked_file(RuntimeArea::Data, SOCIAL_STATE_GATE) {
            Ok(file) => file,
            Err(error) if error == "runtime file is already locked" => return Ok(None),
            Err(error) => return Err((503, format!("social-state/gate: {error}"))),
        };
        if file.metadata().map_err(|_| marker_error())?.len() != self.marker.len() as u64 {
            return Ok(None);
        }
        let mut observed = vec![0; self.marker.len()];
        file.read_exact(&mut observed).map_err(|_| marker_error())?;
        if observed != self.marker {
            return Ok(None);
        }
        file.set_len(0).map_err(|_| marker_error())?;
        if context.config_stamp().map_err(|e| (503, e.into()))? != self.config {
            return Ok(None);
        }
        if let Some(proof) = &context.console_authority {
            let current = crate::console_auth::raw_token_config(context).map_err(|e| (503, e))?;
            if let crate::console_auth::ConsoleAuthority::Browser { token_digest, grant } = proof {
                let token = crate::console_auth::checked_console_token(context, &current)?;
                if !self.browser.is_some_and(|range| range.contains(&crate::parity_clock::now_ms()))
                    || token.is_empty()
                    || !digests_equal(token_digest, &credential_digest(&token))
                    || crate::console_auth::restore_generation(context).map_err(|e| (503, e))?
                        != Some(grant.restore_generation)
                {
                    return Err((401, "console credential was revoked".into()));
                }
            } else {
                proof.recheck(context, &current)?;
            }
        }
        Ok(Some(Gate { _file: file }))
    }
}

fn marker_error() -> Failure {
    (503, "social policy preflight unavailable".into())
}

/// Trait cleanup must not queue behind another social writer while holding the restore gate.
/// Keep the same console authority recheck as a normal acquisition.
pub(crate) fn try_acquire(context: &RuntimeContext) -> Result<Gate, Failure> {
    let file = acquire_social_state_lock(context, Duration::ZERO)?;
    Ok(Gate { _file: file })
}

/// Acquire the social gate for the selected runtime.
pub(crate) fn acquire_config_gate(context: &RuntimeContext) -> Result<Option<Gate>, Failure> {
    acquire(context).map(Some)
}

/// Raw document read-modify-write under the social gate for callers migrating remaining
/// non-conversation-scoped or unmigrated fields.
#[cfg(test)]
pub(crate) fn update_raw<T>(
    context: &RuntimeContext,
    update: impl FnOnce(&mut Value) -> Result<T, Failure>,
) -> Result<T, Failure> {
    let _gate = acquire(context)?;
    let mut state = read_console_document(context)?;
    let result = update(&mut state)?;
    write_console_document(context, &state)
        .map_err(|error| (500, format!("social-state/write: {error}")))?;
    Ok(result)
}

#[cfg(test)]
pub(crate) fn update_selected_raw<T>(
    context: &RuntimeContext,
    update: impl FnOnce(&mut Value) -> Result<T, Failure>,
) -> Result<(Value, T), Failure> {
    let _gate = acquire(context)?;
    let mut state = read_console_document(context)?;
    let result = update(&mut state)?;
    write_console_document(context, &state)
        .map_err(|error| (500, format!("social-state/write: {error}")))?;
    Ok((state, result))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::tests::runtime_fixture;
    use std::sync::mpsc;

    fn state_fixture() -> crate::runtime::tests::FixtureRoot {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../.test-fixtures")
            .join(crate::turn_ledger::mint_id("conversation-state-"));
        runtime_fixture(
            root,
            &json!({"consoleToken": "fixture-token"}),
            &json!({
                "dsh": "http://127.0.0.1:1",
                "model": "http://127.0.0.1:2",
                "onebot": "http://127.0.0.1:3"
            }),
        )
    }

    #[test]
    fn policy_read_allows_overlapping_readers_until_the_first_publication() {
        let fixture = state_fixture();
        let context = RuntimeContext::from_root(&fixture.0).unwrap();
        let begin = || {
            PolicyRead::begin(&context, Instant::now(), || Ok(json!({}))).unwrap().0
        };
        let first = begin();
        let second = begin();
        let gate = first.try_finish(&context).unwrap().expect("overlapping policy reads must reach a first publication");
        drop(gate);
        assert!(second.try_finish(&context).unwrap().is_none());
        let next = begin();
        drop(try_acquire(&context).unwrap());
        assert!(next.try_finish(&context).unwrap().is_none());
        assert!(begin().try_finish(&context).unwrap().is_some());
    }

    #[test]
    fn token_reads_tolerate_missing_and_malformed_fields() {
        let fixture = state_fixture();
        let context = RuntimeContext::from_root(&fixture.0).unwrap();
        update_raw(&context, |state| {
            state["conversations"] = json!({
                "group:1": {"agentToken": {"old": true}},
                "group:2": {"agentToken": ""},
                "group:3": {"agentToken": "fixture-live-token"},
                "group:4": {"custom": true},
                "group:5": {"agentToken": null},
                "group:6": false
            });
            Ok(())
        })
        .unwrap();
        let state = ConversationState::for_runtime(&context);
        for key in [
            "group:1", "group:2", "group:4", "group:5", "group:6", "group:7",
        ] {
            assert!(
                read_agent_token(&context, key).unwrap().is_none(),
                "only a nonempty string is an active token"
            );
            assert!(
                state
                    .read(key)
                    .unwrap()
                    .and_then(|c| c.generation())
                    .is_none(),
                "inactive or missing tokens must have no generation"
            );
        }
        assert_eq!(
            read_agent_token(&context, "group:3").unwrap().as_deref(),
            Some("fixture-live-token"),
            "a stored string token remains readable"
        );
        assert_eq!(
            state.read("group:3").unwrap().unwrap().generation(),
            Some(token_epoch("fixture-live-token"))
        );
    }

    #[test]
    fn token_rotation_preserves_unrelated_state() {
        let fixture = state_fixture();
        let context = RuntimeContext::from_root(&fixture.0).unwrap();
        let key = "group:1";
        update_raw(&context, |state| {
            state["custom"] = json!({"keep": true});
            state["conversations"] = json!({
                "group:1": {"agentToken": false, "custom": {"keep": [1, 2]}},
                "group:2": {"custom": "other record"}
            });
            Ok(())
        })
        .unwrap();
        let token = ensure_or_rotate_agent_token(&context, key, false).unwrap();
        assert_eq!(
            ensure_or_rotate_agent_token(&context, key, false).unwrap(),
            token,
            "an existing usable token is kept unless rotation is requested"
        );
        let replacement = revoke_agent_token_if_current(&context, key, &token)
            .unwrap()
            .unwrap();
        assert_ne!(replacement, token);
        assert_eq!(
            read_console_document(&context).unwrap(),
            json!({
                "custom": {"keep": true},
                "conversations": {
                    "group:1": {"agentToken": replacement, "custom": {"keep": [1, 2]}},
                    "group:2": {"custom": "other record"}
                }
            }),
            "token rotation must preserve all unrelated state"
        );
    }

    #[test]
    fn stale_token_cannot_revoke_replacement() {
        let fixture = state_fixture();
        let context = RuntimeContext::from_root(&fixture.0).unwrap();
        let key = "group:1";
        let token = ensure_or_rotate_agent_token(&context, key, false).unwrap();
        let replacement = ensure_or_rotate_agent_token(&context, key, true).unwrap();
        assert_ne!(replacement, token);
        assert!(
            revoke_agent_token_if_current(&context, key, &token)
                .unwrap()
                .is_none(),
            "an obsolete token must not rotate its replacement"
        );
        assert_eq!(read_agent_token(&context, key).unwrap(), Some(replacement));
    }

    #[test]
    fn token_epoch_keeps_wire_identity() {
        assert_eq!(
            token_epoch("abc"),
            "ba7816bf8f01cfea",
            "the token epoch must keep its stored SHA-256 prefix"
        );
    }

    #[test]
    fn tolerant_parsing_and_unknown_field_preservation_round_trip() {
        let fixture = state_fixture();
        let context = RuntimeContext::from_root(&fixture.0).unwrap();
        let unsafe_seq: i64 = 9_007_199_254_740_992;
        update_raw(&context, |state| {
            *state = json!({
                "topUnknown": {"nested": [1, "x"]},
                "conversations": {
                    "group:1": {
                        "agentToken": "tok-1",
                        "wakeConfig": {"mode": "diving", "infinite": true},
                        "unread": [
                            null,
                            "bad-entry",
                            {"seq": 1.0, "text": "hello", "fullText": "hello full", "customMsgField": 7},
                            {"seq": unsafe_seq, "text": "keep-unsafe"}
                        ],
                        "memberImpressions": {
                            "badScalar": "ignored-on-read",
                            "alice": {
                                "traits": [42, "calm"],
                                "interactionCount": "3",
                                "lastSeenAt": "500",
                                "customImpField": "keep-me"
                            }
                        },
                        "extraConvField": {"keep": true}
                    },
                    "group:bad": false
                }
            });
            Ok(())
        })
        .unwrap();

        let state = ConversationState::for_runtime(&context);
        assert!(state.read("group:bad").unwrap().is_none());
        let conv = state.read("group:1").unwrap().unwrap();
        assert_eq!(conv.token(), Some("tok-1"));
        assert_eq!(conv.generation(), Some(token_epoch("tok-1")));
        assert_eq!(
            conv.unread_count(),
            2,
            "non-object unread entries are skipped tolerantly"
        );
        assert_eq!(conv.unread()[0].safe_seq(), Some(1));
        assert_eq!(conv.unread()[1].safe_seq(), None);
        assert_eq!(conv.unread()[1].raw_i64_seq(), Some(unsafe_seq));

        // Update only token: unread, impressions, and unknown fields stay untouched.
        state
            .update("group:1", |c| {
                c.set_token("tok-2");
                Ok(())
            })
            .unwrap();
        let after_token = read_console_document(&context).unwrap();
        assert_eq!(after_token["topUnknown"], json!({"nested": [1, "x"]}));
        assert_eq!(after_token["conversations"]["group:bad"], json!(false));
        assert_eq!(
            after_token["conversations"]["group:1"]["extraConvField"],
            json!({"keep": true})
        );
        assert_eq!(
            after_token["conversations"]["group:1"]["wakeConfig"],
            json!({"mode": "diving", "infinite": true})
        );
        assert_eq!(
            after_token["conversations"]["group:1"]["memberImpressions"]["alice"]["customImpField"],
            json!("keep-me")
        );

        // A timestamp update must leave malformed legacy values untouched.
        state
            .update("group:1", |c| {
                c.set_field("lastUnreadSeq", json!(1));
                let acknowledged = c.acknowledge_unread(Some(1));
                assert_eq!(acknowledged, 1);
                c.note_member_seen("1001", 999);
                Ok(())
            })
            .unwrap();
        let after_mut = state.read("group:1").unwrap().unwrap();
        assert_eq!(after_mut.token(), Some("tok-2"));
        assert_eq!(after_mut.unread_count(), 1, "unsafe seq entry is retained");
        assert_eq!(after_mut.unread()[0].raw_i64_seq(), Some(unsafe_seq));
        assert_eq!(after_mut.member_last_seen().collect::<Vec<_>>(), vec![("1001", 999)]);
        assert_eq!(after_mut.field("memberImpressions"), conv.field("memberImpressions"));
        assert_eq!(after_mut.field("memberImpressions").unwrap()["alice"]["traits"], json!([42, "calm"]));
    }

    #[test]
    fn unread_and_last_seen_transitions_on_typed_interface() {
        let fixture = state_fixture();
        let context = RuntimeContext::from_root(&fixture.0).unwrap();
        let state = ConversationState::for_runtime(&context);
        let key = "group:10";

        let tok1 = state
            .update_or_init(key, |c| {
                let tok = c.ensure_token();
                c.push_unread(
                    UnreadMessage::from_value(&json!({
                        "seq": 1,
                        "text": "preview",
                        "fullText": "should-be-stripped-from-unread",
                        "custom": 11
                    }))
                    .unwrap(),
                    2,
                );
                c.push_unread(
                    UnreadMessage::from_value(&json!({"seq": 2, "text": "two"})).unwrap(),
                    2,
                );
                c.push_unread(
                    UnreadMessage::from_value(&json!({"seq": 3, "text": "three"})).unwrap(),
                    2,
                );
                c.note_member_seen("1002", 200);
                Ok(tok)
            })
            .unwrap();

        let conv = state.read(key).unwrap().unwrap();
        assert_eq!(conv.token(), Some(tok1.as_str()));
        assert_eq!(conv.generation(), Some(token_epoch(&tok1)));
        assert_eq!(conv.unread_count(), 2);
        assert_eq!(conv.unread()[0].safe_seq(), Some(2));
        assert_eq!(conv.unread()[1].safe_seq(), Some(3));
        assert_eq!(conv.member_last_seen().next(), Some(("1002", 200)));

        // Verify fullText is stripped when pushed to unread.
        state
            .update(key, |c| {
                c.push_unread(
                    UnreadMessage::from_value(&json!({
                        "seq": 4,
                        "text": "short",
                        "fullText": "long",
                        "keepTag": "yes"
                    }))
                    .unwrap(),
                    5,
                );
                Ok(())
            })
            .unwrap();
        let conv = state.read(key).unwrap().unwrap();
        let last = conv.unread().last().unwrap();
        assert!(last.field("fullText").is_none());
        assert_eq!(last.field("keepTag"), Some(&json!("yes")));
        assert_eq!(conv.member_last_seen().next(), Some(("1002", 200)));

        state
            .update(key, |c| {
                c.clear_unread();
                Ok(())
            })
            .unwrap();
        assert_eq!(state.read(key).unwrap().unwrap().unread_count(), 0);
    }

    #[test]
    fn concurrent_updates_preserve_both_changes() {
        let fixture = state_fixture();
        let context = RuntimeContext::from_root(&fixture.0).unwrap();
        let state = ConversationState::for_runtime(&context);
        let key = "group:1";
        state
            .update(key, |c| {
                c.set_field("untouched", json!(true));
                Ok(())
            })
            .unwrap();

        let (first_open, wait_for_first) = mpsc::channel();
        let (second_waiting, wait_for_second) = mpsc::channel();
        let (release_first, wait_for_release) = mpsc::channel();
        let timeout = Duration::from_secs(4);
        let (waited, first_result, second_result) = std::thread::scope(|scope| {
            let first = scope.spawn(|| {
                state.update(key, move |c| {
                    c.set_token("token-from-first");
                    c.push_unread(
                        UnreadMessage::from_value(&json!({"seq": 1, "text": "from-first"}))
                            .unwrap(),
                        10,
                    );
                    first_open.send(()).unwrap();
                    wait_for_release.recv_timeout(timeout).unwrap();
                    Ok(())
                })
            });
            wait_for_first.recv_timeout(timeout).unwrap();
            let second = scope.spawn(|| {
                ON_GATE_CONTENTION.with(|hook| {
                    *hook.borrow_mut() = Some(Box::new(move || second_waiting.send(()).unwrap()));
                });
                state.update(key, |c| {
                    c.note_member_seen("1003", 42);
                    Ok(())
                })
            });
            let waited = wait_for_second.recv_timeout(timeout);
            let _ = release_first.send(());
            (waited, first.join(), second.join())
        });
        waited.expect("the second updater reached the held social gate");
        first_result.unwrap().unwrap();
        second_result.unwrap().unwrap();

        let final_conv = state.read(key).unwrap().unwrap();
        assert_eq!(final_conv.field("untouched"), Some(&json!(true)));
        assert_eq!(final_conv.token(), Some("token-from-first"));
        assert_eq!(final_conv.unread_count(), 1);
        assert_eq!(final_conv.member_last_seen().next(), Some(("1003", 42)));
    }

    #[test]
    fn round_trip_preserves_insertion_order_and_omits_missing_last_seen() {
        let fixture = state_fixture();
        let context = RuntimeContext::from_root(&fixture.0).unwrap();
        let raw_json = r#"{
  "topFirst": 1,
  "paused": false,
  "conversations": {
    "group:order": {
      "firstField": "a",
      "agentToken": "tok-old",
      "middleField": "b",
      "unread": [{ "seq": 1, "text": "hi" }],
      "memberImpressions": {
        "alice": {
          "impFirst": true,
          "traits": ["calm"],
          "impMid": 2,
          "lastSeenAt": 0,
          "interactionCount": 3,
          "impLast": "end"
        },
        "bob": {
          "traits": ["quiet"],
          "interactionCount": 1
        }
      },
      "lastField": "c"
    }
  },
  "resetEpoch": 7,
  "topLast": "z"
}"#;
        let path = context
            .resolve_path(RuntimeArea::Data, FILE, PathIntent::WriteFile)
            .unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, raw_json).unwrap();

        let state = ConversationState::for_runtime(&context);
        state
            .update("group:order", |c| {
                c.set_token("tok-new");
                c.push_unread(
                    UnreadMessage::from_value(&json!({ "seq": 2, "text": "next" })).unwrap(),
                    10,
                );
                Ok(())
            })
            .unwrap();

        let written: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let top_keys: Vec<&str> = written
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            top_keys,
            vec![
                "topFirst",
                "paused",
                "conversations",
                "resetEpoch",
                "topLast"
            ]
        );
        let conv_obj = written["conversations"]["group:order"].as_object().unwrap();
        let conv_keys: Vec<&str> = conv_obj.keys().map(String::as_str).collect();
        assert_eq!(
            conv_keys,
            vec![
                "firstField",
                "agentToken",
                "middleField",
                "unread",
                "memberImpressions",
                "lastField",
            ]
        );
        let alice_obj = conv_obj["memberImpressions"]["alice"].as_object().unwrap();
        let alice_keys: Vec<&str> = alice_obj.keys().map(String::as_str).collect();
        assert_eq!(
            alice_keys,
            vec![
                "impFirst",
                "traits",
                "impMid",
                "lastSeenAt",
                "interactionCount",
                "impLast",
            ]
        );
        let bob_obj = conv_obj["memberImpressions"]["bob"].as_object().unwrap();
        assert!(
            !bob_obj.contains_key("lastSeenAt"),
            "missing lastSeenAt must not be synthesized as 0"
        );
    }

    #[test]
    fn reserved_field_accessors_refuse_typed_keys_without_mutating_extra() {
        let mut conv = Conversation::default();
        conv.set_token("live-token");
        conv.push_unread(UnreadMessage::from_value(&json!({ "seq": 1 })).unwrap(), 5);
        for key in [
            AGENT_TOKEN,
            UNREAD,
            MODEL_SEEN_SEQS,
            WAKE_CONFIG,
            ENGAGED_AT,
            LAST_WAKE_REASON,
            BOOTSTRAP_SENT,
        ] {
            assert!(conv.try_set_field(key, json!("evil")).is_err());
            conv.set_field(key, json!("evil"));
            assert!(conv.field(key).is_none());
            assert!(conv.remove_field(key).is_none());
        }
        assert_eq!(conv.token(), Some("live-token"));
        assert_eq!(conv.unread_count(), 1);

        let serialized = conv.to_value();
        assert_eq!(serialized[AGENT_TOKEN], json!("live-token"));
        assert_eq!(serialized[UNREAD].as_array().unwrap().len(), 1);
    }

    #[test]
    fn session_inventory_omits_empty_null_and_missing_tokens() {
        let doc = SocialDocument::from_value(json!({"conversations":{
            "group:1":{}, "group:2":{"agentToken":null}, "group:3":{"agentToken":""},
            "group:4":{"agentToken":"known"}
        }})).unwrap();
        let generations = doc.session_generations().unwrap();
        assert_eq!(generations, std::collections::BTreeMap::from([("group:4".into(), token_epoch("known"))]));
    }

    #[test]
    fn empty_null_and_missing_tokens_normalize_uniformly_to_none() {
        let missing = Conversation::from_value(&json!({})).unwrap();
        let null = Conversation::from_value(&json!({ "agentToken": null })).unwrap();
        let empty = Conversation::from_value(&json!({ "agentToken": "" })).unwrap();
        let wrong_type = Conversation::from_value(&json!({ "agentToken": 42 })).unwrap();

        for conv in [&missing, &null, &empty, &wrong_type] {
            assert_eq!(conv.token(), None);
            assert_eq!(conv.generation(), None);
            assert!(!conv.matches_token(""));
            assert!(!conv.matches_token("live-token"));
        }
        assert_eq!(empty.to_value()["agentToken"], json!(""));
        assert_eq!(null.to_value()["agentToken"], json!(null));
    }

    #[test]
    fn wake_config_and_lifecycle_round_trip_preserves_unknown_fields_and_order() {
        let raw = json!({
            "firstExtra": "keep",
            "agentToken": "tok-round",
            "engagedAt": 100,
            "preSleepWaitSatisfiedAt": 0,
            "wakeTimes": [10, 20],
            "directedWakeTimes": [30],
            "lastWakeReason": "atMention",
            "bootstrapSent": true,
            "lastActionAt": 200,
            "lastAiReplyAt": 150,
            "wakeConfig": {
                "customLead": 9,
                "mode": "diving",
                "infinite": false,
                "sleepUntil": "2026-06-01T00:00:00.000Z",
                "sleepRetired": false,
                "triggers": {
                    "customTrig": "keep-trig",
                    "atMention": true,
                    "keywords": ["alpha"],
                    "dropNames": ["beta"]
                },
                "lastWakeAt": 100,
                "wakeCount": 2,
                "noActionCount": 1,
                "confirmedAt": 50,
                "confirmedBy": "set_wake_config",
                "batchWindowMs": 4500,
                "customTrail": true
            },
            "lastExtra": 42
        });
        let mut conv = Conversation::from_value(&raw).unwrap();
        assert_eq!(
            conv.to_value(),
            raw,
            "unmodified parse must round-trip identically"
        );
        assert_eq!(conv.wake_lifecycle().engaged_at(), 100);
        assert_eq!(conv.wake_lifecycle().wake_times(), vec![10, 20]);
        assert_eq!(conv.wake_lifecycle().directed_wake_times(), vec![30]);
        assert_eq!(conv.wake_lifecycle().last_wake_reason(), Some("atMention"));
        assert!(conv.wake_lifecycle().bootstrap_sent());
        assert_eq!(conv.wake_lifecycle().last_action_at(), 200);
        assert_eq!(conv.wake_lifecycle().last_ai_reply_at(), 150);

        let wc = conv.wake_config_mut();
        wc.set_no_action_count(0);
        wc.set_sleep_retired(true);
        let serialized = conv.to_value();
        assert_eq!(serialized["firstExtra"], json!("keep"));
        assert_eq!(serialized["lastExtra"], json!(42));
        assert_eq!(serialized["wakeConfig"]["customLead"], json!(9));
        assert_eq!(serialized["wakeConfig"]["customTrail"], json!(true));
        assert_eq!(
            serialized["wakeConfig"]["triggers"]["customTrig"],
            json!("keep-trig")
        );
        assert_eq!(serialized["wakeConfig"]["noActionCount"], json!(0));
        assert_eq!(serialized["wakeConfig"]["sleepRetired"], json!(true));
        assert!(
            serialized.get("preSleepWaitObservedAt").is_none(),
            "omitted fields must not be synthesized"
        );
    }

    #[test]
    fn reach_out_bookkeeping_round_trips_and_blocks_try_set_field() {
        let mut conv = Conversation::from_value(&json!({})).unwrap();
        assert_eq!(conv.unanswered_reach_outs(), 0);
        assert_eq!(conv.last_reach_out_target(), None);
        assert!(!conv.wake_lifecycle().reach_out_pending());

        conv.set_unanswered_reach_outs(2);
        conv.set_last_reach_out_target(Some("阿明".to_string()));
        conv.wake_lifecycle_mut().set_reach_out_pending(true);
        let serialized = conv.to_value();
        assert_eq!(serialized["unansweredReachOuts"], json!(2));
        assert_eq!(serialized["lastReachOutTarget"], json!("阿明"));
        assert_eq!(serialized["reachOutPending"], json!(true));

        let round_trip = Conversation::from_value(&serialized).unwrap();
        assert_eq!(round_trip.unanswered_reach_outs(), 2);
        assert_eq!(round_trip.last_reach_out_target(), Some("阿明"));
        assert!(round_trip.wake_lifecycle().reach_out_pending());

        conv.set_unanswered_reach_outs(0);
        conv.set_last_reach_out_target(None);
        conv.wake_lifecycle_mut().set_reach_out_pending(false);
        let cleared = conv.to_value();
        assert!(cleared.get("unansweredReachOuts").is_none());
        assert!(cleared.get("lastReachOutTarget").is_none());
        assert!(cleared.get("reachOutPending").is_none());

        for reserved in [
            "unansweredReachOuts",
            "lastReachOutTarget",
            "reachOutPending",
        ] {
            assert!(
                conv.try_set_field(reserved, json!(99)).is_err(),
                "{reserved} must be guarded against untyped try_set_field"
            );
        }
    }
}
