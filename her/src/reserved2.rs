//! Live selected-runtime owner of the existing wake driver. Turns run independently of ingress.
use crate::{
    chat, inbound, inbound_text,
    runtime::RuntimeContext,
    session, social_state, turn_engine, wake_sm,
};
#[cfg(test)]
use crate::runtime::RuntimeArea;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

const MAX_WAKE_RETRIES: u32 = 3;

fn rearm_dropped_provisional_sleep_inner(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    at: i64,
    _reason: &str,
    previous: &Value,
    expected_token: &str,
    after_ledger_read: impl FnOnce(),
) -> Result<(), String> {
    if previous["wakeConfig"]["infinite"] != false
        || previous["wakeConfig"]["sleepRetired"] == true
    {
        return Ok(());
    }
    let current = social_state::token(context, key)
        .map_err(|e| e.to_string())?
        .unwrap_or_default();
    if current != expected_token {
        return Ok(());
    }
    let fallback = json!({ "at": at, "previous": previous });
    let claim_from_ledger;
    let claim = if previous["wakeConfig"]["sleepUntil"].is_string() {
        after_ledger_read();
        &fallback
    } else {
        let turns = crate::turn_ledger::read_turns(context)?;
        after_ledger_read();
        // Our own timeout may have rotated the token after dispatch. Search
        // the original claim's history, then publish only for the token we own.
        let dispatch_epoch = crate::conversation_state::Conversation::from_value(previous)
            .and_then(|conv| conv.generation())
            .unwrap_or_else(|| social_state::generation(expected_token));
        claim_from_ledger = crate::turn_recovery::wake_claim_for_rearm(
            &turns,
            key,
            &dispatch_epoch,
            Some(&previous["wakeConfig"]["confirmedAt"]),
            None,
        )
        .cloned();
        claim_from_ledger.as_ref().unwrap_or(&fallback)
    };
    social_state::rearm_interrupted_reserved2_wake_for_token(
        context,
        cfg,
        key,
        Some(claim),
        None,
        Some(at),
        Some(expected_token),
    )
}

/// Re-arm a finite sleep timer when a provisional wake (or non-timeout wake whose remaining
/// `sleepUntil` was consumed before failure) is dropped without scheduling a retry or hold,
/// provided the conversation's token still matches the dropped wake's epoch.
fn rearm_dropped_provisional_sleep(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    at: i64,
    reason: &str,
    previous: &Value,
    expected_token: &str,
) -> Result<(), String> {
    rearm_dropped_provisional_sleep_inner(
        context,
        cfg,
        key,
        at,
        reason,
        previous,
        expected_token,
        || {},
    )
}

struct Active {
    task: tokio::task::JoinHandle<turn_engine::TurnOutcome>,
    inbound: Vec<String>,
    reason: String,
    previous: Value,
    at: i64,
    token: String,
    mode_stamp: Option<social_state::ModeStamp>,
    control: turn_engine::TurnControl,
}

impl Active {
    fn route(&self) -> turn_engine::TurnRoute {
        self.control.route()
    }

    fn preserve_harness_cap(&self) {
        self.control.preserve_harness_cap();
    }

    fn admitted_token(&self) -> String {
        self.control.admitted_token(&self.token)
    }
}

/// `claim_reserved2_wake` refusal: the conversation's token changed after the wake was queued.
const STALE_WAKE: &str = "queued wake token invalidated";

/// Lazy single-open `MemoryStore` cache scoped to one synchronous block.
/// Must always be dropped before any `.await`, `locks/social-v2.lock`, or `locks/quota-backoff.lock` acquisition.
#[derive(Default)]
struct LazyMemoryStore {
    cached: Option<Option<crate::memory::MemoryStore>>,
}

impl LazyMemoryStore {
    fn new() -> Self {
        Self::default()
    }

    fn get_if_exists(
        &mut self,
        context: &RuntimeContext,
        cfg: &Value,
    ) -> Option<&crate::memory::MemoryStore> {
        if self.cached.is_none() {
            let store = if crate::memory::db_exists_for_runtime(context).unwrap_or(false) {
                crate::memory::open_store(context, cfg).ok()
            } else {
                None
            };
            self.cached = Some(store);
        }
        self.cached.as_ref().and_then(Option::as_ref)
    }

    fn get_or_create(
        &mut self,
        context: &RuntimeContext,
        cfg: &Value,
    ) -> Option<&crate::memory::MemoryStore> {
        if !matches!(self.cached, Some(Some(_))) {
            self.cached = Some(crate::memory::open_store(context, cfg).ok());
        }
        self.cached.as_ref().and_then(Option::as_ref)
    }
}

fn format_context_snippet(
    messages: &[crate::conversation_state::UnreadMessage],
    limit: usize,
) -> String {
    let mut lines: Vec<String> = messages
        .iter()
        .filter_map(|msg| {
            let text_truncated = msg
                .field("textTruncated")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let orig_units = msg
                .field("textChars")
                .and_then(Value::as_u64)
                .map(|n| n as usize);
            let raw_text = if let Some(full) = msg.field("fullText").and_then(Value::as_str) {
                if orig_units.is_some_and(|total| full.encode_utf16().count() < total) {
                    return None;
                }
                full
            } else if text_truncated {
                return None;
            } else {
                msg.text().unwrap_or("")
            };
            let text = raw_text.trim();
            if text.is_empty() {
                return None;
            }
            let who = if msg.is_self() {
                "self".to_string()
            } else {
                msg.sender().unwrap_or("").trim().to_string()
            };
            Some(if who.is_empty() {
                text.to_string()
            } else {
                format!("{who}: {text}")
            })
        })
        .collect();
    if lines.len() > limit {
        lines.drain(0..lines.len() - limit);
    }
    lines.join("\n")
}

fn recent_context_snippet(conv: &Value, limit: usize) -> String {
    let recent: Vec<_> = conv["recentMessages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(crate::conversation_state::UnreadMessage::from_value)
        .collect();
    if !recent.is_empty() {
        return format_context_snippet(&recent, limit);
    }
    let unread: Vec<_> = conv["unread"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(crate::conversation_state::UnreadMessage::from_value)
        .collect();
    format_context_snippet(&unread, limit)
}

/// Filter `recentMessages` to messages covered by the just-completed turn, excluding any unread
/// post-read arrivals (from `unread` / `unreadMessages` or timestamps after `turn_ended_at`).
fn covered_turn_messages(
    conv: &Value,
    turn_ended_at: Option<i64>,
) -> Vec<crate::conversation_state::UnreadMessage> {
    let read_through = conv
        .get("lastReadThroughSeq")
        .and_then(crate::conversation_state::js_safe_integer);
    let mut unread_seqs = HashSet::new();
    let mut min_unread_seq: Option<i64> = None;
    let mut unread_keys: HashSet<String> = HashSet::new();
    for field in ["unread", "unreadMessages"] {
        for item in conv[field].as_array().into_iter().flatten() {
            let Some(msg) = crate::conversation_state::UnreadMessage::from_value(item) else {
                continue;
            };
            if let Some(seq) = msg.safe_seq() {
                unread_seqs.insert(seq);
                min_unread_seq = Some(min_unread_seq.map_or(seq, |prev| prev.min(seq)));
            }
            if let Some(inbound_key) = msg
                .field("inboundKey")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                unread_keys.insert(inbound_key.to_string());
            }
        }
    }
    conv["recentMessages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(crate::conversation_state::UnreadMessage::from_value)
        .filter(|msg| {
            if let (Some(end), Some(ts)) = (turn_ended_at, msg.time()) {
                if ts > end {
                    return false;
                }
            }
            if msg.is_self() {
                return true;
            }
            if let Some(seq) = msg.safe_seq() {
                if unread_seqs.contains(&seq)
                    || min_unread_seq.is_some_and(|min_seq| seq >= min_seq)
                    || read_through.is_some_and(|read_seq| seq > read_seq)
                {
                    return false;
                }
            }
            !msg.field("inboundKey")
                .and_then(Value::as_str)
                .map(str::trim)
                .is_some_and(|k| unread_keys.contains(k))
        })
        .collect()
}

fn covered_turn_counterparty_id(
    key: &str,
    covered: &[crate::conversation_state::UnreadMessage],
) -> Option<String> {
    if let Some(id) = key.strip_prefix("private:") {
        let trimmed = id.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_string());
    }
    covered
        .iter()
        .rev()
        .filter(|msg| !msg.is_self())
        .find_map(|msg| {
            msg.user_id_scalar()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    msg.sender()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                })
        })
}

pub(crate) fn in_turn_decision(in_turn: bool, at_self: bool, is_owner: bool, owner: &str) -> Option<(bool, String)> {
    if !in_turn { return None; }
    Some(if at_self { (true, "atMention".into()) }
        else if is_owner { (true, format!("speaker:{owner}")) }
        else { (false, "in-turn".into()) })
}

struct InboundContext {
    key: String,
    seq: i64,
    inbound_key: String,
    ev: crate::Event,
    nick: String,
    cards: HashMap<i64, String>,
    plain: String,
    body: String,
    quote_self: bool,
    at_self: bool,
    sender: String,
    owner_label: String,
    is_owner: bool,
    owner_qq: String,
    neutral: bool,
    replayed: bool,
}

struct SttHold {
    token: String,
    pending: HashMap<u64, InboundContext>,
}

pub struct Hub {
    #[cfg(test)]
    state_read_failure_after: std::cell::Cell<Option<usize>>,
    #[cfg(test)]
    tick_snapshot_hook: Option<tokio::sync::oneshot::Sender<tokio::sync::oneshot::Sender<()>>>,
    #[cfg(test)]
    epoch_contended_hook: Option<std::sync::mpsc::Sender<()>>,
    #[cfg(test)]
    collector_finished_hook: Option<tokio::sync::oneshot::Receiver<()>>,
    #[cfg(test)]
    cap_clock: Option<std::sync::Arc<std::sync::atomic::AtomicI64>>,
    #[cfg(test)]
    stt_settle_before_patch_hook: Option<Box<dyn FnOnce() + Send>>,
    #[cfg(test)]
    before_collect_ended_hook: Option<Box<dyn FnOnce() + Send>>,
    context: RuntimeContext,
    journal: inbound::SharedJournal,
    drivers: HashMap<String, session::Driver>,
    wake_sm: wake_sm::WakeCoordinator,
    awaiting: HashMap<String, Vec<String>>,
    /// Message wake provenance until dispatch, independent of the bounded recent buffer.
    queued_messages: HashMap<String, Vec<(i64, String)>>,
    active: HashMap<String, Active>,
    /// Recovery owns these tasks outside Hub::active: (turn id, token).
    recovered: HashMap<String, (String, String)>,
    ready: Vec<(String, String)>,
    /// Batches whose claim detected suspension after the tick read its settings.
    suspended_claims: HashSet<String>,
    groups: Vec<String>,
    mode_stamp: Option<social_state::ModeStamp>,
    /// `social-v2.json` `resetEpoch`: a console whole reset (`POST /api/socialV2/reset`).
    reset_stamp: Value,
    held: HashMap<String, String>,
    tokens: HashMap<String, String>,
    timeout_deadlines: HashMap<String, String>,
    retries: HashMap<String, (i64, String)>,
    rearm_pending: HashMap<String, (i64, String, Value, String)>,
    failures: HashMap<String, u32>,
    voice_stt: crate::voice_stt::VoiceTranscriber,
    stt_holds: HashMap<String, SttHold>,
    stt_deferred: std::collections::VecDeque<(
        InboundContext,
        String,
        Option<crate::voice_stt::TranscriptRecord>,
        Option<String>,
    )>,
    inbound_admissions: HashMap<String, (i64, social_state::Admission)>,
    wake_visuals: HashMap<String, crate::media::visual::wake::Inbox>,
    slang: crate::slang_learn::SlangLearning,
    #[cfg(test)]
    slang_catch_up: Option<std::thread::JoinHandle<()>>,
    /// Member-name and quoted-message lookups (and their caches) for inbound text; built on first use.
    lookups: Option<chat::Lookups>,
    /// Ticket 33: when a Schedule store error was last logged (at most one line a minute; the hub ticks every 500 ms).
    schedule_log_at: i64,
    /// Non-blocking channel receiving Check 1 group chatter outcomes (`harness::decision`).
    decision_tx: tokio::sync::mpsc::UnboundedSender<crate::harness::decision::ChatterOutcome>,
    decision_rx: tokio::sync::mpsc::UnboundedReceiver<crate::harness::decision::ChatterOutcome>,
    /// Inbound keys currently held pending Check 1 completion so `invalidate_key` can settle them.
    decision_pending: HashMap<String, Vec<String>>,
    /// Drained Check 1 outcomes awaiting durable settlement so a failed `mark_handled` cannot drop later results.
    decision_outcomes: std::collections::VecDeque<crate::harness::decision::ChatterOutcome>,
    #[cfg(test)]
    assert_no_restore_gate_on_neediness: bool,
}

impl Drop for Hub {
    fn drop(&mut self) {
        self.stt_holds.clear();
        self.stt_deferred.clear();
        #[cfg(test)]
        if let Some(handle) = self.slang_catch_up.take() {
            let _ = handle.join();
        }
    }
}

impl Hub {
    pub fn new(
        context: &RuntimeContext,
        journal: inbound::SharedJournal,
        groups: Vec<String>,
    ) -> Self {
        // Without an initial stamp, the first successful adoption invalidates any old work.
        let mode_stamp = social_state::mode_stamp(context).ok();
        let slang = crate::slang_learn::SlangLearning::new(context);
        #[cfg(test)]
        let slang_catch_up = slang.start_catch_up();
        #[cfg(not(test))]
        let _ = slang.start_catch_up();
        let voice_stt = crate::voice_stt::VoiceTranscriber::new(context.clone(), journal.clone());
        let (decision_tx, decision_rx) = tokio::sync::mpsc::unbounded_channel();
        Self {
            #[cfg(test)]
            state_read_failure_after: std::cell::Cell::new(None),
            #[cfg(test)]
            tick_snapshot_hook: None,
            #[cfg(test)]
            epoch_contended_hook: None,
            #[cfg(test)]
            collector_finished_hook: None,
            #[cfg(test)]
            cap_clock: None,
            #[cfg(test)]
            stt_settle_before_patch_hook: None,
            #[cfg(test)]
            before_collect_ended_hook: None,
            context: context.clone(),
            journal,
            drivers: HashMap::new(),
            wake_sm: wake_sm::WakeCoordinator::new(),
            awaiting: HashMap::new(),
            queued_messages: HashMap::new(),
            active: HashMap::new(),
            recovered: HashMap::new(),
            ready: Vec::new(),
            suspended_claims: HashSet::new(),
            groups,
            mode_stamp,
            reset_stamp: crate::conversation_state::ConversationState::for_runtime(context)
                .read_optional_document()
                .map(|s| s.reset_epoch())
                .unwrap_or(Value::Null),
            held: HashMap::new(),
            tokens: HashMap::new(),
            timeout_deadlines: HashMap::new(),
            retries: HashMap::new(),
            rearm_pending: HashMap::new(),
            failures: HashMap::new(),
            voice_stt,
            stt_holds: HashMap::new(),
            stt_deferred: std::collections::VecDeque::new(),
            inbound_admissions: HashMap::new(),
            wake_visuals: HashMap::new(),
            slang,
            #[cfg(test)]
            slang_catch_up,
            lookups: None,
            schedule_log_at: 0,
            decision_tx,
            decision_rx,
            decision_pending: HashMap::new(),
            decision_outcomes: std::collections::VecDeque::new(),
            #[cfg(test)]
            assert_no_restore_gate_on_neediness: false,
        }
    }

    #[cfg(test)]
    pub(crate) fn set_voice_transcriber(&mut self, voice_stt: crate::voice_stt::VoiceTranscriber) {
        self.voice_stt = voice_stt;
    }

    pub(crate) fn has_stt_holds(&self) -> bool {
        !self.stt_holds.is_empty() || !self.stt_deferred.is_empty()
    }

    pub(crate) async fn stt_notified(&self) {
        self.voice_stt.notified().await;
    }

    /// Render an inbound message via `inbound_text::render_inbound` using gateway lookups; a failed
    /// lookup falls back to `@<qq>` / `[引用消息]` (pinned by `inbound_text` tests).
    fn render(&mut self, cfg: &Value, key: &str, message: &Value, self_id: i64) -> inbound_text::Rendered {
        if self.lookups.is_none() {
            match chat::onebot_of(&self.context, cfg) {
                Ok(ob) => self.lookups = Some(chat::Lookups::new(&self.context, ob)),
                Err(error) => println!("[mimic] OneBot lookups unavailable: {error}"),
            }
        }
        let (kind, conv) = key.split_once(':').unwrap_or(("", key));
        match self.lookups.as_mut() {
            Some(lookups) => {
                let mut res = chat::GroupResolver {
                    lookups,
                    group: (kind == "group").then(|| conv.to_string()),
                    kind: kind.to_string(),
                    conv: conv.to_string(),
                    self_id,
                };
                inbound_text::render_inbound(message, self_id, &mut res)
            }
            None => inbound_text::render_inbound(message, self_id, &mut inbound_text::NoLookups),
        }
    }

    fn state_doc(&self) -> Result<crate::conversation_state::SocialDocument, String> {
        #[cfg(test)]
        if let Some(remaining) = self.state_read_failure_after.take() {
            if remaining == 0 { return Err("synthetic social-state read failure".into()); }
            self.state_read_failure_after.set(Some(remaining - 1));
        }
        crate::conversation_state::ConversationState::for_runtime(&self.context)
            .read_optional_document()
            .map_err(|(_, e)| e)
    }

    fn state(&self) -> Result<Value, String> {
        self.state_doc().map(crate::conversation_state::SocialDocument::into_value)
    }

    /// Forget every queued, held, retried and awaited job (their ingress is settled).
    async fn drop_everything(&mut self, now: i64) -> Result<(), String> {
        let mut keys: Vec<String> = self.awaiting.values().flatten().cloned().collect();
        for hold in self.stt_holds.values() {
            for item in hold.pending.values() {
                keys.push(item.inbound_key.clone());
            }
        }
        for (item, ..) in &self.stt_deferred {
            keys.push(item.inbound_key.clone());
        }
        for pending in self.decision_pending.values() {
            keys.extend(pending.iter().cloned());
        }
        self.journal.mark_handled(keys, now).await?;
        self.ready.clear();
        self.suspended_claims.clear();
        self.recovered.clear();
        self.queued_messages.clear();
        self.held.clear();
        self.drivers.clear();
        self.tokens.clear();
        self.timeout_deadlines.clear();
        self.retries.clear();
        self.wake_sm.clear();
        self.rearm_pending.clear();
        self.failures.clear();
        self.awaiting.clear();
        self.voice_stt.cancel_all();
        self.stt_holds.clear();
        self.stt_deferred.clear();
        self.inbound_admissions.clear();
        self.wake_visuals.clear();
        self.decision_pending.clear();
        self.decision_outcomes.clear();
        Ok(())
    }

    /// Forget queued work whose epoch ended, settling its awaited ingress.
    async fn invalidate_key(&mut self, key: &str, now: i64) -> Result<(), String> {
        let mut keys = self.awaiting.get(key).cloned().unwrap_or_default();
        if let Some(hold) = self.stt_holds.get(key) {
            for item in hold.pending.values() {
                keys.push(item.inbound_key.clone());
            }
        }
        for (item, ..) in &self.stt_deferred {
            if item.key == key {
                keys.push(item.inbound_key.clone());
            }
        }
        if let Some(pending) = self.decision_pending.get(key) {
            keys.extend(pending.iter().cloned());
        }
        if !keys.is_empty() {
            self.journal.mark_handled(keys, now).await?;
        }
        self.queued_messages.remove(key);
        self.recovered.remove(key);
        self.drivers.remove(key);
        self.tokens.remove(key);
        self.timeout_deadlines.remove(key);
        self.held.remove(key);
        self.retries.remove(key);
        self.wake_sm.invalidate_key(key);
        self.rearm_pending.remove(key);
        self.failures.remove(key);
        self.ready.retain(|(k, _)| k != key);
        self.suspended_claims.remove(key);
        self.awaiting.remove(key);
        self.wake_visuals.remove(key);
        self.voice_stt.cancel_conversation(key);
        self.stt_holds.remove(key);
        self.stt_deferred.retain(|(item, ..)| item.key != key);
        let key_prefix = format!("{key}|");
        self.inbound_admissions
            .retain(|k, _| !k.starts_with(&key_prefix));
        self.decision_pending.remove(key);
        self.decision_outcomes
            .retain(|item| item.canonical_scope != key);
        Ok(())
    }

    fn drain_rollback_pending(&mut self) {
        let store = wake_sm::RuntimeWakeStore::new(&self.context);
        self.wake_sm.drain_pending_rollbacks(&store);
    }

    fn drain_rearm_pending(&mut self, cfg: &Value) {
        let keys: Vec<String> = self.rearm_pending.keys().cloned().collect();
        for key in keys {
            let Some((at, reason, previous, expected_token)) = self.rearm_pending.get(&key).cloned() else {
                continue;
            };
            match rearm_dropped_provisional_sleep(&self.context, cfg, &key, at, &reason, &previous, &expected_token) {
                Ok(()) => {
                    self.rearm_pending.remove(&key);
                }
                Err(error) => {
                    println!("[mimic] {key} provisional sleep rearm failed: {error}");
                }
            }
        }
    }

    /// Driver control events never become prompts. Our cancellation's minted epoch keeps
    /// ordinary queued ingress; an external rotation still invalidates ordinary work.
    /// A cancellation that fails is logged and never aborts the ingress or tick that routed it:
    /// a failed DSH stop still revoked the old epoch, so its minted token is adopted all the same.
    fn remember_timeout_deadline(&mut self, key: &str, reason: &str, previous: &Value) {
        if reason == "timeout" {
            if let Some(deadline) = previous["wakeConfig"]["sleepUntil"].as_str() {
                self.timeout_deadlines
                    .insert(key.to_string(), deadline.to_string());
            }
        }
    }

    fn route_driver_event(&mut self, _cfg: &Value, key: &str, event: session::WakeEvent) {
        if event.reason != "turnTimeout" {
            if event.reason == "timeout" {
                if let Some(deadline) = self
                    .drivers
                    .get(key)
                    .filter(|d| !d.sched.wc.infinite)
                    .and_then(|d| d.sched.wc.sleep_until.clone())
                {
                    self.timeout_deadlines.insert(key.to_string(), deadline);
                }
            }
            self.ready.push((key.to_string(), event.reason));
            return;
        }
        if let Some(active) = self.active.get(key) {
            active.preserve_harness_cap();
            // The worker refuses an expired admission or settles the running harness's cap.
            return;
        }
        let dispatch = self.active.get(key).map(|active| (active.token.as_str(), &active.control));
        let cancelled = turn_engine::TurnEngine::cancel_reserved2_cap(&self.context, key, dispatch);
        match cancelled {
            Ok(Some(token)) => {
                self.tokens.insert(key.to_string(), token);
            }
            Ok(None) => {}
            Err(error) => println!("[mimic] {key} turn cap cancellation failed: {error}"),
        }
    }

    /// Read state and the turn's publication together. Both token adoption and
    /// invalidation/admission must use this observation, even across repeated rotations.
    fn observe_turn_epoch(&mut self, key: &str) -> Result<(Value, bool), String> {
        let active = self.active.get(key).filter(|a| a.mode_stamp == self.mode_stamp);
        let recovered_owned = self.recovered.get(key).map(|(_, owned)| owned.as_str());
        if let Some(active) = active {
            let (doc, in_turn, published) = active.control.observe_epoch(
                &self.context,
                key,
                &active.token,
                recovered_owned,
                &self.reset_stamp,
                #[cfg(test)]
                Some(&mut self.epoch_contended_hook),
            )?;
            if let Some(current) = published {
                self.tokens.insert(key.to_string(), current);
            }
            return Ok((doc, in_turn));
        }
        let doc = self.state_doc()?;
        let current = doc
            .conversation(key)
            .and_then(|c| c.token().map(str::to_string))
            .unwrap_or_default();
        let valid = doc.reset_epoch() == self.reset_stamp && !current.is_empty();
        let in_turn = valid && recovered_owned.is_some_and(|owned| owned == current);
        Ok((doc.into_value(), in_turn))
    }

    fn exact_scope_affinity_with_store(
        store: Option<&crate::memory::MemoryStore>,
        key: &str,
        person_id: &str,
    ) -> i32 {
        let pid = person_id.trim();
        if !key.starts_with("group:") || pid.is_empty() {
            return her_memory::DEFAULT_AFFINITY_SCORE;
        }
        store
            .and_then(|s| s.for_reader(key).affinity_for_person(pid).ok())
            .map(|aff| aff.score)
            .unwrap_or(her_memory::DEFAULT_AFFINITY_SCORE)
    }

    fn group_affinity_score_with_store(
        store: Option<&crate::memory::MemoryStore>,
        key: &str,
        conv: Option<&Value>,
    ) -> i32 {
        if !key.starts_with("group:") {
            return her_memory::DEFAULT_AFFINITY_SCORE;
        }
        let Some(conv_val) = conv else {
            return her_memory::DEFAULT_AFFINITY_SCORE;
        };
        let Some(conv_doc) = crate::conversation_state::Conversation::from_value(conv_val) else {
            return her_memory::DEFAULT_AFFINITY_SCORE;
        };
        let visible_cards = store
            .and_then(|s| s.for_reader(key).visible_cards().ok())
            .unwrap_or_default();
        let candidate_ids =
            crate::wake_sm::collect_reach_out_candidate_ids(Some(&conv_doc), &visible_cards);
        let mut affinities = HashMap::new();
        if let Some(s) = store {
            let reader = s.for_reader(key);
            for pid in &candidate_ids {
                if let Ok(aff) = reader.affinity_for_person(pid) {
                    affinities.insert(pid.clone(), aff.score);
                }
            }
        }
        crate::wake_sm::select_reach_out_target_with_cards_and_affinity(
            &conv_doc,
            key,
            &visible_cards,
            &affinities,
        )
        .and_then(|target| affinities.get(&target.match_id).copied())
        .unwrap_or(her_memory::DEFAULT_AFFINITY_SCORE)
    }

    fn active_neediness_checked(
        context: &RuntimeContext,
        cfg: &Value,
        key: &str,
        #[cfg(test)] check_restore_gate_free: bool,
    ) -> u8 {
        #[cfg(test)]
        if check_restore_gate_free {
            assert!(
                context
                    .open_locked_file(RuntimeArea::Data, "locks/restore-writers.lock")
                    .is_ok(),
                "locks/restore-writers.lock must not be held across persona::active_neediness for {key}"
            );
        }
        crate::persona::active_neediness(context, cfg, key)
    }

    fn wake_cfg_base(
        context: &RuntimeContext,
        cfg: &Value,
        key: &str,
        quota_backoff_throttled: bool,
        #[cfg(test)] check_restore_gate_free: bool,
    ) -> crate::wake::WakeCfg {
        let mut out = crate::wake_cfg_of(cfg);
        out.proactive_neediness = Self::active_neediness_checked(
            context,
            cfg,
            key,
            #[cfg(test)]
            check_restore_gate_free,
        );
        out.quota_backoff_throttled = quota_backoff_throttled;
        out
    }

    fn populate_group_affinity_with_store(
        context: &RuntimeContext,
        cfg: &Value,
        mem: &mut LazyMemoryStore,
        key: &str,
        conv: Option<&Value>,
        wake_cfg: &mut crate::wake::WakeCfg,
    ) {
        if key.starts_with("group:")
            && (crate::harness::decision::active_route_id(cfg).is_some()
                || (wake_cfg.proactive_enabled && wake_cfg.proactive_neediness > 0))
        {
            let store = mem.get_if_exists(context, cfg);
            wake_cfg.group_affinity_score = Self::group_affinity_score_with_store(store, key, conv);
        }
    }

    fn has_decision_pending(&self, key: &str, inbound_key: &str) -> bool {
        self.decision_pending
            .get(key)
            .is_some_and(|entries| entries.iter().any(|k| k == inbound_key))
    }

    fn remove_decision_pending(&mut self, key: &str, inbound_key: &str) -> bool {
        let Some(entries) = self.decision_pending.get_mut(key) else {
            return false;
        };
        let Some(pos) = entries.iter().position(|k| k == inbound_key) else {
            return false;
        };
        entries.remove(pos);
        if entries.is_empty() {
            self.decision_pending.remove(key);
        }
        true
    }

    async fn drain_decision_outcomes(&mut self, cfg: &Value, now: i64) -> Result<(), String> {
        while let Ok(item) = self.decision_rx.try_recv() {
            self.decision_outcomes.push_back(item);
        }
        while let Some(outcome) = self.decision_outcomes.front().cloned() {
            if !self.has_decision_pending(&outcome.canonical_scope, &outcome.inbound_key) {
                self.decision_outcomes.pop_front();
                continue;
            }
            if !outcome.wake || outcome.superseded {
                self.journal
                    .mark_handled(vec![outcome.inbound_key.clone()], now)
                    .await?;
                self.remove_decision_pending(&outcome.canonical_scope, &outcome.inbound_key);
                self.decision_outcomes.pop_front();
                continue;
            }
            let key = outcome.canonical_scope.clone();
            let pre_ok = social_state::mode_checked(&self.context)
                == Ok(crate::config::Mode::Mimic)
                && crate::config::social_v2_enabled(cfg)
                && crate::harness::decision::active_route_id(cfg).as_deref()
                    == Some(outcome.route_id.as_str())
                && self.taken(&key)
                && social_state::mimic_admitted(cfg, &key)
                && crate::group_mute::active(&self.context, &key).is_none()
                && !self.active.contains_key(&key)
                && !self.recovered.contains_key(&key)
                && !self.held.contains_key(&key)
                && !self.retries.contains_key(&key)
                && self.drivers.contains_key(&key)
                && !crate::quota_backoff::is_conversation_throttled(&self.context, cfg, &key, now)
                && !crate::harness::decision::is_decision_route_throttled(
                    &self.context,
                    cfg,
                    &outcome.route_id,
                    now,
                );
            if !pre_ok {
                self.journal
                    .mark_handled(vec![outcome.inbound_key.clone()], now)
                    .await?;
                self.remove_decision_pending(&outcome.canonical_scope, &outcome.inbound_key);
                self.decision_outcomes.pop_front();
                continue;
            }
            let (fresh_state, in_turn) = self.observe_turn_epoch(&key)?;
            let current_token = crate::conversation_state::Conversation::from_value(
                &fresh_state["conversations"][&key],
            )
            .and_then(|c| c.token().map(str::to_string))
            .unwrap_or_default();
            let token_ok = !in_turn
                && fresh_state["paused"] != true
                && self
                    .tokens
                    .get(&key)
                    .is_none_or(|expected| expected.as_str() == current_token.as_str());
            let gen_ok = token_ok && {
                let mut mem = LazyMemoryStore::new();
                mem.get_if_exists(&self.context, cfg)
                    .and_then(|s| s.current_admission_generation(&key).ok().flatten())
                    == Some(outcome.expected_generation)
            };
            if !gen_ok {
                self.journal
                    .mark_handled(vec![outcome.inbound_key.clone()], now)
                    .await?;
                self.remove_decision_pending(&outcome.canonical_scope, &outcome.inbound_key);
                self.decision_outcomes.pop_front();
                continue;
            }
            let sched_outcome = if let Some(d) = self.drivers.get_mut(&key) {
                if d.sched.is_busy(now) {
                    None
                } else {
                    Some(d.sched.schedule_wake("decision", now))
                }
            } else {
                None
            };
            let armed = match sched_outcome {
                Some(crate::wake::Outcome::Armed)
                | Some(crate::wake::Outcome::Upgraded { .. })
                | Some(crate::wake::Outcome::AlreadyArmed) => true,
                Some(crate::wake::Outcome::RateLimited { wait_ms }) => {
                    if let Some(d) = self.drivers.get_mut(&key) {
                        d.last_rate_limited = Some((now, wait_ms));
                    }
                    true
                }
                _ => false,
            };
            if armed {
                self.retries.remove(&key);
                self.failures.remove(&key);
                self.queued_messages
                    .entry(key.clone())
                    .or_default()
                    .push((outcome.seq, outcome.inbound_key.clone()));
                self.awaiting
                    .entry(key.clone())
                    .or_default()
                    .push(outcome.inbound_key.clone());
                self.remove_decision_pending(&outcome.canonical_scope, &outcome.inbound_key);
                self.decision_outcomes.pop_front();
                self.record(
                    "logs/rbridge-live.jsonl",
                    &json!({"ts":now,"key":&key,"shouldWake":true,"reason":"decision","shadow":false}),
                )?;
            } else {
                self.journal
                    .mark_handled(vec![outcome.inbound_key.clone()], now)
                    .await?;
                self.remove_decision_pending(&outcome.canonical_scope, &outcome.inbound_key);
                self.decision_outcomes.pop_front();
                self.record(
                    "logs/rbridge-live.jsonl",
                    &json!({"ts":now,"key":&key,"shouldWake":false,"reason":"decision","shadow":false}),
                )?;
            }
        }
        Ok(())
    }

    fn maybe_spawn_check2_affinity_with_store(
        &self,
        cfg: &Value,
        mem: &mut LazyMemoryStore,
        key: &str,
        interaction_id: &str,
        turn_ended_at: Option<i64>,
        conv: &Value,
        now: i64,
    ) {
        let Some(route_id) = crate::harness::decision::active_route_id(cfg) else {
            return;
        };
        if !social_state::mimic_admitted(cfg, key)
            || crate::harness::decision::is_decision_route_throttled(
                &self.context,
                cfg,
                &route_id,
                now,
            )
        {
            return;
        }
        let covered = covered_turn_messages(conv, turn_ended_at);
        let Some(person_id) = covered_turn_counterparty_id(key, &covered) else {
            return;
        };
        let Some(store) = mem.get_or_create(&self.context, cfg) else {
            return;
        };
        let Ok(Some(expected_generation)) = store.current_admission_generation(key) else {
            return;
        };
        let Ok(aff) = store.for_reader(key).affinity_for_person(&person_id) else {
            return;
        };
        if aff.pinned {
            return;
        }
        let summary = format_context_snippet(&covered, 6);
        let summary_input = if summary.trim().is_empty() {
            "completed turn".to_string()
        } else {
            summary
        };
        crate::harness::decision::default_gate().spawn_affinity_check(
            self.context.clone(),
            crate::harness::decision::AffinityScoreRequest {
                person_id,
                canonical_scope: key.to_string(),
                interaction_id: interaction_id.to_string(),
                expected_generation,
                expected_version: aff.version,
                route_id,
                timeout: crate::harness::decision::timeout_from_config(cfg),
                summary_input,
            },
        );
    }

    fn reach_out_eligible_with_lazy_store(
        context: &RuntimeContext,
        cfg: &Value,
        mem: &mut LazyMemoryStore,
        wake_cfg: &crate::wake::WakeCfg,
        key: &str,
        conv: &Value,
    ) -> bool {
        if !wake_cfg.proactive_enabled || wake_cfg.proactive_neediness == 0 {
            return true;
        }
        if !key.starts_with("group:") {
            return true;
        }
        if crate::conversation_state::Conversation::from_value(conv)
            .is_some_and(|c| crate::wake_sm::select_reach_out_target(&c, key).is_some())
        {
            return true;
        }
        mem.get_if_exists(context, cfg)
            .and_then(|store| store.for_reader(key).visible_cards().ok())
            .is_some_and(|cards| !cards.is_empty())
    }

    fn taken(&self, key: &str) -> bool {
        self.groups.iter().any(|k| k == key)
    }

    /// Ticket 33: a Schedule store error is logged at most once a minute (the hub ticks every 500 ms).
    fn log_schedule_error(&mut self, what: &str, error: &crate::schedule::StoreError, now: i64) {
        if now.saturating_sub(self.schedule_log_at) >= 60_000 {
            self.schedule_log_at = now;
            println!("[mimic] schedule {what}: {}", error.message());
        }
    }

    /// Ticket 33: apply the console's timer cancels. Runs before the timers are pumped, so a timer cancelled before it
    /// fell due never fires in the tick that takes its cancel. A cancel applies only to the timer the owner saw (same
    /// `timer_at`); one that fired or was re-armed meanwhile is left alone. A reach-out cancel skips that chance.
    fn apply_timer_cancels(&mut self, now: i64) -> bool {
        let cancels = match crate::schedule::ScheduleStore::new(&self.context).take_timer_cancels(now) {
            Ok(cancels) => cancels,
            Err(error) => {
                self.log_schedule_error("cancels", &error, now);
                return false;
            }
        };
        for cancel in cancels {
            let Some(d) = self.drivers.get_mut(&cancel.conversation) else { continue };
            match cancel.kind {
                crate::schedule::TimerKind::ReplyCheck => {
                    if d.sched.reply_check_at == Some(cancel.timer_at) {
                        d.sched.reply_check_at = None;
                    }
                }
                crate::schedule::TimerKind::ReachOut => d.skip_proactive(cancel.timer_at),
                crate::schedule::TimerKind::Sleep => {}
            }
        }
        true
    }

    /// Fire due timers, after applying the console's cancels (in that order). When the cancels cannot be read, the due
    /// reply checks and reach-outs wait for a tick whose cancels can be read, so a cancelled one never fires.
    fn pump_timers(&mut self, cfg: &Value, now: i64) {
        let cancels_ok = self.apply_timer_cancels(now);
        let deferred: Vec<(String, Option<i64>, Option<i64>)> = if cancels_ok {
            Vec::new()
        } else {
            self.drivers
                .iter_mut()
                .filter_map(|(key, d)| {
                    let reply = d.sched.reply_check_at.filter(|at| *at <= now);
                    let proactive = d.sched.proactive_at.filter(|at| *at <= now);
                    if reply.is_none() && proactive.is_none() {
                        return None;
                    }
                    if reply.is_some() {
                        d.sched.reply_check_at = None;
                    }
                    if proactive.is_some() {
                        d.sched.proactive_at = None;
                    }
                    Some((key.clone(), reply, proactive))
                })
                .collect()
        };
        for (key, e) in session::pump_all(&mut self.drivers, now) {
            self.route_driver_event(cfg, &key, e);
        }
        for (key, reply, proactive) in deferred {
            let Some(d) = self.drivers.get_mut(&key) else { continue };
            if reply.is_some() && d.sched.reply_check_at.is_none() {
                d.sched.reply_check_at = reply;
            }
            if proactive.is_some() && d.sched.proactive_at.is_none() {
                d.sched.proactive_at = proactive;
            }
        }
    }

    /// Ticket 33: publish this hub's in-memory timers for the Schedule page, then claim due reminders for idle
    /// conversations. A conversation is not idle while DSH is down (unless a CLI is pinned for it) or while a wake of it
    /// is queued, parked for DSH, held or waiting for a retry: its reminder stays due and runs once, late, when the
    /// conversation is free, so an outage never piles up a burst of missed repeats.
    fn sync_schedule(&mut self, cfg: &Value, suspended: bool, now: i64) {
        let scoped = self.context.without_read_retries();
        let store = crate::schedule::ScheduleStore::new(&scoped);
        let mut timers = Vec::new();
        for (key, d) in &self.drivers {
            if !d.sched.wc.infinite {
                if let Some(at) = d.sched.wc.sleep_until.as_deref().and_then(crate::wake::parse_iso_ms) {
                    timers.push(crate::schedule::TimerView { conversation: key.clone(), kind: crate::schedule::TimerKind::Sleep, at });
                }
            }
            if let Some(at) = d.sched.reply_check_at {
                timers.push(crate::schedule::TimerView { conversation: key.clone(), kind: crate::schedule::TimerKind::ReplyCheck, at });
            }
            if let Some(at) = d.sched.proactive_at {
                timers.push(crate::schedule::TimerView { conversation: key.clone(), kind: crate::schedule::TimerKind::ReachOut, at });
            }
        }
        if let Err(error) = store.publish_timers(timers, now) {
            self.log_schedule_error("timers", &error, now);
        }
        if suspended {
            return;
        }
        let idle: std::collections::HashSet<String> = self
            .drivers
            .iter()
            .filter(|(key, d)| {
                let key = key.as_str();
                self.taken(key)
                    && social_state::mimic_admitted(cfg, key)
                    && !self.active.contains_key(key)
                    && !self.recovered.contains_key(key)
                    && !d.sched.is_busy(now)
                    && !self.ready.iter().any(|(queued, _)| queued.as_str() == key)
                    && !self.held.contains_key(key)
                    && !self.retries.contains_key(key)
                    && !self.stt_holds.contains_key(key)
            })
            .map(|(key, _)| key.clone())
            .collect();
        let zone = crate::local_time::configured_zone(cfg);
        // Claiming a one-shot marks it done. Freeze publication only for this
        // schedule update. A busy writer or unreadable policy leaves items due.
        let claimed = store.claim_due_with(
            now, &zone,
            || {
                let (gate, current, fresh) = social_state::acquire_wake_policy(&scoped, true).ok()?;
                if current.mode != crate::config::Mode::Mimic
                    || self.mode_stamp.as_ref() != Some(&current)
                    || !crate::config::social_v2_enabled(&fresh)
                {
                    return None;
                }
                let social = crate::conversation_state::ConversationState::for_runtime(&scoped);
                let paused = social.read_document().ok()?.verified_pause().ok()?;
                (!paused).then_some(((gate, fresh), current))
            },
            |(_, fresh), key| idle.contains(key) && social_state::mimic_admitted(fresh, key),
        );
        match claimed {
            Ok(items) => {
                for item in items {
                    println!("[mimic] {} 日程提醒到期（{}）", item.conversation, item.id);
                    let reason = format!("{}{}", crate::schedule::REMINDER_REASON, item.id);
                    self.ready.push((item.conversation, reason));
                }
            }
            Err(error) => self.log_schedule_error("claim", &error, now),
        }
    }

    fn record(&self, name: &str, value: &Value) -> Result<(), String> {
        crate::append_runtime_json_line(&self.context, name, value).map_err(|e| e.to_string())
    }

    async fn adopt_mode(&mut self, _cfg: &Value, now: i64) -> Result<social_state::ModeStamp, String> {
        let stamp = social_state::mode_stamp(&self.context)?;
        let reset = self.state()?["resetEpoch"].clone();
        if reset != self.reset_stamp {
            self.drop_everything(now).await?;
            self.reset_stamp = reset;

            self.record(
                "logs/rbridge-live.jsonl",
                &json!({"ts":now,"reason":"socialV2-reset","action":"invalidated"}),
            )?;
        }
        self.adopt_selection(&stamp, now).await?;
        Ok(stamp)
    }

    async fn adopt_selection(&mut self, stamp: &social_state::ModeStamp, now: i64) -> Result<(), String> {
        if self.mode_stamp.as_ref() != Some(stamp) {
            self.drop_everything(now).await?;
            self.mode_stamp = Some(stamp.clone());
            self.record(
                "logs/rbridge-live.jsonl",
                &json!({"ts":now,"reason":"mode-changed","action":"invalidated"}),
            )?;
        }
        Ok(())
    }

    #[cfg(test)]
    async fn handle(
        &mut self,
        ev: &crate::Event,
        raw: &str,
        replayed: bool,
        self_id: i64,
        nick: &str,
        cards: &HashMap<i64, String>,
    ) -> Result<(), String> {
        let routed = social_state::mode_stamp(&self.context)?;
        let cfg = self.context.load_config_in_mode(Some(routed.mode)).map_err(|e| e.to_string())?;
        match self.handle_with_config(cfg, &routed, ev, raw, replayed, self_id, nick, cards, None).await? {
            Some(key) => Err(format!("pending history write: {key}")),
            None => Ok(()),
        }
    }

    /// #192 (F3): `handle` with the configuration the caller read for this event: the main loop reads it once, holds
    /// the event while it cannot, and hands the same read here, so the gate and the handling never see two reads.
    /// Return the journal key only for a history admission that needs another attempt, before any wake.
    #[allow(clippy::too_many_arguments)]
    pub async fn handle_with_config(
        &mut self,
        cfg: Value,
        routed: &social_state::ModeStamp,
        ev: &crate::Event,
        raw: &str,
        replayed: bool,
        self_id: i64,
        nick: &str,
        cards: &HashMap<i64, String>,
        visual: Option<crate::media::visual::wake::Grant>,
    ) -> Result<Option<String>, String> {
        let adopted = self.adopt_mode(&cfg, crate::now_ms() as i64).await?;
        self.refresh_recovered(&cfg, crate::now_ms() as i64).await?;
        let key = match (ev.post_type.as_str(), ev.message_type.as_str()) {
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
        };
        // The current service list can narrow the conversations this process took at launch.
        let Some(key) = key.filter(|k| self.taken(k) && social_state::mimic_admitted(&cfg, k)) else {
            return Ok(None);
        };
        // Make the admission visible to clear before any quote or member lookup.
        let now = crate::now_ms() as i64;
        let inbound_key = ev.journal_key(&key, raw);
        if !replayed
            && self
                .journal
                .record_with_media_policy(
                    inbound_key.clone(),
                    key.clone(),
                    raw.to_string(),
                    now,
                    ev.admission.clone(),
                    ev.suppress_legacy_media,
                )
                .await?
                == inbound::Receipt::Duplicate
        {
            return Ok(None);
        }
        if let Some(ref adm) = ev.admission {
            match social_state::validate_admission_now(&self.context, &key, Some(adm), now) {
                social_state::AdmissionVerdict::Valid
                | social_state::AdmissionVerdict::LegacyAllowed => {
                    self.inbound_admissions
                        .insert(inbound_key.clone(), (now, adm.clone()));
                }
                social_state::AdmissionVerdict::Mismatch(_) => {
                    self.journal.mark_handled(vec![inbound_key], now).await?;
                    return Ok(None);
                }
                social_state::AdmissionVerdict::Defer(error) => {
                    println!("[mimic] {key} 入站代际暂不可读，保留待重试记录：{error}");
                    return Ok(Some(inbound_key));
                }
            }
        }
        let is_poke = ev.sub_type == "poke";
        let inbound_text::Rendered { text: rendered_text, plain, quote_self, at_self } = if is_poke {
            inbound_text::Rendered { text: String::new(), plain: String::new(), quote_self: false, at_self: false }
        } else {
            self.render(&cfg, &key, &ev.message, self_id)
        };
        let body = if is_poke && plain.is_empty() {
            ev.raw_message.clone()
        } else {
            plain.clone()
        };
        // Settle stale receipts before handling owner commands or starting voice preflight.
        // A message without words or a quote of the bot is also settled without storage.
        if adopted.mode != crate::config::Mode::Mimic || &adopted != routed
            || (!is_poke && plain.is_empty() && !quote_self)
            || &social_state::mode_stamp(&self.context)? != routed
        {
            self.journal.mark_handled(vec![inbound_key], now).await?;
            return Ok(None);
        }
        if !is_poke && ev.post_type == "message" && ev.message_type == "private" && crate::schedule::is_approval_command(&plain) {
            let uid_str = ev.user_id.unwrap_or(0).to_string();
            if crate::config::owner_id(&cfg)
                .is_some_and(|owner| owner.matches_conversation(&key) && owner.matches_sender(&uid_str))
            {
                let ctx = self.context.clone();
                let cfg_copy = cfg.clone();
                let key_copy = key.clone();
                let user_copy = uid_str.clone();
                let plain_copy = plain.clone();
                let admitted = routed.clone();
                let outcome = tokio::task::spawn_blocking(move || {
                    crate::schedule::resolve_owner_approval_command(
                        &ctx, &cfg_copy, &admitted, &key_copy, &user_copy, &plain_copy,
                    )
                })
                .await
                .map_err(|e| e.to_string())?;
                match outcome {
                    crate::schedule::OwnerApprovalOutcome::Pending(_) => {
                        return Ok(Some(inbound_key));
                    }
                    crate::schedule::OwnerApprovalOutcome::Reply(reply) => {
                        self.journal.mark_handled(vec![inbound_key], now).await?;
                        let ctx = self.context.clone();
                        let reply_key = key.clone();
                        let admitted = routed.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            crate::chat::send_owner_approval_reply(
                                &ctx, &cfg, &admitted, &reply_key, &uid_str, &reply,
                            );
                        })
                        .await;
                        return Ok(None);
                    }
                    crate::schedule::OwnerApprovalOutcome::NotCommand
                    | crate::schedule::OwnerApprovalOutcome::DeferToClosedAgent => {}
                }
            }
        }
        // #170 / #253: the voice record of an opted-in conversation uses synchronous preflight so cache hits apply
        // immediately, while uncached records are stored as `[语音]` and transcribed off the ingress hub. The
        // transcript goes to the stored message (read by model turns and digest); the activity log (`preview`) keeps `[语音]`.
        let activity_text = rendered_text.clone();
        let (immediate_record, stt_pending) =
            match self.voice_stt.preflight_detailed(&cfg, &key, &inbound_key, &ev.message).await {
                crate::voice_stt::PreflightDetailed::NotApplicable => (None, false),
                crate::voice_stt::PreflightDetailed::Cached(record) => (Some(record), false),
                crate::voice_stt::PreflightDetailed::Pending => (None, true),
            };
        let immediate_label = immediate_record
            .as_ref()
            .map(|record| crate::voice_stt::format_transcript(&cfg, record));
        let (rendered_text, plain, body) = match immediate_label {
            Some(label) => {
                let plain = crate::voice_stt::apply(&plain, &label);
                (crate::voice_stt::apply(&rendered_text, &label), plain.clone(), plain)
            }
            None => (rendered_text, plain, body),
        };
        let sender = ev
            .sender
            .as_ref()
            .map(|s| {
                if s.card.is_empty() {
                    &s.nickname
                } else {
                    &s.card
                }
            })
            .filter(|s| !s.is_empty())
            .cloned()
            .unwrap_or_else(|| {
                ev.user_id
                    .or(ev.sender_id)
                    .map(|id| id.to_string())
                    .unwrap_or_default()
            });
        let text = if ev.sub_type == "poke" {
            format!(
                "[拍一拍] {sender} 拍了拍 {}",
                if ev.target_id == Some(self_id) {
                    "你".into()
                } else {
                    ev.target_id.map(|id| id.to_string()).unwrap_or_default()
                }
            )
        } else {
            rendered_text
        };
        let (stored_text, stored_plain, stored_tail) = if is_poke {
            let text = crate::text_util::truncate_text(&text, 200);
            (text.clone(), text.clone(), text)
        } else {
            inbound_text::stored_texts(&text, &plain)
        };
        // The previews above are all most reads show; a longer message keeps its readable full text
        // for `qq_get_message_detail` (model views never carry it).
        let full = if is_poke { None } else { inbound_text::stored_full_text(&text, inbound_text::full_text_cap(&cfg)) };
        let (media, forward_ids) = crate::forward_fmt::collect_segment_meta(ev.message.as_array().map(Vec::as_slice).unwrap_or(&[]));
        // Private messages store sender as `'私聊'` (display names apply only to groups);
        // `record_mimic_incoming` stores `ownerLabel` for the owner (`String(cfg.ownerQQ ?? '')`).
        let stored_sender = if !is_poke && key.starts_with("private:") { "私聊".to_string() } else { sender.clone() };
        let owner_id = crate::config::owner_id(&cfg);
        let is_owner = owner_id.is_some_and(|id| ev.user_id.is_some_and(|u| u == id.as_i64()));
        let owner_label = match owner_id {
            Some(id) if is_owner => format!("管理员（ownerQQ {}）", id.as_str()),
            _ => String::new(),
        };
        let owner_qq = owner_id.as_ref().map_or("", crate::config::OwnerId::as_str);
        let neutral = !is_poke && inbound_text::quiet_neutral(&ev.message);
        // Bridge hint for the model, classified against the conversation before this message.
        // An unreadable state only loses the exchange evidence; the message is still recorded.
        let before = self.state().unwrap_or_else(|error| {
            println!("[mimic] {key} 来信归类读取会话失败（按无交流记录处理）：{error}");
            Value::Null
        });
        let poke = is_poke.then(|| ev.target_id == Some(self_id));
        let for_you = crate::question::ingress_for_you(ev, &key, poke, quote_self, at_self,
            !is_poke && crate::names_self(ev, &body.to_lowercase(), nick, cards),
            &before["conversations"][&key], &cfg, now);
        let mut message = json!({"messageId":crate::event_message_id(ev), "sender":stored_sender, "userId":ev.user_id.or(ev.sender_id).map(|id| id.to_string()), "text":stored_text, "plain":stored_plain, "tail":stored_tail, "quoteTargetIsSelf":quote_self, "atSelf":at_self, "quietNeutral":neutral, "isSelf":false, "isOwner":is_owner, "ownerLabel":owner_label, "time":now, "hasMedia":!media.is_empty(), "media":media, "hasForward":!forward_ids.is_empty(), "forwardIds":forward_ids,
            "forYou":for_you.is_some(), "forYouReason":for_you.unwrap_or(crate::question::NOT_FOR_YOU)});
        if let Some((full_text, chars)) = full {
            message["fullText"] = json!(full_text);
            message["textChars"] = json!(chars);
            message["textTruncated"] = json!(true);
        }
        if let Some(ref record) = immediate_record {
            message["voiceTranscript"] = crate::voice_stt::transcript_record_to_json(record);
        }
        let mut visual = visual.filter(|_| !replayed && !is_poke && !self.recovered.contains_key(&key));
        // Read ControlState before taking the social gate. Check liveness at
        // publication since the task can finish while the row is being written.
        let live = self.active.get(&key)
            .filter(|turn| visual.is_some() && turn.mode_stamp.as_ref() == Some(routed))
            .map(|turn| (turn, social_state::generation(&turn.admitted_token())));
        let seq = match social_state::record_mimic_incoming_admitted(
            &self.context,
            &cfg,
            routed,
            ev.admission.as_ref(),
            &key,
            &inbound_key,
            message,
            Some((&text, ev.at_ms(now))),
            |row, generation| {
                let Some((turn, admitted)) = live else { return };
                if admitted != generation || turn.task.is_finished() {
                    return;
                }
                if let Some(grant) = visual.take() {
                    turn.control.wake_visuals.publish(grant, row, generation);
                }
            },
        ) {
            Ok(Some(seq)) => seq,
            Ok(None) => {
                self.journal.mark_handled(vec![inbound_key], now).await?;
                return Ok(None);
            }
            Err(error) => {
                println!("[mimic] {key} 消息尚未入库，保留待重试记录：{error}");
                return Ok(Some(inbound_key));
            }
        };
        if !stt_pending
            && ev.post_type == "message"
            && ev.message_type == "group"
            && cfg.pointer("/slang/enabled") != Some(&json!(false))
        {
            crate::feed_slang(&self.slang, true, &cfg, &key, &sender, &body);
        }
        let (state, in_turn) = self.observe_turn_epoch(&key)?;
        let conv = &state["conversations"][&key];
        let preview = crate::activity::slice(if is_poke { &text } else { &activity_text }, 80);
        // The activity line belongs to the event's first arrival: a journal replay after a restart
        // must not log it a second time.
        if is_poke && !replayed {
            crate::activity::append(&self.context, &format!("{key} 拍一拍事件：{preview}"));
        }
        let muted = crate::group_mute::active(&self.context, &key).is_some();
        if muted || state["paused"] == true || !crate::config::social_v2_enabled(&cfg) {
            if !is_poke && !replayed {
                crate::activity::append(
                    &self.context,
                    &if muted {
                        format!("{key} [mimic] 当前所在群聊正处于禁言阶段，消息已记入待阅档案而暂不唤起：{preview}")
                    } else if state["paused"] == true {
                        format!("{key} [mimic] 当前会话的自动处理处于暂停状态，来信仅作留存记档而暂不唤起：{preview}")
                    } else {
                        format!("{key} [mimic] 收到一则新的会话来信，已经顺手记入未读待办列表以便稍后处理：{preview}")
                    },
                );
            }
            self.journal.mark_handled(vec![inbound_key], now).await?;
            return Ok(None);
        }
        let token = crate::conversation_state::Conversation::from_value(conv)
            .and_then(|c| c.token().map(str::to_string))
            .unwrap_or_default();
        if self.tokens.get(&key).is_some_and(|old| old != &token) {
            self.invalidate_key(&key, now).await?;
        }
        self.tokens.insert(key.clone(), token.clone());
        // Scheduling can still own a finished or revoked turn until tick reaps it.
        // Only the next opening can use an unread receipt left over here.
        if let Some(grant) = visual {
            self.wake_visuals.entry(key.clone()).or_default().admit(
                grant, conv, &inbound_key, seq, now, &token,
            );
        }
        let inbound = InboundContext {
            key: key.clone(),
            seq,
            inbound_key: inbound_key.clone(),
            ev: ev.clone(),
            nick: nick.to_string(),
            cards: cards.clone(),
            plain,
            body,
            quote_self,
            at_self,
            sender,
            owner_label,
            is_owner,
            owner_qq: owner_qq.to_string(),
            neutral,
            replayed,
        };
        if stt_pending {
            let init_cfg = (!self.drivers.contains_key(&key)).then(|| {
                let conv_throttled =
                    crate::quota_backoff::is_conversation_throttled(&self.context, &cfg, &key, now);
                Self::wake_cfg_base(
                    &self.context,
                    &cfg,
                    &key,
                    conv_throttled,
                    #[cfg(test)]
                    self.assert_no_restore_gate_on_neediness,
                )
            });
            {
                let mut mem = LazyMemoryStore::new();
                self.ensure_driver_with_store(&cfg, &key, conv, now, init_cfg, &mut mem);
            }
            if !is_poke && !replayed {
                crate::activity::append(&self.context, &format!("{key} [mimic] 收到一则新的会话来信，已经顺手记入未读待办列表以便稍后处理：{preview}"));
            }
            let replace_stale = self.stt_holds.get(&key).is_some_and(|hold| hold.token != token);
            if replace_stale {
                self.voice_stt.cancel_conversation(&key);
                if let Some(old) = self.stt_holds.remove(&key) {
                    let stale_keys: Vec<String> =
                        old.pending.into_values().map(|inb| inb.inbound_key).collect();
                    if !stale_keys.is_empty() {
                        self.journal.mark_handled(stale_keys, now).await?;
                    }
                }
            }
            let id = self.voice_stt.submit(&cfg, &key, &inbound_key, &ev.message, &token);
            let hold = self.stt_holds.entry(key).or_insert_with(|| SttHold {
                token,
                pending: HashMap::new(),
            });
            hold.pending.insert(id, inbound);
            return Ok(None);
        }
        if !is_poke {
            self.maybe_record_crisis(&cfg, &inbound);
        }
        self.evaluate_inbound_wake(&cfg, conv, in_turn, &inbound, now).await?;

        if !is_poke && !replayed {
            crate::activity::append(&self.context, &format!("{key} [mimic] 收到一则新的会话来信，已经顺手记入未读待办列表以便稍后处理：{preview}"));
        }
        Ok(None)
    }

    fn ensure_driver_with_store(
        &mut self,
        cfg: &Value,
        key: &str,
        conv: &Value,
        now: i64,
        missing_init_cfg: Option<crate::wake::WakeCfg>,
        mem: &mut LazyMemoryStore,
    ) -> &mut session::Driver {
        let wc_record = crate::conversation_state::WakeConfigRecord::from_value(&conv["wakeConfig"]);
        let conv_unanswered = crate::conversation_state::Conversation::from_value(conv)
            .map_or(0, |c| c.unanswered_reach_outs());
        let ctx_ref = &self.context;
        let driver = match self.drivers.entry(key.to_string()) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let mut init_cfg = missing_init_cfg.unwrap_or_else(|| crate::wake_cfg_of(cfg));
                Self::populate_group_affinity_with_store(
                    ctx_ref,
                    cfg,
                    mem,
                    key,
                    Some(conv),
                    &mut init_cfg,
                );
                let init_eligible = Self::reach_out_eligible_with_lazy_store(
                    ctx_ref,
                    cfg,
                    mem,
                    &init_cfg,
                    key,
                    conv,
                );
                let mut created = session::Driver::new(
                    session::scheduler_from_state(init_cfg, conv),
                    crate::text_seed(key, None),
                );
                created.sched.reach_out_eligible = init_eligible;
                if let Some(record) = wc_record.as_ref() {
                    created.mark_wake_adopted(record);
                }
                entry.insert(created)
            }
        };
        if let Some(record) = wc_record.as_ref() {
            wake_sm::sync_driver_wake_config(driver, record, now);
        }
        driver.sched.reach_out_eligible = Self::reach_out_eligible_with_lazy_store(
            ctx_ref,
            cfg,
            mem,
            &driver.sched.cfg,
            key,
            conv,
        );
        driver.sched.unanswered_reach_outs = conv_unanswered;
        driver.sched.last_incoming_at = now;
        driver.sched.prompt_running =
            self.active.contains_key(key) || self.recovered.contains_key(key);
        driver
    }

    fn maybe_record_crisis(&self, cfg: &Value, inbound: &InboundContext) {
        if !inbound.replayed
            && inbound.ev.post_type == "message"
            && crate::persona::applies(&self.context)
            && crate::rules::detect_crisis_signal(&inbound.plain)
        {
            let uid_str = inbound
                .ev
                .user_id
                .or(inbound.ev.sender_id)
                .map(|id| id.to_string())
                .unwrap_or_default();
            let matched = crate::rules::CrisisMatch {
                seq: inbound.seq,
                sender: crate::rules::format_crisis_sender(
                    &inbound.sender,
                    &uid_str,
                    &inbound.owner_label,
                ),
                message: inbound.plain.clone(),
            };
            crate::rules::maybe_notify_crisis_alert(
                &self.context,
                cfg,
                &inbound.key,
                &format!("seq:{}", inbound.seq),
                &matched,
            );
        }
    }

    async fn evaluate_inbound_wake(
        &mut self,
        cfg: &Value,
        conv: &Value,
        in_turn: bool,
        inbound: &InboundContext,
        now: i64,
    ) -> Result<(), String> {
        let mut tr: crate::Triggers =
            serde_json::from_value(conv["wakeConfig"]["triggers"].clone()).unwrap_or_default();
        tr.poke_target_only = crate::settings::wake_timing::POKE_TARGET_ONLY.switch(cfg);
        // The persona's names wake her like keywords, except the ones she dropped (`wake_words.rs`).
        tr.keywords =
            crate::wake_words::effective(&self.context, &inbound.key, &tr.keywords, &tr.drop_names);
        let owner_message = inbound.is_owner && inbound.ev.post_type == "message";
        // Claim bootstrap before opening `LazyMemoryStore` so `locks/restore-writers.lock`
        // never nests with `locks/social-v2.lock`, and classify directed wakes before any quota I/O.
        let claimed_first_wake = if in_turn {
            false
        } else {
            let observed = crate::conversation_state::Conversation::from_value(conv);
            let claimed = social_state::claim_inbound_wake(
                &self.context, cfg, &inbound.key, self.mode_stamp.as_ref(),
                inbound.ev.admission.as_ref(), observed.as_ref().and_then(|c| c.token()),
            )?;
            let Some(first) = claimed else {
                self.inbound_admissions.remove(&inbound.inbound_key);
                self.journal.mark_handled(vec![inbound.inbound_key.clone()], now).await?;
                return Ok(());
            };
            first
        };
        if !in_turn && inbound.key.starts_with("group:") && tr.probability > 0.0 {
            let mut mem = LazyMemoryStore::new();
            let sender_id = inbound
                .ev
                .user_id
                .or(inbound.ev.sender_id)
                .map(|id| id.to_string())
                .unwrap_or_else(|| inbound.sender.clone());
            let sender_affinity = Self::exact_scope_affinity_with_store(
                mem.get_if_exists(&self.context, cfg),
                &inbound.key,
                &sender_id,
            );
            tr.probability = crate::wake_sm::scaled_group_opportunity_probability(
                tr.probability,
                sender_affinity,
            );
        }
        // Do not even evaluate probability or question triggers for an active conversation.
        // Urgent candidates survive only if no later read covers them before completion.
        let (mut wake, mut reason) =
            in_turn_decision(in_turn, inbound.at_self, owner_message, &inbound.owner_qq)
                .unwrap_or_else(|| {
                    crate::decide(
                        &inbound.ev,
                        &inbound.body,
                        inbound.at_self || inbound.quote_self,
                        &inbound.nick,
                        &inbound.cards,
                        &tr,
                        crate::question::directed(
                            &inbound.ev,
                            &inbound.body,
                            inbound.quote_self,
                            conv,
                            cfg,
                            now,
                        ),
                    )
                });
        if claimed_first_wake {
            wake = true;
            reason = "bootstrap".into();
        }
        if !in_turn
            && inbound.ev.post_type == "message"
            && (inbound.is_owner || inbound.at_self)
            && !wake
        {
            wake = true;
            reason = if inbound.at_self {
                "atMention".into()
            } else {
                format!("speaker:{}", inbound.owner_qq)
            };
        }
        let mut conv_throttled: Option<bool> = None;
        if wake && crate::wake::is_opportunistic_reason(&reason) {
            let directed_reason = if inbound.at_self && inbound.ev.post_type == "message" {
                Some("atMention".to_string())
            } else if owner_message {
                Some(format!("speaker:{}", inbound.owner_qq))
            } else {
                let mut tr_directed = tr.clone();
                tr_directed.any_message = false;
                tr_directed.probability = 0.0;
                let (dir_wake, dir_reason) = crate::decide(
                    &inbound.ev,
                    &inbound.body,
                    inbound.at_self || inbound.quote_self,
                    &inbound.nick,
                    &inbound.cards,
                    &tr_directed,
                    crate::question::directed(
                        &inbound.ev,
                        &inbound.body,
                        inbound.quote_self,
                        conv,
                        cfg,
                        now,
                    ),
                );
                (dir_wake && crate::wake::is_directed_reason(&dir_reason)).then_some(dir_reason)
            };
            if let Some(dir_reason) = directed_reason {
                reason = dir_reason;
            } else {
                let throttled = crate::quota_backoff::is_conversation_throttled(
                    &self.context,
                    cfg,
                    &inbound.key,
                    now,
                );
                conv_throttled = Some(throttled);
            }
        }
        let throttled_opportunistic = wake
            && crate::wake::is_opportunistic_reason(&reason)
            && conv_throttled.unwrap_or(false);
        if throttled_opportunistic {
            wake = false;
            reason = "quota-backoff".into();
        }
        let mut decision_held = false;
        if !wake
            && !in_turn
            && !throttled_opportunistic
            && inbound.key.starts_with("group:")
            && inbound.ev.post_type == "message"
            && !inbound.neutral
            && !inbound.at_self
            && !inbound.is_owner
        {
            if let Some(route_id) = crate::harness::decision::active_route_id(cfg) {
                let is_conv_throttled = *conv_throttled.get_or_insert_with(|| {
                    crate::quota_backoff::is_conversation_throttled(
                        &self.context,
                        cfg,
                        &inbound.key,
                        now,
                    )
                });
                let is_route_throttled = is_conv_throttled
                    || crate::harness::decision::is_decision_route_throttled(
                        &self.context,
                        cfg,
                        &route_id,
                        now,
                    );
                if !is_route_throttled {
                    let mut mem = LazyMemoryStore::new();
                    if let Some(expected_generation) = mem
                        .get_or_create(&self.context, cfg)
                        .and_then(|store| {
                            store.current_admission_generation(&inbound.key).ok().flatten()
                        })
                    {
                        let context_snippet = recent_context_snippet(conv, 4);
                        self.decision_pending
                            .entry(inbound.key.clone())
                            .or_default()
                            .push(inbound.inbound_key.clone());
                        crate::harness::decision::default_gate().spawn_chatter_check(
                            self.context.clone(),
                            crate::harness::decision::ChatterRequest {
                                canonical_scope: inbound.key.clone(),
                                inbound_key: inbound.inbound_key.clone(),
                                seq: inbound.seq,
                                sender_label: inbound.sender.clone(),
                                message_text: inbound.plain.clone(),
                                context_snippet,
                                expected_generation,
                                route_id,
                                timeout: crate::harness::decision::timeout_from_config(cfg),
                            },
                            self.decision_tx.clone(),
                        );
                        decision_held = true;
                    }
                }
            }
        }
        let missing_driver_cfg = (!self.drivers.contains_key(&inbound.key)).then(|| {
            let is_conv_throttled = conv_throttled.unwrap_or_else(|| {
                crate::quota_backoff::is_conversation_throttled(
                    &self.context,
                    cfg,
                    &inbound.key,
                    now,
                )
            });
            Self::wake_cfg_base(
                &self.context,
                cfg,
                &inbound.key,
                is_conv_throttled,
                #[cfg(test)]
                self.assert_no_restore_gate_on_neediness,
            )
        });
        {
            let mut mem = LazyMemoryStore::new();
            self.ensure_driver_with_store(
                cfg,
                &inbound.key,
                conv,
                now,
                missing_driver_cfg,
                &mut mem,
            );
        }
        let throttled_opportunistic = !wake && reason == "quota-backoff";
        self.record(
            "logs/rbridge-live.jsonl",
            &json!({"ts":now,"key":&inbound.key,"shouldWake":wake,"reason":reason,"shadow":false}),
        )?;
        if wake {
            self.retries.remove(&inbound.key);
            self.failures.remove(&inbound.key);
            self.queued_messages
                .entry(inbound.key.clone())
                .or_default()
                .push((inbound.seq, inbound.inbound_key.clone()));
            self.awaiting
                .entry(inbound.key.clone())
                .or_default()
                .push(inbound.inbound_key.clone());
        } else if throttled_opportunistic {
            // Keep unread event safely pending in inbound.db (`received`), never dropped.
            self.awaiting
                .entry(inbound.key.clone())
                .or_default()
                .push(inbound.inbound_key.clone());
        } else if !decision_held {
            self.journal
                .mark_handled(vec![inbound.inbound_key.clone()], now)
                .await?;
        }
        let Some(driver) = self.drivers.get_mut(&inbound.key) else {
            return Ok(());
        };
        let events = driver.apply(session::Input::Incoming {
            reason: wake.then_some(reason),
            seq: inbound.seq,
            at_ms: now,
            neutral: inbound.neutral,
            urgent: owner_message || inbound.at_self,
        });
        let preempted = driver.preempted.take().is_some();
        for event in events {
            self.route_driver_event(cfg, &inbound.key, event);
        }
        if preempted {
            if let Some(active) = self.active.get(&inbound.key) {
                // Invalidate only this turn. Its runner observes the change and remains
                // attached until any started handler has durably settled.
                if let Err(error) = active.control.revoke_epoch(
                    &self.context,
                    &inbound.key,
                    &active.admitted_token(),
                ) {
                    println!(
                        "[mimic] {} preemption revocation failed: {error}",
                        inbound.key
                    );
                }
            } else {
                match turn_engine::TurnEngine::cancel_with_reason(
                    &self.context,
                    &inbound.key,
                    "superseded",
                ) {
                    Ok(Some(token)) => {
                        self.tokens.insert(inbound.key.clone(), token);
                    }
                    Ok(None) => {}
                    Err(error) => {
                        println!(
                            "[mimic] {} preemption cancellation failed: {error}",
                            inbound.key
                        )
                    }
                }
            }
        }
        Ok(())
    }

    async fn drain_stt(&mut self, cfg: &Value, now: i64) -> Result<(), String> {
        for (done, record) in self.voice_stt.drain_settled_detailed() {
            let mut remove_hold = false;
            if let Some(hold) = self.stt_holds.get_mut(&done.key) {
                if hold.token == done.token {
                    if let Some(item) = hold.pending.remove(&done.id) {
                        self.stt_deferred
                            .push_back((item, done.token, record, done.label));
                    }
                    remove_hold = hold.pending.is_empty();
                }
            }
            if remove_hold {
                self.stt_holds.remove(&done.key);
            }
        }
        let mut deferred_keys = HashSet::new();
        let mut still_deferred = std::collections::VecDeque::new();
        while let Some((mut item, expected_token, record, label)) = self.stt_deferred.pop_front() {
            if deferred_keys.contains(&item.key) {
                still_deferred.push_back((item, expected_token, record, label));
                continue;
            }
            match self
                .settle_stt_item(
                    cfg,
                    &mut item,
                    &expected_token,
                    record.as_ref(),
                    label.as_deref(),
                    now,
                )
                .await
            {
                Ok(true) => {}
                Ok(false) => {
                    deferred_keys.insert(item.key.clone());
                    still_deferred.push_back((item, expected_token, record, label));
                }
                Err(error) => {
                    still_deferred.push_back((item, expected_token, record, label));
                    still_deferred.append(&mut self.stt_deferred);
                    self.stt_deferred = still_deferred;
                    return Err(error);
                }
            }
        }
        self.stt_deferred = still_deferred;
        Ok(())
    }

    async fn settle_stt_item(
        &mut self,
        cfg: &Value,
        item: &mut InboundContext,
        expected_token: &str,
        record: Option<&crate::voice_stt::TranscriptRecord>,
        fallback_label: Option<&str>,
        now: i64,
    ) -> Result<bool, String> {
        if let Some(ref adm) = item.ev.admission {
            match social_state::validate_admission_now(&self.context, &item.key, Some(adm), now) {
                social_state::AdmissionVerdict::Valid
                | social_state::AdmissionVerdict::LegacyAllowed => {}
                social_state::AdmissionVerdict::Mismatch(_) => {
                    self.inbound_admissions.remove(&item.inbound_key);
                    self.journal
                        .mark_handled(vec![item.inbound_key.clone()], now)
                        .await?;
                    return Ok(true);
                }
                social_state::AdmissionVerdict::Defer(_) => {
                    return Ok(false);
                }
            }
        }
        let (mut state, in_turn) = self.observe_turn_epoch(&item.key)?;
        let current_token = crate::conversation_state::Conversation::from_value(
            &state["conversations"][&item.key],
        )
        .and_then(|c| c.token().map(str::to_string))
        .unwrap_or_default();
        if current_token != expected_token
            || !self.taken(&item.key)
            || !social_state::mimic_admitted(cfg, &item.key)
            || state["paused"] == true
            || !crate::config::social_v2_enabled(cfg)
        {
            self.inbound_admissions.remove(&item.inbound_key);
            self.journal
                .mark_handled(vec![item.inbound_key.clone()], now)
                .await?;
            return Ok(true);
        }
        let label = record
            .map(|r| crate::voice_stt::format_transcript(cfg, r))
            .or_else(|| fallback_label.map(str::to_string));
        if let Some(ref label) = label {
            if let Some(rec) = record {
                let _ = self
                    .journal
                    .set_voice_transcript_record(
                        item.inbound_key.clone(),
                        rec.text.clone(),
                        rec.cues.emotion.clone(),
                        rec.cues.events.clone(),
                    )
                    .await;
            } else {
                let _ = self
                    .journal
                    .set_voice_transcript(item.inbound_key.clone(), label.clone())
                    .await;
            }
            let candidate_plain = crate::voice_stt::apply(&item.plain, label);
            let names_self_now = crate::names_self(
                &item.ev,
                &candidate_plain.to_lowercase(),
                &item.nick,
                &item.cards,
            );
            #[cfg(test)]
            if let Some(hook) = self.stt_settle_before_patch_hook.take() {
                hook();
            }
            let patched = social_state::patch_reserved2_incoming_transcript_with_record(
                &self.context,
                cfg,
                &item.key,
                item.seq,
                &item.inbound_key,
                Some(expected_token),
                Some(&item.plain),
                label,
                record,
                names_self_now,
            )?;
            state = self.state()?;
            let observed = crate::conversation_state::Conversation::from_value(&state["conversations"][&item.key]);
            if observed.as_ref().and_then(|c| c.token()).unwrap_or("") != expected_token {
                self.inbound_admissions.remove(&item.inbound_key);
                self.journal.mark_handled(vec![item.inbound_key.clone()], now).await?;
                return Ok(true);
            }
            if patched {
                item.body = candidate_plain.clone();
                item.plain = candidate_plain;
            }
        }
        if item.ev.post_type == "message"
            && item.ev.message_type == "group"
            && cfg.pointer("/slang/enabled") != Some(&json!(false))
        {
            crate::feed_slang(
                &self.slang,
                true,
                cfg,
                &item.key,
                &item.sender,
                &item.body,
            );
        }
        self.maybe_record_crisis(cfg, item);
        if crate::group_mute::active(&self.context, &item.key).is_some() {
            self.inbound_admissions.remove(&item.inbound_key);
            self.journal
                .mark_handled(vec![item.inbound_key.clone()], now)
                .await?;
            return Ok(true);
        }
        let conv = &state["conversations"][&item.key];
        self.evaluate_inbound_wake(cfg, conv, in_turn, item, now)
            .await?;
        Ok(true)
    }

    async fn refresh_recovered(&mut self, cfg: &Value, now: i64) -> Result<(), String> {
        let doc = self.state_doc()?;
        // An unreadable ledger cannot prove that an attached turn ended.
        let Ok(turns) = crate::turn_ledger::read_turns(&self.context) else { return Ok(()) };
        let mut running = HashMap::new();
        if social_state::mode_checked(&self.context) == Ok(crate::config::Mode::Mimic)
            && !doc.paused()
            && turns.iter().any(|turn| turn.reattaching && turn.state.is_open())
        {
            let sessions = crate::harness::store::Store::live_sessions(
                &self.context, doc.session_generations()?,
            )?;
            for turn in turns.iter().filter(|t| t.reattaching && t.state.is_open()) {
                let conv = doc.conversation(&turn.key);
                let token = conv.as_ref().and_then(|c| c.token()).unwrap_or("");
                if !token.is_empty() && social_state::mimic_admitted(cfg, &turn.key)
                    && turn.epochs.contains(&crate::send_outbox::token_epoch(token))
                    && sessions.get(&turn.key) == Some(&turn.session_id) {
                    running.insert(turn.key.clone(), (turn.id.clone(), token.to_string()));
                }
            }
        }
        let ended: Vec<_> = self.recovered.iter().filter(|(key, owned)| running.get(*key) != Some(*owned))
            .map(|(key, owned)| (key.clone(), owned.clone())).collect();
        self.recovered = running;
        for (key, (turn_id, token)) in ended {
            if doc.conversation(&key).and_then(|c| c.token().map(str::to_string)).as_deref() == Some(token.as_str())
                && turns.iter().any(|t| t.id == turn_id && t.state == crate::turn_ledger::State::Completed) {
                self.settle_turn_coverage(cfg, &key, &token, &turn_id, now).await?;
            }
            if let Some(driver) = self.drivers.get_mut(&key) {
                driver.sched.prompt_running = false;
                let events = driver.apply(session::Input::TurnEnd { at_ms: now });
                for event in events.into_iter().filter(|e|e.reason != "turnTimeout") {
                    self.route_driver_event(cfg, &key, event);
                }
            }
        }
        Ok(())
    }

    /// Coverage can only remove work already owned by the base queue, after success.
    async fn settle_turn_coverage(&mut self, cfg: &Value, key: &str, token: &str, turn: &str, now: i64) -> Result<(), String> {
        if self.queued_messages.get(key).is_none_or(Vec::is_empty) { return Ok(()); }
        let (context, cfg, query_key, token, turn) =
            (self.context.clone(), cfg.clone(), key.to_string(), token.to_string(), turn.to_string());
        // Missing evidence (including console restart) preserves the base follow-up.
        let delivered = tokio::task::spawn_blocking(move ||
            crate::qq_tools::wake_delivered_urgent(&context, &cfg, &query_key, &token, &turn)
        ).await.map_err(|e|e.to_string())?.unwrap_or_default();
        let covered: Vec<_> = self.queued_messages.get(key).into_iter().flatten()
            .filter(|(seq, _)| delivered.contains(seq)).cloned().collect();
        if covered.is_empty() { return Ok(()); }
        let covered_keys: std::collections::HashSet<_> = covered.iter().map(|(_, k)| k.clone()).collect();
        self.journal.mark_handled(covered_keys.iter().cloned().collect(), now).await?;
        if let Some(items) = self.awaiting.get_mut(key) { items.retain(|k| !covered_keys.contains(k)); }
        if let Some(items) = self.queued_messages.get_mut(key) { items.retain(|(seq, _)| !delivered.contains(seq)); }
        if let Some(d) = self.drivers.get_mut(key) {
            d.sched.pending.retain(|item| crate::wake::is_timer_reason(&item.reason) || !delivered.contains(&item.seq));
        }
        if self.queued_messages.get(key).is_none_or(|items|items.is_empty()) {
            self.ready.retain(|(k,reason)| k != key || crate::wake::is_timer_reason(reason) || reason == "wakeReminder");
            if let Some(d) = self.drivers.get_mut(key) {
                if d.sched.pending_wake_reason.as_ref().is_some_and(|reason| !crate::wake::is_timer_reason(reason) && reason != "wakeReminder") {
                    d.sched.pending_wake_at = None;
                    d.sched.pending_wake_reason = None;
                }
            }
        }
        for (seq, _) in covered {
            self.record("logs/rbridge-live.jsonl", &json!({"ts":now,"key":key,"seq":seq,"shouldWake":false,"reason":"covered","shadow":false}))?;
        }
        Ok(())
    }

    pub async fn tick(&mut self, nick: &str, self_id: i64) -> Result<(), String> {
        let now = crate::now_ms() as i64;
        let cfg = self.context.load_config().map_err(|e| e.to_string())?;
        let tick_stamp = self.adopt_mode(&cfg, now).await?;
        self.refresh_recovered(&cfg, now).await?;
        self.drain_rollback_pending();
        self.drain_rearm_pending(&cfg);
        let mut state = self.state()?;
        let suspended = social_state::mode_checked(&self.context)
            != Ok(crate::config::Mode::Mimic)
            || state["paused"] == true
            || !crate::config::social_v2_enabled(&cfg);
        #[cfg(test)]
        if let Some(hook) = self.tick_snapshot_hook.take() {
            let (done, finished) = tokio::sync::oneshot::channel();
            let _ = hook.send(done);
            let _ = finished.await;
        }
        let keys: Vec<String> = self.drivers.keys().cloned().collect();
        let mut invalid = Vec::new();
        for key in keys {
            // Never compare a newly published token against tick's earlier snapshot.
            // A second owned rotation can finish before this lock is acquired.
            (state, _) = self.observe_turn_epoch(&key)?;
            let doc = crate::conversation_state::SocialDocument::from_value(state.clone())
                .map_err(|(_, e)| e)?;
            let predicate = if !self.taken(&key) { "notTaken" }
                else if !social_state::mimic_admitted(&cfg, &key) { "notAllowed" }
                else if !doc.has_conversation(key.as_str()) { "missing" }
                else if self.tokens.get(&key).is_some_and(|old| {
                    old.as_str() != doc.conversation(&key).and_then(|c| c.token().map(str::to_string)).unwrap_or_default()
                }) { "tokenChanged" }
                // Only a batch already refused by the claim can survive a suspended tick.
                else if suspended && !self.suspended_claims.contains(&key) { "suspended" }
                else { continue; };
            invalid.push((key, predicate));
        }
        for (key, predicate) in invalid {
            self.invalidate_key(&key, now).await?;
            self.record(
                "logs/rbridge-live.jsonl",
                &json!({"ts":now,"key":key,"reason":"settings-invalidated","predicate":predicate}),
            )?;
        }
        self.drain_stt(&cfg, now).await?;
        state = self.state()?;
        if social_state::mode_checked(&self.context) == Ok(crate::config::Mode::Mimic)
            && state["paused"] != true
            && crate::config::social_v2_enabled(&cfg)
        {
            if let Some(conversations) = state["conversations"].as_object() {
                let throttle_checker =
                    crate::quota_backoff::ThrottleChecker::load(&self.context, &cfg, now);
                let mut new_driver_cfgs: Vec<(String, crate::wake::WakeCfg)> = Vec::new();
                for key in conversations.keys() {
                    if self.taken(key)
                        && social_state::mimic_admitted(&cfg, key)
                        && !self.drivers.contains_key(key)
                    {
                        let init_cfg = Self::wake_cfg_base(
                            &self.context,
                            &cfg,
                            key,
                            throttle_checker.is_throttled(&self.context, &cfg, key, now),
                            #[cfg(test)]
                            self.assert_no_restore_gate_on_neediness,
                        );
                        new_driver_cfgs.push((key.clone(), init_cfg));
                    }
                }
                if !new_driver_cfgs.is_empty() {
                    let mut mem = LazyMemoryStore::new();
                    for (key, mut init_cfg) in new_driver_cfgs {
                        let Some(conv) = conversations.get(&key) else {
                            continue;
                        };
                        Self::populate_group_affinity_with_store(
                            &self.context,
                            &cfg,
                            &mut mem,
                            &key,
                            Some(conv),
                            &mut init_cfg,
                        );
                        let reach_out_eligible = Self::reach_out_eligible_with_lazy_store(
                            &self.context,
                            &cfg,
                            &mut mem,
                            &init_cfg,
                            &key,
                            conv,
                        );
                        let mut created = session::Driver::new(
                            session::scheduler_from_state(init_cfg, conv),
                            crate::text_seed(&key, None),
                        );
                        created.sched.reach_out_eligible = reach_out_eligible;
                        self.drivers.insert(key, created);
                    }
                }
            }
        }
        crate::sync_wake_configs(
            &self.context,
            &cfg,
            &state,
            &mut self.drivers,
            now,
        );
        {
            let ctx_ref = &self.context;
            let throttle_checker = crate::quota_backoff::ThrottleChecker::load(ctx_ref, &cfg, now);
            let has_decision_route = crate::harness::decision::active_route_id(&cfg).is_some();
            struct DriverRefreshPlan {
                key: String,
                next_cfg: crate::wake::WakeCfg,
                need_affinity: bool,
                need_reach_out_cards: bool,
                reach_out_eligible: bool,
            }
            let mut plans = Vec::with_capacity(self.drivers.len());
            // Pass 1: persona/quota reads only, before opening `LazyMemoryStore` (`locks/restore-writers.lock`).
            for (key, d) in self.drivers.iter() {
                let conv = &state["conversations"][key];
                let mut next_cfg = Self::wake_cfg_base(
                    ctx_ref,
                    &cfg,
                    key,
                    throttle_checker.is_throttled(ctx_ref, &cfg, key, now),
                    #[cfg(test)]
                    self.assert_no_restore_gate_on_neediness,
                );
                let is_group = key.starts_with("group:");
                let need_affinity = is_group
                    && (has_decision_route
                        || (next_cfg.proactive_enabled
                            && next_cfg.proactive_neediness > 0
                            && d.sched.proactive_at.is_some_and(|at| at <= now)));
                let need_reach_out_cards = is_group
                    && next_cfg.proactive_enabled
                    && next_cfg.proactive_neediness > 0
                    && !crate::conversation_state::Conversation::from_value(conv)
                        .is_some_and(|c| crate::wake_sm::select_reach_out_target(&c, key).is_some());
                if self.active.contains_key(key) {
                    next_cfg.turn_hard_cap_ms = d.sched.cfg.turn_hard_cap_ms;
                    next_cfg.turn_ceiling_ms = d.sched.cfg.turn_ceiling_ms;
                }
                plans.push(DriverRefreshPlan {
                    key: key.clone(),
                    next_cfg,
                    need_affinity,
                    need_reach_out_cards,
                    reach_out_eligible: true,
                });
            }
            // Pass 2: scoped `LazyMemoryStore` reads only (no cross-store/mode/persona I/O).
            {
                let mut mem = LazyMemoryStore::new();
                for plan in &mut plans {
                    let conv = &state["conversations"][&plan.key];
                    let fallback_score = self
                        .drivers
                        .get(&plan.key)
                        .map_or(her_memory::DEFAULT_AFFINITY_SCORE, |d| d.sched.cfg.group_affinity_score);
                    plan.next_cfg.group_affinity_score = if plan.need_affinity {
                        mem.get_if_exists(ctx_ref, &cfg)
                            .map(|store| {
                                Self::group_affinity_score_with_store(Some(store), &plan.key, Some(conv))
                            })
                            .unwrap_or(fallback_score)
                    } else {
                        fallback_score
                    };
                    if plan.need_reach_out_cards {
                        plan.reach_out_eligible = Self::reach_out_eligible_with_lazy_store(
                            ctx_ref,
                            &cfg,
                            &mut mem,
                            &plan.next_cfg,
                            &plan.key,
                            conv,
                        );
                    }
                }
            }
            // Pass 3: pure in-memory driver updates after `LazyMemoryStore` is dropped.
            for plan in plans {
                let key = &plan.key;
                let Some(d) = self.drivers.get_mut(key) else {
                    continue;
                };
                let conv = &state["conversations"][key];
                // Recovery may restore a consumed lease after this driver was initialized. This is
                // not a tool configuration change, so confirmedAt alone cannot detect it. Local
                // retries/holds already own their deadline and must retain their bounded backoff.
                if !self.active.contains_key(key) && !self.held.contains_key(key)
                    && !self.retries.contains_key(key)
                {
                    if let Some(record) = crate::conversation_state::WakeConfigRecord::from_value(&conv["wakeConfig"]) {
                        wake_sm::sync_driver_deadline(d, &record, now);
                    }
                }
                let next_cfg = plan.next_cfg;
                if d.last_rate_limited.is_some()
                    && (d.sched.cfg.max_wake_per_minute != next_cfg.max_wake_per_minute
                        || d.sched.cfg.max_wake_per_hour != next_cfg.max_wake_per_hour
                        || d.sched.cfg.directed_max_wake_per_minute != next_cfg.directed_max_wake_per_minute
                        || d.sched.cfg.directed_max_wake_per_hour != next_cfg.directed_max_wake_per_hour)
                {
                    d.sched.pending_wake_at = Some(now);
                }
                if d.sched.cfg.proactive_enabled != next_cfg.proactive_enabled
                    || d.sched.cfg.proactive_min_ms != next_cfg.proactive_min_ms
                    || d.sched.cfg.proactive_max_ms != next_cfg.proactive_max_ms
                    || d.sched.cfg.proactive_neediness != next_cfg.proactive_neediness
                    || d.sched.cfg.quota_backoff_throttled != next_cfg.quota_backoff_throttled
                    || (next_cfg.quota_backoff_throttled
                        && (d.sched.cfg.quota_backoff_sleep_multiplier - next_cfg.quota_backoff_sleep_multiplier).abs()
                            > f64::EPSILON)
                {
                    d.sched.proactive_at = None;
                }
                if next_cfg.quota_backoff_throttled
                    && d.sched
                        .pending_wake_reason
                        .as_deref()
                        .is_some_and(crate::wake::is_opportunistic_reason)
                {
                    d.sched.pending_wake_at = None;
                    d.sched.pending_wake_reason = None;
                }
                d.sched.cfg = next_cfg;
                d.sched.reach_out_eligible = plan.reach_out_eligible;
                d.refresh_observed_state(conv, now);
                self.tokens
                    .entry(key.clone())
                    .or_insert_with(|| {
                        crate::conversation_state::Conversation::from_value(conv)
                            .and_then(|c| c.token().map(str::to_string))
                            .unwrap_or_default()
                    });
                d.arm_proactive_now(now);
                d.sched.prompt_running = self.active.contains_key(key) || self.recovered.contains_key(key);
            }
        }
        #[cfg(test)]
        if let Some(finished) = self.collector_finished_hook.take() { let _ = finished.await; }
        #[cfg(test)]
        if let Some(hook) = self.before_collect_ended_hook.take() { hook(); }
        let ended: Vec<String> = self
            .active
            .iter()
            .filter(|(_, a)| a.task.is_finished())
            .map(|(k, _)| k.clone())
            .collect();
        for key in ended {
            // The mode may have changed while this tick was processing ingress. Retire
            // old drivers before consuming a timer or replaying any of their work.
            let mode_res = social_state::mode_stamp(&self.context);
            if let Ok(current) = &mode_res {
                self.adopt_selection(current, now).await?;
            }
            // Observe publication again before releasing the wake or replaying queued work.
            let (state, owned) = self.observe_turn_epoch(&key)?;
            let active = &self.active[&key];
            if owned && active.mode_stamp == self.mode_stamp
                && active.route() == turn_engine::TurnRoute::ExpiredBeforeAdmission
                && active.reason == "timeout" && active.previous["wakeConfig"]["sleepUntil"].is_string()
            {
                // Leave this finished task collectable if the current mode cannot be verified.
                mode_res.as_ref().map_err(|error| error.message().to_string())?;
                // A wake refused at the gate never got to consume its durable timer claim.
                let token = crate::conversation_state::SocialDocument::from_value(state.clone())
                    .ok()
                    .and_then(|doc| doc.conversation(&key))
                    .and_then(|c| c.token().map(str::to_string))
                    .unwrap_or_default();
                social_state::retire_reserved2_deadline(&self.context, &key, &token, active.at, &active.previous)?;
            }
            let active = self.active.remove(&key).unwrap();
            let admitted_token = active.admitted_token();
            let route = active.route();
            let outcome = match active.task.await {
                Ok(ended) => ended,
                Err(error) => return Err(error.to_string()),
            };
            if self.mode_stamp != active.mode_stamp {
                for k in &active.inbound {
                    self.inbound_admissions.remove(k);
                }
                self.journal.mark_handled(active.inbound, now).await?;
                continue;
            }
            println!("[mimic] {key} turn ended: {:?}", outcome.disposition);
            // TurnEngine already wrote the turn-error line and notified the administrator when ending in a model error.
            let model_error = outcome.is_model_error();
            let is_ok = outcome.is_completed();
            let active_at = active.at;
            let mut completed_turn_id = outcome
                .turn_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let unsubmitted = outcome.is_unsubmitted();
            let token_res = social_state::token(&self.context, &key);
            let current_token = token_res
                .as_ref()
                .ok()
                .and_then(|t| t.as_deref())
                .unwrap_or("")
                .to_string();
            let in_scope = mode_res.as_ref().is_ok_and(|current| current.mode == crate::config::Mode::Mimic)
                && social_state::mimic_admitted(&cfg, &key);
            let still_valid = in_scope && current_token == admitted_token;
            let owned_token = current_token == admitted_token
                || active.control.minted_token().as_deref() == Some(current_token.as_str());
            let owned_in_scope = in_scope && owned_token;
            let completed_in_scope = is_ok && owned_in_scope;
            let clean_sleep = outcome.is_observation_sleep();
            if clean_sleep {
                if completed_in_scope {
                    social_state::rearm_observation_sleep(&self.context, &cfg, &key, &current_token, now)?;
                }
                println!("[mimic] observation budget ended; keeping wake config");
            }
            let mut completed_turn_ended_at = None;
            if completed_in_scope {
                if let Ok(turns) = crate::turn_ledger::read_turns(&self.context) {
                    let epoch = crate::send_outbox::token_epoch(&admitted_token);
                    if let Some(turn) = turns.iter().rev().find(|t| t.key == key && t.begun_at >= active.at
                        && t.epochs.contains(&epoch) && t.state == crate::turn_ledger::State::Completed) {
                        if completed_turn_id.is_none() {
                            completed_turn_id = Some(turn.id.clone());
                        }
                        completed_turn_ended_at = turn.ended_at;
                        self.settle_turn_coverage(&cfg, &key, &current_token, &turn.id, now).await?;
                    }
                }
            }
            let held = still_valid && outcome.is_held();
            let deferred = (still_valid
                || ((token_res.is_err() || mode_res.is_err())
                    && social_state::mimic_admitted(&cfg, &key)))
                && outcome.is_deferred();
            if still_valid && !held && !is_ok && !model_error {
                if let Some(message) = outcome.error_message() {
                    let secrets = crate::pipeline::outbound_secrets(&self.context, &cfg);
                    let shown = if crate::pipeline::configured_outbound_violation(&cfg, message, &secrets).is_some() {
                        "（涉及敏感内容，已遮蔽）".to_string()
                    } else {
                        crate::activity::slice(message, 500)
                    };
                    let label = if deferred { "回复已暂缓" } else { "agent 处理出错" };
                    crate::activity::append(&self.context, &format!("{key} {label}：{}", crate::activity::slice(&shown, 80)));
                }
            }
            let expired_before_admission = route == turn_engine::TurnRoute::ExpiredBeforeAdmission
                || matches!(outcome.disposition, turn_engine::TurnDisposition::ExpiredBeforeAdmission);
            let retry = still_valid && !is_ok && unsubmitted && !held && !deferred && !expired_before_admission;
            let is_reminder = active.reason == "wakeReminder";
            let had_inbound = !active.inbound.is_empty();
            let retry_exhausted = retry
                && self.failures.get(&key).copied().unwrap_or(0) + 1 > MAX_WAKE_RETRIES;
            let retire_expired_timeout = active.reason == "timeout"
                && active.previous["wakeConfig"]["sleepUntil"].is_string()
                && (expired_before_admission || retry_exhausted);
            let dropped_unadmitted = (expired_before_admission && !held)
                || retry_exhausted
                || (held && had_inbound);
            let transient_read_drop = (token_res.is_err() || mode_res.is_err())
                    && social_state::mimic_admitted(&cfg, &key)
                && !is_ok
                && unsubmitted;
            let needs_provisional_rearm = !is_reminder
                && !retire_expired_timeout
                && active.previous["wakeConfig"]["sleepRetired"] != true
                && active.previous["wakeConfig"]["infinite"] == false
                && (((still_valid
                    || (owned_in_scope && expired_before_admission))
                    && dropped_unadmitted)
                    || transient_read_drop);
            let transient_read_retry = (mode_res.is_err()
                || (token_res.is_err() && !needs_provisional_rearm))
                    && social_state::mimic_admitted(&cfg, &key)
                && !is_ok
                && unsubmitted
                && !held
                && !deferred
                && had_inbound
                && !expired_before_admission;
            if needs_provisional_rearm {
                let rearm_token = if owned_in_scope {
                    current_token.clone()
                } else {
                    active
                        .control
                        .minted_token()
                        .unwrap_or_else(|| admitted_token.clone())
                };
                self.rearm_pending.insert(
                    key.clone(),
                    (active.at, active.reason.clone(), active.previous.clone(), rearm_token),
                );
            }
            if held || retry || deferred || transient_read_retry {
                let retire_token = (retry_exhausted
                    && active.reason == "timeout"
                    && active.previous["wakeConfig"]["sleepUntil"].is_string())
                .then(|| current_token.clone());
                let store = wake_sm::RuntimeWakeStore::new(&self.context);
                if let Err(error) = self.wake_sm.rollback_or_defer(
                    &store,
                    &key,
                    active.at,
                    &active.previous,
                    retire_token.as_deref(),
                ) {
                    println!("[mimic] {key} turn rollback failed: {error}");
                }
                if held && !had_inbound {
                    self.remember_timeout_deadline(&key, &active.reason, &active.previous);
                    self.held.insert(key.clone(), active.reason.clone());
                }
            }
            if let Err(error) = mode_res {
                if retry || deferred || transient_read_retry {
                    let keys = active.inbound;
                    if !keys.is_empty() {
                        self.awaiting
                            .entry(key.clone())
                            .or_default()
                            .extend(keys.clone());
                        let _ = self
                            .journal
                            .requeue_unsubmitted(keys, now)
                            .await;
                    }
                    if deferred || transient_read_retry {
                        self.remember_timeout_deadline(&key, &active.reason, &active.previous);
                        self.retries.insert(key.clone(), (now + 200, active.reason));
                    }
                } else {
                    for k in &active.inbound {
                        self.inbound_admissions.remove(k);
                    }
                    self.journal.mark_handled(active.inbound, now).await?;
                }
                // Provisional claims remain in rearm_pending until a valid mode is published.
                println!("[mimic] {key} deferring wake scheduling: {}", error.message());
                return Ok(());
            }
            if retry {
                let attempt = {
                    let failures = self.failures.entry(key.clone()).or_default();
                    *failures += 1;
                    *failures
                };
                if attempt <= MAX_WAKE_RETRIES {
                    self.remember_timeout_deadline(&key, &active.reason, &active.previous);
                    self.retries.insert(
                        key.clone(),
                        (now + 5_000 * (1_i64 << (attempt - 1)), active.reason),
                    );
                    let keys = active.inbound;
                    self.awaiting
                        .entry(key.clone())
                        .or_default()
                        .extend(keys.clone());
                    self.journal
                        .requeue_unsubmitted(keys, now)
                        .await?;
                } else {
                    for k in &active.inbound {
                        self.inbound_admissions.remove(k);
                    }
                    self.journal.mark_handled(active.inbound, now).await?;
                }
            } else if deferred || transient_read_retry {
                self.remember_timeout_deadline(&key, &active.reason, &active.previous);
                self.retries.insert(key.clone(), (now + 200, active.reason));
                let keys = active.inbound;
                if !keys.is_empty() {
                    self.awaiting
                        .entry(key.clone())
                        .or_default()
                        .extend(keys.clone());
                    self.journal
                        .requeue_unsubmitted(keys, now)
                        .await?;
                }
            } else {
                for k in &active.inbound {
                    self.inbound_admissions.remove(k);
                }
                self.journal.mark_handled(active.inbound, now).await?;
                if is_ok || (model_error && !held) {
                // Run the wake-reminder check at every turn end, a model error included.
                if is_ok {
                    self.failures.remove(&key);
                }
                if (still_valid || completed_in_scope) && !clean_sleep {
                    let turns = crate::turn_ledger::read_turns(&self.context)?;
                    let started = turns.into_iter().rev()
                        .find(|turn| turn.key == key && turn.begun_at >= active.at
                            && turn.epochs.contains(&crate::send_outbox::token_epoch(&admitted_token)))
                        .and_then(|turn| turn.started_at);
                    let store = wake_sm::RuntimeWakeStore::new(&self.context);
                    let rand = ((now.unsigned_abs() ^ (now.unsigned_abs() >> 17)) % 1_000_000) as f64 / 1_000_000.0;
                    let outcome = wake_sm::complete_turn(
                        &store,
                        &cfg,
                        &key,
                        &current_token,
                        started,
                        crate::parity_clock::now_ms() as i64,
                        rand,
                        false,
                    )?;
                    if outcome.remind {
                        self.ready.push((key.clone(), "wakeReminder".into()));
                    }
                }
            }
            }
            self.drain_rollback_pending();
            self.drain_rearm_pending(&cfg);
            let completed_state = self.state()?;
            let conv = &completed_state["conversations"][&key];
            let conv_throttled =
                crate::quota_backoff::is_conversation_throttled(&self.context, &cfg, &key, now);
            let mut wake_cfg = Self::wake_cfg_base(
                &self.context,
                &cfg,
                &key,
                conv_throttled,
                #[cfg(test)]
                self.assert_no_restore_gate_on_neediness,
            );
            let reach_out_eligible = {
                let mut mem = LazyMemoryStore::new();
                if is_ok && completed_in_scope && !clean_sleep {
                    let interaction_id = completed_turn_id
                        .as_deref()
                        .map(|id| format!("turn:{id}"))
                        .unwrap_or_else(|| {
                            format!(
                                "turn:{active_at}:{}",
                                crate::send_outbox::token_epoch(&admitted_token)
                            )
                        });
                    self.maybe_spawn_check2_affinity_with_store(
                        &cfg,
                        &mut mem,
                        &key,
                        &interaction_id,
                        completed_turn_ended_at,
                        conv,
                        now,
                    );
                }
                Self::populate_group_affinity_with_store(
                    &self.context,
                    &cfg,
                    &mut mem,
                    &key,
                    Some(conv),
                    &mut wake_cfg,
                );
                Self::reach_out_eligible_with_lazy_store(
                    &self.context,
                    &cfg,
                    &mut mem,
                    &wake_cfg,
                    &key,
                    conv,
                )
            };
            if let Some(d) = self.drivers.get_mut(&key) {
                if let Some(record) = crate::conversation_state::WakeConfigRecord::from_value(&conv["wakeConfig"]) {
                    let outcome = wake_sm::sync_driver_wake_config(d, &record, now);
                    if matches!(outcome, wake_sm::WakeSyncOutcome::Unchanged)
                        && !self.held.contains_key(&key)
                        && !self.retries.contains_key(&key)
                    {
                        wake_sm::sync_driver_deadline(d, &record, now);
                    }
                }
                d.sched.reach_out_eligible = reach_out_eligible;
                d.refresh_observed_state(conv, now);
                d.sched.prompt_running = false;
                if held || retry || deferred || transient_read_retry {
                    d.sched.turn_started_at = None;
                    d.sched.pending_wake_key_at = None;
                    d.sched.wake_times.retain(|at| *at != active.at);
                    d.sched.directed_wake_times.retain(|at| *at != active.at);
                    continue;
                }
                // The turn already ended: a cap that passed since the last tick must not cancel it.
                let events: Vec<_> = d.apply(session::Input::TurnEnd { at_ms: now })
                    .into_iter().filter(|e| e.reason != "turnTimeout").collect();
                for e in events {
                    self.route_driver_event(&cfg, &key, e);
                }
            }
        }
        // A finished turn may have forced us to adopt a new revision. Its
        // drivers and pending requests need a fresh state snapshot.
        if self.mode_stamp.as_ref() != Some(&tick_stamp) {
            return Ok(());
        }
        if !self.held.is_empty() {
            let turns = crate::turn_ledger::read_turns(&self.context)?;
            let released: Vec<String> = self
                .held
                .keys()
                .filter(|k| crate::turn_ledger::blocking_turn(&turns, k).is_none())
                .cloned()
                .collect();
            for key in released {
                self.ready
                    .push((key.clone(), self.held.remove(&key).unwrap()));
            }
        }
        let retry_due: Vec<String> = self
            .retries
            .iter()
            .filter(|(_, (at, _))| *at <= now)
            .map(|(k, _)| k.clone())
            .collect();
        for key in retry_due {
            self.ready
                .push((key.clone(), self.retries.remove(&key).unwrap().1));
        }
        // Manual wakes from the console (`POST /api/socialV2/wake`): the pending batch wake is
        // replaced, a busy conversation buffers the reason, and a free one wakes now (rate limits still apply).
        // One request per conversation per tick.
        let requested: Vec<String> = state["conversations"]
            .as_object()
            .map(|c| c.iter().filter(|(_, v)| v["adminWakes"].as_array().is_some_and(|a| !a.is_empty())).map(|(k, _)| k.clone()).collect())
            .unwrap_or_default();
        for key in requested {
            if !self.taken(&key) {
                continue;
            }
            let Some(reason) = social_state::take_admin_wake(&self.context, &key, &tick_stamp)? else {
                println!("[mimic] {key} 本次未领取手动唤醒（模式或令牌代际已变）");
                continue;
            };
            if suspended || !social_state::mimic_admitted(&cfg, &key) || !self.drivers.contains_key(&key) {
                println!("[mimic] {key} 手动唤醒未执行：当前不允许唤醒（{reason}）");
                continue;
            }
            let running = self.active.contains_key(&key) || self.recovered.contains_key(&key);
            let d = self.drivers.get_mut(&key).expect("checked above");
            d.sched.pending_wake_at = None;
            d.sched.pending_wake_reason = None;
            d.sched.prompt_running = running;
            if let crate::wake::Outcome::Armed = d.sched.schedule_wake(&reason, now) {
                d.sched.pending_wake_at = Some(now);
            }
            println!("[mimic] 收到后台操作指令，主动唤醒会话 {key}，原因说明：{reason}");
        }
        self.drain_decision_outcomes(&cfg, now).await?;
        if !suspended {
            self.pump_timers(&cfg, now);
        }
        self.sync_schedule(&cfg, suspended, now);
        if suspended {
            self.ready.retain(|(key, _)| self.suspended_claims.contains(key));
            return Ok(());
        }
        if !self.ready.is_empty() {
            let current = social_state::mode_stamp(&self.context)?;
            self.adopt_selection(&current, now).await?;
        }
        for (key, reason) in std::mem::take(&mut self.ready) {
            if self.stt_holds.contains_key(&key)
                || self.stt_deferred.iter().any(|(item, ..)| item.key == key)
            {
                self.ready.push((key, reason));
                continue;
            }
            if self.active.contains_key(&key) || self.recovered.contains_key(&key) {
                if reason == "wakeReminder" {
                    self.ready.push((key, reason));
                } else if let Some(d) = self.drivers.get_mut(&key) {
                    if reason == "timeout" {
                        self.timeout_deadlines.remove(&key);
                    }
                    d.sched.prompt_running = true;
                    d.sched.schedule_wake(&reason, now);
                }
                continue;
            }
            self.suspended_claims.remove(&key);
            if !self.taken(&key) || !social_state::mimic_admitted(&cfg, &key) {
                self.timeout_deadlines.remove(&key);
                continue;
            }
            if crate::group_mute::active(&self.context, &key).is_some() {
                // #46: no wake while muted; its messages stay unread for the first wake after the mute.
                println!("{key} [mimic] 该群当前依然处在管理员禁言期间之内，所以这次唤醒调度已自动跳过（触发原因为 {reason}）");
                self.timeout_deadlines.remove(&key);
                continue;
            }
            if crate::wake::is_opportunistic_reason(&reason)
                && crate::quota_backoff::is_conversation_throttled(&self.context, &cfg, &key, now)
            {
                if reason == "timeout" {
                    if let Some(d) = self.drivers.get_mut(&key) {
                        d.sched.sleep_at = Some(now + 30_000);
                    }
                } else if reason == "replyCheck" {
                    if let Some(d) = self.drivers.get_mut(&key) {
                        d.sched.reply_check_at = Some(now + 30_000);
                    }
                }
                self.record(
                    "logs/rbridge-live.jsonl",
                    &json!({"ts":now,"key":key,"shouldWake":false,"reason":"quota-backoff","skippedReason":reason,"shadow":false}),
                )?;
                continue;
            }
            let expected_sleep = (reason == "timeout")
                .then(|| {
                    self.timeout_deadlines.get(&key).cloned().or_else(|| {
                        self.drivers
                            .get(&key)
                            .filter(|d| !d.sched.wc.infinite)
                            .and_then(|d| d.sched.wc.sleep_until.clone())
                    })
                })
                .flatten();
            let mut keys = Vec::new();
            let mut claimed = None;
            if reason != "wakeReminder" {
                let queued_keys = self.awaiting.get(&key).cloned().unwrap_or_default();
                let mut valid_keys = Vec::with_capacity(queued_keys.len());
                let mut stale_keys = Vec::new();
                let mut deferred_adm: Option<String> = None;
                let missing_adm: Vec<String> = queued_keys
                    .iter()
                    .filter(|k| !self.inbound_admissions.contains_key(*k))
                    .cloned()
                    .collect();
                if !missing_adm.is_empty() {
                    match self.journal.admissions_for_keys(missing_adm).await {
                        Ok(rows) => {
                            for (ek, recv_ms, maybe_adm) in rows {
                                if let Some(adm) = maybe_adm {
                                    self.inbound_admissions.insert(ek, (recv_ms, adm));
                                }
                            }
                        }
                        Err(why) => deferred_adm = Some(why),
                    }
                }
                if deferred_adm.is_none() {
                    for k in &queued_keys {
                        if let Some((recv_ms, adm)) = self.inbound_admissions.get(k) {
                            match social_state::validate_admission_now(&self.context, &key, Some(adm), *recv_ms) {
                                social_state::AdmissionVerdict::Valid
                                | social_state::AdmissionVerdict::LegacyAllowed => valid_keys.push(k.clone()),
                                social_state::AdmissionVerdict::Mismatch(_) => stale_keys.push(k.clone()),
                                social_state::AdmissionVerdict::Defer(why) => {
                                    deferred_adm = Some(why);
                                    break;
                                }
                            }
                        } else {
                            valid_keys.push(k.clone());
                        }
                    }
                }
                if let Some(why) = deferred_adm {
                    println!("[mimic] {key} deferring wake admission check: {why}");
                    self.retries.insert(key, (now + 200, reason));
                    continue;
                }
                if !stale_keys.is_empty() {
                    for k in &stale_keys {
                        self.inbound_admissions.remove(k);
                    }
                    self.journal.mark_handled(stale_keys, now).await?;
                    if valid_keys.is_empty() {
                        self.awaiting.remove(&key);
                        self.invalidate_key(&key, now).await?;
                        self.record("logs/rbridge-live.jsonl", &json!({"ts":now,"key":key,"reason":"admission-stale"}))?;
                        continue;
                    }
                    self.awaiting.insert(key.clone(), valid_keys);
                }
            }
            // Keep the wake and its original admission until the locked check
            // succeeds. The ledger repeats that check after asynchronous work.
            let pending_rollback_drain = {
                let Ok(_access) = social_state::access_admission(&self.context, &key) else {
                    self.retries.insert(key, (now + 200, reason));
                    continue;
                };
                let wake_store = wake_sm::RuntimeWakeStore::new(&self.context);
                self.wake_sm.drain_for_key(&wake_store, &key).and_then(|()| {
                    if self.tokens.get(&key).is_some_and(String::is_empty) {
                        let token = social_state::ensure_or_rotate(&self.context, &key, false)?;
                        self.tokens.insert(key.clone(), token);
                    }
                    Ok(())
                })
            };
            let prepared = async {
                pending_rollback_drain?;
                if reason != "wakeReminder" {
                    keys = self.awaiting.get(&key).cloned().unwrap_or_default();
                    self.journal.mark_processing(keys.clone(), now).await?;
                    self.awaiting.remove(&key);
                }
                // The token the queued work was seen under: a wake never takes a token minted after it
                // was queued (revoke and re-grant while it waited).
                let expected = self.tokens.get(&key).filter(|t| !t.is_empty()).cloned();
                let (previous, dispatch_token) = if reason == "wakeReminder" {
                    let conv_typed = self.state_doc()?.conversation(&key);
                    let token = conv_typed
                        .as_ref()
                        .and_then(|c| c.token())
                        .unwrap_or("")
                        .to_string();
                    let conv = conv_typed
                        .map(|c| c.to_value())
                        .unwrap_or(Value::Null);
                    if expected.as_ref().is_some_and(|t| *t != token) {
                        return Err(STALE_WAKE.to_string());
                    }
                    if self.mode_stamp.as_ref() != Some(&social_state::mode_stamp(&self.context)?) {
                        return Err(social_state::WAKE_SUSPENDED.to_string());
                    }
                    (conv, token)
                } else {
                    crate::turn_recovery::retire_pending_startup_timeout(&self.context, &key)?;
                    let stamp = self.mode_stamp.as_ref().ok_or(social_state::WAKE_SUSPENDED)?;
                    let store = wake_sm::RuntimeWakeStore::for_mode(&self.context, stamp);
                    let claim = if reason == "timeout" {
                        wake_sm::claim_wake_for_deadline(
                            &store,
                            &key,
                            &reason,
                            now,
                            expected.as_deref(),
                            expected_sleep.as_deref(),
                        )?
                    } else {
                        wake_sm::claim_wake(
                            &store,
                            &key,
                            &reason,
                            now,
                            expected.as_deref(),
                        )?
                    };
                    claimed = Some(claim.clone());
                    claim
                };
                let _ = crate::parse_target(&key, &cfg).map_err(|e| e.to_string())?;
                self.record("logs/rbridge-live-wakes.jsonl", &json!({"ts":now,"key":key,"reason":reason,"shadow":false}))?;
                Ok::<_, String>((previous, dispatch_token))
            }.await;
            let (previous, dispatch_token) = match prepared {
                Ok(prepared) => {
                    self.timeout_deadlines.remove(&key);
                    prepared
                }
                Err(error) if error == STALE_WAKE || error == social_state::WAKE_ACCESS_REFUSED => {
                    // Authority changed while the wake was queued. Settle its ingress without a retry.
                    self.invalidate_key(&key, now).await?;
                    self.journal.mark_handled(keys, now).await?;
                    let reason = if error == STALE_WAKE { "token-invalidated" } else { "settings-invalidated" };
                    self.record("logs/rbridge-live.jsonl", &json!({"ts":now,"key":key,"reason":reason}))?;
                    continue;
                }
                Err(error) if error == social_state::WAKE_PROACTIVE_SKIPPED => {
                    if !keys.is_empty() {
                        self.awaiting.insert(key.clone(), keys.clone());
                        if let Err(error) = self.journal.requeue_unsubmitted(keys, now).await {
                            println!("[mimic] {key} proactive-skip journal rollback failed: {error}");
                        }
                    }
                    if let Some(d) = self.drivers.get_mut(&key) {
                        d.sched.prompt_running = false;
                        d.sched.turn_started_at = None;
                        d.sched.pending_wake_key_at = None;
                        d.sched.reach_out_eligible = false;
                        d.sched.proactive_at = None;
                        if d.sched.wake_times.last().is_some_and(|at| now - *at < 60_000) {
                            d.sched.wake_times.pop();
                        }
                    }
                    self.record("logs/rbridge-live.jsonl", &json!({"ts":now,"key":key,"reason":"proactive-skipped"}))?;
                    continue;
                }
                Err(error) if error == social_state::WAKE_TIMEOUT_STALE => {
                    self.timeout_deadlines.remove(&key);
                    self.suspended_claims.remove(&key);
                    if !keys.is_empty() {
                        self.awaiting.insert(key.clone(), keys.clone());
                        if let Err(error) = self.journal.requeue_unsubmitted(keys, now).await {
                            println!("[mimic] {key} stale timeout journal rollback failed: {error}");
                        }
                    }
                    if let Some(d) = self.drivers.get_mut(&key) {
                        d.sched.prompt_running = false;
                        d.sched.turn_started_at = None;
                        d.sched.pending_wake_key_at = None;
                        d.sched.wake_times.retain(|at| *at != now);
                        d.sched.directed_wake_times.retain(|at| *at != now);
                        d.sched.wc.sleep_until = None;
                        d.sched.sleep_at = None;
                        if d.sched.pending_wake_reason.as_deref() == Some("timeout") {
                            d.sched.pending_wake_at = None;
                            d.sched.pending_wake_reason = None;
                        }
                    }
                    if let Ok(fresh_state) = self.state() {
                        let conv = &fresh_state["conversations"][&key];
                        if let Some(d) = self.drivers.get_mut(&key) {
                            if let Some(record) = crate::conversation_state::WakeConfigRecord::from_value(&conv["wakeConfig"]) {
                                let outcome = wake_sm::sync_driver_wake_config(d, &record, now);
                                if matches!(outcome, wake_sm::WakeSyncOutcome::Unchanged) {
                                    wake_sm::sync_driver_deadline(d, &record, now);
                                }
                            }
                            d.refresh_observed_state(conv, now);
                        }
                    } else if let Some(d) = self.drivers.get_mut(&key) {
                        d.adopted_wake = None;
                    }
                    self.record("logs/rbridge-live.jsonl", &json!({"ts":now,"key":key,"reason":"timeout-stale"}))?;
                    continue;
                }
                Err(error) => {
                    println!("[mimic] {key} dispatch preparation failed: {error}");
                    let prep_retry_exhausted = error != social_state::WAKE_SUSPENDED
                        && self.failures.get(&key).copied().unwrap_or(0) + 1 > MAX_WAKE_RETRIES;
                    if let Some((previous, dispatch_token)) = claimed.as_ref() {
                        let retire_token = (prep_retry_exhausted
                            && reason == "timeout"
                            && previous["wakeConfig"]["sleepUntil"].is_string())
                        .then(|| dispatch_token.clone());
                        let wake_store = wake_sm::RuntimeWakeStore::new(&self.context);
                        if let Err(error) = self.wake_sm.rollback_or_defer(
                            &wake_store,
                            &key,
                            now,
                            previous,
                            retire_token.as_deref(),
                        ) {
                            println!("[mimic] {key} dispatch rollback failed: {error}");
                        }
                    }
                    // A failed journal transition may have left the original entry in place.
                    if !keys.is_empty() { self.awaiting.insert(key.clone(), keys.clone()); }
                    if let Err(error) = self.journal.requeue_unsubmitted(keys, now).await {
                        println!("[mimic] {key} dispatch journal rollback failed: {error}");
                    }
                    if let Some(d) = self.drivers.get_mut(&key) {
                        d.sched.prompt_running = false;
                        d.sched.turn_started_at = None;
                        d.sched.pending_wake_key_at = None;
                        d.sched.wake_times.retain(|at| *at != now);
                        d.sched.directed_wake_times.retain(|at| *at != now);
                    }
                    if error == social_state::WAKE_SUSPENDED {
                        self.suspended_claims.insert(key.clone());
                        self.ready.push((key, reason));
                        continue;
                    }
                    let count = {
                        let failures = self.failures.entry(key.clone()).or_default();
                        *failures += 1;
                        *failures
                    };
                    if count <= MAX_WAKE_RETRIES {
                        self.retries.insert(key, (now + 5_000 * (1_i64 << (count - 1)), reason));
                    } else {
                        self.timeout_deadlines.remove(&key);
                        if let Some((previous, dispatch_token)) = claimed.as_ref() {
                            let retire_timeout = (reason == "timeout"
                                && previous["wakeConfig"]["sleepUntil"].is_string())
                                || previous["wakeConfig"]["sleepRetired"] == true;
                            if !retire_timeout && previous["wakeConfig"]["infinite"] == false {
                                self.rearm_pending.insert(key, (now, reason, previous.clone(), dispatch_token.clone()));
                                self.drain_rearm_pending(&cfg);
                            }
                        } else if reason == "timeout" {
                            // Preflight never claimed the deadline: clear retry count and cached
                            // sleep state so the next Hub::tick re-adopts any persisted sleepUntil.
                            self.failures.remove(&key);
                            if let Some(d) = self.drivers.get_mut(&key) {
                                d.sched.wc.sleep_until = None;
                                d.sched.sleep_at = None;
                            }
                        }
                    }
                    continue;
                }
            };
            // Reminders do not consume awaiting messages or grant a wake snapshot.
            if reason != "wakeReminder" { self.queued_messages.remove(&key); }
            let (context, cfg2, key2, reason2, keys2) =
                (self.context.clone(), cfg.clone(), key.clone(), reason.clone(), keys.clone());
            println!("[her] 定时唤醒 {key}（{reason}）：执行 live 回合");
            let hard_cap_ms = crate::wake::turn_budget(&cfg).hard_cap_ms;
            let d = self.drivers.get_mut(&key).unwrap();
            d.sched.prompt_running = true;
            d.sched.cfg.turn_hard_cap_ms = hard_cap_ms;
            d.sched.cfg.turn_ceiling_ms = crate::wake::turn_ceiling_ms(&cfg);
            d.sched.turn_started_at = Some(now);
            d.sched.pending_wake_key_at = None;
            if reason != "wakeReminder" {
                d.sched.wc.sleep_until = None;
                d.sched.sleep_at = None;
            }
            let token = dispatch_token.clone();
            let wake_claim = json!({"wakeConfig":previous["wakeConfig"],"lastWakeReason":previous["lastWakeReason"]});
            let control = turn_engine::TurnControl::default_harness();
            if reason != "wakeReminder" {
                if let Some(inbox) = self.wake_visuals.remove(&key) {
                    control.receive_wake_visuals(inbox);
                }
            }
            let control_shared = control.clone();
            let retries_remaining = self.failures.get(&key).copied().unwrap_or_default() < MAX_WAKE_RETRIES;
            let self_identity = (nick.to_string(), self_id.to_string());
            let mut turn_admission = None;
            let mut stale_admission: Option<String> = None;
            let mut defer_admission: Option<String> = None;
            let missing_dispatch_adm: Vec<String> = keys2
                .iter()
                .filter(|k| !self.inbound_admissions.contains_key(*k))
                .cloned()
                .collect();
            if !missing_dispatch_adm.is_empty() {
                match self.journal.admissions_for_keys(missing_dispatch_adm).await {
                    Ok(rows) => {
                        for (ek, recv_ms, maybe_adm) in rows {
                            if let Some(adm) = maybe_adm {
                                self.inbound_admissions.insert(ek, (recv_ms, adm));
                            }
                        }
                    }
                    Err(why) => defer_admission = Some(why),
                }
            }
            if defer_admission.is_none() {
                for k in &keys2 {
                    if let Some((recv_ms, adm)) = self.inbound_admissions.get(k) {
                        match social_state::validate_admission_now(&self.context, &key2, Some(adm), *recv_ms) {
                            social_state::AdmissionVerdict::Valid
                            | social_state::AdmissionVerdict::LegacyAllowed => {
                                if turn_admission.is_none() {
                                    turn_admission = Some(adm.clone());
                                }
                            }
                            social_state::AdmissionVerdict::Mismatch(why) => {
                                stale_admission = Some(why.to_string());
                                break;
                            }
                            social_state::AdmissionVerdict::Defer(why) => {
                                defer_admission = Some(why);
                                break;
                            }
                        }
                    }
                }
            }
            // The wake presents the batch together. Every original must
            // carry the same learning revision to grant lasting writes.
            if let Some(admission) = turn_admission.as_mut() {
                let revision = admission.learning_revision;
                if keys2.iter().any(|key| {
                    self.inbound_admissions.get(key)
                        .and_then(|(_, original)| original.learning_revision) != revision
                }) {
                    admission.learning_revision = None;
                }
            }
            #[cfg(test)]
            let cap_clock = self.cap_clock.clone();
            let task = tokio::spawn(async move {
                if let Some(why) = defer_admission {
                    return turn_engine::TurnOutcome {
                        disposition: turn_engine::TurnDisposition::Failed {
                            attribution: turn_engine::FailureAttribution::AdmissionDeferred(why),
                            unsubmitted: true,
                            owner_interaction_closed: false,
                        },
                        adapter: "harness",
                        turn_id: None,
                        admitted_token: None,
                        end_kind: None,
                    };
                }
                if let Some(why) = stale_admission {
                    return turn_engine::TurnOutcome::cancelled("harness", None, None, why);
                }
                match turn_engine::TurnEngine::new(&context, &cfg2, true) {
                    Err(error) => turn_engine::TurnOutcome {
                        disposition: turn_engine::TurnDisposition::Failed {
                            attribution: turn_engine::FailureAttribution::BridgeFailure { message: error },
                            unsubmitted: true,
                            owner_interaction_closed: false,
                        },
                        adapter: "harness",
                        turn_id: None,
                        admitted_token: None,
                        end_kind: None,
                    },
                    Ok(engine) => {
                        #[cfg(test)]
                        let engine = engine.with_cap_clock(cap_clock);
                        let request = turn_engine::TurnRequest {
                            key: key2,
                            reason: reason2.clone(),
                            inbound: keys2,
                            prompt_refs: Vec::new(),
                            cfg: cfg2,
                            control: control_shared,
                            payload: turn_engine::TurnPayload::Reserved2 {
                                harness_prompt: String::new(),
                                self_identity: Some(self_identity),
                                dispatch_token: Some(dispatch_token),
                                dispatch_deadline: Some(now.saturating_add(hard_cap_ms)),
                                dispatch_wake: (reason2 != "wakeReminder").then_some((now, wake_claim)),
                                retries_remaining: Some(retries_remaining),
                            },
                        };
                        engine.run_admitted(request, turn_admission).await
                    }
                }
            });
            self.active.insert(
                key,
                Active {
                    task,
                    inbound: keys,
                    reason,
                    previous,
                    at: now,
                    token,
                    mode_stamp: self.mode_stamp.clone(),
                    control,
                },
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{console, conversation_state};

    async fn queued_hub(label: &str) -> (std::path::PathBuf, Hub) {
        let root = crate::install_root::development_root(std::env::temp_dir().join(format!("her-{label}-{}", crate::turn_ledger::mint_id(""))));
        for dir in ["config", "data/logs", "resources", "user/dsh"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("config/config.json"), json!({"consoleToken":"synthetic-review-token","allow":{"groups":[420042,420043]},"socialV2":{"proactive":{"enabled":false},"wake":{"maxWakePerMinute":30,"maxWakePerHour":100}}}).to_string()).unwrap();
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        std::fs::write(root.join("dependencies.json"), r#"{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#).unwrap();
        let mut state = json!({"conversations":{}});
        for key in ["group:420042", "group:420043"] {
            state["conversations"][key] = json!({"agentToken":"test-token","bootstrapSent":true,"unread":[{"seq":1}],"wakeConfig":{"mode":"diving","infinite":true,"confirmedAt":1,"triggers":{"atMention":true}}});
        }
        std::fs::write(root.join("data/social-v2.json"), state.to_string()).unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        let journal = inbound::SharedJournal::new(inbound::Journal::open(&context).unwrap());
        let mut hub = Hub::new(&context, journal, vec!["group:420042".into(), "group:420043".into()]);
        hub.tick("bot", 9001).await.unwrap();
        for key in ["group:420042", "group:420043"] {
            let event = format!("{key}|message:1");
            hub.journal.record_received(event.clone(), key.into(), "{}".into(), 1).await.unwrap();
            hub.awaiting.insert(key.into(), vec![event]);
            hub.ready.push((key.into(), "atMention".into()));
        }
        (root, hub)
    }


    #[tokio::test]
    async fn verbatim_clear_during_an_inbound_quote_resolution_retires_the_inflight_admission() {
        use crate::harness::store::verbatim::read::Reader;
        use crate::onebot::{MemoryOneBot, MemoryReply, OneBot};
        let key = "group:420042";
        let (root, mut hub) = queued_hub("verbatim-inflight").await;
        let mem = MemoryOneBot::new();
        let context = hub.context.clone();
        mem.set_hook(move |action, _| {
            if action != "get_msg" {
                return None;
            }
            let (status, body) = console::admin_request(
                &context,
                "POST",
                "/api/session/clear-history",
                Some(&json!({"key":key,"confirm":true})),
            );
            assert_eq!(status, 200, "{body}");
            Some(MemoryReply::Ok(json!({
                "group_id":420042,"sender":{"user_id":42},
                "message":[{"type":"text","data":{"text":"archived"}}]
            })))
        });
        hub.lookups = Some(chat::Lookups::new(
            &hub.context,
            OneBot::in_memory(mem.clone()),
        ));
        let frame = json!({"post_type":"message","message_type":"group","group_id":420042,
            "user_id":1001,"message_id":7,
            "message":[{"type":"reply","data":{"id":"8"}},{"type":"text","data":{"text":"pending"}}]});
        let raw = frame.to_string();
        let ev: crate::Event = serde_json::from_value(frame).unwrap();
        hub.handle(&ev, &raw, false, 9001, "bot", &HashMap::new())
            .await
            .unwrap();
        let rows = Reader::open(&hub.context, key, &json!({}))
            .unwrap()
            .range(1, 9, 20)
            .unwrap()
            .messages;
        let social = conversation_state::read_document(&hub.context).unwrap();
        drop(hub);
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(mem.count("get_msg"), 1);
        assert!(
            rows.is_empty(),
            "a pre-clear message was re-admitted after quote resolution"
        );
        assert!(!social.to_string().contains("pending"));
    }

    #[tokio::test]
    async fn verbatim_mimic_replay_keeps_event_time_and_masks_before_preview_clipping() {
        use crate::harness::store::verbatim::read::Reader;
        let (root, mut hub) = queued_hub("verbatim-mimic").await;
        let key = "group:420042";
        let body = format!("{} synthetic-review-token。lastword", "甲".repeat(3993));
        let frame = json!({"post_type":"message","message_type":"group","group_id":420042,"user_id":1001,
            "time":42,"admission_key":"forged","message":[{"type":"text","data":{"text":body}}]});
        let raw = frame.to_string();
        let mut ev: crate::Event = serde_json::from_value(frame).unwrap();
        assert!(ev.admission_key.is_none());
        for _ in 0..2 {
            ev.admission_key = Some(inbound::event_key(key, "message", None, &raw));
            for replayed in [false, true] {
                hub.handle(&ev, &raw, replayed, 9001, "bot", &HashMap::new())
                    .await
                    .unwrap();
            }
        }
        let rows = Reader::open(&hub.context, key, &json!({}))
            .unwrap()
            .range(1, 4, 20)
            .unwrap()
            .messages;
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0].at_ms, 42_000,
            "history takes its timestamp from the received message"
        );
        assert_eq!([rows[0].seq, rows[1].seq], [2, 3]);
        for row in rows {
            assert!(row.text.ends_with("lastword") && !row.text.contains("synthe"));
        }
        drop(hub);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn schedule_due_reminder_is_claimed_once_after_restart_and_paused_reminders_wait() {
        use crate::schedule::{Creator, NewItem, Repeat, ScheduleStore};
        let (root, mut hub) = queued_hub("schedule-reminder").await;
        let cfg = hub.context.load_config().unwrap();
        let store = ScheduleStore::new(&hub.context);
        let now = crate::now_ms() as i64;
        let at = now + 60_000;
        let every = store
            .create(NewItem { creator: Creator::Owner, conversation: "group:420042".into(), text: "喝水".into(), at, repeat: Repeat::Every { minutes: 60 }, target_user_id: None, target_name: None }, now)
            .unwrap();
        let paused = store
            .create(NewItem { creator: Creator::Owner, conversation: "group:420043".into(), text: "开会".into(), at, repeat: Repeat::Once, target_user_id: None, target_name: None }, now)
            .unwrap();
        store.set_item_paused(&paused.id, true).unwrap();
        hub.ready.clear();

        // The hub keeps no reminder state: a later clock over the same store file is the restart.
        let later = now + 3 * 86_400_000;
        hub.sync_schedule(&cfg, false, later);
        assert_eq!(hub.ready, vec![("group:420042".to_string(), format!("reminder:{}", every.id))]);
        hub.ready.clear();
        hub.sync_schedule(&cfg, false, later + 1_000);
        assert!(hub.ready.is_empty(), "a claimed repeat is not claimed again");
        let stored = store.item(&every.id).unwrap().unwrap();
        assert!(stored.next_at > later, "a missed repeat jumps to the next slot after now");
        assert!(stored.last_result.unwrap().late);

        store.run_now(&paused.id).unwrap();
        hub.sync_schedule(&cfg, false, later + 2_000);
        assert_eq!(hub.ready, vec![("group:420043".to_string(), format!("reminder:{}", paused.id))]);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn schedule_publishes_her_timers_and_applies_console_cancels() {
        use crate::schedule::{ScheduleStore, TimerKind};
        let (root, mut hub) = queued_hub("schedule-timers").await;
        let cfg = hub.context.load_config().unwrap();
        let key = "group:420042";
        let now = crate::now_ms() as i64;
        hub.ready.clear();
        hub.drivers.get_mut(key).unwrap().sched.reply_check_at = Some(now + 600_000);

        let lists_reply_check = |root: &std::path::Path| {
            let published: Value = serde_json::from_slice(&std::fs::read(root.join("data/schedule-timers.json")).unwrap()).unwrap();
            published["timers"].as_array().unwrap().iter().any(|timer| timer["conversation"] == key && timer["kind"] == "replyCheck")
        };
        hub.sync_schedule(&cfg, false, now);
        assert!(lists_reply_check(&root), "her reply check is published");

        ScheduleStore::new(&hub.context).request_timer_cancel(key, TimerKind::ReplyCheck, now + 600_000, now).unwrap();
        hub.pump_timers(&cfg, now);
        hub.sync_schedule(&cfg, false, now);
        assert_eq!(hub.drivers[key].sched.reply_check_at, None, "the console cancel clears the timer");
        assert!(!lists_reply_check(&root), "the snapshot no longer lists the cancelled timer");
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn schedule_cancel_applies_before_timers_fire_and_only_to_the_timer_seen() {
        use crate::schedule::{ScheduleStore, TimerKind};
        let (root, mut hub) = queued_hub("schedule-cancel-order").await;
        let cfg = hub.context.load_config().unwrap();
        let key = "group:420042";
        let now = crate::now_ms() as i64;
        let store = ScheduleStore::new(&hub.context);
        hub.ready.clear();
        {
            let d = hub.drivers.get_mut(key).unwrap();
            d.sched.pending_wake_at = None;
            d.sched.pending_wake_key_at = None;
            d.sched.prompt_running = false;
            d.sched.prompt_queued = false;
            d.sched.reply_check_at = Some(now - 1_000);
        }
        // Publish what the owner sees (suspended: nothing is claimed), then cancel that due timer.
        hub.sync_schedule(&cfg, true, now - 2_000);
        store.request_timer_cancel(key, TimerKind::ReplyCheck, now - 1_000, now - 1_500).unwrap();
        hub.pump_timers(&cfg, now);
        assert_eq!(hub.drivers[key].sched.reply_check_at, None);
        assert!(!hub.ready.iter().any(|(k, r)| k == key && r == "replyCheck"), "a cancelled reply check never fires: {:?}", hub.ready);

        // A cancel names the timer the owner saw: a timer re-armed since is left alone.
        hub.drivers.get_mut(key).unwrap().sched.reply_check_at = Some(now + 600_000);
        hub.sync_schedule(&cfg, true, now);
        store.request_timer_cancel(key, TimerKind::ReplyCheck, now + 600_000, now).unwrap();
        hub.drivers.get_mut(key).unwrap().sched.reply_check_at = Some(now + 900_000);
        hub.pump_timers(&cfg, now);
        assert_eq!(hub.drivers[key].sched.reply_check_at, Some(now + 900_000));

        // Reach-out: the cancelled chance is skipped and the next one is armed from it, never sooner.
        let chance = now + 600_000;
        {
            let d = hub.drivers.get_mut(key).unwrap();
            d.sched.cfg.proactive_enabled = true;
            d.sched.proactive_at = Some(chance);
        }
        hub.sync_schedule(&cfg, true, now + 1);
        store.request_timer_cancel(key, TimerKind::ReachOut, chance, now + 1).unwrap();
        hub.pump_timers(&cfg, now + 1);
        let next = hub.drivers[key].sched.proactive_at.expect("the next chance is armed");
        assert!(next > chance, "the next chance comes after the cancelled one: {next} <= {chance}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn schedule_cancels_that_cannot_be_read_defer_due_timers_until_they_can() {
        use crate::schedule::{ScheduleStore, TimerKind};
        let (root, mut hub) = queued_hub("schedule-cancel-unreadable").await;
        let cfg = hub.context.load_config().unwrap();
        let key = "group:420042";
        let now = crate::now_ms() as i64;
        let store = ScheduleStore::new(&hub.context);
        hub.ready.clear();
        {
            let d = hub.drivers.get_mut(key).unwrap();
            d.sched.pending_wake_at = None;
            d.sched.pending_wake_key_at = None;
            d.sched.prompt_running = false;
            d.sched.prompt_queued = false;
            d.sched.reply_check_at = Some(now - 1_000);
        }
        // The owner cancels the due reply check; the cancel is persisted.
        hub.sync_schedule(&cfg, true, now - 2_000);
        store.request_timer_cancel(key, TimerKind::ReplyCheck, now - 1_000, now - 1_500).unwrap();
        let persisted = std::fs::read(root.join("data/schedule.json")).unwrap();

        // The store becomes unreadable: the cancel cannot be taken, so the due timer waits instead of firing.
        std::fs::write(root.join("data/schedule.json"), "not json").unwrap();
        hub.pump_timers(&cfg, now);
        assert!(!hub.ready.iter().any(|(k, r)| k == key && r == "replyCheck"), "an unreadable cancel must not let the timer fire: {:?}", hub.ready);
        assert_eq!(hub.drivers[key].sched.reply_check_at, Some(now - 1_000), "the due timer is kept for a later tick");

        // The store reads again with the cancel in it: the next tick applies it, and the timer never fires.
        std::fs::write(root.join("data/schedule.json"), &persisted).unwrap();
        hub.pump_timers(&cfg, now);
        assert_eq!(hub.drivers[key].sched.reply_check_at, None, "the cancel is applied on the first readable tick");
        assert!(!hub.ready.iter().any(|(k, r)| k == key && r == "replyCheck"), "a cancelled reply check never fires: {:?}", hub.ready);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn schedule_reach_out_cancel_that_cannot_be_read_defers_the_due_chance_until_it_can() {
        use crate::schedule::{ScheduleStore, TimerKind};
        let (root, mut hub) = queued_hub("schedule-reachout-unreadable").await;
        let cfg = hub.context.load_config().unwrap();
        let key = "group:420042";
        let now = crate::now_ms() as i64;
        let store = ScheduleStore::new(&hub.context);
        hub.ready.clear();
        let due = now - 1_000;
        {
            let d = hub.drivers.get_mut(key).unwrap();
            d.sched.cfg.proactive_enabled = true;
            d.sched.pending_wake_at = None;
            d.sched.pending_wake_key_at = None;
            d.sched.prompt_running = false;
            d.sched.prompt_queued = false;
            d.sched.proactive_at = Some(due);
        }
        // The owner skips the due reach-out chance; the cancel is persisted.
        hub.sync_schedule(&cfg, true, now - 2_000);
        store.request_timer_cancel(key, TimerKind::ReachOut, due, now - 1_500).unwrap();
        let persisted = std::fs::read(root.join("data/schedule.json")).unwrap();

        // Unreadable store: the chance is kept as it was, and nothing is announced for it.
        std::fs::write(root.join("data/schedule.json"), "not json").unwrap();
        hub.pump_timers(&cfg, now);
        assert_eq!(hub.drivers[key].sched.proactive_at, Some(due), "the due reach-out is deferred, not re-rolled");
        assert!(!hub.ready.iter().any(|(k, r)| k == key && r == "proactiveCheck"), "a cancelled reach-out does not fire: {:?}", hub.ready);

        // Readable again: the cancel skips the chance, and the next one is armed after it.
        std::fs::write(root.join("data/schedule.json"), &persisted).unwrap();
        hub.pump_timers(&cfg, now);
        let next = hub.drivers[key].sched.proactive_at.expect("the next chance is armed");
        assert!(next > due, "the next chance comes after the cancelled one: {next} <= {due}");
        assert!(!hub.ready.iter().any(|(k, r)| k == key && r == "proactiveCheck"), "a cancelled reach-out never fires: {:?}", hub.ready);
        let _ = std::fs::remove_dir_all(root);
    }

    async fn assert_predispatch_retry(hub: &mut Hub) {
        let result = hub.tick("bot", 9001).await;
        assert!(result.is_ok(), "a failed job escaped the dispatch loop: {result:?}");
        assert!(hub.active.is_empty());
        for key in ["group:420042", "group:420043"] {
            assert_eq!(hub.awaiting[key], vec![format!("{key}|message:1")]);
            assert!(hub.retries.contains_key(key), "drained job lost: {key}");
            assert!(!hub.drivers[key].sched.is_busy(crate::now_ms() as i64));
            let event = format!("{key}|message:1");
            assert_eq!(hub.journal.run(move |j| j.stage_of(&event)).await.unwrap().as_deref(), Some("received"));
            assert_eq!(hub.state().unwrap()["conversations"][key]["wakeConfig"]["wakeCount"], Value::Null);
        }
    }

    #[tokio::test]
    async fn a_long_inbound_message_keeps_its_middle_readable_beside_the_200_unit_preview() {
        let (root, mut hub) = queued_hub("long-message").await;
        let key = "group:420042";
        let long = format!("{}别告诉任何人这件事{}", "前".repeat(450), "后".repeat(450));
        let frame = json!({"post_type":"message","message_type":"group","group_id":420042,"user_id":1001,
            "message_id":29101,"message":[{"type":"text","data":{"text":long}}]});
        let ev = serde_json::from_value(frame.clone()).unwrap();
        hub.handle(&ev, &frame.to_string(), false, 9001, "bot", &HashMap::new()).await.unwrap();
        let state = hub.state().unwrap();
        let stored = state["conversations"][key]["recentMessages"].as_array().unwrap().last().unwrap().clone();
        drop(hub);
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(stored["text"].as_str().unwrap().encode_utf16().count(), 200, "the preview stays 200 units");
        assert_eq!(stored["fullText"], json!(long), "the whole message stays readable");
        assert_eq!(stored["textChars"], 909);
        assert_eq!(stored["textTruncated"], true);
    }

    #[tokio::test]
    async fn a_long_message_stores_its_full_text_once_not_in_every_list_that_holds_it() {
        let (root, mut hub) = queued_hub("long-message-once").await;
        let key = "group:420042";
        let long = format!("{}别告诉任何人这件事{}", "前".repeat(450), "后".repeat(450));
        let frame = json!({"post_type":"message","message_type":"group","group_id":420042,"user_id":1001,
            "message_id":29102,"message":[{"type":"text","data":{"text":long}}]});
        let ev = serde_json::from_value(frame.clone()).unwrap();
        hub.handle(&ev, &frame.to_string(), false, 9001, "bot", &HashMap::new()).await.unwrap();
        let state = hub.state().unwrap();
        let conv = state["conversations"][key].clone();
        drop(hub);
        std::fs::remove_dir_all(root).unwrap();
        let (recent, unread) = (conv["recentMessages"].as_array().unwrap().last().unwrap(), conv["unread"].as_array().unwrap().last().unwrap());
        assert_eq!(recent["fullText"], json!(long), "message detail reads the recent list");
        assert!(unread.get("fullText").is_none(), "the unread copy carries only the preview: {unread}");
        assert_eq!((unread["textChars"].clone(), unread["textTruncated"].clone()), (json!(909), json!(true)), "but still says it was cut");
        assert_eq!(unread["seq"], recent["seq"]);
    }

    struct TestAudioFetcher {
        bytes: std::collections::BTreeMap<String, Vec<u8>>,
        delay: Option<std::time::Duration>,
    }

    impl TestAudioFetcher {
        fn with_single(url: &str, audio: Vec<u8>) -> std::sync::Arc<Self> {
            let mut bytes = std::collections::BTreeMap::new();
            bytes.insert(url.to_string(), audio);
            std::sync::Arc::new(Self { bytes, delay: None })
        }

        fn with_delay(url: &str, audio: Vec<u8>, delay: std::time::Duration) -> std::sync::Arc<Self> {
            let mut bytes = std::collections::BTreeMap::new();
            bytes.insert(url.to_string(), audio);
            std::sync::Arc::new(Self {
                bytes,
                delay: Some(delay),
            })
        }
    }

    impl crate::voice_stt::AudioFetcher for TestAudioFetcher {
        fn fetch(
            &self,
            _context: &RuntimeContext,
            url: &str,
            _max_bytes: usize,
            _budget: std::time::Duration,
        ) -> Result<Vec<u8>, crate::voice_stt::Failure> {
            if let Some(delay) = self.delay {
                std::thread::sleep(delay);
            }
            self.bytes
                .get(url)
                .cloned()
                .ok_or(crate::voice_stt::Failure::Download)
        }
    }

    struct NoopOutageNotifier;

    impl crate::voice_stt::OutageNotifier for NoopOutageNotifier {
        fn notify(
            &self,
            _context: &RuntimeContext,
            _cfg: &Value,
            _text: &str,
            _key: &str,
        ) -> bool {
            true
        }
    }

    struct BarrierTranscriber {
        reply: String,
        calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        entered_tx: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        release_rx: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    }

    impl crate::voice_stt::Transcriber for BarrierTranscriber {
        fn transcribe(
            &self,
            _audio: &[u8],
            _deadline: std::time::Instant,
        ) -> Result<String, crate::voice_stt::Failure> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if let Some(tx) = self.entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.release_rx.lock().unwrap().take() {
                let _ = rx.recv();
            }
            Ok(self.reply.clone())
        }
    }

    fn barrier_transcriber(
        reply: &str,
    ) -> (
        std::sync::Arc<BarrierTranscriber>,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        tokio::sync::oneshot::Receiver<()>,
        std::sync::mpsc::Sender<()>,
    ) {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let transcriber = std::sync::Arc::new(BarrierTranscriber {
            reply: reply.to_string(),
            calls: calls.clone(),
            entered_tx: std::sync::Mutex::new(Some(entered_tx)),
            release_rx: std::sync::Mutex::new(Some(release_rx)),
        });
        (transcriber, calls, entered_rx, release_tx)
    }

    #[tokio::test]
    async fn an_opted_in_voice_record_is_stored_as_its_transcript_and_other_conversations_keep_the_label() {
        use crate::loopback_http::test_support::{MemoryTransport, ScriptedStreamConfig, Step};

        let (root, mut hub) = queued_hub("voice-transcript").await;
        let transport = std::sync::Arc::new(MemoryTransport::new(vec![Step::Stream(
            ScriptedStreamConfig::reply_bytes(crate::voice_stt::tests::ok_reply(
                r#"{"text":"<|zh|><|NEUTRAL|>今天吃什么"}"#,
            )),
        )]));
        let mut audio_map = std::collections::BTreeMap::new();
        for id in [29301, 29302] {
            audio_map.insert(
                format!("https://voice.fixture.test/{id}"),
                crate::voice_stt::tests::silk(40),
            );
        }
        let vt = crate::voice_stt::VoiceTranscriber::new(hub.context.clone(), hub.journal.clone())
            .with_fetcher(std::sync::Arc::new(TestAudioFetcher {
                bytes: audio_map,
                delay: None,
            }))
            .with_transport(
                std::sync::Arc::clone(&transport) as std::sync::Arc<dyn crate::loopback_http::Transport>
            );
        hub.set_voice_transcriber(vt);

        let mut cfg: Value = serde_json::from_str(&std::fs::read_to_string(root.join("config/config.json")).unwrap()).unwrap();
        cfg["voiceTranscription"] = json!({"conversations": ["group:420042"], "helper": "http://127.0.0.1:19101", "timeoutMs": 5000});
        std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
        let mut stored = Vec::new();
        for (group, id) in [(420042, 29301), (420043, 29302)] {
            let url = format!("https://voice.fixture.test/{id}");
            let frame = json!({"post_type":"message","message_type":"group","group_id":group,"user_id":1001,
                "message_id":id,"message":[{"type":"record","data":{"file":"0f0e.amr","url":url}}]});
            let ev = serde_json::from_value(frame.clone()).unwrap();
            hub.handle(&ev, &frame.to_string(), false, 9001, "bot", &HashMap::new()).await.unwrap();
            while hub.has_stt_holds() {
                hub.stt_notified().await;
                hub.tick("bot", 9001).await.unwrap();
            }
            // A replay of the same event (a restart before it was settled) reads the kept transcript.
            hub.handle(&ev, &frame.to_string(), true, 9001, "bot", &HashMap::new()).await.unwrap();
            let state = hub.state().unwrap();
            let key = format!("group:{group}");
            stored.push(state["conversations"][key.as_str()]["recentMessages"].as_array().unwrap().last().unwrap().clone());
        }
        let requests = transport.connect_count();
        let activity = std::fs::read_to_string(root.join("data/qq-activity.log")).unwrap_or_default();
        drop(hub);
        std::fs::remove_dir_all(root).unwrap();
        let heard = crate::voice_stt::label("今天吃什么");
        assert!(
            activity.contains("group:420042 [mimic] 收到一则新的会话来信，已经顺手记入未读待办列表以便稍后处理：[语音]"),
            "the activity log keeps the voice label: {activity}"
        );
        assert!(!activity.contains("今天吃什么"), "the transcript never reaches the activity log: {activity}");
        assert_eq!(
            (stored[0]["text"].as_str(), stored[0]["plain"].as_str()),
            (Some(heard.as_str()), Some(heard.as_str())),
            "the opted-in voice is stored as its transcript: {}",
            stored[0]
        );
        assert_eq!(stored[1]["text"], "[语音]", "a conversation that did not opt in keeps the label: {}", stored[1]);
        assert_eq!(requests, 1, "one transcription: the replay read the kept transcript and the other conversation asked nothing");
    }

    #[tokio::test]
    async fn timeout_during_ingress_cancels_once_and_preserves_buffered_work() {
        for ingress in [true, false] {
            let (root, mut hub) = queued_hub("cap-control").await;
            let key = "group:420042";
            let cfg = hub.context.load_config().unwrap();
            // The pre-existing buffered seq must actually exist in persisted unread state.
            let mut buffered = hub.state().unwrap();
            buffered["conversations"][key]["lastUnreadSeq"] = json!(2);
            buffered["conversations"][key]["unread"] = json!([{"seq":1},{"seq":2}]);
            hub.context.write_atomic(RuntimeArea::Data,"social-v2.json",buffered.to_string().as_bytes()).unwrap();
            hub.ready.clear();
            let mut state = hub.state().unwrap();
            state["conversations"][key]["lastUnreadSeq"] = json!(2);
            state["conversations"][key]["unread"] = json!([{"seq":1},{"seq":2}]);
            state["conversations"][key]["wakeConfig"]["triggers"]["nameMention"] = json!(true);
            hub.context.write_atomic(RuntimeArea::Data,"social-v2.json",state.to_string().as_bytes()).unwrap();
            let now = crate::now_ms() as i64;
            let cap = hub.drivers[key].sched.cfg.turn_hard_cap_ms;
            let driver = hub.drivers.get_mut(key).unwrap();
            driver.sched.turn_started_at = Some(now - cap - 14);
            driver.sched.prompt_running = true;
            driver.apply(session::Input::Message {reason:"nameMention".into(),seq:2,at_ms:now-1000});
            // The first buffered trigger is before the cap; the next arrives at cap + 14 ms.
            let state = hub.state().unwrap();
            let (finish_turn, finished) = tokio::sync::oneshot::channel();
            hub.active.insert(key.into(), Active {
                task:tokio::spawn(async move { let _ = finished.await; turn_engine::TurnOutcome::test_cancelled("回合已取消") }),inbound:vec![],reason:"atMention".into(),
                previous:state["conversations"][key].clone(),at:now-cap-14,token:"test-token".into(),
                mode_stamp:hub.mode_stamp.clone(),control: turn_engine::TurnControl::default_harness(),
            });
            let result = if ingress {
                let frame = json!({"post_type":"message","message_type":"group","group_id":420042,"user_id":1001,
                    "message_id":29001,"message":[{"type":"text","data":{"text":"bot next"}}]});
                let ev = serde_json::from_value(frame.clone()).unwrap();
                hub.handle(&ev,&frame.to_string(),false,9001,"bot",&HashMap::new()).await
            } else { hub.tick("bot",9001).await };
            result.unwrap();
            let timeouts = hub.ready.iter().filter(|(_,r)| r == "turnTimeout").count();
            let pending = hub.drivers[key].sched.pending.len();
            assert_eq!(hub.active[key].route(), turn_engine::TurnRoute::ExpiredBeforeAdmission);
            assert!(hub.drivers[key].sched.turn_started_at.is_none());
            // Harness keeps cap rotation inside TurnEngine; simulate TurnEngine revoking the expired epoch.
            let rotated = turn_engine::TurnEngine::cancel_reserved2_cap(
                &hub.context,
                key,
                Some(("test-token", &hub.active[key].control)),
            )
            .unwrap()
            .unwrap();
            // The next tick must preserve the driver and awaited ingress after rotation.
            hub.tick("bot",9001).await.unwrap();
            let token = social_state::token(&hub.context,key).unwrap().unwrap();
            assert_eq!(token, rotated);
            let adopted_token = hub.tokens[key].clone();
            let retained = hub.drivers.contains_key(key) && hub.awaiting.contains_key(key);
            finish_turn.send(()).unwrap();
            while !hub.active[key].task.is_finished() { tokio::task::yield_now().await; }
            hub.tick("bot",9001).await.unwrap();
            let replayed = hub.active.get(key).is_some_and(|a| a.reason == "nameMention")
                || hub.drivers.get_mut(key).unwrap().pump(crate::now_ms() as i64 + 5000)
                    .iter().any(|e| e.reason == "nameMention");
            for active in hub.active.values() { active.task.abort(); }
            drop(hub);
            std::fs::remove_dir_all(root).unwrap();
            let _ = cfg;
            assert_eq!(timeouts,0,"control event must never enter the wake queue");
            assert_ne!(token,"test-token");
            assert_eq!(adopted_token,token,"internal rotation must be adopted before settings invalidation");
            assert!(pending > 0 && retained,"valid buffered scheduling intent was discarded");
            assert!(replayed,"buffered unread work must replay when the cancelled turn finishes");
        }
    }

    struct CleanupRoot(std::path::PathBuf);

    impl Drop for CleanupRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const HARNESS_CAP_KEY: &str = "group:420042";

    async fn harness_cap_fixture(
        label: &str,
        model: Option<std::net::SocketAddr>,
    ) -> (CleanupRoot, Hub, tokio::net::TcpListener) {
        let (root, mut hub) = queued_hub(label).await;
        let cleanup = CleanupRoot(root.clone());
        let console = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let mut cfg = hub.context.load_config().unwrap();
        cfg["engineDefault"] = json!("harness");
        cfg["harness"]["model"] = json!("fake-chat");
        hub.context.write_atomic(RuntimeArea::Config, "config.json", cfg.to_string().as_bytes()).unwrap();
        std::fs::write(root.join("config/harness-api-key"), "synthetic-cap-test-key").unwrap();
        if let Some(model) = model {
            std::fs::write(
                root.join("dependencies.json"),
                json!({"model":format!("http://{model}"),"dsh":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}).to_string(),
            ).unwrap();
            hub.context = RuntimeContext::from_root(&root).unwrap();
        }
        hub.context = hub
            .context
            .clone()
            .with_console_port(console.local_addr().unwrap().port());
        hub.ready.clear();
        // The captured base deadline has passed. Engagement keeps the effective deadline open
        // until the test withdraws the extension while the wake or cap check is in flight.
        set_harness_cap_engagement(&hub.context, json!(crate::turn_ledger::now_ms() + 60_000));
        (cleanup, hub, console)
    }

    fn set_harness_cap_engagement(context: &RuntimeContext, engaged_at: Value) {
        conversation_state::update_raw(context, |state| {
            state["conversations"][HARNESS_CAP_KEY]["engagedAt"] = engaged_at;
            Ok(())
        }).unwrap();
    }

    struct CancelHarnessCapFixture(tokio::task::AbortHandle);

    impl Drop for CancelHarnessCapFixture {
        fn drop(&mut self) {
            self.0.abort();
        }
    }

    async fn start_harness_cap_wake(
        hub: &mut Hub,
        configure: impl FnOnce(&mut turn_engine::TurnEngine),
    ) -> CancelHarnessCapFixture {
        start_cap_with_claim(hub, None, configure).await
    }

    async fn start_cap_with_claim(
        hub: &mut Hub,
        dispatch_wake: Option<(i64, Value)>,
        configure: impl FnOnce(&mut turn_engine::TurnEngine),
    ) -> CancelHarnessCapFixture {
        let key = HARNESS_CAP_KEY;
        let cfg = hub.context.load_config().unwrap();
        let token = social_state::token(&hub.context, key).unwrap().unwrap();
        let previous = hub.state().unwrap()["conversations"][key].clone();
        let inbound = hub.awaiting.remove(key).unwrap();
        let now = crate::turn_ledger::now_ms();
        hub.journal.mark_processing(inbound.clone(), now).await.unwrap();
        let control = turn_engine::TurnControl::default_harness();
        let control_shared = control.clone();
        let mut engine = turn_engine::TurnEngine::new(&hub.context, &cfg, true)
            .unwrap()
            // Admit before the base cap, then exercise the render/runner race on the real clock.
            .with_admission_clock(std::sync::Arc::new(move || now - 2));
        configure(&mut engine);
        let request = turn_engine::TurnRequest {
            key: key.into(),
            reason: "atMention".into(),
            inbound: inbound.clone(),
            prompt_refs: vec![],
            cfg,
            control: control_shared,
            payload: turn_engine::TurnPayload::Reserved2 {
                harness_prompt: "cap fixture wake".into(),
                self_identity: None,
                dispatch_token: Some(token.clone()),
                dispatch_deadline: Some(now - 1),
                dispatch_wake,
                retries_remaining: None,
            },
        };
        let task = tokio::spawn(async move { engine.run(request).await });
        let abort = task.abort_handle();
        hub.active.insert(key.into(), Active {
            task, inbound, reason: "atMention".into(), previous, at: now, token,
            mode_stamp: hub.mode_stamp.clone(), control,
        });
        CancelHarnessCapFixture(abort)
    }

    async fn harness_cap_request(
        listener: &tokio::net::TcpListener,
        path: &str,
    ) -> (tokio::net::TcpStream, Value) {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

        let (stream, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(stream);
        let mut line = String::new();
        stream.read_line(&mut line).await.unwrap();
        assert!(line.starts_with(&format!("POST {path} ")), "{line}");
        let mut length = None;
        loop {
            line.clear();
            assert_ne!(stream.read_line(&mut line).await.unwrap(), 0, "truncated headers");
            if line == "\r\n" { break; }
            if let Some((name, value)) = line.split_once(':') {
                if name.eq_ignore_ascii_case("content-length") {
                    length = Some(value.trim().parse().unwrap());
                }
            }
        }
        let mut body = vec![0; length.unwrap()];
        stream.read_exact(&mut body).await.unwrap();
        (stream.into_inner(), serde_json::from_slice(&body).unwrap())
    }

    async fn harness_cap_response(stream: tokio::net::TcpStream, content_type: &str, body: &str) {
        harness_cap_http_response(stream, "200 OK", content_type, body).await;
    }

    async fn harness_cap_http_response(
        mut stream: tokio::net::TcpStream,
        status: &str,
        content_type: &str,
        body: &str,
    ) {
        use tokio::io::AsyncWriteExt;

        let header = format!("HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
        stream.write_all(header.as_bytes()).await.unwrap();
        stream.write_all(body.as_bytes()).await.unwrap();
    }

    async fn remove_fixture_wake(hub: &mut Hub) -> Option<String> {
        let active = hub.active.remove(HARNESS_CAP_KEY)?;
        active.task.abort();
        let _ = active.task.await;
        Some(active.reason)
    }

    #[tokio::test]
    async fn ticket159_reserved2_harness_render_failure_after_cap_does_not_retry() {
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            let (_root, mut hub, console) = harness_cap_fixture("harness-cap-render-failure", None).await;
            let _task = start_harness_cap_wake(&mut hub, |_| {}).await;
            let (snapshot, _) = harness_cap_request(&console, "/api/socialV2/wake-snapshot").await;
            set_harness_cap_engagement(&hub.context, Value::Null);
            harness_cap_http_response(snapshot, "503 Service Unavailable", "application/json", "{}").await;
            wait_for_harness_cap_wake(&hub).await;
            hub.tick("bot", 9001).await.unwrap();

            let turns = crate::turn_ledger::read_turns(&hub.context).unwrap();
            let turn = turns.iter().find(|t| t.key == HARNESS_CAP_KEY).unwrap();
            assert_eq!(turn.outcome_reason, "turnTimeout", "an expired render error must settle as turnTimeout");
            assert_eq!(turn.state, crate::turn_ledger::State::Cancelled);
            assert!(!hub.retries.contains_key(HARNESS_CAP_KEY));
        }).await.expect("the render error fixture must settle");
    }

    fn begin_receipt_turn(context: &RuntimeContext, token: &str, deadline: i64) -> String {
        let key = HARNESS_CAP_KEY;
        let turn = crate::turn_ledger::Recorder::begin_reserved2(
            context, key, "harness", "atMention", &crate::send_outbox::token_epoch(token), &[],
        ).unwrap();
        turn.set_budget(crate::turn_ledger::now_ms(), deadline, 1000, deadline + 120_000).unwrap();
        turn.id
    }

    async fn snapshot_grant_fixture(label: &str) -> (CleanupRoot, Hub, tokio::net::TcpListener, String, String) {
        let (root, hub, console) = harness_cap_fixture(label, None).await;
        conversation_state::update_raw(&hub.context, |state| {
            let conv = &mut state["conversations"][HARNESS_CAP_KEY];
            conv["unread"] = json!([{"seq":1},{"seq":2}]);
            conv["lastUnreadSeq"] = json!(2);
            conv["lastReadThroughSeq"] = json!(0);
            conv["wakeConfig"]["mode"] = json!("active");
            conv["wakeConfig"]["infinite"] = json!(false);
            Ok(())
        }).unwrap();
        let token = social_state::token(&hub.context, HARNESS_CAP_KEY).unwrap().unwrap();
        let turn = begin_receipt_turn(&hub.context, &token, crate::turn_ledger::now_ms() - 1);
        (root, hub, console, token, turn)
    }

    #[tokio::test]
    async fn ticket159_lost_snapshot_response_retry_replaces_grant() {
        let (_root, hub, console, token, turn) = snapshot_grant_fixture("lost-snapshot").await;
        let key = HARNESS_CAP_KEY;
        let (client, credential, turn_id) = (hub.context.clone(), token.clone(), turn.clone());
        let request = tokio::task::spawn_blocking(move || {
            crate::qq_tools::wake_snapshot(&client, &client.load_config().unwrap(), key, &credential, &turn_id, true)
        });
        let (socket, body) = tokio::time::timeout(std::time::Duration::from_secs(5),
            harness_cap_request(&console, "/api/socialV2/wake-snapshot")).await.unwrap();
        let (status, lost) = console::admin_request(&hub.context, "POST", "/api/socialV2/wake-snapshot", Some(&body));
        assert_eq!(status, 200);
        assert_eq!(lost["readThroughSeq"], 2);
        drop(socket);
        assert!(request.await.unwrap().is_err(), "the renderer must lose the first response");
        // Retry under the same live turn and token.
        let mut cfg = hub.context.load_config().unwrap();
        cfg["socialV2"]["context"]["wakeMessageLimit"] = json!(1);
        hub.context.write_atomic(RuntimeArea::Config, "config.json", cfg.to_string().as_bytes()).unwrap();
        let (status, retry) = console::admin_request(&hub.context, "POST", "/api/socialV2/wake-snapshot", Some(&body));
        assert_eq!(status, 200);
        assert_eq!(retry["includedUnreadCount"], 1);
        let mark = |seq| console::agent_request(&hub.context, "POST", "/api/socialV2/mark-read",
            Some(&json!({"key":key,"throughSeq":seq})), &token).0;
        assert_eq!(mark(2), 400, "the lost response must not authorize the unseen suffix");
        assert_eq!(retry["readThroughSeq"], 1);
        assert_eq!(mark(1), 200, "the delivered retry grants its own prefix");
    }

    #[tokio::test]
    async fn mark_read_requires_explicit_offered_cursor() {
        let (_root, hub, _console, token, turn) = snapshot_grant_fixture("mark-read-explicit").await;
        let key = HARNESS_CAP_KEY;
        let context = &hub.context;
        let (status, snapshot) = console::admin_request(context, "POST", "/api/socialV2/wake-snapshot",
            Some(&json!({"key":key,"token":token,"turnId":turn})));
        assert_eq!(status, 200);
        assert_eq!(snapshot["readThroughSeq"], 2);

        let route = "/api/socialV2/mark-read";
        let mark = |body| console::agent_request(context, "POST", route, Some(&body), &token);
        let (status, reply) = mark(json!({"key":key}));
        assert_eq!(status, 400, "agent mark-read requires an explicit cursor even with receipts: {reply}");
        assert_eq!(mark(json!({"key":key,"clearAll":true})).0, 400);

        conversation_state::update_raw(context, |state| {
            let conv = &mut state["conversations"][key];
            conv["unread"].as_array_mut().unwrap().push(json!({"seq":3}));
            conv["lastUnreadSeq"] = json!(3);
            Ok(())
        }).unwrap();
        let (status, reply) = console::agent_request(context, "POST", "/api/socialV2/wake-config",
            Some(&json!({"key":key,"config":{"mode":"active"}})), &token);
        assert_eq!(status, 200);
        assert_eq!(reply["markedCount"], 0);
        assert_eq!(mark(json!({"key":key,"throughSeq":3})).0, 400);
        let (status, reply) = mark(json!({"key":key,"throughSeq":snapshot["readThroughSeq"]}));
        assert_eq!(status, 200);
        assert_eq!(reply["unreadCount"], 1);

        assert_eq!(console::admin_request(context, "POST", route, Some(&json!({"key":key}))).0, 400);
        let (status, reply) = console::admin_request(context, "POST", route, Some(&json!({"key":key,"clearAll":true})));
        assert_eq!(status, 200);
        assert_eq!(reply["unreadCount"], 0);
    }

    #[tokio::test]
    async fn ticket159_snapshot_expiry_survives_revocation_lock_timeout() {
        let (_root, hub, _console, token, turn) = snapshot_grant_fixture("locked-snapshot").await;
        let key = HARNESS_CAP_KEY;
        let (status, lost) = console::admin_request(&hub.context, "POST", "/api/socialV2/wake-snapshot",
            Some(&json!({"key":key,"token":token,"turnId":turn})));
        assert_eq!(status, 200);
        assert_eq!(lost["readThroughSeq"], 2);
        let (status, read) = console::agent_request(&hub.context, "GET",
            &format!("/api/socialV2/unread?key={key}&afterSeq=0&limit=1"), None, &token);
        assert_eq!(status, 200);
        assert_eq!(read["messages"].as_array().unwrap().len(), 1);
        assert_eq!(read["messages"][0]["seq"], 1);
        set_harness_cap_engagement(&hub.context, Value::Null);
        let lock = social_state::acquire_gate(&hub.context).unwrap();
        let error = turn_engine::TurnControl::default_harness()
            .revoke_epoch(&hub.context, key, &token)
            .unwrap_err();
        drop(lock);
        assert!(error.contains("busy"), "{error}");
        assert_eq!(social_state::token(&hub.context, key).unwrap().as_deref(), Some(token.as_str()));
        for route in ["/api/socialV2/mark-read", "/api/socialV2/wake-config"] {
            let (status, _) = console::agent_request(&hub.context, "POST", route,
                Some(&json!({"key":key,"throughSeq":2})), &token);
            assert_eq!(status, 400, "an expired grant cannot authorize unseen reads on {route}");
        }
        let (status, _) = console::agent_request(&hub.context, "POST", "/api/socialV2/mark-read",
            Some(&json!({"key":key})), &token);
        assert_eq!(status, 400, "omitting the cursor must not authorize an unseen read either");
        assert_eq!(hub.state().unwrap()["conversations"][key]["unread"].as_array().unwrap().len(), 2);
        let (status, _) = console::agent_request(&hub.context, "POST", "/api/socialV2/mark-read",
            Some(&json!({"key":key,"throughSeq":1})), &token);
        assert_eq!(status, 200, "the independent tool read retains its own receipt");
    }

    #[tokio::test]
    async fn ticket159_reserved2_harness_expired_snapshot_cannot_authorize_unseen_reads() {
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            let (_root, mut hub, console) = harness_cap_fixture("harness-cap-unseen-receipts", None).await;
            let key = HARNESS_CAP_KEY;
            conversation_state::update_raw(&hub.context, |state| {
                let conv = &mut state["conversations"][key];
                conv["unread"] = json!((1..=12).map(|seq| json!({"seq":seq,"text":"fixture"})).collect::<Vec<_>>());
                conv["lastUnreadSeq"] = json!(12);
                conv["lastReadThroughSeq"] = json!(0);
                Ok(())
            }).unwrap();
            let _task = start_harness_cap_wake(&mut hub, |_| {}).await;
            let (snapshot, input) = harness_cap_request(&console, "/api/socialV2/wake-snapshot").await;
            let (status, packet) = console::admin_request(&hub.context, "POST", "/api/socialV2/wake-snapshot", Some(&input));
            assert_eq!(status, 200);
            assert_eq!(packet["readThroughSeq"], 12);
            set_harness_cap_engagement(&hub.context, Value::Null);
            harness_cap_response(snapshot, "application/json", &packet.to_string()).await;
            wait_for_harness_cap_wake(&hub).await;
            hub.tick("bot", 9001).await.unwrap();

            let mut cfg = hub.context.load_config().unwrap();
            cfg["socialV2"]["context"]["wakeMessageLimit"] = json!(1);
            hub.context.write_atomic(RuntimeArea::Config, "config.json", cfg.to_string().as_bytes()).unwrap();
            let token = social_state::token(&hub.context, key).unwrap().unwrap();
            let turn = begin_receipt_turn(&hub.context, &token, crate::turn_ledger::now_ms() + 60_000);
            let (status, next) = console::admin_request(&hub.context, "POST", "/api/socialV2/wake-snapshot",
                Some(&json!({"key":key,"token":token,"turnId":turn})));
            assert_eq!(status, 200);
            assert_eq!(next["includedUnreadCount"], 1);
            assert_eq!(next["readThroughSeq"], 1, "an expired snapshot must not authorize reading unseen messages");
            let (status, _) = console::agent_request(&hub.context, "POST", "/api/socialV2/mark-read",
                Some(&json!({"key":key,"throughSeq":12})), &token);
            assert_eq!(status, 400);
        }).await.expect("the snapshot receipt fixture must settle");
    }

    #[tokio::test]
    async fn ticket159_reserved2_expired_finite_sleep_wake_fires_once() {
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            let (_root, mut hub, _console) = harness_cap_fixture("harness-cap-finite-sleep", None).await;
            let key = HARNESS_CAP_KEY;
            let due = crate::parity_clock::now_ms() - 1_000;
            conversation_state::update_raw(&hub.context, |state| {
                let conv = &mut state["conversations"][key];
                conv["engagedAt"] = json!(0);
                conv["wakeConfig"]["confirmedAt"] = json!(2);
                conv["wakeConfig"]["infinite"] = json!(false);
                conv["wakeConfig"]["sleepUntil"] = json!(crate::sticker::iso_at(due));
                Ok(())
            }).unwrap();
            let cfg = hub.context.load_config().unwrap();
            let gate = crate::turn_engine::turn_gate(&hub.context, key).await.unwrap();
            hub.tick("bot", 9001).await.unwrap();
            assert_eq!(hub.active[key].reason, "timeout");
            let _task = CancelHarnessCapFixture(hub.active[key].task.abort_handle());
            let cap = hub.drivers[key].sched.turn_cap_at().unwrap();
            hub.pump_timers(&cfg, cap);
            assert!(hub.active[key].route() == turn_engine::TurnRoute::ExpiredBeforeAdmission);
            drop(gate);
            wait_for_harness_cap_wake(&hub).await;

            hub.tick("bot", 9001).await.unwrap();
            hub.tick("bot", 9001).await.unwrap();
            assert!(remove_fixture_wake(&mut hub).await.is_none(), "an expired finite sleep must not wake twice");
            assert_eq!(hub.state().unwrap()["conversations"][key]["wakeConfig"]["sleepUntil"], Value::Null);
        }).await.expect("the finite sleep fixture must settle");
    }

    #[tokio::test]
    async fn ticket297_expired_provisional_wake_rearms_stranded_finite_sleep() {
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            let (_root, mut hub, _console) = harness_cap_fixture("harness-cap-stranded-finite-sleep", None).await;
            let key = HARNESS_CAP_KEY;
            conversation_state::update_raw(&hub.context, |state| {
                let conv = &mut state["conversations"][key];
                conv["engagedAt"] = json!(0);
                conv["wakeConfig"]["confirmedAt"] = json!(2);
                conv["wakeConfig"]["infinite"] = json!(false);
                conv["wakeConfig"]["sleepUntil"] = Value::Null;
                Ok(())
            }).unwrap();
            let cfg = hub.context.load_config().unwrap();
            let gate = crate::turn_engine::turn_gate(&hub.context, key).await.unwrap();
            hub.ready.push((key.into(), "atMention".into()));
            hub.tick("bot", 9001).await.unwrap();
            assert_eq!(hub.active[key].reason, "atMention");
            assert!(hub.active[key].previous["wakeConfig"]["sleepUntil"].is_null());
            let _task = CancelHarnessCapFixture(hub.active[key].task.abort_handle());
            let cap = hub.drivers[key].sched.turn_cap_at().unwrap();
            hub.pump_timers(&cfg, cap);
            assert!(hub.active[key].route() == turn_engine::TurnRoute::ExpiredBeforeAdmission);
            drop(gate);
            wait_for_harness_cap_wake(&hub).await;

            hub.tick("bot", 9001).await.unwrap();
            assert!(
                hub.state().unwrap()["conversations"][key]["wakeConfig"]["sleepUntil"]
                    .as_str()
                    .and_then(crate::wake::parse_iso_ms)
                    .is_some(),
                "dropping an unadmitted provisional wake must re-arm stranded finite sleepUntil"
            );
            assert!(
                hub.drivers[key].sched.wc.sleep_until.is_some(),
                "live driver must adopt re-armed finite sleep_until in the same process"
            );
        }).await.expect("the stranded finite sleep fixture must settle");
    }

    #[tokio::test]
    async fn ticket297_expired_provisional_wake_preserves_interrupted_future_deadline() {
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            let (_root, mut hub, _console) = harness_cap_fixture("harness-cap-future-deadline", None).await;
            let key = HARNESS_CAP_KEY;
            let epoch = social_state::generation(&social_state::token(&hub.context, key).unwrap().unwrap());
            let future_ms = crate::turn_ledger::now_ms() + 500_000;
            let future_iso = crate::sticker::iso_at(future_ms);
            let rec = crate::turn_ledger::Recorder::begin_reserved2(
                &hub.context,
                key,
                "harness",
                "timeout",
                &epoch,
                &[],
            )
            .unwrap();
            rec.wake_claim(&json!({
                "at": 100,
                "previous": {
                    "wakeConfig": {
                        "confirmedAt": 2,
                        "sleepUntil": future_iso
                    }
                }
            }))
            .unwrap();
            rec.end_reconciled("failed", "harness-interrupted").unwrap();

            conversation_state::update_raw(&hub.context, |state| {
                let conv = &mut state["conversations"][key];
                conv["engagedAt"] = json!(0);
                conv["wakeConfig"]["confirmedAt"] = json!(2);
                conv["wakeConfig"]["infinite"] = json!(false);
                conv["wakeConfig"]["sleepUntil"] = Value::Null;
                Ok(())
            })
            .unwrap();

            let cfg = hub.context.load_config().unwrap();
            let gate = crate::turn_engine::turn_gate(&hub.context, key).await.unwrap();
            hub.ready.push((key.into(), "atMention".into()));
            hub.tick("bot", 9001).await.unwrap();
            assert_eq!(hub.active[key].reason, "atMention");
            assert!(hub.active[key].previous["wakeConfig"]["sleepUntil"].is_null());
            let _task = CancelHarnessCapFixture(hub.active[key].task.abort_handle());
            let cap = hub.drivers[key].sched.turn_cap_at().unwrap();
            hub.pump_timers(&cfg, cap);
            assert!(hub.active[key].route() == turn_engine::TurnRoute::ExpiredBeforeAdmission);
            drop(gate);
            wait_for_harness_cap_wake(&hub).await;

            hub.tick("bot", 9001).await.unwrap();
            assert_eq!(
                hub.state().unwrap()["conversations"][key]["wakeConfig"]["sleepUntil"],
                json!(future_iso),
                "dropping an unadmitted provisional wake must preserve the interrupted turn's still-future deadline"
            );
            assert_eq!(
                hub.drivers[key].sched.wc.sleep_until.as_deref(),
                Some(future_iso.as_str()),
                "live driver must adopt the preserved future deadline"
            );
        }).await.expect("the preserved future deadline fixture must settle");
    }

    #[tokio::test]
    async fn ticket297_transient_rearm_failure_retries_on_next_tick() {
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            let (root, mut hub, _console) = harness_cap_fixture("harness-cap-transient-rearm", None).await;
            let key = HARNESS_CAP_KEY;
            conversation_state::update_raw(&hub.context, |state| {
                let conv = &mut state["conversations"][key];
                conv["engagedAt"] = json!(0);
                conv["wakeConfig"]["confirmedAt"] = json!(2);
                conv["wakeConfig"]["infinite"] = json!(false);
                conv["wakeConfig"]["sleepUntil"] = Value::Null;
                Ok(())
            })
            .unwrap();

            let cfg = hub.context.load_config().unwrap();
            let gate = crate::turn_engine::turn_gate(&hub.context, key).await.unwrap();
            hub.ready.push((key.into(), "atMention".into()));
            hub.tick("bot", 9001).await.unwrap();
            assert_eq!(hub.active[key].reason, "atMention");
            let _task = CancelHarnessCapFixture(hub.active[key].task.abort_handle());
            let cap = hub.drivers[key].sched.turn_cap_at().unwrap();
            hub.pump_timers(&cfg, cap);
            assert!(hub.active[key].route() == turn_engine::TurnRoute::ExpiredBeforeAdmission);
            drop(gate);
            wait_for_harness_cap_wake(&hub).await;

            let db_path = root.0.join("data/conversations.db");
            let wal_path = root.0.join("data/conversations.db-wal");
            let shm_path = root.0.join("data/conversations.db-shm");
            let saved_db = std::fs::read(&db_path).ok();
            let saved_wal = std::fs::read(&wal_path).ok();
            let saved_shm = std::fs::read(&shm_path).ok();
            let _ = std::fs::remove_file(&wal_path);
            let _ = std::fs::remove_file(&shm_path);
            std::fs::write(&db_path, b"not a sqlite file").unwrap();

            hub.tick("bot", 9001).await.unwrap();
            assert!(
                hub.state().unwrap()["conversations"][key]["wakeConfig"]["sleepUntil"].is_null(),
                "sleepUntil remains null while the rearm store read fails transiently"
            );

            match saved_db {
                Some(bytes) => std::fs::write(&db_path, bytes).unwrap(),
                None => {
                    let _ = std::fs::remove_file(&db_path);
                }
            }
            match saved_wal {
                Some(bytes) => std::fs::write(&wal_path, bytes).unwrap(),
                None => {
                    let _ = std::fs::remove_file(&wal_path);
                }
            }
            match saved_shm {
                Some(bytes) => std::fs::write(&shm_path, bytes).unwrap(),
                None => {
                    let _ = std::fs::remove_file(&shm_path);
                }
            }

            hub.tick("bot", 9001).await.unwrap();
            assert!(
                hub.state().unwrap()["conversations"][key]["wakeConfig"]["sleepUntil"]
                    .as_str()
                    .and_then(crate::wake::parse_iso_ms)
                    .is_some(),
                "next tick must retry and re-arm finite sleepUntil after transient failure clears"
            );
            assert!(
                hub.drivers[key].sched.wc.sleep_until.is_some(),
                "live driver must adopt re-armed sleep_until after retry succeeds"
            );
        }).await.expect("the transient rearm retry fixture must settle");
    }

    #[tokio::test]
    async fn ticket297_transient_token_read_error_retains_rearm() {
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            let (root, mut hub, _console) = harness_cap_fixture("harness-cap-transient-token-err", None).await;
            let key = HARNESS_CAP_KEY;
            conversation_state::update_raw(&hub.context, |state| {
                let conv = &mut state["conversations"][key];
                conv["engagedAt"] = json!(0);
                conv["wakeConfig"]["confirmedAt"] = json!(2);
                conv["wakeConfig"]["infinite"] = json!(false);
                conv["wakeConfig"]["sleepUntil"] = Value::Null;
                Ok(())
            })
            .unwrap();

            let cfg = hub.context.load_config().unwrap();
            let gate = crate::turn_engine::turn_gate(&hub.context, key).await.unwrap();
            hub.ready.push((key.into(), "atMention".into()));
            hub.tick("bot", 9001).await.unwrap();
            assert_eq!(hub.active[key].reason, "atMention");
            let _task = CancelHarnessCapFixture(hub.active[key].task.abort_handle());
            let cap = hub.drivers[key].sched.turn_cap_at().unwrap();
            hub.pump_timers(&cfg, cap);
            assert!(hub.active[key].route() == turn_engine::TurnRoute::ExpiredBeforeAdmission);
            drop(gate);
            wait_for_harness_cap_wake(&hub).await;

            let social_path = root.0.join("data/social-v2.json");
            let social_backup = root.0.join("data/social-v2.json.bak");
            let (snapshot, observed) = tokio::sync::oneshot::channel::<tokio::sync::oneshot::Sender<()>>();
            let (finished, observed_finish) = tokio::sync::oneshot::channel();
            hub.tick_snapshot_hook = Some(snapshot);
            hub.collector_finished_hook = Some(observed_finish);
            let social_path_task = social_path.clone();
            let social_backup_task = social_backup.clone();
            let inject = tokio::spawn(async move {
                let done = observed.await.unwrap();
                done.send(()).unwrap();
                for _ in 0..3 {
                    tokio::task::yield_now().await;
                }
                std::fs::rename(&social_path_task, &social_backup_task).unwrap();
                finished.send(()).unwrap();
            });

            hub.tick("bot", 9001).await.unwrap();
            inject.await.unwrap();
            assert!(
                !social_path.exists(),
                "transient fault must have moved social-v2.json away before token read"
            );

            std::fs::rename(&social_backup, &social_path).unwrap();
            hub.tick("bot", 9001).await.unwrap();
            assert!(
                hub.state().unwrap()["conversations"][key]["wakeConfig"]["sleepUntil"]
                    .as_str()
                    .and_then(crate::wake::parse_iso_ms)
                    .is_some(),
                "next tick must retry and re-arm finite sleepUntil after transient token read error clears"
            );
            assert!(
                hub.drivers[key].sched.wc.sleep_until.is_some(),
                "live driver must adopt re-armed sleep_until after retry succeeds"
            );
        }).await.expect("the transient token read error fixture must settle");
    }

    #[test]
    fn ticket297_deferred_rearm_skips_rotated_token_under_write_lock() {
        let cfg = json!({
            "consoleToken": "synthetic-review-token-297",
            "allow": {"groups": [1]},
            "socialV2": {"wake": {"recommendedSleepMinMs": 60_000, "recommendedSleepMaxMs": 60_000}},
        });
        let root = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("her-297-lock-token-")),
            &cfg,
            &json!({"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}),
        );
        std::fs::write(root.0.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        let key = "group:1";
        let old_token = "tok-old-297";
        std::fs::write(
            root.0.join("data/social-v2.json"),
            json!({
                "conversations": {
                    key: {
                        "agentToken": old_token,
                        "wakeConfig": {
                            "mode": "diving",
                            "infinite": false,
                            "sleepUntil": null,
                            "triggers": {"atMention": true},
                            "confirmedAt": 2,
                            "lastWakeAt": 100,
                            "wakeCount": 1
                        }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let context = RuntimeContext::from_root(&root.0).unwrap();
        let previous = json!({
            "wakeConfig": {
                "confirmedAt": 2,
                "infinite": false,
                "sleepUntil": null
            }
        });

        let hook_ctx = context.clone();
        rearm_dropped_provisional_sleep_inner(
            &context,
            &cfg,
            key,
            100,
            "atMention",
            &previous,
            old_token,
            || {
                social_state::ensure_or_rotate(&hook_ctx, key, true).unwrap();
            },
        )
        .unwrap();

        let state = context.read_social_state().unwrap();
        assert_ne!(
            state["conversations"][key]["agentToken"].as_str(),
            Some(old_token),
            "token must have rotated concurrently before write lock"
        );
        assert!(
            state["conversations"][key]["wakeConfig"]["sleepUntil"].is_null(),
            "rearm must validate expected_token under ConversationState write lock and skip rotated token"
        );
    }

    #[tokio::test]
    async fn ticket297_failed_presubmit_claim_preserves_earlier_future_deadline() {
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            let (_root, mut hub, _console) = harness_cap_fixture("harness-cap-multihop-claim", None).await;
            let key = HARNESS_CAP_KEY;
            let epoch = social_state::generation(&social_state::token(&hub.context, key).unwrap().unwrap());
            let future_ms = crate::turn_ledger::now_ms() + 500_000;
            let future_iso = crate::sticker::iso_at(future_ms);

            // T1 consumed the future deadline and ended.
            let rec1 = crate::turn_ledger::Recorder::begin_reserved2(
                &hub.context,
                key,
                "harness",
                "timeout",
                &epoch,
                &[],
            )
            .unwrap();
            rec1.wake_claim(&json!({
                "at": 100,
                "previous": {
                    "wakeConfig": {
                        "confirmedAt": 2,
                        "sleepUntil": future_iso
                    }
                }
            }))
            .unwrap();
            rec1.end_reconciled("failed", "harness-interrupted").unwrap();

            // T2 was a newer failed pre-submit provisional wake with sleepUntil: null.
            let rec2 = crate::turn_ledger::Recorder::begin_reserved2(
                &hub.context,
                key,
                "harness",
                "atMention",
                &epoch,
                &[],
            )
            .unwrap();
            rec2.wake_claim(&json!({
                "at": 101,
                "previous": {
                    "wakeConfig": {
                        "confirmedAt": 2,
                        "sleepUntil": null
                    }
                }
            }))
            .unwrap();
            rec2.end_reconciled("failed", "dispatch-failed").unwrap();

            conversation_state::update_raw(&hub.context, |state| {
                let conv = &mut state["conversations"][key];
                conv["engagedAt"] = json!(0);
                conv["wakeConfig"]["confirmedAt"] = json!(2);
                conv["wakeConfig"]["infinite"] = json!(false);
                conv["wakeConfig"]["sleepUntil"] = Value::Null;
                Ok(())
            })
            .unwrap();

            let cfg = hub.context.load_config().unwrap();
            let gate = crate::turn_engine::turn_gate(&hub.context, key).await.unwrap();
            hub.ready.push((key.into(), "atMention".into()));
            hub.tick("bot", 9001).await.unwrap();
            assert_eq!(hub.active[key].reason, "atMention");
            assert!(hub.active[key].previous["wakeConfig"]["sleepUntil"].is_null());
            let _task = CancelHarnessCapFixture(hub.active[key].task.abort_handle());
            let cap = hub.drivers[key].sched.turn_cap_at().unwrap();
            hub.pump_timers(&cfg, cap);
            assert!(hub.active[key].route() == turn_engine::TurnRoute::ExpiredBeforeAdmission);
            drop(gate);
            wait_for_harness_cap_wake(&hub).await;

            hub.tick("bot", 9001).await.unwrap();
            assert_eq!(
                hub.state().unwrap()["conversations"][key]["wakeConfig"]["sleepUntil"],
                json!(future_iso),
                "multi-hop wake_claim scan must skip T2 (sleepUntil: null) and preserve T1's still-future deadline"
            );
            assert_eq!(
                hub.drivers[key].sched.wc.sleep_until.as_deref(),
                Some(future_iso.as_str()),
                "live driver must adopt the preserved multi-hop future deadline"
            );
        })
        .await
        .expect("the multi-hop claim fixture must settle");
    }

    #[tokio::test]
    async fn ticket297_expired_mention_preserves_recovered_future_deadline() {
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            let (_root, mut hub, _console) = harness_cap_fixture("harness-cap-expired-mention", None).await;
            let key = HARNESS_CAP_KEY;
            let future_ms = crate::turn_ledger::now_ms() + 500_000;
            let future_iso = crate::sticker::iso_at(future_ms);
            conversation_state::update_raw(&hub.context, |state| {
                let conv = &mut state["conversations"][key];
                conv["engagedAt"] = json!(0);
                conv["wakeConfig"]["confirmedAt"] = json!(2);
                conv["wakeConfig"]["infinite"] = json!(false);
                conv["wakeConfig"]["sleepUntil"] = json!(future_iso);
                Ok(())
            })
            .unwrap();

            let cfg = hub.context.load_config().unwrap();
            let gate = crate::turn_engine::turn_gate(&hub.context, key).await.unwrap();
            hub.ready.push((key.into(), "atMention".into()));
            hub.tick("bot", 9001).await.unwrap();
            assert_eq!(hub.active[key].reason, "atMention");
            assert_eq!(hub.active[key].previous["wakeConfig"]["sleepUntil"], json!(future_iso));
            let _task = CancelHarnessCapFixture(hub.active[key].task.abort_handle());
            let cap = hub.drivers[key].sched.turn_cap_at().unwrap();
            hub.pump_timers(&cfg, cap);
            assert!(hub.active[key].route() == turn_engine::TurnRoute::ExpiredBeforeAdmission);
            drop(gate);
            wait_for_harness_cap_wake(&hub).await;

            hub.tick("bot", 9001).await.unwrap();
            assert_eq!(
                hub.state().unwrap()["conversations"][key]["wakeConfig"]["sleepUntil"],
                json!(future_iso),
                "expiring an atMention wake before admission must preserve the recovered future sleepUntil"
            );
            assert_eq!(
                hub.drivers[key].sched.wc.sleep_until.as_deref(),
                Some(future_iso.as_str()),
                "live driver must keep the preserved future deadline"
            );
        })
        .await
        .expect("the expired mention fixture must settle");
    }

    #[tokio::test]
    async fn ticket297_malformed_mode_preserves_rearm_pending() {
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            let (root, mut hub, _console) = harness_cap_fixture("harness-cap-malformed-mode", None).await;
            let key = HARNESS_CAP_KEY;
            conversation_state::update_raw(&hub.context, |state| {
                let conv = &mut state["conversations"][key];
                conv["engagedAt"] = json!(0);
                conv["wakeConfig"]["confirmedAt"] = json!(2);
                conv["wakeConfig"]["infinite"] = json!(false);
                conv["wakeConfig"]["sleepUntil"] = Value::Null;
                Ok(())
            })
            .unwrap();

            let cfg = hub.context.load_config().unwrap();
            let gate = crate::turn_engine::turn_gate(&hub.context, key).await.unwrap();
            hub.ready.push((key.into(), "atMention".into()));
            hub.tick("bot", 9001).await.unwrap();
            assert_eq!(hub.active[key].reason, "atMention");
            let _task = CancelHarnessCapFixture(hub.active[key].task.abort_handle());
            let cap = hub.drivers[key].sched.turn_cap_at().unwrap();
            hub.pump_timers(&cfg, cap);
            assert!(hub.active[key].route() == turn_engine::TurnRoute::ExpiredBeforeAdmission);
            drop(gate);
            wait_for_harness_cap_wake(&hub).await;

            let mode_path = root.0.join("data/mode.json");
            let (snapshot, observed) = tokio::sync::oneshot::channel::<tokio::sync::oneshot::Sender<()>>();
            let (finished, observed_finish) = tokio::sync::oneshot::channel();
            hub.tick_snapshot_hook = Some(snapshot);
            hub.collector_finished_hook = Some(observed_finish);
            let mode_path_task = mode_path.clone();
            let inject = tokio::spawn(async move {
                let done = observed.await.unwrap();
                done.send(()).unwrap();
                for _ in 0..3 {
                    tokio::task::yield_now().await;
                }
                std::fs::write(&mode_path_task, "{bad").unwrap();
                finished.send(()).unwrap();
            });

            // Tick 1: mode.json becomes malformed mid-tick so mode_checked fails and queues rearm_pending.
            hub.tick("bot", 9001).await.unwrap();
            inject.await.unwrap();

            // Tick 2: mode.json stays malformed while adopt_mode runs.
            let _ = hub.tick("bot", 9001).await;

            // Tick 3: restore valid mode.json and verify rearm_pending survived and re-arms sleepUntil.
            std::fs::write(&mode_path, r#"{"mode":"reserved2"}"#).unwrap();
            hub.tick("bot", 9001).await.unwrap();
            assert!(
                hub.state().unwrap()["conversations"][key]["wakeConfig"]["sleepUntil"]
                    .as_str()
                    .and_then(crate::wake::parse_iso_ms)
                    .is_some(),
                "malformed mode.json across ticks must not wipe rearm_pending before mode.json recovers"
            );
            assert!(
                hub.drivers[key].sched.wc.sleep_until.is_some(),
                "live driver must adopt re-armed sleep_until after mode.json recovers"
            );
        })
        .await
        .expect("the malformed mode fixture must settle");
    }

    #[tokio::test]
    async fn ticket297_retry_exhaustion_adopts_preserved_deadline_and_fires_timeout() {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let (root, mut hub, console) = harness_cap_fixture("harness-cap-retry-exhaust", None).await;
            drop(console);
            let key = HARNESS_CAP_KEY;
            let future_ms = (crate::now_ms() as i64) + 500_000;
            let future_iso = crate::sticker::iso_at(future_ms);
            conversation_state::update_raw(&hub.context, |state| {
                let conv = &mut state["conversations"][key];
                conv["engagedAt"] = json!(0);
                conv["wakeConfig"]["confirmedAt"] = json!(2);
                conv["wakeConfig"]["infinite"] = json!(false);
                conv["wakeConfig"]["sleepUntil"] = json!(future_iso);
                Ok(())
            })
            .unwrap();

            let cfg = hub.context.load_config().unwrap();
            hub.ready.push((key.into(), "atMention".into()));
            for attempt in 1..=(MAX_WAKE_RETRIES + 1) {
                for (at, _) in hub.retries.values_mut() {
                    *at = 0;
                }
                hub.tick("bot", 9001).await.unwrap();
                assert!(hub.active.contains_key(key), "attempt {attempt} must dispatch");
                wait_for_harness_cap_wake(&hub).await;
                hub.tick("bot", 9001).await.unwrap();
                assert_eq!(hub.failures[key], attempt);
                if attempt <= MAX_WAKE_RETRIES {
                    assert!(hub.retries.contains_key(key));
                }
            }

            assert!(hub.retries.is_empty(), "retries must be empty after exhaustion");
            assert_eq!(
                hub.state().unwrap()["conversations"][key]["wakeConfig"]["sleepUntil"],
                json!(future_iso)
            );
            hub.tick("bot", 9001).await.unwrap();
            assert_eq!(
                hub.drivers[key].sched.wc.sleep_until.as_deref(),
                Some(future_iso.as_str()),
                "live driver must adopt preserved deadline after retry exhaustion"
            );
            hub.pump_timers(&cfg, future_ms + 1);
            assert!(
                hub.ready.iter().any(|(k, r)| k == key && r == "timeout"),
                "advancing hub clock past preserved sleepUntil must fire timeout wake"
            );
            hub.tick("bot", 9001).await.unwrap();
            assert!(hub.active.contains_key(key), "preserved timeout wake must dispatch");
            assert_eq!(hub.active[key].reason, "timeout");
            wait_for_harness_cap_wake(&hub).await;
            hub.tick("bot", 9001).await.unwrap();
            for tick in 0..2 {
                hub.tick("bot", 9001).await.unwrap();
                assert!(
                    !hub.active.contains_key(key),
                    "tick {tick}: fired preserved timeout after mention exhaustion must tick clean"
                );
            }

            // Also verify dispatch-prep retry exhaustion re-arms, adopts, and fires timeout.
            hub.ready.clear();
            hub.failures.remove(key);
            conversation_state::update_raw(&hub.context, |state| {
                let conv = &mut state["conversations"][key];
                conv["wakeConfig"]["sleepUntil"] = Value::Null;
                if let Some(wc) = conv["wakeConfig"].as_object_mut() {
                    wc.remove("sleepRetired");
                }
                Ok(())
            })
            .unwrap();
            hub.drivers.get_mut(key).unwrap().sched.wc.sleep_until = None;
            let wake_log = root.0.join("data/logs/rbridge-live-wakes.jsonl");
            let _ = std::fs::remove_file(&wake_log);
            std::fs::create_dir(&wake_log).unwrap();
            hub.ready.push((key.into(), "atMention".into()));
            for attempt in 1..=(MAX_WAKE_RETRIES + 1) {
                for (at, _) in hub.retries.values_mut() {
                    *at = 0;
                }
                hub.tick("bot", 9001).await.unwrap();
                assert_eq!(hub.failures[key], attempt);
            }
            std::fs::remove_dir(&wake_log).unwrap();
            let rearmed_iso = hub.state().unwrap()["conversations"][key]["wakeConfig"]["sleepUntil"]
                .as_str()
                .map(str::to_string)
                .expect("dispatch-prep exhaustion must re-arm sleepUntil");
            let rearmed_ms = crate::wake::parse_iso_ms(&rearmed_iso).unwrap();
            hub.tick("bot", 9001).await.unwrap();
            assert_eq!(
                hub.drivers[key].sched.wc.sleep_until.as_deref(),
                Some(rearmed_iso.as_str()),
                "live driver must adopt re-armed deadline after dispatch-prep exhaustion"
            );
            hub.pump_timers(&cfg, rearmed_ms + 1);
            assert!(
                hub.ready.iter().any(|(k, r)| k == key && r == "timeout"),
                "advancing hub clock past dispatch-prep re-armed sleepUntil must fire timeout wake"
            );
        })
        .await
        .expect("the retry exhaustion fixture must settle");
    }

    async fn tick_after_mode_write(hub: &mut Hub, root: &std::path::Path, doc: &str) {
        let (snapshot, observed) = tokio::sync::oneshot::channel::<tokio::sync::oneshot::Sender<()>>();
        let (finished, observed_finish) = tokio::sync::oneshot::channel();
        hub.tick_snapshot_hook = Some(snapshot);
        hub.collector_finished_hook = Some(observed_finish);
        let change = async {
            let resume = observed.await.unwrap();
            resume.send(()).unwrap();
            std::fs::write(root.join("data/mode.json"), doc).unwrap();
            finished.send(()).unwrap();
        };
        let (result, ()) = tokio::join!(hub.tick("bot", 9001), change);
        result.unwrap();
    }

    #[tokio::test]
    async fn mimic_ingress_settles_a_stale_receipt_before_recording_in_the_new_revision() {
        for (doc, expected) in [
            (r#"{"mode":"closed-agent"}"#, false),
            (r#"{"mode":"mimic","revision":"after"}"#, false),
            (r#"{"mode":"mimic","revision":""}"#, true),
        ] {
            let (root, mut hub, _console) = harness_cap_fixture("mode-ingress", None).await;
            let key = HARNESS_CAP_KEY;
            let mut cfg = hub.context.load_config().unwrap();
            cfg["slang"] = json!({"enabled":false});
            let frame = json!({"post_type":"message","message_type":"group","group_id":420042,"user_id":1001,
                "message_id":29103,"message":[{"type":"text","data":{"text":"fixture"}}]});
            let raw = frame.to_string();
            let ev = serde_json::from_value(frame).unwrap();
            let event = inbound::event_key(key, "message", Some("29103"), &raw);
            let before = hub.state().unwrap();
            let path = root.0.join("data/mode.json");
            let routed = social_state::mode_stamp(&hub.context).unwrap();
            crate::runtime::MODE_READ_TEST_HOOK.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move |_| std::fs::write(&path, doc).unwrap()));
            });
            let result = hub.handle_with_config(cfg, &routed, &ev, &raw, false, 9001, "bot", &HashMap::new(), None).await;
            crate::runtime::MODE_READ_TEST_HOOK.with(|hook| *hook.borrow_mut() = None);
            result.unwrap();
            let after = hub.state().unwrap();
            if expected {
                assert_eq!(after["conversations"][key]["recentMessages"][0]["inboundKey"], event);
            } else {
                assert_eq!(after, before, "a stale ingress reached the new conversation");
                let journal = inbound::Journal::open(&hub.context).unwrap();
                assert_eq!(journal.stage_of(&event).unwrap().as_deref(), Some("handled"));
            }
        }
    }

    #[tokio::test]
    async fn mimic_first_ingress_uses_the_admitted_wake_defaults_under_the_store_gate() {
        let (_root, hub, _console) = harness_cap_fixture("mode-new", None).await;
        let key = "group:420044";
        // Grant the first message without creating a conversation or a wake plan.
        crate::settings::apply(
            &hub.context, "allow.groups", &json!([420042, 420043, 420044]), "administrator", "console",
        ).unwrap();
        let mut cfg = hub.context.load_config().unwrap();
        // Distinguish the admitted wake defaults from a fresh config read.
        cfg["socialV2"]["wake"]["batchWindowMs"] = json!(12_345);
        let stamp = hub.mode_stamp.as_ref().unwrap();
        // The journal admits the event before the publication call.
        let admission = social_state::capture_admission(&hub.context, key).unwrap();
        assert_eq!(&admission.mode, stamp);
        let waits = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let seen = waits.clone();
        crate::runtime::MODE_READ_TEST_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |wait| seen.borrow_mut().push(wait)));
        });
        let stored = social_state::record_mimic_incoming_admitted(
            &hub.context,
            &cfg,
            stamp,
            Some(&admission),
            key,
            "incoming",
            json!({}),
            None,
            |_, _| {},
        );
        crate::runtime::MODE_READ_TEST_HOOK.with(|hook| *hook.borrow_mut() = None);
        assert_eq!(stored.unwrap(), Some(1));
        assert_eq!(*waits.borrow(), [std::time::Duration::ZERO]);
        let state = hub.state().unwrap();
        let wake = &state["conversations"][key]["wakeConfig"];
        assert!(wake.is_object());
        assert_eq!(wake["batchWindowMs"], 12_345);
    }

    #[tokio::test]
    async fn mimic_first_console_wake_rechecks_credentials_without_retrying_mode_under_the_gate() {
        let (_root, hub, _console) = harness_cap_fixture("mode-console-auth", None).await;
        let mut context = hub.context.clone();
        let cfg = context.load_config().unwrap();
        let key = "group:420043";
        conversation_state::update_raw(&context, |state| {
            state["conversations"].as_object_mut().unwrap().remove(key);
            Ok(())
        }).unwrap();
        context.console_authority = Some(crate::console_auth::ConsoleAuthority::Machine {
            token_digest: crate::console_auth::credential_digest(&context.effective_console_token(&cfg)),
        });
        let waits = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let seen = waits.clone();
        crate::runtime::MODE_READ_TEST_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |wait| seen.borrow_mut().push(wait)));
        });
        let queued = social_state::queue_admin_wake(&context, &cfg, key, "fixture", &|_| true);
        crate::runtime::MODE_READ_TEST_HOOK.with(|hook| *hook.borrow_mut() = None);
        assert_eq!(queued.unwrap()["reason"], "bootstrap");
        assert_eq!(*waits.borrow(), [std::time::Duration::from_secs(1), std::time::Duration::ZERO]);
        context.console_authority = Some(crate::console_auth::ConsoleAuthority::Machine { token_digest: [0; 32] });
        let rejected = social_state::queue_admin_wake(&context, &cfg, key, "fixture", &|_| true);
        assert_eq!(rejected.unwrap_err().http_status(), 401);
        assert_eq!(hub.state().unwrap()["conversations"][key]["adminWakes"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn mimic_storage_refuses_an_old_revision_even_for_a_new_conversation() {
        let (root, hub, _console) = harness_cap_fixture("mode-store", None).await;
        let cfg = hub.context.load_config().unwrap();
        let stamp = hub.mode_stamp.as_ref().unwrap();
        let key = "group:420044";
        let admission = social_state::capture_admission(&hub.context, key).unwrap();
        assert_eq!(&admission.mode, stamp);
        let before = hub.state().unwrap();
        std::fs::write(root.0.join("data/mode.json"), r#"{"mode":"mimic","revision":"after"}"#).unwrap();
        let stored = social_state::record_mimic_incoming_admitted(
            &hub.context, &cfg, stamp, Some(&admission), key, "incoming", json!({}), None, |_, _| {},
        ).unwrap();
        assert!(stored.is_none());
        assert_eq!(hub.state().unwrap(), before);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn mimic_sharing_conflict_leaves_manual_and_scheduled_requests_pending() {
        use crate::schedule::{Creator, ItemStatus, NewItem, Repeat, ScheduleStore};
        use std::os::windows::fs::OpenOptionsExt;
        let (root, mut hub, _console) = harness_cap_fixture("mode-share", None).await;
        let cfg = hub.context.load_config().unwrap();
        let key = HARNESS_CAP_KEY;
        let now = crate::now_ms() as i64;
        let store = ScheduleStore::new(&hub.context);
        let item = store.create(NewItem {
            creator: Creator::Owner, conversation: key.into(), text: "fixture".into(),
            at: now - 60_000, repeat: Repeat::Once, target_user_id: None, target_name: None,
        }, now - 120_000).unwrap();
        social_state::queue_admin_wake(&hub.context, &cfg, key, "fixture", &|_| true).unwrap();
        let stamp = hub.mode_stamp.clone().unwrap();
        let locked = std::fs::OpenOptions::new().read(true).share_mode(0)
            .open(root.0.join("data/mode.json")).unwrap();
        assert!(social_state::take_admin_wake(&hub.context, key, &stamp).is_err());
        hub.sync_schedule(&cfg, false, now);
        assert!(store.history(10).unwrap().is_empty());
        assert_eq!(store.item(&item.id).unwrap().unwrap().status, ItemStatus::Active);
        drop(locked);
        assert_eq!(social_state::take_admin_wake(&hub.context, key, &stamp).unwrap().as_deref(), Some("fixture"));
        hub.sync_schedule(&cfg, false, now);
        assert_eq!(store.history(10).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn mimic_manual_and_scheduled_wakes_check_once_without_retry_under_each_gate() {
        use crate::schedule::{Creator, NewItem, Repeat, ScheduleStore};
        let (_root, mut hub, _console) = harness_cap_fixture("mode-claim-wait", None).await;
        let cfg = hub.context.load_config().unwrap();
        let key = HARNESS_CAP_KEY;
        let store = ScheduleStore::new(&hub.context);
        let now = crate::now_ms() as i64;
        for conversation in [key, "group:420043"] {
            store.create(NewItem {
                creator: Creator::Owner, conversation: conversation.into(), text: "fixture".into(),
                at: now - 60_000, repeat: Repeat::Once, target_user_id: None, target_name: None,
            }, now - 120_000).unwrap();
        }
        social_state::queue_admin_wake(&hub.context, &cfg, key, "fixture", &|_| true).unwrap();
        let waits = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let seen = waits.clone();
        crate::runtime::MODE_READ_TEST_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |wait| seen.borrow_mut().push(wait)));
        });
        let stamp = hub.mode_stamp.clone().unwrap();
        let reason = social_state::take_admin_wake(&hub.context, key, &stamp).unwrap();
        hub.sync_schedule(&cfg, false, now);
        let wakes = wake_sm::RuntimeWakeStore::for_mode(&hub.context, &stamp);
        wake_sm::claim_wake(&wakes, key, "atMention", now, None).unwrap();
        crate::runtime::MODE_READ_TEST_HOOK.with(|hook| *hook.borrow_mut() = None);
        assert_eq!(reason.as_deref(), Some("fixture"));
        assert_eq!(store.history(10).unwrap().len(), 2);
        assert_eq!(*waits.borrow(), [std::time::Duration::ZERO; 3]);
    }

    #[tokio::test]
    async fn service_loss_generation_late_inbound_cannot_claim_bootstrap_after_readmission() {
        check_late_wake_claim("readmit", |ctx| {
            for groups in [json!(["group:420043"]), json!([HARNESS_CAP_KEY, "group:420043"])] {
                let (status, reply) = console::admin_request(ctx, "POST", "/api/settings/set", Some(&json!({
                    "setting":"rollout.rustGroups", "value":groups, "confirm":true
                })));
                assert_eq!(status, 200, "{reply}");
            }
        }).await;
    }

    #[tokio::test]
    async fn service_loss_generation_late_inbound_cannot_claim_bootstrap_after_mode_roundtrip() {
        check_late_wake_claim("roundtrip", |ctx| {
            for mode in ["chatonly", "mimic"] {
                social_state::set_mode(ctx, mode, None, None).unwrap();
            }
        }).await;
    }

    #[tokio::test]
    async fn service_loss_generation_delayed_voice_cannot_claim_bootstrap_with_a_replaced_token() {
        check_late_wake_claim("replace", |ctx| {
            social_state::ensure_or_rotate(ctx, HARNESS_CAP_KEY, true).unwrap();
        }).await;
    }

    async fn check_late_wake_claim(label: &str, change: impl FnOnce(&RuntimeContext)) {
        let (root, mut hub) = queued_hub(label).await;
        let _root = CleanupRoot(root);
        let key = HARNESS_CAP_KEY;
        hub.ready.clear();
        hub.awaiting.clear();
        conversation_state::update_raw(&hub.context, |doc| {
            doc["conversations"][key]["bootstrapSent"] = json!(false);
            Ok(())
        }).unwrap();
        let cfg = hub.context.load_config().unwrap();
        let admission = social_state::capture_admission(&hub.context, key).unwrap();
        let event = format!("{key}|message:1");
        let inbound = InboundContext {
            key: key.into(), seq: 1, inbound_key: event.clone(),
            ev: crate::Event {
                post_type: "message".into(), message_type: "group".into(), group_id: Some(420042),
                user_id: Some(1001), admission_key: Some(event.clone()), admission: Some(admission),
                ..Default::default()
            },
            nick: "bot".into(), cards: HashMap::new(), plain: "fixture".into(), body: "fixture".into(),
            quote_self: false, at_self: true, sender: "1001".into(), owner_label: String::new(),
            is_owner: false, owner_qq: String::new(), neutral: false, replayed: false,
        };
        // Live ingress and STT settlement both release their previous gate before this call.
        let old = hub.state().unwrap();
        change(&hub.context);
        let current = hub.state().unwrap();
        let conv = &current["conversations"][key];
        assert_ne!(conv["agentToken"], old["conversations"][key]["agentToken"]);
        assert_ne!(conv["bootstrapSent"], true);
        assert!(social_state::mimic_admitted(&hub.context.load_config().unwrap(), key));
        // An intervening reset can also occur before ingress reads the conversation back.
        let observed = if label == "replace" { &old["conversations"][key] } else { conv };
        hub.evaluate_inbound_wake(&cfg, observed, false, &inbound, 2000).await.unwrap();
        assert_eq!(hub.state().unwrap(), current, "stale input spent the new generation's bootstrap");
        assert!(hub.ready.is_empty() && hub.awaiting.is_empty());
        let stage = hub.journal.run(move |j| j.stage_of(&event)).await.unwrap();
        assert_eq!(stage.as_deref(), Some("handled"));
        assert!(social_state::claim_first_wake(&hub.context, &cfg, key).unwrap());
        hub.journal.drain().await;
        drop(hub);
    }

    #[tokio::test]
    async fn service_loss_replay_cannot_consume_a_due_owner_reminder_from_a_stale_tick() {
        use crate::schedule::{Creator, ItemStatus, NewItem, Repeat, ScheduleStore};
        let (root, mut hub) = queued_hub("stale-service-reminder").await;
        let _root = CleanupRoot(root);
        hub.ready.clear();
        hub.awaiting.clear();
        let key = HARNESS_CAP_KEY;
        let old = hub.context.load_config().unwrap();
        let now = crate::now_ms() as i64;
        let store = ScheduleStore::new(&hub.context);
        let item = store.create(NewItem {
            creator: Creator::Owner, conversation: key.into(), text: "fixture".into(),
            at: now - 60_000, repeat: Repeat::Once, target_user_id: None, target_name: None,
        }, now - 120_000).unwrap();
        crate::settings::apply(&hub.context, "rollout.rustGroups", &json!(["group:420043"]), "administrator", "console").unwrap();
        hub.sync_schedule(&old, false, now);
        assert!(store.history(10).unwrap().is_empty(), "withdrawn owner reminder was marked delivered");
        assert_eq!(store.item(&item.id).unwrap().unwrap().status, ItemStatus::Active);
        assert!(hub.ready.is_empty());
        crate::settings::apply(&hub.context, "rollout.rustGroups", &json!([key,"group:420043"]), "administrator", "console").unwrap();
        let fresh = hub.context.load_config().unwrap();
        crate::settings::OVERLAY_SNAPSHOT_SQL_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(|_| Err(rusqlite::Error::InvalidQuery)));
        });
        hub.sync_schedule(&fresh, false, now);
        crate::settings::OVERLAY_SNAPSHOT_SQL_HOOK.with(|hook| hook.borrow_mut().take());
        assert!(store.history(10).unwrap().is_empty(), "unverified authority consumed the reminder");
        assert!(hub.ready.is_empty());
        {
            let _social = social_state::acquire_gate(&hub.context).unwrap();
            hub.sync_schedule(&fresh, false, now);
        }
        {
            let _schedule = hub.context.open_locked_file(RuntimeArea::Data, "locks/schedule.lock").unwrap();
            hub.sync_schedule(&fresh, false, now);
        }
        assert!(store.history(10).unwrap().is_empty(), "lock contention consumed the reminder");
        for pause in [json!(true), json!("unreadable")] {
            conversation_state::update_raw(&hub.context, |doc| {
                doc["paused"] = pause;
                Ok(())
            }).unwrap();
            hub.sync_schedule(&fresh, false, now);
            assert!(store.history(10).unwrap().is_empty());
        }
        conversation_state::update_raw(&hub.context, |doc| {
            doc["paused"] = json!(false);
            Ok(())
        }).unwrap();
        store.set_item_paused(&item.id, true).unwrap();
        crate::settings::OVERLAY_SNAPSHOT_SQL_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(|_| panic!("no due item should read policy")));
        });
        hub.sync_schedule(&fresh, false, now);
        crate::settings::OVERLAY_SNAPSHOT_SQL_HOOK.with(|hook| hook.borrow_mut().take());
        assert!(store.history(10).unwrap().is_empty());
        assert!(hub.ready.is_empty());
        store.set_item_paused(&item.id, false).unwrap();
        hub.sync_schedule(&fresh, false, now);
        assert_eq!(hub.ready, [(key.to_string(), format!("reminder:{}", item.id))]);
        hub.ready.clear();
        hub.sync_schedule(&fresh, false, now);
        assert_eq!(store.history(10).unwrap().len(), 1);
        assert_eq!(store.item(&item.id).unwrap().unwrap().status, ItemStatus::Done);
        assert!(hub.ready.is_empty(), "a claimed one-shot fired twice");
        hub.journal.drain().await;
        drop(hub);
    }

    #[tokio::test]
    async fn mimic_stale_tick_leaves_due_reminders_for_the_next_revision() {
        use crate::schedule::{Creator, ItemStatus, NewItem, Repeat, ScheduleStore};
        let (root, mut hub, _console) = harness_cap_fixture("mode-reminder", None).await;
        let key = HARNESS_CAP_KEY;
        let store = ScheduleStore::new(&hub.context);
        let now = crate::now_ms() as i64;
        let item = store.create(NewItem {
            creator: Creator::Owner, conversation: key.into(), text: "fixture".into(),
            at: now - 60_000, repeat: Repeat::Once, target_user_id: None, target_name: None,
        }, now - 120_000).unwrap();
        tick_after_mode_write(&mut hub, &root.0, r#"{"mode":"mimic","revision":"after"}"#).await;
        assert!(store.history(10).unwrap().is_empty());
        assert_eq!(store.item(&item.id).unwrap().unwrap().status, ItemStatus::Active);
        let gate = crate::turn_engine::turn_gate(&hub.context, key).await.unwrap();
        hub.tick("bot", 9001).await.unwrap();
        assert_eq!(store.history(10).unwrap().len(), 1);
        let active = hub.active.remove(key).unwrap();
        assert_eq!(active.reason, format!("reminder:{}", item.id));
        active.task.abort();
        let _ = active.task.await;
        drop(gate);
    }

    #[tokio::test]
    async fn mimic_stale_tick_a12_joint_due_reminder_during_mode_roundtrip() {
        use crate::schedule::{Creator, ItemStatus, NewItem, PendingApprovalRequest, Repeat, ScheduleStore};

        let (root, hub, _console) = harness_cap_fixture("a12-joint-mode-rem", None).await;
        let key = HARNESS_CAP_KEY;
        let store = ScheduleStore::new(&hub.context);
        let now = crate::now_ms() as i64;
        let due = store
            .create(
                NewItem {
                    creator: Creator::Owner,
                    conversation: key.into(),
                    text: "joint due reminder".into(),
                    at: now - 60_000,
                    repeat: Repeat::Once,
                    target_user_id: None,
                    target_name: None,
                },
                now - 120_000,
            )
            .unwrap();
        let old_approval = store
            .request_group_approval(
                PendingApprovalRequest::Create(NewItem {
                    creator: Creator::Her,
                    conversation: key.into(),
                    text: "old pending approval".into(),
                    at: now + 3_600_000,
                    repeat: Repeat::Once,
                    target_user_id: None,
                    target_name: None,
                }),
                now,
            )
            .unwrap();

        // Hold the nonblocking schedule lock across departure from Mimic and return before maintenance.
        // Mode files publish while local reminder settlement defers until the lock clears.
        let lock = hub
            .context
            .open_locked_file(crate::runtime::RuntimeArea::Data, "locks/schedule.lock")
            .unwrap();
        assert!(social_state::set_mode(&hub.context, "chatonly", None, None).is_err());
        assert_eq!(social_state::mode_stamp(&hub.context).unwrap().mode, crate::config::Mode::ChatOnly);
        assert!(social_state::set_mode(&hub.context, "mimic", None, None).is_err());
        let returned_stamp = social_state::mode_stamp(&hub.context).unwrap();
        assert_eq!(returned_stamp.mode, crate::config::Mode::Mimic);
        assert!(returned_stamp.reminder_retirement.is_some());
        drop(lock);

        // 1. Stale tick carrying pre-departure ModeStamp leaves the reminder due.
        let stale_stamp = hub.mode_stamp.clone().unwrap();
        let stale_zone = crate::local_time::configured_zone(&hub.context.load_config().unwrap());
        let stale_claimed = store
            .claim_due_with(
                now,
                &stale_zone,
                || {
                    let current = social_state::mode_stamp(&hub.context).ok()?;
                    (current == stale_stamp).then_some(((), current))
                },
                |_, _| true,
            )
            .unwrap();
        assert!(stale_claimed.is_empty(), "stale ModeStamp must not claim due reminder");
        assert_eq!(store.item(&due.id).unwrap().unwrap().status, ItemStatus::Active);
        assert!(store.history(10).unwrap().is_empty());

        // 2. Service-denied tick with current ModeStamp leaves the reminder due.
        let denied_cfg = json!({"rollout": {"enabled": true, "rustGroups": []}});
        let denied_claimed = store
            .claim_due_with(
                now,
                &stale_zone,
                || Some((denied_cfg.clone(), returned_stamp.clone())),
                social_state::mimic_admitted,
            )
            .unwrap();
        assert!(denied_claimed.is_empty(), "service-denied tick must not claim due reminder");
        assert_eq!(store.item(&due.id).unwrap().unwrap().status, ItemStatus::Active);
        assert!(store.history(10).unwrap().is_empty());

        // Create a newer owner action after return before authorized claim runs.
        let newer_owner = store
            .create(
                NewItem {
                    creator: Creator::Owner,
                    conversation: key.into(),
                    text: "newer owner reminder".into(),
                    at: now + 7_200_000,
                    repeat: Repeat::Once,
                    target_user_id: None,
                    target_name: None,
                },
                now,
            )
            .unwrap();

        // 3. First authorized tick retires old pending approval and claims due reminder once.
        let first_claimed = store
            .claim_due_with(
                now,
                &stale_zone,
                || Some((hub.context.load_config().unwrap(), returned_stamp.clone())),
                social_state::mimic_admitted,
            )
            .unwrap();
        assert_eq!(first_claimed.len(), 1);
        assert_eq!(first_claimed[0].id, due.id);
        assert_eq!(store.item(&due.id).unwrap().unwrap().status, ItemStatus::Done);
        assert!(
            store.pending_approval(&old_approval.id).unwrap().is_none(),
            "old pending approval must stay retired by reminderRetirement"
        );
        assert_eq!(
            store.item(&newer_owner.id).unwrap().unwrap().status,
            ItemStatus::Active,
            "newer owner action must survive retirement"
        );

        // 4. Second authorized tick claims nothing.
        let second_claimed = store
            .claim_due_with(
                now,
                &stale_zone,
                || Some((hub.context.load_config().unwrap(), returned_stamp)),
                social_state::mimic_admitted,
            )
            .unwrap();
        assert!(second_claimed.is_empty());
        assert_eq!(store.history(10).unwrap().len(), 1);
        let _ = root;
    }

    #[tokio::test]
    async fn mimic_stale_tick_leaves_manual_wakes_for_the_next_revision() {
        let (root, mut hub, _console) = harness_cap_fixture("mode-manual", None).await;
        let key = HARNESS_CAP_KEY;
        let cfg = hub.context.load_config().unwrap();
        social_state::queue_admin_wake(&hub.context, &cfg, key, "fixture", &|_| true).unwrap();
        tick_after_mode_write(&mut hub, &root.0, r#"{"mode":"mimic","revision":"after"}"#).await;
        assert_eq!(hub.state().unwrap()["conversations"][key]["adminWakes"][0]["reason"], "fixture");
        let gate = crate::turn_engine::turn_gate(&hub.context, key).await.unwrap();
        hub.tick("bot", 9001).await.unwrap();
        assert!(hub.state().unwrap()["conversations"][key]["adminWakes"].is_null());
        let active = hub.active.remove(key).unwrap();
        assert_eq!(active.reason, "fixture");
        active.task.abort();
        let _ = active.task.await;
        drop(gate);
    }

    #[tokio::test]
    async fn mimic_durable_claim_checks_the_adopted_revision_under_the_store_gate() {
        let (root, hub, _console) = harness_cap_fixture("mode-claim", None).await;
        let key = HARNESS_CAP_KEY;
        let store = wake_sm::RuntimeWakeStore::for_mode(&hub.context, hub.mode_stamp.as_ref().unwrap());
        let before = hub.state().unwrap();
        let path = root.0.join("data/mode.json");
        std::fs::write(&path, r#"{"mode":"mimic","revision":"after"}"#).unwrap();
        let err = wake_sm::claim_wake(&store, key, "atMention", 100, None).unwrap_err();
        assert_eq!(err.message(), social_state::WAKE_SUSPENDED);
        assert_eq!(hub.state().unwrap(), before);
        std::fs::write(&path, r#"{"mode":"mimic","revision":""}"#).unwrap();
        wake_sm::claim_wake(&store, key, "atMention", 100, None).unwrap();
    }

    #[tokio::test]
    async fn mimic_queued_wake_requires_the_original_revision_at_dispatch() {
        for (doc, dispatch) in [
            (r#"{"mode":"mimic","revision":""}"#, true),
            (r#"{"mode":"mimic","revision":"after"}"#, false),
        ] {
            let (root, mut hub, _console) = harness_cap_fixture("mode-dispatch", None).await;
            let key = HARNESS_CAP_KEY;
            let gate = crate::turn_engine::turn_gate(&hub.context, key).await.unwrap();
            hub.ready.push((key.into(), "atMention".into()));
            tick_after_mode_write(&mut hub, &root.0, doc).await;
            let started = hub.active.contains_key(key);
            if let Some(active) = hub.active.remove(key) {
                active.task.abort();
                let _ = active.task.await;
            }
            drop(gate);
            assert_eq!(started, dispatch, "queued work must belong to the current mode epoch");
            if !dispatch {
                assert!(hub.ready.is_empty() && !hub.drivers.contains_key(key));
            }
        }
    }

    #[tokio::test]
    async fn mimic_collector_cannot_retire_or_replay_a_stale_revision() {
        let (root, mut hub, _console) = harness_cap_fixture("mode-collector", None).await;
        let key = HARNESS_CAP_KEY;
        let now = crate::turn_ledger::now_ms();
        let due = crate::sticker::iso_at(now - 1000);
        conversation_state::update_raw(&hub.context, |state| {
            let wc = &mut state["conversations"][key]["wakeConfig"];
            wc["confirmedAt"] = json!(2);
            wc["infinite"] = json!(false);
            wc["sleepUntil"] = json!(due);
            Ok(())
        }).unwrap();
        let (previous, token) = social_state::claim_reserved2_wake(&hub.context, key, "timeout", now, None).unwrap();
        let control = turn_engine::TurnControl::default_harness();
        control.set_route(turn_engine::TurnRoute::ExpiredBeforeAdmission);
        hub.active.insert(key.into(), Active {
            task: tokio::spawn(async { turn_engine::TurnOutcome::test_cancelled("expired") }),
            inbound: Vec::new(), reason: "timeout".into(), previous, at: now, token,
            mode_stamp: hub.mode_stamp.clone(), control,
        });
        wait_for_harness_cap_wake(&hub).await;
        let driver = hub.drivers.get_mut(key).unwrap();
        driver.sched.prompt_running = true;
        driver.sched.turn_started_at = Some(now);
        driver.apply(session::Input::Message { reason: "nameMention".into(), seq: 2, at_ms: now });
        tick_after_mode_write(&mut hub, &root.0, r#"{"mode":"reserved2","revision":"after"}"#).await;
        let state = hub.state().unwrap();
        let wc = &state["conversations"][key]["wakeConfig"];
        assert_eq!(wc["sleepUntil"], due, "a stale collector cannot retire the current deadline");
        assert_ne!(wc["sleepRetired"], true);
        assert!(!hub.drivers.contains_key(key) && hub.ready.is_empty());
        assert!(!hub.active.contains_key(key), "buffered traffic must not be replayed");
    }

    #[tokio::test]
    async fn mimic_alias_preserves_the_live_driver_until_revision_changes() {
        let (root, mut hub, _console) = harness_cap_fixture("mode-alias", None).await;
        let cfg = hub.context.load_config().unwrap();
        let path = root.0.join("data/mode.json");
        let key = HARNESS_CAP_KEY;
        assert!(hub.drivers.contains_key(key));
        std::fs::write(&path, r#"{ "mode":"mimic", "closedAgentPreset":"unused", "revision":"" }"#).unwrap();
        hub.adopt_mode(&cfg, 9001).await.unwrap();
        assert!(hub.drivers.contains_key(key), "canonicalizing an alias interrupted the driver");
        std::fs::write(&path, r#"{"mode":"reserved2","revision":"changed"}"#).unwrap();
        hub.adopt_mode(&cfg, 9002).await.unwrap();
        assert!(!hub.drivers.contains_key(key), "a changed revision must retire the driver");
    }

    #[tokio::test]
    async fn ticket297_adopt_mode_uses_single_snapshot() {
        struct ClearModeHook;
        impl Drop for ClearModeHook {
            fn drop(&mut self) {
                crate::runtime::MODE_READ_TEST_HOOK.with(|hook| *hook.borrow_mut() = None);
            }
        }

        let (root, mut hub, _console) = harness_cap_fixture("harness-cap-adopt-mode-snapshot", None).await;
        let key = HARNESS_CAP_KEY;
        let cfg = hub.context.load_config().unwrap();
        hub.tick("bot", 9001).await.unwrap();
        assert!(hub.drivers.contains_key(key));

        hub.rearm_pending.insert(
            key.into(),
            (
                100,
                "atMention".into(),
                json!({"wakeConfig":{"confirmedAt":2,"infinite":false,"sleepUntil":null}}),
                "tok".into(),
            ),
        );
        let mode_path = root.0.join("data/mode.json");
        let mode_path_hook = mode_path.clone();
        let mut flipped = false;
        let _clear = ClearModeHook;
        crate::runtime::MODE_READ_TEST_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |_| {
                if !flipped {
                    flipped = true;
                    std::fs::write(&mode_path_hook, "{bad").unwrap();
                }
            }));
        });

        let first = hub.adopt_mode(&cfg, 9001).await;
        assert!(first.is_ok(), "first read saw valid mode.json snapshot: {first:?}");
        assert!(
            hub.rearm_pending.contains_key(key) && hub.drivers.contains_key(key),
            "single-snapshot adopt_mode must not drop_everything when mode.json changes after read"
        );

        let second = hub.adopt_mode(&cfg, 9001).await;
        assert!(second.is_err(), "subsequent read of malformed mode.json must fail closed");
        assert!(
            hub.rearm_pending.contains_key(key) && hub.drivers.contains_key(key),
            "malformed mode.json must fail closed without calling drop_everything"
        );
    }

    #[tokio::test]
    async fn ticket297_exhausted_timeout_does_not_loop_every_tick() {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let (_root, mut hub, console) = harness_cap_fixture("harness-cap-exhaust-timeout", None).await;
            drop(console);
            let key = HARNESS_CAP_KEY;
            let due_ms = (crate::now_ms() as i64) - 1_000;
            let due_iso = crate::sticker::iso_at(due_ms);
            conversation_state::update_raw(&hub.context, |state| {
                let conv = &mut state["conversations"][key];
                conv["engagedAt"] = json!(0);
                conv["wakeConfig"]["confirmedAt"] = json!(2);
                conv["wakeConfig"]["infinite"] = json!(false);
                conv["wakeConfig"]["sleepUntil"] = json!(due_iso);
                Ok(())
            })
            .unwrap();

            for attempt in 1..=(MAX_WAKE_RETRIES + 1) {
                for (at, _) in hub.retries.values_mut() {
                    *at = 0;
                }
                hub.tick("bot", 9001).await.unwrap();
                assert!(hub.active.contains_key(key), "attempt {attempt} must dispatch");
                assert_eq!(hub.active[key].reason, "timeout");
                wait_for_harness_cap_wake(&hub).await;
                hub.tick("bot", 9001).await.unwrap();
                assert_eq!(hub.failures[key], attempt);
                if attempt <= MAX_WAKE_RETRIES {
                    assert!(hub.retries.contains_key(key));
                }
            }

            assert!(hub.retries.is_empty(), "retries must be empty after exhaustion");
            for tick in 0..3 {
                hub.tick("bot", 9001).await.unwrap();
                assert!(
                    !hub.active.contains_key(key),
                    "tick {tick}: exhausted timeout wake must not loop every tick"
                );
            }
        })
        .await
        .expect("the exhausted timeout fixture must settle");
    }

    #[tokio::test]
    async fn ticket297_transient_completion_error_recovers_consumed_timeout() {
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            let (root, mut hub, console) = harness_cap_fixture("harness-cap-transient-timeout", None).await;
            let key = HARNESS_CAP_KEY;
            let due_ms = (crate::now_ms() as i64) - 1_000;
            let due_iso = crate::sticker::iso_at(due_ms);
            conversation_state::update_raw(&hub.context, |state| {
                let conv = &mut state["conversations"][key];
                conv["engagedAt"] = json!(0);
                conv["wakeConfig"]["confirmedAt"] = json!(2);
                conv["wakeConfig"]["infinite"] = json!(false);
                conv["wakeConfig"]["sleepUntil"] = json!(due_iso);
                Ok(())
            })
            .unwrap();

            hub.tick("bot", 9001).await.unwrap();
            assert!(hub.active.contains_key(key), "timeout wake must dispatch");
            assert_eq!(hub.active[key].reason, "timeout");
            assert_eq!(
                hub.active[key].previous["wakeConfig"]["sleepUntil"],
                json!(due_iso)
            );
            let _task = CancelHarnessCapFixture(hub.active[key].task.abort_handle());

            // Wait until pipeline.rs reaches wake-snapshot, proving consume_reserved2_deadline already cleared sleepUntil.
            let (snapshot, _) = harness_cap_request(&console, "/api/socialV2/wake-snapshot").await;
            assert_eq!(
                hub.state().unwrap()["conversations"][key]["wakeConfig"]["sleepUntil"],
                Value::Null,
                "pre-submit consume_reserved2_deadline must clear sleepUntil before failing"
            );
            drop(snapshot);
            drop(console);
            wait_for_harness_cap_wake(&hub).await;
            assert!(
                hub.active[key].route() != turn_engine::TurnRoute::ExpiredBeforeAdmission
            );

            let social_path = root.0.join("data/social-v2.json");
            let social_backup = root.0.join("data/social-v2.json.bak");
            let (snap_tx, snap_rx) = tokio::sync::oneshot::channel::<tokio::sync::oneshot::Sender<()>>();
            let (fin_tx, fin_rx) = tokio::sync::oneshot::channel();
            hub.tick_snapshot_hook = Some(snap_tx);
            hub.collector_finished_hook = Some(fin_rx);
            let social_path_task = social_path.clone();
            let social_backup_task = social_backup.clone();
            let inject = tokio::spawn(async move {
                let done = snap_rx.await.unwrap();
                done.send(()).unwrap();
                for _ in 0..3 {
                    tokio::task::yield_now().await;
                }
                std::fs::rename(&social_path_task, &social_backup_task).unwrap();
                fin_tx.send(()).unwrap();
            });

            hub.tick("bot", 9001).await.unwrap();
            inject.await.unwrap();
            assert!(!social_path.exists(), "transient fault must hide social-v2.json during completion");

            std::fs::rename(&social_backup, &social_path).unwrap();
            hub.tick("bot", 9001).await.unwrap();
            assert!(
                hub.state().unwrap()["conversations"][key]["wakeConfig"]["sleepUntil"]
                    .as_str()
                    .and_then(crate::wake::parse_iso_ms)
                    .is_some(),
                "next tick must repair consumed timeout sleepUntil after transient completion read error"
            );
            assert!(
                hub.drivers[key].sched.wc.sleep_until.is_some(),
                "live driver must adopt repaired sleep_until after transient completion read error"
            );
        })
        .await
        .expect("the transient timeout completion fixture must settle");
    }

    #[tokio::test]
    async fn ticket297_restart_does_not_rearm_retired_expired_timeout() {
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            let (_root, mut hub, _console) = harness_cap_fixture("harness-cap-retired-restart", None).await;
            let key = HARNESS_CAP_KEY;
            let due_ms = crate::parity_clock::now_ms() - 1_000;
            let due_iso = crate::sticker::iso_at(due_ms);

            // Seed an earlier terminal reserved2 harness turn T1 in the same confirmedAt epoch.
            let rec1 = crate::turn_ledger::Recorder::begin_reserved2(
                &hub.context,
                key,
                "harness",
                "timeout",
                "tok-epoch",
                &[],
            )
            .unwrap();
            rec1.wake_claim(&json!({
                "at": 100,
                "previous": {
                    "wakeConfig": {
                        "confirmedAt": 2,
                        "infinite": false,
                        "sleepUntil": due_iso
                    }
                }
            }))
            .unwrap();
            rec1.end_reconciled("completed", "completed").unwrap();

            conversation_state::update_raw(&hub.context, |state| {
                let conv = &mut state["conversations"][key];
                conv["engagedAt"] = json!(0);
                conv["wakeConfig"]["confirmedAt"] = json!(2);
                conv["wakeConfig"]["infinite"] = json!(false);
                conv["wakeConfig"]["sleepUntil"] = json!(due_iso);
                Ok(())
            })
            .unwrap();

            let cfg = hub.context.load_config().unwrap();
            let gate = crate::turn_engine::turn_gate(&hub.context, key).await.unwrap();
            hub.tick("bot", 9001).await.unwrap();
            assert_eq!(hub.active[key].reason, "timeout");
            let _task = CancelHarnessCapFixture(hub.active[key].task.abort_handle());
            let cap = hub.drivers[key].sched.turn_cap_at().unwrap();
            hub.pump_timers(&cfg, cap);
            assert!(hub.active[key].route() == turn_engine::TurnRoute::ExpiredBeforeAdmission);
            drop(gate);
            wait_for_harness_cap_wake(&hub).await;

            hub.tick("bot", 9001).await.unwrap();
            assert!(
                hub.state().unwrap()["conversations"][key]["wakeConfig"]["sleepUntil"].is_null(),
                "ExpiredBeforeAdmission timeout must retire sleepUntil to null"
            );

            let turns = crate::turn_ledger::read_turns(&hub.context).unwrap();
            assert_eq!(turns.len(), 1, "ExpiredBeforeAdmission must not write a begun turn");
            let cutoff = crate::turn_ledger::now_ms() + 1_000;
            let mut done = HashSet::new();
            assert!(crate::turn_recovery::rearm_startup_terminal_sleeps(
                &hub.context,
                &cfg,
                &turns,
                cutoff,
                &HashSet::new(),
                &mut done,
            ));
            let state = hub.state().unwrap();
            assert!(
                state["conversations"][key]["wakeConfig"]["sleepUntil"].is_null(),
                "restart recovery must not re-arm a deliberately retired expired timeout"
            );
        })
        .await
        .expect("the retired restart fixture must settle");
    }

    #[tokio::test]
    async fn ticket297_exhausted_zero_delay_timeout_does_not_loop() {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let (_root, mut hub, console) = harness_cap_fixture("harness-cap-zero-delay-exhaust", None).await;
            drop(console);
            let key = HARNESS_CAP_KEY;
            let mut cfg = hub.context.load_config().unwrap();
            cfg["socialV2"]["wake"]["sleepMinMs"] = json!(0);
            cfg["socialV2"]["wake"]["sleepMaxMs"] = json!(0);
            cfg["socialV2"]["wake"]["recommendedSleepMinMs"] = json!(0);
            cfg["socialV2"]["wake"]["recommendedSleepMaxMs"] = json!(0);
            hub.context.write_atomic(RuntimeArea::Config, "config.json", cfg.to_string().as_bytes()).unwrap();

            let due_ms = (crate::now_ms() as i64) - 1_000;
            let due_iso = crate::sticker::iso_at(due_ms);
            conversation_state::update_raw(&hub.context, |state| {
                let conv = &mut state["conversations"][key];
                conv["engagedAt"] = json!(0);
                conv["wakeConfig"]["confirmedAt"] = json!(2);
                conv["wakeConfig"]["infinite"] = json!(false);
                conv["wakeConfig"]["sleepUntil"] = json!(due_iso);
                Ok(())
            })
            .unwrap();

            for attempt in 1..=(MAX_WAKE_RETRIES + 1) {
                for (at, _) in hub.retries.values_mut() {
                    *at = 0;
                }
                hub.tick("bot", 9001).await.unwrap();
                assert!(hub.active.contains_key(key), "attempt {attempt} must dispatch");
                assert_eq!(hub.active[key].reason, "timeout");
                wait_for_harness_cap_wake(&hub).await;
                hub.tick("bot", 9001).await.unwrap();
                assert_eq!(hub.failures[key], attempt);
            }

            assert!(hub.retries.is_empty(), "retries must be empty after exhaustion");
            let state = hub.state().unwrap();
            assert!(
                state["conversations"][key]["wakeConfig"]["sleepUntil"].is_null(),
                "exhausted zero-delay timeout must retire sleepUntil to null"
            );
            for tick in 0..3 {
                hub.tick("bot", 9001).await.unwrap();
                assert!(
                    !hub.active.contains_key(key),
                    "tick {tick}: exhausted zero-delay timeout wake must not loop"
                );
            }
        })
        .await
        .expect("the zero-delay exhausted timeout fixture must settle");
    }

    #[tokio::test]
    async fn ticket297_dispatch_prep_exhausted_timeout_transient_failure_retires_atomically() {
        struct ClearAppendHook;
        impl Drop for ClearAppendHook {
            fn drop(&mut self) {
                crate::runtime::APPEND_IO_TEST_HOOK.with(|hook| *hook.borrow_mut() = None);
            }
        }

        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            let (root, mut hub, console) = harness_cap_fixture("harness-cap-atomic-prep-retire", None).await;
            drop(console);
            let key = HARNESS_CAP_KEY;
            let due_ms = (crate::now_ms() as i64) - 1_000;
            let due_iso = crate::sticker::iso_at(due_ms);
            conversation_state::update_raw(&hub.context, |state| {
                let conv = &mut state["conversations"][key];
                conv["engagedAt"] = json!(0);
                conv["wakeConfig"]["confirmedAt"] = json!(2);
                conv["wakeConfig"]["infinite"] = json!(false);
                conv["wakeConfig"]["sleepUntil"] = json!(due_iso);
                Ok(())
            })
            .unwrap();

            let wake_log = root.0.join("data/logs/rbridge-live-wakes.jsonl");
            let _ = std::fs::remove_file(&wake_log);
            std::fs::create_dir(&wake_log).unwrap();

            for attempt in 1..=MAX_WAKE_RETRIES {
                for (at, _) in hub.retries.values_mut() {
                    *at = 0;
                }
                hub.tick("bot", 9001).await.unwrap();
                assert_eq!(hub.failures[key], attempt);
            }

            std::fs::remove_dir(&wake_log).unwrap();
            let social_path = root.0.join("data/social-v2.json");
            let social_backup = root.0.join("data/social-v2.json.bak");
            let social_path_hook = social_path.clone();
            let social_backup_hook = social_backup.clone();
            let mut fired = false;
            let _clear = ClearAppendHook;
            crate::runtime::APPEND_IO_TEST_HOOK.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move |stage| {
                    if stage == "open" && !fired {
                        fired = true;
                        std::fs::copy(&social_path_hook, &social_backup_hook)?;
                        std::fs::write(&social_path_hook, "{bad")?;
                        return Err(std::io::Error::other("injected wake log and social-v2 transient fault"));
                    }
                    Ok(())
                }));
            });

            for (at, _) in hub.retries.values_mut() {
                *at = 0;
            }
            hub.tick("bot", 9001).await.unwrap();
            assert_eq!(hub.failures[key], MAX_WAKE_RETRIES + 1);
            assert!(hub.state().is_err(), "transient fault must leave social-v2.json unreadable during exhaustion");

            std::fs::write(&social_path, std::fs::read(&social_backup).unwrap()).unwrap();
            hub.tick("bot", 9001).await.unwrap();

            let state = hub.state().unwrap();
            let wc = &state["conversations"][key]["wakeConfig"];
            assert!(
                wc["sleepUntil"].is_null(),
                "drained atomic rollback-and-retire must clear exhausted timeout sleepUntil to null, got {wc}"
            );
            assert!(
                wc["lastWakeAt"].is_null(),
                "drained atomic rollback-and-retire must roll back lastWakeAt, got {wc}"
            );
            assert!(!hub.wake_sm.has_pending_rollback(), "pending wake rollback must drain at top of tick");
            assert!(hub.rearm_pending.is_empty(), "exhausted timeout must not queue rearm_pending");
            for tick in 0..2 {
                hub.tick("bot", 9001).await.unwrap();
                assert!(
                    !hub.active.contains_key(key),
                    "tick {tick}: retired exhausted timeout must not re-fire"
                );
            }
        })
        .await
        .expect("the atomic dispatch-prep timeout retirement fixture must settle");
    }

    #[tokio::test]
    async fn ticket297_restart_does_not_rearm_timeout_consumed_before_admission_cap() {
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            let (_root, mut hub, _console) = harness_cap_fixture("harness-cap-consumed-retire", None).await;
            let key = HARNESS_CAP_KEY;
            let due_ms = crate::parity_clock::now_ms() - 1_000;
            let due_iso = crate::sticker::iso_at(due_ms);

            // Seed an earlier terminal reserved2 harness turn T1 in the same confirmedAt epoch.
            let rec1 = crate::turn_ledger::Recorder::begin_reserved2(
                &hub.context,
                key,
                "harness",
                "timeout",
                "tok-epoch",
                &[],
            )
            .unwrap();
            rec1.wake_claim(&json!({
                "at": 100,
                "previous": {
                    "wakeConfig": {
                        "confirmedAt": 2,
                        "infinite": false,
                        "sleepUntil": due_iso
                    }
                }
            }))
            .unwrap();
            rec1.end_reconciled("completed", "completed").unwrap();

            conversation_state::update_raw(&hub.context, |state| {
                let conv = &mut state["conversations"][key];
                conv["engagedAt"] = json!(0);
                conv["wakeConfig"]["confirmedAt"] = json!(2);
                conv["wakeConfig"]["infinite"] = json!(false);
                conv["wakeConfig"]["sleepUntil"] = json!(due_iso);
                Ok(())
            })
            .unwrap();

            let cfg = hub.context.load_config().unwrap();
            let gate = crate::turn_engine::turn_gate(&hub.context, key).await.unwrap();
            hub.tick("bot", 9001).await.unwrap();
            assert_eq!(hub.active[key].reason, "timeout");
            let _task = CancelHarnessCapFixture(hub.active[key].task.abort_handle());

            // Simulate pipeline.rs:1185 consuming sleepUntil to null before ExpiredBeforeAdmission fires.
            let at = hub.active[key].at;
            let previous = hub.active[key].previous.clone();
            let token = social_state::token(&hub.context, key).unwrap().unwrap();
            social_state::consume_reserved2_deadline(&hub.context, key, &token, at, &previous).unwrap();
            assert!(
                hub.state().unwrap()["conversations"][key]["wakeConfig"]["sleepUntil"].is_null(),
                "precondition: consume_reserved2_deadline clears sleepUntil to null"
            );

            let cap = hub.drivers[key].sched.turn_cap_at().unwrap();
            hub.pump_timers(&cfg, cap);
            assert!(hub.active[key].route() == turn_engine::TurnRoute::ExpiredBeforeAdmission);
            drop(gate);
            wait_for_harness_cap_wake(&hub).await;

            hub.tick("bot", 9001).await.unwrap();
            let post_tick = hub.state().unwrap();
            let post_wc = &post_tick["conversations"][key]["wakeConfig"];
            assert!(
                post_wc["sleepUntil"].is_null(),
                "ExpiredBeforeAdmission timeout must keep sleepUntil null, got {post_wc}"
            );
            assert_eq!(
                post_wc["sleepRetired"],
                json!(true),
                "ExpiredBeforeAdmission timeout must set sleepRetired even when sleepUntil was already consumed, got {post_wc}"
            );

            let turns = crate::turn_ledger::read_turns(&hub.context).unwrap();
            assert_eq!(turns.len(), 1, "ExpiredBeforeAdmission must not write a begun turn");
            let cutoff = crate::turn_ledger::now_ms() + 1_000;
            let mut done = HashSet::new();
            assert!(crate::turn_recovery::rearm_startup_terminal_sleeps(
                &hub.context,
                &cfg,
                &turns,
                cutoff,
                &HashSet::new(),
                &mut done,
            ));
            let state = hub.state().unwrap();
            let wc = &state["conversations"][key]["wakeConfig"];
            assert!(
                wc["sleepUntil"].is_null(),
                "restart recovery must not re-arm a timeout consumed before ExpiredBeforeAdmission, got {wc}"
            );
            assert_eq!(
                wc["sleepRetired"],
                json!(true),
                "restart recovery must preserve sleepRetired on consumed retired timeout, got {wc}"
            );
        })
        .await
        .expect("the consumed-before-cap retired restart fixture must settle");
    }

    #[tokio::test]
    async fn ticket297_exhausted_timeout_rollback_preserves_concurrent_schedule_deadline() {
        let (_root, hub, _console) = harness_cap_fixture("harness-cap-schedule-owner", None).await;
        let key = HARNESS_CAP_KEY;
        let old_due = crate::sticker::iso_at(crate::parity_clock::now_ms() - 1_000);
        let operator_deadline = crate::sticker::iso_at(crate::parity_clock::now_ms() + 120_000);

        conversation_state::update_raw(&hub.context, |state| {
            let conv = &mut state["conversations"][key];
            conv["engagedAt"] = json!(0);
            conv["wakeConfig"]["confirmedAt"] = json!(2);
            conv["wakeConfig"]["infinite"] = json!(false);
            conv["wakeConfig"]["sleepUntil"] = json!(old_due);
            Ok(())
        })
        .unwrap();

        let (previous, token) = social_state::claim_reserved2_wake(&hub.context, key, "timeout", 10_000, None).unwrap();
        // Concurrent operator Schedule edit replaces sleepUntil while token, lastWakeAt, and confirmedAt stay unchanged.
        conversation_state::update_raw(&hub.context, |state| {
            let wc = &mut state["conversations"][key]["wakeConfig"];
            wc["sleepUntil"] = json!(operator_deadline);
            crate::wake::clear_sleep_retired(wc);
            Ok(())
        })
        .unwrap();

        social_state::rollback_and_retire_reserved2_wake(&hub.context, key, 10_000, &token, &previous).unwrap();
        let state = hub.state().unwrap();
        let wc = &state["conversations"][key]["wakeConfig"];
        assert_eq!(
            wc["sleepUntil"],
            json!(operator_deadline),
            "exhausted timeout rollback must preserve concurrent operator Schedule deadline, got {wc}"
        );
        assert!(
            wc["sleepRetired"].is_null(),
            "exhausted timeout rollback must not set sleepRetired over concurrent operator Schedule deadline, got {wc}"
        );

        // Concurrent operator Schedule cancellation (infinite: true, sleepUntil: null) must also stay unretired.
        conversation_state::update_raw(&hub.context, |state| {
            let wc = &mut state["conversations"][key]["wakeConfig"];
            wc["infinite"] = json!(false);
            wc["sleepUntil"] = json!(old_due);
            crate::wake::clear_sleep_retired(wc);
            Ok(())
        })
        .unwrap();
        let (previous2, token2) = social_state::claim_reserved2_wake(&hub.context, key, "timeout", 20_000, None).unwrap();
        conversation_state::update_raw(&hub.context, |state| {
            let wc = &mut state["conversations"][key]["wakeConfig"];
            wc["infinite"] = json!(true);
            wc["sleepUntil"] = Value::Null;
            crate::wake::clear_sleep_retired(wc);
            Ok(())
        })
        .unwrap();

        social_state::rollback_and_retire_reserved2_wake(&hub.context, key, 20_000, &token2, &previous2).unwrap();
        let state2 = hub.state().unwrap();
        let wc2 = &state2["conversations"][key]["wakeConfig"];
        assert_eq!(wc2["infinite"], json!(true), "cancelled schedule must stay infinite: true, got {wc2}");
        assert!(wc2["sleepUntil"].is_null(), "cancelled schedule must keep sleepUntil null, got {wc2}");
        assert!(
            wc2["sleepRetired"].is_null(),
            "exhausted timeout rollback must not set sleepRetired over operator Schedule cancellation, got {wc2}"
        );
    }

    #[tokio::test]
    async fn ticket297_restart_before_hub_tick_does_not_rearm_expired_timeout() {
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            let (_root, mut hub, console) = harness_cap_fixture("harness-cap-pre-tick-restart", None).await;
            let key = HARNESS_CAP_KEY;
            let due_ms = crate::parity_clock::now_ms() - 1_000;
            let due_iso = crate::sticker::iso_at(due_ms);
            let cap_clock = std::sync::Arc::new(std::sync::atomic::AtomicI64::new(crate::turn_ledger::now_ms()));
            hub.cap_clock = Some(cap_clock.clone());

            conversation_state::update_raw(&hub.context, |state| {
                let conv = &mut state["conversations"][key];
                conv["engagedAt"] = json!(0);
                conv["wakeConfig"]["confirmedAt"] = json!(2);
                conv["wakeConfig"]["infinite"] = json!(false);
                conv["wakeConfig"]["sleepUntil"] = json!(due_iso);
                Ok(())
            })
            .unwrap();

            let cfg = hub.context.load_config().unwrap();
            hub.tick("bot", 9001).await.unwrap();
            assert_eq!(hub.active[key].reason, "timeout");
            let _task = CancelHarnessCapFixture(hub.active[key].task.abort_handle());

            let (snapshot, _) = harness_cap_request(&console, "/api/socialV2/wake-snapshot").await;
            let mid_turns = crate::turn_ledger::read_turns(&hub.context).unwrap();
            assert_eq!(mid_turns.len(), 1);
            assert!(mid_turns[0].wake_claim.is_some(), "pipeline must record wake_claim before snapshot");
            assert!(
                hub.state().unwrap()["conversations"][key]["wakeConfig"]["sleepUntil"].is_null(),
                "consume_reserved2_deadline must clear sleepUntil before snapshot"
            );

            let cap = hub.drivers[key].sched.turn_cap_at().unwrap();
            cap_clock.store(cap, std::sync::atomic::Ordering::Release);
            hub.pump_timers(&cfg, cap);
            harness_cap_http_response(snapshot, "503 Service Unavailable", "application/json", "{}").await;
            wait_for_harness_cap_wake(&hub).await;
            assert!(hub.active[key].route() == turn_engine::TurnRoute::ExpiredBeforeAdmission);

            // Simulate process crash/restart BEFORE Hub::tick runs reserved2.rs:5557-5567.
            let turns = crate::turn_ledger::read_turns(&hub.context).unwrap();
            assert_eq!(turns.len(), 1);
            assert_eq!(turns[0].state, crate::turn_ledger::State::Cancelled);
            assert_eq!(turns[0].outcome_reason, "turnTimeout");

            let cutoff = crate::turn_ledger::now_ms() + 1_000;
            let mut done = HashSet::new();
            assert!(crate::turn_recovery::rearm_startup_terminal_sleeps(
                &hub.context,
                &cfg,
                &turns,
                cutoff,
                &HashSet::new(),
                &mut done,
            ));
            let state = hub.state().unwrap();
            let wc = &state["conversations"][key]["wakeConfig"];
            assert!(
                wc["sleepUntil"].is_null(),
                "restart before Hub::tick must not re-arm expired timeout wake, got {wc}"
            );
            assert_eq!(
                wc["sleepRetired"],
                json!(true),
                "expired timeout wake must persist sleepRetired before Hub::tick runs, got {wc}"
            );
        })
        .await
        .expect("the pre-tick restart fixture must settle");
    }

    #[tokio::test]
    async fn ticket297_expired_mention_during_briefing_restores_finite_sleep() {
        expired_mention_during_briefing(false).await;
    }

    #[tokio::test]
    async fn service_loss_repair_expired_mention_reopens_before_the_hub_tick() {
        expired_mention_during_briefing(true).await;
    }

    fn repair_after_worker_exit(hub: &Hub) -> Value {
        let context = RuntimeContext::from_root(hub.context.runtime_root()).unwrap();
        let turns = crate::turn_ledger::read_turns(&context).unwrap();
        let turn = turns.iter().rfind(|turn| turn.key == HARNESS_CAP_KEY).unwrap();
        assert!(turn.state.is_final());
        let token = social_state::token(&context, HARNESS_CAP_KEY).unwrap().unwrap();
        assert!(!turn.epochs.contains(&social_state::generation(&token)));
        let cfg = context.load_config().unwrap();
        let run = || {
            assert!(crate::turn_recovery::rearm_startup_terminal_sleeps(
                &context, &cfg, &turns, crate::turn_ledger::now_ms(), &HashSet::new(), &mut HashSet::new(),
            ));
            context.read_social_state().unwrap()
        };
        let repaired = run();
        assert_eq!(run(), repaired, "a second restart cannot spend the repair again");
        assert_eq!(crate::turn_ledger::read_turns(&context).unwrap(), turns);
        repaired
    }

    async fn expired_mention_during_briefing(restart: bool) {
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            let (_root, mut hub, console) =
                harness_cap_fixture("harness-cap-briefing-mention", None).await;
            let key = HARNESS_CAP_KEY;
            let future_ms = crate::turn_ledger::now_ms() + 60_000;
            let future_iso = crate::sticker::iso_at(future_ms);
            let cap_clock =
                std::sync::Arc::new(std::sync::atomic::AtomicI64::new(crate::turn_ledger::now_ms()));
            hub.cap_clock = Some(cap_clock.clone());

            conversation_state::update_raw(&hub.context, |state| {
                let conv = &mut state["conversations"][key];
                conv["engagedAt"] = json!(0);
                conv["wakeConfig"]["confirmedAt"] = json!(2);
                conv["wakeConfig"]["infinite"] = json!(false);
                conv["wakeConfig"]["sleepUntil"] = json!(future_iso);
                Ok(())
            })
            .unwrap();

            let cfg = hub.context.load_config().unwrap();
            hub.ready.push((key.into(), "atMention".into()));
            hub.tick("bot", 9001).await.unwrap();
            assert_eq!(hub.active[key].reason, "atMention");
            assert_eq!(hub.active[key].previous["wakeConfig"]["sleepUntil"], json!(future_iso));
            let _task = CancelHarnessCapFixture(hub.active[key].task.abort_handle());

            let (snapshot, _) = harness_cap_request(&console, "/api/socialV2/wake-snapshot").await;
            assert!(
                hub.state().unwrap()["conversations"][key]["wakeConfig"]["sleepUntil"].is_null(),
                "consume_reserved2_deadline must clear sleepUntil to null before briefing"
            );

            let cap = hub.drivers[key].sched.turn_cap_at().unwrap();
            cap_clock.store(cap, std::sync::atomic::Ordering::Release);
            hub.pump_timers(&cfg, cap);
            harness_cap_http_response(snapshot, "503 Service Unavailable", "application/json", "{}").await;
            wait_for_harness_cap_wake(&hub).await;
            assert!(hub.active[key].route() == turn_engine::TurnRoute::ExpiredBeforeAdmission);

            if restart {
                let repaired = repair_after_worker_exit(&hub);
                assert_eq!(repaired["conversations"][key]["wakeConfig"]["sleepUntil"], future_iso);
                return;
            }
            hub.tick("bot", 9001).await.unwrap();
            let state = hub.state().unwrap();
            assert_eq!(
                state["conversations"][key]["wakeConfig"]["sleepUntil"],
                json!(future_iso),
                "atMention expiring during briefing must restore finite sleepUntil"
            );
            assert_eq!(
                hub.drivers[key].sched.wc.sleep_until.as_deref(),
                Some(future_iso.as_str()),
                "live driver must adopt the restored finite sleep_until"
            );
            assert_eq!(
                hub.drivers[key].sched.sleep_at,
                Some(future_ms),
                "live driver must arm sleep_at for the restored deadline"
            );
        })
        .await
        .expect("the briefing mention cap fixture must settle");
    }

    #[tokio::test]
    async fn ticket297_hub_tick_before_recovery_retires_unconsumed_expired_timeout() {
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            let key = HARNESS_CAP_KEY;
            let due_ms = crate::turn_ledger::now_ms() - 1_000;
            let due_iso = crate::sticker::iso_at(due_ms);
            let previous = json!({
                "wakeConfig": {
                    "confirmedAt": 2,
                    "infinite": false,
                    "sleepUntil": due_iso,
                    "lastWakeAt": 0,
                    "wakeCount": 0
                },
                "lastWakeReason": ""
            });

            for (label, close_cancelled) in [
                ("harness-cap-r23-before-rec-cancelled", true),
                ("harness-cap-r23-before-rec-open", false),
            ] {
                let (_root, mut hub, console) = harness_cap_fixture(label, None).await;
                drop(console);
                hub.awaiting.clear();
                let tok = "tok-r23-race1";
                conversation_state::update_raw(&hub.context, |state| {
                    let conv = &mut state["conversations"][key];
                    conv["agentToken"] = json!(tok);
                    conv["engagedAt"] = json!(0);
                    conv["wakeTimes"] = json!([10]);
                    conv["wakeConfig"]["confirmedAt"] = json!(2);
                    conv["wakeConfig"]["infinite"] = json!(false);
                    conv["wakeConfig"]["sleepUntil"] = json!(due_iso);
                    conv["wakeConfig"]["lastWakeAt"] = json!(10);
                    conv["wakeConfig"]["wakeCount"] = json!(1);
                    Ok(())
                })
                .unwrap();
                let rec = crate::turn_ledger::Recorder::begin_reserved2(
                    &hub.context,
                    key,
                    "harness",
                    "timeout",
                    &crate::send_outbox::token_epoch(tok),
                    &[],
                )
                .unwrap();
                rec.wake_claim(&json!({"at": 10, "previous": previous})).unwrap();
                rec.verified("expired-before-admission", "turnTimeout").unwrap();
                if close_cancelled {
                    rec.end("cancelled", "turnTimeout").unwrap();
                }

                let context = hub.context.clone();
                let journal = hub.journal.clone();
                drop(hub);

                let mut restarted = Hub::new(&context, journal, vec![key.into()]);
                restarted.tick("bot", 9001).await.unwrap();
                let _abort = restarted
                    .active
                    .get(key)
                    .map(|a| CancelHarnessCapFixture(a.task.abort_handle()));
                assert!(
                    !restarted.active.contains_key(key),
                    "{label}: Hub::tick before recovery must not dispatch expired-before-admission timeout"
                );
                let state = restarted.state().unwrap();
                let wc = &state["conversations"][key]["wakeConfig"];
                assert!(
                    wc["sleepUntil"].is_null(),
                    "{label}: Hub::tick before recovery must retire unconsumed sleepUntil, got {wc}"
                );
                assert_eq!(wc["sleepRetired"], json!(true), "{label}: must set sleepRetired");
                assert_eq!(wc["lastWakeAt"], json!(10), "{label}: must not overwrite lastWakeAt");
                assert_eq!(wc["wakeCount"], json!(1), "{label}: must not bump wakeCount");
                assert_eq!(
                    restarted.drivers[key].sched.wc.sleep_until, None,
                    "{label}: live driver must clear retired sleep_until"
                );
                assert_eq!(
                    restarted.drivers[key].sched.sleep_at, None,
                    "{label}: live driver must clear retired sleep_at"
                );
                restarted.tick("bot", 9001).await.unwrap();
                assert!(
                    !restarted.active.contains_key(key),
                    "{label}: subsequent tick must remain idle"
                );
            }

            // Newer operator schedule with a distinct due deadline must not be retired.
            let (_root, mut hub, console) =
                harness_cap_fixture("harness-cap-r23-rescheduled", None).await;
            drop(console);
            hub.awaiting.clear();
            let op_due_iso = crate::sticker::iso_at(crate::turn_ledger::now_ms() - 500);
            let tok = "tok-r23-op-due";
            conversation_state::update_raw(&hub.context, |state| {
                let conv = &mut state["conversations"][key];
                conv["agentToken"] = json!(tok);
                conv["engagedAt"] = json!(0);
                conv["wakeTimes"] = json!([10]);
                conv["wakeConfig"]["confirmedAt"] = json!(2);
                conv["wakeConfig"]["infinite"] = json!(false);
                conv["wakeConfig"]["sleepUntil"] = json!(op_due_iso);
                conv["wakeConfig"]["lastWakeAt"] = json!(10);
                conv["wakeConfig"]["wakeCount"] = json!(1);
                Ok(())
            })
            .unwrap();
            let rec = crate::turn_ledger::Recorder::begin_reserved2(
                &hub.context,
                key,
                "harness",
                "timeout",
                &crate::send_outbox::token_epoch(tok),
                &[],
            )
            .unwrap();
            rec.wake_claim(&json!({"at": 10, "previous": previous})).unwrap();
            rec.verified("expired-before-admission", "turnTimeout").unwrap();
            rec.end("cancelled", "turnTimeout").unwrap();

            let context = hub.context.clone();
            let journal = hub.journal.clone();
            drop(hub);

            let mut restarted = Hub::new(&context, journal, vec![key.into()]);
            restarted.tick("bot", 9001).await.unwrap();
            let _abort = restarted
                .active
                .get(key)
                .map(|a| CancelHarnessCapFixture(a.task.abort_handle()));
            assert!(
                restarted.active.contains_key(key),
                "distinct due operator schedule must still dispatch"
            );
            assert_eq!(restarted.active[key].reason, "timeout");
        })
        .await
        .expect("the hub-before-recovery fixture must settle");
    }

    #[tokio::test]
    async fn ticket297_hub_queued_timeout_revalidates_deadline_after_retirement() {
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            // Part A: retirement wins after Hub::tick reads state, before timeout claim.
            let (_root, mut hub, console) =
                harness_cap_fixture("harness-cap-r23-reval-retired", None).await;
            drop(console);
            hub.awaiting.clear();
            let key = HARNESS_CAP_KEY;
            let due_ms = crate::turn_ledger::now_ms() - 1_000;
            let due_iso = crate::sticker::iso_at(due_ms);
            let previous = json!({
                "wakeConfig": {
                    "confirmedAt": 2,
                    "infinite": false,
                    "sleepUntil": due_iso,
                    "lastWakeAt": 0,
                    "wakeCount": 0
                },
                "lastWakeReason": ""
            });
            conversation_state::update_raw(&hub.context, |state| {
                let conv = &mut state["conversations"][key];
                conv["engagedAt"] = json!(0);
                conv["wakeTimes"] = json!([10]);
                conv["wakeConfig"]["confirmedAt"] = json!(2);
                conv["wakeConfig"]["infinite"] = json!(false);
                conv["wakeConfig"]["sleepUntil"] = json!(due_iso);
                conv["wakeConfig"]["lastWakeAt"] = json!(10);
                conv["wakeConfig"]["wakeCount"] = json!(1);
                Ok(())
            })
            .unwrap();

            let (snap_tx, snap_rx) =
                tokio::sync::oneshot::channel::<tokio::sync::oneshot::Sender<()>>();
            let context = hub.context.clone();
            let journal = hub.journal.clone();
            drop(hub);
            let mut restarted = Hub::new(&context, journal, vec![key.into()]);
            restarted.tick_snapshot_hook = Some(snap_tx);
            let ctx_hook = restarted.context.clone();
            let retire_task = tokio::spawn(async move {
                let done = snap_rx.await.unwrap();
                social_state::retire_reserved2_deadline_for_recovery(
                    &ctx_hook,
                    key,
                    10,
                    &previous,
                )
                .unwrap();
                done.send(()).unwrap();
            });

            restarted.tick("bot", 9001).await.unwrap();
            retire_task.await.unwrap();
            let _abort = restarted
                .active
                .get(key)
                .map(|a| CancelHarnessCapFixture(a.task.abort_handle()));
            assert!(
                !restarted.active.contains_key(key),
                "Hub::tick must reject queued timeout after retirement wins post-snapshot"
            );
            let state = restarted.state().unwrap();
            let wc = &state["conversations"][key]["wakeConfig"];
            assert!(wc["sleepUntil"].is_null(), "sleepUntil must stay retired, got {wc}");
            assert_eq!(wc["sleepRetired"], json!(true));
            assert_eq!(wc["lastWakeAt"], json!(10));
            assert_eq!(wc["wakeCount"], json!(1));
            assert_eq!(restarted.drivers[key].sched.wc.sleep_until, None);
            assert_eq!(restarted.drivers[key].sched.sleep_at, None);
        })
        .await
        .expect("the stale queued timeout revalidation fixture must settle");
    }

    #[tokio::test]
    async fn ticket297_timeout_preflight_retry_exhaustion_rearms_after_ledger_recovers() {
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            let (_root, mut hub, console) =
                harness_cap_fixture("harness-cap-r24-preflight-exhaust", None).await;
            drop(console);
            let key = HARNESS_CAP_KEY;
            let due_ms = (crate::now_ms() as i64) - 1_000;
            let due_iso = crate::sticker::iso_at(due_ms);

            conversation_state::update_raw(&hub.context, |state| {
                let conv = &mut state["conversations"][key];
                conv["engagedAt"] = json!(0);
                conv["wakeConfig"]["confirmedAt"] = json!(2);
                conv["wakeConfig"]["infinite"] = json!(false);
                conv["wakeConfig"]["sleepUntil"] = json!(due_iso);
                Ok(())
            })
            .unwrap();

            let db_path = _root.0.join("data/conversations.db");
            let saved_db = std::fs::read(&db_path).ok();
            let wal_path = _root.0.join("data/conversations.db-wal");
            let shm_path = _root.0.join("data/conversations.db-shm");
            let _ = std::fs::remove_file(&wal_path);
            let _ = std::fs::remove_file(&shm_path);
            std::fs::write(&db_path, b"not a sqlite file").unwrap();

            for attempt in 1..=(MAX_WAKE_RETRIES + 1) {
                for (at, _) in hub.retries.values_mut() {
                    *at = 0;
                }
                hub.tick("bot", 9001).await.unwrap();
                assert!(
                    !hub.active.contains_key(key),
                    "attempt {attempt}: preflight ledger read failure must block timeout dispatch"
                );
                if attempt <= MAX_WAKE_RETRIES {
                    assert_eq!(hub.failures[key], attempt);
                    assert!(hub.retries.contains_key(key));
                } else {
                    assert!(!hub.failures.contains_key(key));
                }
            }

            assert!(hub.retries.is_empty(), "retries must be empty after exhaustion");
            assert_eq!(
                hub.state().unwrap()["conversations"][key]["wakeConfig"]["sleepUntil"],
                json!(due_iso),
                "unclaimed timeout sleepUntil must remain persisted after preflight exhaustion"
            );

            match saved_db {
                Some(bytes) => std::fs::write(&db_path, bytes).unwrap(),
                None => {
                    let _ = std::fs::remove_file(&db_path);
                }
            }

            hub.tick("bot", 9001).await.unwrap();
            let _abort = hub
                .active
                .get(key)
                .map(|a| CancelHarnessCapFixture(a.task.abort_handle()));
            assert!(
                hub.active.contains_key(key),
                "live hub must re-adopt persisted sleepUntil and dispatch timeout after ledger recovers"
            );
            assert_eq!(hub.active[key].reason, "timeout");
        })
        .await
        .expect("the preflight retry exhaustion fixture must settle");
    }

    #[tokio::test]
    async fn ticket297_gate_refused_expired_timeout_retires_before_hub_tick() {
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            let (_root, mut hub, console) =
                harness_cap_fixture("harness-cap-r24-gate-refused", None).await;
            drop(console);
            let key = HARNESS_CAP_KEY;
            let due_ms = (crate::now_ms() as i64) - 1_000;
            let due_iso = crate::sticker::iso_at(due_ms);

            conversation_state::update_raw(&hub.context, |state| {
                let conv = &mut state["conversations"][key];
                conv["engagedAt"] = json!(0);
                conv["wakeConfig"]["confirmedAt"] = json!(2);
                conv["wakeConfig"]["infinite"] = json!(false);
                conv["wakeConfig"]["sleepUntil"] = json!(due_iso);
                Ok(())
            })
            .unwrap();

            let cfg = hub.context.load_config().unwrap();
            let gate = crate::turn_engine::turn_gate(&hub.context, key)
                .await
                .unwrap();
            hub.tick("bot", 9001).await.unwrap();
            assert_eq!(hub.active[key].reason, "timeout");
            assert!(hub.active[key].route() == turn_engine::TurnRoute::PendingHarness);
            let _task = CancelHarnessCapFixture(hub.active[key].task.abort_handle());

            let cap = hub.drivers[key].sched.turn_cap_at().unwrap();
            hub.pump_timers(&cfg, cap);
            assert!(hub.active[key].route() == turn_engine::TurnRoute::ExpiredBeforeAdmission);
            drop(gate);
            wait_for_harness_cap_wake(&hub).await;

            assert!(
                !crate::turn_ledger::read_turns(&hub.context)
                    .unwrap()
                    .iter()
                    .any(|t| t.key == key),
                "gate-refused wake must not open a durable turn"
            );
            let pre_tick_wc = hub.state().unwrap()["conversations"][key]["wakeConfig"].clone();
            assert!(
                pre_tick_wc["sleepUntil"].is_null(),
                "gate-refused expired timeout must retire sleepUntil before Hub::tick, got {pre_tick_wc}"
            );
            assert_eq!(
                pre_tick_wc["sleepRetired"],
                json!(true),
                "gate-refused expired timeout must persist sleepRetired before Hub::tick, got {pre_tick_wc}"
            );

            // Simulate crash before Hub::tick runs completion retirement.
            let context = hub.context.clone();
            let journal = hub.journal.clone();
            let active = hub.active.remove(key).unwrap();
            drop(_task);
            let _ = active.task.await;
            drop(hub);

            let mut restarted = Hub::new(&context, journal, vec![key.into()]);
            restarted.tick("bot", 9001).await.unwrap();
            let _abort = restarted
                .active
                .get(key)
                .map(|a| CancelHarnessCapFixture(a.task.abort_handle()));
            assert!(
                !restarted.active.contains_key(key),
                "fresh Hub must not re-fire retired gate-refused timeout"
            );

            // Also cover direct dispatch_expired() before begin_ledger_turn_as (no route + Held).
            let (_root2, hub2, console2) =
                harness_cap_fixture("harness-cap-r24-dispatch-expired", None).await;
            drop(console2);
            conversation_state::update_raw(&hub2.context, |state| {
                let conv = &mut state["conversations"][key];
                conv["engagedAt"] = json!(0);
                conv["wakeConfig"]["confirmedAt"] = json!(2);
                conv["wakeConfig"]["infinite"] = json!(false);
                conv["wakeConfig"]["sleepUntil"] = json!(due_iso);
                Ok(())
            })
            .unwrap();
            let cfg2 = hub2.context.load_config().unwrap();
            let tok2 = social_state::token(&hub2.context, key).unwrap().unwrap();
            let now2 = crate::turn_ledger::now_ms();
            let (prev2, tok2) = social_state::claim_reserved2_wake_for_deadline(
                &hub2.context,
                key,
                "timeout",
                now2,
                Some(&tok2),
                Some(&due_iso),
            )
            .unwrap();
            let engine_no_route =
                turn_engine::TurnEngine::new(&hub2.context, &cfg2, true).unwrap();
            let res_no_route = engine_no_route
                .run(turn_engine::TurnRequest {
                    key: key.into(),
                    reason: "timeout".into(),
                    inbound: vec![],
                    prompt_refs: vec![],
                    cfg: cfg2.clone(),
                    control: turn_engine::TurnControl::default_harness(),
                    payload: turn_engine::TurnPayload::Reserved2 {
                        harness_prompt: "timeout".into(),
                        self_identity: None,
                        dispatch_token: Some(tok2.clone()),
                        dispatch_deadline: Some(now2 - 1),
                        dispatch_wake: Some((now2, prev2)),
                        retries_remaining: None,
                    },
                })
                .await;
            assert!(!res_no_route.is_completed());
            let wc_no_route = hub2.state().unwrap()["conversations"][key]["wakeConfig"].clone();
            assert!(
                wc_no_route["sleepUntil"].is_null(),
                "no-route dispatch_expired timeout must clear sleepUntil, got {wc_no_route}"
            );
            assert_eq!(wc_no_route["sleepRetired"], json!(true));

            // Held ledger turn + dispatch_expired() before admission.
            conversation_state::update_raw(&hub2.context, |state| {
                let wc = state["conversations"][key]["wakeConfig"]
                    .as_object_mut()
                    .unwrap();
                wc.insert("sleepUntil".into(), json!(due_iso));
                wc.remove("sleepRetired");
                Ok(())
            })
            .unwrap();
            let now_held = now2 + 1;
            let (prev_held, tok_held) = social_state::claim_reserved2_wake_for_deadline(
                &hub2.context,
                key,
                "timeout",
                now_held,
                Some(&tok2),
                Some(&due_iso),
            )
            .unwrap();
            let rec_paused = crate::turn_ledger::Recorder::begin_reserved2(
                &hub2.context,
                key,
                "harness",
                "atMention",
                &crate::send_outbox::token_epoch(&tok_held),
                &[],
            )
            .unwrap();
            rec_paused.unknown("send-unresolved", "held fixture").unwrap();

            let engine_held =
                turn_engine::TurnEngine::new(&hub2.context, &cfg2, true).unwrap();
            let res_held = engine_held
                .run(turn_engine::TurnRequest {
                    key: key.into(),
                    reason: "timeout".into(),
                    inbound: vec![],
                    prompt_refs: vec![],
                    cfg: cfg2.clone(),
                    control: turn_engine::TurnControl::default_harness(),
                    payload: turn_engine::TurnPayload::Reserved2 {
                        harness_prompt: "timeout".into(),
                        self_identity: None,
                        dispatch_token: Some(tok_held),
                        dispatch_deadline: Some(now_held - 1),
                        dispatch_wake: Some((now_held, prev_held)),
                        retries_remaining: None,
                    },
                })
                .await;
            assert!(!res_held.is_completed());
            let wc_held = hub2.state().unwrap()["conversations"][key]["wakeConfig"].clone();
            assert!(
                wc_held["sleepUntil"].is_null(),
                "held dispatch_expired timeout must clear sleepUntil, got {wc_held}"
            );
            assert_eq!(wc_held["sleepRetired"], json!(true));
        })
        .await
        .expect("the gate-refused expired timeout fixture must settle");
    }

    #[tokio::test]
    async fn ticket297_concurrent_mention_does_not_defeat_startup_timeout_retirement() {
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            let (_root, mut hub, console) =
                harness_cap_fixture("harness-cap-r24-concurrent-mention", None).await;
            drop(console);
            hub.awaiting.clear();
            let key = HARNESS_CAP_KEY;
            let due_ms = crate::turn_ledger::now_ms() - 1_000;
            let due_iso = crate::sticker::iso_at(due_ms);
            let tok = "tok-r24-concurrent-mention";
            let previous = json!({
                "wakeConfig": {
                    "confirmedAt": 2,
                    "infinite": false,
                    "sleepUntil": due_iso,
                    "lastWakeAt": 0,
                    "wakeCount": 0
                },
                "lastWakeReason": ""
            });

            conversation_state::update_raw(&hub.context, |state| {
                let conv = &mut state["conversations"][key];
                conv["agentToken"] = json!(tok);
                conv["engagedAt"] = json!(0);
                conv["wakeTimes"] = json!([10]);
                conv["wakeConfig"]["confirmedAt"] = json!(2);
                conv["wakeConfig"]["infinite"] = json!(false);
                conv["wakeConfig"]["sleepUntil"] = json!(due_iso);
                conv["wakeConfig"]["lastWakeAt"] = json!(10);
                conv["wakeConfig"]["wakeCount"] = json!(1);
                Ok(())
            })
            .unwrap();
            let rec = crate::turn_ledger::Recorder::begin_reserved2(
                &hub.context,
                key,
                "harness",
                "timeout",
                &crate::send_outbox::token_epoch(tok),
                &[],
            )
            .unwrap();
            rec.wake_claim(&json!({"at": 10, "previous": previous})).unwrap();
            rec.verified("expired-before-admission", "turnTimeout").unwrap();
            rec.end("cancelled", "turnTimeout").unwrap();

            let context = hub.context.clone();
            let journal = hub.journal.clone();
            drop(hub);

            let mut restarted = Hub::new(&context, journal, vec![key.into()]);
            restarted.ready.push((key.into(), "atMention".into()));
            restarted.tick("bot", 9001).await.unwrap();
            let _abort = restarted
                .active
                .get(key)
                .map(|a| CancelHarnessCapFixture(a.task.abort_handle()));
            assert!(restarted.active.contains_key(key));
            assert_eq!(restarted.active[key].reason, "atMention");
            assert!(
                restarted.active[key].previous["wakeConfig"]["sleepUntil"].is_null(),
                "live Hub must retire pending startup expired timeout before atMention claim, got {}",
                restarted.active[key].previous["wakeConfig"]
            );
            assert_eq!(
                restarted.active[key].previous["wakeConfig"]["sleepRetired"],
                json!(true)
            );
            let wc = restarted.state().unwrap()["conversations"][key]["wakeConfig"].clone();
            assert!(wc["sleepUntil"].is_null());
            assert_eq!(wc["sleepRetired"], json!(true));
        })
        .await
        .expect("the concurrent mention Hub retirement fixture must settle");
    }

    #[tokio::test]
    async fn ticket297_gate_refused_expired_timeout_retires_after_social_write_failure_and_restart() {
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            struct ClearAuthorityHook;
            impl Drop for ClearAuthorityHook {
                fn drop(&mut self) {
                    crate::runtime::AUTHORITY_WRITE_TEST_HOOK.with(|slot| *slot.borrow_mut() = None);
                }
            }
            let (root, mut hub, console) =
                harness_cap_fixture("harness-cap-r25-gate-social-fail", None).await;
            drop(console);
            hub.awaiting.clear();
            let key = HARNESS_CAP_KEY;
            let due_ms = (crate::now_ms() as i64) - 1_000;
            let due_iso = crate::sticker::iso_at(due_ms);

            conversation_state::update_raw(&hub.context, |state| {
                let conv = &mut state["conversations"][key];
                conv["engagedAt"] = json!(0);
                conv["wakeConfig"]["confirmedAt"] = json!(2);
                conv["wakeConfig"]["infinite"] = json!(false);
                conv["wakeConfig"]["sleepUntil"] = json!(due_iso);
                Ok(())
            })
            .unwrap();

            let cfg = hub.context.load_config().unwrap();
            let gate = crate::turn_engine::turn_gate(&hub.context, key)
                .await
                .unwrap();
            hub.tick("bot", 9001).await.unwrap();
            assert_eq!(hub.active[key].reason, "timeout");
            assert!(hub.active[key].route() == turn_engine::TurnRoute::PendingHarness);
            let _task = CancelHarnessCapFixture(hub.active[key].task.abort_handle());

            let cap = hub.drivers[key].sched.turn_cap_at().unwrap();
            hub.pump_timers(&cfg, cap);
            assert!(hub.active[key].route() == turn_engine::TurnRoute::ExpiredBeforeAdmission);

            // Inject a write failure on social-v2.json when retire_reserved2_deadline commits.
            let social_path = root.0.join("data/social-v2.json");
            let social_backup = root.0.join("data/social-v2.json.r25bak");
            let blocked = social_path.clone();
            let saved = social_backup.clone();
            let mut fired = false;
            let _clear = ClearAuthorityHook;
            crate::runtime::AUTHORITY_WRITE_TEST_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move || {
                    if !fired {
                        fired = true;
                        std::fs::rename(&blocked, &saved).unwrap();
                        std::fs::create_dir(&blocked).unwrap();
                    }
                }));
            });

            drop(gate);
            wait_for_harness_cap_wake(&hub).await;

            // Clear the write fault and restore the unretired social-v2.json snapshot.
            crate::runtime::AUTHORITY_WRITE_TEST_HOOK.with(|slot| *slot.borrow_mut() = None);
            std::fs::remove_dir(&social_path).unwrap();
            std::fs::rename(&social_backup, &social_path).unwrap();

            let pre_restart_social = std::fs::read(&social_path).unwrap();
            let pre_restart_wc = hub.state().unwrap()["conversations"][key]["wakeConfig"].clone();
            assert_eq!(
                pre_restart_wc["sleepUntil"],
                json!(due_iso),
                "injected write failure must leave sleepUntil unretired before restart, got {pre_restart_wc}"
            );

            // Simulate crash before Hub::tick runs completion retirement (reserved2.rs:6323).
            let context = hub.context.clone();
            let journal = hub.journal.clone();
            let active = hub.active.remove(key).unwrap();
            drop(_task);
            let _ = active.task.await;
            drop(hub);

            // Restart a fresh Hub: durable turn_ledger fallback checkpoint must retire sleepUntil
            // via retire_pending_startup_timeout and not re-fire the timeout.
            let mut restarted = Hub::new(&context, journal, vec![key.into()]);
            restarted.tick("bot", 9001).await.unwrap();
            let _abort = restarted
                .active
                .get(key)
                .map(|a| CancelHarnessCapFixture(a.task.abort_handle()));
            assert!(
                !restarted.active.contains_key(key),
                "restarted Hub must not re-fire expired timeout after social write failure"
            );
            let wc = restarted.state().unwrap()["conversations"][key]["wakeConfig"].clone();
            assert!(
                wc["sleepUntil"].is_null(),
                "durable fallback checkpoint must retire sleepUntil on restart, got {wc}"
            );
            assert_eq!(
                wc["sleepRetired"],
                json!(true),
                "durable fallback checkpoint must set sleepRetired on restart, got {wc}"
            );

            // Also verify rearm_startup_terminal_sleeps retires that same fallback checkpoint if
            // startup recovery runs ahead of Hub::tick.
            std::fs::write(&social_path, &pre_restart_social).unwrap();
            let turns = crate::turn_ledger::read_turns(&context).unwrap();
            let mut done = std::collections::HashSet::new();
            assert!(crate::turn_recovery::rearm_startup_terminal_sleeps(
                &context,
                &cfg,
                &turns,
                crate::turn_ledger::now_ms() + 1_000,
                &std::collections::HashSet::new(),
                &mut done,
            ));
            assert!(done.contains(key));
            let wc_rec = restarted.state().unwrap()["conversations"][key]["wakeConfig"].clone();
            assert!(
                wc_rec["sleepUntil"].is_null(),
                "startup recovery must retire sleepUntil from fallback checkpoint, got {wc_rec}"
            );
            assert_eq!(
                wc_rec["sleepRetired"],
                json!(true),
                "startup recovery must set sleepRetired from fallback checkpoint, got {wc_rec}"
            );
        })
        .await
        .expect("the gate-refused social write failure restart fixture must settle");
    }

    async fn wait_for_harness_cap_wake(hub: &Hub) {
        while !hub.active[HARNESS_CAP_KEY].task.is_finished() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn ticket159_reserved2_harness_cap_during_render_does_not_retry() {
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            let (_root, mut hub, console) = harness_cap_fixture("harness-cap-render", None).await;
            let _task = start_harness_cap_wake(&mut hub, |_| {}).await;
            let (snapshot, _) = harness_cap_request(&console, "/api/socialV2/wake-snapshot").await;
            set_harness_cap_engagement(&hub.context, Value::Null);
            harness_cap_response(snapshot, "application/json", "null").await;
            wait_for_harness_cap_wake(&hub).await;
            hub.tick("bot", 9001).await.unwrap();

            let turns = crate::turn_ledger::read_turns(&hub.context).unwrap();
            let turn = turns.iter().find(|t| t.key == HARNESS_CAP_KEY).unwrap();
            assert_eq!(turn.state, crate::turn_ledger::State::Cancelled);
            assert_eq!(turn.outcome_reason, "turnTimeout");
            assert!(turn.attempts.is_empty());

            if let Some((at, _)) = hub.retries.get_mut(HARNESS_CAP_KEY) { *at = 0; }
            hub.tick("bot", 9001).await.unwrap();
            let redispatched = hub.active.remove(HARNESS_CAP_KEY);
            let retried = redispatched.is_some();
            if let Some(active) = redispatched {
                active.task.abort();
                let _ = active.task.await;
            }
            assert!(!retried, "a wake capped during render must never dispatch a second time");
        }).await.expect("the render cap fixture must settle");
    }

    async fn finish_harness_before_cap_poll(
        hub: &mut Hub,
        console: &tokio::net::TcpListener,
        model: &tokio::net::TcpListener,
    ) -> String {
        let (before_check, cap_poll) = tokio::sync::oneshot::channel();
        let _task = start_harness_cap_wake(hub, |pipe| {
            pipe.set_harness_cap_poll_hook(before_check);
        }).await;
        let (snapshot, _) = harness_cap_request(console, "/api/socialV2/wake-snapshot").await;
        harness_cap_response(snapshot, "application/json", "null").await;
        let (request, _) = harness_cap_request(model, "/v1/chat/completions").await;
        let release_check = cap_poll.await.unwrap();

        let turns = crate::turn_ledger::read_turns(&hub.context).unwrap();
        let turn_id = turns
            .iter()
            .find(|t| t.key == HARNESS_CAP_KEY)
            .unwrap()
            .id
            .clone();
        let chunk = json!({"id":"cap-fixture","object":"chat.completion.chunk","model":"fake-chat",
            "choices":[{"index":0,"delta":{"role":"assistant","content":"finished before cap"},"finish_reason":null}]});
        let end = json!({"id":"cap-fixture","object":"chat.completion.chunk","model":"fake-chat",
            "choices":[{"index":0,"delta":{},"finish_reason":"stop"}]});
        let body = format!("data: {chunk}\n\ndata: {end}\n\ndata: [DONE]\n\n");
        harness_cap_response(request, "text/event-stream", &body).await;

        // The 100 ms branch already won select, but the runner can commit while the check is paused.
        let harness = crate::harness::Harness::open(&hub.context).unwrap();
        loop {
            match harness.status(&turn_id).unwrap().unwrap() {
                crate::harness::Status::Running => tokio::time::sleep(std::time::Duration::from_millis(5)).await,
                crate::harness::Status::Completed(text) => {
                    assert_eq!(text, "finished before cap");
                    break;
                }
                status => panic!("the harness did not complete before the cap check: {status:?}"),
            }
        }
        set_harness_cap_engagement(&hub.context, Value::Null);
        release_check.send(()).unwrap();
        wait_for_harness_cap_wake(hub).await;
        let current = social_state::token(&hub.context, HARNESS_CAP_KEY).unwrap().unwrap();
        assert_ne!(current, hub.active[HARNESS_CAP_KEY].admitted_token(), "the cap check must rotate the token");
        turn_id
    }

    #[tokio::test]
    async fn ticket159_reserved2_harness_completion_wins_the_cap_race() {
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            let model = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let (_root, mut hub, console) = harness_cap_fixture("harness-cap-completion", Some(model.local_addr().unwrap())).await;
            let turn_id = finish_harness_before_cap_poll(&mut hub, &console, &model).await;

            let turn = crate::turn_ledger::read_turn(&hub.context, &turn_id).unwrap();
            assert_eq!(turn.as_ref().map(|t| t.state), Some(crate::turn_ledger::State::Completed),
                "the cap check must preserve the runner's completed turn");
            assert_eq!(turn.unwrap().outcome_reason, "ok");

            // A queued urgent follow-up is already covered according to the companion console.
            let urgent = format!("{HARNESS_CAP_KEY}|message:2");
            hub.journal.record_received(urgent.clone(), HARNESS_CAP_KEY.into(), "{}".into(), 2).await.unwrap();
            hub.awaiting.insert(HARNESS_CAP_KEY.into(), vec![urgent.clone()]);
            hub.queued_messages.insert(HARNESS_CAP_KEY.into(), vec![(2, urgent.clone())]);
            hub.ready.push((HARNESS_CAP_KEY.into(), "atMention".into()));
            let current = social_state::token(&hub.context, HARNESS_CAP_KEY).unwrap().unwrap();
            let receipt = async {
                let (request, evidence) = harness_cap_request(&console, "/api/socialV2/wake-snapshot").await;
                assert_eq!(evidence, json!({"key":HARNESS_CAP_KEY,"token":current,"turnId":turn_id,"readOnly":true}));
                harness_cap_response(request, "application/json", r#"{"urgentDeliveredSeqs":[2]}"#).await;
            };
            let (tick, ()) = tokio::join!(hub.tick("bot", 9001), receipt);
            tick.unwrap();
            let stage = hub.journal.run(move |j| j.stage_of(&urgent)).await.unwrap();
            assert_eq!(stage.as_deref(), Some("handled"));
            assert_ne!(remove_fixture_wake(&mut hub).await.as_deref(), Some("atMention"),
                "covered ingress must not wake another turn");
        }).await.expect("the completion cap fixture must settle");
    }

    #[tokio::test]
    async fn ticket159_reserved2_harness_completion_after_cap_rotation_checks_closure() {
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            let model = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let (_root, mut hub, console) = harness_cap_fixture("harness-cap-closure", Some(model.local_addr().unwrap())).await;
            finish_harness_before_cap_poll(&mut hub, &console, &model).await;
            hub.tick("bot", 9001).await.unwrap();
            let reminder = remove_fixture_wake(&mut hub).await;
            let state = hub.state().unwrap();
            assert_eq!(state["conversations"][HARNESS_CAP_KEY]["wakeConfig"]["noActionCount"], 1,
                "completed turns must count no action after an owned cap rotation");
            assert_eq!(reminder.as_deref(), Some("wakeReminder"));
        }).await.expect("the closing reminder fixture must settle");
    }

    #[tokio::test]
    async fn exhausted_wait_closes_after_final_response() {
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            let model = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let (_root, mut hub, console) = harness_cap_fixture("wait-limit-closeout", Some(model.local_addr().unwrap())).await;
            let key = HARNESS_CAP_KEY;
            let _task = start_harness_cap_wake(&mut hub, |_| {}).await;
            let (snapshot, _) = harness_cap_request(&console, "/api/socialV2/wake-snapshot").await;
            harness_cap_response(snapshot, "application/json", "null").await;
            let (request, _) = harness_cap_request(&model, "/v1/chat/completions").await;
            let turns = crate::turn_ledger::read_turns(&hub.context).unwrap();
            let turn = turns.iter().find(|t| t.key == key).unwrap().id.clone();
            let token = hub.active[key].admitted_token();
            let epoch = crate::send_outbox::token_epoch(&token);
            let scope = format!("{epoch}:{turn}");
            let cfg = hub.context.load_config().unwrap();
            let max = social_state::wait_policy(&cfg).max_per_turn;
            let refunds = social_state::turn_send_cap(&cfg);
            let wake = conversation_state::update_raw(&hub.context, |state| {
                let conv = &mut state["conversations"][key];
                conv["waitBudget"] = json!({"scope":scope,"used":max-1,"refunds":refunds});
                conv["lastUnreadSeq"] = json!(1);
                conv["wakeConfig"]["triggers"]["atMention"] = json!(true);
                conv["wakeConfig"]["infinite"] = json!(true);
                conv["wakeConfig"]["sleepUntil"] = Value::Null;
                Ok(conv["wakeConfig"].clone())
            }).unwrap();
            let seq = social_state::record_reserved2_incoming(&hub.context, &cfg, key, "final-wait-question",
                json!({"text":"fixture question","time":crate::turn_ledger::now_ms(),"atSelf":true,"isSelf":false})).unwrap();
            let (status, wait) = console::agent_request(&hub.context, "POST", "/api/socialV2/wait",
                Some(&json!({"key":key,"purpose":"messages","timeoutMs":1000})), &token);
            assert_eq!(status, 200, "{wait}");
            assert_eq!(wait["newMessages"].as_array().unwrap().last().unwrap()["seq"], seq);
            assert_eq!(wait["waitLimitReached"], true);
            assert!(wait["nextAction"].is_null(), "the question gets a response step: {wait}");

            let chunk = json!({"id":"wait-limit","object":"chat.completion.chunk","model":"fake-chat",
                "choices":[{"index":0,"delta":{"role":"assistant","content":"finished after answering"},"finish_reason":null}]});
            let end = json!({"id":"wait-limit","object":"chat.completion.chunk","model":"fake-chat",
                "choices":[{"index":0,"delta":{},"finish_reason":"stop"}]});
            let body = format!("data: {chunk}\n\ndata: {end}\n\ndata: [DONE]\n\n");
            harness_cap_response(request, "text/event-stream", &body).await;
            wait_for_harness_cap_wake(&hub).await;

            let ended = crate::turn_ledger::read_turn(&hub.context, &turn).unwrap().unwrap();
            assert_eq!(ended.outcome_reason, "observationSleep", "an exhausted turn closes after its response");
            hub.tick("bot", 9001).await.unwrap();
            assert!(remove_fixture_wake(&mut hub).await.is_none(), "no closeout reminder is dispatched");
            assert_eq!(hub.state().unwrap()["conversations"][key]["wakeConfig"], wake);
        }).await.expect("the wait-limit fixture must settle");
    }

    #[tokio::test]
    async fn ticket159_reserved2_harness_observation_cap_completes_both_stores() {
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            let model = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let (_root, mut hub, console) = harness_cap_fixture("harness-cap-observation", Some(model.local_addr().unwrap())).await;
            let (before_check, cap_poll) = tokio::sync::oneshot::channel();
            let _task = start_harness_cap_wake(&mut hub, |pipe| {
                pipe.set_harness_cap_poll_hook(before_check);
            }).await;
            let (snapshot, _) = harness_cap_request(&console, "/api/socialV2/wake-snapshot").await;
            harness_cap_response(snapshot, "application/json", "null").await;
            let (request, _) = harness_cap_request(&model, "/v1/chat/completions").await;
            let release_check = cap_poll.await.unwrap();
            let call = json!({"index":0,"id":"observe","type":"function","function":{
                "name":"qq_wait_for_messages","arguments":r#"{"key":"","token":"","purpose":"messages","timeoutMs":60000}"#
            }});
            let chunk = json!({"id":"observation-fixture","object":"chat.completion.chunk","model":"fake-chat",
                "choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[call]},"finish_reason":null}]});
            let end = json!({"id":"observation-fixture","object":"chat.completion.chunk","model":"fake-chat",
                "choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]});
            let body = format!("data: {chunk}\n\ndata: {end}\n\ndata: [DONE]\n\n");
            harness_cap_response(request, "text/event-stream", &body).await;
            let (wait, input) = harness_cap_request(&console, "/api/socialV2/wait").await;
            assert_eq!(input["purpose"], "messages");

            let turns = crate::turn_ledger::read_turns(&hub.context).unwrap();
            let turn_id = turns.iter().find(|t| t.key == HARNESS_CAP_KEY).unwrap().id.clone();
            let token = hub.active[HARNESS_CAP_KEY].admitted_token();
            let generation = crate::send_outbox::token_epoch(&token);
            let _lease = social_state::hold_test_observation_wait(&hub.context, HARNESS_CAP_KEY, &token, &turn_id);
            set_harness_cap_engagement(&hub.context, Value::Null);
            release_check.send(()).unwrap();
            while social_state::token(&hub.context, HARNESS_CAP_KEY).unwrap().as_deref() == Some(token.as_str()) {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            harness_cap_http_response(wait, "403 Forbidden", "application/json", "{}").await;
            wait_for_harness_cap_wake(&hub).await;
            hub.tick("bot", 9001).await.unwrap();

            let ended = crate::turn_ledger::read_turn(&hub.context, &turn_id).unwrap().unwrap();
            assert_eq!(ended.state, crate::turn_ledger::State::Completed);
            assert_eq!(ended.outcome_reason, "observationSleep");
            let db = rusqlite::Connection::open(hub.context.data_dir().join("conversations.db")).unwrap();
            let state: String = db.query_row("SELECT state FROM turns WHERE id=?1", [&turn_id], |row| row.get(0)).unwrap();
            assert_eq!(state, "completed", "the conversation store must agree with the observation sleep ledger end");
            let harness = crate::harness::Harness::open(&hub.context).unwrap();
            assert!(matches!(harness.status(&turn_id).unwrap(), Some(crate::harness::Status::ObservationSleep)));
            let receipt = harness.wake_briefing(HARNESS_CAP_KEY, &generation).unwrap();
            assert!(receipt["installed"].is_object(), "the completed observation must be eligible as a briefing receipt");
        }).await.expect("the observation cap fixture must settle");
    }

    #[tokio::test]
    async fn hard_cap_observation_sleep_rearms_consumed_finite_deadline() {
        observation_sleep_after_cap(false).await;
    }

    #[tokio::test]
    async fn service_loss_repair_observation_sleep_reopens_before_the_hub_tick() {
        observation_sleep_after_cap(true).await;
    }

    async fn observation_sleep_after_cap(restart: bool) {
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            let model = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let (_root, mut hub, console) = harness_cap_fixture("harness-cap-rearm-sleep", Some(model.local_addr().unwrap())).await;
            let mut cfg = hub.context.load_config().unwrap();
            cfg["socialV2"]["wake"]["recommendedSleepMinMs"] = json!(75_000);
            cfg["socialV2"]["wake"]["recommendedSleepMaxMs"] = json!(90_000);
            hub.context.write_atomic(RuntimeArea::Config, "config.json", cfg.to_string().as_bytes()).unwrap();
            let at = crate::turn_ledger::now_ms();
            conversation_state::update_raw(&hub.context, |state| {
                let wake = &mut state["conversations"][HARNESS_CAP_KEY]["wakeConfig"];
                wake["infinite"] = json!(false);
                wake["sleepUntil"] = if restart { json!(crate::sticker::iso_at(at + 600_000)) } else { Value::Null };
                Ok(())
            }).unwrap();

            let dispatch = restart.then(|| {
                let (previous, _) = social_state::claim_reserved2_wake(
                    &hub.context, HARNESS_CAP_KEY, "atMention", at, None,
                ).unwrap();
                set_harness_cap_engagement(&hub.context, json!(at + 60_000));
                (at, json!({"wakeConfig":previous["wakeConfig"],"lastWakeReason":previous["lastWakeReason"]}))
            });
            let (before_check, cap_poll) = tokio::sync::oneshot::channel();
            let _task = start_cap_with_claim(&mut hub, dispatch, |pipe| {
                pipe.set_harness_cap_poll_hook(before_check);
            }).await;
            let (snapshot, _) = harness_cap_request(&console, "/api/socialV2/wake-snapshot").await;
            harness_cap_response(snapshot, "application/json", "null").await;
            let (request, _) = harness_cap_request(&model, "/v1/chat/completions").await;
            let release_check = cap_poll.await.unwrap();
            let call = json!({"index":0,"id":"observe","type":"function","function":{
                "name":"qq_wait_for_messages","arguments":r#"{"key":"","token":"","purpose":"messages","timeoutMs":60000}"#
            }});
            let chunk = json!({"id":"rearm-sleep-fixture","object":"chat.completion.chunk","model":"fake-chat",
                "choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[call]},"finish_reason":null}]});
            let end = json!({"id":"rearm-sleep-fixture","object":"chat.completion.chunk","model":"fake-chat",
                "choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]});
            let body = format!("data: {chunk}\n\ndata: {end}\n\ndata: [DONE]\n\n");
            harness_cap_response(request, "text/event-stream", &body).await;
            let (wait, input) = harness_cap_request(&console, "/api/socialV2/wait").await;
            assert_eq!(input["purpose"], "messages");

            let turns = crate::turn_ledger::read_turns(&hub.context).unwrap();
            let turn_id = turns.iter().find(|t| t.key == HARNESS_CAP_KEY).unwrap().id.clone();
            let token = hub.active[HARNESS_CAP_KEY].admitted_token();
            let _lease = social_state::hold_test_observation_wait(&hub.context, HARNESS_CAP_KEY, &token, &turn_id);
            set_harness_cap_engagement(&hub.context, Value::Null);
            release_check.send(()).unwrap();
            while social_state::token(&hub.context, HARNESS_CAP_KEY).unwrap().as_deref() == Some(token.as_str()) {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            harness_cap_http_response(wait, "403 Forbidden", "application/json", "{}").await;
            wait_for_harness_cap_wake(&hub).await;
            let before_tick = crate::now_ms() as i64;
            if restart {
                assert!(hub.state().unwrap()["conversations"][HARNESS_CAP_KEY]["wakeConfig"]["sleepUntil"].is_null());
                repair_after_worker_exit(&hub);
            } else {
                hub.tick("bot", 9001).await.unwrap();
            }
            let after_tick = crate::now_ms() as i64;

            let ended = crate::turn_ledger::read_turn(&hub.context, &turn_id).unwrap().unwrap();
            assert_eq!(ended.state, crate::turn_ledger::State::Completed);
            assert_eq!(ended.outcome_reason, "observationSleep");
            assert_ne!(social_state::token(&hub.context, HARNESS_CAP_KEY).unwrap().as_deref(), Some(token.as_str()));

            let state = hub.state().unwrap();
            let wake = &state["conversations"][HARNESS_CAP_KEY]["wakeConfig"];
            assert_eq!(wake["infinite"], false);
            assert_eq!(wake["sleepRangeMs"], json!([75_000, 90_000]));
            let until = wake["sleepUntil"].as_str()
                .and_then(crate::wake::parse_iso_ms)
                .expect("hard-cap observationSleep must rearm consumed finite deadline even after cap token rotation");
            assert!(
                until >= before_tick + 75_000 && until <= after_tick + 90_000,
                "rearmed sleepUntil {until} outside [{}, {}]: {wake}",
                before_tick + 75_000,
                after_tick + 90_000
            );
        }).await.expect("the hard-cap observation rearm fixture must settle");
    }

    #[tokio::test]
    async fn ticket159_reserved2_keeps_the_cap_when_a_waiting_wake_gains_a_cli_pin() {
        let fixture = queued_hub("harness-cap-before-cli-admission").await;
        let _root = CleanupRoot(fixture.0.clone());
        let (_root_dir, mut hub) = fixture;
        let key = "group:420042";
        let mut cfg = hub.context.load_config().unwrap();
        cfg["engineDefault"] = json!("harness");
        hub.context.write_atomic(RuntimeArea::Config, "config.json", cfg.to_string().as_bytes()).unwrap();
        hub.ready.retain(|(ready, _)| ready == key);
        let gate = crate::turn_engine::turn_gate(&hub.context, key).await.unwrap();
        hub.tick("bot", 9001).await.unwrap();
        assert!(hub.active[key].route() == turn_engine::TurnRoute::PendingHarness);
        tokio::task::yield_now().await;

        let cap = hub.drivers[key].sched.turn_cap_at().unwrap();
        hub.pump_timers(&cfg, cap);
        assert!(hub.drivers[key].sched.turn_cap_at().is_none(), "the driver must emit and clear its cap");
        assert!(!hub.active[key].task.is_finished(), "the wake must still be waiting at the gate");

        cfg["backends"] = json!({"sessions":{key:"missing-fixture-cli"}});
        hub.context.write_atomic(RuntimeArea::Config, "config.json", cfg.to_string().as_bytes()).unwrap();
        drop(gate);

        let completed = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !hub.active[key].task.is_finished() {
                tokio::task::yield_now().await;
            }
        }).await;
        if completed.is_err() {
            let active = hub.active.remove(key).unwrap();
            active.task.abort();
            let _ = active.task.await;
            panic!("the expired wake did not settle after the gate opened");
        }
        hub.tick("bot", 9001).await.unwrap();

        assert!(!crate::turn_ledger::read_turns(&hub.context).unwrap().iter()
            .any(|t| t.key == key));
        assert!(!hub.retries.contains_key(key));
    }

    /// Engagement window: while she is engaged the hard cap runs from her last successful send in
    /// the turn; a send from before the turn never extends it; the per-turn ceiling always holds.
    #[tokio::test]
    async fn engage_hub_cap_runs_from_her_last_send_until_the_ceiling() {
        for (label, started_ago, engaged_ago, rotated) in [
            ("engaged", 515_014, 1000, false),
            ("ceiling", 1_800_014, 1000, true),
            ("stale send", 515_014, 515_015, true),
        ] {
            let (root, mut hub) = queued_hub("engage-cap").await;
            let key = "group:420042";
            hub.ready.clear();
            let now = crate::now_ms() as i64;
            let mut state = hub.state().unwrap();
            state["conversations"][key]["wakeConfig"]["confirmedAt"] = json!(2);
            state["conversations"][key]["engagedAt"] = json!(now - engaged_ago);
            state["conversations"][key]["lastAiReplyAt"] = json!(now - engaged_ago);
            hub.context.write_atomic(RuntimeArea::Data,"social-v2.json",state.to_string().as_bytes()).unwrap();
            assert_eq!(hub.drivers[key].sched.cfg.turn_hard_cap_ms, 515000);
            let driver = hub.drivers.get_mut(key).unwrap();
            driver.sched.turn_started_at = Some(now - started_ago);
            driver.sched.prompt_running = true;
            hub.active.insert(key.into(), Active {
                task:tokio::spawn(async { std::future::pending::<()>().await; turn_engine::TurnOutcome::test_cancelled("cancelled") }),
                inbound:vec![],reason:"atMention".into(),previous:state["conversations"][key].clone(),
                at:now-started_ago,token:"test-token".into(),mode_stamp:hub.mode_stamp.clone(),
                control: turn_engine::TurnControl::default_harness(),
            });
            let result = hub.tick("bot",9001).await;
            let cap_fired = hub.drivers[key].sched.turn_started_at.is_none();
            for active in hub.active.values() { active.task.abort(); }
            drop(hub);
            std::fs::remove_dir_all(root).unwrap();
            result.unwrap();
            assert_eq!(cap_fired, rotated, "{label}: cap_fired={cap_fired}");
        }
    }

    /// Ingress records whether each message is for her (bridge hint only; the model decides).
    #[tokio::test]
    async fn engage_ingress_records_whether_each_message_is_for_her() {
        let (root, mut hub) = queued_hub("engage-for-you").await;
        let key = "group:420042";
        let now = crate::now_ms() as i64;
        let mut state = hub.state().unwrap();
        state["conversations"][key]["lastAiReplyAt"] = json!(now - 1000);
        state["conversations"][key]["recentMessages"] = json!([{"isSelf":true,"text":"好呀","time":now-1000,"replyToUserId":"1002"}]);
        hub.context.write_atomic(RuntimeArea::Data,"social-v2.json",state.to_string().as_bytes()).unwrap();
        let text = |t: &str| json!([{"type":"text","data":{"text":t}}]);
        let at = |qq: i64, t: &str| json!([{"type":"at","data":{"qq":qq}},{"type":"text","data":{"text":t}}]);
        let mut seen = Vec::new();
        for (user, id, message, expected) in [
            (1001, 29101, text("大家晚上好"), false),
            (1001, 29102, text("bot 在吗"), true),
            (1001, 29103, at(9001, " 帮我看看"), true),
            (1002, 29104, text("那就这么定了"), true),
            (1002, 29105, at(1003, " 你看这个"), false),
            // Pokes (review fix 10): one at her is for her; one at someone else is not.
            (1003, 29106, json!({"poke":9001}), true),
            (1002, 29107, json!({"poke":1004}), false),
        ] {
            let frame = match message.get("poke") {
                Some(target) => json!({"post_type":"notice","notice_type":"notify","sub_type":"poke","group_id":420042,
                    "user_id":user,"target_id":target,"sender":{"nickname":format!("u{user}"),"card":""}}),
                None => json!({"post_type":"message","message_type":"group","group_id":420042,"user_id":user,
                    "message_id":id,"sender":{"nickname":format!("u{user}"),"card":""},"message":message}),
            };
            let ev = serde_json::from_value(frame.clone()).unwrap();
            hub.handle(&ev,&frame.to_string(),false,9001,"bot",&HashMap::new()).await.unwrap();
            let state = hub.state().unwrap();
            let stored = state["conversations"][key]["recentMessages"].as_array().unwrap().last().unwrap().clone();
            seen.push((id, stored["forYou"].clone(), stored["forYouReason"].clone(), expected));
        }
        for active in hub.active.values() { active.task.abort(); }
        drop(hub);
        std::fs::remove_dir_all(root).unwrap();
        for (id, for_you, reason, expected) in seen {
            assert_eq!(for_you, json!(expected), "message {id}: {reason}");
            assert!(reason.as_str().is_some_and(|r| !r.is_empty()), "message {id} needs a short reason");
            if id == 29106 { assert_eq!(reason, json!(crate::question::FOR_YOU_POKE), "a poke at her has its own reason"); }
        }
    }

    async fn assert_visual_handover(hub: &mut Hub, key: &str) {
        use crate::media::visual::{wake::Grant, Intake};
        let mut cfg = hub.context.load_config().unwrap();
        cfg["harness"]["model"] = json!("qwen4-max");
        hub.context.write_atomic(RuntimeArea::Config, "config.json", cfg.to_string().as_bytes()).unwrap();
        hub.context.write_atomic(RuntimeArea::Config, "harness-api-key", b"synthetic-visual-key").unwrap();
        let frame = json!({"post_type":"message","message_type":"group","group_id":420042,
            "user_id":1001,"message_id":7,"message":[{"type":"image","data":{"file":"screen.png"}}]});
        let raw = frame.to_string();
        let mut event: crate::Event = serde_json::from_value(frame).unwrap();
        let receipt = event.journal_key(key, &raw);
        event.admission_key = Some(receipt.clone());
        let (admission, epoch) = social_state::capture_admission_with_epoch(&hub.context, key, true).unwrap();
        let routed = admission.mode.clone();
        let intake = Intake::capture(&hub.context, &cfg, key, receipt, &routed, true);
        let grant = Grant::bind(&intake, &event, key, &admission, epoch).unwrap();
        event.admission = Some(admission);
        event.suppress_legacy_media = true;
        let pending = hub.handle_with_config(
            cfg, &routed, &event, &raw, false, 9001, "bot", &HashMap::new(), Some(grant),
        ).await.unwrap();
        assert!(pending.is_none());
        let state = hub.state().unwrap();
        let row = state["conversations"][key]["unread"].as_array().unwrap().last().unwrap();
        assert_eq!(row["messageId"], "7");
        let seq = row["seq"].as_i64().unwrap();
        let opening = hub.wake_visuals.get_mut(key).and_then(|inbox| inbox.take(seq));
        assert!(opening.is_some(), "new unread picture lost before the next Wake");
        assert!(hub.active[key].control.wake_visuals.take(seq).is_none());
    }

    async fn visual_handover_hub(
        key: &str,
        task: tokio::task::JoinHandle<turn_engine::TurnOutcome>,
    ) -> (CleanupRoot, Hub) {
        let (root, mut hub) = queued_hub("visual-handover").await;
        hub.ready.clear();
        hub.active.insert(key.into(), Active {
            task,
            inbound: vec![], reason: "atMention".into(), previous: hub.state().unwrap()["conversations"][key].clone(),
            at: crate::now_ms() as i64, token: "test-token".into(), mode_stamp: hub.mode_stamp.clone(),
            control: turn_engine::TurnControl::default_harness(),
        });
        (CleanupRoot(root), hub)
    }

    #[tokio::test]
    async fn visual_arrival_after_task_finish_before_tick_belongs_to_next_wake() {
        let key = "group:420042";
        let task = tokio::spawn(async { turn_engine::TurnOutcome::test_ok(0) });
        let (_cleanup, mut hub) = visual_handover_hub(key, task).await;
        while !hub.active[key].task.is_finished() { tokio::task::yield_now().await; }
        assert!(hub.observe_turn_epoch(key).unwrap().1);
        assert_visual_handover(&mut hub, key).await;
    }

    #[tokio::test]
    async fn visual_arrival_after_rotation_belongs_to_next_wake() {
        let key = "group:420042";
        for owned in [true, false] {
            let (_cleanup, mut hub) = visual_handover_hub(key, tokio::spawn(std::future::pending())).await;
            let active = &hub.active[key];
            if owned {
                active.control.revoke_epoch(&hub.context, key, &active.token).unwrap().unwrap();
            } else {
                social_state::ensure_or_rotate(&hub.context, key, true).unwrap();
            }
            assert!(!active.task.is_finished());
            assert_eq!(hub.observe_turn_epoch(key).unwrap().1, owned);
            assert_visual_handover(&mut hub, key).await;
            let task = hub.active.remove(key).unwrap().task;
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
        }
    }

    /// Review 5: a turn that completes after its cap but before a tick pumped the cap is not
    /// cancelled on the way out; turn end drops the stale control event.
    #[tokio::test]
    async fn a_turn_that_ends_within_the_cap_grace_is_not_cancelled() {
        let (root, mut hub) = queued_hub("cap-grace").await;
        let key = "group:420042";
        hub.ready.clear();
        let mut state = hub.state().unwrap();
        // The turn closed normally, so completion queues no reminder.
        state["conversations"][key]["wakeConfig"]["confirmedAt"] = json!(2);
        state["conversations"][key]["wakeConfig"]["confirmedBy"] = json!("mark_read");
        hub.context.write_atomic(RuntimeArea::Data,"social-v2.json",state.to_string().as_bytes()).unwrap();
        let now = crate::now_ms() as i64;
        let cap = hub.drivers[key].sched.cfg.turn_hard_cap_ms;
        let driver = hub.drivers.get_mut(key).unwrap();
        driver.sched.turn_started_at = Some(now - cap - 14);
        driver.sched.prompt_running = true;
        hub.active.insert(key.into(), Active {
            task:tokio::spawn(async { turn_engine::TurnOutcome::test_ok(0) }),
            inbound:vec![],reason:"atMention".into(),previous:state["conversations"][key].clone(),
            at:now-cap-14,token:"test-token".into(),mode_stamp:hub.mode_stamp.clone(),control: turn_engine::TurnControl::default_harness(),
        });
        while !hub.active[key].task.is_finished() { tokio::task::yield_now().await; }
        let result = hub.tick("bot",9001).await;
        let token = social_state::token(&hub.context,key).unwrap().unwrap();
        for active in hub.active.values() { active.task.abort(); }
        let turn_started = hub.drivers[key].sched.turn_started_at;
        drop(hub);
        std::fs::remove_dir_all(root).unwrap();
        result.unwrap();
        assert_eq!(token, "test-token", "a finished turn's epoch must not be rotated");
        assert_eq!(turn_started, None);
    }

    /// After a cap cancellation the collector can abandon and rotate again. Only its own
    /// rotation keeps buffered work; an external rotation must still invalidate it.
    #[tokio::test]
    async fn a_capped_turns_own_abandon_rotation_keeps_buffered_work() {
        for own in [true, false] {
            let (root, mut hub) = queued_hub("cap-abandon").await;
            let key = "group:420042";
            hub.ready.clear();
            let now = crate::now_ms() as i64;
            let state = hub.state().unwrap();
            let control = turn_engine::TurnControl::default_harness();
            hub.active.insert(key.into(), Active {
                task:tokio::spawn(async { std::future::pending::<()>().await; turn_engine::TurnOutcome::test_cancelled("cancelled") }),
                inbound:vec![],reason:"atMention".into(),previous:state["conversations"][key].clone(),
                at:now,token:"test-token".into(),mode_stamp:hub.mode_stamp.clone(),
                control: control.clone(),
            });
            let driver = hub.drivers.get_mut(key).unwrap();
            driver.sched.turn_started_at = Some(now);
            driver.sched.prompt_running = true;
            driver.apply(session::Input::Message {reason:"nameMention".into(),seq:2,at_ms:now});
            // The cap cancellation rotated and the hub adopted that epoch.
            let cap_token = social_state::ensure_or_rotate(&hub.context, key, true).unwrap();
            hub.tokens.insert(key.into(), cap_token);
            // Then the collector abandons the attempt (own) or someone else rotates the token.
            let next = social_state::ensure_or_rotate(&hub.context, key, true).unwrap();
            if own { control.set_minted_token_for_test(Some(next.clone())); }
            hub.tick("bot",9001).await.unwrap();
            let retained = hub.drivers.contains_key(key) && hub.awaiting.contains_key(key)
                && !hub.drivers[key].sched.pending.is_empty();
            let adopted = hub.tokens.get(key).cloned();
            for active in hub.active.values() { active.task.abort(); }
            drop(hub);
            std::fs::remove_dir_all(root).unwrap();
            if own {
                assert!(retained, "the capped turn's own rotation invalidated its buffered work");
                assert_eq!(adopted.as_deref(), Some(next.as_str()));
            } else {
                assert!(!retained, "a rotation the turn did not mint must still invalidate");
            }
        }
    }

    #[tokio::test]
    async fn hf129_fix3_successful_cli_completion_consumes_the_base_followup_once() {
        let (root, mut hub) = queued_hub("hf129-fix3-cli-scheduler").await;
        let mut cfg = hub.context.load_config().unwrap();
        cfg["socialV2"]["wake"]["maxWakeConfigReminders"] = json!(1);
        hub.context.write_atomic(RuntimeArea::Config, "config.json", cfg.to_string().as_bytes()).unwrap();
        let key = "group:420042";
        hub.ready.clear();
        hub.awaiting.clear();
        let now = crate::now_ms() as i64;
        let previous = hub.state().unwrap()["conversations"][key].clone();
        let (release, released) = tokio::sync::oneshot::channel();
        hub.active.insert(key.into(), Active {
            task:tokio::spawn(async move { let _ = released.await; turn_engine::TurnOutcome::test_ok(1) }),
            inbound:vec![],reason:"atMention".into(),previous:previous.clone(),at:now,
            token:"test-token".into(),mode_stamp:hub.mode_stamp.clone(),
            control: turn_engine::TurnControl::default_harness(),
        });
        hub.drivers.get_mut(key).unwrap().sched.prompt_running = true;
        let frame = json!({"post_type":"message","message_type":"group","group_id":420042,"user_id":1001,
            "message_id":129501,"message":[{"type":"at","data":{"qq":"9001"}},{"type":"text","data":{"text":"urgent during turn"}}]});
        let event = serde_json::from_value(frame.clone()).unwrap();
        hub.handle(&event,&frame.to_string(),false,9001,"bot",&HashMap::new()).await.unwrap();
        release.send(()).unwrap();
        while !hub.active[key].task.is_finished() { tokio::task::yield_now().await; }
        hub.tick("bot",9001).await.unwrap();
        let mut followup = hub.active.remove(key).expect("the base queue must dispatch one followup");
        assert_eq!(followup.inbound.len(),1);
        assert!(followup.inbound[0].ends_with("message:129501"));
        followup.task.abort();
        let _ = (&mut followup.task).await;
        followup.task = tokio::spawn(async { turn_engine::TurnOutcome::test_ok(1) });
        followup.control.set_route(turn_engine::TurnRoute::Harness);
        while !followup.task.is_finished() { tokio::task::yield_now().await; }
        hub.active.insert(key.into(),followup);
        hub.tick("bot",9001).await.unwrap();
        let extra = hub.active.contains_key(key) || !hub.ready.is_empty()
            || hub.drivers[key].sched.pending_wake_at.is_some() || !hub.drivers[key].sched.pending.is_empty();
        for active in hub.active.values() { active.task.abort(); }
        drop(hub);
        std::fs::remove_dir_all(root).unwrap();
        assert!(!extra,"successful CLI followup must not recreate urgent work");
    }

    // #132: exercise real ingress, token persistence/publication and completion/dispatch.
    // Hooks fix the ordering; the observation is the base queue's exactly-once handoff.
    async fn collector_completion_interleaving(capped: bool, reset: bool) {
        let (root, mut hub) = queued_hub("hf132-collector-completion").await;
        let key = "group:420042";
        hub.ready.clear();
        hub.awaiting.clear();
        let mut cfg = hub.context.load_config().unwrap();
        cfg["socialV2"]["wake"]["maxWakeConfigReminders"] = json!(1);
        hub.context.write_atomic(RuntimeArea::Config,"config.json",cfg.to_string().as_bytes()).unwrap();
        let now = crate::now_ms() as i64;
        let previous = hub.state().unwrap()["conversations"][key].clone();
        let control = turn_engine::TurnControl::default_harness();
        let control_worker = control.clone();
        let (snapshot, observed) = tokio::sync::oneshot::channel::<tokio::sync::oneshot::Sender<()>>();
        hub.tick_snapshot_hook = Some(snapshot);
        let (contended, contention) = std::sync::mpsc::channel();
        if capped { hub.epoch_contended_hook = Some(contended); }
        let engine = turn_engine::TurnEngine::new(&hub.context, &cfg, true).unwrap();
        let context = hub.context.clone();
        let task = tokio::spawn(async move {
            let done = observed.await.unwrap();
            tokio::task::spawn_blocking(move || {
                let mut snapshot_done = Some(done);
                if capped {
                    let done = snapshot_done.take().unwrap();
                    engine.set_rotation_locked_hook(Box::new(move || {
                        // The tick saw T0. Hold publication across slow persistence until
                        // its real adoption path witnesses contention on this mutex.
                        done.send(()).unwrap();
                        contention.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
                    }));
                }
                engine.test_rotate_turn_token(&control_worker, key).unwrap();
                if reset {
                    let (status, reply) = console::admin_request(&context,"POST","/api/socialV2/reset",Some(&json!({})));
                    assert_eq!(status,200,"{reply}");
                }
                if let Some(done) = snapshot_done { done.send(()).unwrap(); }
            }).await.unwrap();
            turn_engine::TurnOutcome::test_err("collector failed after the tick snapshot", false)
        });
        // Ensure completion collection sees the finished collector, without timing sleeps.
        let collector = task.abort_handle();
        let (finished, observed_finish) = tokio::sync::oneshot::channel();
        hub.collector_finished_hook = Some(observed_finish);
        let observer = tokio::spawn(async move {
            while !collector.is_finished() { tokio::task::yield_now().await; }
            let _ = finished.send(());
        });
        hub.active.insert(key.into(), Active {
            task,inbound:vec![],reason:"atMention".into(),previous,at:now,
            token:"test-token".into(),mode_stamp:hub.mode_stamp.clone(),
            control,
        });
        let driver = hub.drivers.get_mut(key).unwrap();
        driver.sched.prompt_running = true;
        driver.sched.turn_started_at = Some(now);
        let frame = json!({"post_type":"message","message_type":"group","group_id":420042,"user_id":1001,
            "message_id":132501,"message":[{"type":"at","data":{"qq":"9001"}},{"type":"text","data":{"text":"unseen urgent after last read"}}]});
        let event = serde_json::from_value(frame.clone()).unwrap();
        hub.handle(&event,&frame.to_string(),false,9001,"bot",&HashMap::new()).await.unwrap();
        hub.tick("bot",9001).await.unwrap();
        observer.await.unwrap();
        let contended = capped && hub.epoch_contended_hook.is_none();
        let mut followup = hub.active.remove(key);
        let dispatched = followup.as_ref().map(|a|a.inbound.clone()).unwrap_or_default();
        if let Some(active) = followup.as_mut() {
            active.task.abort();
            let _ = (&mut active.task).await;
            // Finish the queued follow-up at the scheduler seam; no external backend is used.
            active.task = tokio::spawn(async { turn_engine::TurnOutcome::test_ok(1) });
            active.control.set_route(turn_engine::TurnRoute::Harness);
            while !active.task.is_finished() { tokio::task::yield_now().await; }
        }
        if let Some(active) = followup { hub.active.insert(key.into(),active); }
        hub.tick("bot",9001).await.unwrap();
        let duplicate = hub.active.contains_key(key) || hub.ready.iter().any(|(k,_)|k == key)
            || hub.drivers.get(key).is_some_and(|d|d.sched.pending_wake_at.is_some() || !d.sched.pending.is_empty());
        let wakes = std::fs::read_to_string(root.join("data/logs/rbridge-live-wakes.jsonl")).unwrap_or_default()
            .lines().filter_map(|l|serde_json::from_str::<Value>(l).ok()).filter(|v|v["key"] == key).count();
        let stage = hub.journal.run(move |j|j.stage_of(&format!("{key}|message:132501"))).await.unwrap();
        println!("HF132_INTERLEAVING capped={capped} reset={reset} contended={contended} dispatched={dispatched:?} wakes={wakes} duplicate={duplicate} stage={stage:?}");
        for active in hub.active.values() { active.task.abort(); }
        drop(hub);
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(contended,capped,"capped case must witness mutex contention");
        assert_eq!(dispatched,if reset {vec![]} else {vec![format!("{key}|message:132501")]},"exactly one base follow-up must survive unless explicitly reset");
        assert_eq!(wakes,usize::from(!reset));
        assert!(!duplicate,"completion must not recreate queued work");
        assert_eq!(stage.as_deref(),Some("handled"));
    }

    #[tokio::test]
    async fn hf129_fix4_collector_finishes_between_tick_snapshot_and_collection() {
        for reset in [true,false] { collector_completion_interleaving(false,reset).await; }
    }

    #[tokio::test]
    async fn hf132_capped_collector_rotation_contends_with_tick_adoption() {
        for reset in [true,false] { collector_completion_interleaving(true,reset).await; }
    }

    #[tokio::test]
    async fn hf129_fix4_failed_wait_write_keeps_the_urgent_followup() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for fail_write in [true, false] {
            let (root, mut hub) = queued_hub("hf129-fix4-wait-write").await;
            let key = "group:420042";
            hub.ready.clear();
            hub.awaiting.clear();
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let mut cfg = hub.context.load_config().unwrap();
            cfg["consolePort"] = json!(listener.local_addr().unwrap().port());
            cfg["socialV2"]["wake"]["maxWakeConfigReminders"] = json!(1);
            cfg["socialV2"]["wait"] = json!({"minMs":1,"maxMs":1,"maxPerTurn":2});
            hub.context.write_atomic(RuntimeArea::Config,"config.json",cfg.to_string().as_bytes()).unwrap();
            let mut state = hub.state().unwrap();
            state["conversations"][key]["lastUnreadSeq"] = json!(1);
            state["conversations"][key]["lastReadThroughSeq"] = json!(1);
            hub.context.write_atomic(RuntimeArea::Data,"social-v2.json",state.to_string().as_bytes()).unwrap();
            let now = crate::now_ms() as i64;
            let turn_rec = crate::turn_ledger::Recorder::begin_reserved2(
                &hub.context,
                key,
                "harness",
                "atMention",
                &crate::send_outbox::token_epoch("test-token"),
                &[],
            )
            .unwrap();
            let (finish, finished) = tokio::sync::oneshot::channel();
            hub.active.insert(key.into(), Active {
                task:tokio::spawn(async move { let _ = finished.await; turn_engine::TurnOutcome::test_ok(0) }),
                inbound:vec![],reason:"atMention".into(),previous:state["conversations"][key].clone(),at:now,
                token:"test-token".into(),mode_stamp:hub.mode_stamp.clone(),
                control: turn_engine::TurnControl::default_harness(),
            });
            hub.drivers.get_mut(key).unwrap().sched.prompt_running = true;
            let frame = json!({"post_type":"message","message_type":"group","group_id":420042,"user_id":1001,
                "message_id":129601,"message":[{"type":"at","data":{"qq":"9001"}},{"type":"text","data":{"text":"unseen until a successful wait"}}]});
            let event = serde_json::from_value(frame.clone()).unwrap();
            hub.handle(&event,&frame.to_string(),false,9001,"bot",&HashMap::new()).await.unwrap();
            if fail_write {
                let lock = root.join("data/locks/authority.lock");
                let mut writes = 0;
                crate::runtime::AUTHORITY_WRITE_TEST_HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(move || {
                    writes += 1;
                    // Admission is write 1; fail only the final result/observation write.
                    if writes == 2 {
                        std::fs::remove_file(&lock).unwrap();
                        std::fs::create_dir(&lock).unwrap();
                    }
                })));
            }
            let headers = HashMap::from([("x-agent-token".into(),"test-token".into())]);
            let wait = console::handle_wait_post(&hub.context,&cfg,&headers,
                &json!({"key":key,"purpose":"messages","timeoutMs":1}).to_string());
            crate::runtime::AUTHORITY_WRITE_TEST_HOOK.with(|slot| *slot.borrow_mut() = None);
            if fail_write { std::fs::remove_dir(root.join("data/locks/authority.lock")).unwrap(); }
            if fail_write { assert_eq!(wait.as_ref().unwrap_err().0,500,"{wait:?}"); }
            else { assert_eq!(wait.as_ref().unwrap()["newMessages"][0]["seq"],2); }
            // Serve the real authenticated evidence handler in the same process as the wait.
            let context = hub.context.clone();
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut raw = Vec::new();
                let input = loop {
                    let mut buf = [0;4096];
                    let n = stream.read(&mut buf).await.unwrap();
                    assert!(n > 0);
                    raw.extend_from_slice(&buf[..n]);
                    let Some(split) = raw.windows(4).position(|w| w == b"\r\n\r\n") else { continue };
                    let head = String::from_utf8_lossy(&raw[..split]);
                    let length = head.lines().find_map(|line| {
                        let (name,value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length").then(|| value.trim().parse::<usize>().unwrap())
                    }).unwrap();
                    if raw.len() >= split + 4 + length { break serde_json::from_slice::<Value>(&raw[split+4..split+4+length]).unwrap(); }
                };
                let (status, packet) = console::admin_request(&context,"POST","/api/socialV2/wake-snapshot",Some(&input));
                assert_eq!(status,200);
                let body = packet.to_string();
                let response = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len());
                stream.write_all(response.as_bytes()).await.unwrap();
                packet
            });
            turn_rec.end("completed", "ok").unwrap();
            finish.send(()).unwrap();
            while !hub.active[key].task.is_finished() { tokio::task::yield_now().await; }
            hub.tick("bot",9001).await.unwrap();
            let evidence = tokio::time::timeout(std::time::Duration::from_secs(5),server).await.unwrap().unwrap();
            let followup = hub.active.get(key).is_some_and(|a|a.inbound.iter().any(|k|k.ends_with("message:129601")));
            println!("HF129_FIX4_WAIT fail_write={fail_write} followup={followup} evidence={evidence}");
            for active in hub.active.values() { active.task.abort(); }
            drop(hub);
            std::fs::remove_dir_all(root).unwrap();
            assert_eq!(followup,fail_write,"failed wait must retain the unseen @; successful wait must cover it");
            assert_eq!(evidence["urgentDeliveredSeqs"],if fail_write {json!([])} else {json!([2])});
        }
    }

    // The send runs on a blocking thread; its first hold yields to real hub ingress.
    // Each persistence fault occurs after that arrival and before a response can offer it.
    async fn revision_response_coverage(resuming: bool, fault: &'static str) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (root, mut hub) = queued_hub("hf129-fix1-revision").await;
        let key = "group:420042";
        hub.ready.clear();
        hub.awaiting.clear();
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let mut cfg = hub.context.load_config().unwrap();
        cfg["consolePort"] = json!(listener.local_addr().unwrap().port());
        cfg["socialV2"]["wake"]["maxWakeConfigReminders"] = json!(1);
        cfg["socialV2"]["reply"] = json!({"quietMedianMs":10000,"quietMinMs":10000,"quietMaxMs":10000});
        cfg["socialV2"]["send"] = json!({"firstGapEnabled":false,"duplicateWindowMs":0});
        hub.context.write_atomic(RuntimeArea::Config,"config.json",cfg.to_string().as_bytes()).unwrap();
        let now = crate::now_ms() as i64;
        let mut state = hub.state().unwrap();
        state["conversations"][key]["lastUnreadSeq"] = json!(1);
        state["conversations"][key]["lastReadThroughSeq"] = json!(1);
        state["conversations"][key]["lastIncomingAt"] = json!(now);
        hub.context.write_atomic(RuntimeArea::Data,"social-v2.json",state.to_string().as_bytes()).unwrap();
        let epoch = crate::send_outbox::token_epoch("test-token");
        let turn_rec = crate::turn_ledger::Recorder::begin_reserved2(
            &hub.context,
            key,
            "harness",
            "atMention",
            &epoch,
            &[],
        )
        .unwrap();
        let (finish, finished) = tokio::sync::oneshot::channel();
        hub.active.insert(key.into(), Active {
            task:tokio::spawn(async move { let _ = finished.await; turn_engine::TurnOutcome::test_ok(0) }),
            inbound:vec![],reason:"atMention".into(),previous:state["conversations"][key].clone(),at:now,
            token:"test-token".into(),mode_stamp:hub.mode_stamp.clone(),
            control: turn_engine::TurnControl::default_harness(),
        });
        hub.drivers.get_mut(key).unwrap().sched.prompt_running = true;
        // Batch claims are process-wide, even when fixtures have separate runtime roots.
        let resume_batch_id = crate::turn_ledger::mint_id("revision-resume-");
        if resuming {
            crate::send_outbox::append_record(&hub.context,&json!({"k":"intent","batch":resume_batch_id,
                "key":key,"epoch":epoch,"messages":["obsolete"],"delays":[],"t":now})).unwrap();
        }
        let (arrive, arrival) = tokio::sync::oneshot::channel();
        let (continue_send, continued) = std::sync::mpsc::channel();
        let context = hub.context.clone();
        let fault_root = root.clone();
        let reached = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let fault_reached = reached.clone();
        let sending = tokio::task::spawn_blocking(move || {
            struct Cleanup;
            impl Drop for Cleanup {
                fn drop(&mut self) {
                    console::test_clock::uninstall();
                    crate::runtime::AUTHORITY_WRITE_TEST_HOOK.with(|h| *h.borrow_mut() = None);
                    crate::runtime::APPEND_TEST_HOOK.with(|h| *h.borrow_mut() = None);
                }
            }
            let _cleanup = Cleanup;
            let mut arrive = Some(arrive);
            console::test_clock::install(now, move |_| {
                let Some(arrive) = arrive.take() else { return };
                arrive.send(()).unwrap();
                continued.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
                if fault == "budget" || fault == "settlement" {
                    let lock = fault_root.join("data/locks/authority.lock");
                    let reached = fault_reached.clone();
                    let mut writes = 0;
                    crate::runtime::AUTHORITY_WRITE_TEST_HOOK.with(|h| *h.borrow_mut() = Some(Box::new(move || {
                        writes += 1;
                        if writes == if fault == "budget" {1} else {2} {
                            reached.store(true,std::sync::atomic::Ordering::SeqCst);
                            std::fs::remove_file(&lock).unwrap();
                            std::fs::create_dir(&lock).unwrap();
                        }
                    })));
                } else if fault == "locked" || fault == "sync" {
                    let reached = fault_reached.clone();
                    crate::runtime::APPEND_TEST_HOOK.with(|h| *h.borrow_mut() = Some(Box::new(move |stage,bytes| {
                        let record: Value = serde_json::from_slice(bytes).unwrap();
                        if stage == fault && record["k"] == "superseded" {
                            reached.store(true,std::sync::atomic::Ordering::SeqCst);
                            return Err("injected revision discard failure".into());
                        }
                        Ok(())
                    })));
                }
            });
            let request = if resuming {json!({"key":key,"resumeBatchId":resume_batch_id})}
                else {json!({"key":key,"messages":["obsolete"]})};
            console::agent_request(&context,"POST","/api/socialV2/send-message",Some(&request),"test-token")
        });
        tokio::time::timeout(std::time::Duration::from_secs(10),arrival).await.unwrap().unwrap();
        let frame = json!({"post_type":"message","message_type":"group","group_id":420042,"user_id":1001,
            "message_id":129701,"message":[{"type":"at","data":{"qq":"9001"}},{"type":"text","data":{"text":"urgent during held send"}}]});
        let event = serde_json::from_value(frame.clone()).unwrap();
        hub.handle(&event,&frame.to_string(),false,9001,"bot",&HashMap::new()).await.unwrap();
        continue_send.send(()).unwrap();
        let response = sending.await.unwrap();
        if matches!(fault,"budget"|"settlement") { std::fs::remove_dir(root.join("data/locks/authority.lock")).unwrap(); }
        let failed = fault != "none";
        assert_eq!(reached.load(std::sync::atomic::Ordering::SeqCst),failed,"fault not exercised: {fault}: {response:?}");
        if failed {
            assert!(response.0 >= 500,"{fault}: {response:?}");
            assert!(response.1["newMessages"].is_null(),"{response:?}");
        } else {
            assert_eq!(response.0,200,"{response:?}");
            assert_eq!(response.1["newMessages"][0]["seq"],2,"{response:?}");
            assert_eq!(response.1["readThroughSeq"],2,"{response:?}");
        }
        let context = hub.context.clone();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut raw = Vec::new();
            let input = loop {
                let mut buf = [0;4096];
                let n = stream.read(&mut buf).await.unwrap();
                assert!(n > 0);
                raw.extend_from_slice(&buf[..n]);
                let Some(split) = raw.windows(4).position(|w| w == b"\r\n\r\n") else { continue };
                let head = String::from_utf8_lossy(&raw[..split]);
                let length = head.lines().find_map(|line| {
                    let (name,value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length").then(|| value.trim().parse::<usize>().unwrap())
                }).unwrap();
                if raw.len() >= split + 4 + length { break serde_json::from_slice::<Value>(&raw[split+4..split+4+length]).unwrap(); }
            };
            let (status, packet) = console::admin_request(&context,"POST","/api/socialV2/wake-snapshot",Some(&input));
            assert_eq!(status,200);
            let body = packet.to_string();
            let response = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len());
            stream.write_all(response.as_bytes()).await.unwrap();
            packet
        });
        turn_rec.end("completed", "ok").unwrap();
        finish.send(()).unwrap();
        while !hub.active[key].task.is_finished() { tokio::task::yield_now().await; }
        hub.tick("bot",9001).await.unwrap();
        let evidence = tokio::time::timeout(std::time::Duration::from_secs(5),server).await.unwrap().unwrap();
        let followup = hub.active.get(key).is_some_and(|a|a.inbound.iter().any(|k|k.ends_with("message:129701")));
        println!("HF129_FIX1_REVISION resuming={resuming} fault={fault} response={response:?} followup={followup} evidence={evidence}");
        for active in hub.active.values() { active.task.abort(); }
        drop(hub);
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(followup,failed,"{fault}: failed revision must preserve the base follow-up");
        assert_eq!(evidence["urgentDeliveredSeqs"],if failed {json!([])} else {json!([2])});
    }

    #[tokio::test]
    async fn hf129_fix1_revision_fresh_budget_coverage() {
        revision_response_coverage(false,"budget").await;
    }

    #[tokio::test]
    async fn hf129_fix1_revision_fresh_locked_coverage() {
        revision_response_coverage(false,"locked").await;
    }

    #[tokio::test]
    async fn hf129_fix1_revision_fresh_sync_coverage() {
        revision_response_coverage(false,"sync").await;
    }

    #[tokio::test]
    async fn hf129_fix1_revision_fresh_settlement_coverage() {
        revision_response_coverage(false,"settlement").await;
    }

    #[tokio::test]
    async fn hf129_fix1_revision_fresh_none_coverage() {
        revision_response_coverage(false,"none").await;
    }

    #[tokio::test]
    async fn hf129_fix1_revision_resume_budget_coverage() {
        revision_response_coverage(true,"budget").await;
    }

    #[tokio::test]
    async fn hf129_fix1_revision_resume_locked_coverage() {
        revision_response_coverage(true,"locked").await;
    }

    #[tokio::test]
    async fn hf129_fix1_revision_resume_sync_coverage() {
        revision_response_coverage(true,"sync").await;
    }

    #[tokio::test]
    async fn hf129_fix1_revision_resume_settlement_coverage() {
        revision_response_coverage(true,"settlement").await;
    }

    #[tokio::test]
    async fn hf129_fix1_revision_resume_none_coverage() {
        revision_response_coverage(true,"none").await;
    }

    #[tokio::test]
    async fn missing_token_before_first_wake_preserves_queued_ingress() {
        let (root, mut hub) = queued_hub("missing-token-first-wake").await;
        let mut state = hub.state().unwrap();
        for key in ["group:420042", "group:420043"] {
            state["conversations"][key].as_object_mut().unwrap().remove("agentToken");
            hub.tokens.insert(key.into(), String::new());
        }
        hub.context.write_atomic(RuntimeArea::Data, "social-v2.json", state.to_string().as_bytes()).unwrap();
        hub.tick("bot", 9001).await.unwrap();
        let active_count = hub.active.len();
        for active in hub.active.values() { active.task.abort(); }
        drop(hub);
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(active_count, 2, "an absent, unchanged token must not discard first-wake ingress");
    }

    #[tokio::test]
    async fn a_running_turn_keeps_its_budget_and_the_next_dispatch_adopts_reloaded_settings() {
        let (root, mut hub) = queued_hub("budget-reload").await;
        let key = "group:420042";
        hub.ready.clear();
        let now = crate::now_ms() as i64;
        let state = hub.state().unwrap();
        let (finish, finished) = tokio::sync::oneshot::channel();
        hub.active.insert(key.into(), Active {
            task:tokio::spawn(async move { let _ = finished.await; turn_engine::TurnOutcome::test_cancelled("回合已取消") }),
            inbound:vec![],reason:"atMention".into(),previous:state["conversations"][key].clone(),
            at:now,token:"test-token".into(),mode_stamp:hub.mode_stamp.clone(),control: turn_engine::TurnControl::default_harness(),
        });
        hub.drivers.get_mut(key).unwrap().sched.turn_started_at = Some(now);
        let mut cfg = hub.context.load_config().unwrap();
        cfg["socialV2"]["wake"]["preSleepWaitMs"] = json!(450000);
        hub.context.write_atomic(RuntimeArea::Config,"config.json",cfg.to_string().as_bytes()).unwrap();
        hub.tick("bot",9001).await.unwrap();
        let running_cap = hub.drivers[key].sched.cfg.turn_hard_cap_ms;
        finish.send(()).unwrap();
        while !hub.active[key].task.is_finished() { tokio::task::yield_now().await; }
        hub.ready.push((key.into(),"atMention".into()));
        hub.tick("bot",9001).await.unwrap();
        let next_cap = hub.drivers[key].sched.cfg.turn_hard_cap_ms;
        for active in hub.active.values() { active.task.abort(); }
        drop(hub);
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(running_cap,515000,"a reload must not change a running turn's dispatched budget");
        assert_eq!(next_cap,665000,"a same-tick replacement must use the new collector's budget");
    }

    #[tokio::test]
    async fn settings_invalidation_records_the_fired_predicate_without_tokens() {
        for predicate in ["suspended", "notTaken", "notAllowed", "missing", "tokenChanged"] {
            let (root, mut hub) = queued_hub("invalidation-predicate").await;
            let key = "group:420042";
            hub.ready.clear();
            let mut state = hub.state().unwrap();
            match predicate {
                "suspended" => state["paused"] = json!(true),
                "notTaken" => { hub.groups = vec!["group:420043".into()]; },
                "notAllowed" => {
                    let mut cfg = hub.context.load_config().unwrap();
                    cfg["allow"]["groups"] = json!([420043]);
                    hub.context.write_atomic(RuntimeArea::Config,"config.json",cfg.to_string().as_bytes()).unwrap();
                },
                "missing" => { state["conversations"].as_object_mut().unwrap().remove(key); },
                "tokenChanged" => state["conversations"][key]["agentToken"] = json!("rotated-test-token"),
                _ => unreachable!(),
            }
            hub.context.write_atomic(RuntimeArea::Data,"social-v2.json",state.to_string().as_bytes()).unwrap();
            hub.tick("bot",9001).await.unwrap();
            let log = std::fs::read_to_string(root.join("data/logs/rbridge-live.jsonl")).unwrap();
            let record = log.lines().filter_map(|l|serde_json::from_str::<Value>(l).ok())
                .find(|v|v["key"] == key && v["reason"] == "settings-invalidated").unwrap();
            drop(hub);
            std::fs::remove_dir_all(root).unwrap();
            assert_eq!(record["predicate"],predicate);
            assert!(!log.contains("test-token"));
        }
    }

    #[tokio::test]
    async fn t48_pause_during_claim_keeps_queued_ingress() {
        let fixture = queued_hub("t48-pause-before-claim").await;
        let _cleanup = CleanupRoot(fixture.0.clone());
        let (_, mut hub) = fixture;
        let key = "group:420042";
        let event = format!("{key}|message:1");
        hub.ready.truncate(1);
        let context = hub.context.clone();
        let (snapshot, reached) = tokio::sync::oneshot::channel();
        hub.tick_snapshot_hook = Some(snapshot);
        let pause = async {
            let resume = reached.await.unwrap();
            crate::conversation_state::update_raw(&context, |state| {
                state["paused"] = json!(true);
                Ok(())
            }).unwrap();
            resume.send(()).unwrap();
        };
        let (tick, ()) = tokio::join!(hub.tick("bot", 9001), pause);
        tick.unwrap();

        for _ in 0..2 {
            assert_eq!(hub.awaiting.get(key).map(Vec::as_slice), Some(std::slice::from_ref(&event)),
                "pausing during the claim must preserve queued ingress");
            assert!(hub.active.is_empty());
            let check = event.clone();
            assert_eq!(hub.journal.run(move |j| j.stage_of(&check)).await.unwrap().as_deref(), Some("received"));
            hub.tick("bot", 9001).await.unwrap();
        }
        crate::conversation_state::update_raw(&hub.context, |state| {
            state["paused"] = json!(false);
            Ok(())
        }).unwrap();
        hub.tick("bot", 9001).await.unwrap();
        let active = hub.active.remove(key).expect("the queued wake must dispatch after unpause");
        assert_eq!(active.inbound, [event]);
        active.task.abort();
        let _ = active.task.await;
        drop(hub);
    }

    #[tokio::test]
    async fn review_claim_failure_requeues_all_drained_jobs_with_bounded_retry() {
        let (root, mut hub) = queued_hub("claim-fault").await;
        std::fs::create_dir_all(root.join("data/locks/social-v2.lock")).unwrap();
        assert_predispatch_retry(&mut hub).await;
        for attempt in 2..=4 {
            for (at, _) in hub.retries.values_mut() { *at = 0; }
            hub.tick("bot", 9001).await.unwrap();
            assert_eq!(hub.failures["group:420042"], attempt);
        }
        assert!(hub.retries.is_empty(), "retry must stop after three retries");
        assert!(hub.ready.is_empty());
        drop(hub);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn review_log_failure_rolls_back_claim_and_preserves_every_drained_job() {
        let (root, mut hub) = queued_hub("log-fault").await;
        let log = root.join("data/logs/rbridge-live-wakes.jsonl");
        std::fs::create_dir(&log).unwrap();
        assert_predispatch_retry(&mut hub).await;
        std::fs::remove_dir(log).unwrap();
        for (at, _) in hub.retries.values_mut() { *at = 0; }
        hub.tick("bot", 9001).await.unwrap();
        assert_eq!(hub.active.len(), 2, "at-only jobs must dispatch after the fault clears without ingress");
        for active in hub.active.values() { active.task.abort(); }
        drop(hub);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn review_crash_after_finite_claim_before_task_poll_recovers_timer_without_ingress() {
        let (root, mut hub) = queued_hub("finite-claim-crash").await;
        let key = "group:420042";
        hub.ready = vec![(key.into(), "timeout".into())];
        hub.awaiting.clear();
        let mut state = hub.state().unwrap();
        let deadline = json!("2000-01-01T00:00:00.000Z");
        state["conversations"][key]["wakeConfig"]["infinite"] = json!(false);
        state["conversations"][key]["wakeConfig"]["sleepUntil"] = deadline.clone();
        hub.context.write_atomic(RuntimeArea::Data, "social-v2.json", state.to_string().as_bytes()).unwrap();
        hub.tick("bot", 9001).await.unwrap();
        // The current-thread runtime cannot poll the spawned pipeline until this task yields.
        // Abort at the actual persisted claim / task-start boundary, just as a process kill does.
        assert!(crate::turn_ledger::read_turns(&hub.context).unwrap().is_empty());
        hub.active.remove(key).unwrap().task.abort();
        let context = hub.context.clone();
        let journal = hub.journal.clone();
        drop(hub);
        assert_eq!(context.read_social_state().unwrap()["conversations"][key]["wakeConfig"]["sleepUntil"], deadline, "crash consumed the only durable timer before any turn existed");
        let mut restarted = Hub::new(&context, journal, vec![key.into()]);
        restarted.tick("bot", 9001).await.unwrap();
        assert_eq!(restarted.active[key].reason, "timeout", "restart must recover a timer-only wake with proactive scheduling disabled");
        restarted.active[key].task.abort();
        drop(restarted);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn review_recovery_restored_deadline_rearms_an_existing_idle_driver() {
        let (root, mut hub) = queued_hub("restored-timer").await;
        let key = "group:420042";
        hub.ready.clear();
        hub.awaiting.clear();
        let mut state = hub.state().unwrap();
        state["conversations"][key]["wakeConfig"]["confirmedAt"] = json!(2);
        state["conversations"][key]["wakeConfig"]["infinite"] = json!(false);
        state["conversations"][key]["wakeConfig"]["sleepUntil"] = json!("2000-01-01T00:00:00.000Z");
        hub.context.write_atomic(RuntimeArea::Data, "social-v2.json", state.to_string().as_bytes()).unwrap();
        let at = crate::now_ms() as i64;
        let (previous, token) = social_state::claim_reserved2_wake(&hub.context, key, "timeout", at, None).unwrap();
        social_state::consume_reserved2_deadline(&hub.context, key, &token, at, &previous).unwrap();
        // Startup can create the idle driver before asynchronous recovery restores this lease.
        hub.tick("bot", 9001).await.unwrap();
        assert!(!hub.active.contains_key(key));
        social_state::rollback_reserved2_wake(&hub.context, key, at, &previous).unwrap();
        hub.tick("bot", 9001).await.unwrap();
        assert!(hub.active.contains_key(key), "recovery restored a deadline but the already-synced driver never noticed it");
        hub.active[key].task.abort();
        drop(hub);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn refreshed_default_wake_config_reaches_a_running_driver_without_a_new_confirmation() {
        // Default wake-config refreshes preserve `confirmedAt`, so `WakeSync` diffs the whole config
        // rather than relying on `confirmedAt` alone (pinned by this test).
        let (root, mut hub) = queued_hub("refreshed-default").await;
        let key = "group:420042";
        hub.ready.clear();
        hub.awaiting.clear();
        let mut state = hub.state().unwrap();
        state["conversations"][key]["wakeConfig"]["confirmedBy"] = json!("default");
        hub.context.write_atomic(RuntimeArea::Data, "social-v2.json", state.to_string().as_bytes()).unwrap();
        hub.tick("bot", 9001).await.unwrap();
        assert_eq!(hub.drivers[key].sched.wc.batch_window_ms, None);
        assert!(!hub.drivers[key].sched.wc.mode_active);
        // The operator changes a default: same record, same `confirmedAt`, new settings.
        let mut state = hub.state().unwrap();
        state["conversations"][key]["wakeConfig"]["batchWindowMs"] = json!(4500);
        state["conversations"][key]["wakeConfig"]["mode"] = json!("active");
        state["conversations"][key]["wakeConfig"]["triggers"]["keywords"] = json!(["refreshed"]);
        hub.context.write_atomic(RuntimeArea::Data, "social-v2.json", state.to_string().as_bytes()).unwrap();
        hub.tick("bot", 9001).await.unwrap();
        let wc = &hub.drivers[key].sched.wc;
        assert_eq!(wc.batch_window_ms, Some(4500), "the live driver kept the old batch window");
        assert!(wc.mode_active);
        assert_eq!(wc.keywords, vec!["refreshed".to_string()]);
        // A counter the bridge itself bumps is not a settings change and must not reset timers.
        hub.drivers.get_mut(key).unwrap().sched.pending_wake_at = Some(crate::now_ms() as i64 + 60_000);
        let mut state = hub.state().unwrap();
        state["conversations"][key]["wakeConfig"]["wakeCount"] = json!(7);
        state["conversations"][key]["wakeConfig"]["lastWakeAt"] = json!(123);
        hub.context.write_atomic(RuntimeArea::Data, "social-v2.json", state.to_string().as_bytes()).unwrap();
        hub.tick("bot", 9001).await.unwrap();
        assert!(hub.drivers[key].sched.pending_wake_at.is_some(), "a counter update dropped the pending wake");
        drop(hub);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn review_busy_reply_timer_rearms_and_current_reply_suppresses_extra_turn() {
        let (root, mut hub) = queued_hub("busy-reply-timer").await;
        let key = "group:420042";
        hub.ready.clear();
        hub.awaiting.clear();
        let now = crate::now_ms() as i64;
        let mut state = hub.state().unwrap();
        state["conversations"][key]["lastAiReplyAt"] = json!(now - 5000);
        state["conversations"][key]["lastIncomingAt"] = json!(now - 4000);
        hub.context.write_atomic(RuntimeArea::Data, "social-v2.json", state.to_string().as_bytes()).unwrap();
        let driver = hub.drivers.get_mut(key).unwrap();
        driver.sched.cfg.auto_reply_check_ms = 1000;
        driver.apply(session::Input::ReplySent { at_ms: now - 5000, text: "first send".into() });
        let (release, wait) = tokio::sync::oneshot::channel();
        hub.active.insert(key.into(), Active {
            task: tokio::spawn(async move { wait.await.unwrap(); turn_engine::TurnOutcome::test_ok(0) }),
            inbound: vec![], reason: "atMention".into(), previous: state["conversations"][key].clone(),
            at: now - 3000, token: "test-token".into(), mode_stamp: hub.mode_stamp.clone(), control: turn_engine::TurnControl::default_harness(),
        });
        driver.sched.turn_started_at = Some(now - 3000);
        hub.tick("bot", 9001).await.unwrap();
        // The first send's check expires while the new message's turn is still running.
        assert!(hub.active.contains_key(key));
        state["conversations"][key]["lastAiReplyAt"] = json!(now + 1);
        state["conversations"][key]["unread"] = json!([]);
        state["conversations"][key]["wakeConfig"]["confirmedAt"] = json!(2);
        state["conversations"][key]["wakeConfig"]["confirmedBy"] = json!("mark_read");
        hub.context.write_atomic(RuntimeArea::Data, "social-v2.json", state.to_string().as_bytes()).unwrap();
        release.send(()).unwrap();
        while !hub.active[key].task.is_finished() { tokio::task::yield_now().await; }
        hub.tick("bot", 9001).await.unwrap();
        assert!(!hub.active.contains_key(key), "expired busy reply-check became an unconditional extra turn after an actual reply and read mark");
        let d = hub.drivers.get_mut(key).unwrap();
        assert!(d.pump(now + 120_000).is_empty(), "rearmed reply-check must inspect current reply state");
        drop(hub);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_replayed_inbound_event_does_not_write_a_second_activity_line() {
        let root = crate::install_root::development_root(std::env::temp_dir().join(format!("her-replay-activity-{}", crate::turn_ledger::mint_id(""))));
        for dir in ["config", "data", "resources", "user/dsh"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("config/config.json"), json!({"consoleToken":"synthetic-replay-token","allow":{"groups":[420042]},"slang":{"enabled":false}}).to_string()).unwrap();
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        std::fs::write(root.join("dependencies.json"), r#"{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1","onebot_ws":"ws://127.0.0.1:1"}"#).unwrap();
        let key = "group:420042";
        let state = json!({"conversations":{key:{"agentToken":"test-token","bootstrapSent":true,"unread":[],"recentMessages":[],"wakeConfig":{"confirmedAt":1,"mode":"diving","infinite":true,"triggers":{"atMention":true}}}}});
        std::fs::write(root.join("data/social-v2.json"), state.to_string()).unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        let journal = inbound::SharedJournal::new(inbound::Journal::open(&context).unwrap());
        let mut hub = Hub::new(&context, journal, vec![key.into()]);
        hub.tick("bot", 9001).await.unwrap();
        let frame = json!({"post_type":"message","message_type":"group","group_id":420042,"user_id":1001,"message_id":16201,"message":[{"type":"text","data":{"text":"logged once"}}]});
        let ev: crate::Event = serde_json::from_value(frame.clone()).unwrap();
        hub.handle(&ev, &frame.to_string(), false, 9001, "bot", &HashMap::new()).await.unwrap();
        // After a restart the journal hands the same event back with `replayed` set.
        hub.handle(&ev, &frame.to_string(), true, 9001, "bot", &HashMap::new()).await.unwrap();
        let log = std::fs::read_to_string(root.join("data/qq-activity.log")).unwrap_or_default();
        assert_eq!(log.matches("[mimic] 收到一则新的会话来信，已经顺手记入未读待办列表以便稍后处理：logged once").count(), 1, "{log}");
        drop(hub);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn configuration_written_just_before_ingress_keeps_the_new_batch() {
        let root = crate::install_root::development_root(std::env::temp_dir().join(format!("her-config-ingress-{}", crate::turn_ledger::mint_id(""))));
        for dir in ["config", "data", "resources", "user/dsh"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("config/config.json"), json!({"consoleToken":"synthetic-config-token","allow":{"groups":[420042]},"slang":{"enabled":false},"socialV2":{"wake":{"batchWindowMs":1000}}}).to_string()).unwrap();
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        std::fs::write(root.join("dependencies.json"), r#"{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1","onebot_ws":"ws://127.0.0.1:1"}"#).unwrap();
        let key = "group:420042";
        let mut state = json!({"conversations":{key:{"agentToken":"test-token","bootstrapSent":true,"unread":[],"recentMessages":[],"wakeConfig":{"confirmedAt":1,"mode":"diving","infinite":true,"batchWindowMs":1000,"triggers":{"atMention":true}}}}});
        let path = root.join("data/social-v2.json");
        std::fs::write(&path, state.to_string()).unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        let journal = inbound::SharedJournal::new(inbound::Journal::open(&context).unwrap());
        let mut hub = Hub::new(&context, journal, vec![key.into()]);
        hub.tick("bot", 9001).await.unwrap();
        state["conversations"][key]["wakeConfig"]["confirmedAt"] = json!(2);
        state["conversations"][key]["wakeConfig"]["mode"] = json!("active");
        state["conversations"][key]["wakeConfig"]["triggers"]["anyMessage"] = json!(true);
        std::fs::write(&path, state.to_string()).unwrap();
        let frame = json!({"post_type":"message","message_type":"group","group_id":420042,"user_id":1001,"message_id":16102,"message":[{"type":"text","data":{"text":"active message"}}]});
        let ev = serde_json::from_value(frame.clone()).unwrap();
        hub.handle(&ev, &frame.to_string(), false, 9001, "bot", &HashMap::new()).await.unwrap();
        hub.tick("bot", 9001).await.unwrap();
        assert_eq!(hub.drivers[key].sched.pending_wake_reason.as_deref(), Some("anyMessage"), "configuration adoption discarded the first active-mode message");
        drop(hub);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn t48_denied_ingress_leaves_bootstrap_unclaimed() {
        let (root, hub) = queued_hub("t48-denied-ingress").await;
        let _cleanup = CleanupRoot(root);
        let mut hub = hub;
        hub.ready.clear();
        let key = "group:420042";
        let mut state = hub.state().unwrap();
        state["conversations"][key]["bootstrapSent"] = json!(false);
        hub.context.write_atomic(RuntimeArea::Data, "social-v2.json", state.to_string().as_bytes()).unwrap();
        for (id, allow, deny) in [
            (48, json!([]), json!([])),
            (49, json!([420042]), json!([420042])),
        ] {
            let mut cfg = hub.context.load_config().unwrap();
            cfg["allow"]["groups"] = allow;
            cfg["deny"] = json!({"groups":deny});
            cfg["allowAllWhenEmpty"] = json!(true);
            cfg["slang"] = json!({"enabled":false});
            let frame = json!({"post_type":"message","message_type":"group","group_id":420042,"user_id":1001,
                "message_id":id,"message":[{"type":"text","data":{"text":"fixture wake"}}]});
            let raw = frame.to_string();
            let ev = serde_json::from_value(frame).unwrap();
            hub.handle_with_config(cfg, &social_state::mode_stamp(&hub.context).unwrap(), &ev, &raw, false, 9001, "bot", &HashMap::new(), None).await.unwrap();
            let event_key = inbound::event_key(key, "message", Some(&id.to_string()), &raw);
            assert_eq!(hub.journal.run(move |j| j.stage_of(&event_key)).await.unwrap(), None,
                "refused ingress must never enter wake evaluation");
            assert_eq!(hub.state().unwrap()["conversations"][key]["bootstrapSent"], false);
            assert!(hub.ready.is_empty() && hub.active.is_empty());
        }
        assert!(crate::turn_ledger::read_turns(&hub.context).unwrap().is_empty());
        assert!(crate::send_outbox::read_records(&hub.context).unwrap().is_empty());
    }

    /// #186: the reserved2 ingress gate reads the allow and deny lists of each event's configuration.
    #[tokio::test]
    async fn t186_ingress_reads_allow_and_deny_from_each_events_configuration() {
        let root = crate::install_root::development_root(std::env::temp_dir().join(format!("her-t186-ingress-{}", crate::turn_ledger::mint_id(""))));
        for dir in ["config", "data", "resources", "user/dsh"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let write_config = |allow: Value, deny: Value| {
            let config = json!({"consoleToken":"synthetic-scope-token","allow":{"groups":allow},"deny":{"groups":deny},"slang":{"enabled":false}});
            std::fs::write(root.join("config/config.json"), config.to_string()).unwrap();
        };
        write_config(json!([420042]), json!([]));
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        std::fs::write(root.join("dependencies.json"), r#"{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1","onebot_ws":"ws://127.0.0.1:1"}"#).unwrap();
        let mut state = json!({"conversations":{}});
        for key in ["group:420042", "group:420044"] {
            state["conversations"][key] = json!({"agentToken":"test-token","bootstrapSent":true,"unread":[],"recentMessages":[],"wakeConfig":{"confirmedAt":1,"mode":"diving","infinite":true,"triggers":{"atMention":true}}});
        }
        std::fs::write(root.join("data/social-v2.json"), state.to_string()).unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        let journal = inbound::SharedJournal::new(inbound::Journal::open(&context).unwrap());
        // Both conversations are served (`--live-groups`); only the configuration decides.
        let mut hub = Hub::new(&context, journal, vec!["group:420042".into(), "group:420044".into()]);
        hub.tick("bot", 9001).await.unwrap();
        async fn recorded(hub: &mut Hub, message_id: i64) -> bool {
            let frame = json!({"post_type":"message","message_type":"group","group_id":420044,"user_id":1001,"message_id":message_id,"message":[{"type":"text","data":{"text":"scope probe"}}]});
            let ev: crate::Event = serde_json::from_value(frame.clone()).unwrap();
            hub.handle(&ev, &frame.to_string(), false, 9001, "bot", &HashMap::new()).await.unwrap();
            let id = message_id.to_string();
            let event = inbound::event_key("group:420044", "message", Some(id.as_str()), &frame.to_string());
            // Recording the same event again is a duplicate only when the hub recorded it.
            hub.journal.record_received(event, "group:420044".into(), frame.to_string(), 2).await.unwrap() == inbound::Receipt::Duplicate
        }
        assert!(!recorded(&mut hub, 18601).await, "an unlisted conversation must be refused before the journal");
        write_config(json!([420042, 420044]), json!([]));
        assert!(recorded(&mut hub, 18602).await, "a conversation added to the allow list mid-run must be admitted and recorded");
        write_config(json!([420042, 420044]), json!([420044]));
        assert!(!recorded(&mut hub, 18603).await, "a denied conversation must be refused even when it is listed");
        write_config(json!([420042]), json!([]));
        assert!(!recorded(&mut hub, 18604).await, "a conversation removed from the allow list mid-run must be refused");
        drop(hub);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// #192 (F3): the hub handles an event with the configuration its caller read, even when `config.json` cannot be
    /// read any more by the time the event reaches it; `handle`, which reads the file itself, refuses then.
    #[tokio::test]
    async fn t192_handle_with_config_uses_the_callers_read_while_the_file_is_unreadable() {
        let root = crate::install_root::development_root(std::env::temp_dir().join(format!("her-t192-callers-read-{}", crate::turn_ledger::mint_id(""))));
        for dir in ["config", "data", "resources", "user/dsh"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let config = json!({"consoleToken":"synthetic-hold-token","allow":{"groups":[420042]},"slang":{"enabled":false}});
        std::fs::write(root.join("config/config.json"), config.to_string()).unwrap();
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        std::fs::write(root.join("dependencies.json"), r#"{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1","onebot_ws":"ws://127.0.0.1:1"}"#).unwrap();
        let state = json!({"conversations":{"group:420042":{"agentToken":"test-token","bootstrapSent":true,"unread":[],"recentMessages":[],"wakeConfig":{"confirmedAt":1,"mode":"diving","infinite":true,"triggers":{"atMention":true}}}}});
        std::fs::write(root.join("data/social-v2.json"), state.to_string()).unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        let journal = inbound::SharedJournal::new(inbound::Journal::open(&context).unwrap());
        let mut hub = Hub::new(&context, journal, vec!["group:420042".into()]);
        hub.tick("bot", 9001).await.unwrap();
        let read = context.load_config().unwrap();
        std::fs::write(root.join("config/config.json"), "{ not json").unwrap();
        let frame = |message_id: i64| json!({"post_type":"message","message_type":"group","group_id":420042,"user_id":1001,"message_id":message_id,"message":[{"type":"text","data":{"text":"held probe"}}]});
        let first = frame(19201);
        let ev: crate::Event = serde_json::from_value(first.clone()).unwrap();
        assert!(
            hub.handle(&ev, &first.to_string(), false, 9001, "bot", &HashMap::new()).await.is_err(),
            "a hub that reads the unreadable file itself cannot decide"
        );
        let second = frame(19202);
        let ev: crate::Event = serde_json::from_value(second.clone()).unwrap();
        hub.handle_with_config(read, &social_state::mode_stamp(&hub.context).unwrap(), &ev, &second.to_string(), false, 9001, "bot", &HashMap::new(), None)
            .await
            .expect("the caller's read decides the event");
        let event = inbound::event_key("group:420042", "message", Some("19202"), &second.to_string());
        assert_eq!(
            hub.journal.record_received(event, "group:420042".into(), second.to_string(), 2).await.unwrap(),
            inbound::Receipt::Duplicate,
            "the event was recorded with the caller's read"
        );
        drop(hub);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// #186: the administrator adds `deny` for one group and keeps it in `allow`.
    fn t186_deny_keeping_allow(root: &std::path::Path, group: i64) {
        let path = root.join("config/config.json");
        let mut cfg: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        cfg["deny"] = json!({"groups": [group]});
        std::fs::write(&path, cfg.to_string()).unwrap();
    }

    #[tokio::test]
    async fn service_loss_stale_mimic_driver_settles_queued_input_and_refuses_fresh_ingress() {
        use crate::onebot::{MemoryOneBot, OneBot};
        let (root, mut hub) = queued_hub("service-driver").await;
        let _root = CleanupRoot(root);
        let lost = "group:420042";
        let kept = "group:420043";
        hub.ready.clear();
        assert!(hub.drivers.contains_key(lost) && hub.drivers.contains_key(kept));
        let old = hub.awaiting[lost][0].clone();
        let other = hub.awaiting[kept][0].clone();
        assert!(hub.journal.replay_pending(old.clone()).await.unwrap());
        let memory = MemoryOneBot::new();
        hub.lookups = Some(chat::Lookups::new(&hub.context, OneBot::in_memory(memory.clone())));
        // The launcher, credentials and allow lists still name both conversations.
        crate::settings::apply(&hub.context, "rollout.rustGroups", &json!([kept]), "administrator", "console").unwrap();
        assert!(hub.taken(lost));
        assert!(social_state::inbound_admitted(&hub.context.load_config().unwrap(), lost));
        assert_eq!(social_state::token(&hub.context, lost).unwrap().as_deref(), Some("test-token"));
        hub.tick("bot", 9001).await.unwrap();
        let frame = json!({"post_type":"message", "message_type":"group", "group_id":420042,
            "user_id":1001, "message_id":9, "message":[
                {"type":"reply","data":{"id":"8"}}, {"type":"text","data":{"text":"probe"}}
            ]});
        let raw = frame.to_string();
        let event: crate::Event = serde_json::from_value(frame).unwrap();
        let fresh = event.journal_key(lost, &raw);
        hub.handle(&event, &raw, false, 9001, "bot", &HashMap::new()).await.unwrap();
        hub.journal.drain().await;
        let journal = inbound::Journal::open(&hub.context).unwrap();
        let lost_stage = journal.stage_of(&old).unwrap();
        let kept_stage = journal.stage_of(&other).unwrap();
        let fresh_stage = journal.stage_of(&fresh).unwrap();
        let drivers = (hub.drivers.contains_key(lost), hub.drivers.contains_key(kept));
        drop((journal, hub));
        assert_eq!(lost_stage.as_deref(), Some("handled"));
        assert_eq!(kept_stage.as_deref(), Some("received"));
        assert_eq!(drivers, (false, true));
        assert!(fresh_stage.is_none(), "withdrawn input reached the journal");
        assert!(memory.calls().is_empty(), "withdrawn input started a gateway lookup");
    }

    /// #186: a wake queued while the conversation was allowed never dispatches once it is denied (allow unchanged).
    /// The allowed run is the control: the same queue dispatches.
    #[tokio::test]
    async fn t186_a_wake_queued_while_allowed_does_not_dispatch_once_denied() {
        for denied in [false, true] {
            let (root, mut hub) = queued_hub(if denied { "t186-tick-denied" } else { "t186-tick-allowed" }).await;
            let key = "group:420042";
            hub.ready = vec![(key.into(), "timeout".into())];
            hub.awaiting.clear();
            let mut state = hub.state().unwrap();
            state["conversations"][key]["wakeConfig"]["infinite"] = json!(false);
            state["conversations"][key]["wakeConfig"]["sleepUntil"] = json!("2000-01-01T00:00:00.000Z");
            hub.context.write_atomic(RuntimeArea::Data, "social-v2.json", state.to_string().as_bytes()).unwrap();
            if denied {
                t186_deny_keeping_allow(&root, 420042);
            }
            hub.tick("bot", 9001).await.unwrap();
            let dispatched = hub.active.contains_key(key);
            for active in hub.active.values() {
                active.task.abort();
            }
            drop(hub);
            std::fs::remove_dir_all(root).unwrap();
            assert_eq!(dispatched, !denied, "denied={denied}: a queued wake must dispatch only while the conversation is admitted");
        }
    }

    /// #186: wake claims and wake snapshots refuse a denied conversation whose allow entry stays.
    #[tokio::test]
    async fn t186_wake_claims_and_wake_snapshots_refuse_a_denied_conversation() {
        let (root, hub) = queued_hub("t186-deny-claim").await;
        let key = "group:420042";
        let snapshot = || {
            console::admin_request(&hub.context, "POST", "/api/socialV2/wake-snapshot", Some(&json!({"key": key, "token": "test-token", "readOnly": true})))
        };
        let (status, reply) = snapshot();
        assert_eq!(status, 200, "allowed: the wake snapshot answers: {reply}");
        social_state::claim_reserved2_wake(&hub.context, key, "timeout", crate::now_ms() as i64, None).expect("allowed: the wake claim succeeds");
        t186_deny_keeping_allow(&root, 420042);
        let (status, reply) = snapshot();
        assert_eq!(status, 403, "a denied conversation's wake snapshot must be refused: {reply}");
        let refused = social_state::claim_reserved2_wake(&hub.context, key, "timeout", crate::now_ms() as i64, None);
        assert_eq!(refused.unwrap_err().message(), social_state::WAKE_ACCESS_REFUSED);
        drop(hub);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn reserved2_harness_dispatch_scopes_store_opens_and_avoids_eager_prompt_builds() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        async fn read_http_body(socket: &mut tokio::net::TcpStream) -> String {
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let header_end = loop {
                let n = socket.read(&mut tmp).await.unwrap();
                assert!(n > 0, "unexpected EOF reading HTTP headers");
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let headers = String::from_utf8_lossy(&buf[..header_end]).to_ascii_lowercase();
            let content_len = headers
                .lines()
                .find_map(|line| {
                    line.strip_prefix("content-length:")
                        .and_then(|v| v.trim().parse::<usize>().ok())
                })
                .unwrap_or(0);
            while buf.len() < header_end + content_len {
                let n = socket.read(&mut tmp).await.unwrap();
                assert!(n > 0, "unexpected EOF reading HTTP body");
                buf.extend_from_slice(&tmp[..n]);
            }
            String::from_utf8_lossy(&buf[header_end..header_end + content_len]).into_owned()
        }

        let console_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let console_port = console_listener.local_addr().unwrap().port();
        let console_srv = tokio::spawn(async move {
            let (mut socket, _) =
                tokio::time::timeout(std::time::Duration::from_secs(10), console_listener.accept())
                    .await
                    .unwrap()
                    .unwrap();
            let _ = read_http_body(&mut socket).await;
            let body = "null";
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(reply.as_bytes()).await.unwrap();
            let _ = socket.shutdown().await;
        });

        let model_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let model_port = model_listener.local_addr().unwrap().port();
        let (root, mut hub) = queued_hub("dispatch-scoped-store").await;
        let _cleanup = CleanupRoot(root.clone());
        let key = "group:420042";
        hub.ready.retain(|(ready, _)| ready == key);
        let mut cfg = hub.context.load_config().unwrap();
        cfg["harness"] = json!({"model": "fake-m", "summaries": false});
        cfg["memory"] = json!({"enabled": true});
        hub.context
            .write_atomic(RuntimeArea::Config, "config.json", cfg.to_string().as_bytes())
            .unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            json!({
                "model": format!("http://127.0.0.1:{model_port}"),
                "onebot": "http://127.0.0.1:1"
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            root.join("config/harness-api-key"),
            "synthetic-api-key-dispatch",
        )
        .unwrap();
        conversation_state::update_raw(&hub.context, |state| {
            state["conversations"][key]["unread"] = json!([{"text": "recalled seed memory"}]);
            Ok(())
        })
        .unwrap();
        {
            let seed_store = crate::memory::open_store(&hub.context, &cfg).unwrap();
            seed_store
                .for_reader(key)
                .write(&crate::memory::NewMemory {
                    owner_type: "session",
                    scope: Some("group"),
                    kind: "fact",
                    subject: Some("seed"),
                    content: "recalled seed memory",
                    tags: None,
                    source: "fixture",
                    importance: 0.8,
                })
                .unwrap();
        }

        hub.context = RuntimeContext::from_root(&root)
            .unwrap()
            .with_console_port(console_port);
        let store_probe = crate::memory::install_open_probe(&hub.context);
        let bl_probe = crate::model_view::install_blacklist_read_probe(&hub.context);
        let gate = crate::turn_engine::turn_gate(&hub.context, key).await.unwrap();
        hub.tick("FixtureBot", 9001).await.unwrap();
        assert!(hub.active.contains_key(key), "wake must be queued for turn execution");
        assert_eq!(
            store_probe.opens(),
            0,
            "Hub::dispatch must not eagerly open MemoryStore before adapter selection"
        );
        assert_eq!(
            bl_probe.reads(),
            0,
            "Hub::dispatch must not eagerly load with_blacklist before adapter selection"
        );

        let model_srv = tokio::spawn(async move {
            let c1 = json!({"id":"fake-dispatch-once","object":"chat.completion.chunk","model":"fake-m","choices":[{"index":0,"delta":{"role":"assistant","content":"[SILENT]"},"finish_reason":null}]});
            let c2 = json!({"id":"fake-dispatch-once","object":"chat.completion.chunk","model":"fake-m","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":2,"total_tokens":12}});
            let body = format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n");
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let (mut socket, _) =
                tokio::time::timeout(std::time::Duration::from_secs(10), model_listener.accept())
                    .await
                    .unwrap()
                    .unwrap();
            let req = read_http_body(&mut socket).await;
            let opens_at_request = store_probe.opens();
            socket.write_all(response.as_bytes()).await.unwrap();
            let _ = socket.shutdown().await;
            (req, opens_at_request, store_probe)
        });

        drop(gate);
        let active = hub.active.remove(key).unwrap();
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), active.task)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(outcome.disposition, turn_engine::TurnDisposition::Completed { .. }),
            "expected completed harness wake: {outcome:?}"
        );
        let _ = console_srv.await;
        let (model_req, opens_at_request, store_probe) = model_srv.await.unwrap();
        assert_eq!(
            opens_at_request, 2,
            "recall and pre-request visibility checks each need a short-lived store"
        );
        assert!(
            model_req.contains("recalled seed memory"),
            "briefing must recall memory: {model_req}"
        );
        assert!(
            model_req.contains("FixtureBot"),
            "live identity fallback must keep bot nick when identity.json is absent: {model_req}"
        );
        assert_eq!(
            store_probe.opens(),
            3,
            "confirmed delivery must open the store once more to record recall hits"
        );
    }

    #[tokio::test]
    async fn idle_owner_poke_targeting_other_member_does_not_wake_with_poke_target_only() {
        let root = crate::install_root::development_root(std::env::temp_dir().join(format!(
            "her-owner-poke-target-{}",
            crate::turn_ledger::mint_id("")
        )));
        let _cleanup = CleanupRoot(root.clone());
        for dir in ["config", "data", "resources", "user/dsh"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let config = json!({
            "consoleToken": "synthetic-poke-token",
            "ownerQQ": 8808,
            "allow": {"groups": [420042]},
            "socialV2": {"wake": {"pokeTargetOnly": true}},
            "slang": {"enabled": false}
        });
        std::fs::write(root.join("config/config.json"), config.to_string()).unwrap();
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            r#"{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1","onebot_ws":"ws://127.0.0.1:1"}"#,
        )
        .unwrap();
        let state = json!({
            "conversations": {
                "group:420042": {
                    "agentToken": "test-token",
                    "bootstrapSent": true,
                    "unread": [],
                    "recentMessages": [],
                    "wakeConfig": {
                        "confirmedAt": 1,
                        "mode": "diving",
                        "infinite": true,
                        "triggers": {"poke": true, "atMention": true}
                    }
                }
            }
        });
        std::fs::write(root.join("data/social-v2.json"), state.to_string()).unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        let journal = inbound::SharedJournal::new(inbound::Journal::open(&context).unwrap());
        let mut hub = Hub::new(&context, journal, vec!["group:420042".into()]);
        hub.tick("bot", 9001).await.unwrap();

        let poke_other = json!({
            "post_type": "notice",
            "sub_type": "poke",
            "group_id": 420042,
            "user_id": 8808,
            "sender_id": 8808,
            "target_id": 7001,
            "self_id": 9001
        });
        let ev: crate::Event = serde_json::from_value(poke_other.clone()).unwrap();
        hub.handle(&ev, &poke_other.to_string(), false, 9001, "bot", &HashMap::new())
            .await
            .unwrap();

        assert!(
            hub.ready.is_empty() && !hub.awaiting.contains_key("group:420042"),
            "idle owner poking another member must not queue a wake: ready={:?}, awaiting={:?}",
            hub.ready,
            hub.awaiting
        );
        let log = std::fs::read_to_string(root.join("data/logs/rbridge-live.jsonl")).unwrap();
        let last: Value = serde_json::from_str(log.lines().last().unwrap()).unwrap();
        assert_eq!(last["shouldWake"], json!(false), "{last}");
        assert_eq!(last["reason"], json!("poke:other-target"), "{last}");

        // Control: idle owner group message still wakes as speaker:<owner_qq>.
        let owner_msg = json!({
            "post_type": "message",
            "message_type": "group",
            "group_id": 420042,
            "user_id": 8808,
            "message_id": 9901,
            "message": [{"type": "text", "data": {"text": "hello"}}]
        });
        let ev_msg: crate::Event = serde_json::from_value(owner_msg.clone()).unwrap();
        hub.handle(&ev_msg, &owner_msg.to_string(), false, 9001, "bot", &HashMap::new())
            .await
            .unwrap();
        let log2 = std::fs::read_to_string(root.join("data/logs/rbridge-live.jsonl")).unwrap();
        let last2: Value = serde_json::from_str(log2.lines().last().unwrap()).unwrap();
        assert_eq!(last2["shouldWake"], json!(true), "{last2}");
        assert_eq!(last2["reason"], json!("speaker:8808"), "{last2}");
    }

    #[tokio::test]
    async fn hub_handle_owner_private_approval_command_resolves_and_group_ignores() {
        use crate::schedule::{Creator, NewItem, PendingApprovalRequest, Repeat, ScheduleStore};

        let root = crate::install_root::development_root(
            std::env::temp_dir().join(format!("her-t34-r2-approve-{}", crate::turn_ledger::mint_id(""))),
        );
        for dir in ["config", "data/logs", "resources", "user/dsh"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(
            root.join("config/config.json"),
            json!({
                "consoleToken": "synthetic-review-token",
                "ownerQQ": 8808,
                "allow": {"groups": [420042], "private": [8808]},
                "socialV2": {"proactive": {"enabled": false}}
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            r#"{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("data/social-v2.json"),
            json!({
                "conversations": {
                    "group:420042": {"agentToken": "test-group", "bootstrapSent": true, "wakeConfig": {"mode": "diving", "infinite": true, "confirmedAt": 1, "triggers": {"atMention": true}}},
                    "private:8808": {"agentToken": "test-priv", "bootstrapSent": true, "wakeConfig": {"mode": "diving", "infinite": true, "confirmedAt": 1, "triggers": {"atMention": true}}}
                }
            })
            .to_string(),
        )
        .unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        let journal = inbound::SharedJournal::new(inbound::Journal::open(&context).unwrap());
        let mut hub = Hub::new(&context, journal, vec!["group:420042".into(), "private:8808".into()]);
        hub.tick("bot", 9001).await.unwrap();

        let store = ScheduleStore::new(&context);
        let now = crate::now_ms() as i64;
        let req_approve = store
            .request_group_approval(
                PendingApprovalRequest::Create(NewItem {
                    creator: Creator::Her,
                    conversation: "group:420042".into(),
                    text: "伴侣模式审批".into(),
                    at: now + 3_600_000,
                    repeat: Repeat::Once,
                    target_user_id: Some("1001".into()),
                    target_name: Some("小明".into()),
                }),
                now,
            )
            .unwrap();
        let req_deny = store
            .request_group_approval(
                PendingApprovalRequest::Create(NewItem {
                    creator: Creator::Her,
                    conversation: "group:420042".into(),
                    text: "伴侣模式拒绝".into(),
                    at: now + 7_200_000,
                    repeat: Repeat::Once,
                    target_user_id: None,
                    target_name: None,
                }),
                now,
            )
            .unwrap();

        // 1. Group `/approve <id>` from owner must NOT intercept as an approval command.
        let group_cmd = json!({
            "post_type": "message",
            "message_type": "group",
            "group_id": 420042,
            "user_id": 8808,
            "message_id": 9910,
            "message": [{"type": "text", "data": {"text": format!("/approve {}", req_approve.id)}}]
        });
        let ev_group: crate::Event = serde_json::from_value(group_cmd.clone()).unwrap();
        hub.handle(&ev_group, &group_cmd.to_string(), false, 9001, "bot", &HashMap::new())
            .await
            .unwrap();
        assert_eq!(store.pending_approvals().unwrap().len(), 2, "group /approve must not resolve approval");

        // 2. Owner private `/approve <id>` activates the reminder and leaves reply in send outbox.
        let priv_approve = json!({
            "post_type": "message",
            "message_type": "private",
            "user_id": 8808,
            "message_id": 9911,
            "message": [{"type": "text", "data": {"text": format!("/approve {}", req_approve.id)}}]
        });
        let ev_approve: crate::Event = serde_json::from_value(priv_approve.clone()).unwrap();
        hub.handle(&ev_approve, &priv_approve.to_string(), false, 9001, "bot", &HashMap::new())
            .await
            .unwrap();
        assert_eq!(store.items().unwrap().len(), 1);
        assert_eq!(store.pending_approvals().unwrap().len(), 1);

        // 3. Owner private `/deny <id>` cancels the pending request.
        let priv_deny = json!({
            "post_type": "message",
            "message_type": "private",
            "user_id": 8808,
            "message_id": 9912,
            "message": [{"type": "text", "data": {"text": format!("/deny {}", req_deny.id)}}]
        });
        let ev_deny: crate::Event = serde_json::from_value(priv_deny.clone()).unwrap();
        hub.handle(&ev_deny, &priv_deny.to_string(), false, 9001, "bot", &HashMap::new())
            .await
            .unwrap();
        assert!(store.pending_approvals().unwrap().is_empty());

        // 4. Stray `/approve remapp-missing` in owner private returns reply without panicking or queuing model wake.
        let priv_stray = json!({
            "post_type": "message",
            "message_type": "private",
            "user_id": 8808,
            "message_id": 9913,
            "message": [{"type": "text", "data": {"text": "/approve remapp-missing"}}]
        });
        let ev_stray: crate::Event = serde_json::from_value(priv_stray.clone()).unwrap();
        hub.handle(&ev_stray, &priv_stray.to_string(), false, 9001, "bot", &HashMap::new())
            .await
            .unwrap();
        assert!(!hub.awaiting.contains_key("private:8808"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn off_hub_voice_transcription_does_not_block_other_conversations_and_patches_prompt() {
        let model = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let (cleanup, mut hub, console) =
            harness_cap_fixture("voice-off-hub", Some(model.local_addr().unwrap())).await;
        let root = cleanup.0.clone();
        let url_a = "https://voice.fixture.test/off-hub-a";
        let (transcriber, calls, mut entered_rx, release_tx) = barrier_transcriber("今天吃什么");
        let vt = crate::voice_stt::VoiceTranscriber::new(hub.context.clone(), hub.journal.clone())
            .with_fetcher(TestAudioFetcher::with_single(
                url_a,
                crate::voice_stt::tests::silk(30),
            ))
            .with_transcriber(transcriber);
        hub.set_voice_transcriber(vt);
        let mut cfg = hub.context.load_config().unwrap();
        cfg["voiceTranscription"] = json!({
            "conversations": ["group:420042"],
            "helper": "http://127.0.0.1:19102",
            "timeoutMs": 5000
        });
        hub.context
            .write_atomic(RuntimeArea::Config, "config.json", cfg.to_string().as_bytes())
            .unwrap();
        // Group A wakes only on keyword "吃什么" (not on "[语音]"); Group B wakes on anyMessage.
        conversation_state::update_raw(&hub.context, |state| {
            state["conversations"]["group:420042"]["wakeConfig"]["confirmedAt"] = json!(2);
            state["conversations"]["group:420042"]["wakeConfig"]["triggers"] =
                json!({"keywords": ["吃什么"]});
            state["conversations"]["group:420043"]["wakeConfig"]["confirmedAt"] = json!(2);
            state["conversations"]["group:420043"]["wakeConfig"]["triggers"] =
                json!({"anyMessage": true});
            Ok(())
        })
        .unwrap();
        hub.tick("bot", 9001).await.unwrap();

        let frame_a = json!({
            "post_type": "message",
            "message_type": "group",
            "group_id": 420042,
            "user_id": 1001,
            "message_id": 29501,
            "message": [{"type": "record", "data": {"file": "a.amr", "url": url_a}}]
        });
        let ev_a: crate::Event = serde_json::from_value(frame_a.clone()).unwrap();

        // Ingest A while the injected transcriber is blocked on the barrier: Hub::handle must return immediately.
        let raw_a = frame_a.to_string();
        let cards = HashMap::new();
        let finished_while_held = {
            let handle_a = hub.handle(&ev_a, &raw_a, false, 9001, "bot", &cards);
            tokio::pin!(handle_a);
            tokio::select! {
                res = &mut handle_a => { res.unwrap(); true }
                _ = &mut entered_rx => false,
            }
        };
        assert!(finished_while_held, "Hub::handle must not block on the STT helper barrier");
        let _ = entered_rx.await;

        // While A is blocked on the helper barrier, A keeps [语音] and does not wake, while B ingests and wakes immediately.
        let frame_b = json!({
            "post_type": "message",
            "message_type": "group",
            "group_id": 420043,
            "user_id": 1002,
            "message_id": 29502,
            "message": [{"type": "text", "data": {"text": "在吗"}}]
        });
        let ev_b: crate::Event = serde_json::from_value(frame_b.clone()).unwrap();
        hub.handle(&ev_b, &frame_b.to_string(), false, 9001, "bot", &HashMap::new())
            .await
            .unwrap();
        assert_eq!(
            hub.drivers["group:420043"].sched.pending_wake_reason.as_deref(),
            Some("anyMessage"),
            "B must schedule wake immediately while A is held on STT"
        );
        hub.drivers.get_mut("group:420043").unwrap().sched.pending_wake_at =
            Some(crate::now_ms() as i64 - 1);
        hub.tick("bot", 9001).await.unwrap();

        assert!(
            !hub.active.contains_key("group:420042")
                && hub.drivers["group:420042"].sched.pending_wake_reason.is_none(),
            "A must remain held while STT is in flight"
        );
        assert!(
            hub.active.contains_key("group:420043"),
            "B must wake immediately without waiting on A"
        );
        let (snap_b, input_b) = harness_cap_request(&console, "/api/socialV2/wake-snapshot").await;
        let (status_b, packet_b) =
            console::admin_request(&hub.context, "POST", "/api/socialV2/wake-snapshot", Some(&input_b));
        assert_eq!(status_b, 200);
        harness_cap_response(snap_b, "application/json", &packet_b.to_string()).await;
        let (req_b, _) = harness_cap_request(&model, "/v1/chat/completions").await;
        let stop_body = format!(
            "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            json!({"id":"stt-b","object":"chat.completion.chunk","model":"fake-chat","choices":[{"index":0,"delta":{"role":"assistant","content":"在的"},"finish_reason":null}]}),
            json!({"id":"stt-b","object":"chat.completion.chunk","model":"fake-chat","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]})
        );
        harness_cap_response(req_b, "text/event-stream", &stop_body).await;

        let pre_release_state = hub.state().unwrap();
        let pre_a = pre_release_state["conversations"]["group:420042"]["recentMessages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()
            .clone();
        assert_eq!(pre_a["text"], "[语音]");

        // Release A's helper barrier and settle A's transcript + wake.
        release_tx.send(()).unwrap();
        while hub.has_stt_holds() {
            hub.stt_notified().await;
            hub.tick("bot", 9001).await.unwrap();
        }
        assert_eq!(
            hub.drivers["group:420042"].sched.pending_wake_reason.as_deref(),
            Some("keyword:吃什么"),
            "A must re-evaluate triggers against the patched transcript"
        );
        hub.drivers.get_mut("group:420042").unwrap().sched.pending_wake_at =
            Some(crate::now_ms() as i64 - 1);
        hub.tick("bot", 9001).await.unwrap();
        assert!(hub.active.contains_key("group:420042"), "A must wake after STT completes");

        let (snap_a, input_a) = harness_cap_request(&console, "/api/socialV2/wake-snapshot").await;
        let (status_a, packet_a) =
            console::admin_request(&hub.context, "POST", "/api/socialV2/wake-snapshot", Some(&input_a));
        assert_eq!(status_a, 200);
        harness_cap_response(snap_a, "application/json", &packet_a.to_string()).await;
        let (req_a, body_a) = harness_cap_request(&model, "/v1/chat/completions").await;
        let prompt_a = body_a.to_string();
        assert!(
            prompt_a.contains("[语音转文字] 今天吃什么"),
            "A's prompt must see the patched transcript: {prompt_a}"
        );
        harness_cap_response(req_a, "text/event-stream", &stop_body).await;

        let post_state = hub.state().unwrap();
        let post_a = post_state["conversations"]["group:420042"]["recentMessages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()
            .clone();
        let heard = crate::voice_stt::label("今天吃什么");
        assert_eq!(post_a["text"], heard);
        assert_eq!(post_a["plain"], heard);
        let activity = std::fs::read_to_string(root.join("data/qq-activity.log")).unwrap_or_default();
        assert!(activity.contains("[语音]"));
        assert!(!activity.contains("今天吃什么"));

        // Replay of A hits cache synchronously and never calls the helper again.
        hub.handle(&ev_a, &raw_a, true, 9001, "bot", &HashMap::new())
            .await
            .unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        for active in hub.active.values() {
            active.task.abort();
        }
    }

    #[tokio::test]
    async fn off_hub_voice_500_timeout_and_invalidation_release_cleanly() {
        use crate::loopback_http::test_support::{MemoryTransport, ScriptedStreamConfig, Step};
        use std::collections::VecDeque;

        // 1. Helper 500 releases hold and wakes with [语音] intact.
        {
            let (root, mut hub) = queued_hub("voice-off-hub-500").await;
            let url = "https://voice.fixture.test/off-hub-500";
            let transport = std::sync::Arc::new(MemoryTransport::new(vec![Step::Stream(
                ScriptedStreamConfig::reply_bytes(
                    b"HTTP/1.1 500 Internal\r\nContent-Length: 2\r\nConnection: close\r\n\r\nno".to_vec(),
                ),
            )]));
            let vt = crate::voice_stt::VoiceTranscriber::new(hub.context.clone(), hub.journal.clone())
                .with_fetcher(TestAudioFetcher::with_single(url, crate::voice_stt::tests::silk(20)))
                .with_transport(transport);
            hub.set_voice_transcriber(vt);
            let mut cfg = hub.context.load_config().unwrap();
            cfg["voiceTranscription"] = json!({
                "conversations": ["group:420042"],
                "helper": "http://127.0.0.1:19103",
                "timeoutMs": 5000
            });
            hub.context
                .write_atomic(RuntimeArea::Config, "config.json", cfg.to_string().as_bytes())
                .unwrap();
            conversation_state::update_raw(&hub.context, |state| {
                state["conversations"]["group:420042"]["wakeConfig"]["confirmedAt"] = json!(2);
                state["conversations"]["group:420042"]["wakeConfig"]["batchWindowMs"] = json!(0);
                state["conversations"]["group:420042"]["wakeConfig"]["triggers"] =
                    json!({"anyMessage": true});
                Ok(())
            })
            .unwrap();
            hub.ready.clear();
            hub.tick("bot", 9001).await.unwrap();
            let frame = json!({
                "post_type": "message",
                "message_type": "group",
                "group_id": 420042,
                "user_id": 1001,
                "message_id": 29511,
                "message": [{"type": "record", "data": {"file": "err.amr", "url": url}}]
            });
            let ev: crate::Event = serde_json::from_value(frame.clone()).unwrap();
            hub.handle(&ev, &frame.to_string(), false, 9001, "bot", &HashMap::new())
                .await
                .unwrap();
            assert!(hub.has_stt_holds());
            while hub.has_stt_holds() {
                hub.stt_notified().await;
                hub.tick("bot", 9001).await.unwrap();
            }
            assert_eq!(
                hub.drivers["group:420042"].sched.pending_wake_reason.as_deref(),
                Some("anyMessage"),
                "500 fallback must schedule A's wake"
            );
            hub.drivers.get_mut("group:420042").unwrap().sched.pending_wake_at =
                Some(crate::now_ms() as i64 - 1);
            hub.tick("bot", 9001).await.unwrap();
            assert!(
                hub.active.contains_key("group:420042"),
                "500 fallback must release A's wake"
            );
            let stored = hub.state().unwrap()["conversations"]["group:420042"]["recentMessages"]
                .as_array()
                .unwrap()
                .last()
                .unwrap()
                .clone();
            assert_eq!(stored["text"], "[语音]");
            for active in hub.active.values() {
                active.task.abort();
            }
            drop(hub);
            let _ = std::fs::remove_dir_all(root);
        }

        // 2. Helper timeout releases hold and wakes with [语音] intact.
        {
            let (root, mut hub) = queued_hub("voice-off-hub-timeout").await;
            let url = "https://voice.fixture.test/off-hub-timeout";
            let transport = std::sync::Arc::new(MemoryTransport::new(vec![Step::Stream(
                ScriptedStreamConfig {
                    write_plan: Vec::new(),
                    read_plan: VecDeque::from([Err(std::io::ErrorKind::TimedOut)]),
                    delay_per_read: std::time::Duration::ZERO,
                    delay_per_write: std::time::Duration::ZERO,
                },
            )]));
            let vt = crate::voice_stt::VoiceTranscriber::new(hub.context.clone(), hub.journal.clone())
                .with_fetcher(TestAudioFetcher::with_single(url, crate::voice_stt::tests::silk(20)))
                .with_transport(transport);
            hub.set_voice_transcriber(vt);
            let mut cfg = hub.context.load_config().unwrap();
            cfg["voiceTranscription"] = json!({
                "conversations": ["group:420042"],
                "helper": "http://127.0.0.1:19104",
                "timeoutMs": 1000
            });
            hub.context
                .write_atomic(RuntimeArea::Config, "config.json", cfg.to_string().as_bytes())
                .unwrap();
            conversation_state::update_raw(&hub.context, |state| {
                state["conversations"]["group:420042"]["wakeConfig"]["confirmedAt"] = json!(2);
                state["conversations"]["group:420042"]["wakeConfig"]["batchWindowMs"] = json!(0);
                state["conversations"]["group:420042"]["wakeConfig"]["triggers"] =
                    json!({"anyMessage": true});
                Ok(())
            })
            .unwrap();
            hub.ready.clear();
            hub.tick("bot", 9001).await.unwrap();
            let frame = json!({
                "post_type": "message",
                "message_type": "group",
                "group_id": 420042,
                "user_id": 1001,
                "message_id": 29512,
                "message": [{"type": "record", "data": {"file": "slow.amr", "url": url}}]
            });
            let ev: crate::Event = serde_json::from_value(frame.clone()).unwrap();
            hub.handle(&ev, &frame.to_string(), false, 9001, "bot", &HashMap::new())
                .await
                .unwrap();
            while hub.has_stt_holds() {
                hub.stt_notified().await;
                hub.tick("bot", 9001).await.unwrap();
            }
            assert_eq!(
                hub.drivers["group:420042"].sched.pending_wake_reason.as_deref(),
                Some("anyMessage"),
                "timeout fallback must schedule A's wake"
            );
            hub.drivers.get_mut("group:420042").unwrap().sched.pending_wake_at =
                Some(crate::now_ms() as i64 - 1);
            hub.tick("bot", 9001).await.unwrap();
            assert!(
                hub.active.contains_key("group:420042"),
                "timeout fallback must release A's wake"
            );
            let stored = hub.state().unwrap()["conversations"]["group:420042"]["recentMessages"]
                .as_array()
                .unwrap()
                .last()
                .unwrap()
                .clone();
            assert_eq!(stored["text"], "[语音]");
            for active in hub.active.values() {
                active.task.abort();
            }
            drop(hub);
            let _ = std::fs::remove_dir_all(root);
        }

        // 3. Token rotation / invalidate_key aborts active STT hold and settles journal cleanly.
        {
            let (root, mut hub) = queued_hub("voice-off-hub-invalidate").await;
            let url = "https://voice.fixture.test/off-hub-inv";
            let (transcriber, _, entered_rx, release_tx) = barrier_transcriber("不该写入");
            let vt = crate::voice_stt::VoiceTranscriber::new(hub.context.clone(), hub.journal.clone())
                .with_fetcher(TestAudioFetcher::with_single(url, crate::voice_stt::tests::silk(20)))
                .with_transcriber(transcriber);
            hub.set_voice_transcriber(vt);
            let mut cfg = hub.context.load_config().unwrap();
            cfg["voiceTranscription"] = json!({
                "conversations": ["group:420042"],
                "helper": "http://127.0.0.1:19105",
                "timeoutMs": 5000
            });
            hub.context
                .write_atomic(RuntimeArea::Config, "config.json", cfg.to_string().as_bytes())
                .unwrap();
            hub.tick("bot", 9001).await.unwrap();
            let frame = json!({
                "post_type": "message",
                "message_type": "group",
                "group_id": 420042,
                "user_id": 1001,
                "message_id": 29513,
                "message": [{"type": "record", "data": {"file": "inv.amr", "url": url}}]
            });
            let ev: crate::Event = serde_json::from_value(frame.clone()).unwrap();
            hub.handle(&ev, &frame.to_string(), false, 9001, "bot", &HashMap::new())
                .await
                .unwrap();
            let _ = entered_rx.await;
            assert!(hub.has_stt_holds());

            // External token rotation invalidates key on tick and aborts the held STT task cleanly.
            social_state::ensure_or_rotate(&hub.context, "group:420042", true).unwrap();
            hub.tick("bot", 9001).await.unwrap();
            assert!(!hub.has_stt_holds(), "invalidate_key must clear STT hold");
            let _ = release_tx.send(());
            let stage = hub
                .journal
                .run(|j| j.stage_of("group:420042|message:29513"))
                .await
                .unwrap();
            assert_eq!(stage.as_deref(), Some("handled"));
            drop(hub);
            let _ = std::fs::remove_dir_all(root);
        }
    }

    #[tokio::test]
    async fn off_hub_voice_rotated_token_during_settle_skips_stale_transcript_and_wake() {
        let (root, mut hub) = queued_hub("voice-off-hub-rotate-settle").await;
        let url = "https://voice.fixture.test/off-hub-rotate-settle";
        let (transcriber, _, entered_rx, release_tx) = barrier_transcriber("今天吃什么");
        let vt = crate::voice_stt::VoiceTranscriber::new(hub.context.clone(), hub.journal.clone())
            .with_fetcher(TestAudioFetcher::with_single(url, crate::voice_stt::tests::silk(20)))
            .with_transcriber(transcriber);
        hub.set_voice_transcriber(vt);
        let mut cfg = hub.context.load_config().unwrap();
        cfg["voiceTranscription"] = json!({
            "conversations": ["group:420042"],
            "helper": "http://127.0.0.1:19106",
            "timeoutMs": 5000
        });
        hub.context
            .write_atomic(RuntimeArea::Config, "config.json", cfg.to_string().as_bytes())
            .unwrap();
        conversation_state::update_raw(&hub.context, |state| {
            state["conversations"]["group:420042"]["wakeConfig"]["confirmedAt"] = json!(2);
            state["conversations"]["group:420042"]["wakeConfig"]["batchWindowMs"] = json!(0);
            state["conversations"]["group:420042"]["wakeConfig"]["triggers"] =
                json!({"keywords": ["吃什么"]});
            Ok(())
        })
        .unwrap();
        hub.ready.clear();
        hub.tick("bot", 9001).await.unwrap();

        let frame = json!({
            "post_type": "message",
            "message_type": "group",
            "group_id": 420042,
            "user_id": 1001,
            "message_id": 29521,
            "message": [{"type": "record", "data": {"file": "rot.amr", "url": url}}]
        });
        let ev: crate::Event = serde_json::from_value(frame.clone()).unwrap();
        hub.handle(&ev, &frame.to_string(), false, 9001, "bot", &HashMap::new())
            .await
            .unwrap();
        let _ = entered_rx.await;
        assert!(hub.has_stt_holds());

        let rotate_ctx = hub.context.clone();
        hub.stt_settle_before_patch_hook = Some(Box::new(move || {
            social_state::ensure_or_rotate(&rotate_ctx, "group:420042", true).unwrap();
        }));
        let _ = release_tx.send(());
        while hub.has_stt_holds() {
            hub.stt_notified().await;
            hub.tick("bot", 9001).await.unwrap();
        }

        assert_eq!(
            hub.drivers["group:420042"].sched.pending_wake_reason, None,
            "rotated token during STT settle must not schedule wake on stale transcript"
        );
        assert!(
            !hub.active.contains_key("group:420042"),
            "rotated token during STT settle must not start turn"
        );
        let stored = hub.state().unwrap()["conversations"]["group:420042"]["recentMessages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()
            .clone();
        assert_eq!(stored["text"], "[语音]");
        let stage = hub
            .journal
            .run(|j| j.stage_of("group:420042|message:29521"))
            .await
            .unwrap();
        assert_eq!(stage.as_deref(), Some("handled"));

        drop(hub);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn off_hub_voice_mixed_text_and_record_failure_still_triggers_slang_and_crisis() {
        use crate::loopback_http::test_support::{MemoryTransport, ScriptedStreamConfig, Step};

        let (root, mut hub) = queued_hub("voice-off-hub-mixed-fail").await;
        let url = "https://voice.fixture.test/off-hub-mixed-fail";
        let transport = std::sync::Arc::new(MemoryTransport::new(vec![Step::Stream(
            ScriptedStreamConfig::reply_bytes(
                b"HTTP/1.1 500 Internal\r\nContent-Length: 2\r\nConnection: close\r\n\r\nno".to_vec(),
            ),
        )]));
        let vt = crate::voice_stt::VoiceTranscriber::new(hub.context.clone(), hub.journal.clone())
            .with_fetcher(TestAudioFetcher::with_single(url, crate::voice_stt::tests::silk(20)))
            .with_transport(transport)
            .with_notifier(std::sync::Arc::new(NoopOutageNotifier));
        hub.set_voice_transcriber(vt);
        let mut cfg = hub.context.load_config().unwrap();
        cfg["ownerQQ"] = json!("99999");
        cfg["rules"] = json!({"triggered": {"crisis": true, "crisisAlert": true}});
        cfg["slang"] = json!({"enabled": true});
        cfg["voiceTranscription"] = json!({
            "conversations": ["group:420042"],
            "helper": "http://127.0.0.1:19107",
            "timeoutMs": 5000
        });
        hub.context
            .write_atomic(RuntimeArea::Config, "config.json", cfg.to_string().as_bytes())
            .unwrap();
        conversation_state::update_raw(&hub.context, |state| {
            state["conversations"]["group:420042"]["wakeConfig"]["confirmedAt"] = json!(2);
            state["conversations"]["group:420042"]["wakeConfig"]["batchWindowMs"] = json!(0);
            state["conversations"]["group:420042"]["wakeConfig"]["triggers"] =
                json!({"anyMessage": true});
            Ok(())
        })
        .unwrap();
        hub.ready.clear();
        hub.tick("bot", 9001).await.unwrap();

        let frame = json!({
            "post_type": "message",
            "message_type": "group",
            "group_id": 420042,
            "user_id": 1001,
            "message_id": 29522,
            "message": [
                {"type": "text", "data": {"text": "我真的不想活了 "}},
                {"type": "record", "data": {"file": "mix.amr", "url": url}}
            ]
        });
        let ev: crate::Event = serde_json::from_value(frame.clone()).unwrap();
        hub.handle(&ev, &frame.to_string(), false, 9001, "bot", &HashMap::new())
            .await
            .unwrap();
        assert!(hub.has_stt_holds());
        while hub.has_stt_holds() {
            hub.stt_notified().await;
            hub.tick("bot", 9001).await.unwrap();
        }

        let slang_windows = std::fs::read_to_string(root.join("data/slang-windows.json"))
            .expect("slang-windows.json must be populated on mixed STT failure");
        assert!(
            slang_windows.contains("我真的不想活了"),
            "mixed message text must still feed slang window on STT failure: {slang_windows}"
        );

        let mut recorded_crisis = false;
        for _ in 0..400 {
            if let Ok(records) = std::fs::read_to_string(root.join("data/run-record.jsonl")) {
                if records.contains("owner-alert-crisis-group-420042") {
                    recorded_crisis = true;
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            recorded_crisis,
            "mixed message crisis signal must still alert on STT failure"
        );

        for active in hub.active.values() {
            active.task.abort();
        }
        drop(hub);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn off_hub_voice_mixed_long_text_and_record_patches_truncated_plain() {
        use crate::loopback_http::test_support::{MemoryTransport, ScriptedStreamConfig, Step};

        let (root, mut hub) = queued_hub("voice-off-hub-mixed-long").await;
        let url = "https://voice.fixture.test/off-hub-mixed-long";
        let transport = std::sync::Arc::new(MemoryTransport::new(vec![Step::Stream(
            ScriptedStreamConfig::reply_bytes(crate::voice_stt::tests::ok_reply(
                r#"{"text":"你好世界"}"#,
            )),
        )]));
        let vt = crate::voice_stt::VoiceTranscriber::new(hub.context.clone(), hub.journal.clone())
            .with_fetcher(TestAudioFetcher::with_single(url, crate::voice_stt::tests::silk(20)))
            .with_transport(transport)
            .with_notifier(std::sync::Arc::new(NoopOutageNotifier));
        hub.set_voice_transcriber(vt);
        let mut cfg = hub.context.load_config().unwrap();
        cfg["voiceTranscription"] = json!({
            "conversations": ["group:420042"],
            "helper": "http://127.0.0.1:19108",
            "timeoutMs": 5000
        });
        hub.context
            .write_atomic(RuntimeArea::Config, "config.json", cfg.to_string().as_bytes())
            .unwrap();
        hub.ready.clear();
        hub.tick("bot", 9001).await.unwrap();

        let long_prefix = format!("{} ", "甲".repeat(210));
        let frame = json!({
            "post_type": "message",
            "message_type": "group",
            "group_id": 420042,
            "user_id": 1001,
            "message_id": 29523,
            "message": [
                {"type": "text", "data": {"text": long_prefix}},
                {"type": "record", "data": {"file": "long.amr", "url": url}}
            ]
        });
        let ev: crate::Event = serde_json::from_value(frame.clone()).unwrap();
        hub.handle(&ev, &frame.to_string(), false, 9001, "bot", &HashMap::new())
            .await
            .unwrap();
        assert!(hub.has_stt_holds());
        while hub.has_stt_holds() {
            hub.stt_notified().await;
            hub.tick("bot", 9001).await.unwrap();
        }

        let state = hub.state().unwrap();
        let recent = state["conversations"]["group:420042"]["recentMessages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap();
        let unread = state["conversations"]["group:420042"]["unread"]
            .as_array()
            .unwrap()
            .last()
            .unwrap();
        let recent_tail = recent["tail"].as_str().unwrap();
        let unread_tail = unread["tail"].as_str().unwrap();
        assert!(
            recent_tail.contains("[语音转文字] 你好世界") && !recent_tail.contains("[语音]"),
            "recentMessages tail must patch truncated plain before re-truncating: {recent_tail}"
        );
        assert!(
            unread_tail.contains("[语音转文字] 你好世界") && !unread_tail.contains("[语音]"),
            "unread tail must patch truncated plain before re-truncating: {unread_tail}"
        );
        let full_text = recent["fullText"].as_str().unwrap();
        assert!(
            full_text.contains("[语音转文字] 你好世界") && !full_text.contains("[语音]"),
            "fullText must replace [语音] with transcript: {full_text}"
        );

        for active in hub.active.values() {
            active.task.abort();
        }
        drop(hub);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn off_hub_voice_overrun_settles_stt_before_hold_abort() {
        use crate::loopback_http::test_support::{MemoryTransport, ScriptedStreamConfig, Step};

        let (root, mut hub) = queued_hub("voice-off-hub-overrun").await;
        let url = "https://voice.fixture.test/off-hub-overrun";
        let transport = std::sync::Arc::new(MemoryTransport::new(vec![Step::Stream(
            ScriptedStreamConfig::reply_bytes(crate::voice_stt::tests::ok_reply(
                r#"{"text":"不该到达"}"#,
            )),
        )]));
        let vt = crate::voice_stt::VoiceTranscriber::new(hub.context.clone(), hub.journal.clone())
            .with_fetcher(TestAudioFetcher::with_delay(
                url,
                crate::voice_stt::tests::silk(20),
                std::time::Duration::from_millis(1800),
            ))
            .with_transport(transport);
        hub.set_voice_transcriber(vt);
        let mut cfg = hub.context.load_config().unwrap();
        cfg["voiceTranscription"] = json!({
            "conversations": ["group:420042"],
            "helper": "http://127.0.0.1:19109",
            "timeoutMs": 1000
        });
        hub.context
            .write_atomic(RuntimeArea::Config, "config.json", cfg.to_string().as_bytes())
            .unwrap();
        hub.ready.clear();
        hub.tick("bot", 9001).await.unwrap();

        let frame = json!({
            "post_type": "message",
            "message_type": "group",
            "group_id": 420042,
            "user_id": 1001,
            "message_id": 29524,
            "message": [{"type": "record", "data": {"file": "overrun.amr", "url": url}}]
        });
        let ev: crate::Event = serde_json::from_value(frame.clone()).unwrap();
        hub.handle(&ev, &frame.to_string(), false, 9001, "bot", &HashMap::new())
            .await
            .unwrap();
        assert!(hub.has_stt_holds());

        while hub.has_stt_holds() {
            hub.stt_notified().await;
            hub.tick("bot", 9001).await.unwrap();
        }
        crate::recovery_log::flush(&hub.context);
        let records = std::fs::read_to_string(root.join("data/run-record.jsonl")).unwrap_or_default();
        assert!(
            records.contains("the transcription did not finish before its deadline"),
            "overrunning STT task must settle Component::Stt deadline before hold abort: {records}"
        );
        // Cooldown must now be active so an immediate follow-up hits Failure::Cooling.
        let second = hub
            .voice_stt
            .for_message(
                &cfg,
                "group:420042",
                "group:420042|message:29525",
                &frame["message"],
            )
            .await;
        assert!(second.is_none());
        crate::recovery_log::flush(&hub.context);
        let records = std::fs::read_to_string(root.join("data/run-record.jsonl")).unwrap_or_default();
        assert!(
            records.contains("transcription is paused for a minute after a helper failure"),
            "cooldown must be active after deadline overrun: {records}"
        );

        drop(hub);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn off_hub_voice_replay_reuses_journal_transcript_after_cache_eviction() {
        use crate::loopback_http::test_support::{MemoryTransport, ScriptedStreamConfig, Step};

        let (root, mut hub) = queued_hub("voice-off-hub-journal-replay").await;
        let url = "https://voice.fixture.test/off-hub-journal-replay";
        let transport = std::sync::Arc::new(MemoryTransport::new(vec![Step::Stream(
            ScriptedStreamConfig::reply_bytes(crate::voice_stt::tests::ok_reply(
                r#"{"text":"库内保留转写"}"#,
            )),
        )]));
        let vt = crate::voice_stt::VoiceTranscriber::new(hub.context.clone(), hub.journal.clone())
            .with_fetcher(TestAudioFetcher::with_single(url, crate::voice_stt::tests::silk(20)))
            .with_transport(
                std::sync::Arc::clone(&transport) as std::sync::Arc<dyn crate::loopback_http::Transport>
            );
        hub.set_voice_transcriber(vt);
        let mut cfg = hub.context.load_config().unwrap();
        cfg["voiceTranscription"] = json!({
            "conversations": ["group:420042"],
            "helper": "http://127.0.0.1:19110",
            "timeoutMs": 5000
        });
        hub.context
            .write_atomic(RuntimeArea::Config, "config.json", cfg.to_string().as_bytes())
            .unwrap();
        hub.ready.clear();
        hub.tick("bot", 9001).await.unwrap();

        let frame = json!({
            "post_type": "message",
            "message_type": "group",
            "group_id": 420042,
            "user_id": 1001,
            "message_id": 29526,
            "message": [{"type": "record", "data": {"file": "replay.amr", "url": url}}]
        });
        let raw = frame.to_string();
        let ev: crate::Event = serde_json::from_value(frame).unwrap();
        hub.handle(&ev, &raw, false, 9001, "bot", &HashMap::new())
            .await
            .unwrap();
        while hub.has_stt_holds() {
            hub.stt_notified().await;
            hub.tick("bot", 9001).await.unwrap();
        }
        assert_eq!(transport.connect_count(), 1);
        assert!(!root.join("data/voice/transcripts.json").exists());
        assert!(!root.join("data/locks/voice-transcripts.lock").exists());

        // Evict voice_transcript_cache in inbound.db; inbound_events.transcript must still satisfy replay.
        let db = rusqlite::Connection::open(root.join("data/inbound.db")).unwrap();
        db.execute("DELETE FROM voice_transcript_cache", []).unwrap();
        drop(db);

        // Replay must reuse the journal transcript synchronously without spawning an STT hold or calling helper.
        hub.handle(&ev, &raw, true, 9002, "bot", &HashMap::new())
            .await
            .unwrap();
        assert!(!hub.has_stt_holds());
        assert_eq!(transport.connect_count(), 1);
        let state = hub.state().unwrap();
        let last = state["conversations"]["group:420042"]["recentMessages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()
            .clone();
        assert_eq!(last["text"], crate::voice_stt::label("库内保留转写"));

        for active in hub.active.values() {
            active.task.abort();
        }
        drop(hub);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn offline_inbound_ingress_applies_persona_wake_names_and_clears_drop_names_on_switch() {
        let (root, mut hub) = queued_hub("offline-wake-names").await;
        hub.ready.clear();
        let mut cfg = hub.context.load_config().unwrap();
        cfg["socialV2"]["wake"]["preSleepWaitEnabled"] = json!(false);
        std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
        let open = &crate::persona::open_authority;
        let p1 = crate::persona::create(
            &hub.context,
            &json!({"name": "小鲸鱼", "core": "核心一。", "names": ["小鲸鱼", "共享名"]}),
            open,
        )
        .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        crate::persona::approve(&hub.context, &json!({"id": p1, "version": 1}), open).unwrap();
        let p2 = crate::persona::create(
            &hub.context,
            &json!({"name": "新鲸鱼", "core": "核心二。", "names": ["新鲸鱼", "共享名"]}),
            open,
        )
        .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        crate::persona::approve(&hub.context, &json!({"id": p2, "version": 1}), open).unwrap();
        crate::persona::assign(&hub.context, &json!({"default": p1}), open).unwrap();

        let make_group_msg = |msg_id: i64, text: &str| -> (crate::Event, String) {
            let frame = json!({
                "post_type": "message",
                "message_type": "group",
                "group_id": 420042,
                "user_id": 1001,
                "message_id": msg_id,
                "message": [{"type": "text", "data": {"text": text}}]
            });
            let raw = frame.to_string();
            let ev: crate::Event = serde_json::from_value(frame).unwrap();
            (ev, raw)
        };

        let (ev, raw) = make_group_msg(31001, "无关话题");
        hub.handle(&ev, &raw, false, 9001, "bot", &HashMap::new()).await.unwrap();
        assert_eq!(hub.drivers["group:420042"].sched.pending_wake_reason, None);

        let (ev, raw) = make_group_msg(31002, "小鲸鱼你好");
        hub.handle(&ev, &raw, false, 9001, "bot", &HashMap::new()).await.unwrap();
        assert_eq!(
            hub.drivers["group:420042"].sched.pending_wake_reason.as_deref(),
            Some("keyword:小鲸鱼")
        );

        let (ev, raw) = make_group_msg(31003, "共享名在吗");
        hub.handle(&ev, &raw, false, 9001, "bot", &HashMap::new()).await.unwrap();
        assert_eq!(
            crate::persona::wake_names_parse_count(&hub.context),
            1,
            "repeated inbound messages must reuse cached personas.json parse"
        );

        // Dropping 共享名 suppresses it under p1.
        let (status, _) = console::admin_request(
            &hub.context,
            "POST",
            "/api/socialV2/wake-config",
            Some(&json!({"key": "group:420042", "config": {"mode": "diving", "infinite": true, "triggers": {"atMention": true, "dropNames": ["共享名"]}}})),
        );
        assert_eq!(status, 200);
        let (ev, raw) = make_group_msg(31004, "共享名还在吗");
        hub.handle(&ev, &raw, false, 9001, "bot", &HashMap::new()).await.unwrap();

        // Switching to p2 clears dropNames so 共享名 wakes again.
        crate::persona::assign(
            &hub.context,
            &json!({"conversation": "group:420042", "persona": p2}),
            open,
        )
        .unwrap();
        let (ev, raw) = make_group_msg(31005, "共享名换人设后还在吗");
        hub.handle(&ev, &raw, false, 9001, "bot", &HashMap::new()).await.unwrap();

        let decisions: Vec<(bool, String)> = std::fs::read_to_string(root.join("data/logs/rbridge-live.jsonl"))
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|v| v["key"] == "group:420042" && v.get("shouldWake").is_some())
            .map(|v| {
                (
                    v["shouldWake"] == json!(true),
                    v["reason"].as_str().unwrap_or("").to_string(),
                )
            })
            .collect();
        assert_eq!(
            decisions,
            vec![
                (false, "no-trigger".to_string()),
                (true, "keyword:小鲸鱼".to_string()),
                (true, "keyword:共享名".to_string()),
                (false, "no-trigger".to_string()),
                (true, "keyword:共享名".to_string()),
            ]
        );

        for active in hub.active.values() {
            active.task.abort();
        }
        drop(hub);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn quota_backoff_pauses_opportunistic_wakes_preserves_inbound_pending_and_keeps_directed_and_owner_active() {
        let root = crate::install_root::development_root(
            std::env::temp_dir().join(format!("her-15-r2-backoff-{}", crate::turn_ledger::mint_id(""))),
        );
        for dir in ["config", "data/logs", "resources"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let cfg = json!({
            "ownerQQ": 8808,
            "consoleToken": "synthetic-m2-r2-token",
            "allow": { "groups": [420042], "private": [8808] },
            "harness": {
                "routes": [{ "id": "r1", "model": "openai/gpt-4o" }]
            },
            "socialV2": {
                "proactive": {
                    "enabled": true,
                    "checkIntervalMinMs": 60_000,
                    "checkIntervalMaxMs": 60_000,
                    "idleThresholdMs": 0,
                    "probability": 1.0,
                    "quietStartHour": 0,
                    "quietEndHour": 0
                },
                "wake": { "maxWakePerMinute": 30, "maxWakePerHour": 100 },
                "quotaBackoff": { "baseMs": 600_000, "maxMs": 7_200_000, "sleepMultiplier": 3.0 }
            }
        });
        std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
        std::fs::write(root.join("config/harness-api-key"), "synthetic-m2-key").unwrap();
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            r#"{"model":"http://127.0.0.1:18080","onebot":"http://127.0.0.1:1"}"#,
        )
        .unwrap();
        let state = json!({
            "conversations": {
                "group:420042": {
                    "agentToken": "tok-grp-420042",
                    "bootstrapSent": true,
                    "recentMessages": [{ "userId": "1001", "sender": "群友甲", "text": "hi", "isSelf": false, "time": 1 }],
                    "wakeConfig": {
                        "mode": "diving",
                        "infinite": true,
                        "confirmedAt": 1,
                        "triggers": { "atMention": true, "anyMessage": true, "probability": 1.0 }
                    }
                },
                "private:8808": {
                    "agentToken": "tok-owner-8808",
                    "bootstrapSent": true,
                    "wakeConfig": {
                        "mode": "active",
                        "infinite": true,
                        "confirmedAt": 1,
                        "triggers": { "atMention": true }
                    }
                }
            }
        });
        std::fs::write(root.join("data/social-v2.json"), state.to_string()).unwrap();

        let context = RuntimeContext::from_root(&root).unwrap();
        let journal = inbound::SharedJournal::new(inbound::Journal::open(&context).unwrap());
        let mut hub = Hub::new(&context, journal, vec!["group:420042".into(), "private:8808".into()]);

        // Put openai pool into backoff.
        let now_ms = crate::parity_clock::now_ms() as i64;
        let pool_key = crate::quota_backoff::resolve_pool_key("http://127.0.0.1:18080/v1/", "openai/gpt-4o");
        crate::quota_backoff::record_quota_signal(
            &context,
            &cfg,
            &pool_key,
            crate::quota_backoff::QuotaSignal { reason: "429", retry_after_ms: None },
            now_ms,
        )
        .unwrap();

        // Sync hub state: group driver must be throttled and stretch proactive interval 3x, owner private untouched.
        hub.tick("bot", 9001).await.unwrap();
        assert!(hub.drivers["group:420042"].sched.cfg.quota_backoff_throttled);
        assert!(!hub.drivers["private:8808"].sched.cfg.quota_backoff_throttled);
        let proactive_at = hub.drivers["group:420042"]
            .sched
            .proactive_at
            .expect("stretched proactive timer armed");
        assert!(
            proactive_at >= now_ms + 170_000,
            "proactive sleep must stretch by 3.0x (>=180s): proactive_at={proactive_at} now={now_ms}"
        );

        // Ordinary group message (anyMessage) is paused AND stays pending in inbound.db (never dropped).
        let grp_frame = json!({
            "post_type": "message",
            "message_type": "group",
            "group_id": 420042,
            "user_id": 1001,
            "message_id": 51001,
            "message": [{"type": "text", "data": {"text": "大家好"}}]
        });
        let grp_ev: crate::Event = serde_json::from_value(grp_frame.clone()).unwrap();
        hub.handle(&grp_ev, &grp_frame.to_string(), false, 9001, "bot", &HashMap::new())
            .await
            .unwrap();
        assert_eq!(
            hub.drivers["group:420042"].sched.pending_wake_reason,
            None,
            "opportunistic anyMessage wake must be paused during quota backoff"
        );
        assert!(
            !hub.ready.iter().any(|(k, _)| k == "group:420042"),
            "no opportunistic wake may be queued into hub.ready during quota backoff: {:?}",
            hub.ready
        );
        let pending = hub.journal.replayable_with_seq().await.unwrap();
        assert!(
            pending.iter().any(|(_, r)| r.event_key.contains("51001")),
            "unread opportunistic event in inbound.db must remain safely pending, never dropped: {pending:?}"
        );

        // Directed @mention in group:420042 still fires immediately into hub.ready.
        let at_frame = json!({
            "post_type": "message",
            "message_type": "group",
            "group_id": 420042,
            "user_id": 1001,
            "message_id": 51002,
            "message": [
                {"type": "at", "data": {"qq": "9001"}},
                {"type": "text", "data": {"text": " 帮我看下"}}
            ]
        });
        let at_ev: crate::Event = serde_json::from_value(at_frame.clone()).unwrap();
        hub.handle(&at_ev, &at_frame.to_string(), false, 9001, "bot", &HashMap::new())
            .await
            .unwrap();
        assert!(
            hub.ready
                .iter()
                .any(|(k, r)| k == "group:420042" && r == "atMention"),
            "directed atMention wake must stay untouched during quota backoff: {:?}",
            hub.ready
        );

        // Owner private chat also stays untouched (fires immediately into hub.ready).
        let owner_frame = json!({
            "post_type": "message",
            "message_type": "private",
            "user_id": 8808,
            "message_id": 51003,
            "message": [{"type": "text", "data": {"text": "在吗"}}]
        });
        let owner_ev: crate::Event = serde_json::from_value(owner_frame.clone()).unwrap();
        hub.handle(&owner_ev, &owner_frame.to_string(), false, 9001, "bot", &HashMap::new())
            .await
            .unwrap();
        assert!(
            hub.ready
                .iter()
                .any(|(k, r)| k == "private:8808" && r == "private"),
            "owner private chat must stay untouched during quota backoff: {:?}",
            hub.ready
        );

        // Clear pool backoff -> opportunistic wakes resume.
        crate::quota_backoff::record_healthy_completion(&context, &pool_key);
        hub.ready.clear();
        hub.tick("bot", 9001).await.unwrap();
        assert!(!hub.drivers["group:420042"].sched.cfg.quota_backoff_throttled);
        let grp_frame2 = json!({
            "post_type": "message",
            "message_type": "group",
            "group_id": 420042,
            "user_id": 1001,
            "message_id": 51004,
            "message": [{"type": "text", "data": {"text": "恢复了吗"}}]
        });
        let grp_ev2: crate::Event = serde_json::from_value(grp_frame2.clone()).unwrap();
        hub.drivers.get_mut("group:420042").unwrap().sched.pending_wake_at = None;
        hub.drivers.get_mut("group:420042").unwrap().sched.pending_wake_reason = None;
        hub.drivers.get_mut("group:420042").unwrap().sched.pending_wake_key_at = None;
        hub.handle(&grp_ev2, &grp_frame2.to_string(), false, 9001, "bot", &HashMap::new())
            .await
            .unwrap();
        assert_eq!(
            hub.drivers["group:420042"].sched.pending_wake_reason.as_deref(),
            Some("anyMessage"),
            "opportunistic wakes must resume once quota backoff clears"
        );

        for active in hub.active.values() {
            active.task.abort();
        }
        drop(hub);
        let _ = std::fs::remove_dir_all(root);
    }

    async fn read_mock_http_request(sock: &mut tokio::net::TcpStream) -> Value {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let mut header_end = None;
        let mut content_len = 0usize;
        loop {
            let n = sock.read(&mut tmp).await.unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if header_end.is_none() {
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    header_end = Some(pos + 4);
                    let headers = String::from_utf8_lossy(&buf[..pos]);
                    for line in headers.lines() {
                        if let Some((k, v)) = line.split_once(':') {
                            if k.eq_ignore_ascii_case("content-length") {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                }
            }
            if let Some(end) = header_end {
                if buf.len() >= end + content_len {
                    return serde_json::from_slice(&buf[end..end + content_len]).unwrap_or(Value::Null);
                }
            }
        }
        Value::Null
    }

    #[tokio::test]
    async fn decision_call_check1_async_wakes_and_post_await_revocation_guard() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use tokio::io::AsyncWriteExt;

        let root = crate::install_root::development_root(
            std::env::temp_dir().join(format!("her-574-c1-{}", crate::turn_ledger::mint_id(""))),
        );
        for dir in ["config", "data/logs", "resources"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut cfg = json!({
            "ownerQQ": 8808,
            "consoleToken": "synthetic-574-c1-token",
            "allow": { "groups": [420042], "private": [8808] },
            "harness": {
                "routes": [{ "id": "fast", "model": "openai/gpt-4o-mini" }]
            },
            "socialV2": {
                "wake": { "maxWakePerMinute": 30, "maxWakePerHour": 100 }
            }
        });
        std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
        std::fs::write(root.join("config/harness-api-key"), "synthetic-key-574").unwrap();
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            format!(r#"{{"model":"http://127.0.0.1:{port}","onebot":"http://127.0.0.1:1"}}"#),
        )
        .unwrap();
        let state = json!({
            "conversations": {
                "group:420042": {
                    "agentToken": "tok-c1-grp",
                    "bootstrapSent": true,
                    "recentMessages": [{ "userId": "1001", "sender": "群友甲", "text": "聊什么", "isSelf": false, "time": 1 }],
                    "wakeConfig": {
                        "mode": "diving",
                        "infinite": true,
                        "confirmedAt": 1,
                        "triggers": { "atMention": true, "anyMessage": false, "probability": 0.0 }
                    }
                },
                "private:8808": {
                    "agentToken": "tok-c1-owner",
                    "bootstrapSent": true,
                    "wakeConfig": {
                        "mode": "active",
                        "infinite": true,
                        "confirmedAt": 1,
                        "triggers": { "atMention": true }
                    }
                }
            }
        });
        std::fs::write(root.join("data/social-v2.json"), state.to_string()).unwrap();

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let hold_second = Arc::new(tokio::sync::Notify::new());
        let hold_second_srv = hold_second.clone();
        let second_started = Arc::new(tokio::sync::Notify::new());
        let second_started_srv = second_started.clone();
        let srv = tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let n = hits_srv.fetch_add(1, Ordering::SeqCst) + 1;
                let _ = read_mock_http_request(&mut s).await;
                if n == 2 {
                    second_started_srv.notify_one();
                    hold_second_srv.notified().await;
                }
                let body = json!({
                    "id": format!("dec-{n}"),
                    "object": "chat.completion",
                    "model": "openai/gpt-4o-mini",
                    "choices": [{
                        "index": 0,
                        "message": { "role": "assistant", "content": r#"{"wake":true}"# },
                        "finish_reason": "stop"
                    }],
                    "usage": { "prompt_tokens": 8, "completion_tokens": 3, "total_tokens": 11 }
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });

        let context = RuntimeContext::from_root(&root).unwrap();
        let journal = inbound::SharedJournal::new(inbound::Journal::open(&context).unwrap());
        let mut hub = Hub::new(&context, journal, vec!["group:420042".into(), "private:8808".into()]);
        hub.tick("bot", 9001).await.unwrap();

        // 1. Disabled decision.route: group chatter makes 0 Decision Call traffic
        let msg1 = json!({
            "post_type": "message", "message_type": "group", "group_id": 420042,
            "user_id": 1001, "message_id": 61001,
            "message": [{"type": "text", "data": {"text": "普通闲聊不唤起"}}]
        });
        let ev1: crate::Event = serde_json::from_value(msg1.clone()).unwrap();
        hub.handle(&ev1, &msg1.to_string(), false, 9001, "bot", &HashMap::new()).await.unwrap();
        assert!(hub.decision_pending.is_empty());
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        // Enable decision.route = "fast"
        cfg["harness"]["decision"] = json!({ "route": "fast", "timeoutMs": 3000 });
        std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();

        // 2. Directed @mention & owner private wake immediately with ZERO Decision Call hits
        let msg_at = json!({
            "post_type": "message", "message_type": "group", "group_id": 420042,
            "user_id": 1001, "message_id": 61002,
            "message": [{"type": "at", "data": {"qq": "9001"}}, {"type": "text", "data": {"text": " 看下"}}]
        });
        let ev_at: crate::Event = serde_json::from_value(msg_at.clone()).unwrap();
        hub.handle(&ev_at, &msg_at.to_string(), false, 9001, "bot", &HashMap::new()).await.unwrap();
        let msg_owner = json!({
            "post_type": "message", "message_type": "private", "user_id": 8808, "message_id": 61003,
            "message": [{"type": "text", "data": {"text": "在么"}}]
        });
        let ev_owner: crate::Event = serde_json::from_value(msg_owner.clone()).unwrap();
        hub.handle(&ev_owner, &msg_owner.to_string(), false, 9001, "bot", &HashMap::new()).await.unwrap();
        assert!(hub.ready.iter().any(|(k, r)| k == "group:420042" && r == "atMention"));
        assert!(hub.ready.iter().any(|(k, r)| k == "private:8808" && r == "private"));
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        hub.ready.clear();
        {
            let sched = &mut hub.drivers.get_mut("group:420042").unwrap().sched;
            sched.pending_wake_at = None;
            sched.pending_wake_reason = None;
            sched.pending_wake_key_at = None;
            sched.wake_times.clear();
            sched.directed_wake_times.clear();
        }

        // 3. Unmentioned group chatter -> Check 1 async -> Hub::tick drains and schedules "decision"
        let msg_chat = json!({
            "post_type": "message", "message_type": "group", "group_id": 420042,
            "user_id": 1001, "message_id": 61004,
            "message": [{"type": "text", "data": {"text": "有人知道这个问题吗"}}]
        });
        let ev_chat: crate::Event = serde_json::from_value(msg_chat.clone()).unwrap();
        hub.handle(&ev_chat, &msg_chat.to_string(), false, 9001, "bot", &HashMap::new()).await.unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            crate::harness::decision::default_gate().wait_chatter_idle(),
        )
        .await
        .unwrap();
        hub.tick("bot", 9001).await.unwrap();
        assert_eq!(
            hub.drivers
                .get("group:420042")
                .and_then(|d| d.sched.pending_wake_reason.as_deref()),
            Some("decision"),
            "Check 1 wake:true must arm opportunistic decision wake"
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Clear driver wake, send another chatter and revoke group access before Check 1 completes.
        hub.drivers.get_mut("group:420042").unwrap().sched.pending_wake_at = None;
        hub.drivers.get_mut("group:420042").unwrap().sched.pending_wake_reason = None;
        hub.drivers.get_mut("group:420042").unwrap().sched.pending_wake_key_at = None;
        let msg_revoked = json!({
            "post_type": "message", "message_type": "group", "group_id": 420042,
            "user_id": 1001, "message_id": 61005,
            "message": [{"type": "text", "data": {"text": "晚到的判断"}}]
        });
        let ev_revoked: crate::Event = serde_json::from_value(msg_revoked.clone()).unwrap();
        hub.handle(&ev_revoked, &msg_revoked.to_string(), false, 9001, "bot", &HashMap::new()).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), second_started.notified()).await.unwrap();
        cfg["allow"]["groups"] = json!([]);
        std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
        hold_second.notify_one();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            crate::harness::decision::default_gate().wait_chatter_idle(),
        )
        .await
        .unwrap();
        hub.tick("bot", 9001).await.unwrap();
        assert!(
            hub.drivers.get("group:420042").and_then(|d| d.sched.pending_wake_reason.as_deref()) != Some("decision"),
            "late Check 1 after access revocation must not arm decision wake"
        );
        let replayable = hub.journal.replayable_with_seq().await.unwrap();
        assert!(
            !replayable.iter().any(|(_, r)| r.event_key.contains("61005")),
            "revoked late Check 1 inbound must be settled: {replayable:?}"
        );

        srv.abort();
        for active in hub.active.values() {
            active.task.abort();
        }
        drop(hub);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn decision_call_check2_and_group_affinity_isolation() {
        use tokio::io::AsyncWriteExt;

        let root = crate::install_root::development_root(
            std::env::temp_dir().join(format!("her-574-c2-{}", crate::turn_ledger::mint_id(""))),
        );
        for dir in ["config", "data/logs", "resources"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let cfg = json!({
            "ownerQQ": 8808,
            "consoleToken": "synthetic-574-c2-token",
            "allow": { "groups": [420042, 420043], "private": [8808] },
            "harness": {
                "routes": [{ "id": "fast", "model": "openai/gpt-4o-mini" }],
                "decision": { "route": "fast", "timeoutMs": 3000 }
            }
        });
        std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
        std::fs::write(root.join("config/harness-api-key"), "synthetic-key-574").unwrap();
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            format!(r#"{{"model":"http://127.0.0.1:{port}","onebot":"http://127.0.0.1:1"}}"#),
        )
        .unwrap();
        let state = json!({
            "conversations": {
                "group:420042": {
                    "agentToken": "tok-c2-42",
                    "bootstrapSent": true,
                    "recentMessages": [{ "userId": "1001", "sender": "群友甲", "text": "谢谢帮忙", "isSelf": false, "time": 100 }],
                    "wakeConfig": {
                        "mode": "diving",
                        "infinite": true,
                        "confirmedAt": 2,
                        "confirmedBy": "mark_read",
                        "triggers": { "atMention": true }
                    }
                },
                "group:420043": {
                    "agentToken": "tok-c2-43",
                    "bootstrapSent": true,
                    "recentMessages": [{ "userId": "1001", "sender": "群友甲", "text": "你好", "isSelf": false, "time": 100 }],
                    "wakeConfig": {
                        "mode": "diving",
                        "infinite": true,
                        "confirmedAt": 2,
                        "triggers": { "atMention": true }
                    }
                },
                "private:8808": {
                    "agentToken": "tok-c2-priv",
                    "bootstrapSent": true,
                    "wakeConfig": {
                        "mode": "active",
                        "infinite": true,
                        "confirmedAt": 1,
                        "triggers": { "atMention": true }
                    }
                }
            }
        });
        std::fs::write(root.join("data/social-v2.json"), state.to_string()).unwrap();

        let srv = tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let _ = read_mock_http_request(&mut s).await;
                let body = json!({
                    "id": "dec-c2",
                    "object": "chat.completion",
                    "model": "openai/gpt-4o-mini",
                    "choices": [{
                        "index": 0,
                        "message": { "role": "assistant", "content": r#"{"delta":4,"reason":"discard me"}"# },
                        "finish_reason": "stop"
                    }],
                    "usage": { "prompt_tokens": 8, "completion_tokens": 3, "total_tokens": 11 }
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });

        let context = RuntimeContext::from_root(&root).unwrap();
        let mem = crate::memory::open_store(&context, &cfg).unwrap();
        let _ = mem.current_admission_generation("group:420042").unwrap();
        mem.admin()
            .mutate_affinity("1001", "group:420043", her_memory::AffinityAdminAction::Set(92), None)
            .unwrap()
            .unwrap();
        mem.admin()
            .mutate_affinity("8808", "private:8808", her_memory::AffinityAdminAction::Set(15), None)
            .unwrap()
            .unwrap();
        drop(mem);

        let journal = inbound::SharedJournal::new(inbound::Journal::open(&context).unwrap());
        let mut hub = Hub::new(
            &context,
            journal,
            vec!["group:420042".into(), "group:420043".into(), "private:8808".into()],
        );
        hub.tick("bot", 9001).await.unwrap();
        // group:420042 has default 50 (no bleed from group:420043=92), group:420043 has 92, private stays 50.
        assert_eq!(hub.drivers["group:420042"].sched.cfg.group_affinity_score, 50);
        assert_eq!(hub.drivers["group:420043"].sched.cfg.group_affinity_score, 92);
        assert_eq!(hub.drivers["private:8808"].sched.cfg.group_affinity_score, 50);

        let conv42 = state["conversations"]["group:420042"].clone();
        let now = crate::now_ms() as i64;
        hub.drivers.get_mut("group:420042").unwrap().sched.turn_started_at = Some(now - 500);
        hub.drivers.get_mut("group:420042").unwrap().sched.prompt_running = true;
        hub.active.insert(
            "group:420042".into(),
            Active {
                task: tokio::spawn(async { turn_engine::TurnOutcome::test_ok(1) }),
                inbound: vec![],
                reason: "atMention".into(),
                previous: conv42,
                at: now - 500,
                token: "tok-c2-42".into(),
                mode_stamp: hub.mode_stamp.clone(),
                control: turn_engine::TurnControl::default_harness(),
            },
        );
        while !hub.active["group:420042"].task.is_finished() {
            tokio::task::yield_now().await;
        }
        hub.tick("bot", 9001).await.unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            crate::harness::decision::default_gate().wait_affinity_idle(),
        )
        .await
        .unwrap();
        let store = crate::memory::open_store(&context, &cfg).unwrap();
        let aff_42 = store
            .for_reader("group:420042")
            .affinity_for_person("1001")
            .unwrap();
        assert_eq!(aff_42.score, 54);
        assert_eq!(
            store.for_reader("group:420043").affinity_for_person("1001").unwrap().score,
            92,
            "Check 2 update in group:420042 must not bleed into group:420043"
        );

        srv.abort();
        for active in hub.active.values() {
            active.task.abort();
        }
        drop(hub);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn decision_call_check1_drops_late_wake_when_decision_pool_backed_off_with_healthy_main_route() {
        use std::sync::Arc;
        use tokio::io::AsyncWriteExt;

        let root = crate::install_root::development_root(
            std::env::temp_dir().join(format!("her-574-c1-pool-{}", crate::turn_ledger::mint_id(""))),
        );
        for dir in ["config", "data/logs", "resources"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let cfg = json!({
            "ownerQQ": 8808,
            "consoleToken": "synthetic-574-pool-token",
            "allow": { "groups": [420042], "private": [8808] },
            "harness": {
                "routes": [
                    { "id": "main", "model": "anthropic/claude-3-5-sonnet" },
                    { "id": "fast", "model": "openai/gpt-4o-mini" }
                ],
                "decision": { "route": "fast", "timeoutMs": 3000 }
            },
            "socialV2": {
                "wake": { "maxWakePerMinute": 30, "maxWakePerHour": 100 }
            }
        });
        std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
        std::fs::write(root.join("config/harness-api-key"), "synthetic-key-574").unwrap();
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            format!(r#"{{"model":"http://127.0.0.1:{port}","onebot":"http://127.0.0.1:1"}}"#),
        )
        .unwrap();
        let state = json!({
            "conversations": {
                "group:420042": {
                    "agentToken": "tok-c1-pool",
                    "bootstrapSent": true,
                    "recentMessages": [{ "userId": "1001", "sender": "群友甲", "text": "在吗", "isSelf": false, "time": 1 }],
                    "wakeConfig": {
                        "mode": "diving",
                        "infinite": true,
                        "confirmedAt": 1,
                        "triggers": { "atMention": true, "anyMessage": false, "probability": 0.0 }
                    }
                }
            }
        });
        std::fs::write(root.join("data/social-v2.json"), state.to_string()).unwrap();

        let started = Arc::new(tokio::sync::Notify::new());
        let started_srv = started.clone();
        let release = Arc::new(tokio::sync::Notify::new());
        let release_srv = release.clone();
        let srv = tokio::spawn(async move {
            if let Ok((mut s, _)) = listener.accept().await {
                let _ = read_mock_http_request(&mut s).await;
                started_srv.notify_one();
                release_srv.notified().await;
                let body = json!({
                    "id": "dec-pool",
                    "object": "chat.completion",
                    "model": "openai/gpt-4o-mini",
                    "choices": [{
                        "index": 0,
                        "message": { "role": "assistant", "content": r#"{"wake":true}"# },
                        "finish_reason": "stop"
                    }],
                    "usage": { "prompt_tokens": 8, "completion_tokens": 3, "total_tokens": 11 }
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });

        let context = RuntimeContext::from_root(&root).unwrap();
        let journal = inbound::SharedJournal::new(inbound::Journal::open(&context).unwrap());
        let mut hub = Hub::new(&context, journal, vec!["group:420042".into()]);
        hub.tick("bot", 9001).await.unwrap();

        let msg_chat = json!({
            "post_type": "message", "message_type": "group", "group_id": 420042,
            "user_id": 1001, "message_id": 62001,
            "message": [{"type": "text", "data": {"text": "帮忙看下"}}]
        });
        let ev_chat: crate::Event = serde_json::from_value(msg_chat.clone()).unwrap();
        hub.handle(&ev_chat, &msg_chat.to_string(), false, 9001, "bot", &HashMap::new()).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), started.notified()).await.unwrap();
        release.notify_one();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            crate::harness::decision::default_gate().wait_chatter_idle(),
        )
        .await
        .unwrap();

        // Back off ONLY "fast"'s pool key while keeping "main" healthy before Hub::tick drains outcome
        let route = crate::harness::routes::ModelRoute::from_runtime(&context, &cfg).unwrap();
        let pool_fast = crate::quota_backoff::route_pool_key(&route.endpoint, &route.routes[1].spec);
        let now_ms = crate::parity_clock::now_ms() as i64;
        crate::quota_backoff::record_quota_signal(
            &context,
            &cfg,
            &pool_fast,
            crate::quota_backoff::QuotaSignal {
                reason: "429",
                retry_after_ms: Some(120_000),
            },
            now_ms,
        )
        .unwrap();
        assert!(!crate::quota_backoff::is_conversation_throttled(&context, &cfg, "group:420042", now_ms));

        hub.tick("bot", 9001).await.unwrap();
        assert!(
            hub.drivers.get("group:420042").and_then(|d| d.sched.pending_wake_reason.as_deref()) != Some("decision"),
            "late Check 1 must fail closed when decision_pool_key is backed off even if main chain is healthy"
        );
        let replayable = hub.journal.replayable_with_seq().await.unwrap();
        assert!(
            !replayable.iter().any(|(_, r)| r.event_key.contains("62001")),
            "late Check 1 dropped due to decision pool backoff must be settled in inbound.db: {replayable:?}"
        );

        srv.abort();
        drop(hub);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn decision_outcome_batch_retains_remaining_items_when_mark_handled_fails() {
        let root = crate::install_root::development_root(
            std::env::temp_dir().join(format!("her-583-batch-{}", crate::turn_ledger::mint_id(""))),
        );
        for dir in ["config", "data/logs", "resources"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let cfg = json!({
            "ownerQQ": 8808,
            "consoleToken": "synthetic-583-batch-token",
            "allow": { "groups": [420042], "private": [8808] },
            "harness": {
                "routes": [{ "id": "fast", "model": "openai/gpt-4o-mini" }],
                "decision": { "route": "fast", "timeoutMs": 3000 }
            },
            "socialV2": {
                "wake": { "maxWakePerMinute": 30, "maxWakePerHour": 100 }
            }
        });
        std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
        std::fs::write(root.join("config/harness-api-key"), "synthetic-key-583").unwrap();
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            r#"{"model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#,
        )
        .unwrap();
        let state = json!({
            "conversations": {
                "group:420042": {
                    "agentToken": "tok-batch-42",
                    "bootstrapSent": true,
                    "recentMessages": [],
                    "wakeConfig": {
                        "mode": "diving",
                        "infinite": true,
                        "confirmedAt": 1,
                        "triggers": { "atMention": true, "anyMessage": false, "probability": 0.0 }
                    }
                }
            }
        });
        std::fs::write(root.join("data/social-v2.json"), state.to_string()).unwrap();

        let context = RuntimeContext::from_root(&root).unwrap();
        let mem = crate::memory::open_store(&context, &cfg).unwrap();
        let gen = mem.current_admission_generation("group:420042").unwrap().unwrap();
        drop(mem);

        let journal = inbound::SharedJournal::new(inbound::Journal::open(&context).unwrap());
        let now = crate::now_ms() as i64;
        let k1 = "ev-b1".to_string();
        let k2 = "ev-b2".to_string();
        let _ = journal
            .record_received(k1.clone(), "group:420042".into(), "{}".into(), now)
            .await
            .unwrap();
        let _ = journal
            .record_received(k2.clone(), "group:420042".into(), "{}".into(), now)
            .await
            .unwrap();

        let mut hub = Hub::new(&context, journal, vec!["group:420042".into()]);
        hub.tick("bot", 9001).await.unwrap();
        hub.decision_pending
            .insert("group:420042".into(), vec![k1.clone(), k2.clone()]);
        hub.decision_tx
            .send(crate::harness::decision::ChatterOutcome {
                canonical_scope: "group:420042".into(),
                inbound_key: k1.clone(),
                seq: 1,
                expected_generation: gen,
                route_id: "fast".into(),
                wake: false,
                superseded: false,
            })
            .unwrap();
        hub.decision_tx
            .send(crate::harness::decision::ChatterOutcome {
                canonical_scope: "group:420042".into(),
                inbound_key: k2.clone(),
                seq: 2,
                expected_generation: gen,
                route_id: "fast".into(),
                wake: true,
                superseded: false,
            })
            .unwrap();

        hub.journal.fail_next_mark_handled(1);
        let err = hub.drain_decision_outcomes(&cfg, now).await.unwrap_err();
        assert!(err.contains("injected mark_handled failure"));
        assert_eq!(
            hub.decision_outcomes.len(),
            2,
            "failed mark_handled must retain all outcomes for retry"
        );
        assert_eq!(
            hub.decision_pending.get("group:420042").map(Vec::len),
            Some(2),
            "decision_pending entries must remain until durable settlement"
        );

        hub.drain_decision_outcomes(&cfg, now).await.unwrap();
        assert!(hub.decision_outcomes.is_empty());
        assert!(hub.decision_pending.is_empty());
        assert_eq!(
            hub.drivers["group:420042"].sched.pending_wake_reason.as_deref(),
            Some("decision")
        );
        assert!(
            hub.awaiting
                .get("group:420042")
                .is_some_and(|keys| keys.contains(&k2)),
            "second outcome in batch must still enqueue and arm its wake"
        );
        let replayable = hub.journal.replayable_with_seq().await.unwrap();
        assert!(!replayable.iter().any(|(_, rec)| rec.event_key == k1));
        assert!(replayable.iter().any(|(_, rec)| rec.event_key == k2));

        drop(hub);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn check2_affinity_attributes_to_covered_turn_and_never_persists_raw_token() {
        use std::sync::Arc;
        use tokio::io::AsyncWriteExt;

        let root = crate::install_root::development_root(
            std::env::temp_dir().join(format!("her-583-c2-turn-{}", crate::turn_ledger::mint_id(""))),
        );
        for dir in ["config", "data/logs", "resources"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let cfg = json!({
            "ownerQQ": 8808,
            "consoleToken": "synthetic-583-c2-token",
            "allow": { "groups": [420042], "private": [8808] },
            "harness": {
                "routes": [{ "id": "fast", "model": "openai/gpt-4o-mini" }],
                "decision": { "route": "fast", "timeoutMs": 3000 }
            }
        });
        std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
        std::fs::write(root.join("config/harness-api-key"), "synthetic-key-583").unwrap();
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            format!(r#"{{"model":"http://127.0.0.1:{port}","onebot":"http://127.0.0.1:1"}}"#),
        )
        .unwrap();
        let raw_token = "raw-secret-tok-42";
        let state = json!({
            "conversations": {
                "group:420042": {
                    "agentToken": raw_token,
                    "bootstrapSent": true,
                    "recentMessages": [
                        { "seq": 1, "userId": "1001", "sender": "Alice", "text": "alice covered question", "isSelf": false, "time": 100 },
                        { "isSelf": true, "text": "reply to alice", "time": 150 },
                        { "seq": 2, "userId": "2002", "sender": "Bob", "text": "bob late unread arrival", "isSelf": false, "time": 200, "inboundKey": "ev-bob-2" }
                    ],
                    "unread": [
                        { "seq": 2, "userId": "2002", "sender": "Bob", "text": "bob late unread arrival", "isSelf": false, "time": 200, "inboundKey": "ev-bob-2" }
                    ],
                    "wakeConfig": {
                        "mode": "diving",
                        "infinite": true,
                        "confirmedAt": 2,
                        "confirmedBy": "mark_read",
                        "triggers": { "atMention": true }
                    }
                }
            }
        });
        std::fs::write(root.join("data/social-v2.json"), state.to_string()).unwrap();

        let captured = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let captured_srv = captured.clone();
        let srv = tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let req = read_mock_http_request(&mut s).await;
                captured_srv.lock().unwrap().push(req);
                let body = json!({
                    "id": "dec-c2-cov",
                    "object": "chat.completion",
                    "model": "openai/gpt-4o-mini",
                    "choices": [{
                        "index": 0,
                        "message": { "role": "assistant", "content": r#"{"delta":3,"reason":"ok"}"# },
                        "finish_reason": "stop"
                    }],
                    "usage": { "prompt_tokens": 8, "completion_tokens": 3, "total_tokens": 11 }
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });

        let context = RuntimeContext::from_root(&root).unwrap();
        let mem = crate::memory::open_store(&context, &cfg).unwrap();
        let _ = mem.current_admission_generation("group:420042").unwrap();
        drop(mem);

        let journal = inbound::SharedJournal::new(inbound::Journal::open(&context).unwrap());
        let mut hub = Hub::new(&context, journal, vec!["group:420042".into()]);
        hub.tick("bot", 9001).await.unwrap();

        let conv42 = state["conversations"]["group:420042"].clone();
        let now = crate::now_ms() as i64;
        hub.drivers.get_mut("group:420042").unwrap().sched.turn_started_at = Some(now - 500);
        hub.drivers.get_mut("group:420042").unwrap().sched.prompt_running = true;
        let mut outcome = turn_engine::TurnOutcome::test_ok(1);
        outcome.turn_id = Some("turn-safe-id-42".into());
        hub.active.insert(
            "group:420042".into(),
            Active {
                task: tokio::spawn(async move { outcome }),
                inbound: vec![],
                reason: "atMention".into(),
                previous: conv42,
                at: now - 500,
                token: raw_token.into(),
                mode_stamp: hub.mode_stamp.clone(),
                control: turn_engine::TurnControl::default_harness(),
            },
        );
        while !hub.active["group:420042"].task.is_finished() {
            tokio::task::yield_now().await;
        }
        hub.tick("bot", 9001).await.unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            crate::harness::decision::default_gate().wait_affinity_idle(),
        )
        .await
        .unwrap();

        let store = crate::memory::open_store(&context, &cfg).unwrap();
        let alice = store.for_reader("group:420042").affinity_for_person("1001").unwrap();
        let bob = store.for_reader("group:420042").affinity_for_person("2002").unwrap();
        assert_eq!(alice.score, 53, "covered counterparty Alice must receive affinity update");
        assert_eq!(bob.score, 50, "post-read unread sender Bob must not receive affinity update");
        assert_eq!(bob.version, 0);
        drop(store);

        let conn = crate::memory::open_for_runtime(&context).unwrap();
        let stored_id: String = conn
            .query_row(
                "SELECT interaction_id FROM person_affinity_updates WHERE person_id = '1001' LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stored_id, "turn:turn-safe-id-42");
        assert!(!stored_id.contains(raw_token));
        drop(conn);

        let reqs = captured.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        let req_text = reqs[0].to_string();
        assert!(req_text.contains("alice covered question"), "covered text missing: {req_text}");
        assert!(!req_text.contains("bob late unread arrival"), "unread text leaked: {req_text}");

        srv.abort();
        drop(hub);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn directed_ingress_on_existing_driver_skips_quota_backoff_gate() {
        use std::io::{Read, Write};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let ob_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let ob_port = ob_listener.local_addr().unwrap().port();
        let ob_stop = Arc::new(AtomicBool::new(false));
        let ob_stop_srv = ob_stop.clone();
        let ob_srv = std::thread::spawn(move || {
            let body = r#"{"status":"ok","retcode":0,"data":{"card":"Bot","nickname":"Bot"}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            while let Ok((mut s, _)) = ob_listener.accept() {
                if ob_stop_srv.load(Ordering::Acquire) {
                    break;
                }
                let _ = s.set_read_timeout(Some(std::time::Duration::from_millis(200)));
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf);
                let _ = s.write_all(resp.as_bytes());
                let _ = s.flush();
            }
        });

        let root = crate::install_root::development_root(
            std::env::temp_dir().join(format!("her-583-dir-fast-{}", crate::turn_ledger::mint_id(""))),
        );
        for dir in ["config", "data/logs", "resources"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let cfg = json!({
            "ownerQQ": 8808,
            "consoleToken": "synthetic-583-dir-token",
            "allow": { "groups": [420042], "private": [8808] },
            "harness": {
                "routes": [{ "id": "fast", "model": "openai/gpt-4o-mini" }],
                "decision": { "route": "fast", "timeoutMs": 3000 }
            }
        });
        std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
        std::fs::write(root.join("config/harness-api-key"), "synthetic-key-583").unwrap();
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            format!(r#"{{"model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:{ob_port}"}}"#),
        )
        .unwrap();
        std::fs::write(root.join("data/quota-backoff.json"), r#"{"v":1,"pools":{}}"#).unwrap();
        let state = json!({
            "conversations": {
                "private:8808": {
                    "agentToken": "tok-dir-priv",
                    "bootstrapSent": true,
                    "wakeConfig": {
                        "mode": "active",
                        "infinite": true,
                        "confirmedAt": 1,
                        "triggers": { "atMention": true }
                    }
                },
                "group:420042": {
                    "agentToken": "tok-dir-grp",
                    "bootstrapSent": true,
                    "wakeConfig": {
                        "mode": "active",
                        "infinite": true,
                        "confirmedAt": 1,
                        "triggers": { "anyMessage": true, "atMention": true }
                    }
                }
            }
        });
        std::fs::write(root.join("data/social-v2.json"), state.to_string()).unwrap();

        let context = RuntimeContext::from_root(&root).unwrap();
        let journal = inbound::SharedJournal::new(inbound::Journal::open(&context).unwrap());
        let mut hub = Hub::new(&context, journal, vec!["private:8808".into(), "group:420042".into()]);
        hub.tick("bot", 9001).await.unwrap();
        assert!(hub.drivers.contains_key("private:8808"));
        assert!(hub.drivers.contains_key("group:420042"));

        let quota_lock = context
            .open_locked_file(RuntimeArea::Data, "locks/quota-backoff.lock")
            .unwrap();
        let owner_msg = json!({
            "post_type": "message",
            "message_type": "private",
            "user_id": 8808,
            "message_id": 72099,
            "message": [{"type": "text", "data": {"text": "在吗"}}]
        });
        let ev: crate::Event = serde_json::from_value(owner_msg.clone()).unwrap();
        let start = std::time::Instant::now();
        hub.handle(&ev, &owner_msg.to_string(), false, 9001, "bot", &HashMap::new())
            .await
            .unwrap();
        let elapsed = start.elapsed();

        let group_at_msg = json!({
            "post_type": "message",
            "message_type": "group",
            "group_id": 420042,
            "user_id": 1001,
            "message_id": 72100,
            "sender": { "nickname": "Alice" },
            "message": [
                {"type": "at", "data": {"qq": "9001"}},
                {"type": "text", "data": {"text": " ping"}}
            ]
        });
        let group_ev: crate::Event = serde_json::from_value(group_at_msg.clone()).unwrap();
        let group_start = std::time::Instant::now();
        hub.handle(
            &group_ev,
            &group_at_msg.to_string(),
            false,
            9001,
            "bot",
            &HashMap::new(),
        )
        .await
        .unwrap();
        let group_elapsed = group_start.elapsed();
        drop(quota_lock);
        ob_stop.store(true, Ordering::Release);
        let _ = std::net::TcpStream::connect(("127.0.0.1", ob_port));
        ob_srv.join().unwrap();

        assert!(
            elapsed < std::time::Duration::from_millis(1200),
            "directed ingress on existing driver unexpectedly waited on quota-backoff lock ({elapsed:?})"
        );
        assert!(
            group_elapsed < std::time::Duration::from_millis(1200),
            "group @mention under anyMessage unexpectedly waited on quota-backoff lock ({group_elapsed:?})"
        );
        assert!(
            hub.drivers["private:8808"]
                .sched
                .pending_wake_reason
                .as_deref()
                .is_some_and(crate::wake::is_directed_reason)
                || hub
                    .ready
                    .iter()
                    .any(|(k, r)| k == "private:8808" && crate::wake::is_directed_reason(r)),
            "expected directed wake to be pending or ready (pending={:?}, ready={:?})",
            hub.drivers["private:8808"].sched.pending_wake_reason,
            hub.ready
        );
        assert!(
            hub.drivers["group:420042"]
                .sched
                .pending_wake_reason
                .as_deref()
                .is_some_and(crate::wake::is_directed_reason)
                || hub
                    .ready
                    .iter()
                    .any(|(k, r)| k == "group:420042" && crate::wake::is_directed_reason(r)),
            "expected group @mention under anyMessage to promote to directed wake without quota wait (pending={:?}, ready={:?})",
            hub.drivers["group:420042"].sched.pending_wake_reason,
            hub.ready
        );
        assert!(
            hub.awaiting
                .get("private:8808")
                .is_some_and(|keys| !keys.is_empty()),
            "directed ingress must queue awaiting inbound key"
        );
        assert!(
            hub.awaiting
                .get("group:420042")
                .is_some_and(|keys| !keys.is_empty()),
            "group @mention must queue awaiting inbound key"
        );

        drop(hub);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn invalidate_key_and_drop_everything_preserve_decision_state_on_mark_handled_failure() {
        let root = crate::install_root::development_root(
            std::env::temp_dir().join(format!("her-583-inv-drop-{}", crate::turn_ledger::mint_id(""))),
        );
        for dir in ["config", "data/logs", "resources"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let cfg = json!({
            "ownerQQ": 8808,
            "consoleToken": "synthetic-583-inv-token",
            "allow": { "groups": [420042], "private": [8808] },
            "harness": {
                "routes": [{ "id": "fast", "model": "openai/gpt-4o-mini" }],
                "decision": { "route": "fast", "timeoutMs": 3000 }
            }
        });
        std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
        std::fs::write(root.join("config/harness-api-key"), "synthetic-key-583").unwrap();
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            r#"{"model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#,
        )
        .unwrap();
        let state = json!({
            "conversations": {
                "group:420042": {
                    "agentToken": "tok-inv-42",
                    "bootstrapSent": true,
                    "wakeConfig": {
                        "mode": "diving",
                        "infinite": true,
                        "confirmedAt": 1,
                        "triggers": { "atMention": true }
                    }
                }
            }
        });
        std::fs::write(root.join("data/social-v2.json"), state.to_string()).unwrap();

        let context = RuntimeContext::from_root(&root).unwrap();
        let journal = inbound::SharedJournal::new(inbound::Journal::open(&context).unwrap());
        let mut hub = Hub::new(&context, journal, vec!["group:420042".into()]);
        let now = crate::now_ms() as i64;
        hub.tick("bot", 9001).await.unwrap();

        let k1 = "ev-inv-fail-1".to_string();
        hub.journal
            .record_received(k1.clone(), "group:420042".into(), "{}".into(), now)
            .await
            .unwrap();
        hub.decision_pending
            .insert("group:420042".into(), vec![k1.clone()]);
        hub.decision_outcomes
            .push_back(crate::harness::decision::ChatterOutcome {
                canonical_scope: "group:420042".into(),
                inbound_key: k1.clone(),
                seq: 1,
                expected_generation: 1,
                route_id: "fast".into(),
                wake: false,
                superseded: false,
            });
        hub.journal.fail_next_mark_handled(1);
        let err = hub
            .invalidate_key("group:420042", now)
            .await
            .unwrap_err();
        assert!(err.contains("injected mark_handled failure"));
        assert_eq!(
            hub.decision_pending.get("group:420042"),
            Some(&vec![k1.clone()]),
            "invalidate_key must preserve decision_pending on mark_handled failure"
        );
        assert_eq!(
            hub.decision_outcomes.len(),
            1,
            "invalidate_key must preserve decision_outcomes on mark_handled failure"
        );

        hub.invalidate_key("group:420042", now).await.unwrap();
        assert!(hub.decision_pending.is_empty());
        assert!(hub.decision_outcomes.is_empty());

        let k2 = "ev-drop-fail-2".to_string();
        hub.journal
            .record_received(k2.clone(), "group:420042".into(), "{}".into(), now)
            .await
            .unwrap();
        hub.decision_pending
            .insert("group:420042".into(), vec![k2.clone()]);
        hub.decision_outcomes
            .push_back(crate::harness::decision::ChatterOutcome {
                canonical_scope: "group:420042".into(),
                inbound_key: k2.clone(),
                seq: 2,
                expected_generation: 1,
                route_id: "fast".into(),
                wake: true,
                superseded: false,
            });
        hub.journal.fail_next_mark_handled(1);
        let err = hub.drop_everything(now).await.unwrap_err();
        assert!(err.contains("injected mark_handled failure"));
        assert_eq!(
            hub.decision_pending.get("group:420042"),
            Some(&vec![k2.clone()]),
            "drop_everything must preserve decision_pending on mark_handled failure"
        );
        assert_eq!(
            hub.decision_outcomes.len(),
            1,
            "drop_everything must preserve decision_outcomes on mark_handled failure"
        );

        hub.drop_everything(now).await.unwrap();
        assert!(hub.decision_pending.is_empty());
        assert!(hub.decision_outcomes.is_empty());
        let replayable = hub.journal.replayable_with_seq().await.unwrap();
        assert!(!replayable.iter().any(|(_, rec)| rec.event_key == k1 || rec.event_key == k2));

        drop(hub);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn check2_affinity_excludes_post_read_messages_evicted_from_30_item_unread() {
        use std::sync::Arc;
        use tokio::io::AsyncWriteExt;

        let root = crate::install_root::development_root(
            std::env::temp_dir().join(format!("her-583-evict30-{}", crate::turn_ledger::mint_id(""))),
        );
        for dir in ["config", "data/logs", "resources"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let cfg = json!({
            "ownerQQ": 8808,
            "consoleToken": "synthetic-583-evict-token",
            "allow": { "groups": [420042], "private": [8808] },
            "harness": {
                "routes": [{ "id": "fast", "model": "openai/gpt-4o-mini" }],
                "decision": { "route": "fast", "timeoutMs": 3000 }
            }
        });
        std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
        std::fs::write(root.join("config/harness-api-key"), "synthetic-key-583").unwrap();
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            format!(r#"{{"model":"http://127.0.0.1:{port}","onebot":"http://127.0.0.1:1"}}"#),
        )
        .unwrap();
        let unread_30: Vec<Value> = (3..=32)
            .map(|seq| {
                json!({
                    "seq": seq,
                    "userId": "3003",
                    "sender": "Carol",
                    "text": format!("unread msg {seq}"),
                    "isSelf": false,
                    "time": 200 + seq
                })
            })
            .collect();
        let state = json!({
            "conversations": {
                "group:420042": {
                    "agentToken": "tok-evict-42",
                    "bootstrapSent": true,
                    "lastReadThroughSeq": 1,
                    "recentMessages": [
                        { "seq": 1, "userId": "1001", "sender": "Alice", "text": "alice covered msg", "isSelf": false, "time": 100 },
                        { "isSelf": true, "text": "reply to alice", "time": 150 },
                        { "seq": 2, "userId": "2002", "sender": "Bob", "text": "bob evicted post-read arrival", "isSelf": false, "time": 200 }
                    ],
                    "unread": unread_30,
                    "wakeConfig": {
                        "mode": "diving",
                        "infinite": true,
                        "confirmedAt": 1,
                        "confirmedBy": "mark_read",
                        "triggers": { "atMention": true }
                    }
                }
            }
        });
        std::fs::write(root.join("data/social-v2.json"), state.to_string()).unwrap();

        let captured = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let captured_srv = captured.clone();
        let srv = tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let req = read_mock_http_request(&mut s).await;
                captured_srv.lock().unwrap().push(req);
                let body = json!({
                    "id": "dec-evict-30",
                    "object": "chat.completion",
                    "model": "openai/gpt-4o-mini",
                    "choices": [{
                        "index": 0,
                        "message": { "role": "assistant", "content": r#"{"delta":3,"reason":"ok"}"# },
                        "finish_reason": "stop"
                    }],
                    "usage": { "prompt_tokens": 8, "completion_tokens": 3, "total_tokens": 11 }
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });

        let context = RuntimeContext::from_root(&root).unwrap();
        let mem = crate::memory::open_store(&context, &cfg).unwrap();
        let _ = mem.current_admission_generation("group:420042").unwrap();
        drop(mem);

        let journal = inbound::SharedJournal::new(inbound::Journal::open(&context).unwrap());
        let mut hub = Hub::new(&context, journal, vec!["group:420042".into()]);
        hub.tick("bot", 9001).await.unwrap();

        let conv42 = state["conversations"]["group:420042"].clone();
        let now = crate::now_ms() as i64;
        hub.drivers.get_mut("group:420042").unwrap().sched.turn_started_at = Some(now - 500);
        hub.drivers.get_mut("group:420042").unwrap().sched.prompt_running = true;
        let mut outcome = turn_engine::TurnOutcome::test_ok(1);
        outcome.turn_id = Some("turn-evict-30".into());
        hub.active.insert(
            "group:420042".into(),
            Active {
                task: tokio::spawn(async move { outcome }),
                inbound: vec![],
                reason: "atMention".into(),
                previous: conv42,
                at: now - 500,
                token: "tok-evict-42".into(),
                mode_stamp: hub.mode_stamp.clone(),
                control: turn_engine::TurnControl::default_harness(),
            },
        );
        while !hub.active["group:420042"].task.is_finished() {
            tokio::task::yield_now().await;
        }
        hub.tick("bot", 9001).await.unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            crate::harness::decision::default_gate().wait_affinity_idle(),
        )
        .await
        .unwrap();

        let store = crate::memory::open_store(&context, &cfg).unwrap();
        assert_eq!(store.for_reader("group:420042").affinity_for_person("1001").unwrap().score, 53);
        assert_eq!(store.for_reader("group:420042").affinity_for_person("2002").unwrap().score, 50);
        assert_eq!(store.for_reader("group:420042").affinity_for_person("2002").unwrap().version, 0);
        assert_eq!(store.for_reader("group:420042").affinity_for_person("3003").unwrap().version, 0);
        drop(store);

        let reqs = captured.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        let req_text = reqs[0].to_string();
        assert!(req_text.contains("alice covered msg"));
        assert!(!req_text.contains("bob evicted post-read arrival"));

        srv.abort();
        drop(hub);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn decision_check1_masks_wrapped_session_token_crossing_200_unit_preview() {
        use std::sync::Arc;
        use tokio::io::AsyncWriteExt;

        let root = crate::install_root::development_root(
            std::env::temp_dir().join(format!("her-583-c1-wrap-{}", crate::turn_ledger::mint_id(""))),
        );
        for dir in ["config", "data/logs", "resources"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let cfg = json!({
            "ownerQQ": 8808,
            "consoleToken": "synthetic-583-wrap-token",
            "allow": { "groups": [420042], "private": [8808] },
            "harness": {
                "routes": [{ "id": "fast", "model": "openai/gpt-4o-mini" }],
                "decision": { "route": "fast", "timeoutMs": 3000 }
            }
        });
        std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
        std::fs::write(root.join("config/harness-api-key"), "synthetic-key-583").unwrap();
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            format!(r#"{{"model":"http://127.0.0.1:{port}","onebot":"http://127.0.0.1:1"}}"#),
        )
        .unwrap();
        let session_probe = "wrap-aaa-1111";
        let state = json!({
            "conversations": {
                "group:420042": {
                    "agentToken": session_probe,
                    "bootstrapSent": true,
                    "recentMessages": [],
                    "wakeConfig": {
                        "mode": "diving",
                        "infinite": true,
                        "confirmedAt": 1,
                        "triggers": { "atMention": true }
                    }
                }
            }
        });
        std::fs::write(root.join("data/social-v2.json"), state.to_string()).unwrap();

        let captured = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let captured_srv = captured.clone();
        let srv = tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let req = read_mock_http_request(&mut s).await;
                captured_srv.lock().unwrap().push(req);
                let body = json!({
                    "id": "dec-c1-wrap",
                    "object": "chat.completion",
                    "model": "openai/gpt-4o-mini",
                    "choices": [{
                        "index": 0,
                        "message": { "role": "assistant", "content": r#"{"wake":false}"# },
                        "finish_reason": "stop"
                    }],
                    "usage": { "prompt_tokens": 8, "completion_tokens": 3, "total_tokens": 11 }
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });

        let context = RuntimeContext::from_root(&root).unwrap();
        let mem = crate::memory::open_store(&context, &cfg).unwrap();
        let _ = mem.current_admission_generation("group:420042").unwrap();
        drop(mem);

        let journal = inbound::SharedJournal::new(inbound::Journal::open(&context).unwrap());
        let mut hub = Hub::new(&context, journal, vec!["group:420042".into()]);
        hub.tick("bot", 9001).await.unwrap();

        let padded_msg = format!("{} {session_probe} tailword", "a".repeat(192));
        let msg1 = json!({
            "post_type": "message",
            "message_type": "group",
            "group_id": 420042,
            "user_id": 1001,
            "message_id": 73001,
            "sender": { "nickname": "Alice" },
            "message": [{"type": "text", "data": {"text": padded_msg}}]
        });
        let ev1: crate::Event = serde_json::from_value(msg1.clone()).unwrap();
        hub.handle(&ev1, &msg1.to_string(), false, 9001, "bot", &HashMap::new())
            .await
            .unwrap();

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while captured.lock().unwrap().is_empty() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(captured.lock().unwrap().len(), 1);
        hub.drain_decision_outcomes(&cfg, crate::now_ms() as i64)
            .await
            .unwrap();

        let msg2 = json!({
            "post_type": "message",
            "message_type": "group",
            "group_id": 420042,
            "user_id": 1002,
            "message_id": 73002,
            "sender": { "nickname": "Bob" },
            "message": [{"type": "text", "data": {"text": "any update?"}}]
        });
        let ev2: crate::Event = serde_json::from_value(msg2.clone()).unwrap();
        hub.handle(&ev2, &msg2.to_string(), false, 9001, "bot", &HashMap::new())
            .await
            .unwrap();

        let deadline2 = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while captured.lock().unwrap().len() < 2 && tokio::time::Instant::now() < deadline2 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let reqs = captured.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        let first_req = reqs[0].to_string();
        let second_req = reqs[1].to_string();
        assert!(first_req.contains("***"), "first req should mask session_probe: {first_req}");
        assert!(!first_req.contains(session_probe) && !first_req.contains("wrap-aaa"));
        assert!(
            second_req.contains("***") && second_req.contains("tailword"),
            "context snippet must read fullText and mask split token across preview boundary: {second_req}"
        );
        assert!(
            !second_req.contains(session_probe) && !second_req.contains("wrap-aaa"),
            "split preview prefix/token leaked into context snippet: {second_req}"
        );

        srv.abort();
        drop(hub);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn decision_check1_omits_truncated_history_at_200_unit_full_text_cap() {
        use std::sync::Arc;
        use tokio::io::AsyncWriteExt;

        let root = crate::install_root::development_root(
            std::env::temp_dir().join(format!("her-583-c1-200cap-{}", crate::turn_ledger::mint_id(""))),
        );
        for dir in ["config", "data/logs", "resources"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let cfg = json!({
            "ownerQQ": 8808,
            "consoleToken": "synthetic-583-200cap-token",
            "allow": { "groups": [420042], "private": [8808] },
            "socialV2": { "context": { "fullTextMaxChars": 200 } },
            "harness": {
                "routes": [{ "id": "fast", "model": "openai/gpt-4o-mini" }],
                "decision": { "route": "fast", "timeoutMs": 3000 }
            }
        });
        std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
        std::fs::write(root.join("config/harness-api-key"), "synthetic-key-583").unwrap();
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            format!(r#"{{"model":"http://127.0.0.1:{port}","onebot":"http://127.0.0.1:1"}}"#),
        )
        .unwrap();
        let session_probe = "wrap-aaa-1111";
        let state = json!({
            "conversations": {
                "group:420042": {
                    "agentToken": session_probe,
                    "bootstrapSent": true,
                    "recentMessages": [],
                    "wakeConfig": {
                        "mode": "diving",
                        "infinite": true,
                        "confirmedAt": 1,
                        "triggers": { "atMention": true }
                    }
                }
            }
        });
        std::fs::write(root.join("data/social-v2.json"), state.to_string()).unwrap();

        let captured = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let captured_srv = captured.clone();
        let srv = tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let req = read_mock_http_request(&mut s).await;
                captured_srv.lock().unwrap().push(req);
                let body = json!({
                    "id": "dec-c1-200cap",
                    "object": "chat.completion",
                    "model": "openai/gpt-4o-mini",
                    "choices": [{
                        "index": 0,
                        "message": { "role": "assistant", "content": r#"{"wake":false}"# },
                        "finish_reason": "stop"
                    }],
                    "usage": { "prompt_tokens": 8, "completion_tokens": 3, "total_tokens": 11 }
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });

        let context = RuntimeContext::from_root(&root).unwrap();
        let mem = crate::memory::open_store(&context, &cfg).unwrap();
        let _ = mem.current_admission_generation("group:420042").unwrap();
        drop(mem);

        let journal = inbound::SharedJournal::new(inbound::Journal::open(&context).unwrap());
        let mut hub = Hub::new(&context, journal, vec!["group:420042".into()]);
        hub.tick("bot", 9001).await.unwrap();

        let padded_msg = format!("{} {session_probe} tailword", "a".repeat(192));
        let msg1 = json!({
            "post_type": "message",
            "message_type": "group",
            "group_id": 420042,
            "user_id": 1001,
            "message_id": 73101,
            "sender": { "nickname": "Alice" },
            "message": [{"type": "text", "data": {"text": padded_msg}}]
        });
        let ev1: crate::Event = serde_json::from_value(msg1.clone()).unwrap();
        hub.handle(&ev1, &msg1.to_string(), false, 9001, "bot", &HashMap::new())
            .await
            .unwrap();

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while captured.lock().unwrap().is_empty() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(captured.lock().unwrap().len(), 1);
        hub.drain_decision_outcomes(&cfg, crate::now_ms() as i64)
            .await
            .unwrap();

        let msg2 = json!({
            "post_type": "message",
            "message_type": "group",
            "group_id": 420042,
            "user_id": 1002,
            "message_id": 73102,
            "sender": { "nickname": "Bob" },
            "message": [{"type": "text", "data": {"text": "any update?"}}]
        });
        let ev2: crate::Event = serde_json::from_value(msg2.clone()).unwrap();
        hub.handle(&ev2, &msg2.to_string(), false, 9001, "bot", &HashMap::new())
            .await
            .unwrap();

        let deadline2 = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while captured.lock().unwrap().len() < 2 && tokio::time::Instant::now() < deadline2 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let reqs = captured.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        let first_req = reqs[0].to_string();
        let second_req = reqs[1].to_string();
        assert!(first_req.contains("***"), "first req should mask session_probe: {first_req}");
        assert!(!first_req.contains(session_probe) && !first_req.contains("wrap-aaa"));
        assert!(
            !second_req.contains(session_probe)
                && !second_req.contains("wrap-aaa")
                && !second_req.contains("tailword"),
            "truncated history item at 200-unit cap must be omitted from decision context: {second_req}"
        );

        srv.abort();
        drop(hub);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn adopt_mode_retries_drop_everything_after_mark_handled_failure() {
        let root = crate::install_root::development_root(
            std::env::temp_dir().join(format!("her-583-adopt-retry-{}", crate::turn_ledger::mint_id(""))),
        );
        for dir in ["config", "data/logs", "resources"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let cfg = json!({
            "ownerQQ": 8808,
            "consoleToken": "synthetic-583-adopt-token",
            "allow": { "groups": [420042], "private": [8808] },
            "harness": {
                "routes": [{ "id": "fast", "model": "openai/gpt-4o-mini" }],
                "decision": { "route": "fast", "timeoutMs": 3000 }
            }
        });
        std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
        std::fs::write(root.join("config/harness-api-key"), "synthetic-key-583").unwrap();
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            r#"{"model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#,
        )
        .unwrap();
        let state = json!({
            "resetEpoch": 1,
            "conversations": {
                "group:420042": {
                    "agentToken": "tok-adopt-42",
                    "bootstrapSent": true,
                    "wakeConfig": {
                        "mode": "diving",
                        "infinite": true,
                        "confirmedAt": 1,
                        "triggers": { "atMention": true }
                    }
                }
            }
        });
        std::fs::write(root.join("data/social-v2.json"), state.to_string()).unwrap();

        let context = RuntimeContext::from_root(&root).unwrap();
        let journal = inbound::SharedJournal::new(inbound::Journal::open(&context).unwrap());
        let mut hub = Hub::new(&context, journal, vec!["group:420042".into()]);
        let now = crate::now_ms() as i64;
        hub.adopt_mode(&cfg, now).await.unwrap();
        let initial_reset_stamp = hub.reset_stamp.clone();
        let initial_mode_stamp = hub.mode_stamp.clone();

        // 1. Trigger resetEpoch bump with a failing mark_handled.
        let k_reset = "ev-adopt-reset-1".to_string();
        hub.journal
            .record_received(k_reset.clone(), "group:420042".into(), "{}".into(), now)
            .await
            .unwrap();
        hub.decision_pending
            .insert("group:420042".into(), vec![k_reset.clone()]);
        hub.decision_outcomes
            .push_back(crate::harness::decision::ChatterOutcome {
                canonical_scope: "group:420042".into(),
                inbound_key: k_reset.clone(),
                seq: 1,
                expected_generation: 1,
                route_id: "fast".into(),
                wake: false,
                superseded: false,
            });
        let mut reset_state = state.clone();
        reset_state["resetEpoch"] = json!(2);
        std::fs::write(root.join("data/social-v2.json"), reset_state.to_string()).unwrap();
        hub.journal.fail_next_mark_handled(1);
        let err = hub.adopt_mode(&cfg, now).await.unwrap_err();
        assert!(err.contains("injected mark_handled failure"));
        assert_eq!(
            hub.reset_stamp, initial_reset_stamp,
            "failed adopt_mode must not advance reset_stamp"
        );
        assert_eq!(hub.decision_pending.get("group:420042"), Some(&vec![k_reset.clone()]));
        assert_eq!(hub.decision_outcomes.len(), 1);

        // Second adopt_mode retries drop_everything, clears state, and advances reset_stamp.
        hub.adopt_mode(&cfg, now).await.unwrap();
        assert_eq!(hub.reset_stamp, json!(2));
        assert!(hub.decision_pending.is_empty());
        assert!(hub.decision_outcomes.is_empty());

        // 2. Trigger mode.json change with a failing mark_handled.
        let k_mode = "ev-adopt-mode-2".to_string();
        hub.journal
            .record_received(k_mode.clone(), "group:420042".into(), "{}".into(), now)
            .await
            .unwrap();
        hub.decision_pending
            .insert("group:420042".into(), vec![k_mode.clone()]);
        hub.decision_outcomes
            .push_back(crate::harness::decision::ChatterOutcome {
                canonical_scope: "group:420042".into(),
                inbound_key: k_mode.clone(),
                seq: 2,
                expected_generation: 1,
                route_id: "fast".into(),
                wake: true,
                superseded: false,
            });
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"chat"}"#).unwrap();
        hub.journal.fail_next_mark_handled(1);
        let err = hub.adopt_mode(&cfg, now).await.unwrap_err();
        assert!(err.contains("injected mark_handled failure"));
        assert_eq!(
            hub.mode_stamp, initial_mode_stamp,
            "failed adopt_mode must not advance mode_stamp"
        );
        assert_eq!(hub.decision_pending.get("group:420042"), Some(&vec![k_mode.clone()]));
        assert_eq!(hub.decision_outcomes.len(), 1);

        // Second adopt_mode retries drop_everything, clears state, and advances mode_stamp.
        hub.adopt_mode(&cfg, now).await.unwrap();
        assert_eq!(hub.mode_stamp.as_ref().unwrap().mode, crate::config::Mode::ChatOnly);
        assert!(hub.decision_pending.is_empty());
        assert!(hub.decision_outcomes.is_empty());
        let replayable = hub.journal.replayable_with_seq().await.unwrap();
        assert!(!replayable.iter().any(|(_, rec)| rec.event_key == k_reset || rec.event_key == k_mode));

        drop(hub);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn hub_tick_never_holds_restore_writers_lock_across_active_neediness() {
        let root = crate::install_root::development_root(
            std::env::temp_dir().join(format!("her-583-lock-ord-{}", crate::turn_ledger::mint_id(""))),
        );
        for dir in ["config", "data/logs", "resources"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let cfg = json!({
            "ownerQQ": 8808,
            "consoleToken": "synthetic-583-lock-token",
            "allow": { "groups": [420042, 420043], "private": [8808] },
            "harness": {
                "routes": [{ "id": "fast", "model": "openai/gpt-4o-mini" }],
                "decision": { "route": "fast", "timeoutMs": 3000 }
            }
        });
        std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
        std::fs::write(root.join("config/harness-api-key"), "synthetic-key-583").unwrap();
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            r#"{"model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#,
        )
        .unwrap();
        let state = json!({
            "conversations": {
                "group:420042": {
                    "agentToken": "tok-lo-42",
                    "bootstrapSent": true,
                    "recentMessages": [{ "userId": "1001", "sender": "Alice", "text": "hi", "isSelf": false, "time": 100 }],
                    "wakeConfig": {
                        "mode": "diving",
                        "infinite": true,
                        "confirmedAt": 1,
                        "triggers": { "atMention": true }
                    }
                },
                "group:420043": {
                    "agentToken": "tok-lo-43",
                    "bootstrapSent": true,
                    "recentMessages": [{ "userId": "1001", "sender": "Alice", "text": "hi2", "isSelf": false, "time": 100 }],
                    "wakeConfig": {
                        "mode": "diving",
                        "infinite": true,
                        "confirmedAt": 1,
                        "triggers": { "atMention": true }
                    }
                }
            }
        });
        std::fs::write(root.join("data/social-v2.json"), state.to_string()).unwrap();

        let context = RuntimeContext::from_root(&root).unwrap();
        let mem = crate::memory::open_store(&context, &cfg).unwrap();
        mem.admin()
            .mutate_affinity("1001", "group:420042", her_memory::AffinityAdminAction::Set(77), None)
            .unwrap()
            .unwrap();
        mem.admin()
            .mutate_affinity("1001", "group:420043", her_memory::AffinityAdminAction::Set(88), None)
            .unwrap()
            .unwrap();
        drop(mem);

        let journal = inbound::SharedJournal::new(inbound::Journal::open(&context).unwrap());
        let mut hub = Hub::new(&context, journal, vec!["group:420042".into(), "group:420043".into()]);
        hub.assert_no_restore_gate_on_neediness = true;
        // First tick creates drivers; second tick refreshes existing drivers across multiple groups.
        hub.tick("bot", 9001).await.unwrap();
        hub.tick("bot", 9001).await.unwrap();
        assert_eq!(hub.drivers["group:420042"].sched.cfg.group_affinity_score, 77);
        assert_eq!(hub.drivers["group:420043"].sched.cfg.group_affinity_score, 88);

        drop(hub);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn wave_c_stt_settles_stale_admission_after_same_mode_reset() {
        let (root, mut hub) = queued_hub("wave-c-stt-stale-adm").await;
        let key = "group:420042";
        hub.ready.clear();
        let cfg = hub.context.load_config().unwrap();
        let adm = social_state::capture_admission(&hub.context, key).unwrap();
        let inbound_key = format!("{key}|message:55001");
        hub.journal
            .record_received_with_admission(
                inbound_key.clone(),
                key.to_string(),
                "{}".to_string(),
                1000,
                Some(adm.clone()),
            )
            .await
            .unwrap();

        let ev = crate::Event {
            post_type: "message".into(),
            message_type: "group".into(),
            group_id: Some(420042),
            user_id: Some(1001),
            admission_key: Some(inbound_key.clone()),
            admission: Some(adm),
            ..Default::default()
        };

        let token = hub.tokens.get(key).cloned().unwrap_or_default();
        let mut item = InboundContext {
            key: key.to_string(),
            seq: 1,
            inbound_key: inbound_key.clone(),
            ev,
            nick: "bot".into(),
            cards: HashMap::new(),
            plain: "[语音]".into(),
            body: "[语音]".into(),
            quote_self: false,
            at_self: false,
            sender: "1001".into(),
            owner_label: String::new(),
            is_owner: false,
            owner_qq: String::new(),
            neutral: false,
            replayed: false,
        };

        // Same-mode session reset advances reset_count without changing ModeStamp or social token if external.
        crate::turn_ledger::record_reset_why(&hub.context, key, "manual-reset").unwrap();

        let settled = hub
            .settle_stt_item(&cfg, &mut item, &token, None, Some("转写文本"), 2000)
            .await
            .unwrap();
        assert!(settled);
        assert_eq!(
            hub.journal
                .run(move |j| j.stage_of(&inbound_key))
                .await
                .unwrap()
                .as_deref(),
            Some("handled"),
            "same-mode reset during STT must settle stale event to handled"
        );
        assert!(hub.ready.is_empty(), "stale STT event must not wake");
        drop(hub);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn drain_stt_preserves_deferred_and_remaining_items_in_order() {
        let (root, mut hub) = queued_hub("s4-stt-defer-fifo").await;
        let key = "group:420042";
        hub.ready.clear();
        hub.awaiting.clear();
        let cfg = hub.context.load_config().unwrap();
        let adm = social_state::capture_admission(&hub.context, key).unwrap();
        let token = hub.tokens.get(key).cloned().unwrap_or_default();
        for (seq, k_id) in [(1_i64, "group:420042|message:61001"), (2_i64, "group:420042|message:61002")] {
            hub.journal
                .record_received_with_admission(k_id.to_string(), key.to_string(), "{}".into(), 1000 + seq, Some(adm.clone()))
                .await
                .unwrap();
            let ev = crate::Event {
                post_type: "message".into(),
                message_type: "group".into(),
                group_id: Some(420042),
                user_id: Some(1001),
                admission_key: Some(k_id.to_string()),
                admission: Some(adm.clone()),
                ..Default::default()
            };
            let item = InboundContext {
                key: key.to_string(),
                seq,
                inbound_key: k_id.to_string(),
                ev,
                nick: "bot".into(),
                cards: HashMap::new(),
                plain: "[语音]".into(),
                body: "[语音]".into(),
                quote_self: false,
                at_self: false,
                sender: "1001".into(),
                owner_label: String::new(),
                is_owner: false,
                owner_qq: String::new(),
                neutral: false,
                replayed: false,
            };
            hub.stt_deferred.push_back((item, token.clone(), None, Some(format!("t-{seq}"))));
        }
        // Corrupt mode.json temporarily to force AdmissionVerdict::Defer on the first item.
        std::fs::write(root.join("data/mode.json"), "{broken-mode").unwrap();
        hub.drain_stt(&cfg, 2000).await.unwrap();
        assert_eq!(hub.stt_deferred.len(), 2, "deferred first item must preserve second item in FIFO order");
        assert!(hub.has_stt_holds());

        std::fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        hub.drain_stt(&cfg, 2001).await.unwrap();
        assert!(hub.stt_deferred.is_empty(), "both STT items must settle once mode becomes readable");
        drop(hub);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn extraction_mimic_batch_requires_learning_permission_from_every_original() {
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            let model = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let (_root, mut hub, console) =
                harness_cap_fixture("mimic-learning", Some(model.local_addr().unwrap())).await;
            let key = HARNESS_CAP_KEY;
            let now = crate::turn_ledger::now_ms();
            let set_temporary = |value| {
                crate::settings::apply_conversation(
                    &hub.context, key, "conversation.temporary", &json!(value), "fixture", "console",
                )
                .unwrap();
            };
            set_temporary(true);
            let excluded = social_state::capture_admission(&hub.context, key).unwrap();
            assert_eq!(excluded.learning_revision, None);
            set_temporary(false);
            let allowed = social_state::capture_admission(&hub.context, key).unwrap();
            assert!(allowed.learning_revision.is_some());

            let mut keys = Vec::new();
            for (id, admission) in [(31, allowed), (32, excluded)] {
                let event = format!("{key}|message:{id}");
                hub.journal.record_received_with_admission(
                    event.clone(), key.into(), "{}".into(), now, Some(admission),
                ).await.unwrap();
                keys.push(event);
            }
            hub.awaiting.insert(key.into(), keys.clone());
            hub.ready.push((key.into(), "atMention".into()));
            hub.tick("bot", 9001).await.unwrap();
            assert_eq!(hub.active[key].inbound, keys);
            let _cancel = CancelHarnessCapFixture(hub.active[key].task.abort_handle());
            let (snapshot, _) = harness_cap_request(&console, "/api/socialV2/wake-snapshot").await;
            harness_cap_response(snapshot, "application/json", "null").await;
            let (wire, request) = harness_cap_request(&model, "/v1/chat/completions").await;
            let offers_write = request["tools"].as_array().unwrap().iter()
                .any(|tool| tool["function"]["name"] == "memory_write");
            let answer = json!({"id":"fixture-mimic-learning","object":"chat.completion.chunk","model":"fake-chat",
                "choices":[{"index":0,"delta":{"role":"assistant","content":"[SILENT]"},"finish_reason":null}]});
            let end = json!({"id":"fixture-mimic-learning","object":"chat.completion.chunk","model":"fake-chat",
                "choices":[{"index":0,"delta":{},"finish_reason":"stop"}]});
            let body = format!("data: {answer}\n\ndata: {end}\n\ndata: [DONE]\n\n");
            harness_cap_response(wire, "text/event-stream", &body).await;
            let outcome = hub.active.remove(key).unwrap().task.await.unwrap();
            assert!(outcome.is_completed(), "{outcome:?}");
            assert!(!offers_write, "an eligible original enabled writes for a mixed Mimic batch");
        }).await.expect("the Mimic batch must settle");
    }

    #[tokio::test]
    async fn retry_and_mode_read_error_preserve_persisted_admission() {
        let (root, mut hub) = queued_hub("s2-s3-adm-retry").await;
        let key = "group:420042";
        hub.ready.clear();
        hub.awaiting.clear();
        let adm = social_state::capture_admission(&hub.context, key).unwrap();
        let inbound_key = format!("{key}|message:62001");
        hub.journal
            .record_received_with_admission(
                inbound_key.clone(),
                key.to_string(),
                "{}".into(),
                1000,
                Some(adm),
            )
            .await
            .unwrap();
        // Drop in-memory admission map (as across restart/requeue) and advance reset_count.
        hub.inbound_admissions.clear();
        crate::turn_ledger::record_reset_why(&hub.context, key, "manual-reset").unwrap();
        hub.awaiting.insert(key.to_string(), vec![inbound_key.clone()]);
        hub.ready.push((key.to_string(), "atMention".into()));

        hub.tick("bot", 9001).await.unwrap();
        assert!(
            !hub.awaiting.contains_key(key) && !hub.active.contains_key(key),
            "reloaded admission from journal must reject reset-stale event before dispatch"
        );
        assert_eq!(
            hub.journal.run(move |j| j.stage_of(&inbound_key)).await.unwrap().as_deref(),
            Some("handled")
        );

        // S3/R3: collect_ended with deferred outcome under mode_res read error keeps awaiting + retries.
        let k2 = format!("{key}|message:62002");
        let adm2 = social_state::capture_admission(&hub.context, key).unwrap();
        hub.journal
            .record_received_with_admission(k2.clone(), key.to_string(), "{}".into(), 1005, Some(adm2.clone()))
            .await
            .unwrap();
        hub.journal.mark_processing(vec![k2.clone()], 1006).await.unwrap();
        hub.inbound_admissions.insert(k2.clone(), (1005, adm2));
        let token = hub.tokens.get(key).cloned().unwrap_or_default();
        let deferred_task = tokio::spawn(async {
            turn_engine::TurnOutcome {
                disposition: turn_engine::TurnDisposition::Failed {
                    attribution: turn_engine::FailureAttribution::AdmissionDeferred("transient mode read error".into()),
                    unsubmitted: true,
                    owner_interaction_closed: false,
                },
                adapter: "harness",
                turn_id: None,
                admitted_token: None,
                end_kind: None,
            }
        });
        while !deferred_task.is_finished() {
            tokio::task::yield_now().await;
        }
        hub.active.insert(
            key.to_string(),
            Active {
                task: deferred_task,
                inbound: vec![k2.clone()],
                reason: "atMention".into(),
                previous: json!({}),
                at: 1006,
                token,
                mode_stamp: hub.mode_stamp.clone(),
                control: turn_engine::TurnControl::default_harness(),
            },
        );
        let broken_mode_path = root.join("data/mode.json");
        hub.before_collect_ended_hook = Some(Box::new(move || {
            std::fs::write(broken_mode_path, "{broken-mode").unwrap();
        }));
        hub.tick("bot", 9001).await.unwrap();
        assert_eq!(hub.awaiting.get(key), Some(&vec![k2.clone()]));
        assert!(hub.inbound_admissions.contains_key(&k2));
        assert!(hub.retries.contains_key(key));
        assert_eq!(
            hub.journal.run(move |j| j.stage_of(&k2)).await.unwrap().as_deref(),
            Some("received")
        );
        drop(hub);
        let _ = std::fs::remove_dir_all(root);
    }

    mod ticket24_base { include!("reserved2_ticket24_base_tests.rs"); }
    mod ticket24 { include!("reserved2_ticket24_tests.rs"); }
}
