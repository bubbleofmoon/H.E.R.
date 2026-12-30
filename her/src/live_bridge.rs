//! Live QQ gateway bridge: startup/lock/heartbeat, WebSocket reconnect loop, inbound replay
//! and held-event gating, OneBot event/wake trigger evaluation, and Second-generation
//! simulation (`reserved2`) wake orchestration (`reserved2::Hub`).

#[path = "reserved2.rs"]
pub(crate) mod reserved2;

use crate::{
    activity, chat, closed_agent, dependency, dependency_watch,
    gateway_health, group_mute, harness, history_log, inbound, ledger, lifecycle, local_time,
    onebot, parity_clock, persona_command, pricing, recovery_log,
    release, run_record, runtime, session, slang_learn, snowluma_heal,
    social_state, turn_engine, turn_recovery, wake, watchdog,
};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;

const DECISION_NAME: &str = "logs/rbridge-live.jsonl";

const fn default_true() -> bool {
    true
}

#[derive(Deserialize, Debug, Clone)]
pub(crate) struct Triggers {
    #[serde(rename = "atMention", default)]
    pub(crate) at_mention: bool,
    #[serde(rename = "nameMention", default)]
    pub(crate) name_mention: bool,
    #[serde(default)]
    pub(crate) keywords: Vec<String>,
    /// Persona names she turned off (`wake_words.rs`).
    #[serde(rename = "dropNames", default)]
    pub(crate) drop_names: Vec<String>,
    #[serde(default)]
    pub(crate) question: bool,
    #[serde(default)]
    pub(crate) poke: bool,
    #[serde(rename = "pokeTargetOnly", default = "default_true")]
    pub(crate) poke_target_only: bool,
    #[serde(rename = "speakerIds", default)]
    pub(crate) speaker_ids: Vec<Value>,
    #[serde(rename = "anyMessage", default)]
    pub(crate) any_message: bool,
    #[serde(default)]
    pub(crate) probability: f64,
}

impl Default for Triggers {
    fn default() -> Self {
        Self {
            at_mention: false,
            name_mention: false,
            keywords: Vec::new(),
            drop_names: Vec::new(),
            question: false,
            poke: false,
            poke_target_only: true,
            speaker_ids: Vec::new(),
            any_message: false,
            probability: 0.0,
        }
    }
}

#[derive(Deserialize, Debug, Default, Clone)]
pub(crate) struct Event {
    /// Bound by the receive loop, never accepted from an incoming frame.
    #[serde(skip)]
    pub(crate) admission_key: Option<String>,
    #[serde(skip)]
    pub(crate) admission: Option<social_state::Admission>,
    #[serde(skip)]
    pub(crate) suppress_legacy_media: bool,
    #[serde(default)]
    pub(crate) time: Option<Value>,
    #[serde(default)]
    pub(crate) post_type: String,
    #[serde(default)]
    pub(crate) message_type: String,
    #[serde(default)]
    pub(crate) sub_type: String,
    /// Lenient like the other mute fields: a null or non-string value must not drop the whole frame.
    #[serde(default)]
    pub(crate) notice_type: Option<Value>,
    /// `group_ban` operator. Lenient: a malformed value only loses the name in the owner notice.
    #[serde(default)]
    pub(crate) operator_id: Option<Value>,
    /// `group_ban` duration in seconds. Lenient: an unreadable value means the end is unknown.
    #[serde(default)]
    pub(crate) duration: Option<Value>,
    #[serde(default, deserialize_with = "deserialize_account_id")]
    pub(crate) group_id: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_account_id")]
    pub(crate) user_id: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_account_id")]
    pub(crate) target_id: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_account_id")]
    pub(crate) sender_id: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_account_id")]
    pub(crate) self_id: Option<i64>,
    #[serde(default)]
    pub(crate) raw_message: String,
    #[serde(default)]
    pub(crate) message_id: Option<Value>,
    #[serde(default)]
    pub(crate) msg_id: Option<Value>,
    #[serde(default)]
    pub(crate) message: Value,
    #[serde(default)]
    pub(crate) meta_event_type: String,
    /// A heartbeat's `status` (`online`, `good`): SnowLuma's own verdict on its receive chain.
    #[serde(default)]
    pub(crate) status: Option<Value>,
    #[serde(default)]
    pub(crate) retcode: Option<i64>,
    #[serde(default)]
    pub(crate) echo: Option<Value>,
    #[serde(default)]
    pub(crate) data: Option<Value>,
    /// OneBot sender metadata (`card`, `nickname`, fallback `user_id`) for `speaker:<label>` wake reasons.
    #[serde(default)]
    pub(crate) sender: Option<SendingUser>,
}

#[derive(Deserialize, Debug, Default, Clone)]
pub(crate) struct SendingUser {
    #[serde(default, deserialize_with = "deserialize_account_id")]
    pub(crate) user_id: Option<i64>,
    #[serde(default)]
    pub(crate) card: String,
    #[serde(default)]
    pub(crate) nickname: String,
}

// OneBot accepts JSON integers and decimal strings. Malformed present identities fail closed.
pub(crate) fn protocol_integer(value: &Value) -> Option<i64> {
    let id = match value {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse::<i64>().ok(),
        _ => None,
    }?;
    (-9_007_199_254_740_991..=9_007_199_254_740_991)
        .contains(&id)
        .then_some(id)
}

fn deserialize_account_id<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<i64>, D::Error> {
    let value = Option::<Value>::deserialize(d)?;
    value
        .map(|v| {
            protocol_integer(&v)
                .filter(|id| *id > 0)
                .ok_or_else(|| serde::de::Error::custom("invalid OneBot account ID"))
        })
        .transpose()
}

/// Deterministic per-message/sender seed so probability rolls remain reproducible across replays.
pub(crate) fn text_seed(text: &str, user: Option<i64>) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    user.hash(&mut h);
    h.finish()
}

impl Event {
    pub(crate) fn at_ms(&self, received_ms: i64) -> i64 {
        self.time
            .as_ref()
            .and_then(Value::as_i64)
            .filter(|seconds| *seconds > 0)
            .and_then(|seconds| seconds.checked_mul(1000))
            .unwrap_or(received_ms)
    }

    /// Mimic stores user_id with a sender_id fallback. Other aliases must
    /// agree before a live message can authorize automatic file delivery.
    fn verified_visual_sender(&self, self_id: i64) -> bool {
        let Some(sender) = self.user_id.or(self.sender_id) else { return false };
        self_id > 0
            && sender != self_id
            && self.self_id.is_none_or(|id| id == self_id)
            && self.sender_id.is_none_or(|id| id == sender)
            && self.sender.as_ref().and_then(|s| s.user_id).is_none_or(|id| id == sender)
    }

    pub(crate) fn journal_key(&self, key: &str, raw: &str) -> String {
        self.admission_key.clone().unwrap_or_else(|| {
            inbound::event_key(key, &self.post_type, event_message_id(self).as_deref(), raw)
        })
    }
}

pub(crate) fn event_message_id(event: &Event) -> Option<String> {
    let value = event.message_id.as_ref().or(event.msg_id.as_ref())?;
    match value {
        Value::String(id) if !id.trim().is_empty() => Some(id.clone()),
        Value::Number(id) => Some(id.to_string()),
        _ => None,
    }
}

/// Conversations listed in `rollout.rustGroups` that are missing from `--live-groups`.
///
/// Returns `Some(missing)` when rollout is active and the two disagree; `None` when aligned or
/// when `rollout.enabled === false`.
fn rollout_mismatch(cfg: &serde_json::Value, live_groups: &[String]) -> Option<Vec<String>> {
    let rollout = cfg.get("rollout")?;
    if rollout.get("enabled").and_then(|v| v.as_bool()) == Some(false) {
        return None;
    }
    let groups: Vec<String> = rollout
        .get("rustGroups")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let missing: Vec<String> = groups
        .into_iter()
        .filter(|g| !live_groups.iter().any(|l| l == g))
        .collect();
    if missing.is_empty() {
        None
    } else {
        Some(missing)
    }
}

/// #186: say at live startup where `rollout.rustGroups` (fixed into `--live-groups` at launch) and the allow/deny
/// lists disagree, one line per kind of gap, on stdout and in the run record. Returns the lines it reported.
fn report_rollout_scope(context: &runtime::RuntimeContext, cfg: &Value) -> Vec<String> {
    let lines = watchdog::rollout_scope_gaps(cfg).lines();
    for line in &lines {
        println!("[her] ⚠️ {line}");
        recovery_log::record(
            context,
            run_record::Trigger::Startup,
            run_record::Component::Process,
            "rollout-scope",
            run_record::Outcome::Failed,
            line,
        );
    }
    lines
}

/// #186: the saved inbound events replayed at a (re)connect, split by the configuration read for that connection:
/// admitted conversations replay, the other events are settled. Without a readable configuration nothing is decided
/// and every event stays saved for the next connection.
pub(crate) fn replay_admitted(mode: crate::config::Mode, cfg: &Value, key: &str) -> bool {
    social_state::participation_admitted(cfg, mode, key)
}

fn split_replayable_in_mode(
    mode: Option<crate::config::Mode>,
    cfg: Option<&Value>,
    items: Vec<inbound::Replayable>,
) -> (Vec<inbound::Replayable>, Vec<String>) {
    let (Some(mode), Some(cfg)) = (mode, cfg) else {
        return (Vec::new(), Vec::new());
    };
    let mut replay = Vec::new();
    let mut settle = Vec::new();
    for item in items {
        if replay_admitted(mode, cfg, &item.conversation) {
            replay.push(item);
        } else {
            settle.push(item.event_key);
        }
    }
    (replay, settle)
}

/// #186: the conversations whose disconnect gaps a (re)connect records (`(groups, privates)` ids): those the
/// configuration read now admits or, when it cannot be read, those of the last readable configuration.
fn gap_lists(
    read: Result<Value, &'static str>,
    last: &(Vec<String>, Vec<String>),
) -> (Vec<String>, Vec<String>) {
    match read {
        Ok(cfg) => (
            social_state::admitted_ids(&cfg, "group"),
            social_state::admitted_ids(&cfg, "private"),
        ),
        Err(error) => {
            println!("[her] ❌ 读取配置失败，本次连接按上次读到的允许列表记录断线缺口：{error}");
            last.clone()
        }
    }
}

/// #192 (F3): how many held events (saved while the configuration could not be read) are kept in memory for replay
/// once it reads again; a later one stays saved and replays at the next connection that reads the configuration.
const HELD_LIMIT: usize = 10_000;

/// #192 (F3): the conversation a message or poke belongs to, named as the reserved2 hub names it (`group:<id>` or
/// `private:<id>`); `None` for every other frame and for a frame without that id.
fn held_conversation(ev: &Event) -> Option<String> {
    match (ev.post_type.as_str(), ev.message_type.as_str()) {
        ("message", "group") => ev.group_id.map(|id| format!("group:{id}")),
        ("message", "private") => ev.user_id.map(|id| format!("private:{id}")),
        ("notice", _) if ev.sub_type == "poke" => {
            ev.group_id.map(|id| format!("group:{id}")).or_else(|| {
                ev.user_id
                    .or(ev.sender_id)
                    .or_else(|| ev.sender.as_ref().and_then(|s| s.user_id))
                    .map(|id| format!("private:{id}"))
            })
        }
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HoldOutcome {
    Held,
    Overflowed,
}

#[derive(Debug)]
struct QueuedReplay {
    seq: Option<i64>,
    item: inbound::Replayable,
}

/// Bounded in-memory hold and overflow tracker for unreadable-config ingress (#192, #198).
///
/// Up to `limit` event keys are kept in `held`. Once `limit` is reached (or a conversation has
/// already overflowed), further events for that conversation stay in `inbound.db` and mark the
/// conversation in `overflow_convs` (capped at `limit`, falling back to `overflow_all`) so newer
/// frames never overtake older overflowed events while replay catches up in `seq` order.
struct HoldState {
    limit: usize,
    held: Vec<String>,
    returned: std::collections::HashSet<String>,
    retry_after: Option<std::time::Instant>,
    parked: std::collections::HashMap<String, social_state::ModeStamp>,
    parked_admissions: std::collections::HashMap<String, social_state::Admission>,
    overflow_convs: std::collections::HashSet<String>,
    overflow_all: bool,
    overflow_cursor_seq: Option<i64>,
}

impl HoldState {
    fn new() -> Self {
        Self::with_limit(HELD_LIMIT)
    }

    fn with_limit(limit: usize) -> Self {
        Self {
            limit,
            held: Vec::new(),
            returned: std::collections::HashSet::new(),
            retry_after: None,
            parked: std::collections::HashMap::new(),
            parked_admissions: std::collections::HashMap::new(),
            overflow_convs: std::collections::HashSet::new(),
            overflow_all: false,
            overflow_cursor_seq: None,
        }
    }

    fn clear(&mut self) {
        self.held.clear();
        self.returned.clear();
        self.retry_after = None;
        self.parked.clear();
        self.overflow_convs.clear();
        self.overflow_all = false;
        self.overflow_cursor_seq = None;
    }

    fn remember_admission(&mut self, event_key: &str, admission: Option<&social_state::Admission>) {
        if let Some(adm) = admission {
            self.parked_admissions
                .insert(event_key.to_string(), adm.clone());
        }
    }

    fn take_remembered_admission(&mut self, event_key: &str) -> Option<social_state::Admission> {
        self.parked_admissions.remove(event_key)
    }

    // An admitted message whose history write failed keeps its original mode stamp.
    // Return it to the ordered journal recovery path once the gate is released.
    // Keep reading the socket during backoff so the row is not retried in a hot loop.
    fn retry_history(&mut self, event_key: String, stamp: social_state::ModeStamp) {
        self.parked.insert(event_key.clone(), stamp);
        self.returned.insert(event_key);
        self.retry_after = Some(std::time::Instant::now() + std::time::Duration::from_millis(250));
    }

    fn has_overflow(&self) -> bool {
        self.overflow_all || !self.overflow_convs.is_empty()
    }

    fn has_pending(&self) -> bool {
        !self.returned.is_empty() || !self.held.is_empty() || self.has_overflow()
    }

    fn overflows(&self, conv: &str) -> bool {
        self.overflow_all || (!conv.is_empty() && self.overflow_convs.contains(conv))
    }

    fn blocks_ingress(&self, conv: &str) -> bool {
        !self.returned.is_empty() || !self.held.is_empty() || self.overflows(conv)
    }

    fn mark_overflow(&mut self, conv: &str) {
        if self.overflow_all {
            return;
        }
        if conv.is_empty() || self.overflow_convs.len() >= self.limit {
            self.overflow_all = true;
            return;
        }
        self.overflow_convs.insert(conv.to_string());
    }

    fn rewind_cursor_before(&mut self, seq: i64) {
        let before = seq.saturating_sub(1);
        self.overflow_cursor_seq = Some(self.overflow_cursor_seq.map_or(before, |c| c.min(before)));
    }

    fn record_hold(
        &mut self,
        conv: &str,
        event_key: String,
        replay_seq: Option<i64>,
    ) -> HoldOutcome {
        if self.held.contains(&event_key) {
            return HoldOutcome::Held;
        }
        if !self.overflows(conv) && self.held.len() < self.limit {
            self.held.push(event_key);
            return HoldOutcome::Held;
        }
        self.mark_overflow(conv);
        if let Some(seq) = replay_seq {
            self.rewind_cursor_before(seq);
        }
        HoldOutcome::Overflowed
    }

    fn filter_admitted(
        &mut self,
        context: &runtime::RuntimeContext,
        saved: Vec<(i64, inbound::AdmittedReplayable)>,
    ) -> (Vec<(i64, inbound::Replayable)>, Vec<String>, Vec<(i64, inbound::Replayable)>) {
        let mut eligible = Vec::new();
        let mut stale = Vec::new();
        let mut deferred = Vec::new();
        for (seq, row) in saved {
            if let Some(ref adm) = row.admission {
                self.parked_admissions
                    .entry(row.item.event_key.clone())
                    .or_insert_with(|| adm.clone());
            }
            let effective_adm = row
                .admission
                .as_ref()
                .or_else(|| self.parked_admissions.get(&row.item.event_key));
            match social_state::validate_admission_now(
                context,
                &row.item.conversation,
                effective_adm,
                row.received_ms,
            ) {
                social_state::AdmissionVerdict::Mismatch(_) => {
                    self.parked_admissions.remove(&row.item.event_key);
                    stale.push(row.item.event_key);
                }
                social_state::AdmissionVerdict::Defer(_) => {
                    deferred.push((seq, row.item));
                }
                social_state::AdmissionVerdict::Valid
                | social_state::AdmissionVerdict::LegacyAllowed => {
                    eligible.push((seq, row.item));
                }
            }
        }
        (eligible, stale, deferred)
    }

    fn split_admitted_preserving_order(
        &mut self,
        context: &runtime::RuntimeContext,
        saved: Vec<(i64, inbound::AdmittedReplayable)>,
    ) -> (Vec<(i64, inbound::Replayable)>, Vec<String>, Vec<(i64, inbound::Replayable)>) {
        let (mut eligible, stale, mut deferred) = self.filter_admitted(context, saved);
        if deferred.is_empty() {
            return (eligible, stale, deferred);
        }
        let mut deferred_cutoff_by_conv: HashMap<String, i64> = HashMap::new();
        for (seq, item) in &deferred {
            deferred_cutoff_by_conv
                .entry(item.conversation.clone())
                .and_modify(|min| *min = (*min).min(*seq))
                .or_insert(*seq);
        }
        eligible.retain(|(seq, item)| {
            let blocked = deferred_cutoff_by_conv
                .get(&item.conversation)
                .is_some_and(|min_seq| *seq > *min_seq);
                if blocked {
                    deferred.push((*seq, item.clone()));
                }
                !blocked
            });
        deferred.sort_by_key(|(seq, _)| *seq);
        (eligible, stale, deferred)
    }

    fn preserve_deferred(&mut self, deferred: Vec<(i64, inbound::Replayable)>) {
        if deferred.is_empty() {
            return;
        }
        for (seq, item) in deferred {
            if !self.held.contains(&item.event_key) {
                self.record_hold(&item.conversation, item.event_key, Some(seq));
            }
        }
        self.retry_after = Some(std::time::Instant::now() + std::time::Duration::from_millis(200));
    }

    fn reconnect_with_deferred(
        &mut self,
        queue: &mut ReplayQueue,
        stamp: Option<&social_state::ModeStamp>,
        cfg: Option<&Value>,
        eligible: Vec<(i64, inbound::Replayable)>,
        deferred: Vec<(i64, inbound::Replayable)>,
    ) -> Vec<String> {
        let preserved_stamps: Vec<(String, social_state::ModeStamp)> = deferred
            .iter()
            .filter_map(|(_, item)| {
                self.parked
                    .get(&item.event_key)
                    .cloned()
                    .map(|mode_stamp| (item.event_key.clone(), mode_stamp))
            })
            .collect();
        let settle = self.reconnect(queue, stamp, cfg, eligible);
        for (event_key, mode_stamp) in preserved_stamps {
            self.parked.insert(event_key, mode_stamp);
        }
        self.preserve_deferred(deferred);
        settle
    }

    fn reconnect_admitted(
        &mut self,
        context: &runtime::RuntimeContext,
        queue: &mut ReplayQueue,
        stamp: Option<&social_state::ModeStamp>,
        cfg: Option<&Value>,
        saved: Vec<(i64, inbound::AdmittedReplayable)>,
    ) -> Vec<String> {
        let (eligible, mut stale, deferred) = self.split_admitted_preserving_order(context, saved);
        let mut settle = self.reconnect_with_deferred(queue, stamp, cfg, eligible, deferred);
        stale.append(&mut settle);
        stale
    }

    fn resume_admitted(
        &mut self,
        context: &runtime::RuntimeContext,
        queue: &mut ReplayQueue,
        stamp: Option<&social_state::ModeStamp>,
        cfg: Option<&Value>,
        saved: Vec<(i64, inbound::AdmittedReplayable)>,
    ) -> Vec<String> {
        if stamp.is_none() || cfg.is_none() {
            return Vec::new();
        }
        let mut pending: std::collections::HashSet<String> = self.held.iter().cloned().collect();
        let cursor = self.overflow_cursor_seq.or_else(|| {
            self.has_overflow().then(|| {
                saved
                    .iter()
                    .rev()
                    .find(|(_, entry)| pending.contains(entry.item.event_key.as_str()))
                    .map_or(0, |(seq, _)| *seq)
            })
        });
        for (_, row) in queue.iter() {
            pending.insert(row.item.event_key.clone());
        }
        pending.extend(self.returned.iter().cloned());
        let relevant: Vec<(i64, inbound::AdmittedReplayable)> = saved
            .into_iter()
            .filter(|(seq, entry)| {
                pending.contains(entry.item.event_key.as_str())
                    || cursor
                        .is_some_and(|after| *seq > after && self.overflows(&entry.item.conversation))
            })
            .collect();
        let (eligible, mut stale, deferred) =
            self.split_admitted_preserving_order(context, relevant);
        let mut settle = self.reconnect_with_deferred(queue, stamp, cfg, eligible, deferred);
        stale.append(&mut settle);
        stale
    }

    fn drain_next_batch_admitted(
        &mut self,
        context: &runtime::RuntimeContext,
        mode: crate::config::Mode,
        cfg: &Value,
        live_groups: &[String],
        saved: Vec<(i64, inbound::AdmittedReplayable)>,
    ) -> (Vec<QueuedReplay>, Vec<String>) {
        let (eligible, mut stale, deferred) = self.split_admitted_preserving_order(context, saved);
        let prev_cursor = self.overflow_cursor_seq;
        let (ready, mut settle) = self.drain_next_batch(mode, cfg, live_groups, eligible);
        stale.append(&mut settle);
        if let Some(min_deferred) = deferred.iter().map(|(seq, _)| *seq).min() {
            if let Some(new_cursor) = self.overflow_cursor_seq {
                let capped = new_cursor.min(min_deferred.saturating_sub(1));
                self.overflow_cursor_seq = prev_cursor.map_or(Some(capped), |p| Some(p.max(capped)));
            }
        }
        self.preserve_deferred(deferred);
        (ready, stale)
    }

    fn reconnect(
        &mut self,
        queue: &mut ReplayQueue,
        stamp: Option<&social_state::ModeStamp>,
        cfg: Option<&Value>,
        saved: Vec<(i64, inbound::Replayable)>,
    ) -> Vec<String> {
        // Only the journal knows which rows are still pending and in which
        // order. A reconnect must never grant a pending row a new revision.
        let mut parked = std::mem::take(&mut self.parked);
        parked.extend(queue.drain(..).map(|(stamp, entry)| (entry.item.event_key, stamp)));
        self.clear();
        let (Some(current), Some(config)) = (stamp, cfg) else {
            // An earlier row can return from processing while the socket is
            // down. Hold all keys together so recovery sees journal order.
            for (_, item) in saved {
                if let Some(previous) = parked.remove(&item.event_key) {
                    self.parked.insert(item.event_key.clone(), previous);
                }
                self.record_hold(&item.conversation, item.event_key, None);
            }
            return Vec::new();
        };
        let (ready, settle) = split_replayable_in_mode(
            Some(current.mode), Some(config), saved.into_iter().map(|(_, item)| item).collect(),
        );
        for item in ready {
            let admitted = parked.remove(&item.event_key).unwrap_or_else(|| current.clone());
            queue.push_back((admitted, QueuedReplay { seq: None, item }));
        }
        settle
    }

    fn enqueue_recovered(
        &mut self,
        queue: &mut ReplayQueue,
        stamp: &social_state::ModeStamp,
        ready: Vec<QueuedReplay>,
    ) {
        for item in ready {
            let admitted = self.parked.remove(&item.item.event_key).unwrap_or_else(|| stamp.clone());
            queue.push_back((admitted, item));
        }
        if !self.has_pending() {
            self.parked.clear();
        }
    }

    fn drain_next_batch(
        &mut self,
        mode: crate::config::Mode,
        cfg: &Value,
        live_groups: &[String],
        saved: Vec<(i64, inbound::Replayable)>,
    ) -> (Vec<QueuedReplay>, Vec<String>) {
        if !self.held.is_empty() {
            let keys = std::mem::take(&mut self.held);
            let key_set: std::collections::HashSet<&str> = keys.iter().map(String::as_str).collect();
            let mut matched = Vec::new();
            let mut held_max_seq: Option<i64> = None;
            for (seq, item) in saved {
                if key_set.contains(item.event_key.as_str()) {
                    held_max_seq = Some(held_max_seq.map_or(seq, |m| m.max(seq)));
                    matched.push((seq, item));
                }
            }
            if self.has_overflow() {
                self.overflow_cursor_seq
                    .get_or_insert_with(|| held_max_seq.unwrap_or(0));
            }
            return split_seq_batch(mode, cfg, matched);
        }
        if self.has_overflow() {
            let cursor = self.overflow_cursor_seq.unwrap_or(0);
            let chunk: Vec<(i64, inbound::Replayable)> = saved
                .into_iter()
                .filter(|(seq, item)| {
                    *seq > cursor
                        && self.overflows(&item.conversation)
                        && mode_serves(mode, live_groups, &item.conversation)
                })
                .take(self.limit)
                .collect();
            if chunk.is_empty() {
                self.overflow_convs.clear();
                self.overflow_all = false;
                self.overflow_cursor_seq = None;
                return (Vec::new(), Vec::new());
            }
            let max_seq = chunk.last().map(|(s, _)| *s).unwrap_or(cursor);
            self.overflow_cursor_seq = Some(max_seq);
            return split_seq_batch(mode, cfg, chunk);
        }
        (Vec::new(), Vec::new())
    }
}

fn split_seq_batch(
    mode: crate::config::Mode,
    cfg: &Value,
    items: Vec<(i64, inbound::Replayable)>,
) -> (Vec<QueuedReplay>, Vec<String>) {
    let mut replay = Vec::new();
    let mut settle = Vec::new();
    for (seq, item) in items {
        if replay_admitted(mode, cfg, &item.conversation) {
            replay.push(QueuedReplay {
                seq: Some(seq),
                item,
            });
        } else {
            settle.push(item.event_key);
        }
    }
    (replay, settle)
}

fn mode_serves(mode: crate::config::Mode, live_groups: &[String], key: &str) -> bool {
    if key.is_empty() {
        return false;
    }
    match mode {
        crate::config::Mode::Mimic => reserved2_serves(live_groups, key),
        crate::config::Mode::ChatOnly | crate::config::Mode::ClosedAgent => {
            live_groups.is_empty() || reserved2_serves(live_groups, key)
        }
    }
}

/// #192 (F3): what the ingress loop does with one event. `readable`: the configuration read for it succeeded; `holds`:
/// reserved2 serves its conversation here (`--live-groups`); `held_any`: events are held already; `refusable`: another
/// mode would serve it. A served event is held while the configuration cannot be read, and also while earlier events
/// are still held, so it never overtakes them once the configuration reads again.
#[derive(Debug, PartialEq, Eq)]
enum Ingress {
    Handle,
    Hold,
    Refuse,
    Skip,
}

fn ingress_for(readable: bool, holds: bool, held_any: bool, refusable: bool) -> Ingress {
    if holds && (!readable || held_any) {
        Ingress::Hold
    } else if readable {
        Ingress::Handle
    } else if refusable {
        Ingress::Refuse
    } else {
        Ingress::Skip
    }
}

/// #192 (F3): whether this process's reserved2 hub serves `key`, by the rule of `Hub::taken` (reserved2.rs):
/// conversations listed in `--live-groups`.
fn reserved2_serves(live_groups: &[String], key: &str) -> bool {
    !key.is_empty() && live_groups.iter().any(|g| g == key)
}

type ReplayQueue = std::collections::VecDeque<(social_state::ModeStamp, QueuedReplay)>;

#[allow(dead_code)]
async fn next_replay(
    context: &runtime::RuntimeContext,
    journal: &inbound::SharedJournal,
    queue: &mut ReplayQueue,
) -> Result<Option<(QueuedReplay, social_state::ModeStamp, Value)>, String> {
    let mut unused = HoldState::new();
    Ok(next_replay_admitted(context, journal, queue, &mut unused)
        .await?
        .map(|(queued, current, _, cfg)| (queued, current, cfg)))
}

async fn next_replay_admitted(
    context: &runtime::RuntimeContext,
    journal: &inbound::SharedJournal,
    queue: &mut ReplayQueue,
    hold_state: &mut HoldState,
) -> Result<
    Option<(
        QueuedReplay,
        social_state::ModeStamp,
        Option<social_state::Admission>,
        Value,
    )>,
    String,
> {
    // Keep admitted items in order, with their revision, through temporary
    // read failures. Only unadmitted events belong in the key-only hold list.
    while !queue.is_empty() {
        let (Ok(current), Ok(cfg)) = event_snapshot(context) else {
            return Ok(None);
        };
        let Some((admitted, queued)) = queue.pop_front() else {
            break;
        };
        let db_meta = journal
            .admissions_for_keys(vec![queued.item.event_key.clone()])
            .await?;
        let (received_ms, db_adm) = match db_meta.into_iter().next() {
            Some((_, ts, adm)) => (ts, adm),
            None => (0, None),
        };
        let effective_adm =
            db_adm.or_else(|| hold_state.take_remembered_admission(&queued.item.event_key));
        match social_state::validate_admission_now(
            context,
            &queued.item.conversation,
            effective_adm.as_ref(),
            received_ms,
        ) {
            social_state::AdmissionVerdict::Mismatch(_) => {
                journal
                    .retire_replay(queued.item.event_key.clone(), crate::now_ms() as i64)
                    .await?;
                continue;
            }
            social_state::AdmissionVerdict::Defer(_) => {
                if let Some(adm) = effective_adm {
                    hold_state.remember_admission(&queued.item.event_key, Some(&adm));
                }
                queue.push_front((admitted, queued));
                return Ok(None);
            }
            social_state::AdmissionVerdict::Valid
            | social_state::AdmissionVerdict::LegacyAllowed => {}
        }
        if !replay_admitted(current.mode, &cfg, &queued.item.conversation) {
            journal.retire_replay(queued.item.event_key, crate::now_ms() as i64).await?;
            continue;
        }
        if replay_current(journal, &queued.item.event_key, &admitted, &current).await? {
            return Ok(Some((queued, current, effective_adm, cfg)));
        }
    }
    Ok(None)
}

async fn replay_current(
    journal: &inbound::SharedJournal,
    event_key: &str,
    admitted: &social_state::ModeStamp,
    current: &social_state::ModeStamp,
) -> Result<bool, String> {
    if admitted != current {
        journal.retire_replay(event_key.to_string(), crate::now_ms() as i64).await?;
        return Ok(false);
    }
    journal.replay_pending(event_key.to_string()).await
}

fn event_snapshot(context: &runtime::RuntimeContext) -> (
    Result<social_state::ModeStamp, social_state::SocialError>,
    Result<Value, &'static str>,
) {
    let mode = social_state::mode_stamp(context);
    let read = context.load_config_in_mode(mode.as_ref().ok().map(|stamp| stamp.mode));
    (mode, read)
}

fn is_reserved2_mode(context: &runtime::RuntimeContext) -> bool {
    social_state::mode_checked(context) == Ok(crate::config::Mode::Mimic)
}

fn mute_group_admitted(context: &runtime::RuntimeContext, cfg: &Value, key: &str) -> bool {
    match social_state::mode_checked(context) {
        Ok(crate::config::Mode::Mimic) => social_state::mimic_admitted(cfg, key),
        Ok(mode) => crate::chat::allowed_in_mode(cfg, mode, key),
        Err(_) => false,
    }
}

fn connect_mute_refresh(
    context: &runtime::RuntimeContext,
    http_base: &str,
    http_token: &str,
    self_id: i64,
    warned: &mut bool,
) -> bool {
    let now_cfg = match context.load_config() {
        Ok(cfg) => cfg,
        Err(error) => {
            if !*warned {
                println!(
                    "[mute] ⚠️ 读取配置失败（{error}），连接禁言刷新未完成，待配置恢复后重试"
                );
                *warned = true;
            }
            return false;
        }
    };
    let mode = match social_state::mode_checked(context) {
        Ok(mode) => mode,
        Err(error) => {
            if !*warned {
                println!(
                    "[mute] ⚠️ 模式不可用（{}），连接禁言刷新未完成，待恢复后重试",
                    error.message()
                );
                *warned = true;
            }
            return false;
        }
    };
    *warned = false;
    match crate::chat::admitted_group_ids_or_all(&now_cfg, mode) {
        Some(ids) => {
            let groups: Vec<(i64, Option<i64>)> = ids.into_iter().map(|g| (g, None)).collect();
            group_mute::spawn_refresh(
                context.clone(),
                http_base.to_string(),
                http_token.to_string(),
                self_id,
                groups,
            );
        }
        None => {
            group_mute::spawn_connect_refresh_all(
                context.clone(),
                http_base.to_string(),
                http_token.to_string(),
                self_id,
            );
        }
    }
    true
}

const PENDING_MUTE_LIMIT: usize = 1_024;

enum PendingMuteEvent {
    WholeGroup {
        gid: i64,
        operator: Option<i64>,
    },
    SelfBan {
        gid: i64,
        sub_type: String,
        duration: Option<Value>,
        operator: Option<i64>,
        at_ms: i64,
    },
}

fn push_pending_mute(queue: &mut std::collections::VecDeque<PendingMuteEvent>, item: PendingMuteEvent) {
    if queue.len() >= PENDING_MUTE_LIMIT {
        queue.pop_front();
        println!("[mute] ⚠️ 挂起禁言通知达到上限（{PENDING_MUTE_LIMIT}），丢弃最早一条");
    }
    queue.push_back(item);
}

fn fetch_admitted_group_cards(
    now_cfg: &Value,
    http_ob: &onebot::OneBot,
    self_id: i64,
    self_cards: &mut HashMap<i64, String>,
) {
    let admitted = social_state::admitted_ids(now_cfg, "group");
    for g in &admitted {
        if let Ok(gid) = g.parse::<i64>() {
            match fetch_group_card(http_ob, gid, self_id) {
                Some(card) => {
                    println!("[her] 群 {gid} 的群名片：{card}");
                    self_cards.insert(gid, card);
                }
                None => {
                    println!("[her] 群 {gid} 无群名片（或查询失败）");
                }
            }
        }
    }
}

/// #192 (F3): events refused while the configuration cannot be read (outside reserved2, which holds them) go to the
/// run record at most once a minute, also across a recovery, with the number refused since the previous record.
#[derive(Default)]
struct UnreadableRefusals {
    count: u64,
    recorded_at: Option<std::time::Instant>,
}

impl UnreadableRefusals {
    const EVERY: std::time::Duration = std::time::Duration::from_secs(60);

    /// One more refused event; the number to record now, when a record is due.
    fn note(&mut self, now: std::time::Instant) -> Option<u64> {
        self.count += 1;
        self.due(now)
    }

    /// The configuration reads again: the number refused since the last record, once a record is due (the ingress
    /// loop asks again until it is recorded).
    fn flush(&mut self, now: std::time::Instant) -> Option<u64> {
        self.due(now)
    }

    fn due(&mut self, now: std::time::Instant) -> Option<u64> {
        if self.count == 0
            || self
                .recorded_at
                .is_some_and(|at| now.saturating_duration_since(at) < Self::EVERY)
        {
            return None;
        }
        self.recorded_at = Some(now);
        Some(std::mem::take(&mut self.count))
    }
}

/// #192 (F3): one run-record line for `count` events refused while the configuration could not be read.
fn record_unreadable_refusals(context: &runtime::RuntimeContext, count: u64) {
    recovery_log::record(
        context,
        run_record::Trigger::Turn,
        run_record::Component::Queue,
        "config-unreadable",
        run_record::Outcome::Failed,
        &format!("{count} inbound event(s) not processed: the configuration could not be read"),
    );
}

/// Wake configurations written to the state file by a tool or the console (`confirmedAt` changed) reach the
/// running state machine of the conversation, tracked directly on each `session::Driver`.
pub(crate) fn sync_wake_configs(
    context: &runtime::RuntimeContext,
    cfg: &Value,
    state: &Value,
    drivers: &mut HashMap<String, session::Driver>,
    now: i64,
) {
    // Finite sleeps must work after restart even before the first inbound event.
    // The live reserved2 hub owns general driver creation and turn lifecycle.
    if crate::config::social_v2_enabled(cfg)
        && state.get("paused").and_then(Value::as_bool) != Some(true)
        && is_reserved2_mode(context)
    {
        if let Some(conversations) = state.get("conversations").and_then(Value::as_object) {
            for (key, conversation) in conversations {
                let finite = crate::conversation_state::Conversation::from_value(conversation)
                    .and_then(|c| c.wake_config().cloned())
                    .is_some_and(|wc| wc.is_infinite_false() && wc.sleep_until_ms().is_some());
                if finite && social_state::mimic_admitted(cfg, key) {
                    drivers.entry(key.clone()).or_insert_with(|| {
                        session::Driver::new(
                            session::scheduler_from_state(wake_cfg_of(cfg), conversation),
                            text_seed(key, None),
                        )
                    });
                }
            }
        }
    }
    for (key, driver) in drivers.iter_mut() {
        if !social_state::mimic_admitted(cfg, key) {
            continue;
        }
        let Some(wc_val) = state
            .get("conversations")
            .and_then(|c| c.get(key))
            .and_then(|c| c.get("wakeConfig"))
        else {
            continue;
        };
        let Some(wc_record) = crate::conversation_state::WakeConfigRecord::from_value(wc_val) else {
            continue;
        };
        if matches!(
            crate::wake_sm::sync_driver_wake_config(driver, &wc_record, now),
            crate::wake_sm::WakeSyncOutcome::Adopted
        ) {
            println!(
                "[her] {key} 已刷新唤醒设定（操作来源 {}）",
                wc_record.confirmed_by().unwrap_or("?")
            );
        }
    }
}

pub(crate) fn now_ms() -> u128 {
    crate::parity_clock::now_ms() as u128
}

pub(crate) fn plain_text(msg: &Value, self_id: i64) -> (String, bool, Option<i64>) {
    let segs = match msg.as_array() {
        Some(a) => a.clone(),
        None => return (msg.as_str().unwrap_or("").to_string(), false, None),
    };
    let mut text = String::new();
    let mut at_self = false;
    let mut reply_id: Option<i64> = None;
    for seg in segs {
        let ty = seg.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let data = seg.get("data").cloned().unwrap_or(json!({}));
        match ty {
            "text" => {
                if let Some(t) = data.get("text").and_then(|v| v.as_str()) {
                    text.push_str(t);
                }
            }
            "at" => {
                let qq = data
                    .get("qq")
                    .map(|v| match v {
                        Value::String(s) => s.clone(),
                        _ => protocol_integer(v)
                            .filter(|id| *id > 0)
                            .map(|id| id.to_string())
                            .unwrap_or_default(),
                    })
                    .unwrap_or_default();
                if qq == self_id.to_string() {
                    at_self = true;
                } else {
                    text.push_str(&format!("@{qq}"));
                }
            }
            "reply" => {
                if reply_id.is_none() {
                    reply_id = data.get("id").and_then(protocol_integer);
                }
            }
            "record" => text.push_str("[语音]"),
            "image" | "face" | "mface" | "video" | "file" => text.push_str("[媒体]"),
            _ => {}
        }
    }
    (text, at_self, reply_id)
}

/// Her current nickname, or in a group her group card, appears in the lowercased text.
pub(crate) fn names_self(
    ev: &Event,
    lower: &str,
    self_nick: &str,
    self_cards: &HashMap<i64, String>,
) -> bool {
    let is_group = ev.message_type == "group" || ev.group_id.is_some();
    let mut aliases: Vec<String> = Vec::new();
    if !self_nick.is_empty() {
        aliases.push(self_nick.to_lowercase());
    }
    if is_group {
        if let Some(card) = ev.group_id.and_then(|g| self_cards.get(&g)) {
            if !card.is_empty() {
                aliases.push(card.to_lowercase());
            }
        }
    }
    aliases.iter().any(|a| lower.contains(a))
}

/// Evaluate whether an inbound OneBot frame wakes a reserved2 conversation and with which reason.
///
/// Precedence and shapes (pinned by `event_shape_matrix`, `group_poke_notice_wakes`,
/// `private_always_wakes`, and `reserved2_trigger_precedence_matches_frozen_js`):
/// 1. `notice` with `sub_type == "poke"` (group or private, since pokes lack `message_type`)
///    wakes as `"poke"` when `tr.poke` is enabled, the sender is not `self_id` (else `"poke:selfskip"`),
///    and when `tr.poke_target_only` is true, `target_id == Some(self_id)` with `self_id != 0` (else `"poke:other-target"`).
/// 2. Non-group `message` events always wake as `"private"`; other non-message frames do not wake.
/// 3. Group `message` events check `anyMessage`, `atMention`, `nameMention`, `keywords`,
///    directed `question`, `speaker:<card||nickname||userId>`, and deterministic `probability`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn decide(
    ev: &Event,
    text: &str,
    at_self: bool,
    self_nick: &str,
    self_cards: &HashMap<i64, String>,
    tr: &Triggers,
    question_directed: bool,
) -> (bool, String) {
    let lower = text.to_lowercase();
    // Group pokes carry `group_id` with an empty `message_type`, so check both fields.
    let is_group = ev.message_type == "group" || ev.group_id.is_some();

    if ev.post_type == "notice" && ev.sub_type == "poke" {
        if !tr.poke {
            return (false, "no-trigger".into());
        }
        let self_id = ev.self_id.unwrap_or(0);
        let sender = ev.sender_id.or(ev.user_id).unwrap_or(0);
        if sender != 0 && sender == self_id {
            return (false, "poke:selfskip".into());
        }
        if tr.poke_target_only && (self_id == 0 || ev.target_id != Some(self_id)) {
            return (false, "poke:other-target".into());
        }
        return (true, "poke".into());
    }

    if !is_group {
        if ev.post_type != "message" {
            return (false, "no-trigger".into());
        }
        return (true, "private".into());
    }
    // Non-message events other than pokes never enter group trigger evaluation.
    if ev.post_type != "message" {
        return (false, "no-trigger".into());
    }
    if tr.any_message {
        return (true, "anyMessage".into());
    }
    if tr.at_mention && at_self {
        return (true, "atMention".into());
    }
    if tr.name_mention && names_self(ev, &lower, self_nick, self_cards) {
        return (true, "nameMention".into());
    }
    if let Some(kw) = crate::wake_words::find_matching_keyword(&lower, &tr.keywords) {
        return (true, format!("keyword:{kw}"));
    }
    // Direction is established from conversation evidence before this decision.
    if tr.question && question_directed {
        return (true, "question".into());
    }
    if !tr.speaker_ids.is_empty() {
        let uid = ev.user_id.unwrap_or(0).to_string();
        if tr.speaker_ids.iter().any(|v| v.to_string().trim_matches('"') == uid) {
            let label = ev
                .sender
                .as_ref()
                .map(|s| {
                    if !s.card.trim().is_empty() {
                        s.card.trim().to_string()
                    } else if !s.nickname.trim().is_empty() {
                        s.nickname.trim().to_string()
                    } else {
                        uid.clone()
                    }
                })
                .unwrap_or_else(|| uid.clone());
            return (true, format!("speaker:{label}"));
        }
    }
    if tr.probability > 0.0 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        // Deterministic per `(text, user_id)` so replay and offline regression remain reproducible.
        text.hash(&mut h);
        ev.user_id.hash(&mut h);
        let r = (h.finish() % 10_000) as f64 / 10_000.0;
        if r < tr.probability {
            return (true, "probability".into());
        }
    }

    (false, "no-trigger".into())
}

fn is_loopback_ws_url(url: &str) -> bool {
    let Some(authority_and_path) = url.strip_prefix("ws://") else {
        return false;
    };
    let authority = authority_and_path.split('/').next().unwrap_or("");
    if authority.contains('@') || authority.is_empty() {
        return false;
    }
    let host = if let Some(rest) = authority.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        authority
            .rsplit_once(':')
            .map(|(host, _)| host)
            .unwrap_or(authority)
    };
    matches!(host, "localhost" | "127.0.0.1" | "::1")
}

fn parse_live_groups(value: Option<&str>) -> Vec<String> {
    value
        .into_iter()
        .flat_map(|groups| groups.split(','))
        .map(str::trim)
        .filter(|group| !group.is_empty())
        .map(|group| {
            if group.bytes().all(|byte| byte.is_ascii_digit()) {
                format!("group:{group}")
            } else {
                group.to_string()
            }
        })
        .collect()
}

pub(crate) fn append_runtime_json_line(
    context: &runtime::RuntimeContext,
    relative: &str,
    record: &Value,
) -> Result<(), Box<dyn std::error::Error>> {
    let safe = activity::mask_json_session_tokens(record, &activity::known_session_tokens(context));
    let mut line = serde_json::to_vec(&safe)?;
    line.push(b'\n');
    context
        .append_bytes(runtime::RuntimeArea::Logs, relative, &line)
        .map_err(std::io::Error::other)?;
    Ok(())
}

/// Extract wake scheduling parameters from `config.json` (shared across live bridge and tests).
pub(crate) fn wake_cfg_of(cfg_raw: &Value) -> wake::WakeCfg {
    use crate::settings::{reply, wake_timing as timing};
    wake::WakeCfg {
        zone: local_time::configured_zone(cfg_raw),
        turn_hard_cap_ms: wake::turn_budget(cfg_raw).hard_cap_ms,
        turn_ceiling_ms: wake::turn_ceiling_ms(cfg_raw),
        enabled: cfg_raw.pointer("/socialV2/enabled") != Some(&Value::Bool(false)),
        reply_wake_quiet_ms: Some(reply::WAKE_QUIET.integer(cfg_raw)),
        preempt_after_ms: timing::PREEMPT.integer(cfg_raw),
        batch_window_ms: timing::BATCH.integer(cfg_raw),
        auto_reply_check_ms: timing::AUTO_REPLY_CHECK.integer(cfg_raw),
        max_wake_per_minute: timing::RATE_MIN.integer(cfg_raw),
        max_wake_per_hour: timing::RATE_HOUR.integer(cfg_raw),
        directed_max_wake_per_minute: timing::DIRECTED_RATE_MIN.integer(cfg_raw),
        directed_max_wake_per_hour: timing::DIRECTED_RATE_HOUR.integer(cfg_raw),
        proactive_enabled: timing::PROACTIVE_ENABLED.switch(cfg_raw),
        proactive_min_ms: timing::PROACTIVE_MIN.integer(cfg_raw),
        proactive_max_ms: timing::PROACTIVE_MAX.integer(cfg_raw),
        proactive_idle_ms: timing::PROACTIVE_IDLE.integer(cfg_raw),
        proactive_probability: timing::PROACTIVE_PROBABILITY.probability(cfg_raw),
        proactive_quiet_start_hour: timing::PROACTIVE_QUIET_START.integer(cfg_raw).clamp(0, 23) as u8,
        proactive_quiet_end_hour: timing::PROACTIVE_QUIET_END.integer(cfg_raw).clamp(0, 23) as u8,
        proactive_max_self_msgs_per_hour: timing::PROACTIVE_MAX_SELF_MSGS_PER_HOUR.integer(cfg_raw).max(0) as usize,
        quota_backoff_sleep_multiplier: timing::QUOTA_BACKOFF_SLEEP_MULTIPLIER.probability(cfg_raw),
        ..wake::WakeCfg::default()
    }
}

enum SingleInstance {
    Acquired(lifecycle::OwnerGuard),
    Held,
    Unknown(String),
}

/// The OS-held owner gate, not the age or contents of a lock file, decides ownership.
fn acquire_single_instance_outcome(context: &runtime::RuntimeContext) -> SingleInstance {
    let relative = "logs/rbridge-live.lock";
    let path = match context.resolve_path(
        runtime::RuntimeArea::Data,
        relative,
        runtime::PathIntent::WriteFile,
    ) {
        Ok(path) => path,
        Err(e) => {
            println!("[her] owner path unavailable: {e}");
            return SingleInstance::Unknown(e.to_string());
        }
    };
    let identity = match lifecycle::current_identity() {
        Ok(identity) => identity,
        Err(e) => {
            println!("[her] identity unavailable: {e}");
            return SingleInstance::Unknown(e);
        }
    };
    let groups = {
        let args: Vec<String> = std::env::args().collect();
        Some(parse_live_groups(
            args.iter()
                .position(|a| a == "--live-groups")
                .and_then(|i| args.get(i + 1))
                .map(String::as_str),
        ))
    };
    match lifecycle::OwnerGate::new(path).acquire(
        "live",
        identity,
        groups,
        now_ms() as i64,
        std::time::Duration::from_millis(1500),
    ) {
        lifecycle::Acquire::Acquired(owner) => SingleInstance::Acquired(owner),
        other @ lifecycle::Acquire::Held { .. } => {
            println!("[her] owner unavailable: {other:?}");
            SingleInstance::Held
        }
        lifecycle::Acquire::Unknown(reason) => {
            println!("[her] owner gate error: {reason}");
            SingleInstance::Unknown(reason)
        }
    }
}

#[cfg(test)]
fn acquire_single_instance(context: &runtime::RuntimeContext) -> Option<lifecycle::OwnerGuard> {
    match acquire_single_instance_outcome(context) {
        SingleInstance::Acquired(owner) => Some(owner),
        SingleInstance::Held | SingleInstance::Unknown(_) => None,
    }
}

/// Initialize the live turn engine before publishing a heartbeat. A missing or corrupt candidate
/// session map or dependency is a startup failure; the process must
/// not claim that it has taken over a session when it cannot answer it.
fn prepare_live_pipeline(
    context: &runtime::RuntimeContext,
    cfg: &Value,
    live_mode: bool,
    live_groups: &[String],
) -> Result<Option<turn_engine::TurnEngine>, String> {
    if !live_mode || live_groups.is_empty() {
        return Ok(None);
    }
    match turn_engine::TurnEngine::new(context, cfg, true) {
        Ok(engine) => {
            println!("[her] LIVE 模式：会真的建会话并发送 QQ 消息");
            Ok(Some(engine))
        }
        Err(error) => Err(format!(
            "isolated live pipeline initialization failed; refusing to publish a live heartbeat: {error}"
        )),
    }
}

type LiveStartup = (Vec<String>, Option<turn_engine::TurnEngine>);

fn prepare_live_startup(
    context: &runtime::RuntimeContext,
    cfg_raw: &Value,
    args: &[String],
) -> Result<LiveStartup, Box<dyn std::error::Error>> {
    social_state::mode_checked(context)
        .map_err(|error| -> Box<dyn std::error::Error> { error.into_http().1.into() })?;
    let live_groups = args
        .iter()
        .position(|arg| arg == "--live-groups")
        .and_then(|index| args.get(index + 1))
        .map(String::as_str);
    let live_groups = parse_live_groups(live_groups);
    if let Some(missing) = rollout_mismatch(cfg_raw, &live_groups) {
        println!("[her] ❌ 灰度配置不一致，拒绝启动：");
        println!("           config.json 的 rollout.rustGroups 里有 {missing:?}");
        println!("           命令行 --live-groups = {live_groups:?}");
        println!("           这些会话会被 JS 让出、Rust 又不服务 —— 等于静默失联。");
        println!("           应当把它们补进启动参数里，或者从配置文件的灰度群组列表中移走。");
        std::process::exit(2);
    }
    let pipeline = prepare_live_pipeline(context, cfg_raw, true, &live_groups)
        .map_err(|error| -> Box<dyn std::error::Error> { error.into() })?;
    Ok((live_groups, pipeline))
}

fn publish_live_heartbeat(
    context: &runtime::RuntimeContext,
    name: &str,
    groups: &[String],
    gateway_connected: bool,
) {
    let state = if gateway_connected {
        "ready"
    } else {
        "waiting-for-gateway"
    };
    let payload = json!({
        "ts": now_ms(),
        "pid": std::process::id(),
        "live": !groups.is_empty(),
        "groups": groups,
        "state": state,
        "gatewayConnected": gateway_connected,
    });
    let _ = context.write_atomic(
        runtime::RuntimeArea::Data,
        name,
        payload.to_string().as_bytes(),
    );
}

fn set_gateway_connected(tx: &tokio::sync::watch::Sender<bool>, ready: bool) {
    tx.send_if_modified(|connected| {
        if *connected == ready {
            false
        } else {
            *connected = ready;
            true
        }
    });
}

/// Feed one group message to the slang window and, when due, start an extraction in the background.
pub(crate) fn feed_slang(
    learning: &slang_learn::SlangLearning,
    auto: bool,
    cfg_raw: &Value,
    key: &str,
    sender: &str,
    body: &str,
) {
    let feed = learning.try_feed_window(key, sender, body);
    if let Err(error) = &feed {
        crate::safe_println!("[slang] 候选黑话窗口读写失败：{error}");
    }
    let trigger = matches!(feed, Ok(true))
        && auto
        && match learning.try_maybe_trigger(cfg_raw, key) {
            Ok(trigger) => trigger,
            Err(error) => {
                crate::safe_println!("[slang] 候选黑话窗口读取失败：{error}");
                false
            }
        };
    if trigger {
        println!("[slang] 触发黑话抽取：{key}");
        if let Err(error) = learning.spawn_auto(cfg_raw.clone(), key.to_string()) {
            crate::safe_println!("[slang] 无法排队抽取：{error}");
        }
    }
}

/// Query our group card in one group over OneBot HTTP (WS may not implement this action).
fn fetch_group_card(ob: &onebot::OneBot, gid: i64, self_id: i64) -> Option<String> {
    let v = ob.request_with_timeout(
        "get_group_member_info",
        json!({ "group_id": gid, "user_id": self_id, "no_cache": false }),
        std::time::Duration::from_secs(8),
    )?;
    v.get("data")?
        .get("card")?
        .as_str()
        .filter(|c| !c.is_empty())
        .map(|c| c.to_string())
}

/// Parse `private:123` / `group:456` target strings into `onebot::Target`.
pub(crate) fn parse_target(
    spec: &str,
    cfg: &serde_json::Value,
) -> Result<onebot::Target, Box<dyn std::error::Error>> {
    if let Some(id) = spec.strip_prefix("private:") {
        return Ok(onebot::Target::Private(id.parse()?));
    }
    if let Some(id) = spec.strip_prefix("group:") {
        return Ok(onebot::Target::Group(id.parse()?));
    }
    let Some(owner) = crate::config::owner_id(cfg) else {
        return Err("target 格式错误且读不到 ownerQQ".into());
    };
    Ok(onebot::Target::Private(owner.as_i64()))
}

/// Second-generation simulation (`reserved2`) wake orchestration inside the live bridge.
struct SimulationBridge {
    hub: Box<reserved2::Hub>,
    events: u64,
}

impl SimulationBridge {
    fn new(
        context: &runtime::RuntimeContext,
        journal: inbound::SharedJournal,
        live_groups: Vec<String>,
    ) -> Self {
        Self {
            hub: Box::new(reserved2::Hub::new(context, journal, live_groups)),
            events: 0,
        }
    }

    fn note_event(&mut self) {
        self.events += 1;
    }

    fn counters(&self) -> (u64, u64) {
        (self.events, 0)
    }

    fn reset_connection(&mut self) {
        self.events = 0;
    }

    async fn tick(&mut self, self_nick: &str, self_id: i64) -> Result<(), Box<dyn std::error::Error>> {
        if let Err(error) = self.hub.tick(self_nick, self_id).await {
            println!("[mimic] scheduler error: {error}");
        }
        Ok(())
    }

    async fn stt_ready(&self) {
        if self.hub.has_stt_holds() {
            self.hub.stt_notified().await;
        } else {
            std::future::pending::<()>().await;
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_event(
        &mut self,
        routed: &social_state::ModeStamp,
        event_cfg: Value,
        ev: &Event,
        text: &str,
        replayed: bool,
        self_id: i64,
        self_nick: &str,
        self_cards: &HashMap<i64, String>,
        visual: Option<crate::media::visual::wake::Grant>,
    ) -> Option<String> {
        if routed.mode != crate::config::Mode::Mimic {
            return None;
        }
        match self
            .hub
            .handle_with_config(
                event_cfg, routed, ev, text, replayed, self_id, self_nick, self_cards, visual,
            )
            .await
        {
            Ok(pending) => pending,
            Err(error) => {
                println!("[mimic] ingress error: {error}");
                None
            }
        }
    }
}

pub(crate) async fn run(
    runtime_context: &runtime::RuntimeContext,
    args: &[String],
) -> Result<(), Box<dyn std::error::Error>> {
    let gate_path = runtime_context.resolve_path(
        runtime::RuntimeArea::Data,
        "lifecycle/lifecycle.lock",
        runtime::PathIntent::WriteFile,
    )?;
    let _live_transition = lifecycle::lock_with_wait(&gate_path, std::time::Duration::from_secs(5))?;
    let desired = lifecycle::DesiredStore::new(runtime_context.data_dir().join("lifecycle"));
    match lifecycle::effective(&desired.read(), now_ms() as i64) {
        lifecycle::Effective::Act { wants, .. } if wants.live => {}
        _ => {
            eprintln!("[her] desired state does not permit live startup");
            std::process::exit(3);
        }
    }
    let lock = match acquire_single_instance_outcome(runtime_context) {
        SingleInstance::Acquired(lock) => lock,
        SingleInstance::Held => {
            recovery_log::record(
                runtime_context,
                run_record::Trigger::Startup,
                run_record::Component::Process,
                "single-instance",
                run_record::Outcome::Skipped,
                "another bridge process owns this runtime; this one exits",
            );
            return Ok(());
        }
        SingleInstance::Unknown(reason) => {
            recovery_log::record(
                runtime_context,
                run_record::Trigger::Startup,
                run_record::Component::Process,
                "single-instance",
                run_record::Outcome::Unknown,
                &reason,
            );
            return Err(reason.into());
        }
    };
    let mut ws = runtime_context
        .dependency_url("onebot_ws")
        .filter(|url| is_loopback_ws_url(url))
        .ok_or("isolated runtime requires a loopback onebot_ws dependency")?
        .to_string();
    let selected = args
        .iter()
        .position(|arg| arg == "--live-groups")
        .and_then(|index| args.get(index + 1));
    let groups = parse_live_groups(selected.map(String::as_str));
    let _source_owner = lifecycle::acquire_message_source(&ws, &groups)?;
    drop(_live_transition);
    recovery_log::bind_default(runtime_context);
    recovery_log::record(
        runtime_context,
        run_record::Trigger::Startup,
        run_record::Component::Process,
        "start",
        run_record::Outcome::Ok,
        "live bridge process started",
    );
    dependency_watch::install_crash_marker(runtime_context);
    runtime::sweep_stale_temps(runtime_context);
    runtime_context.migrate_settings_from_config_json()?;
    crate::evolution_store::import_legacy_if_present(runtime_context)
        .map_err(|(_, error)| error)?;
    // The marker is diagnostic; only the held OS gate decides ownership.
    let mut lock_touched = std::time::Instant::now();

    if let Err(error) = crate::config_tx::reconcile_snowluma_mirror(runtime_context) {
        let safe_error = crate::model_view::scrub_secrets(
            &error,
            &crate::settings::stored_secrets(runtime_context).unwrap_or_default(),
        );
        crate::safe_eprintln!("[her] ⚠️ SnowLuma settings mirror reconciliation deferred: {safe_error}");
    }
    let mut cfg_raw = runtime_context.load_config_requiring_settings()?;
    crate::backup::sweep_stale_scratch(runtime_context, &cfg_raw);
    gateway_health::with(|h| h.configure(&cfg_raw));
    gateway_health::publish(runtime_context);
    let mut token = Some(onebot::ws_token_from_config(&cfg_raw)).filter(|t| !t.is_empty());

    println!("[her] mode: --live 已指定（是否真发消息还要看 --live-groups）");
    println!(
        "[her] connect {ws} (token {})",
        if token.is_some() { "ok" } else { "missing" }
    );
    // #186: the allow lists are read at each use below; startup reports only where they and rollout.rustGroups disagree.
    report_rollout_scope(runtime_context, &cfg_raw);

    let no_reconnect = args.iter().any(|a| a == "--no-reconnect");
    if no_reconnect {
        println!("[her] --no-reconnect：连接断开即退出（调试用）");
    }
    // Open the inbound journal before connecting so accepted frames can always be persisted.
    let journal = inbound::Journal::open(runtime_context)?;
    journal.recover_queued_gap_notices()?;
    let journal = inbound::SharedJournal::new(journal);
    let interrupted = journal.recover_interrupted(now_ms() as i64).await?;
    if !interrupted.is_empty() {
        println!(
            "[her] 上次运行中断的入站事件 {} 条：状态未知，不自动重提，已记入管理端",
            interrupted.len()
        );
        let notices = journal
            .run(move |j| j.interrupted_notice_details(&interrupted))
            .await?;
        let (notice_context, notice_cfg) = (runtime_context.clone(), cfg_raw.clone());
        tokio::task::spawn_blocking(move || {
            dependency_watch::report_interrupted(&notice_context, &notice_cfg, &notices);
        })
        .await?;
    }
    dependency_watch::report_last_crash(runtime_context, &cfg_raw);
    harness::route_health::reconcile_startup(runtime_context, &cfg_raw);
    if let Err(error) = harness::usage::reconcile_startup(runtime_context) {
        recovery_log::record(
            runtime_context,
            run_record::Trigger::Recovery,
            run_record::Component::ModelChain,
            "usage-reconcile-failed",
            run_record::Outcome::Failed,
            &error,
        );
    }
    let price_table = pricing::resolve(cfg_raw.get("pricing"));
    if let Err(error) = ledger::LedgerStorage::compact_if_needed(runtime_context, &price_table) {
        recovery_log::record(
            runtime_context,
            run_record::Trigger::Recovery,
            run_record::Component::ModelChain,
            "usage-compact-failed",
            run_record::Outcome::Failed,
            &error,
        );
    }
    // Reconcile durable clear markers and confirmed outbox history before live inventory reads
    // or starting simulation bridges; continue periodic maintenance regardless of WS state.
    let recover_ctx = runtime_context.clone();
    match tokio::task::spawn_blocking(move || turn_recovery::recover_history_pass(&recover_ctx))
        .await
    {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            crate::safe_println!("[recovery] 启动历史核对未完成，稍后重试：{error}");
        }
        Err(error) => {
            crate::safe_println!("[recovery] 启动历史核对线程失败，稍后重试：{error}");
        }
    }
    turn_recovery::spawn_history_maintenance(runtime_context.clone());

    // Validate local live state (rollout scope, session map, DSH credentials, dependencies)
    // before publishing any heartbeat or contacting the gateway. Once local initialization
    // succeeds, publish the waiting-for-gateway heartbeat immediately and spawn the single
    // heartbeat task so a down gateway does not cause a supervisor startup kill.
    let initial_startup = prepare_live_startup(runtime_context, &cfg_raw, args)?;
    if !initial_startup.0.is_empty() {
        println!("[her] 灰度接管：{:?}", initial_startup.0);
    }
    let mut simulation = SimulationBridge::new(
        runtime_context,
        journal.clone(),
        initial_startup.0.clone(),
    );
    let mut interaction_hub = None;
    let chat_workers = chat::Workers::default();
    // DSH probe, health snapshot for the console and the SnowLuma status poll: once per process, not per connection.
    tokio::spawn(dependency_watch::run(runtime_context.clone()));
    let _migration = crate::memory::spawn_live_migration(
        runtime_context.clone(),
        std::time::Duration::from_secs(30),
    );
    let _preparation = crate::digest::preparation::Worker::start(runtime_context.clone());
    // Reconnect pacing: doubling waits up to 30 s, reset only by a connection that delivered frames (no storm
    // during a long outage); a warning at the third failure in a row.
    let mut gateway_backoff = dependency::ReconnectBackoff::gateway();
    let mut heal_throttle = snowluma_heal::Throttle::default();
    let mut heal_http_token: Option<String> = None;
    // #186: the gap lists of the last readable configuration, for a reconnect that cannot read it.
    let mut gap_admitted = (
        social_state::admitted_ids(&cfg_raw, "group"),
        social_state::admitted_ids(&cfg_raw, "private"),
    );
    // #192 (F3) / #198: saved events held while the configuration cannot be read (plus bounded overflow tracking
    // and pending mute events), kept across reconnects, and the refusals not recorded yet.
    let mut hold_state = HoldState::new();
    let mut replay_queue = ReplayQueue::new();
    let mut refusals = UnreadableRefusals::default();
    let mut pending_mute_events: std::collections::VecDeque<PendingMuteEvent> =
        std::collections::VecDeque::new();
    let lock = std::sync::Arc::new(std::sync::Mutex::new(lock));
    let heartbeat_name = "rust-heartbeat-live.json";
    publish_live_heartbeat(runtime_context, heartbeat_name, &initial_startup.0, false);
    let (gateway_tx, mut gateway_rx) = tokio::sync::watch::channel(false);
    let heartbeat_task = {
        let groups = initial_startup.0.clone();
        let heartbeat_context = runtime_context.clone();
        let hb_lock = std::sync::Arc::clone(&lock);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_secs(15)) => {}
                    changed = gateway_rx.changed() => {
                        if changed.is_err() {
                            break;
                        }
                    }
                }
                let connected = *gateway_rx.borrow_and_update();
                if let Ok(mut guard) = hb_lock.lock() {
                    let _ = guard.refresh(now_ms() as i64);
                }
                publish_live_heartbeat(&heartbeat_context, heartbeat_name, &groups, connected);
            }
        })
    };
    let mut initial_startup = Some(initial_startup);
    'reconnect: loop {
        // Isolated startup validates all selected-root state before contacting its WebSocket.
        // Keep this inside the reconnect loop: a failed handshake drops this candidate pipeline,
        // and the next attempt repeats local validation before dialing again. The selected-root
        // gate is already held, so pipeline setup may create only its selected workspace folder.
        let (live_groups, pipeline) = if let Some(prepared) = initial_startup.take()
        {
            prepared
        } else {
            prepare_live_startup(runtime_context, &cfg_raw, args)?
        };

        if crate::guarded_fetch::block_public_hosts() && !is_loopback_ws_url(&ws) {
            return Err("isolated live runtime requires a loopback onebot_ws dependency".into());
        }
        let mut request = ws.as_str().into_client_request()?;
        if let Some(t) = &token {
            request
                .headers_mut()
                .insert("Authorization", format!("Bearer {t}").parse()?);
        }
        let connect_res = match tokio::time::timeout(
            std::time::Duration::from_secs(15),
            connect_async(request),
        )
        .await
        {
            Ok(res) => res.map_err(|e| e.to_string()),
            Err(_) => Err("gateway WebSocket connect timed out".to_string()),
        };
        let (mut stream, _resp) = match connect_res {
            Ok(x) => x,
            Err(e) => {
                let mut wait = gateway_backoff.on_failure(dependency::jitter_unit(
                    now_ms() as i64,
                    u64::from(gateway_backoff.streak()),
                ));
                println!(
                    "[her] 连接失败：{e}；{} 秒后重试（连续第 {} 次）",
                    wait / 1000,
                    gateway_backoff.streak()
                );
                gateway_health::with(|h| h.note_disconnected());
                gateway_health::publish(runtime_context);
                set_gateway_connected(&gateway_tx, false);
                let secrets = {
                    let mut list = crate::model_view::collect_secrets(runtime_context, &cfg_raw);
                    for tok in [token.as_ref(), heal_http_token.as_ref()].into_iter().flatten() {
                        if !list.contains(tok) {
                            list.push(tok.clone());
                        }
                    }
                    list.sort_unstable_by_key(|s| std::cmp::Reverse(s.len()));
                    list
                };
                let safe_err = crate::model_view::scrub_secrets(&format!("gateway connection failed: {e}"), &secrets);
                recovery_log::record(
                    runtime_context,
                    run_record::Trigger::Timer,
                    run_record::Component::Onebot,
                    "connect-failed",
                    run_record::Outcome::Failed,
                    &safe_err,
                );
                if gateway_backoff.should_warn() {
                    println!(
                        "[her] ⚠️ 与网关的连接已连续失败 {} 次，继续按退避重试",
                        gateway_backoff.streak()
                    );
                    recovery_log::record(
                        runtime_context,
                        run_record::Trigger::Timer,
                        run_record::Component::Onebot,
                        "connect-streak",
                        run_record::Outcome::Failed,
                        &format!(
                            "{} failed connection attempts in a row; retrying with backoff",
                            gateway_backoff.streak()
                        ),
                    );
                }
                if dependency_watch::adopt_heal(
                    runtime_context,
                    &mut heal_throttle,
                    &format!("connect failed {e}"),
                    &mut ws,
                    &mut token,
                    &mut heal_http_token,
                    &mut cfg_raw,
                )
                .await
                {
                    wait = 500;
                }
                if lock_touched.elapsed().as_secs() >= 10 {
                    if let Ok(mut guard) = lock.lock() {
                        let _ = guard.refresh(now_ms() as i64);
                    }
                    lock_touched = std::time::Instant::now();
                }
                tokio::time::sleep(std::time::Duration::from_millis(wait)).await;
                continue 'reconnect;
            }
        };
        println!("[her] connected");
        gateway_health::with(|h| h.note_connected());
        gateway_health::publish(runtime_context);
        if gateway_backoff.streak() > 0 {
            recovery_log::record(
                runtime_context,
                run_record::Trigger::Recovery,
                run_record::Component::Onebot,
                "reconnected",
                run_record::Outcome::Ok,
                &format!(
                    "gateway connected again after {} failed attempts",
                    gateway_backoff.streak()
                ),
            );
        }
        let mut got_traffic = false;

        if let Err(e) = stream
            .send(Message::Text(
                json!({"action":"get_login_info","params":{},"echo":"login"}).to_string(),
            ))
            .await
        {
            println!("[her] 登录信息发送失败：{e}（继续，等下一轮重连）");
        }

        let mut self_id: i64 = 0;
        let mut self_nick = String::new();
        let mut self_cards: HashMap<i64, String> = HashMap::new();

        // Idle-chat skip probability from `socialV2.social.skipProbability`.
        let http_base = runtime_context
            .dependency_url("onebot")
            .ok_or("isolated runtime requires a OneBot HTTP endpoint")?
            .to_string();
        let http_token = heal_http_token
            .clone()
            .unwrap_or_else(|| onebot::access_token_from_config(&cfg_raw));
        let http_ob = onebot::OneBot::try_new_url(&http_base, http_token.clone())
            .map_err(|_| "isolated runtime requires a valid loopback OneBot HTTP endpoint")?;

        // Disconnect gap recovery and replay before accepting new frames from the socket.
        {
            gap_admitted = gap_lists(runtime_context.load_config(), &gap_admitted);
            let (groups, privates) = gap_admitted.clone();
            let opened = journal
                .open_reconnect_gaps(groups, privates, now_ms() as i64)
                .await;
            if let Err(error) = opened {
                println!("[her] ❌ 断线缺口记录失败：{error}");
            }
            let history_ob = http_ob.clone();
            let recovery_context = runtime_context.clone();
            let (gap_context, gap_cfg) = (runtime_context.clone(), cfg_raw.clone());
            let spawned = inbound::spawn_gap_recovery(
                move || inbound::Journal::open(&recovery_context),
                move |group_id, seq| inbound::fetch_group_history(&history_ob, group_id, seq),
                now_ms() as i64,
                move |result| {
                    match result {
                        Ok(report) => {
                            if !report.is_empty() {
                                println!("[her] 断线缺口补收结果：{}", report.join("；"));
                            }
                        }
                        Err(error) => println!("[her] ❌ 断线缺口补收失败：{error}"),
                    }
                    dependency_watch::report_unresolved_gaps(
                        &gap_context,
                        &gap_cfg,
                        "inbound-gap",
                    );
                },
            );
            if spawned.is_none() {
                println!("[her] 上一次缺口补收仍在进行，本次只记录缺口");
                let (notice_context, notice_cfg) = (runtime_context.clone(), cfg_raw.clone());
                tokio::task::spawn_blocking(move || {
                    dependency_watch::report_unresolved_gaps(
                        &notice_context,
                        &notice_cfg,
                        "inbound-gap-opened",
                    );
                })
                .await?;
            }
        }
        let mut seen = inbound::SeenTracker::default();
        let mut mute_refresh_armed = false;
        let mut group_cards_pending = false;
        let mut unreadable_mute_warned = false;
        let mut unreadable_card_warned = false;
        let mut last_mute_recheck = std::time::Instant::now();
        let mut last_prune = std::time::Instant::now();
        let mut active_prune: Option<tokio::task::JoinHandle<()>> = None;
        let (selection, replay_cfg) = event_snapshot(runtime_context);
        if let Err(error) = &replay_cfg {
            println!("[her] ❌ 读取配置失败，已保存的入站事件留待下次连接重放：{error}");
        }
        let saved = chat_workers.replayable(&journal).await?;
        let settle = hold_state.reconnect_admitted(
            runtime_context,
            &mut replay_queue,
            selection.as_ref().ok(),
            replay_cfg.as_ref().ok(),
            saved,
        );
        if !settle.is_empty() {
            journal.mark_handled(settle, now_ms() as i64).await?;
        }
        if !replay_queue.is_empty() {
            println!(
                "[her] 重放已保存但未处理完的入站事件 {} 条",
                replay_queue.len()
            );
        }

        if pipeline.is_some() {
            turn_recovery::spawn(runtime_context.clone());
        }
        let mut chat_hub: Option<chat::Hub> = if pipeline.is_some() {
            if interaction_hub.is_none() {
                interaction_hub = Some(closed_agent::Hub::start(runtime_context)?);
            }
            match chat::Hub::new(
                runtime_context,
                journal.clone(),
                &cfg_raw,
                interaction_hub.clone(),
            ) {
                Ok(hub) => Some(hub.with_workers(chat_workers.clone())),
                Err(error) => {
                    println!("[her] ❌ chat 模式不可用：{error}");
                    None
                }
            }
        } else {
            None
        };
        // Transition the heartbeat state to ready now that the gateway connection and
        // local recovery setup are active.
        set_gateway_connected(&gateway_tx, true);

        let slang_enabled = cfg_raw
            .get("slang")
            .and_then(|s| s.get("enabled"))
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let slang_learning = slang_learn::SlangLearning::new(runtime_context);
        if slang_enabled {
            slang_learning.start_catch_up();
        }

        let mut last_heartbeat_ms: u128 = 0;
        let shadow_flag = live_groups.is_empty();
        append_runtime_json_line(
            runtime_context,
            DECISION_NAME,
            &json!({
                "ts": now_ms(),
                "type": "start",
                "pid": std::process::id(),
                "shadow": shadow_flag,
                "groups": live_groups,
            }),
        )?;

        simulation.reset_connection();
        let mut ticker = tokio::time::interval(std::time::Duration::from_millis(500));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            let tick_now = now_ms() as i64;

            if lock_touched.elapsed().as_secs() >= 10 {
                if let Ok(mut guard) = lock.lock() {
                    let _ = guard.refresh(tick_now);
                }
                lock_touched = std::time::Instant::now();
            }
            if last_prune.elapsed().as_secs() >= 3600
                && active_prune.as_ref().is_none_or(|handle| handle.is_finished())
            {
                last_prune = std::time::Instant::now();
                let pruning = journal.clone();
                active_prune = Some(tokio::spawn(async move {
                    if let Err(error) = pruning.prune(now_ms() as i64).await {
                        println!("[her] ❌ 入站库保留清理失败：{error}");
                    }
                }));
            }
            hold_state.returned.extend(turn_recovery::take_resumable().into_iter().map(|item| item.event_key));
            let needs_recovery = hold_state.has_pending()
                || refusals.count > 0
                || !pending_mute_events.is_empty()
                || group_mute::has_deferred_notice_retry(runtime_context)
                || (self_id > 0
                    && (!mute_refresh_armed
                        || group_cards_pending
                        || group_mute::needs_connect_discovery_retry(runtime_context, false)));
            if needs_recovery {
                let (selection, cfg) = event_snapshot(runtime_context);
                if let Ok(now_cfg) = cfg {
                    unreadable_mute_warned = false;
                    unreadable_card_warned = false;
                    if !pending_mute_events.is_empty() && self_id > 0 {
                        let drained: Vec<_> = pending_mute_events.drain(..).collect();
                        for pending in drained {
                            match pending {
                                PendingMuteEvent::WholeGroup { gid, operator } => {
                                    let key = format!("group:{gid}");
                                    if mute_group_admitted(runtime_context, &now_cfg, &key) {
                                        let context = runtime_context.clone();
                                        let key_copy = key.clone();
                                        if let Err(error) = tokio::task::spawn_blocking(move || {
                                            group_mute::note_whole_group_notice(&context, &key_copy);
                                        })
                                        .await
                                        {
                                            println!("[mute] {key} 全员禁言通知的重试线程失败：{error}");
                                        }
                                        group_mute::spawn_refresh(
                                            runtime_context.clone(),
                                            http_base.clone(),
                                            http_token.clone(),
                                            self_id,
                                            vec![(gid, operator)],
                                        );
                                    }
                                }
                                PendingMuteEvent::SelfBan {
                                    gid,
                                    sub_type,
                                    duration,
                                    operator,
                                    at_ms,
                                } => {
                                    let key = format!("group:{gid}");
                                    if mute_group_admitted(runtime_context, &now_cfg, &key) {
                                        let context = runtime_context.clone();
                                        let cfg_copy = now_cfg.clone();
                                        let key_copy = key.clone();
                                        if let Err(error) = tokio::task::spawn_blocking(move || {
                                            group_mute::on_self_notice_at(
                                                &context,
                                                &cfg_copy,
                                                &key_copy,
                                                &sub_type,
                                                duration.as_ref(),
                                                operator,
                                                at_ms,
                                            );
                                        })
                                        .await
                                        {
                                            println!("[mute] {key} 禁言通知的重试线程失败：{error}");
                                        }
                                    }
                                }
                            }
                        }
                    }
                    group_mute::flush_pending_notices(runtime_context, &now_cfg);
                    if self_id > 0
                        && (!mute_refresh_armed
                            || group_mute::needs_connect_discovery_retry(runtime_context, true))
                    {
                        mute_refresh_armed = connect_mute_refresh(
                            runtime_context,
                            &http_base,
                            &http_token,
                            self_id,
                            &mut unreadable_mute_warned,
                        );
                    }
                    if self_id > 0 && group_cards_pending {
                        fetch_admitted_group_cards(&now_cfg, &http_ob, self_id, &mut self_cards);
                        group_cards_pending = false;
                    }
                    if let Some(count) = refusals.flush(std::time::Instant::now()) {
                        record_unreadable_refusals(runtime_context, count);
                    }
                    if !hold_state.returned.is_empty()
                        && selection.is_ok()
                        && hold_state
                            .retry_after
                            .is_none_or(|until| std::time::Instant::now() >= until)
                    {
                        let settle = hold_state.resume_admitted(
                            runtime_context,
                            &mut replay_queue,
                            selection.as_ref().ok(),
                            Some(&now_cfg),
                            chat_workers.replayable(&journal).await?,
                        );
                        if !settle.is_empty() {
                            journal.mark_handled(settle, now_ms() as i64).await?;
                        }
                    }
                    while replay_queue.is_empty()
                        && hold_state.returned.is_empty()
                        && hold_state.has_pending()
                        && hold_state
                            .retry_after
                            .is_none_or(|until| std::time::Instant::now() >= until)
                    {
                        let Ok(stamp) = &selection else {
                            break;
                        };
                        let mode = stamp.mode;
                        let had_held = !hold_state.held.is_empty();
                        let (replay, settle) = hold_state.drain_next_batch_admitted(
                            runtime_context,
                            mode,
                            &now_cfg,
                            &live_groups,
                            chat_workers.replayable(&journal).await?,
                        );
                        if !settle.is_empty() {
                            journal.mark_handled(settle, now_ms() as i64).await?;
                        }
                        hold_state.enqueue_recovered(&mut replay_queue, stamp, replay);
                        if !replay_queue.is_empty() {
                            println!(
                                "[her] the configuration reads again: replaying {} held inbound events",
                                replay_queue.len()
                            );
                            break;
                        }
                        if !had_held && !hold_state.has_pending() {
                            break;
                        }
                    }
                }
            }
            let replay = if hold_state.returned.is_empty() {
                next_replay_admitted(runtime_context, &journal, &mut replay_queue, &mut hold_state)
                    .await?
            } else {
                None
            };
            let (text, replay_origin, replayed_seq) =
                if let Some((queued, stamp, adm, cfg)) = replay {
                    (
                        queued.item.raw,
                        Some((queued.item.event_key, queued.item.conversation, stamp, adm, cfg)),
                        queued.seq,
                    )
                } else {
                    let msg = tokio::select! {
                        m = stream.next() => match m {
                            Some(m) => m,
                            None => break,
                        },
                        _ = simulation.stt_ready() => {
                            simulation.tick(&self_nick, self_id).await?;
                            continue;
                        }
                        _ = ticker.tick() => {
                            if self_id > 0 && last_mute_recheck.elapsed() >= group_mute::RECHECK_EVERY {
                                last_mute_recheck = std::time::Instant::now();
                                if let Ok(now_cfg) = runtime_context.load_config() {
                                    group_mute::flush_pending_notices(runtime_context, &now_cfg);
                                }
                                let groups: Vec<(i64, Option<i64>)> = group_mute::unknown_end_groups(runtime_context, parity_clock::now_ms())
                                    .into_iter()
                                    .map(|g| (g, None))
                                    .collect();
                                group_mute::spawn_refresh(runtime_context.clone(), http_base.clone(), http_token.clone(), self_id, groups);
                            }
                            simulation.tick(&self_nick, self_id).await?;
                            continue;
                        }
                    };
                    let msg = match msg {
                        Ok(m) => m,
                        Err(e) => {
                            println!("[her] WS 断开：{e}；准备重连");
                            break;
                        }
                    };
                    let text = match msg {
                        Message::Text(t) => t.to_string(),
                        Message::Binary(b) => String::from_utf8_lossy(&b).to_string(),
                        Message::Close(_) => break,
                        _ => continue,
                    };
                    (text, None, None)
                };
            let replayed = replay_origin.is_some();
            let replayed_event_key = replay_origin.as_ref().map(|(key, _, _, _, _)| key.clone());
            // Unpaired UTF-16 surrogate escapes (\uD800-\uDFFF) cannot be represented in UTF-8 `String`;
            // replace them with U+FFFD and log rather than dropping the frame.
            let (mut ev, text) = match crate::aux_text::parse_json_replacing_lone_surrogates::<Event>(&text)
            {
                Ok((ev, None)) => (ev, text),
                Ok((ev, Some(repaired))) => {
                    println!("[her] 入站帧含孤立代理项转义，已替换为 U+FFFD 后照常处理");
                    (ev, repaired)
                }
                Err(_) => {
                    // #46: QQ's whole-group mute notice has user_id 0, which `Event` refuses.
                    if !replayed && self_id > 0 {
                        if let Some((gid, operator)) = group_mute::whole_group_notice(&text) {
                            match runtime_context.load_config() {
                                Ok(now_cfg) => {
                                    if mute_group_admitted(
                                        runtime_context,
                                        &now_cfg,
                                        &format!("group:{gid}"),
                                    ) {
                                        let (context, key) =
                                            (runtime_context.clone(), format!("group:{gid}"));
                                        if let Err(error) = tokio::task::spawn_blocking(move || {
                                            group_mute::note_whole_group_notice(&context, &key)
                                        })
                                        .await
                                        {
                                            println!(
                                                "[mute] group:{gid} 全员禁言通知的处理线程失败：{error}"
                                            );
                                        }
                                        group_mute::spawn_refresh(
                                            runtime_context.clone(),
                                            http_base.clone(),
                                            http_token.clone(),
                                            self_id,
                                            vec![(gid, operator)],
                                        );
                                    }
                                }
                                Err(error) => {
                                    println!(
                                        "[mute] ⚠️ 读取配置失败（{error}），group:{gid} 全员禁言通知已暂存，待配置恢复后重试"
                                    );
                                    push_pending_mute(
                                        &mut pending_mute_events,
                                        PendingMuteEvent::WholeGroup { gid, operator },
                                    );
                                }
                            }
                        }
                    }
                    continue;
                }
            };
            if !replayed {
                got_traffic = true;
                if dependency_watch::note_frame(
                    &ev.post_type,
                    &ev.meta_event_type,
                    ev.status.as_ref(),
                ) {
                    gateway_health::publish(runtime_context);
                }
                if let Some(at) = seen.observe(now_ms() as i64, &ev.post_type) {
                    journal.touch_seen(at).await?;
                }
            }
            if !mute_refresh_armed {
                let me = if self_id > 0 {
                    self_id
                } else {
                    ev.self_id.unwrap_or(0)
                };
                if me > 0 {
                    mute_refresh_armed = connect_mute_refresh(
                        runtime_context,
                        &http_base,
                        &http_token,
                        me,
                        &mut unreadable_mute_warned,
                    );
                }
            }

            if ev.echo.is_some() {
                let echo_str = ev.echo.as_ref().and_then(|e| e.as_str());
                if let Some(echo) = echo_str {
                    if let Some(gid) = echo.strip_prefix("card:").and_then(|s| s.parse::<i64>().ok())
                    {
                        let card = ev
                            .data
                            .as_ref()
                            .and_then(|d| d.get("card"))
                            .and_then(|c| c.as_str())
                            .unwrap_or("")
                            .to_string();
                        if !card.is_empty() {
                            println!("[her] 群 {gid} 的群名片：{card}");
                            self_cards.insert(gid, card);
                        }
                    }
                }
                if echo_str == Some("login") {
                    let status_ok = ev
                        .status
                        .as_ref()
                        .and_then(Value::as_str)
                        .is_none_or(|s| s == "ok");
                    let retcode_ok = ev.retcode.is_none_or(|r| r == 0);
                    let valid_uid = ev
                        .data
                        .as_ref()
                        .and_then(|d| d.get("user_id"))
                        .and_then(protocol_integer)
                        .is_some_and(|id| id > 0);
                    gateway_health::with(|h| h.note_login(status_ok && retcode_ok && valid_uid));
                    gateway_health::publish(runtime_context);
                }
                if let Some(d) = &ev.data {
                    if self_nick.is_empty() {
                        if let Some(n) = d.get("nickname").and_then(|v| v.as_str()) {
                            self_nick = n.to_string();
                            self_id = d
                                .get("user_id")
                                .and_then(protocol_integer)
                                .filter(|id| *id > 0)
                                .unwrap_or(self_id);
                            println!("[her] identity {self_nick} ({self_id})");
                            let identity = serde_json::json!({
                                "userId": self_id.to_string(),
                                "nickname": self_nick,
                                "updatedAt": now_ms()
                            });
                            if let Err(error) = runtime_context.write_atomic(
                                runtime::RuntimeArea::Data,
                                "identity.json",
                                identity.to_string().as_bytes(),
                            ) {
                                println!("[her] identity.json 未能写入：{error}");
                            }
                            if (!http_token.is_empty()
                                || onebot::GatewayKind::from_config(&cfg_raw).is_onebot11())
                                && self_id != 0
                            {
                                match runtime_context.load_config() {
                                    Ok(now_cfg) => {
                                        fetch_admitted_group_cards(
                                            &now_cfg,
                                            &http_ob,
                                            self_id,
                                            &mut self_cards,
                                        );
                                        group_cards_pending = false;
                                    }
                                    Err(error) => {
                                        group_cards_pending = true;
                                        if !unreadable_card_warned {
                                            println!(
                                                "[her] ⚠️ 读取配置失败（{error}），群名片拉取已延后，待配置恢复后重试"
                                            );
                                            unreadable_card_warned = true;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                continue;
            }
            if ev.post_type == "meta_event" {
                if ev.meta_event_type == "heartbeat" {
                    let t = now_ms();
                    if t - last_heartbeat_ms >= 60_000 {
                        last_heartbeat_ms = t;
                        let (events, wakes) = simulation.counters();
                        println!("[her] heartbeat (events={events} wakes={wakes})");
                    }
                }
                continue;
            }
            // Chat history log (#58): every conversation, before self filtering, the allow list and mode dispatch.
            if !replayed {
                history_log::record_inbound(runtime_context, &text);
            }
            let mut recorded_in_loop = false;
            let is_message = ev.post_type == "message";
            let is_notice = ev.post_type == "notice";
            if !is_message && !is_notice {
                continue;
            }
            if self_id == 0 {
                self_id = ev.self_id.unwrap_or(0);
                if self_id > 0 {
                    let saved: Value = runtime_context
                        .read_optional_text(runtime::RuntimeArea::Data, "identity.json")
                        .ok()
                        .flatten()
                        .and_then(|text| serde_json::from_str(&text).ok())
                        .unwrap_or(Value::Null);
                    let id = self_id.to_string();
                    let nickname = if !self_nick.is_empty() {
                        self_nick.as_str()
                    } else if saved["userId"] == id {
                        saved["nickname"].as_str().unwrap_or("")
                    } else {
                        ""
                    };
                    let identity = json!({"userId": id, "nickname": nickname, "updatedAt": now_ms()});
                    if let Err(error) = runtime_context.write_atomic(
                        runtime::RuntimeArea::Data,
                        "identity.json",
                        identity.to_string().as_bytes(),
                    ) {
                        println!("[her] identity.json 未能写入：{error}");
                    }
                }
            }
            // #46: QQ's mute notice. Before the self filter (it names her own id) and before mode dispatch.
            if is_notice && ev.notice_type.as_ref().and_then(Value::as_str) == Some("group_ban") {
                let me = if self_id > 0 {
                    self_id
                } else {
                    ev.self_id.unwrap_or(0)
                };
                if let (false, Some(gid)) = (replayed, ev.group_id) {
                    if me > 0 && ev.user_id == Some(me) {
                        let operator = ev
                            .operator_id
                            .as_ref()
                            .and_then(protocol_integer)
                            .filter(|id| *id > 0);
                        match runtime_context.load_config() {
                            Ok(now_cfg) => {
                                if mute_group_admitted(
                                    runtime_context,
                                    &now_cfg,
                                    &format!("group:{gid}"),
                                ) {
                                    let (context, sub_type, duration, key) = (
                                        runtime_context.clone(),
                                        ev.sub_type.clone(),
                                        ev.duration.clone(),
                                        format!("group:{gid}"),
                                    );
                                    let log_key = key.clone();
                                    if let Err(error) = tokio::task::spawn_blocking(move || {
                                        group_mute::on_self_notice(
                                            &context,
                                            &now_cfg,
                                            &key,
                                            &sub_type,
                                            duration.as_ref(),
                                            operator,
                                        );
                                    })
                                    .await
                                    {
                                        println!("[mute] {log_key} 禁言通知的处理线程失败：{error}");
                                    }
                                }
                            }
                            Err(error) => {
                                println!(
                                    "[mute] ⚠️ 读取配置失败（{error}），group:{gid} 禁言通知已暂存，待配置恢复后处理"
                                );
                                push_pending_mute(
                                    &mut pending_mute_events,
                                    PendingMuteEvent::SelfBan {
                                        gid,
                                        sub_type: ev.sub_type.clone(),
                                        duration: ev.duration.clone(),
                                        operator,
                                        at_ms: parity_clock::now_ms(),
                                    },
                                );
                            }
                        }
                    }
                }
                continue;
            }
            let sender = if is_notice {
                ev.sender_id.or(ev.user_id)
            } else {
                ev.user_id
            }
            .or_else(|| ev.sender.as_ref().and_then(|s| s.user_id));
            if self_id > 0
                && (sender == Some(self_id)
                    || (is_message
                        && ev.sender.as_ref().and_then(|s| s.user_id) == Some(self_id)))
            {
                if let Some(ek) = replayed_event_key {
                    journal.mark_handled(vec![ek], now_ms() as i64).await?;
                }
                continue;
            }

            // #192 (F3) / #198: read config once here; while unreadable, reserved2, chat, and closed-agent hold
            // served events in order, and overflowed conversations block newer frames until replay catches up.
            let (selection, mut read) = match replay_origin {
                Some((event_key, conversation, stamp, adm, cfg)) => {
                    if held_conversation(&ev).as_deref() != Some(&conversation) {
                        return Err("journal conversation mismatch".into());
                    }
                    ev.admission_key = Some(event_key);
                    ev.admission = adm;
                    (Ok(stamp), Ok(cfg))
                }
                None => event_snapshot(runtime_context),
            };
            if is_message && !replayed {
                if let Some(key) = held_conversation(&ev) {
                    ev.admission_key = Some(ev.journal_key(&key, &text));
                }
            }
            let visual = if is_message && crate::media::visual::present(&ev.message) {
                let key = held_conversation(&ev).unwrap_or_default();
                let receipt = ev.journal_key(&key, &text);
                if replayed {
                    crate::media::visual::Intake::replay(journal.suppress_legacy_media(receipt).await?)
                } else if let (Ok(mode), Ok(cfg)) = (&selection, &read) {
                    crate::media::visual::Intake::capture(
                        runtime_context, cfg, &key, receipt, mode, ev.verified_visual_sender(self_id),
                    )
                } else {
                    crate::media::visual::Intake::Restricted
                }
            } else {
                crate::media::visual::Intake::Legacy
            };
            ev.suppress_legacy_media = visual.restricted();
            let mut wake_visual = None;
            let mut admission_failed = false;
            if !replayed {
                if let Some(key) = held_conversation(&ev) {
                    match social_state::capture_admission_with_epoch(
                        runtime_context, &key, matches!(visual, crate::media::visual::Intake::Live { .. }),
                    ) {
                        Ok((adm, epoch)) => {
                            if adm.mode.mode == crate::config::Mode::Mimic {
                                wake_visual = crate::media::visual::wake::Grant::bind(
                                    &visual, &ev, &key, &adm, epoch,
                                );
                            }
                            ev.admission = Some(adm);
                        }
                        Err(_) => {
                            admission_failed = true;
                            ev.suppress_legacy_media |= crate::media::visual::present(&ev.message);
                            if read.is_ok() {
                                read = Err("admission unavailable");
                            }
                        }
                    }
                }
            }
            let event_cfg = {
                let mode_res = selection.as_ref().map(|stamp| stamp.mode);
                let key = held_conversation(&ev).unwrap_or_default();
                let holds = !admission_failed
                    && match mode_res {
                        Ok(crate::config::Mode::Mimic) => reserved2_serves(&live_groups, &key),
                        Ok(mode @ (crate::config::Mode::ChatOnly | crate::config::Mode::ClosedAgent)) => {
                            is_message && mode_serves(mode, &live_groups, &key)
                        }
                        Err(_) => false,
                    };
                let refusable = !key.is_empty()
                    && (admission_failed
                        || (mode_res.is_err()
                            && (live_groups.is_empty() || reserved2_serves(&live_groups, &key))));
                match ingress_for(
                    read.is_ok(),
                    holds,
                    !replayed && (!replay_queue.is_empty() || hold_state.blocks_ingress(&key)
                        || (holds && social_state::check_pending_access(runtime_context, &key).is_err())),
                    refusable,
                ) {
                    Ingress::Handle => read?,
                    Ingress::Hold => {
                        let inbound_key = ev.journal_key(&key, &text);
                        let saved = replayed
                            || journal
                                .record_with_media_policy(
                                    inbound_key.clone(),
                                    key.clone(),
                                    text.clone(),
                                    now_ms() as i64,
                                    ev.admission.clone(),
                                    ev.suppress_legacy_media,
                                )
                                .await?
                                == inbound::Receipt::New;
                        if saved {
                            match hold_state.record_hold(&key, inbound_key, replayed_seq) {
                                HoldOutcome::Overflowed => {
                                    println!("[her] ⚠️ {key} event saved; {HELD_LIMIT} are held already, so overflow catch-up keeps arrival order");
                                }
                                HoldOutcome::Held if read.is_err() => {
                                    let error = read.err().unwrap_or_default();
                                    println!("[her] ⚠️ configuration unreadable ({error}): {key} event saved and held until it reads again");
                                }
                                HoldOutcome::Held => {
                                    println!("[her] {key} event saved and held behind the events held earlier");
                                }
                            }
                        }
                        continue;
                    }
                    Ingress::Refuse => {
                        let error = read.err().unwrap_or_default();
                        println!("[her] ❌ configuration unreadable ({error}): {key} event not processed");
                        if let Some(count) = refusals.note(std::time::Instant::now()) {
                            record_unreadable_refusals(runtime_context, count);
                        }
                        continue;
                    }
                    Ingress::Skip => {
                        if let Some(ek) = replayed_event_key {
                            journal.mark_handled(vec![ek], now_ms() as i64).await?;
                        }
                        continue;
                    }
                }
            };

            // Administrative release approval and persona switching are independent of participation mode.
            if is_message && pipeline.is_some() {
                let (plain, _, _) = plain_text(&ev.message, self_id);
                let persona_command = persona_command::is_persona_command(&plain);
                if persona_command || chat::is_update_command(&plain) {
                    let (kind, id) = if ev.message_type == "private" {
                        ("private", sender.unwrap_or(0))
                    } else {
                        ("group", ev.group_id.unwrap_or(0))
                    };
                    let key = format!("{kind}:{id}");
                    if id == 0 || !(live_groups.is_empty() || live_groups.contains(&key)) {
                        continue;
                    }
                    let inbound_key = ev.journal_key(&key, &text);
                    let user = sender.unwrap_or(0).to_string();
                    let administrator = crate::config::owner_id(&event_cfg)
                        .is_some_and(|owner| owner.matches_conversation(&key) && owner.matches_sender(&user));
                    if !administrator && !selection.as_ref().is_ok_and(|stamp| {
                        chat::ordinary_reply_allowed(&event_cfg, stamp.mode, &key)
                    }) {
                        if replayed || recorded_in_loop {
                            journal.retire_replay(inbound_key, now_ms() as i64).await?;
                        }
                        continue;
                    }
                    if !(replayed || recorded_in_loop)
                        && journal
                            .record_with_media_policy(
                                inbound_key.clone(),
                                key.clone(),
                                text.clone(),
                                now_ms() as i64,
                                ev.admission.clone(),
                                ev.suppress_legacy_media,
                            )
                            .await?
                            == inbound::Receipt::Duplicate
                    {
                        continue;
                    }
                    let _admission = if persona_command {
                        None
                    } else {
                        Some(release::turn_guard(runtime_context).await?)
                    };
                    let context = runtime_context.clone();
                    let result = tokio::task::spawn_blocking(move || {
                        if persona_command {
                            persona_command::handle(&context, &key, &user, &plain)
                        } else {
                            chat::handle_update_command(&context, &key, &user, &plain)
                        }
                    })
                    .await;
                    if !matches!(result, Ok(Ok(()))) {
                        if persona_command {
                            crate::safe_eprintln!("[persona] persona command reply not confirmed");
                        } else {
                            crate::safe_eprintln!(
                                "[release] update command refused or reply not confirmed"
                            );
                        }
                    }
                    journal
                        .mark_handled(vec![inbound_key], now_ms() as i64)
                        .await?;
                    continue;
                }
            }

            if turn_recovery::owner_command(runtime_context, &journal, &ev, &text, replayed).await?
            {
                continue;
            }

            let routed = match selection {
                Ok(mode) => mode,
                Err(error) => {
                    println!("[her] ❌ 模式无效，拒绝处理入站消息：{}", error.message());
                    continue;
                }
            };
            if is_message && ev.message_type == "private" {
                let (plain, _, _) = plain_text(&ev.message, self_id);
                if crate::schedule::is_approval_command(&plain) {
                    let cmd_cfg = &event_cfg;
                    let uid = sender.unwrap_or(0);
                    let key = format!("private:{uid}");
                    let uid_str = uid.to_string();
                    if crate::config::owner_id(cmd_cfg)
                        .is_some_and(|owner| owner.matches_conversation(&key) && owner.matches_sender(&uid_str))
                    {
                        let inbound_key = ev.journal_key(&key, &text);
                        if !replayed {
                            if journal
                                .record_with_media_policy(
                                    inbound_key.clone(),
                                    key.clone(),
                                    text.clone(),
                                    now_ms() as i64,
                                    ev.admission.clone(),
                                    ev.suppress_legacy_media,
                                )
                                .await?
                                == inbound::Receipt::Duplicate
                            {
                                continue;
                            }
                            recorded_in_loop = true;
                        }
                        let (received_ms, orig_adm) = if let Some(ref ek) = replayed_event_key {
                            journal
                                .admissions_for_keys(vec![ek.clone()])
                                .await
                                .ok()
                                .and_then(|rows| rows.into_iter().next())
                                .map(|(_, ms, adm)| (ms, adm.or_else(|| ev.admission.clone())))
                                .unwrap_or_else(|| (now_ms() as i64, ev.admission.clone()))
                        } else {
                            (now_ms() as i64, ev.admission.clone())
                        };
                        match social_state::validate_admission_now(
                            runtime_context,
                            &key,
                            orig_adm.as_ref(),
                            received_ms,
                        ) {
                            social_state::AdmissionVerdict::Valid
                            | social_state::AdmissionVerdict::LegacyAllowed => {}
                            social_state::AdmissionVerdict::Mismatch(_) => {
                                journal
                                    .retire_replay(
                                        replayed_event_key.unwrap_or(inbound_key),
                                        now_ms() as i64,
                                    )
                                    .await?;
                                continue;
                            }
                            social_state::AdmissionVerdict::Defer(_) => {
                                let deferred_key = replayed_event_key.unwrap_or(inbound_key);
                                let _ = journal
                                    .requeue_unsubmitted(
                                        vec![deferred_key.clone()],
                                        now_ms() as i64,
                                    )
                                    .await;
                                hold_state.remember_admission(&deferred_key, orig_adm.as_ref());
                                hold_state.retry_history(deferred_key, routed.clone());
                                continue;
                            }
                        }
                        let ctx = runtime_context.clone();
                        let cfg_copy = cmd_cfg.clone();
                        let admitted = routed.clone();
                        let key_copy = key.clone();
                        let user_copy = uid_str.clone();
                        let plain_copy = plain.clone();
                        let outcome = tokio::task::spawn_blocking(move || {
                            crate::schedule::resolve_owner_approval_command(
                                &ctx, &cfg_copy, &admitted, &key_copy, &user_copy, &plain_copy,
                            )
                        })
                        .await
                        .map_err(|e| e.to_string())?;
                        if matches!(outcome, crate::schedule::OwnerApprovalOutcome::Pending(_)) {
                            let deferred_key = replayed_event_key.unwrap_or(inbound_key);
                            let _ = journal
                                .requeue_unsubmitted(
                                    vec![deferred_key.clone()],
                                    now_ms() as i64,
                                )
                                .await;
                            hold_state.remember_admission(&deferred_key, orig_adm.as_ref());
                            hold_state.retry_history(deferred_key, routed.clone());
                            continue;
                        }
                        // A rejected Admin command cannot be retried as a mailbox
                        // answer with the event's older owner configuration.
                        if routed.mode == crate::config::Mode::ClosedAgent
                            && outcome == crate::schedule::OwnerApprovalOutcome::NotCommand
                        {
                            journal
                                .mark_handled(
                                    vec![replayed_event_key.unwrap_or(inbound_key)],
                                    now_ms() as i64,
                                )
                                .await?;
                            continue;
                        }
                        if let crate::schedule::OwnerApprovalOutcome::Reply(reply) = outcome {
                            journal
                                .mark_handled(
                                    vec![replayed_event_key.unwrap_or(inbound_key)],
                                    now_ms() as i64,
                                )
                                .await?;
                            let ctx = runtime_context.clone();
                            let _ = tokio::task::spawn_blocking(move || {
                                chat::send_owner_approval_reply(
                                    &ctx, &event_cfg, &routed, &key, &uid_str, &reply,
                                );
                            })
                            .await;
                            continue;
                        }
                    }
                }
            }

            if let Some(hub) = chat_hub.as_mut() {
                if routed.mode != crate::config::Mode::Mimic {
                    if !is_message {
                        if let Some(ek) = replayed_event_key {
                            journal.mark_handled(vec![ek], now_ms() as i64).await?;
                        }
                        continue;
                    }
                    let (kind, id) = if ev.message_type == "private" {
                        ("private", ev.user_id.unwrap_or(0))
                    } else {
                        ("group", ev.group_id.unwrap_or(0))
                    };
                    let me = ev.self_id.unwrap_or(self_id);
                    let own = ev.user_id == Some(me)
                        || ev.sender.as_ref().and_then(|s| s.user_id) == Some(me);
                    let key = format!("{kind}:{id}");
                    let inbound_key = ev.journal_key(&key, &text);
                    if id == 0 || own {
                        if let Some(ek) = replayed_event_key
                            .or_else(|| recorded_in_loop.then(|| inbound_key.clone()))
                        {
                            journal.mark_handled(vec![ek], now_ms() as i64).await?;
                        }
                        continue;
                    }
                    if !(live_groups.is_empty() || live_groups.iter().any(|g| g == &key)) {
                        if recorded_in_loop {
                            journal.mark_handled(vec![inbound_key], now_ms() as i64).await?;
                        }
                        continue;
                    }
                    let chat_cfg = event_cfg;
                    if !chat::allowed_in_mode(&chat_cfg, routed.mode, &key) {
                        if let Some(ek) = replayed_event_key
                            .or_else(|| recorded_in_loop.then(|| inbound_key.clone()))
                        {
                            journal.mark_handled(vec![ek], now_ms() as i64).await?;
                        }
                        continue;
                    }
                    if !(replayed || recorded_in_loop)
                        && journal
                            .record_with_media_policy(
                                inbound_key.clone(),
                                key.clone(),
                                text.clone(),
                                now_ms() as i64,
                                ev.admission.clone(),
                                ev.suppress_legacy_media,
                            )
                            .await?
                            == inbound::Receipt::Duplicate
                    {
                        continue;
                    }
                    simulation.note_event();
                    let chat_admission = ev.admission.clone();
                    let inb = chat::Inbound {
                        mode_stamp: routed,
                        kind,
                        id,
                        user_id: ev.user_id.unwrap_or(0),
                        self_id: me,
                        card: ev
                            .sender
                            .as_ref()
                            .map(|s| s.card.trim().to_string())
                            .unwrap_or_default(),
                        nickname: ev
                            .sender
                            .as_ref()
                            .map(|s| s.nickname.trim().to_string())
                            .unwrap_or_default(),
                        message_id: event_message_id(&ev),
                        message: ev.message.clone(),
                    };
                    match hub
                        .handle_received_admitted(
                            &chat_cfg,
                            &inb,
                            &inbound_key,
                            ev.at_ms(now_ms() as i64),
                            chat_admission.clone(),
                            visual,
                        )
                        .await
                    {
                        Ok(chat::Outcome::Pending(error)) => {
                            println!("[her] chat {key} 消息尚未入库，保留待重试记录：{error}");
                            hold_state.remember_admission(&inbound_key, chat_admission.as_ref());
                            hold_state.retry_history(inbound_key, inb.mode_stamp);
                        }
                        Ok(chat::Outcome::Dispatched { plain, sender }) => {
                            if kind == "group" && slang_learn::enabled(&chat_cfg) {
                                feed_slang(
                                    &slang_learning,
                                    true,
                                    &chat_cfg,
                                    &key,
                                    &sender,
                                    &plain,
                                );
                            }
                        }
                        Ok(chat::Outcome::Done) => {}
                        Err(error) => {
                            println!("[her] ❌ chat 消息处理失败 {key}：{error}");
                            journal
                                .mark_handled(vec![inbound_key], now_ms() as i64)
                                .await?;
                        }
                    }
                    continue;
                }
            }

            if let Some(pending) = simulation
                .handle_event(
                    &routed,
                    event_cfg,
                    &ev,
                    &text,
                    replayed || recorded_in_loop,
                    self_id,
                    &self_nick,
                    &self_cards,
                    wake_visual,
                )
                .await
            {
                hold_state.remember_admission(&pending, ev.admission.as_ref());
                hold_state.retry_history(pending, routed);
            }
        }

        if let Some(at) = seen.pending() {
            if let Err(error) = journal.touch_seen(at).await {
                println!("[her] ❌ 记录最后存活时刻失败：{error}");
            }
        }
        if let Some(prune) = active_prune.take() {
            let _ = prune.await;
        }
        gateway_health::with(|h| h.note_disconnected());
        gateway_health::publish(runtime_context);
        set_gateway_connected(&gateway_tx, false);
        if no_reconnect {
            println!("[her] --no-reconnect：不重连，直接退出");
            break 'reconnect;
        }
        if got_traffic {
            gateway_backoff.on_traffic();
        }
        let mut wait = gateway_backoff.on_failure(dependency::jitter_unit(
            now_ms() as i64,
            u64::from(gateway_backoff.streak()),
        ));
        println!("[her] 连接已断开，{} 秒后重连", wait / 1000);
        recovery_log::record(
            runtime_context,
            run_record::Trigger::Timer,
            run_record::Component::Onebot,
            "disconnected",
            run_record::Outcome::Failed,
            "gateway connection closed; reconnecting with backoff",
        );
        if dependency_watch::adopt_heal(
            runtime_context,
            &mut heal_throttle,
            "close",
            &mut ws,
            &mut token,
            &mut heal_http_token,
            &mut cfg_raw,
        )
        .await
        {
            wait = 500;
        }
        tokio::time::sleep(std::time::Duration::from_millis(wait)).await;
    }

    drop(chat_workers);
    drop(gateway_tx);
    let _ = heartbeat_task.await;
    journal.drain().await;
    println!("[her] 退出（重连循环已结束）");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loopback_http_endpoint(url: &str) -> Option<(String, u16)> {
        let ep = crate::loopback_http::LoopbackEndpoint::parse(url).ok()?;
        Some((ep.host().to_string(), ep.port()))
    }

    #[test]
    fn reserved2_trigger_precedence_matches_frozen_js() {
        let event = ev(true, "needle");
        let cards = HashMap::new();
        let mut tr: Triggers =
            serde_json::from_value(json!({"anyMessage":true,"atMention":true})).unwrap();
        assert_eq!(
            decide(&event, "needle", true, "", &cards, &tr, false).1,
            "anyMessage"
        );
        tr.any_message = false;
        tr.at_mention = false;
        tr.speaker_ids = vec![json!(event.user_id.unwrap())];
        tr.keywords = vec!["needle".into()];
        assert_eq!(
            decide(&event, "needle", false, "", &cards, &tr, false).1,
            "keyword:needle"
        );
    }

    #[test]
    fn ingress_segments_accept_numeric_mentions_and_preserve_signed_reply_ids() {
        for id in [json!(-1234), json!("-1234")] {
            let (text, at, reply) = plain_text(
                &json!([
                    {"type":"at","data":{"qq":9001}},
                    {"type":"reply","data":{"id":id}},
                    {"type":"text","data":{"text":"hello"}}
                ]),
                9001,
            );
            assert_eq!((text.as_str(), at, reply), ("hello", true, Some(-1234)));
        }
    }

    #[test]
    fn ingress_voice_segment_reaches_the_model_as_the_baseline_voice_label() {
        let (text, at, reply) =
            plain_text(&json!([{"type":"record","data":{"file":"x.silk"}}]), 9001);
        assert_eq!((text.as_str(), at, reply), ("[语音]", false, None));
        let (text, _, _) = plain_text(
            &json!([{"type":"text","data":{"text":"听 "}},{"type":"record","data":{}}]),
            9001,
        );
        assert_eq!(text, "听 [语音]");
    }

    #[test]
    fn ingress_protocol_identities_accept_strings_and_reject_malformed_present_values() {
        for id in [serde_json::json!(9001), serde_json::json!("9001")] {
            let event: super::Event = serde_json::from_value(serde_json::json!({
                "user_id": id, "self_id": "9002", "group_id": "420042",
                "sender": {"user_id": "9001"}
            }))
            .expect("valid protocol identity");
            assert_eq!(event.user_id, Some(9001));
            assert_eq!(event.sender.unwrap().user_id, Some(9001));
        }
        for field in ["user_id", "self_id", "group_id", "sender_id", "target_id"] {
            for bad in [
                serde_json::json!(0),
                serde_json::json!(-1),
                serde_json::json!("oops"),
                serde_json::json!(1.5),
                serde_json::json!(true),
                serde_json::json!(9_007_199_254_740_992_i64),
            ] {
                assert!(
                    serde_json::from_value::<super::Event>(serde_json::json!({field: bad})).is_err(),
                    "{field}"
                );
            }
        }
    }

    #[test]
    fn live_groups_accept_legacy_numeric_and_canonical_session_keys() {
        assert_eq!(
            parse_live_groups(Some("123, group:456, private:789,,")),
            vec![
                "group:123".to_string(),
                "group:456".to_string(),
                "private:789".to_string(),
            ]
        );
        let cfg = json!({"rollout": {"enabled": true, "rustGroups": ["group:123"]}});
        assert!(rollout_mismatch(&cfg, &parse_live_groups(Some("123"))).is_none());
    }

    #[test]
    fn isolated_onebot_http_endpoint_keeps_its_own_loopback_port() {
        assert_eq!(
            loopback_http_endpoint("http://127.0.0.1:43103"),
            Some(("127.0.0.1".to_string(), 43103))
        );
        assert_eq!(
            loopback_http_endpoint("http://[::1]:43104"),
            Some(("[::1]".to_string(), 43104))
        );
        assert!(loopback_http_endpoint("http://192.0.2.1:43103").is_none());
        assert!(loopback_http_endpoint("http://127.0.0.1:43103/path").is_none());
    }

    #[test]
    fn isolated_live_initialization_failure_is_rejected_before_heartbeat() {
        let root = isolated_runtime_fixture("bad-live-session");
        let session_file = root.join("data/conversations.db");
        let corrupt = b"invalid conversation database";
        std::fs::write(&session_file, corrupt).unwrap();
        let context = runtime::RuntimeContext::from_root(&root)
            .unwrap()
            .with_console_port(43111);
        let cfg = context.load_config().unwrap();
        let result = prepare_live_pipeline(
            &context,
            &cfg,
            true,
            &["group:42".to_string()],
        );

        let error = match result {
            Err(error) => error,
            Ok(_) => panic!("corrupt selected sessions must prevent live pipeline initialization"),
        };
        assert!(error.contains("refusing to publish a live heartbeat"));
        assert_eq!(std::fs::read(&session_file).unwrap(), corrupt);
        assert!(
            !root.join("data/rust-heartbeat-live.json").exists(),
            "candidate initialization failure must not create a live owner heartbeat"
        );
        assert!(!root.join("data/logs/rbridge-live.jsonl").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn publish_live_heartbeat_transitions_waiting_for_gateway_to_ready() {
        let root = isolated_runtime_fixture("live-heartbeat-state");
        let context = runtime::RuntimeContext::from_root(&root)
            .unwrap()
            .with_console_port(43112);
        let groups = vec!["group:42".to_string()];
        let marker = lifecycle::OwnerMarker {
            v: lifecycle::FORMAT_VERSION,
            role: "live".into(),
            identity: lifecycle::ProcessIdentity {
                pid: std::process::id(),
                start: 1,
                exe: "her".into(),
            },
            acquired_at: 0,
            refreshed_at: 0,
            groups: Some(groups.clone()),
        };

        publish_live_heartbeat(&context, "rust-heartbeat-live.json", &groups, false);
        let waiting_bytes = std::fs::read(root.join("data/rust-heartbeat-live.json")).unwrap();
        let waiting_json: Value = serde_json::from_slice(&waiting_bytes).unwrap();
        assert_eq!(waiting_json["state"], "waiting-for-gateway");
        assert_eq!(waiting_json["gatewayConnected"], false);
        assert_eq!(waiting_json["live"], true);
        assert_eq!(waiting_json["groups"], json!(["group:42"]));
        assert_eq!(waiting_json["pid"], std::process::id());
        assert_eq!(
            watchdog::read_heartbeat_for_owner(Ok(waiting_bytes), Some(&marker), now_ms() as i64),
            watchdog::Heartbeat::WaitingForGateway {
                live: true,
                groups: groups.clone(),
            }
        );

        publish_live_heartbeat(&context, "rust-heartbeat-live.json", &groups, true);
        let ready_bytes = std::fs::read(root.join("data/rust-heartbeat-live.json")).unwrap();
        let ready_json: Value = serde_json::from_slice(&ready_bytes).unwrap();
        assert_eq!(ready_json["state"], "ready");
        assert_eq!(ready_json["gatewayConnected"], true);
        assert_eq!(
            watchdog::read_heartbeat_for_owner(Ok(ready_bytes), Some(&marker), now_ms() as i64),
            watchdog::Heartbeat::Fresh {
                live: true,
                groups,
            }
        );

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn hotfix128_wrapped_fix1_structured_strings_are_masked_before_serialization() {
        let root = isolated_runtime_fixture("wrapped-log-128");
        std::fs::write(
            root.join("data/social-v2.json"),
            r#"{"conversations":{"group:42":{"agentToken":"known-structured-token-128"}}}"#,
        )
        .unwrap();
        let context = crate::runtime::RuntimeContext::from_root(&root).unwrap();
        for newline in ["\n", "\r\n"] {
            let record = json!({
                "message": format!("prefix known-structured- {newline} token-128 suffix"),
                "nested": [{"detail": format!("known-structured-{newline}token-128"), "ok": true}],
                "count": 2
            });
            append_runtime_json_line(&context, "logs/wrapped128.jsonl", &record).unwrap();
        }
        let raw = std::fs::read_to_string(root.join("data/logs/wrapped128.jsonl")).unwrap();
        std::fs::remove_dir_all(root).unwrap();
        let values: Vec<Value> = raw
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(
            values,
            vec![json!({"message":"prefix *** suffix","nested":[{"detail":"***","ok":true}],"count":2}); 2]
        );
    }

    #[test]
    fn hotfix128_structured_decision_logs_mask_tokens_with_the_guard_off() {
        let root = isolated_runtime_fixture("token-log-128");
        std::fs::write(
            root.join("data/social-v2.json"),
            r#"{"conversations":{"group:42":{"agentToken":"known-structured-token-128"}}}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("config/config.json"),
            r#"{"consoleToken":"fixture-console-token-128","security":{"outboundGuard":false}}"#,
        )
        .unwrap();
        let context = runtime::RuntimeContext::from_root(&root).unwrap();
        let shape = "abcdef".repeat(8);
        append_runtime_json_line(
            &context,
            "logs/decision128.jsonl",
            &json!({
                "message": format!("ordinary known-structured-token-128 {shape}"),
                "count": 2
            }),
        )
        .unwrap();
        let raw = std::fs::read_to_string(root.join("data/logs/decision128.jsonl")).unwrap();
        let value: Value = serde_json::from_str(&raw).unwrap();
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(
            value,
            json!({"message":"ordinary *** ***", "count":2}),
            "{raw}"
        );
    }

    #[test]
    fn hotfix128_fix2_snapshot_debug_and_json_diagnostics_mask_escaped_breaks() {
        struct Fixture(std::path::PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        for separator in ["\n", "\r\n"] {
            let fixture = Fixture(isolated_runtime_fixture("snapshot-fix2"));
            let root = &fixture.0;
            let wrapped = format!("snapshot K128session{separator}VALUExyz end");
            std::fs::write(
                root.join("data/social-v2.json"),
                json!({"conversations":{
                    "group:42":{"agentToken":"K128sessionVALUExyz"}
                }})
                .to_string(),
            )
            .unwrap();
            let context = runtime::RuntimeContext::from_root(root).unwrap();
            let diagnostic = format!("snapshot text={wrapped:?}");
            activity::append(&context, &diagnostic);
            append_runtime_json_line(
                &context,
                "logs/snapshot128.jsonl",
                &json!({"snapshot": diagnostic, "count": 2}),
            )
            .unwrap();
            for name in ["data/qq-activity.log", "data/logs/snapshot128.jsonl"] {
                let text = std::fs::read_to_string(root.join(name)).unwrap();
                assert!(
                    !text.contains("K128session")
                        && !text.contains("VALUExyz")
                        && text.contains("***"),
                    "{name}: {text}"
                );
            }
            let record: Value = serde_json::from_str(
                &std::fs::read_to_string(root.join("data/logs/snapshot128.jsonl")).unwrap(),
            )
            .unwrap();
            assert_eq!(record["count"], 2);
        }
    }

    fn split_replayable(
        cfg: Option<&Value>,
        items: Vec<inbound::Replayable>,
    ) -> (Vec<inbound::Replayable>, Vec<String>) {
        split_replayable_in_mode(Some(crate::config::Mode::Mimic), cfg, items)
    }

    fn hold(held: &mut Vec<String>, event_key: String) -> bool {
        if held.contains(&event_key) {
            return true;
        }
        if held.len() >= HELD_LIMIT {
            return false;
        }
        held.push(event_key);
        true
    }

    fn take_held(
        cfg: &Value,
        held: &[String],
        saved: Vec<inbound::Replayable>,
    ) -> (Vec<inbound::Replayable>, Vec<String>) {
        let held: std::collections::HashSet<&str> = held.iter().map(String::as_str).collect();
        let items = saved
            .into_iter()
            .filter(|item| held.contains(item.event_key.as_str()))
            .collect();
        split_replayable(Some(cfg), items)
    }

    #[test]
    fn mode_reconnect_holds_a_readable_config_until_the_selection_recovers() {
        let saved = vec![(1, inbound::Replayable {
            event_key: "first".into(), conversation: "group:42".into(), raw: "{}".into(),
        })];
        let cfg = json!({"allow":{"groups":[42]}});
        let mut holds = HoldState::new();
        let mut queue = ReplayQueue::new();
        let settled = holds.reconnect(&mut queue, None, Some(&cfg), saved.clone());
        assert!(queue.is_empty() && settled.is_empty());
        assert!(holds.blocks_ingress("group:42"));
        let (ready, settled) = holds.drain_next_batch(
            crate::config::Mode::ChatOnly, &cfg, &["group:42".into()], saved,
        );
        assert_eq!(ready[0].item.event_key, "first");
        assert!(settled.is_empty() && !holds.has_pending());
    }

    fn admitted_replay_fixture(tag: &str) -> std::path::PathBuf {
        let root = isolated_runtime_fixture(tag);
        // Both the saved queue and the dispatch-time policy admit this group.
        std::fs::write(
            root.join("config/config.json"),
            r#"{"consoleToken":"fixture-token","allow":{"groups":[42]}}"#,
        ).unwrap();
        root
    }

    #[tokio::test]
    async fn mode_replay_reconciles_parked_revisions_on_reconnect() {
        let root = admitted_replay_fixture("mode-reconnect");
        let mode = root.join("data/mode.json");
        std::fs::write(&mode, r#"{"mode":"chatonly","revision":"old"}"#).unwrap();
        let context = runtime::RuntimeContext::from_root(&root).unwrap();
        let journal = inbound::SharedJournal::new(inbound::Journal::open(&context).unwrap());
        let mut holds = HoldState::new();
        let mut queue = ReplayQueue::new();
        let cfg = json!({"allow":{"groups":[42]}});
        let old = social_state::mode_stamp(&context).unwrap();
        for key in ["claimed", "parked"] {
            journal.record_received(key.into(), "group:42".into(), "{}".into(), 1).await.unwrap();
        }
        let saved = journal.replayable_with_seq().await.unwrap();
        assert!(holds.reconnect(&mut queue, Some(&old), Some(&cfg), saved).is_empty());
        assert_eq!(queue.len(), 2);
        journal.mark_handled(vec!["claimed".into()], 2).await.unwrap();
        journal.record_received("new".into(), "group:42".into(), "{}".into(), 3).await.unwrap();
        let saved = journal.replayable_with_seq().await.unwrap();
        assert!(holds.reconnect(&mut queue, None, Some(&cfg), saved.clone()).is_empty());
        assert!(holds.has_pending());
        std::fs::write(&mode, r#"{"mode":"chatonly","revision":"new"}"#).unwrap();
        let current = social_state::mode_stamp(&context).unwrap();
        assert!(holds.reconnect(&mut queue, Some(&current), Some(&cfg), saved).is_empty());
        assert_eq!(queue.len(), 2);
        assert!(!holds.has_pending());
        let next = next_replay(&context, &journal, &mut queue).await.unwrap().unwrap();
        assert_eq!(next.0.item.event_key, "new");
        assert!(queue.is_empty());
        assert!(!journal.replay_pending("parked".into()).await.unwrap());
        journal.drain().await;
        drop(journal);
        std::fs::remove_dir_all(root).unwrap();
    }

    impl HoldState {
        fn resume(
            &mut self,
            queue: &mut ReplayQueue,
            stamp: Option<&social_state::ModeStamp>,
            cfg: Option<&Value>,
            mut saved: Vec<(i64, inbound::Replayable)>,
        ) -> Vec<String> {
            // Repacking an unreadable backlog would move its overflow boundary
            // across unrelated live rows. Keep only the returned keys until repair.
            if stamp.is_none() || cfg.is_none() {
                return Vec::new();
            }
            // A returned receipt can precede the entire buffered batch. Merge in
            // journal order without adopting other live deliveries still in use.
            let mut pending: std::collections::HashSet<_> =
                self.held.iter().map(String::as_str).collect();
            let cursor = self.overflow_cursor_seq.or_else(|| {
                self.has_overflow().then(|| {
                    saved
                        .iter()
                        .rev()
                        .find(|(_, item)| pending.contains(item.event_key.as_str()))
                        .map_or(0, |(seq, _)| *seq)
                })
            });
            pending.extend(queue.iter().map(|(_, row)| row.item.event_key.as_str()));
            pending.extend(self.returned.iter().map(String::as_str));
            saved.retain(|(seq, item)| {
                pending.contains(item.event_key.as_str())
                    || cursor.is_some_and(|after| *seq > after && self.overflows(&item.conversation))
            });
            self.reconnect(queue, stamp, cfg, saved)
        }
    }

    #[tokio::test]
    async fn history_retry_cannot_adopt_a_new_revision_or_overtake_a_receipt() {
        let root = admitted_replay_fixture("history-retry");
        let mode = root.join("data/mode.json");
        std::fs::write(&mode, r#"{"mode":"chatonly"}"#).unwrap();
        let context = runtime::RuntimeContext::from_root(&root).unwrap();
        let journal = inbound::SharedJournal::new(inbound::Journal::open(&context).unwrap());
        let mut holds = HoldState::new();
        let mut queue = ReplayQueue::new();
        let cfg = json!({"allow":{"groups":[42]}});
        for key in ["waiting", "later"] {
            journal
                .record_received(key.into(), "group:42".into(), "{}".into(), 1)
                .await
                .unwrap();
        }
        let admitted = social_state::mode_stamp(&context).unwrap();
        holds.retry_history("waiting".into(), admitted);
        assert!(holds.blocks_ingress("group:42"));
        holds.record_hold("group:42", "later".into(), None);
        std::fs::write(&mode, r#"{"mode":"chatonly","revision":"new"}"#).unwrap();
        let current = social_state::mode_stamp(&context).unwrap();
        let saved = journal.replayable_with_seq().await.unwrap();
        assert!(holds
            .resume(&mut queue, Some(&current), Some(&cfg), saved)
            .is_empty());
        assert_eq!(queue.front().unwrap().1.item.event_key, "waiting");
        let (next, _, _) = next_replay(&context, &journal, &mut queue)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(next.item.event_key, "later");
        assert!(!journal.replay_pending("waiting".into()).await.unwrap());
        assert!(!holds.has_pending());
        journal.drain().await;
        drop(journal);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn mode_replay_reunites_returned_and_parked_rows_when_this_socket_recovers() {
        let root = admitted_replay_fixture("mode-order");
        let mode = root.join("data/mode.json");
        std::fs::write(&mode, r#"{"mode":"chatonly"}"#).unwrap();
        let context = runtime::RuntimeContext::from_root(&root).unwrap();
        let journal = inbound::SharedJournal::new(inbound::Journal::open(&context).unwrap());
        let mut holds = HoldState::new();
        let mut queue = ReplayQueue::new();
        let cfg = json!({"allow":{"groups":[42]}});
        let old = social_state::mode_stamp(&context).unwrap();
        for key in ["returned", "parked", "late"] {
            journal.record_received(key.into(), "group:42".into(), "{}".into(), 1).await.unwrap();
        }
        journal.mark_processing(vec!["returned".into()], 2).await.unwrap();
        let saved = journal.replayable_with_seq().await.unwrap();
        assert!(holds.reconnect(&mut queue, Some(&old), Some(&cfg), saved).is_empty());
        journal.requeue_unsubmitted(vec!["returned".into()], 3).await.unwrap();
        let saved = journal.replayable_with_seq().await.unwrap();
        assert!(holds.reconnect(&mut queue, Some(&old), None, saved.clone()).is_empty());
        if queue.is_empty() && holds.has_pending() {
            let (ready, settle) = holds.drain_next_batch(old.mode, &cfg, &["group:42".into()], saved);
            assert!(settle.is_empty());
            holds.enqueue_recovered(&mut queue, &old, ready);
        }
        for key in ["returned", "parked"] {
            let next = next_replay(&context, &journal, &mut queue).await.unwrap().unwrap();
            assert_eq!(next.0.item.event_key, key);
            journal.mark_handled(vec![key.into()], 4).await.unwrap();
        }
        std::fs::write(&mode, r#"{"mode":"chatonly","revision":"new"}"#).unwrap();
        let current = social_state::mode_stamp(&context).unwrap();
        let saved = journal.replayable_with_seq().await.unwrap();
        assert!(holds.reconnect(&mut queue, None, Some(&cfg), saved.clone()).is_empty());
        let (ready, settle) = holds.drain_next_batch(current.mode, &cfg, &["group:42".into()], saved);
        assert!(settle.is_empty());
        holds.enqueue_recovered(&mut queue, &current, ready);
        assert!(next_replay(&context, &journal, &mut queue).await.unwrap().is_none());
        assert!(journal.replayable_with_seq().await.unwrap().is_empty());
        journal.drain().await;
        drop(journal);
        std::fs::remove_dir_all(root).unwrap();
    }

    fn return_after_hydration(readable: bool, first: bool) -> Vec<String> {
        let root = isolated_runtime_fixture("mode-return");
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"chatonly"}"#).unwrap();
        let context = runtime::RuntimeContext::from_root(&root).unwrap();
        let stamp = social_state::mode_stamp(&context).unwrap();
        let cfg = json!({"allow":{"groups":[42]}});
        let mut holds = HoldState::with_limit(1);
        let mut queue = ReplayQueue::new();
        let mut keys = ["active", "returned", "parked", "tail"];
        if first {
            keys.swap(0, 1);
        }
        let saved: Vec<_> = keys.into_iter()
            .enumerate()
            .map(|(i, key)| ((i + 1) as i64, inbound::Replayable {
                event_key: key.into(), conversation: "group:42".into(), raw: "{}".into(),
            }))
            .collect();
        let read = readable.then_some(&cfg);
        assert!(holds.reconnect(&mut queue, Some(&stamp), read, saved[2..].to_vec()).is_empty());
        holds.returned.insert("returned".into());
        assert!(holds.resume(&mut queue, Some(&stamp), read, saved.clone()).is_empty());
        if !holds.returned.is_empty() {
            assert!(holds.resume(&mut queue, Some(&stamp), Some(&cfg), saved.clone()).is_empty());
        }
        let mut keys = Vec::new();
        while holds.has_pending() || !queue.is_empty() {
            if queue.is_empty() {
                let (ready, settle) = holds.drain_next_batch(
                    stamp.mode, &cfg, &["group:42".into()], saved.clone(),
                );
                assert!(settle.is_empty());
                holds.enqueue_recovered(&mut queue, &stamp, ready);
            }
            keys.extend(queue.drain(..).map(|(_, row)| row.item.event_key));
            assert!(keys.len() <= saved.len());
        }
        std::fs::remove_dir_all(root).unwrap();
        keys
    }

    #[test]
    fn mode_resume_reorders_only_pending_rows_on_a_readable_socket() {
        for first in [false, true] {
            assert_eq!(return_after_hydration(true, first), ["returned", "parked", "tail"]);
        }
    }

    #[test]
    fn mode_resume_rewinds_an_earlier_row_before_full_hold_and_overflow() {
        for first in [false, true] {
            assert_eq!(return_after_hydration(false, first), ["returned", "parked", "tail"]);
        }
    }

    #[tokio::test]
    async fn mode_replay_keeps_its_original_revision_until_both_inputs_are_readable() {
        let root = admitted_replay_fixture("mode-held");
        let mode = root.join("data/mode.json");
        let config = root.join("config/config.json");
        std::fs::write(&mode, r#"{"mode":"chat"}"#).unwrap();
        let context = runtime::RuntimeContext::from_root(&root).unwrap();
        let journal = inbound::SharedJournal::new(inbound::Journal::open(&context).unwrap());
        let admitted = social_state::mode_stamp(&context).unwrap();
        let mut queue = ReplayQueue::new();
        for key in ["first", "second"] {
            journal.record_received(key.into(), "group:42".into(), "{}".into(), 1).await.unwrap();
        }
        for (seq, item) in journal.replayable_with_seq().await.unwrap() {
            queue.push_back((admitted.clone(), QueuedReplay { seq: Some(seq), item }));
        }
        std::fs::write(&mode, "{bad").unwrap();
        assert!(next_replay(&context, &journal, &mut queue).await.unwrap().is_none());
        assert_eq!(queue.len(), 2);
        std::fs::write(&mode, r#"{"mode":"chatonly","revision":""}"#).unwrap();
        let first = next_replay(&context, &journal, &mut queue).await.unwrap().unwrap();
        assert_eq!(first.0.item.event_key, "first");
        journal.mark_handled(vec!["first".into()], 2).await.unwrap();
        let saved = std::fs::read(&config).unwrap();
        std::fs::write(&config, "{bad").unwrap();
        assert!(next_replay(&context, &journal, &mut queue).await.unwrap().is_none());
        assert_eq!(queue.len(), 1);
        std::fs::write(&mode, r#"{"mode":"chatonly","revision":"after"}"#).unwrap();
        std::fs::write(&config, saved).unwrap();
        assert!(next_replay(&context, &journal, &mut queue).await.unwrap().is_none());
        assert!(queue.is_empty());
        assert!(journal.replayable_with_seq().await.unwrap().is_empty());
        journal.drain().await;
        drop(journal);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn mode_replay_rechecks_the_saved_revision_and_receipt_before_commands() {
        let root = isolated_runtime_fixture("mode-replay");
        let path = root.join("data/mode.json");
        std::fs::write(&path, r#"{"mode":"chat"}"#).unwrap();
        let context = runtime::RuntimeContext::from_root(&root).unwrap();
        let journal = inbound::SharedJournal::new(inbound::Journal::open(&context).unwrap());
        let admitted = social_state::mode_stamp(&context).unwrap();
        for key in ["first", "second", "settled", "processing"] {
            journal.record_received(key.into(), "group:42".into(), "{}".into(), 1).await.unwrap();
        }
        let saved = journal.replayable_with_seq().await.unwrap();
        assert_eq!(saved.len(), 4);
        std::fs::write(&path, r#"{"mode":"chatonly","revision":""}"#).unwrap();
        let same = social_state::mode_stamp(&context).unwrap();
        assert!(replay_current(&journal, &saved[0].1.event_key, &admitted, &same).await.unwrap());
        journal.mark_handled(vec!["settled".into()], 2).await.unwrap();
        journal.mark_processing(vec!["processing".into()], 2).await.unwrap();
        assert!(!replay_current(&journal, &saved[2].1.event_key, &admitted, &same).await.unwrap());
        std::fs::write(&path, r#"{"mode":"chatonly","revision":"new"}"#).unwrap();
        let new = social_state::mode_stamp(&context).unwrap();
        assert!(!replay_current(&journal, &saved[1].1.event_key, &admitted, &new).await.unwrap());
        assert!(!replay_current(&journal, &saved[3].1.event_key, &admitted, &new).await.unwrap());
        let check = inbound::Journal::open(&context).unwrap();
        assert_eq!(check.stage_of("second").unwrap().as_deref(), Some("handled"));
        assert_eq!(check.stage_of("processing").unwrap().as_deref(), Some("processing"));
        journal.drain().await;
        drop((check, journal));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn mode_event_snapshot_pairs_the_owner_with_the_routed_selection() {
        let root = isolated_runtime_fixture("mode-owner");
        std::fs::write(root.join("config/config.json"), r#"{"ownerQQ":7001,"consoleToken":"fixture-token"}"#).unwrap();
        std::fs::write(root.join("data/closed-agent-owner.json"), r#"{"ownerQQ":8808}"#).unwrap();
        let path = root.join("data/mode.json");
        std::fs::write(&path, r#"{"mode":"chat"}"#).unwrap();
        let context = runtime::RuntimeContext::from_root(&root).unwrap();
        crate::runtime::MODE_READ_TEST_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |_| {
                std::fs::write(&path, r#"{"mode":"closed-agent","revision":"new"}"#).unwrap();
            }));
        });
        let (mode, cfg) = event_snapshot(&context);
        crate::runtime::MODE_READ_TEST_HOOK.with(|hook| *hook.borrow_mut() = None);
        let (next, fresh) = event_snapshot(&context);
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(mode.unwrap().mode, crate::config::Mode::ChatOnly);
        assert_eq!(cfg.unwrap()["ownerQQ"], 7001);
        let mode = next.unwrap().mode;
        assert_eq!(mode, crate::config::Mode::ClosedAgent);
        let fresh = fresh.unwrap();
        assert_eq!(fresh["ownerQQ"], 8808);
        assert!(!crate::chat::allowed_in_mode(&fresh, mode, "private:7001"));
        assert!(crate::chat::allowed_in_mode(&fresh, mode, "private:8808"));
    }

    fn isolated_runtime_fixture(tag: &str) -> std::path::PathBuf {
        let root = crate::install_root::development_root(std::env::temp_dir().join(format!(
            "her ticket04 live fixture 中文 {tag} {} {}",
            std::process::id(),
            now_ms()
        )));
        std::fs::create_dir_all(root.join("config")).unwrap();
        std::fs::create_dir_all(root.join("data")).unwrap();
        std::fs::create_dir_all(root.join("resources")).unwrap();
        std::fs::write(
            root.join("config/config.json"),
            r#"{"consoleToken":"fixture-token"}"#,
        )
        .unwrap();
        std::fs::write(root.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            r#"{"dsh":"http://127.0.0.1:43301","model":"http://127.0.0.1:43302","onebot":"http://127.0.0.1:43303"}"#,
        )
        .unwrap();
        root
    }

    #[test]
    fn isolated_live_lock_recovers_crashed_marker_without_unlinking_gate() {
        let root = isolated_runtime_fixture("lock-recovery");
        let context = runtime::RuntimeContext::from_root(&root).unwrap();
        let gate = root.join("data/logs/rbridge-live.lock");
        std::fs::create_dir_all(gate.parent().unwrap()).unwrap();
        std::fs::write(&gate, "crashed-owner\n1").unwrap();

        let mut first = acquire_single_instance(&context)
            .expect("the OS-released gate can be recovered immediately");
        assert_eq!(first.marker().identity.pid, std::process::id());
        assert!(gate.is_file());
        first.refresh(123).unwrap();
        assert_eq!(first.marker().refreshed_at, 123);
        let marker_path = root.join("data/logs/rbridge-live.lock.owner.json");
        let marker: Value = serde_json::from_slice(&std::fs::read(marker_path).unwrap()).unwrap();
        assert_eq!(marker["identity"]["pid"], std::process::id());
        assert_eq!(marker["refreshedAt"], 123);
        drop(first);
        assert_eq!(std::fs::read_to_string(&gate).unwrap(), "crashed-owner\n1");

        assert!(
            gate.is_file(),
            "the persistent gate is never unlinked on normal drop"
        );
        let second = acquire_single_instance(&context)
            .expect("dropping the old handle releases ownership immediately");
        drop(second);
        assert!(gate.is_file());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rollout_mismatch_catches_silent_dead_air() {
        let cfg = json!({"rollout": {"enabled": true, "rustGroups": ["group:1", "group:2"]}});
        let miss = rollout_mismatch(&cfg, &["group:1".to_string()]).expect("missing group reported");
        assert_eq!(miss, vec!["group:2".to_string()]);

        let ok = rollout_mismatch(&cfg, &["group:1".to_string(), "group:2".to_string()]);
        assert!(ok.is_none());

        assert!(rollout_mismatch(&json!({}), &[]).is_none());

        let off = json!({"rollout": {"enabled": false, "rustGroups": ["group:9"]}});
        assert!(rollout_mismatch(&off, &[]).is_none());

        let empty = json!({"rollout": {"enabled": true, "rustGroups": []}});
        assert!(rollout_mismatch(&empty, &[]).is_none());
    }

    #[test]
    fn t186_startup_reports_each_rollout_scope_gap() {
        let root = isolated_runtime_fixture("t186-rollout-scope");
        let context = runtime::RuntimeContext::from_root(&root).unwrap();
        let split = json!({
            "allow": {"groups": [420042], "private": ["7001"]},
            "rollout": {"enabled": true, "rustGroups": ["group:420042", "group:420044"]}
        });
        let lines = report_rollout_scope(&context, &split);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines[0].contains("group:420044") && lines[1].contains("private:7001"),
            "{lines:?}"
        );
        let agreed = json!({"allow": {"groups": [420042]}, "rollout": {"enabled": true, "rustGroups": ["group:420042"]}});
        assert!(report_rollout_scope(&context, &agreed).is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn service_loss_reconnect_and_held_replay_respect_the_active_admin_owner() {
        use crate::config::Mode;
        let keys = ["group:42", "private:7001", "group:43", "private:7002"];
        let launched = keys.map(String::from);
        let cfg = json!({
            "ownerQQ":7001,
            "allow":{"groups":[42,43],"private":[7001,7002]},
            "deny":{"groups":[43]},
            "rollout":{"rustGroups":["group:42","group:43"]}
        });
        let rows: Vec<_> = keys.iter().map(|key| inbound::Replayable {
            conversation: key.to_string(),
            event_key: format!("{key}|message:1"),
            raw: "{}".into(),
        }).collect();
        for (mode, keep) in [(Mode::ClosedAgent, "private:7001"), (Mode::ChatOnly, "group:42"), (Mode::Mimic, "group:42")] {
            let expected: Vec<_> = rows.iter().filter(|row| row.conversation != keep)
                .map(|row| row.event_key.clone()).collect();
            let (replay, settled) = split_replayable_in_mode(Some(mode), Some(&cfg), rows.clone());
            assert_eq!(replay.iter().map(|row| row.conversation.as_str()).collect::<Vec<_>>(), [keep], "{mode}");
            assert_eq!(settled, expected, "{mode}");
            let mut held = HoldState::with_limit(2);
            let saved: Vec<_> = rows.iter().cloned().enumerate().map(|(n, row)| {
                held.record_hold(&row.conversation, row.event_key.clone(), None);
                ((n + 1) as i64, row)
            }).collect();
            let (mut first, mut refused) = held.drain_next_batch(mode, &cfg, &launched, saved.clone());
            let (next, rest) = held.drain_next_batch(mode, &cfg, &launched, saved);
            first.extend(next);
            refused.extend(rest);
            assert_eq!(first.iter().map(|row| row.item.conversation.as_str()).collect::<Vec<_>>(), [keep], "{mode}");
            assert_eq!(refused, expected, "{mode}");
        }
    }

    #[tokio::test]
    async fn service_loss_replay_dispatch_excludes_a_denied_normal_chat() {
        replay_after_policy_change(crate::config::Mode::ChatOnly).await;
    }

    #[tokio::test]
    async fn service_loss_replay_dispatch_excludes_an_unlisted_mimic() {
        replay_after_policy_change(crate::config::Mode::Mimic).await;
    }

    #[tokio::test]
    async fn service_loss_replay_dispatch_excludes_the_previous_admin_owner() {
        replay_after_policy_change(crate::config::Mode::ClosedAgent).await;
    }

    async fn replay_after_policy_change(mode: crate::config::Mode) {
        use crate::config::Mode;
        let key = if mode == Mode::ClosedAgent { "private:91" } else { "group:42" };
        let cfg = json!({
            "consoleToken":"fixture-current-replay", "ownerQQ":91,
            "allow":{"groups":[42],"private":[91]}, "allowAllWhenEmpty":true
        });
        let root = runtime::tests::runtime_fixture(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("her-permission-replay-")),
            &cfg, &json!({"model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}),
        );
        std::fs::write(root.0.join("data/mode.json"), json!({"mode":mode}).to_string()).unwrap();
        let context = runtime::RuntimeContext::from_root(&root.0).unwrap();
        let journal = inbound::SharedJournal::new(inbound::Journal::open(&context).unwrap());
        let admitted = social_state::capture_admission(&context, key).unwrap();
        assert_eq!(admitted.reset_count, 0);
        journal.record_received_with_admission(
            "waiting".into(), key.into(), "{}".into(), 1, Some(admitted.clone()),
        ).await.unwrap();
        let mut queue = ReplayQueue::new();
        let mut held = HoldState::new();
        let saved = journal.replayable_with_seq().await.unwrap();
        assert!(held.reconnect(&mut queue, Some(&admitted.mode), Some(&cfg), saved).is_empty());
        assert_eq!(queue.len(), 1);
        match mode {
            Mode::ChatOnly => {
                crate::settings::apply(&context, "deny.groups", &json!([42]), "administrator", "console").unwrap();
            }
            Mode::Mimic => {
                crate::settings::apply(&context, "allow.groups", &json!([]), "administrator", "console").unwrap();
            }
            Mode::ClosedAgent => {
                std::fs::write(root.0.join("data/closed-agent-owner.json"), br#"{"ownerQQ":92}"#).unwrap();
            }
        }
        let reopened = runtime::RuntimeContext::from_root(&root.0).unwrap();
        assert_eq!(social_state::mode_stamp(&reopened).unwrap(), admitted.mode);
        assert_eq!(crate::turn_ledger::reset_count(&reopened, key).unwrap(), 0);
        assert!(!replay_admitted(mode, &reopened.load_config().unwrap(), key));
        let result = next_replay(&reopened, &journal, &mut queue).await.unwrap();
        journal.drain().await;
        drop(journal);
        let stage = inbound::Journal::open(&reopened).unwrap().stage_of("waiting").unwrap();
        assert_eq!((result.is_some(), stage.as_deref()), (false, Some("handled")),
            "a revoked {mode} replay survived the last dispatch check");
        assert!(queue.is_empty());
    }

    #[tokio::test]
    async fn service_loss_after_reconnect_rechecks_queued_receipts_at_dispatch() {
        for mode in [crate::config::Mode::Mimic, crate::config::Mode::ChatOnly] {
            let cfg = json!({
                "consoleToken":"fixture-service-replay", "allow":{"groups":[42,43]},
                "rollout":{"rustGroups":["group:42","group:43"]}
            });
            let root = runtime::tests::runtime_fixture(
                std::env::temp_dir().join(crate::turn_ledger::mint_id("her-service-replay-")),
                &cfg, &json!({"model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}),
            );
            std::fs::write(root.0.join("data/mode.json"), json!({"mode":mode}).to_string()).unwrap();
            let context = runtime::RuntimeContext::from_root(&root.0).unwrap();
            let journal = inbound::SharedJournal::new(inbound::Journal::open(&context).unwrap());
            for (id, key) in [("removed", "group:42"), ("kept", "group:43")] {
                journal.record_received(id.into(), key.into(), "{}".into(), 1).await.unwrap();
            }
            let stamp = social_state::mode_stamp(&context).unwrap();
            let mut queue = ReplayQueue::new();
            let mut held = HoldState::new();
            let saved = journal.replayable_with_seq().await.unwrap();
            assert!(held.reconnect(&mut queue, Some(&stamp), Some(&cfg), saved).is_empty());
            assert_eq!(queue.len(), 2);
            // Publish only the SQLite policy to model the interval before local repair.
            crate::settings::apply(&context, "rollout.rustGroups", &json!(["group:43"]), "administrator", "console").unwrap();
            assert_eq!(crate::turn_ledger::reset_count(&context, "group:42").unwrap(), 0);
            let next = next_replay(&context, &journal, &mut queue).await.unwrap();
            let still_pending = journal.replay_pending("removed".into()).await.unwrap();
            journal.drain().await;
            drop(journal);
            assert_eq!(next.unwrap().0.item.event_key, "kept", "{mode}");
            assert!(!still_pending && queue.is_empty(), "{mode}");
        }
    }

    #[test]
    fn t186_replay_after_reconnect_follows_the_configuration_read_now() {
        let item = |conversation: &str, id: &str| inbound::Replayable {
            event_key: format!("{conversation}|message:{id}"),
            conversation: conversation.to_string(),
            raw: "{}".to_string(),
        };
        let items = vec![
            item("group:420042", "1"),
            item("group:420043", "2"),
            item("group:420044", "3"),
            item("private:7001", "4"),
        ];
        let cfg = json!({"allow": {"groups": [420042, 420043], "private": ["7001"]}, "deny": {"groups": [420043]}});
        let (replay, settle) = split_replayable(Some(&cfg), items.clone());
        assert_eq!(
            replay.iter().map(|r| r.conversation.as_str()).collect::<Vec<_>>(),
            ["group:420042", "private:7001"],
            "admitted conversations replay, in order"
        );
        assert_eq!(
            settle,
            ["group:420043|message:2", "group:420044|message:3"],
            "denied and unlisted events are settled"
        );
        let (replay, settle) = split_replayable(None, items);
        assert!(
            replay.is_empty() && settle.is_empty(),
            "an unreadable configuration decides nothing"
        );
    }

    #[test]
    fn t186_gap_lists_follow_the_configuration_and_keep_the_last_on_a_read_failure() {
        let last = (vec!["420042".to_string()], vec!["7001".to_string()]);
        let cfg = json!({"allow": {"groups": [420042, 420043, 420044], "private": []}, "deny": {"groups": [420044]}});
        assert_eq!(
            gap_lists(Ok(cfg), &last),
            (vec!["420042".to_string(), "420043".to_string()], Vec::new()),
            "a group added mid-run gets its gaps recorded; a denied one does not"
        );
        assert_eq!(
            gap_lists(Err("runtime config is invalid"), &last),
            last,
            "an unreadable configuration keeps the last lists"
        );
    }

    #[test]
    fn t192_held_events_are_the_messages_and_pokes_of_a_conversation() {
        let event = |frame: Value| serde_json::from_value::<Event>(frame).unwrap();
        let cases = [
            (
                json!({"post_type":"message","message_type":"group","group_id":420042,"user_id":1001}),
                Some("group:420042"),
            ),
            (
                json!({"post_type":"message","message_type":"private","user_id":7001}),
                Some("private:7001"),
            ),
            (
                json!({"post_type":"notice","notice_type":"notify","sub_type":"poke","group_id":420042,"user_id":1001}),
                Some("group:420042"),
            ),
            (
                json!({"post_type":"notice","notice_type":"notify","sub_type":"poke","sender_id":7001}),
                Some("private:7001"),
            ),
            (
                json!({"post_type":"notice","notice_type":"notify","sub_type":"poke","sender":{"user_id":7002}}),
                Some("private:7002"),
            ),
            (
                json!({"post_type":"message","message_type":"group","user_id":1001}),
                None,
            ),
            (
                json!({"post_type":"notice","notice_type":"group_increase","group_id":420042}),
                None,
            ),
            (
                json!({"post_type":"meta_event","meta_event_type":"heartbeat"}),
                None,
            ),
        ];
        for (frame, expected) in cases {
            assert_eq!(
                held_conversation(&event(frame.clone())).as_deref(),
                expected,
                "{frame}"
            );
        }
    }

    #[test]
    fn t192_at_most_the_held_limit_stays_in_memory() {
        let mut held: Vec<String> = (0..HELD_LIMIT - 1)
            .map(|n| format!("group:420042|message:{n}"))
            .collect();
        assert!(
            hold(&mut held, "group:420042|message:last".to_string()),
            "the event that reaches the limit is held"
        );
        assert_eq!(held.len(), HELD_LIMIT);
        assert!(
            hold(&mut held, "group:420042|message:0".to_string()),
            "an event held already stays held"
        );
        assert_eq!(held.len(), HELD_LIMIT, "and is not held twice");
        assert!(
            !hold(&mut held, "group:420042|message:over".to_string()),
            "one past the limit waits for the next connection"
        );
        assert_eq!(held.len(), HELD_LIMIT);
    }

    #[test]
    fn t198_overflow_beyond_held_limit_prevents_overtaking() {
        let mut hold_state = HoldState::with_limit(2);
        assert_eq!(
            hold_state.record_hold("group:420042", "group:420042|message:1".into(), None),
            HoldOutcome::Held
        );
        assert_eq!(
            hold_state.record_hold("group:420042", "group:420042|message:2".into(), None),
            HoldOutcome::Held
        );
        // Past the limit, event 3 overflows and marks group:420042 as overflowed.
        assert_eq!(
            hold_state.record_hold("group:420042", "group:420042|message:3".into(), None),
            HoldOutcome::Overflowed
        );

        let cfg = json!({"allow": {"groups": [420042, 420043]}});
        let saved = vec![
            (
                1,
                inbound::Replayable {
                    event_key: "group:420042|message:1".into(),
                    conversation: "group:420042".into(),
                    raw: "{}".into(),
                },
            ),
            (
                2,
                inbound::Replayable {
                    event_key: "group:420042|message:2".into(),
                    conversation: "group:420042".into(),
                    raw: "{}".into(),
                },
            ),
            (
                3,
                inbound::Replayable {
                    event_key: "group:420042|message:3".into(),
                    conversation: "group:420042".into(),
                    raw: "{}".into(),
                },
            ),
        ];
        let live_groups = vec!["group:420042".to_string(), "group:420043".to_string()];
        // First drain empties `held` (1 and 2), while 3 is still overflowed.
        let (batch1, settle1) = hold_state.drain_next_batch(
            crate::config::Mode::Mimic,
            &cfg,
            &live_groups,
            saved.clone(),
        );
        assert!(settle1.is_empty());
        assert_eq!(
            batch1.iter().map(|q| q.item.event_key.as_str()).collect::<Vec<_>>(),
            ["group:420042|message:1", "group:420042|message:2"]
        );
        // Newer event for group:420042 must STILL be held behind overflowed event 3.
        assert_eq!(
            ingress_for(true, true, hold_state.blocks_ingress("group:420042"), false),
            Ingress::Hold,
            "overflowed conversation must not let newer events overtake older overflowed events"
        );
        // Un-overflowed conversation is not blocked once `held` is empty.
        assert_eq!(
            ingress_for(true, true, hold_state.blocks_ingress("group:420043"), false),
            Ingress::Handle
        );
        // Second drain replays overflowed event 3.
        let (batch2, settle2) = hold_state.drain_next_batch(
            crate::config::Mode::Mimic,
            &cfg,
            &live_groups,
            saved.clone(),
        );
        assert!(settle2.is_empty());
        assert_eq!(
            batch2.iter().map(|q| q.item.event_key.as_str()).collect::<Vec<_>>(),
            ["group:420042|message:3"]
        );
        // Final drain sees no more overflowed rows in journal and clears the block.
        let (batch3, _) = hold_state.drain_next_batch(
            crate::config::Mode::Mimic,
            &cfg,
            &live_groups,
            vec![],
        );
        assert!(batch3.is_empty());
        assert!(!hold_state.blocks_ingress("group:420042"));
        assert_eq!(
            ingress_for(true, true, hold_state.blocks_ingress("group:420042"), false),
            Ingress::Handle
        );
    }

    #[test]
    fn t198_hold_state_catches_up_overflow_in_arrival_order_with_journal() {
        let root = isolated_runtime_fixture("t198-hold-journal");
        let context = runtime::RuntimeContext::from_root(&root).unwrap();
        let journal = inbound::Journal::open(&context).unwrap();
        let cfg = json!({"allow": {"groups": [420042]}});
        let live_groups = vec!["group:420042".to_string()];
        let mut hold_state = HoldState::with_limit(2);

        for n in 1..=4 {
            let key = format!("group:420042|message:{n}");
            assert_eq!(
                journal
                    .record_received(&key, "group:420042", &format!("{{\"n\":{n}}}"), n)
                    .unwrap(),
                inbound::Receipt::New
            );
            let outcome = hold_state.record_hold("group:420042", key, None);
            assert_eq!(
                outcome,
                if n <= 2 { HoldOutcome::Held } else { HoldOutcome::Overflowed }
            );
        }

        // Batch 1 drains held events 1 and 2; mark them handled as workers finish.
        let (b1, _) = hold_state.drain_next_batch(
            crate::config::Mode::Mimic,
            &cfg,
            &live_groups,
            journal.replayable_with_seq().unwrap(),
        );
        assert_eq!(
            b1.iter().map(|q| q.item.event_key.as_str()).collect::<Vec<_>>(),
            ["group:420042|message:1", "group:420042|message:2"]
        );
        // Simulate event 3 re-entering Hold if config flapped unreadable during replay.
        assert_eq!(
            hold_state.record_hold("group:420042", "group:420042|message:3".into(), Some(3)),
            HoldOutcome::Overflowed
        );
        journal
            .mark_handled(
                &b1.into_iter().map(|q| q.item.event_key).collect::<Vec<_>>(),
                10,
            )
            .unwrap();

        // Batch 2 replays 3 and 4 in strict seq order.
        let (b2, _) = hold_state.drain_next_batch(
            crate::config::Mode::Mimic,
            &cfg,
            &live_groups,
            journal.replayable_with_seq().unwrap(),
        );
        assert_eq!(
            b2.iter().map(|q| q.item.event_key.as_str()).collect::<Vec<_>>(),
            ["group:420042|message:3", "group:420042|message:4"]
        );
        journal
            .mark_handled(
                &b2.into_iter().map(|q| q.item.event_key).collect::<Vec<_>>(),
                20,
            )
            .unwrap();

        let (b3, _) = hold_state.drain_next_batch(
            crate::config::Mode::Mimic,
            &cfg,
            &live_groups,
            journal.replayable_with_seq().unwrap(),
        );
        assert!(b3.is_empty());
        assert!(!hold_state.has_pending());
        drop(journal);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn t198_hold_state_flap_holding_later_group_does_not_skip_earlier_overflow() {
        let mut hold_state = HoldState::with_limit(1);
        assert_eq!(
            hold_state.record_hold("group:420042", "group:420042|message:1".into(), Some(1)),
            HoldOutcome::Held
        );
        assert_eq!(
            hold_state.record_hold("group:420042", "group:420042|message:2".into(), Some(2)),
            HoldOutcome::Overflowed
        );

        let cfg = json!({"allow": {"groups": [420042, 420043]}});
        let live_groups = vec!["group:420042".to_string(), "group:420043".to_string()];
        let item = |conv: &str, seq: i64| {
            (
                seq,
                inbound::Replayable {
                    event_key: format!("{conv}|message:{seq}"),
                    conversation: conv.to_string(),
                    raw: "{}".to_string(),
                },
            )
        };
        let saved = vec![
            item("group:420042", 1),
            item("group:420042", 2),
            item("group:420043", 3),
        ];

        // Drain held seq=1; overflow cursor starts at 1 for overflowed group:420042 seq=2.
        let (b1, _) = hold_state.drain_next_batch(
            crate::config::Mode::Mimic,
            &cfg,
            &live_groups,
            saved.clone(),
        );
        assert_eq!(
            b1.iter().map(|q| q.seq).collect::<Vec<_>>(),
            vec![Some(1)]
        );
        assert_eq!(hold_state.overflow_cursor_seq, Some(1));

        // Config flaps unreadable again and group:420043 seq=3 enters `held`.
        assert_eq!(
            hold_state.record_hold("group:420043", "group:420043|message:3".into(), Some(3)),
            HoldOutcome::Held
        );

        // Next drain delivers held group:420043 seq=3 first, preserving overflow cursor at 1.
        let (b2, _) = hold_state.drain_next_batch(
            crate::config::Mode::Mimic,
            &cfg,
            &live_groups,
            saved.clone(),
        );
        assert_eq!(
            b2.iter().map(|q| q.item.event_key.as_str()).collect::<Vec<_>>(),
            ["group:420043|message:3"]
        );
        assert_eq!(hold_state.overflow_cursor_seq, Some(1));

        // Subsequent drain must still deliver overflowed group:420042 seq=2 rather than skipping it.
        let (b3, _) = hold_state.drain_next_batch(
            crate::config::Mode::Mimic,
            &cfg,
            &live_groups,
            saved,
        );
        assert_eq!(
            b3.iter().map(|q| q.item.event_key.as_str()).collect::<Vec<_>>(),
            ["group:420042|message:2"]
        );
    }

    #[test]
    fn t198_chat_and_closed_agent_replay_and_hold_on_unreadable_config() {
        let item = |conversation: &str, id: &str| inbound::Replayable {
            event_key: format!("{conversation}|message:{id}"),
            conversation: conversation.to_string(),
            raw: "{}".to_string(),
        };
        let items = vec![
            item("group:420042", "1"),
            item("group:420043", "2"),
            item("private:8808", "3"),
            item("private:9999", "4"),
        ];
        // Chat mode with allowAllWhenEmpty: true admits non-denied groups/privates, unlike reserved2.
        let chat_cfg = json!({
            "ownerQQ": 8808,
            "allow": {"groups": [], "private": []},
            "deny": {"groups": [420043]},
            "allowAllWhenEmpty": true
        });
        let (replay_chat, settle_chat) =
            split_replayable_in_mode(Some(crate::config::Mode::ChatOnly), Some(&chat_cfg), items.clone());
        assert_eq!(
            replay_chat.iter().map(|r| r.conversation.as_str()).collect::<Vec<_>>(),
            ["group:420042", "private:8808", "private:9999"]
        );
        assert_eq!(settle_chat, ["group:420043|message:2"]);

        // Closed-agent admits only ownerQQ's private conversation, even when allow.private is empty.
        let (replay_ca, settle_ca) = split_replayable_in_mode(
            Some(crate::config::Mode::ClosedAgent),
            Some(&chat_cfg),
            items.clone(),
        );
        assert_eq!(
            replay_ca.iter().map(|r| r.conversation.as_str()).collect::<Vec<_>>(),
            ["private:8808"]
        );
        assert_eq!(
            settle_ca,
            [
                "group:420042|message:1",
                "group:420043|message:2",
                "private:9999|message:4",
            ]
        );

        // Reserved2 never uses allowAllWhenEmpty.
        let (replay_r2, settle_r2) = split_replayable_in_mode(
            Some(crate::config::Mode::Mimic),
            Some(&chat_cfg),
            items,
        );
        assert!(replay_r2.is_empty());
        assert_eq!(settle_r2.len(), 4);

        // Mode serves check for chat/closed-agent holds message frames when config is unreadable.
        assert!(mode_serves(crate::config::Mode::ChatOnly, &["group:420042".into()], "group:420042"));
        assert!(mode_serves(crate::config::Mode::ClosedAgent, &[], "private:8808"));
        assert!(!mode_serves(crate::config::Mode::Mimic, &[], "group:420042"));
    }

    #[test]
    fn t192_held_events_replay_in_saved_order_once_the_configuration_reads() {
        let item = |conversation: &str, id: &str| inbound::Replayable {
            event_key: format!("{conversation}|message:{id}"),
            conversation: conversation.to_string(),
            raw: "{}".to_string(),
        };
        let saved = vec![
            item("group:420042", "1"),
            item("group:420042", "2"),
            item("group:420043", "3"),
            item("group:420042", "4"),
        ];
        let held = vec![
            "group:420042|message:4".to_string(),
            "group:420043|message:3".to_string(),
            "group:420042|message:1".to_string(),
        ];
        let cfg = json!({"allow": {"groups": [420042, 420043]}, "deny": {"groups": [420043]}});
        let (replay, settle) = take_held(&cfg, &held, saved);
        assert_eq!(
            replay.iter().map(|r| r.event_key.as_str()).collect::<Vec<_>>(),
            ["group:420042|message:1", "group:420042|message:4"],
            "held events of admitted conversations replay in saved order"
        );
        assert_eq!(
            settle,
            ["group:420043|message:3"],
            "a held event of a conversation denied meanwhile is settled"
        );
    }

    #[test]
    fn t192_refusals_are_recorded_at_most_once_a_minute() {
        let start = std::time::Instant::now();
        let at = |ms: u64| start + std::time::Duration::from_millis(ms);
        let mut refusals = UnreadableRefusals::default();
        assert_eq!(
            refusals.note(at(0)),
            Some(1),
            "the first refusal is recorded at once"
        );
        assert_eq!(refusals.note(at(1_000)), None);
        assert_eq!(
            refusals.flush(at(2_000)),
            None,
            "a recovery within the minute records nothing yet"
        );
        assert_eq!(
            refusals.note(at(3_000)),
            None,
            "nor does a refusal after that recovery"
        );
        assert_eq!(refusals.flush(at(59_999)), None, "just under a minute: not yet");
        assert_eq!(
            refusals.flush(at(60_000)),
            Some(2),
            "a minute after the last record: the two since then"
        );
        assert_eq!(refusals.flush(at(60_001)), None, "nothing is recorded twice");
        assert_eq!(
            refusals.note(at(61_000)),
            None,
            "the next record is a minute after this one"
        );
        assert_eq!(refusals.note(at(119_999)), None);
        assert_eq!(refusals.note(at(120_000)), Some(3));
    }

    #[test]
    fn t192_a_served_event_waits_behind_held_events_even_once_the_configuration_reads() {
        let cases = [
            ((true, true, true, false), Ingress::Hold),
            ((true, true, false, false), Ingress::Handle),
            ((false, true, false, false), Ingress::Hold),
            ((false, true, true, false), Ingress::Hold),
            ((true, false, true, true), Ingress::Handle),
            ((false, false, false, true), Ingress::Refuse),
            ((false, false, true, false), Ingress::Skip),
        ];
        for ((readable, holds, held_any, refusable), expected) in cases {
            assert_eq!(
                ingress_for(readable, holds, held_any, refusable),
                expected,
                "readable={readable} holds={holds} held_any={held_any} refusable={refusable}"
            );
        }
    }

    #[test]
    fn t192_live_groups_are_served_and_held_like_the_reserved2_hub_serves_them() {
        let listed = vec!["group:420042".to_string()];
        assert!(reserved2_serves(&listed, "group:420042"));
        assert!(
            !reserved2_serves(&listed, "group:420043"),
            "an unlisted conversation is not served"
        );
        assert!(
            !reserved2_serves(&[], "private:7001"),
            "empty live groups serve nothing"
        );
        assert!(
            !reserved2_serves(&[], ""),
            "a frame without a conversation is never served"
        );
        assert_eq!(
            ingress_for(false, reserved2_serves(&listed, "group:420042"), false, false),
            Ingress::Hold
        );
    }

    #[test]
    fn simulation_bridge_tracks_events_and_resets_connection() {
        let root = isolated_runtime_fixture("sim-bridge");
        let isolated = runtime::RuntimeContext::from_root(&root).unwrap();
        let journal = inbound::SharedJournal::new(inbound::Journal::open(&isolated).unwrap());
        let mut bridge =
            SimulationBridge::new(&isolated, journal, vec!["group:42".into()]);
        bridge.note_event();
        assert_eq!(bridge.counters(), (1, 0));
        bridge.reset_connection();
        assert_eq!(bridge.counters(), (0, 0));
        drop(bridge);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn isolated_simulation_bridge_drop_joins_slang_catch_up_before_cleanup() {
        for iteration in 0..25 {
            let root = isolated_runtime_fixture(&format!("sim-bridge-drop-{iteration}"));
            let isolated = runtime::RuntimeContext::from_root(&root).unwrap();
            let journal = inbound::SharedJournal::new(inbound::Journal::open(&isolated).unwrap());
            let bridge =
                SimulationBridge::new(&isolated, journal, vec!["group:42".into()]);
            drop(bridge);
            let lock_present = root.join("data/slang-windows.lock").exists();
            std::fs::remove_dir_all(&root).unwrap_or_else(|error| {
                panic!("iteration {iteration}: remove_dir_all failed after Hub::drop: {error}")
            });
            assert!(
                lock_present,
                "iteration {iteration}: slang-catch-up had not finished when Hub::drop returned"
            );
        }
    }

    fn ev(group: bool, text: &str) -> Event {
        Event {
            post_type: "message".into(),
            message_type: if group { "group".into() } else { "private".into() },
            group_id: if group { Some(7002) } else { None },
            user_id: Some(7001),
            self_id: Some(7004),
            raw_message: text.into(),
            message: serde_json::json!([{ "type": "text", "data": { "text": text } }]),
            ..Default::default()
        }
    }

    fn tr() -> Triggers {
        Triggers {
            at_mention: true,
            name_mention: true,
            keywords: vec!["鲸鱼".into(), "DS".into()],
            question: true,
            ..Default::default()
        }
    }

    fn keyword_hit(text_lower: &str, kw: &str) -> bool {
        crate::wake_words::find_matching_keyword(text_lower, &[kw.to_string()]).is_some()
    }

    #[test]
    fn keyword_short_ascii_needs_boundary() {
        assert!(keyword_hit("ds 说的", "DS"));
        assert!(keyword_hit("ds", "DS"));
        assert!(!keyword_hit("ads", "DS"));
        assert!(!keyword_hit("bdsm", "DS"));
        // ASCII word boundaries treat non-ASCII Han characters as non-word boundaries.
        assert!(keyword_hit("ds好", "DS"));
        assert!(keyword_hit("用ds画图", "DS"));
        assert!(!keyword_hit("ads_", "DS"));
        assert!(!keyword_hit("_ds", "DS"));
    }

    #[test]
    fn keyword_cjk_substring() {
        assert!(keyword_hit("大鲸鱼来了", "鲸鱼"));
        assert!(!keyword_hit("大肥鱼来了", "鲸鱼"));
    }

    /// Matrix pinning the four OneBot event shapes handled by `decide`.
    #[test]
    fn event_shape_matrix() {
        let mut t = tr();
        t.poke = true;
        let nicks = HashMap::new();

        let shape = |post: &str, mtype: &str, sub: &str, gid: Option<i64>| Event {
            post_type: post.into(),
            message_type: mtype.into(),
            sub_type: sub.into(),
            group_id: gid,
            user_id: Some(111),
            sender_id: Some(111),
            self_id: Some(7004),
            ..Default::default()
        };

        let (w, why) = decide(
            &shape("message", "group", "", Some(1)),
            "嗯",
            false,
            "Fixture Bot",
            &nicks,
            &t,
            false,
        );
        assert!(!w, "群消息无触发应不醒");
        assert_eq!(why, "no-trigger");

        let (w2, why2) = decide(
            &shape("message", "group", "", Some(1)),
            "Fixture Bot在吗",
            false,
            "Fixture Bot",
            &nicks,
            &t,
            false,
        );
        assert!(w2);
        assert_eq!(why2, "nameMention");

        let (w3, why3) = decide(
            &shape("message", "private", "", None),
            "随便说点",
            false,
            "Fixture Bot",
            &nicks,
            &t,
            false,
        );
        assert!(w3);
        assert_eq!(why3, "private");

        let mut poke_group = shape("notice", "", "poke", Some(1));
        poke_group.target_id = Some(7004);
        let (w4, why4) = decide(
            &poke_group,
            "",
            false,
            "Fixture Bot",
            &nicks,
            &t,
            false,
        );
        assert!(w4, "群拍一拍必须醒");
        assert_eq!(why4, "poke");

        let mut poke_priv = shape("notice", "", "poke", None);
        poke_priv.target_id = Some(7004);
        let (w5, why5) = decide(
            &poke_priv,
            "",
            false,
            "Fixture Bot",
            &nicks,
            &t,
            false,
        );
        assert!(w5, "私聊拍一拍也应醒");
        assert_eq!(why5, "poke");

        let (w6, why6) = decide(
            &shape("notice", "", "group_recall", Some(1)),
            "",
            false,
            "Fixture Bot",
            &nicks,
            &t,
            false,
        );
        assert!(!w6, "非拍一拍的 notice 不该醒");
        assert_eq!(why6, "no-trigger");

        let (w7, why7) = decide(
            &shape("meta_event", "", "", None),
            "",
            false,
            "Fixture Bot",
            &nicks,
            &t,
            false,
        );
        assert!(!w7);
        assert_eq!(why7, "no-trigger");
    }

    #[test]
    fn group_poke_notice_wakes() {
        let e = Event {
            post_type: "notice".into(),
            message_type: String::new(),
            sub_type: "poke".into(),
            group_id: Some(7003),
            sender_id: Some(111),
            target_id: Some(7004),
            self_id: Some(7004),
            ..Default::default()
        };
        let mut t = tr();
        t.poke = true;
        let (wake, why) = decide(&e, "", false, "Fixture Bot", &HashMap::new(), &t, false);
        assert!(wake, "群里拍一拍应该唤醒");
        assert_eq!(why, "poke");

        let other = Event {
            post_type: "notice".into(),
            message_type: String::new(),
            sub_type: "poke".into(),
            group_id: Some(7003),
            sender_id: Some(111),
            target_id: Some(7001),
            self_id: Some(7004),
            ..Default::default()
        };
        assert_eq!(
            decide(&other, "", false, "Fixture Bot", &HashMap::new(), &t, false),
            (false, "poke:other-target".into())
        );
        let mut all_pokes = t.clone();
        all_pokes.poke_target_only = false;
        assert_eq!(
            decide(&other, "", false, "Fixture Bot", &HashMap::new(), &all_pokes, false),
            (true, "poke".into())
        );

        let me = Event {
            post_type: "notice".into(),
            sub_type: "poke".into(),
            group_id: Some(7003),
            sender_id: Some(7004),
            target_id: Some(7001),
            self_id: Some(7004),
            ..Default::default()
        };
        let (wake2, why2) = decide(&me, "", false, "Fixture Bot", &HashMap::new(), &t, false);
        assert!(!wake2);
        assert_eq!(why2, "poke:selfskip");

        let mut off = tr();
        off.poke = false;
        let (wake3, _) = decide(&e, "", false, "Fixture Bot", &HashMap::new(), &off, false);
        assert!(!wake3);
    }

    #[test]
    fn name_mention_hits() {
        let e = ev(true, "Fixture Bot你在吗");
        let (wake, why) = decide(
            &e,
            "Fixture Bot你在吗",
            false,
            "Fixture Bot",
            &HashMap::new(),
            &tr(),
            false,
        );
        assert!(wake);
        assert_eq!(why, "nameMention");
    }

    #[test]
    fn question_requires_direction_and_the_existing_switch() {
        let e = ev(true, "你有空吗？");
        assert!(!decide(&e, "你有空吗？", false, "Fixture Bot", &HashMap::new(), &tr(), false).0);
        let (wake, why) = decide(
            &e,
            "你有空吗？",
            false,
            "Fixture Bot",
            &HashMap::new(),
            &tr(),
            true,
        );
        assert!(wake);
        assert_eq!(why, "question");
        let mut off = tr();
        off.question = false;
        assert!(!decide(&e, "你有空吗？", false, "Fixture Bot", &HashMap::new(), &off, true).0);
    }

    #[test]
    fn plain_group_message_does_not_wake() {
        let e = ev(true, "今天天气不错");
        let (wake, why) = decide(
            &e,
            "今天天气不错",
            false,
            "Fixture Bot",
            &HashMap::new(),
            &tr(),
            false,
        );
        assert!(!wake);
        assert_eq!(why, "no-trigger");
    }

    #[test]
    fn private_always_wakes() {
        let e = ev(false, "嗯");
        let (wake, why) = decide(&e, "嗯", false, "Fixture Bot", &HashMap::new(), &tr(), false);
        assert!(wake);
        assert_eq!(why, "private", "私聊唤醒原因固定为 private");
    }

    #[test]
    fn group_card_counts_as_name() {
        let e = ev(true, "大肥鱼出来");
        let mut cards = HashMap::new();
        cards.insert(7002i64, "大肥鱼".to_string());
        let (wake, why) = decide(&e, "大肥鱼出来", false, "Fixture Bot", &cards, &tr(), false);
        assert!(wake);
        assert_eq!(why, "nameMention");
    }

    #[test]
    fn at_self_wins() {
        let e = ev(true, "随便说说");
        let (wake, why) = decide(&e, "随便说说", true, "Fixture Bot", &HashMap::new(), &tr(), false);
        assert!(wake);
        assert_eq!(why, "atMention");
    }

    #[test]
    fn sync_wake_configs_skips_denied_conversations() {
        let root = isolated_runtime_fixture("sync-wake-denied");
        let context = runtime::RuntimeContext::from_root(&root).unwrap();
        let key = "group:42";
        let allowed = json!({"allow":{"groups":[42]}});
        let timer = json!({"wakeConfig":{"mode":"diving","infinite":false,"confirmedAt":1,
            "sleepUntil":"2000-01-01T00:00:00.000Z"}});
        let mut state = json!({"conversations":{(key):timer.clone()}});
        state["conversations"][key]["wakeConfig"]["confirmedAt"] = json!(2);
        let now = now_ms() as i64;
        let timer_wc = crate::conversation_state::WakeConfigRecord::from_value(&timer["wakeConfig"]).unwrap();
        let state_wc = crate::conversation_state::WakeConfigRecord::from_value(&state["conversations"][key]["wakeConfig"]).unwrap();
        let due_driver = || {
            let mut driver = session::Driver::new(session::scheduler_from_state(wake_cfg_of(&allowed), &timer), 1);
            crate::wake_sm::sync_driver_wake_config(&mut driver, &timer_wc, now);
            driver
        };

        for current in [
            json!({"allow":{"groups":[]},"allowAllWhenEmpty":true}),
            json!({"allow":{"groups":[42]},"deny":{"groups":[42]}}),
        ] {
            let mut drivers = HashMap::from([(key.to_string(), due_driver())]);
            sync_wake_configs(&context, &current, &state, &mut drivers, now);
            assert!(
                crate::wake_sm::driver_needs_wake_sync(&drivers[key], &state_wc),
                "a denied driver must not adopt a new wake configuration"
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn wake_keyword_scan_uses_aho_corasick() {
        let wake_words_src = include_str!("wake_words.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        let live_bridge_src = include_str!("live_bridge.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        assert!(
            wake_words_src.contains("AhoCorasick")
                && wake_words_src.contains("find_overlapping_iter")
                && live_bridge_src.contains("wake_words::find_matching_keyword"),
            "wake_words.rs must scan wake keywords via aho_corasick::AhoCorasick::find_overlapping_iter and live_bridge.rs must delegate to it"
        );
        assert!(
            include_str!("../Cargo.toml").contains("aho-corasick = \"1.1.5\""),
            "her/Cargo.toml must declare aho-corasick = \"1.1.5\""
        );
        assert!(
            include_str!("../THIRD_PARTY_NOTICES.md").contains("aho-corasick"),
            "her/THIRD_PARTY_NOTICES.md must document aho-corasick"
        );

        let cards = HashMap::new();
        let t1 = Triggers {
            keywords: vec!["abc".into(), "a".into()],
            ..Default::default()
        };
        assert_eq!(
            decide(&ev(true, "a abc"), "a abc", false, "", &cards, &t1, false),
            (true, "keyword:abc".into()),
            "first matching keyword in list wins over earlier position in text"
        );

        let t2 = Triggers {
            keywords: vec!["a".into(), "ab".into()],
            ..Default::default()
        };
        assert_eq!(
            decide(&ev(true, "ab"), "ab", false, "", &cards, &t2, false),
            (true, "keyword:ab".into()),
            "short ASCII overlap must still match longer pattern when shorter lacks boundary"
        );

        let t3 = Triggers {
            keywords: vec!["".into(), "DS".into(), "鲸鱼".into()],
            ..Default::default()
        };
        assert_eq!(
            decide(&ev(true, "ads ds好"), "ads ds好", false, "", &cards, &t3, false),
            (true, "keyword:DS".into()),
            "empty keyword ignored and short ASCII matches Han boundary preserving original case"
        );
        assert_eq!(
            decide(&ev(true, "大鲸鱼"), "大鲸鱼", false, "", &cards, &t3, false),
            (true, "keyword:鲸鱼".into())
        );
    }

    #[test]
    fn f21_poke_target_only_ignores_other_targets_by_default() {
        let cards = HashMap::new();
        let tr_json: Triggers = serde_json::from_value(json!({"poke": true})).unwrap();
        let poke_ev = |sender: Option<i64>, target: Option<i64>, self_id: Option<i64>| Event {
            post_type: "notice".into(),
            sub_type: "poke".into(),
            group_id: Some(7003),
            sender_id: sender,
            target_id: target,
            self_id,
            ..Default::default()
        };
        assert_eq!(
            decide(&poke_ev(Some(111), Some(7001), Some(7004)), "", false, "", &cards, &tr_json, false),
            (false, "poke:other-target".into())
        );
        assert_eq!(
            decide(&poke_ev(Some(111), None, Some(7004)), "", false, "", &cards, &tr_json, false),
            (false, "poke:other-target".into())
        );
        assert_eq!(
            decide(&poke_ev(Some(111), Some(7004), None), "", false, "", &cards, &tr_json, false),
            (false, "poke:other-target".into())
        );
        assert_eq!(
            decide(&poke_ev(Some(111), Some(0), Some(0)), "", false, "", &cards, &tr_json, false),
            (false, "poke:other-target".into())
        );
        assert_eq!(
            decide(&poke_ev(Some(111), Some(7004), Some(7004)), "", false, "", &cards, &tr_json, false),
            (true, "poke".into())
        );
    }

    #[test]
    fn t113_mute_admission_supports_chat_allow_all_when_empty_and_preserves_reserved2() {
        let root = crate::install_root::development_root(
            std::env::temp_dir().join(format!("her-113-live-admit-{}", crate::turn_ledger::mint_id(""))),
        );
        for dir in ["config", "data", "resources", "user/dsh"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let cfg = json!({
            "consoleToken": "fixture-token-113-live",
            "allow": {"groups": []},
            "deny": {"groups": [999]},
            "allowAllWhenEmpty": true
        });
        std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            r#"{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#,
        )
        .unwrap();
        std::fs::write(root.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();

        // Chat mode with empty allow.groups + allowAllWhenEmpty: true admits non-denied groups.
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"chat"}"#).unwrap();
        let context = runtime::RuntimeContext::from_root(&root).unwrap();
        assert!(mute_group_admitted(&context, &cfg, "group:420042"));
        assert!(!mute_group_admitted(&context, &cfg, "group:999"));
        assert_eq!(
            crate::chat::admitted_group_ids_or_all(&cfg, crate::config::Mode::ChatOnly),
            None,
            "chat mode with empty allow.groups + allowAllWhenEmpty uses gateway discovery"
        );

        // Chat mode with explicit allow.groups ignores allowAllWhenEmpty.
        let listed_cfg = json!({
            "consoleToken": "fixture-token-113-live",
            "allow": {"groups": [420042]},
            "deny": {"groups": [999]},
            "allowAllWhenEmpty": true
        });
        assert!(mute_group_admitted(&context, &listed_cfg, "group:420042"));
        assert!(!mute_group_admitted(&context, &listed_cfg, "group:420043"));
        assert_eq!(
            crate::chat::admitted_group_ids_or_all(&listed_cfg, crate::config::Mode::ChatOnly),
            Some(vec![420042])
        );

        // Reserved2 preserves intentional non-use of allowAllWhenEmpty.
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        assert!(!mute_group_admitted(&context, &cfg, "group:420042"));
        assert_eq!(
            crate::chat::admitted_group_ids_or_all(&cfg, crate::config::Mode::Mimic),
            Some(Vec::new())
        );

        // Closed-agent admits no group mutes.
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"closed-agent"}"#).unwrap();
        assert!(!mute_group_admitted(&context, &cfg, "group:420042"));
        assert_eq!(
            crate::chat::admitted_group_ids_or_all(&cfg, crate::config::Mode::ClosedAgent),
            Some(Vec::new())
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn reconnect_and_resume_preserve_per_conversation_deferred_order() {
        let root = isolated_runtime_fixture("s4-reconnect-resume-order");
        let cfg = json!({"consoleToken":"fixture-token-s4-order","allow":{"groups":[42,43]}});
        std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        std::fs::write(root.join("data/social-v2.json"), json!({"conversations":{}}).to_string()).unwrap();
        let context = runtime::RuntimeContext::from_root(&root).unwrap();
        let stamp = social_state::mode_stamp(&context).unwrap();
        let stale_adm = social_state::Admission {
            mode: social_state::ModeStamp::new(
                crate::config::Mode::ChatOnly,
                String::new(),
                String::new(),
            ),
            reset_epoch: String::new(),
            reset_count: 99,
            learning_revision: None,
        };
        let valid_adm = social_state::capture_admission(&context, "group:42").unwrap();
        let mk_row = |seq: i64, key: &str, adm: Option<social_state::Admission>| {
            (
                seq,
                inbound::AdmittedReplayable {
                    item: inbound::Replayable {
                        event_key: format!("{key}|message:{seq}"),
                        conversation: key.to_string(),
                        raw: "{}".into(),
                    },
                    received_ms: 1000 + seq,
                    admission: adm,
                },
            )
        };
        // Corrupt mode.json temporarily to force AdmissionVerdict::Defer on stale_adm (or first row).
        std::fs::write(root.join("data/mode.json"), "{broken-mode").unwrap();
        let saved = vec![
            mk_row(1, "group:42", Some(stale_adm)),
            mk_row(2, "group:42", None),
            mk_row(3, "group:43", Some(valid_adm.clone())),
        ];
        // Break only group:42 seq 1 with an unreadable reset_count by passing adm on seq 1 and None on seq 2;
        // both seq 1 (deferred) and seq 2 (eligible) belong to group:42, while seq 3 (other conv) is None:
        let saved_mixed = vec![
            mk_row(1, "group:42", Some(valid_adm.clone())),
            mk_row(2, "group:42", None),
            mk_row(3, "group:43", None),
        ];
        let mut hold = HoldState::new();
        let mut queue = std::collections::VecDeque::new();
        let _ = hold.reconnect_admitted(&context, &mut queue, Some(&stamp), Some(&cfg), saved_mixed);
        assert!(hold.held.contains(&"group:42|message:1".to_string()));
        assert!(hold.held.contains(&"group:42|message:2".to_string()), "later group:42 row must not overtake deferred seq 1");
        let queued_keys: Vec<_> = queue.iter().map(|(_, q)| q.item.event_key.as_str()).collect();
        assert_eq!(queued_keys, vec!["group:43|message:3"]);

        // resume_admitted must also block seq 2 behind held seq 1 when mode.json is unreadable.
        let _ = hold.resume_admitted(&context, &mut queue, Some(&stamp), Some(&cfg), saved);
        assert!(hold.held.contains(&"group:42|message:1".to_string()));
        assert!(hold.held.contains(&"group:42|message:2".to_string()));
        assert!(queue.iter().all(|(_, q)| q.item.conversation != "group:42"));

        // S4 overflow ordering: [1=Deferred, 2=Eligible(blocked), 3=Deferred] with limit 2 must
        // hold seq 1 & 2 and overflow seq 3 (cursor=2), never holding seq 3 ahead of overflow seq 2.
        let saved_partial = vec![
            mk_row(1, "group:42", Some(valid_adm.clone())),
            mk_row(2, "group:42", None),
            mk_row(3, "group:42", Some(valid_adm)),
        ];
        let mut cap2 = HoldState::with_limit(2);
        let mut cap2_queue = std::collections::VecDeque::new();
        let _ = cap2.reconnect_admitted(&context, &mut cap2_queue, Some(&stamp), Some(&cfg), saved_partial);
        assert_eq!(
            cap2.held,
            vec!["group:42|message:1".to_string(), "group:42|message:2".to_string()],
            "blocked seq 2 must stay ordered ahead of later deferred seq 3"
        );
        assert_eq!(cap2.overflow_cursor_seq, Some(2));
        assert!(cap2_queue.is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }
}
