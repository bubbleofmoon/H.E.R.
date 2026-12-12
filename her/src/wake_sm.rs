//! Consolidated `reserved2` wake, engagement, turn-budget, closeout, and driver-sync state
//! machine behind the `WakeStateStore` persistence seam.

use crate::console_auth::credential_eq;
use crate::conversation_state::{
    Conversation, ConversationState, PendingWakeRollback, WakeConfigRecord,
};
use crate::runtime::RuntimeContext;
use crate::session;
use crate::social_state::{self, SocialError};
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub(crate) const WAKE_ACCESS_REFUSED: &str = "wake refused by current access settings";
pub(crate) const WAKE_SUSPENDED: &str = "wake suspended by current settings";
pub(crate) const WAKE_TIMEOUT_STALE: &str = "queued timeout deadline invalidated";
pub(crate) const WAKE_PROACTIVE_SKIPPED: &str = "proactive reach-out skipped without eligible group target";

/// Selected recipient for a proactive reach-out in a conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReachOutTarget {
    /// Stable identifier persisted in `lastReachOutTarget` (QQ userId when known, else display name).
    pub match_id: String,
    /// Human-readable label rendered in the proactive wake tail.
    pub display: String,
}

/// Select a specific recently active or known member for a `proactiveCheck` wake.
/// Groups prefer v5 impression-card holders (visible under `MemoryStore::for_reader(key)`) when
/// available (`select_reach_out_target_with_cards`), else select the most recent non-bot speaker from
/// `recentMessages`/`unread`, falling back to `memberImpressions`; empty groups return `None`.
pub(crate) fn select_reach_out_target(conv: &Conversation, key: &str) -> Option<ReachOutTarget> {
    select_reach_out_target_with_cards(conv, key, &[])
}

pub(crate) fn select_reach_out_target_with_cards(
    conv: &Conversation,
    key: &str,
    visible_cards: &[her_memory::VisibleCard],
) -> Option<ReachOutTarget> {
    select_reach_out_target_with_cards_and_affinity(
        conv,
        key,
        visible_cards,
        &std::collections::HashMap::new(),
    )
}

fn affinity_for_candidate(
    affinities: &std::collections::HashMap<String, i32>,
    user_id: &str,
    sender: &str,
) -> i32 {
    if !user_id.is_empty() {
        if let Some(&score) = affinities.get(user_id) {
            return score;
        }
    }
    if !sender.is_empty() {
        if let Some(&score) = affinities.get(sender) {
            return score;
        }
    }
    her_memory::DEFAULT_AFFINITY_SCORE
}

pub(crate) fn select_reach_out_target_with_cards_and_affinity(
    conv: &Conversation,
    key: &str,
    visible_cards: &[her_memory::VisibleCard],
    affinities: &std::collections::HashMap<String, i32>,
) -> Option<ReachOutTarget> {
    if !key.starts_with("group:") {
        return key
            .strip_prefix("private:")
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(|id| ReachOutTarget {
                match_id: id.to_string(),
                display: id.to_string(),
            });
    }
    let recent = conv
        .field("recentMessages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(crate::conversation_state::UnreadMessage::from_value);
    let unread = conv.unread().iter().cloned();
    let mut speakers: Vec<(i64, usize, String, String)> = Vec::new();
    for (idx, msg) in recent.chain(unread).enumerate() {
        if msg.is_self() {
            continue;
        }
        let user_id = msg.user_id_scalar().unwrap_or_default().trim().to_string();
        let sender = msg.sender().unwrap_or("").trim().to_string();
        let sender = if sender == "私聊" { String::new() } else { sender };
        if user_id.is_empty() && sender.is_empty() {
            continue;
        }
        let time = msg.time().unwrap_or(0);
        speakers.push((time, idx, user_id, sender));
    }

    if !visible_cards.is_empty() {
        let mut best_card_speaker: Option<(i32, i64, usize, String, String)> = None;
        for (time, idx, user_id, sender) in &speakers {
            let has_card = visible_cards.iter().any(|vc| {
                (!user_id.is_empty() && vc.card.person_id == *user_id)
                    || (!sender.is_empty() && vc.card.person_id == *sender)
            });
            if !has_card {
                continue;
            }
            let aff = affinity_for_candidate(affinities, user_id, sender);
            let replace = match &best_card_speaker {
                None => true,
                Some((best_aff, best_t, best_idx, _, _)) => {
                    (aff, *time, *idx) > (*best_aff, *best_t, *best_idx)
                }
            };
            if replace {
                best_card_speaker = Some((aff, *time, *idx, user_id.clone(), sender.clone()));
            }
        }
        if let Some((_, _, _, user_id, sender)) = best_card_speaker {
            let match_id = if !user_id.is_empty() {
                user_id.clone()
            } else {
                sender.clone()
            };
            let display = match (sender.is_empty(), user_id.is_empty()) {
                (false, false) if sender != user_id => format!("{sender}（QQ {user_id}）"),
                (false, _) => sender,
                (true, false) => format!("QQ {user_id}"),
                (true, true) => unreachable!(),
            };
            return Some(ReachOutTarget { match_id, display });
        }
        let best_top_card = visible_cards
            .iter()
            .enumerate()
            .filter_map(|(idx, vc)| {
                let pid = vc.card.person_id.trim();
                if pid.is_empty() {
                    return None;
                }
                let aff = affinities
                    .get(pid)
                    .copied()
                    .unwrap_or(her_memory::DEFAULT_AFFINITY_SCORE);
                Some((aff, std::cmp::Reverse(idx), pid))
            })
            .max_by_key(|(aff, rev_idx, _)| (*aff, *rev_idx));
        if let Some((_, _, pid)) = best_top_card {
            let matched_name = speakers
                .iter()
                .rev()
                .find(|(_, _, uid, sender)| uid == pid || sender == pid)
                .and_then(|(_, _, _, sender)| (!sender.is_empty()).then(|| sender.clone()));
            let display = match matched_name {
                Some(name) if name != pid => format!("{name}（QQ {pid}）"),
                Some(name) => name,
                None if pid.bytes().all(|b| b.is_ascii_digit()) => format!("QQ {pid}"),
                None => pid.to_string(),
            };
            return Some(ReachOutTarget {
                match_id: pid.to_string(),
                display,
            });
        }
    }

    let mut best_msg: Option<(i32, i64, usize, String, String)> = None;
    for (time, idx, user_id, sender) in speakers {
        let aff = affinity_for_candidate(affinities, &user_id, &sender);
        let replace = match &best_msg {
            None => true,
            Some((best_aff, best_t, best_idx, _, _)) => {
                (aff, time, idx) > (*best_aff, *best_t, *best_idx)
            }
        };
        if replace {
            best_msg = Some((aff, time, idx, user_id, sender));
        }
    }
    if let Some((_, _, _, user_id, sender)) = best_msg {
        let match_id = if !user_id.is_empty() {
            user_id.clone()
        } else {
            sender.clone()
        };
        let display = match (sender.is_empty(), user_id.is_empty()) {
            (false, false) if sender != user_id => format!("{sender}（QQ {user_id}）"),
            (false, _) => sender,
            (true, false) => format!("QQ {user_id}"),
            (true, true) => unreachable!(),
        };
        return Some(ReachOutTarget { match_id, display });
    }
    conv.impressions()
        .iter()
        .filter(|(name, _)| !name.trim().is_empty())
        .max_by(|a, b| {
            let aff_a = affinities
                .get(a.0.as_str())
                .copied()
                .unwrap_or(her_memory::DEFAULT_AFFINITY_SCORE);
            let aff_b = affinities
                .get(b.0.as_str())
                .copied()
                .unwrap_or(her_memory::DEFAULT_AFFINITY_SCORE);
            let ta = a.1.last_seen_at.unwrap_or(0);
            let tb = b.1.last_seen_at.unwrap_or(0);
            aff_a
                .cmp(&aff_b)
                .then_with(|| ta.cmp(&tb))
                .then_with(|| a.1.interaction_count.cmp(&b.1.interaction_count))
        })
        .map(|(name, _)| ReachOutTarget {
            match_id: name.clone(),
            display: name.clone(),
        })
}

/// Linearly scale an opportunistic group wake probability by exact-scope affinity (`0..=100`).
pub(crate) fn group_opportunity_affinity_scale(score: i32) -> f64 {
    let clamped = score.clamp(
        her_memory::AFFINITY_MIN_SCORE,
        her_memory::AFFINITY_MAX_SCORE,
    );
    if clamped == her_memory::DEFAULT_AFFINITY_SCORE {
        1.0
    } else if clamped < her_memory::DEFAULT_AFFINITY_SCORE {
        0.5 + (clamped as f64 / 50.0) * 0.5
    } else {
        1.0 + ((clamped - 50) as f64 / 50.0) * 0.5
    }
}

/// Apply `group_opportunity_affinity_scale` to a base probability and clamp to `[0.0, 1.0]`.
pub(crate) fn scaled_group_opportunity_probability(base: f64, score: i32) -> f64 {
    if !base.is_finite() || base <= 0.0 {
        0.0
    } else {
        (base.clamp(0.0, 1.0) * group_opportunity_affinity_scale(score)).clamp(0.0, 1.0)
    }
}

pub(crate) fn collect_reach_out_candidate_ids(
    conv: Option<&Conversation>,
    visible_cards: &[her_memory::VisibleCard],
) -> Vec<String> {
    let mut ids = Vec::new();
    for vc in visible_cards {
        let pid = vc.card.person_id.trim();
        if !pid.is_empty() && !ids.iter().any(|x| x == pid) {
            ids.push(pid.to_string());
        }
    }
    if let Some(conv) = conv {
        let recent = conv
            .field("recentMessages")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(crate::conversation_state::UnreadMessage::from_value);
        for msg in recent.chain(conv.unread().iter().cloned()) {
            if msg.is_self() {
                continue;
            }
            if let Some(uid) = msg.user_id_scalar() {
                let uid = uid.trim();
                if !uid.is_empty() && !ids.iter().any(|x| x == uid) {
                    ids.push(uid.to_string());
                }
            }
            if let Some(sender) = msg.sender() {
                let sender = sender.trim();
                if !sender.is_empty() && sender != "私聊" && !ids.iter().any(|x| x == sender) {
                    ids.push(sender.to_string());
                }
            }
        }
        for name in conv.impressions().keys() {
            let name = name.trim();
            if !name.is_empty() && !ids.iter().any(|x| x == name) {
                ids.push(name.to_string());
            }
        }
    }
    ids
}

/// Group proactive tail target display label, or `None` outside groups / when no target exists.
pub(crate) fn proactive_target_label_with_store(
    conv: &Conversation,
    key: &str,
    store: Option<&crate::memory::MemoryStore>,
) -> Option<String> {
    if !key.starts_with("group:") {
        return None;
    }
    let visible_cards = store
        .and_then(|s| s.for_reader(key).visible_cards().ok())
        .unwrap_or_default();
    let candidate_ids = collect_reach_out_candidate_ids(Some(conv), &visible_cards);
    let mut affinities = std::collections::HashMap::new();
    if let Some(s) = store {
        let reader = s.for_reader(key);
        for pid in &candidate_ids {
            if let Ok(aff) = reader.affinity_for_person(pid) {
                affinities.insert(pid.clone(), aff.score);
            }
        }
    }
    select_reach_out_target_with_cards_and_affinity(conv, key, &visible_cards, &affinities)
        .map(|target| target.display)
        .or_else(|| conv.last_reach_out_target().map(str::to_string))
}

#[cfg(test)]
pub(crate) fn proactive_target_label_for_runtime(
    context: &RuntimeContext,
    cfg: &Value,
    conv: &Conversation,
    key: &str,
) -> Option<String> {
    if !key.starts_with("group:") {
        return None;
    }
    let store = if crate::memory::db_path_for_runtime(context).is_ok_and(|p| p.exists()) {
        crate::memory::open_store(context, cfg).ok()
    } else {
        None
    };
    proactive_target_label_with_store(conv, key, store.as_ref())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ClaimEnvironment {
    pub admitted: bool,
    pub reserved2_mode: bool,
    pub paused: bool,
    pub social_v2_enabled: bool,
}

/// Persistence seam for reserved2 wake/lifecycle transitions.
pub(crate) trait WakeStateStore {
    fn read_conversation(&self, key: &str) -> Result<Option<Conversation>, SocialError>;

    fn update_conversation<T>(
        &self,
        key: &str,
        f: impl FnOnce(&mut Conversation) -> Result<T, SocialError>,
    ) -> Result<T, SocialError>;

    fn update_existing_conversation<T>(
        &self,
        key: &str,
        f: impl FnOnce(&mut Conversation) -> Result<T, SocialError>,
    ) -> Result<Option<T>, SocialError>;

    fn update_for_claim<T>(
        &self,
        key: &str,
        f: impl FnOnce(&ClaimEnvironment, Option<&mut Conversation>) -> Result<T, SocialError>,
    ) -> Result<T, SocialError>;

    fn conversation_keys(&self) -> Result<Vec<String>, SocialError>;

    fn reach_out_visible_cards(&self, _key: &str) -> Vec<her_memory::VisibleCard> {
        Vec::new()
    }

    fn reach_out_affinities(
        &self,
        _key: &str,
        _person_ids: &[String],
    ) -> std::collections::HashMap<String, i32> {
        std::collections::HashMap::new()
    }

    fn reach_out_memory_context(
        &self,
        key: &str,
        conv: Option<&Conversation>,
    ) -> (Vec<her_memory::VisibleCard>, std::collections::HashMap<String, i32>) {
        let visible_cards = self.reach_out_visible_cards(key);
        let candidate_ids = collect_reach_out_candidate_ids(conv, &visible_cards);
        let affinities = self.reach_out_affinities(key, &candidate_ids);
        (visible_cards, affinities)
    }
}

/// Production store backed by `ConversationState` (`social-v2.json` under `locks/social-v2.lock`).
pub(crate) struct RuntimeWakeStore<'a> {
    context: &'a RuntimeContext,
    expected_mode: Option<&'a social_state::ModeStamp>,
}

impl<'a> RuntimeWakeStore<'a> {
    pub(crate) fn new(context: &'a RuntimeContext) -> Self {
        Self { context, expected_mode: None }
    }

    /// Check the dispatch epoch under the same gate as the durable wake claim.
    pub(crate) fn for_mode(context: &'a RuntimeContext, mode: &'a social_state::ModeStamp) -> Self {
        Self { context, expected_mode: Some(mode) }
    }
}

impl WakeStateStore for RuntimeWakeStore<'_> {
    fn read_conversation(&self, key: &str) -> Result<Option<Conversation>, SocialError> {
        ConversationState::for_runtime(self.context)
            .read(key)
            .map_err(SocialError::from_http)
    }

    fn update_conversation<T>(
        &self,
        key: &str,
        f: impl FnOnce(&mut Conversation) -> Result<T, SocialError>,
    ) -> Result<T, SocialError> {
        ConversationState::for_runtime(self.context)
            .update(key, |conv| f(conv).map_err(SocialError::into_http))
            .map_err(SocialError::from_http)
    }

    fn update_existing_conversation<T>(
        &self,
        key: &str,
        f: impl FnOnce(&mut Conversation) -> Result<T, SocialError>,
    ) -> Result<Option<T>, SocialError> {
        ConversationState::for_runtime(self.context)
            .update_existing(key, |conv| f(conv).map_err(SocialError::into_http))
            .map_err(SocialError::from_http)
    }

    fn update_for_claim<T>(
        &self,
        key: &str,
        f: impl FnOnce(&ClaimEnvironment, Option<&mut Conversation>) -> Result<T, SocialError>,
    ) -> Result<T, SocialError> {
        ConversationState::for_runtime(self.context)
            .update_document(|doc| {
                let current = social_state::mode_stamp_now(self.context).map_err(SocialError::into_http)?;
                let cfg = self
                    .context
                    .load_config_in_mode(Some(current.mode))
                    .map_err(|e| (503, e.to_string()))?;
                let env = ClaimEnvironment {
                    admitted: social_state::inbound_admitted(&cfg, key),
                    reserved2_mode: current.mode == crate::config::Mode::Mimic
                        && self.expected_mode.is_none_or(|expected| expected == &current),
                    paused: doc.paused(),
                    social_v2_enabled: crate::config::social_v2_enabled(&cfg),
                };
                let mut conv = doc.conversation(key);
                let result = f(&env, conv.as_mut()).map_err(SocialError::into_http)?;
                if let Some(updated) = conv {
                    doc.set_conversation(key, updated);
                }
                Ok(result)
            })
            .map_err(SocialError::from_http)
    }

    fn conversation_keys(&self) -> Result<Vec<String>, SocialError> {
        ConversationState::for_runtime(self.context)
            .read_optional_document()
            .map(|doc| doc.conversation_keys())
            .map_err(SocialError::from_http)
    }

    fn reach_out_visible_cards(&self, key: &str) -> Vec<her_memory::VisibleCard> {
        if !key.starts_with("group:")
            || !crate::memory::db_path_for_runtime(self.context).is_ok_and(|p| p.exists())
        {
            return Vec::new();
        }
        let Ok(cfg) = self.context.load_config() else {
            return Vec::new();
        };
        crate::memory::open_store(self.context, &cfg)
            .ok()
            .and_then(|store| store.for_reader(key).visible_cards().ok())
            .unwrap_or_default()
    }

    fn reach_out_affinities(
        &self,
        key: &str,
        person_ids: &[String],
    ) -> std::collections::HashMap<String, i32> {
        let mut out = std::collections::HashMap::new();
        if !key.starts_with("group:")
            || person_ids.is_empty()
            || !crate::memory::db_exists_for_runtime(self.context).unwrap_or(false)
        {
            return out;
        }
        let Ok(cfg) = self.context.load_config() else {
            return out;
        };
        let Ok(store) = crate::memory::open_store(self.context, &cfg) else {
            return out;
        };
        let reader = store.for_reader(key);
        for pid in person_ids {
            if let Ok(aff) = reader.affinity_for_person(pid) {
                out.insert(pid.clone(), aff.score);
            }
        }
        out
    }

    fn reach_out_memory_context(
        &self,
        key: &str,
        conv: Option<&Conversation>,
    ) -> (Vec<her_memory::VisibleCard>, std::collections::HashMap<String, i32>) {
        let mut affinities = std::collections::HashMap::new();
        if !key.starts_with("group:")
            || !crate::memory::db_exists_for_runtime(self.context).unwrap_or(false)
        {
            return (Vec::new(), affinities);
        }
        let Ok(cfg) = self.context.load_config() else {
            return (Vec::new(), affinities);
        };
        let Ok(store) = crate::memory::open_store(self.context, &cfg) else {
            return (Vec::new(), affinities);
        };
        let reader = store.for_reader(key);
        let visible_cards = reader.visible_cards().unwrap_or_default();
        let candidate_ids = collect_reach_out_candidate_ids(conv, &visible_cards);
        for pid in &candidate_ids {
            if let Ok(aff) = reader.affinity_for_person(pid) {
                affinities.insert(pid.clone(), aff.score);
            }
        }
        (visible_cards, affinities)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CompleteTurnOutcome {
    pub remind: bool,
    pub confirmed_at: Value,
    pub misses: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WakeSyncOutcome {
    Initialized,
    Adopted,
    Unchanged,
}

/// Marker of a conversation's persisted wake settings adopted by a running `session::Driver`:
/// `WakeConfig` without `sleep_until`, `confirmedAt`, and the last non-null `sleepUntil` seen.
/// Consuming or restoring the same deadline across claim/rollback does not trigger re-adoption.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct AdoptedWakeMarker {
    pub config_sans_deadline: crate::wake::WakeConfig,
    pub confirmed_at: Value,
    pub last_sleep_until: Option<String>,
}

impl AdoptedWakeMarker {
    pub(crate) fn from_record(record: &WakeConfigRecord) -> Self {
        let mut config_sans_deadline = record.to_wake_config();
        let last_sleep_until = config_sans_deadline.sleep_until.take();
        Self {
            config_sans_deadline,
            confirmed_at: record.confirmed_at_raw(),
            last_sleep_until,
        }
    }

    fn changed_against(&self, next: &Self) -> bool {
        self.config_sans_deadline != next.config_sans_deadline
            || self.confirmed_at != next.confirmed_at
            || next
                .last_sleep_until
                .as_ref()
                .is_some_and(|deadline| self.last_sleep_until.as_ref() != Some(deadline))
    }
}

/// Coordinates transient/deferred wake rollbacks without shadow maps in `Hub`.
#[derive(Debug, Default)]
pub(crate) struct WakeCoordinator {
    pending_rollbacks: BTreeMap<String, PendingWakeRollback>,
}

impl WakeCoordinator {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn clear(&mut self) {
        self.pending_rollbacks.clear();
    }

    pub(crate) fn invalidate_key(&mut self, key: &str) {
        self.pending_rollbacks.remove(key);
    }

    #[cfg(test)]
    pub(crate) fn has_pending_rollback(&self) -> bool {
        !self.pending_rollbacks.is_empty()
    }

    pub(crate) fn rollback_or_defer(
        &mut self,
        store: &impl WakeStateStore,
        key: &str,
        at: i64,
        previous: &Value,
        retire_token: Option<&str>,
    ) -> Result<(), SocialError> {
        match rollback_wake_inner(store, key, at, previous, retire_token) {
            Ok(()) => {
                self.pending_rollbacks.remove(key);
                Ok(())
            }
            Err(error) => {
                self.pending_rollbacks.insert(
                    key.to_string(),
                    PendingWakeRollback {
                        at,
                        previous: previous.clone(),
                        retire_token: retire_token.map(str::to_string),
                    },
                );
                Err(error)
            }
        }
    }

    pub(crate) fn drain_pending_rollbacks(&mut self, store: &impl WakeStateStore) {
        let keys: Vec<String> = self.pending_rollbacks.keys().cloned().collect();
        for key in keys {
            let Some(pending) = self.pending_rollbacks.get(&key).cloned() else {
                continue;
            };
            match rollback_wake_inner(
                store,
                &key,
                pending.at,
                &pending.previous,
                pending.retire_token.as_deref(),
            ) {
                Ok(()) => {
                    self.pending_rollbacks.remove(&key);
                }
                Err(error) => {
                    println!("[mimic] {key} deferred wake rollback failed: {error}");
                }
            }
        }
        if let Ok(all_keys) = store.conversation_keys() {
            for key in all_keys {
                if self.pending_rollbacks.contains_key(&key) {
                    continue;
                }
                if let Ok(Some(conv)) = store.read_conversation(&key) {
                    if let Some(pending) = conv.wake_lifecycle().pending_wake_rollback() {
                        if let Err(error) = rollback_wake_inner(
                            store,
                            &key,
                            pending.at,
                            &pending.previous,
                            pending.retire_token.as_deref(),
                        ) {
                            println!(
                                "[mimic] {key} durable pending wake rollback failed: {error}"
                            );
                        }
                    }
                }
            }
        }
    }

    pub(crate) fn drain_for_key(
        &mut self,
        store: &impl WakeStateStore,
        key: &str,
    ) -> Result<(), SocialError> {
        if let Some(pending) = self.pending_rollbacks.get(key).cloned() {
            rollback_wake_inner(
                store,
                key,
                pending.at,
                &pending.previous,
                pending.retire_token.as_deref(),
            )?;
            self.pending_rollbacks.remove(key);
        } else if let Some(conv) = store.read_conversation(key)? {
            if let Some(pending) = conv.wake_lifecycle().pending_wake_rollback() {
                rollback_wake_inner(
                    store,
                    key,
                    pending.at,
                    &pending.previous,
                    pending.retire_token.as_deref(),
                )?;
            }
        }
        Ok(())
    }
}

pub(crate) fn claim_wake(
    store: &impl WakeStateStore,
    key: &str,
    reason: &str,
    now: i64,
    expected: Option<&str>,
) -> Result<(Value, String), SocialError> {
    claim_wake_inner(store, key, reason, now, expected, None, false)
}

pub(crate) fn claim_wake_for_deadline(
    store: &impl WakeStateStore,
    key: &str,
    reason: &str,
    now: i64,
    expected: Option<&str>,
    expected_sleep: Option<&str>,
) -> Result<(Value, String), SocialError> {
    claim_wake_inner(
        store,
        key,
        reason,
        now,
        expected,
        expected_sleep,
        reason == "timeout",
    )
}

fn claim_wake_inner(
    store: &impl WakeStateStore,
    key: &str,
    reason: &str,
    now: i64,
    expected: Option<&str>,
    expected_sleep: Option<&str>,
    require_active_deadline: bool,
) -> Result<(Value, String), SocialError> {
    let (visible_cards, affinities) = if reason == "proactiveCheck" && key.starts_with("group:") {
        let conv_snapshot = store.read_conversation(key).ok().flatten();
        store.reach_out_memory_context(key, conv_snapshot.as_ref())
    } else {
        (Vec::new(), std::collections::HashMap::new())
    };
    store.update_for_claim(key, |env, conv| {
        if !env.admitted {
            return Err(SocialError::Forbidden(WAKE_ACCESS_REFUSED.to_string()));
        }
        if !env.reserved2_mode || env.paused || !env.social_v2_enabled {
            return Err(SocialError::Forbidden(WAKE_SUSPENDED.to_string()));
        }
        let Some(conv) = conv else {
            return Err(SocialError::Unavailable("wake has no agent token".to_string()));
        };
        let previous = conv.to_value();
        let current_token = conv
            .token()
            .ok_or_else(|| SocialError::Unavailable("wake has no agent token".to_string()))?
            .to_string();
        if expected.is_some_and(|exp| !credential_eq(exp, &current_token)) {
            return Err(SocialError::Conflict("queued wake token invalidated".to_string()));
        }
        if require_active_deadline || expected_sleep.is_some() {
            let current_wc = conv.wake_config();
            let infinite = current_wc.is_none_or(WakeConfigRecord::is_infinite);
            let retired = current_wc.is_some_and(WakeConfigRecord::sleep_retired);
            let current_sleep = current_wc.and_then(WakeConfigRecord::sleep_until);
            let matches_expected = expected_sleep.is_none_or(|exp| current_sleep == Some(exp));
            if infinite || retired || current_sleep.is_none() || !matches_expected {
                return Err(SocialError::Conflict(WAKE_TIMEOUT_STALE.to_string()));
            }
        }
        let reach_out_target = if reason == "proactiveCheck" {
            if key.starts_with("group:") {
                Some(
                    select_reach_out_target_with_cards_and_affinity(conv, key, &visible_cards, &affinities)
                        .ok_or_else(|| SocialError::Conflict(WAKE_PROACTIVE_SKIPPED.to_string()))?,
                )
            } else {
                select_reach_out_target_with_cards_and_affinity(conv, key, &visible_cards, &affinities)
            }
        } else {
            None
        };
        let prev_wake_count = conv
            .wake_config()
            .and_then(|wc| wc.wake_count_raw().as_i64())
            .unwrap_or(0);
        let prev_confirmed_at = conv
            .wake_config()
            .map_or(Value::Null, WakeConfigRecord::confirmed_at_raw);
        let wc = conv.wake_config_mut();
        wc.set_last_wake_at(now);
        wc.set_wake_count(prev_wake_count + 1);
        let lc = conv.wake_lifecycle_mut();
        lc.set_last_wake_reason(reason);
        lc.reset_pre_sleep_and_engagement();
        lc.record_wake_time(crate::wake::is_directed_reason(reason), now);
        if reason == "proactiveCheck" {
            lc.set_last_reach_out_target(reach_out_target.map(|t| t.match_id));
            lc.set_reach_out_pending(true);
        } else {
            lc.set_reach_out_pending(false);
        }
        if lc.closing_misses() == 0 {
            lc.set_closing_seen_confirmed_at(prev_confirmed_at);
        }
        Ok((previous, current_token))
    })
}

fn clear_deadline(
    store: &impl WakeStateStore,
    key: &str,
    expected_token: Option<&str>,
    at: i64,
    previous: &Value,
    mark_retired: bool,
) -> Result<(), SocialError> {
    let prev_wc = WakeConfigRecord::from_value(&previous["wakeConfig"]);
    let prev_confirmed_at = prev_wc
        .as_ref()
        .map_or(Value::Null, WakeConfigRecord::confirmed_at_raw);
    let prev_sleep_until_raw = prev_wc
        .as_ref()
        .map_or(Value::Null, WakeConfigRecord::sleep_until_raw);
    let prev_sleep_is_string = prev_sleep_until_raw.is_string();

    let retire_wc = |conv: &mut Conversation| -> Result<(), SocialError> {
        if let Some(expected) = expected_token {
            if !credential_eq(conv.token().unwrap_or(""), expected) {
                return Err(SocialError::Forbidden("queued wake token invalidated".into()));
            }
        }
        if let Some(wc) = conv.wake_config().cloned() {
            let same_wake_at = wc.last_wake_at() == Some(at);
            let same_deadline =
                prev_sleep_is_string && wc.sleep_until_raw() == prev_sleep_until_raw;
            let owns_deadline = if same_wake_at {
                wc.sleep_until_raw() == prev_sleep_until_raw
                    || (mark_retired && wc.sleep_until_is_null())
            } else {
                expected_token.is_none()
                    && wc.last_wake_at().is_some_and(|live| live >= at)
                    && same_deadline
            };
            if wc.confirmed_at_raw() == prev_confirmed_at
                && wc.infinite() != Some(true)
                && owns_deadline
            {
                let wc_mut = conv.wake_config_mut();
                wc_mut.set_sleep_until_null();
                if mark_retired {
                    wc_mut.set_sleep_retired(true);
                }
            }
        }
        Ok(())
    };
    if expected_token.is_some() {
        store.update_conversation(key, retire_wc)
    } else {
        store.update_existing_conversation(key, retire_wc).map(|_| ())
    }
}

pub(crate) fn consume_deadline(
    store: &impl WakeStateStore,
    key: &str,
    expected_token: &str,
    at: i64,
    previous: &Value,
) -> Result<(), SocialError> {
    clear_deadline(store, key, Some(expected_token), at, previous, false)
}

pub(crate) fn retire_deadline(
    store: &impl WakeStateStore,
    key: &str,
    expected_token: &str,
    at: i64,
    previous: &Value,
) -> Result<(), SocialError> {
    clear_deadline(store, key, Some(expected_token), at, previous, true)
}

pub(crate) fn retire_deadline_for_recovery(
    store: &impl WakeStateStore,
    key: &str,
    at: i64,
    previous: &Value,
) -> Result<(), SocialError> {
    clear_deadline(store, key, None, at, previous, true)
}

fn rollback_wake_inner(
    store: &impl WakeStateStore,
    key: &str,
    at: i64,
    previous: &Value,
    retire_token: Option<&str>,
) -> Result<(), SocialError> {
    let prev_wc = WakeConfigRecord::from_value(&previous["wakeConfig"]);
    let prev_last_wake_at = prev_wc
        .as_ref()
        .map_or(Value::Null, WakeConfigRecord::last_wake_at_raw);
    let prev_wake_count = prev_wc
        .as_ref()
        .map_or(Value::Null, WakeConfigRecord::wake_count_raw);
    let prev_confirmed_at = prev_wc
        .as_ref()
        .map_or(Value::Null, WakeConfigRecord::confirmed_at_raw);
    let prev_sleep_until = prev_wc
        .as_ref()
        .map_or(Value::Null, WakeConfigRecord::sleep_until_raw);
    let prev_last_reason = previous["lastWakeReason"].clone();

    store.update_conversation(key, |conv| {
        if let Some(expected_token) = retire_token {
            if !credential_eq(conv.token().unwrap_or(""), expected_token) {
                conv.wake_lifecycle_mut().set_pending_wake_rollback(None);
                return Ok(());
            }
        }
        conv.wake_lifecycle_mut().remove_wake_time(at);
        conv.wake_lifecycle_mut().set_pending_wake_rollback(None);
        if conv.wake_config().is_some_and(|wc| wc.last_wake_at() == Some(at)) {
            let confirmed_matches = conv
                .wake_config()
                .is_some_and(|wc| wc.confirmed_at_raw() == prev_confirmed_at);
            let infinite_true = conv
                .wake_config()
                .is_some_and(|wc| wc.infinite() == Some(true));
            let sleep_retired = conv
                .wake_config()
                .is_some_and(WakeConfigRecord::sleep_retired);
            let current_sleep_ms = conv
                .wake_config()
                .and_then(WakeConfigRecord::sleep_until_ms);
            let owns_deadline = conv.wake_config().is_some_and(|wc| {
                wc.sleep_until_raw() == prev_sleep_until || wc.sleep_until_is_null()
            });

            let wc = conv.wake_config_mut();
            wc.set_last_wake_at_raw(prev_last_wake_at);
            wc.set_wake_count_raw(prev_wake_count);
            if confirmed_matches {
                if retire_token.is_some() && !infinite_true && owns_deadline {
                    wc.set_sleep_until_null();
                    wc.set_sleep_retired(true);
                } else if retire_token.is_none()
                    && !infinite_true
                    && !sleep_retired
                    && current_sleep_ms.is_none()
                {
                    wc.set_sleep_until_raw(prev_sleep_until.clone());
                    if prev_sleep_until.is_string() {
                        wc.clear_sleep_retired();
                    }
                }
            }
            conv.wake_lifecycle_mut()
                .set_last_wake_reason_value(prev_last_reason);
        }
        Ok(())
    })
}

pub(crate) fn rollback_wake(
    store: &impl WakeStateStore,
    key: &str,
    at: i64,
    previous: &Value,
) -> Result<(), SocialError> {
    rollback_wake_inner(store, key, at, previous, None)
}

#[cfg(test)]
pub(crate) fn rollback_and_retire_wake(
    store: &impl WakeStateStore,
    key: &str,
    at: i64,
    expected_token: &str,
    previous: &Value,
) -> Result<(), SocialError> {
    rollback_wake_inner(store, key, at, previous, Some(expected_token))
}

pub(crate) fn finish_observation_sleep(
    store: &impl WakeStateStore,
    cfg: &Value,
    key: &str,
    token: &str,
    now: i64,
    rand01: f64,
) -> Result<(), String> {
    store
        .update_conversation(key, |conv| {
            if conv.token() == Some(token) {
                if let Some(wc) = conv.wake_config() {
                    if wc.is_infinite_false() && wc.sleep_until_is_null() {
                        let mut val = wc.to_value();
                        crate::wake::draw_default_sleep(&mut val, cfg, now, rand01);
                        if let Some(updated) = WakeConfigRecord::from_value(&val) {
                            conv.set_wake_config(updated);
                        }
                    }
                }
                let stamp = conv
                    .wake_config()
                    .map_or(Value::Null, WakeConfigRecord::confirmed_at_raw);
                let lc = conv.wake_lifecycle_mut();
                lc.set_closing_seen_confirmed_at(stamp);
                lc.set_closing_misses(0);
            }
            Ok(())
        })
        .map_err(|e| e.to_string())
}

pub(crate) fn rearm_interrupted_wake(
    store: &impl WakeStateStore,
    cfg: &Value,
    key: &str,
    wake_claim: Option<&Value>,
    max_confirmed_at: Option<i64>,
    max_live_wake_at: Option<i64>,
    expected_token: Option<&str>,
    now: i64,
    rand01: f64,
) -> Result<(), String> {
    store
        .update_for_claim(key, |env, conv| {
            if !env.admitted || !env.reserved2_mode {
                return Ok(());
            }
            let Some(conv) = conv else {
                return Ok(());
            };
            if let Some(expected) = expected_token {
                if !credential_eq(conv.token().unwrap_or(""), expected) {
                    return Ok(());
                }
            }
            let Some(existing_wc) = conv.wake_config() else {
                return Ok(());
            };
            let mut wake = existing_wc.to_value();
            let original = wake.clone();
            let previous = wake_claim.and_then(|claim| claim.get("previous"));
            let same_wake = max_live_wake_at.is_none_or(|cutoff| {
                existing_wc.last_wake_at().is_none_or(|at| at <= cutoff)
            });
            let same_config = if let Some(prev) = previous {
                prev["wakeConfig"]["confirmedAt"] == existing_wc.confirmed_at_raw()
            } else if let Some(cutoff) = max_confirmed_at {
                existing_wc.confirmed_at().is_none_or(|at| at <= cutoff)
            } else {
                true
            };
            if !same_wake || !same_config {
                return Ok(());
            }
            if existing_wc.sleep_retired()
                || existing_wc.infinite() == Some(true)
                || existing_wc.sleep_until_ms().is_some()
            {
                return Ok(());
            }
            if existing_wc.is_infinite_false() {
                let restored_future = previous
                    .and_then(|prev| prev["wakeConfig"]["sleepUntil"].as_str())
                    .filter(|iso| crate::wake::parse_iso_ms(iso).is_some_and(|at| at > now));
                if let Some(iso) = restored_future {
                    wake["sleepUntil"] = json!(iso);
                    crate::wake::clear_sleep_retired(&mut wake);
                } else {
                    crate::wake::draw_default_sleep(&mut wake, cfg, now, rand01);
                }
            } else {
                crate::wake::ensure_wakeable(&mut wake, cfg, now, rand01);
            }
            if wake != original {
                if let Some(updated) = WakeConfigRecord::from_value(&wake) {
                    conv.set_wake_config(updated);
                }
            }
            Ok(())
        })
        .map_err(|e| e.to_string())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn complete_turn(
    store: &impl WakeStateStore,
    cfg: &Value,
    key: &str,
    expected_token: &str,
    started: Option<i64>,
    now: i64,
    rand01: f64,
    suppress_reminder: bool,
) -> Result<CompleteTurnOutcome, SocialError> {
    complete_turn_inner(
        store,
        cfg,
        key,
        expected_token,
        started,
        now,
        rand01,
        None,
        suppress_reminder,
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn complete_turn_with_baseline(
    store: &impl WakeStateStore,
    cfg: &Value,
    key: &str,
    expected_token: &str,
    started: Option<i64>,
    now: i64,
    rand01: f64,
    baseline_override: (&Value, u32),
    suppress_reminder: bool,
) -> Result<CompleteTurnOutcome, SocialError> {
    complete_turn_inner(
        store,
        cfg,
        key,
        expected_token,
        started,
        now,
        rand01,
        Some(baseline_override),
        suppress_reminder,
    )
}

#[allow(clippy::too_many_arguments)]
fn complete_turn_inner(
    store: &impl WakeStateStore,
    cfg: &Value,
    key: &str,
    expected_token: &str,
    started: Option<i64>,
    now: i64,
    rand01: f64,
    baseline_override: Option<(&Value, u32)>,
    suppress_reminder: bool,
) -> Result<CompleteTurnOutcome, SocialError> {
    store.update_conversation(key, |conv| {
        if !credential_eq(conv.token().unwrap_or(""), expected_token) {
            return Err(SocialError::Forbidden("completed turn token invalidated".into()));
        }
        let mut wc = conv.wake_config_value();
        let wc_record = conv.wake_config().cloned().unwrap_or_default();
        let stamp = wc_record.confirmed_at_raw();
        let (seen, miss) = match baseline_override {
            Some((seen_val, miss_val)) => (seen_val.clone(), miss_val),
            None => {
                let lc = conv.wake_lifecycle();
                let seen_val = lc
                    .closing_seen_confirmed_at()
                    .cloned()
                    .unwrap_or(Value::Null);
                let miss_val = lc.closing_misses().saturating_add(1);
                (seen_val, miss_val)
            }
        };
        let closed = stamp != seen
            && matches!(
                wc_record.confirmed_by(),
                Some("mark_read" | "set_wake_config")
            );
        if let Some(started) = started {
            let lc = conv.wake_lifecycle();
            let acted = lc.last_action_at() >= started || lc.last_ai_reply_at() >= started;
            let no_action = if acted {
                0
            } else {
                wc_record.no_action_count() + 1
            };
            let mut next_wc = wc_record.clone();
            next_wc.set_no_action_count(no_action);
            let limit = crate::settings::wake_timing::NO_ACTION.integer(cfg) as u64;
            if no_action >= limit {
                let keywords = next_wc.triggers().keywords_raw();
                let dropped = next_wc.triggers().drop_names_raw();
                let mut reset_wc = WakeConfigRecord::from_value(&crate::wake::default_wake_config(
                    cfg, now, rand01,
                ))
                .unwrap_or_default();
                let default_keywords = reset_wc.triggers().keywords_raw();
                if keywords.as_array().is_some_and(|a| !a.is_empty())
                    && keywords != default_keywords
                {
                    reset_wc.remove_inherits_keywords();
                    reset_wc.set_custom_keywords_for(default_keywords);
                    reset_wc.mutate_triggers(|tr| tr.set_keywords_raw(keywords));
                }
                if dropped.as_array().is_some_and(|a| !a.is_empty()) {
                    reset_wc.mutate_triggers(|tr| tr.set_drop_names_raw(dropped));
                }
                next_wc = reset_wc;
                conv.wake_lifecycle_mut().set_bootstrap_sent(true);
            }
            wc = next_wc.to_value();
        }
        let max = crate::settings::wake_timing::REMINDERS.integer(cfg) as u64;
        if closed {
            crate::wake::ensure_wakeable(&mut wc, cfg, now, rand01);
        } else if u64::from(miss) >= max {
            let dropped = WakeConfigRecord::from_value(&wc)
                .map_or(Value::Null, |r| r.triggers().drop_names_raw());
            let mut reset_wc =
                WakeConfigRecord::from_value(&crate::wake::default_wake_config(cfg, now, rand01))
                    .unwrap_or_default();
            if dropped.as_array().is_some_and(|a| !a.is_empty()) {
                reset_wc.mutate_triggers(|tr| tr.set_drop_names_raw(dropped));
            }
            wc = reset_wc.to_value();
        }
        if let Some(updated) = WakeConfigRecord::from_value(&wc) {
            conv.set_wake_config(updated);
        } else {
            conv.set_wake_config_value(wc);
        }
        let remind = !closed && u64::from(miss) < max;
        let persisted_misses = if remind && !suppress_reminder {
            miss
        } else {
            0
        };
        if baseline_override.is_none() {
            let post_stamp = conv
                .wake_config()
                .map_or(Value::Null, WakeConfigRecord::confirmed_at_raw);
            let lc = conv.wake_lifecycle_mut();
            lc.set_reach_out_pending(false);
            if remind && !suppress_reminder {
                lc.set_closing_seen_confirmed_at(stamp.clone());
                lc.set_closing_misses(miss);
            } else {
                lc.set_closing_seen_confirmed_at(post_stamp);
                lc.set_closing_misses(0);
            }
        } else {
            conv.wake_lifecycle_mut().set_reach_out_pending(false);
        }
        Ok(CompleteTurnOutcome {
            remind,
            confirmed_at: stamp,
            misses: persisted_misses,
        })
    })
}

/// Apply engagement/action/pre-sleep updates when the bot delivers outbound text, sticker, poke, or voice.
pub(crate) fn record_send_engagement(
    conv: &mut Conversation,
    sent_at: i64,
    sent_any: bool,
    full_success: bool,
) {
    if sent_any {
        let lc = conv.wake_lifecycle_mut();
        lc.reset_pre_sleep_wait();
        lc.set_engaged_at(sent_at);
        if lc.reach_out_pending() {
            lc.set_reach_out_pending(false);
            let next = lc.unanswered_reach_outs().saturating_add(1);
            lc.set_unanswered_reach_outs(next);
        }
    }
    if full_success {
        let lc = conv.wake_lifecycle_mut();
        lc.set_last_ai_reply_at(sent_at);
        lc.set_last_action_at(sent_at);
        if conv.wake_config().is_some() {
            conv.wake_config_mut().set_no_action_count(0);
        }
    }
}

/// Update `preSleepWait*` lifecycle timestamps after a wait completes.
pub(crate) fn record_pre_sleep_wait_outcome(
    conv: &mut Conversation,
    now: i64,
    pre_sleep_satisfied_now: bool,
    budget_ended: bool,
    reply_wait: bool,
    arrived: bool,
    pre_sleep_attempt: bool,
) {
    let lc = conv.wake_lifecycle_mut();
    if pre_sleep_satisfied_now {
        lc.set_pre_sleep_wait_satisfied_at(now);
        lc.set_pre_sleep_wait_observed_at(0);
        lc.set_pre_sleep_wait_accum_ms(0);
    } else if !budget_ended && !reply_wait {
        if !arrived {
            // Quiet-window progress is tracked per wait call rather than accumulated across retries.
            lc.set_pre_sleep_wait_accum_ms(0);
        } else {
            if pre_sleep_attempt {
                lc.set_pre_sleep_wait_observed_at(now);
            }
            lc.set_pre_sleep_wait_accum_ms(0);
        }
    }
}

/// Length of her engagement window (`preSleepWaitMs`), or `None` when disabled/non-positive.
pub(crate) fn engagement_window_ms(cfg: &Value) -> Option<i64> {
    Some(crate::wake::pre_sleep_wait_ms(cfg)).filter(|ms| *ms > 0)
}

/// End of her engagement window: `preSleepWaitMs` after `engagedAt`.
pub(crate) fn engagement_end(conv: &Conversation, cfg: &Value) -> Option<i64> {
    let window = engagement_window_ms(cfg)?;
    let at = conv.wake_lifecycle().engaged_at();
    (at > 0).then(|| at.saturating_add(window))
}

pub(crate) fn engagement_end_value(st: &Value, cfg: &Value) -> Option<i64> {
    let window = engagement_window_ms(cfg)?;
    let at = st
        .get("engagedAt")
        .and_then(Value::as_i64)
        .filter(|at| *at > 0)?;
    Some(at.saturating_add(window))
}

/// Remaining pre-sleep silent observation ms (`None` = satisfied/not blocking).
pub(crate) fn pre_sleep_remaining(
    conv: &Conversation,
    cfg: &Value,
    key: &str,
    now: i64,
) -> Option<i64> {
    let wait_ms = crate::wake::required_pre_sleep_ms(cfg, key);
    if wait_ms == 0 {
        return None;
    }
    let window_end = engagement_end(conv, cfg);
    if window_end.is_some_and(|end| now >= end) {
        return None;
    }
    let last_incoming = conv
        .field("lastIncomingAt")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let lc = conv.wake_lifecycle();
    pre_sleep_remaining_inner(
        wait_ms,
        window_end,
        last_incoming,
        lc.pre_sleep_wait_satisfied_at(),
        lc.pre_sleep_wait_observed_at(),
        now,
    )
}

pub(crate) fn pre_sleep_remaining_value(
    st: &Value,
    cfg: &Value,
    key: &str,
    now: i64,
) -> Option<i64> {
    let wait_ms = crate::wake::required_pre_sleep_ms(cfg, key);
    if wait_ms == 0 {
        return None;
    }
    let window_end = engagement_end_value(st, cfg);
    if window_end.is_some_and(|end| now >= end) {
        return None;
    }
    let last_incoming = st
        .get("lastIncomingAt")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let satisfied = st
        .get("preSleepWaitSatisfiedAt")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let observed = st
        .get("preSleepWaitObservedAt")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    pre_sleep_remaining_inner(wait_ms, window_end, last_incoming, satisfied, observed, now)
}

fn pre_sleep_remaining_inner(
    wait_ms: i64,
    window_end: Option<i64>,
    last_incoming: i64,
    satisfied: i64,
    observed: i64,
    now: i64,
) -> Option<i64> {
    if last_incoming > 0 && now - last_incoming >= wait_ms {
        return None;
    }
    if satisfied > 0 && (last_incoming == 0 || last_incoming <= satisfied) {
        return None;
    }
    if observed > 0 && (last_incoming == 0 || last_incoming <= observed) {
        return None;
    }
    let remaining = if last_incoming > 0 {
        (wait_ms - (now - last_incoming)).max(0)
    } else {
        wait_ms
    };
    Some(window_end.map_or(remaining, |end| remaining.min(end - now)))
}

/// Shared turn-budget deadline math with `engagedAt` extension clamped at `ceiling`.
pub(crate) fn effective_turn_deadline(
    deadline: i64,
    cap_ms: i64,
    ceiling: i64,
    start: i64,
    engaged_at: i64,
) -> i64 {
    if engaged_at > 0 && engaged_at >= start {
        deadline
            .max(engaged_at.saturating_add(cap_ms))
            .min(ceiling.max(deadline))
    } else {
        deadline
    }
}

/// Scheduler turn cap from `turn_started_at`, `engaged_at`, `hard_cap_ms`, and `ceiling_ms`.
pub(crate) fn turn_cap_at(
    turn_started_at: Option<i64>,
    engaged_at: i64,
    hard_cap_ms: i64,
    ceiling_ms: i64,
) -> Option<i64> {
    match turn_started_at {
        Some(t) if t > 0 => {
            let base_deadline = t.saturating_add(hard_cap_ms);
            let ceiling = t.saturating_add(ceiling_ms.max(hard_cap_ms));
            Some(effective_turn_deadline(
                base_deadline,
                hard_cap_ms,
                ceiling,
                t,
                engaged_at,
            ))
        }
        _ => None,
    }
}

/// Adopt `record` into `driver` when its settings, `confirmedAt`, or non-null `sleepUntil` moved.
pub(crate) fn sync_driver_wake_config(
    driver: &mut session::Driver,
    record: &WakeConfigRecord,
    now: i64,
) -> WakeSyncOutcome {
    let next = AdoptedWakeMarker::from_record(record);
    match driver.adopted_wake.as_ref() {
        None => {
            driver.adopt_wake_config(record.to_wake_config(), now);
            driver.adopted_wake = Some(next);
            WakeSyncOutcome::Initialized
        }
        Some(prev) if prev.changed_against(&next) => {
            driver.adopt_wake_config(record.to_wake_config(), now);
            driver.adopted_wake = Some(next);
            WakeSyncOutcome::Adopted
        }
        Some(_) => WakeSyncOutcome::Unchanged,
    }
}

#[cfg(test)]
pub(crate) fn driver_needs_wake_sync(
    driver: &session::Driver,
    record: &WakeConfigRecord,
) -> bool {
    let next = AdoptedWakeMarker::from_record(record);
    driver
        .adopted_wake
        .as_ref()
        .is_none_or(|prev| prev.changed_against(&next))
}

/// Sync a recovered/restored finite `sleepUntil` or `sleepRetired` into an idle driver.
pub(crate) fn sync_driver_deadline(
    driver: &mut session::Driver,
    record: &WakeConfigRecord,
    now: i64,
) {
    let persisted_wake = record.to_wake_config();
    if persisted_wake.infinite || persisted_wake.sleep_until == driver.sched.wc.sleep_until {
        return;
    }
    if persisted_wake.sleep_until.is_some() {
        driver.adopt_wake_config(persisted_wake, now);
    } else if record.sleep_retired() {
        driver.sched.wc.sleep_until = None;
        driver.sched.sleep_at = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wake::{
        checked_turn_budget, checked_turn_ceiling, turn_budget, turn_ceiling_ms,
        validate_turn_settings, TurnBudget, WakeCfg, WakeScheduler,
    };
    use std::cell::Cell;
    use std::collections::{HashMap, HashSet};
    use std::sync::Mutex;

    struct FakeClock {
        now: Cell<i64>,
    }

    impl FakeClock {
        fn new(now: i64) -> Self {
            Self { now: Cell::new(now) }
        }
        fn now(&self) -> i64 {
            self.now.get()
        }
        fn advance(&self, delta: i64) -> i64 {
            let next = self.now.get() + delta;
            self.now.set(next);
            next
        }
    }

    struct InMemoryState {
        conversations: HashMap<String, Conversation>,
        admitted: HashSet<String>,
        reserved2_mode: bool,
        paused: bool,
        social_v2_enabled: bool,
        fail_writes: usize,
    }

    struct InMemoryWakeStore {
        state: Mutex<InMemoryState>,
    }

    impl InMemoryWakeStore {
        fn new() -> Self {
            Self {
                state: Mutex::new(InMemoryState {
                    conversations: HashMap::new(),
                    admitted: HashSet::new(),
                    reserved2_mode: true,
                    paused: false,
                    social_v2_enabled: true,
                    fail_writes: 0,
                }),
            }
        }

        fn insert_admitted(&self, key: &str, conv: Conversation) {
            let mut st = self.state.lock().unwrap();
            st.admitted.insert(key.to_string());
            st.conversations.insert(key.to_string(), conv);
        }

        fn set_fail_writes(&self, count: usize) {
            self.state.lock().unwrap().fail_writes = count;
        }
    }

    impl WakeStateStore for InMemoryWakeStore {
        fn read_conversation(&self, key: &str) -> Result<Option<Conversation>, SocialError> {
            Ok(self.state.lock().unwrap().conversations.get(key).cloned())
        }

        fn update_conversation<T>(
            &self,
            key: &str,
            f: impl FnOnce(&mut Conversation) -> Result<T, SocialError>,
        ) -> Result<T, SocialError> {
            let mut st = self.state.lock().unwrap();
            if st.fail_writes > 0 {
                st.fail_writes -= 1;
                return Err(SocialError::Unavailable("synthetic write failure".into()));
            }
            let mut conv = st.conversations.get(key).cloned().unwrap_or_default();
            let res = f(&mut conv)?;
            st.conversations.insert(key.to_string(), conv);
            Ok(res)
        }

        fn update_existing_conversation<T>(
            &self,
            key: &str,
            f: impl FnOnce(&mut Conversation) -> Result<T, SocialError>,
        ) -> Result<Option<T>, SocialError> {
            let mut st = self.state.lock().unwrap();
            if st.fail_writes > 0 {
                st.fail_writes -= 1;
                return Err(SocialError::Unavailable("synthetic write failure".into()));
            }
            let Some(mut conv) = st.conversations.get(key).cloned() else {
                return Ok(None);
            };
            let res = f(&mut conv)?;
            st.conversations.insert(key.to_string(), conv);
            Ok(Some(res))
        }

        fn update_for_claim<T>(
            &self,
            key: &str,
            f: impl FnOnce(&ClaimEnvironment, Option<&mut Conversation>) -> Result<T, SocialError>,
        ) -> Result<T, SocialError> {
            let mut st = self.state.lock().unwrap();
            if st.fail_writes > 0 {
                st.fail_writes -= 1;
                return Err(SocialError::Unavailable("synthetic write failure".into()));
            }
            let env = ClaimEnvironment {
                admitted: st.admitted.contains(key),
                reserved2_mode: st.reserved2_mode,
                paused: st.paused,
                social_v2_enabled: st.social_v2_enabled,
            };
            let mut conv = st.conversations.get(key).cloned();
            let res = f(&env, conv.as_mut())?;
            if let Some(updated) = conv {
                st.conversations.insert(key.to_string(), updated);
            }
            Ok(res)
        }

        fn conversation_keys(&self) -> Result<Vec<String>, SocialError> {
            Ok(self.state.lock().unwrap().conversations.keys().cloned().collect())
        }
    }

    fn conv_with(token: &str, wc: Value) -> Conversation {
        Conversation::from_value(&json!({
            "agentToken": token,
            "wakeConfig": wc,
            "lastWakeReason": "",
            "lastAiReplyAt": 0,
            "lastActionAt": 0,
            "engagedAt": 0,
            "wakeTimes": [],
            "directedWakeTimes": []
        }))
        .unwrap()
    }

    #[test]
    fn claim_and_deadline_consume_and_rollback_in_memory() {
        let store = InMemoryWakeStore::new();
        let clock = FakeClock::new(10_000);
        let due = "2026-01-01T00:05:00.000Z";
        store.insert_admitted(
            "group:1",
            conv_with(
                "tok-1",
                json!({
                    "mode": "diving",
                    "infinite": false,
                    "sleepUntil": due,
                    "confirmedAt": 2,
                    "wakeCount": 0,
                    "triggers": { "atMention": true }
                }),
            ),
        );

        let (prev, tok) = claim_wake_for_deadline(
            &store,
            "group:1",
            "timeout",
            clock.now(),
            Some("tok-1"),
            Some(due),
        )
        .unwrap();
        assert_eq!(tok, "tok-1");
        let after_claim = store.read_conversation("group:1").unwrap().unwrap();
        assert_eq!(after_claim.wake_config().unwrap().wake_count(), 1);
        assert_eq!(after_claim.wake_config().unwrap().last_wake_at(), Some(10_000));
        assert_eq!(after_claim.wake_lifecycle().last_wake_reason(), Some("timeout"));
        assert_eq!(after_claim.wake_lifecycle().wake_times(), vec![10_000]);

        consume_deadline(&store, "group:1", "tok-1", clock.now(), &prev).unwrap();
        assert!(store
            .read_conversation("group:1")
            .unwrap()
            .unwrap()
            .wake_config()
            .unwrap()
            .sleep_until_is_null());

        let mut coord = WakeCoordinator::new();
        store.set_fail_writes(1);
        let _ = coord.rollback_or_defer(&store, "group:1", clock.now(), &prev, None);
        assert!(coord.has_pending_rollback());
        coord.drain_pending_rollbacks(&store);
        assert!(!coord.has_pending_rollback());
        let after_rb = store.read_conversation("group:1").unwrap().unwrap();
        assert_eq!(after_rb.wake_config().unwrap().sleep_until(), Some(due));
        assert_eq!(after_rb.wake_config().unwrap().wake_count(), 0);
        assert!(after_rb.wake_lifecycle().wake_times().is_empty());
    }

    #[test]
    fn engaged_at_extends_turn_cap_up_to_ceiling_and_send_resets_pre_sleep_wait() {
        let clock = FakeClock::new(1_000);
        let mut conv = conv_with(
            "tok-1",
            json!({"mode": "diving", "infinite": true, "noActionCount": 2}),
        );
        conv.wake_lifecycle_mut().set_pre_sleep_wait_satisfied_at(900);
        conv.wake_lifecycle_mut().set_pre_sleep_wait_observed_at(950);
        record_send_engagement(&mut conv, clock.now(), true, true);
        assert_eq!(conv.wake_lifecycle().engaged_at(), 1_000);
        assert_eq!(conv.wake_lifecycle().pre_sleep_wait_satisfied_at(), 0);
        assert_eq!(conv.wake_lifecycle().pre_sleep_wait_observed_at(), 0);
        assert_eq!(conv.wake_config().unwrap().no_action_count(), 0);

        // Turn starts at 500, cap = 1000, ceiling = 1800 -> engaged at 1000 extends to 2000 clamped to 2300.
        assert_eq!(turn_cap_at(Some(500), 1_000, 1_000, 1_800), Some(2_000));
        assert_eq!(turn_cap_at(Some(500), 1_500, 1_000, 1_800), Some(2_300));

        // Verify wake_sm turn_budget / turn_ceiling_ms / validation helpers against valid and invalid overrides.
        let default_cfg = json!({});
        let default_budget: TurnBudget = turn_budget(&default_cfg);
        assert_eq!(default_budget.hard_cap_ms, crate::wake::DEFAULT_TURN_HARD_CAP_MS);
        assert_eq!(turn_ceiling_ms(&default_cfg), crate::wake::TURN_CEILING_DEFAULT_MS);
        assert!(validate_turn_settings(&default_cfg).is_ok());
        assert!(checked_turn_budget(&json!({"socialV2":{"wake":{"turnHardCapMs":1000}}})).is_err());
        assert!(checked_turn_ceiling(&json!({"socialV2":{"wake":{"turnCeilingMs":0}}})).is_err());
    }

    #[test]
    fn observation_sleep_rearms_consumed_finite_deadline() {
        let store = InMemoryWakeStore::new();
        let clock = FakeClock::new(50_000);
        store.insert_admitted(
            "group:1",
            conv_with(
                "tok-1",
                json!({
                    "mode": "diving",
                    "infinite": false,
                    "sleepUntil": null,
                    "confirmedAt": 2
                }),
            ),
        );
        let cfg = json!({
            "socialV2": { "wake": { "recommendedSleepMinMs": 60_000, "recommendedSleepMaxMs": 60_000 } }
        });
        finish_observation_sleep(&store, &cfg, "group:1", "tok-1", clock.now(), 0.5).unwrap();
        let updated = store.read_conversation("group:1").unwrap().unwrap();
        let rearmed_ms = updated.wake_config().unwrap().sleep_until_ms().unwrap();
        assert_eq!(rearmed_ms, 110_000);
    }

    #[test]
    fn no_action_reset_and_closing_reminder_exhaustion_preserve_drop_names() {
        let store = InMemoryWakeStore::new();
        let clock = FakeClock::new(20_000);
        let cfg = json!({
            "socialV2": { "wake": { "noActionLimit": 3, "maxWakeConfigReminders": 2 } }
        });
        store.insert_admitted(
            "group:1",
            conv_with(
                "tok-1",
                json!({
                    "mode": "active",
                    "infinite": true,
                    "noActionCount": 2,
                    "confirmedAt": 5,
                    "confirmedBy": "set_wake_config",
                    "triggers": {
                        "atMention": true,
                        "keywords": ["keep-me"],
                        "dropNames": ["muted-name"]
                    }
                }),
            ),
        );
        let (_, _) = claim_wake(&store, "group:1", "atMention", clock.now(), Some("tok-1")).unwrap();
        let out1 = complete_turn(
            &store,
            &cfg,
            "group:1",
            "tok-1",
            Some(20_000),
            clock.advance(1_000),
            0.5,
            false,
        )
        .unwrap();
        assert!(out1.remind);
        assert_eq!(out1.misses, 1);
        let after_no_action = store.read_conversation("group:1").unwrap().unwrap();
        let wc1 = after_no_action.wake_config().unwrap();
        assert_eq!(wc1.no_action_count(), 0);
        assert_eq!(wc1.confirmed_by(), Some("default"));
        assert_eq!(wc1.triggers().keywords(), vec!["keep-me"]);
        assert_eq!(wc1.triggers().drop_names(), vec!["muted-name"]);

        // Second miss exhausts reminders (2 of 2) -> default reset clears keywords, keeps dropNames.
        let out2 = complete_turn(
            &store,
            &cfg,
            "group:1",
            "tok-1",
            None,
            clock.advance(1_000),
            0.5,
            false,
        )
        .unwrap();
        assert!(!out2.remind);
        let after_exhaust = store.read_conversation("group:1").unwrap().unwrap();
        let wc2 = after_exhaust.wake_config().unwrap();
        assert!(wc2.triggers().keywords().is_empty());
        assert_eq!(wc2.triggers().drop_names(), vec!["muted-name"]);
    }

    #[test]
    fn wake_config_sync_ignores_claim_restore_churn_and_adopts_real_changes() {
        let clock = FakeClock::new(10_000);
        let mut driver = session::Driver::new(
            WakeScheduler::new(WakeCfg::default(), crate::wake::WakeConfig::default()),
            1,
        );
        let d1 = "2020-01-01T00:00:00.000Z";
        let initial = WakeConfigRecord::from_value(&json!({
            "mode": "diving",
            "infinite": false,
            "sleepUntil": d1,
            "triggers": { "atMention": true },
            "confirmedAt": 5,
            "wakeCount": 0
        }))
        .unwrap();
        assert_eq!(
            sync_driver_wake_config(&mut driver, &initial, clock.now()),
            WakeSyncOutcome::Initialized
        );

        let consumed = WakeConfigRecord::from_value(&json!({
            "mode": "diving",
            "infinite": false,
            "sleepUntil": null,
            "triggers": { "atMention": true },
            "confirmedAt": 5,
            "wakeCount": 1
        }))
        .unwrap();
        assert_eq!(
            sync_driver_wake_config(&mut driver, &consumed, clock.advance(100)),
            WakeSyncOutcome::Unchanged
        );
        assert_eq!(
            sync_driver_wake_config(&mut driver, &initial, clock.advance(100)),
            WakeSyncOutcome::Unchanged
        );

        let refreshed = WakeConfigRecord::from_value(&json!({
            "mode": "active",
            "infinite": true,
            "sleepUntil": null,
            "triggers": { "atMention": true, "anyMessage": true },
            "confirmedAt": 5,
            "wakeCount": 1
        }))
        .unwrap();
        assert_eq!(
            sync_driver_wake_config(&mut driver, &refreshed, clock.advance(100)),
            WakeSyncOutcome::Adopted
        );
        assert!(driver.sched.wc.mode_active);
    }

    #[test]
    fn directed_and_opportunistic_claims_isolate_quotas_and_durable_pending_rollback_drains() {
        let store = InMemoryWakeStore::new();
        let clock = FakeClock::new(100_000);
        let mut conv = conv_with(
            "tok-1",
            json!({
                "mode": "diving",
                "infinite": false,
                "sleepUntil": "2026-01-01T00:10:00.000Z",
                "confirmedAt": 3,
                "wakeCount": 0
            }),
        );
        store.insert_admitted("group:1", conv.clone());

        let (prev_dir, _) =
            claim_wake(&store, "group:1", "atMention", clock.now(), Some("tok-1")).unwrap();
        let t_opp = clock.advance(5_000);
        let (prev_opp, _) =
            claim_wake(&store, "group:1", "probability", t_opp, Some("tok-1")).unwrap();
        let mid = store.read_conversation("group:1").unwrap().unwrap();
        assert_eq!(mid.wake_lifecycle().directed_wake_times(), vec![100_000]);
        assert_eq!(mid.wake_lifecycle().wake_times(), vec![105_000]);

        // Persist a durable pending rollback directly in WakeLifecycleState and verify drain_pending_rollbacks executes and clears it.
        conv = mid;
        conv.wake_lifecycle_mut()
            .set_pending_wake_rollback(Some(PendingWakeRollback {
                at: t_opp,
                previous: prev_opp,
                retire_token: None,
            }));
        store.insert_admitted("group:1", conv);
        let mut coord = WakeCoordinator::new();
        coord.drain_pending_rollbacks(&store);
        let after_durable = store.read_conversation("group:1").unwrap().unwrap();
        assert!(after_durable.wake_lifecycle().wake_times().is_empty());
        assert_eq!(after_durable.wake_lifecycle().directed_wake_times(), vec![100_000]);
        assert!(after_durable
            .wake_lifecycle()
            .pending_wake_rollback()
            .is_none());

        // Retire & rollback directed claim cleanly.
        rollback_and_retire_wake(&store, "group:1", 100_000, "tok-1", &prev_dir).unwrap();
        let final_conv = store.read_conversation("group:1").unwrap().unwrap();
        assert!(final_conv.wake_lifecycle().directed_wake_times().is_empty());
        assert!(final_conv.wake_config().unwrap().sleep_retired());
        assert!(final_conv.wake_config().unwrap().sleep_until_is_null());
    }

    #[test]
    fn select_reach_out_target_prefers_recent_then_impressions_and_skips_empty_group() {
        let empty_group = Conversation::from_value(&json!({})).unwrap();
        assert_eq!(select_reach_out_target(&empty_group, "group:1"), None);

        // Bot messages alone still yield None
        let bot_only = Conversation::from_value(&json!({
            "recentMessages": [
                {"sender": "小鲸鱼", "userId": "bot", "text": "在吗", "isSelf": true, "time": 1000}
            ]
        }))
        .unwrap();
        assert_eq!(select_reach_out_target(&bot_only, "group:1"), None);

        // Falls back to memberImpressions (ready for #26 cards) when no non-bot recent message exists
        let impression_group = Conversation::from_value(&json!({
            "memberImpressions": {
                "阿强": {"summary": "喜欢打球", "updatedAt": 500}
            }
        }))
        .unwrap();
        assert_eq!(
            select_reach_out_target(&impression_group, "group:1"),
            Some(ReachOutTarget {
                match_id: "阿强".to_string(),
                display: "阿强".to_string(),
            })
        );

        // Recent non-bot message wins over impression cards and uses most recent timestamp
        let active_group = Conversation::from_value(&json!({
            "memberImpressions": {
                "阿强": {"summary": "喜欢打球", "updatedAt": 9999}
            },
            "recentMessages": [
                {"sender": "小红", "userId": "1002", "text": "早", "isSelf": false, "time": 2000},
                {"sender": "阿明", "userId": "1001", "text": "午安", "isSelf": false, "time": 3000}
            ]
        }))
        .unwrap();
        assert_eq!(
            select_reach_out_target(&active_group, "group:1"),
            Some(ReachOutTarget {
                match_id: "1001".to_string(),
                display: "阿明（QQ 1001）".to_string(),
            })
        );

        // Private chat targets peer QQ directly
        assert_eq!(
            select_reach_out_target(&empty_group, "private:7001"),
            Some(ReachOutTarget {
                match_id: "7001".to_string(),
                display: "7001".to_string(),
            })
        );
    }

    #[test]
    fn select_reach_out_target_prefers_v5_impression_card_holders_in_group() {
        let conv = Conversation::from_value(&json!({
            "recentMessages": [
                {"sender": "小红", "userId": "1002", "text": "早", "isSelf": false, "time": 2000},
                {"sender": "阿明", "userId": "1001", "text": "午安", "isSelf": false, "time": 5000}
            ]
        }))
        .unwrap();
        let card_1002 = her_memory::VisibleCard {
            card: her_memory::ImpressionCard {
                id: 1,
                person_id: "1002".to_string(),
                scope: "group:1".to_string(),
                active_version: Some(1),
                pending_version: None,
                updated_at: 1000,
            },
            version: her_memory::ImpressionCardVersion {
                id: 1,
                card_id: 1,
                version: 1,
                summary: "小红喜欢猫猫".to_string(),
                provenance: "inference".to_string(),
                status: "active".to_string(),
                created_at: 1000,
                source_run: None,
            },
            evidence: Vec::new(),
        };
        // Recent speaker holding a v5 impression card (1002) wins over newer non-card speaker (1001).
        assert_eq!(
            select_reach_out_target_with_cards(&conv, "group:1", std::slice::from_ref(&card_1002)),
            Some(ReachOutTarget {
                match_id: "1002".to_string(),
                display: "小红（QQ 1002）".to_string(),
            })
        );
        // Empty recentMessages falls back to the top visible v5 impression card holder.
        let empty = Conversation::from_value(&json!({})).unwrap();
        assert_eq!(
            select_reach_out_target_with_cards(&empty, "group:1", &[card_1002]),
            Some(ReachOutTarget {
                match_id: "1002".to_string(),
                display: "QQ 1002".to_string(),
            })
        );
    }

    #[test]
    fn proactive_claim_and_delivery_increment_unanswered_once_and_skip_empty_group() {
        let store = InMemoryWakeStore::new();
        let clock = FakeClock::new(100_000);
        let empty_group = conv_with(
            "tok-1",
            json!({
                "mode": "diving",
                "infinite": true,
                "confirmedAt": 1,
                "wakeCount": 0
            }),
        );
        store.insert_admitted("group:empty", empty_group);
        let err = claim_wake(&store, "group:empty", "proactiveCheck", clock.now(), Some("tok-1"))
            .unwrap_err();
        assert!(matches!(err, SocialError::Conflict(msg) if msg == WAKE_PROACTIVE_SKIPPED));

        let mut group = conv_with(
            "tok-1",
            json!({
                "mode": "diving",
                "infinite": true,
                "confirmedAt": 1,
                "wakeCount": 0
            }),
        );
        group.try_set_field(
            "recentMessages",
            json!([{"sender": "阿明", "userId": "1001", "text": "在吗", "isSelf": false, "time": 90_000}]),
        )
        .unwrap();
        store.insert_admitted("group:1", group);

        claim_wake(&store, "group:1", "proactiveCheck", clock.now(), Some("tok-1")).unwrap();
        let claimed = store.read_conversation("group:1").unwrap().unwrap();
        assert!(claimed.wake_lifecycle().reach_out_pending());
        assert_eq!(claimed.last_reach_out_target(), Some("1001"));
        assert_eq!(claimed.unanswered_reach_outs(), 0);

        // Delivered reach-out turn increments unansweredReachOuts once and clears pending
        let mut delivered = claimed;
        record_send_engagement(&mut delivered, clock.now() + 1_000, true, false);
        assert_eq!(delivered.unanswered_reach_outs(), 1);
        assert!(!delivered.wake_lifecycle().reach_out_pending());
        // Second send in same turn does not double-count
        record_send_engagement(&mut delivered, clock.now() + 2_000, true, false);
        assert_eq!(delivered.unanswered_reach_outs(), 1);

        // Silent proactive turn (no send) clears pending on complete_turn without incrementing
        store.insert_admitted("group:1", delivered);
        claim_wake(&store, "group:1", "proactiveCheck", clock.advance(10_000), Some("tok-1")).unwrap();
        complete_turn(
            &store,
            &json!({}),
            "group:1",
            "tok-1",
            Some(clock.now()),
            clock.advance(500),
            0.5,
            true,
        )
        .unwrap();
        let after_silent = store.read_conversation("group:1").unwrap().unwrap();
        assert!(!after_silent.wake_lifecycle().reach_out_pending());
        assert_eq!(after_silent.unanswered_reach_outs(), 1);
    }

    #[test]
    fn group_affinity_scale_and_target_ranking_prefer_higher_exact_scope_affinity() {
        assert!((group_opportunity_affinity_scale(50) - 1.0).abs() < f64::EPSILON);
        assert!(group_opportunity_affinity_scale(0) < 1.0);
        assert!(group_opportunity_affinity_scale(100) > 1.0);
        assert!(group_opportunity_affinity_scale(20) < group_opportunity_affinity_scale(50));
        assert!(group_opportunity_affinity_scale(50) < group_opportunity_affinity_scale(80));
        assert!(scaled_group_opportunity_probability(0.4, 0) < 0.4);
        assert!(scaled_group_opportunity_probability(0.4, 100) > 0.4);
        assert_eq!(scaled_group_opportunity_probability(f64::NAN, 80), 0.0);

        let conv = Conversation::from_value(&json!({
            "recentMessages": [
                {"sender": "阿明", "userId": "1001", "text": "在聊啥", "isSelf": false, "time": 1_000},
                {"sender": "小红", "userId": "1002", "text": "刚刚好", "isSelf": false, "time": 2_000}
            ]
        }))
        .unwrap();
        // Neutral tie preserves recency (1002 newer than 1001).
        assert_eq!(
            select_reach_out_target_with_cards_and_affinity(&conv, "group:1", &[], &std::collections::HashMap::new()),
            Some(ReachOutTarget {
                match_id: "1002".into(),
                display: "小红（QQ 1002）".into(),
            })
        );
        // Higher exact-scope affinity (1001 = 85 vs 1002 = 25) wins over raw recency.
        let mut affinities = std::collections::HashMap::new();
        affinities.insert("1001".to_string(), 85);
        affinities.insert("1002".to_string(), 25);
        assert_eq!(
            select_reach_out_target_with_cards_and_affinity(&conv, "group:1", &[], &affinities),
            Some(ReachOutTarget {
                match_id: "1001".into(),
                display: "阿明（QQ 1001）".into(),
            })
        );

        // RuntimeWakeStore reads exact scope only, with zero cross-scope bleed.
        let root = crate::install_root::development_root(
            std::env::temp_dir().join(format!("her-574-sm-scope-{}", crate::turn_ledger::mint_id(""))),
        );
        for dir in ["config", "data", "resources"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let cfg = json!({
            "ownerQQ": 8808,
            "consoleToken": "synthetic-sm-scope",
            "allow": { "groups": [1, 2], "private": [8808] }
        });
        std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        std::fs::write(root.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            r#"{"model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#,
        )
        .unwrap();
        let ctx = RuntimeContext::from_root(&root).unwrap();
        let mem = crate::memory::open_store(&ctx, &cfg).unwrap();
        mem.admin()
            .mutate_affinity("1001", "group:1", her_memory::AffinityAdminAction::Set(88), None)
            .unwrap()
            .unwrap();
        mem.admin()
            .mutate_affinity("1001", "group:2", her_memory::AffinityAdminAction::Set(12), None)
            .unwrap()
            .unwrap();
        drop(mem);

        let store = RuntimeWakeStore::new(&ctx);
        let g1 = store.reach_out_affinities("group:1", &["1001".into()]);
        let g2 = store.reach_out_affinities("group:2", &["1001".into()]);
        assert_eq!(g1.get("1001").copied(), Some(88));
        assert_eq!(g2.get("1001").copied(), Some(12));
        let _ = std::fs::remove_dir_all(root);
    }
}
