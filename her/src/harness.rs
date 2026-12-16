//! HER-owned model and tool turn execution. The pipeline retains admission authority and delivery.
pub(crate) mod budget;
pub(crate) mod decision;
pub(crate) mod handover;
pub(crate) mod history;
pub(crate) mod interactions;
pub(crate) mod one_shot;
pub(crate) mod profile;
mod reminders;
pub(crate) mod rotation;
pub(crate) mod route_health;
pub(crate) mod routes;
pub(crate) mod store;
mod tools;
pub(crate) mod usage;

pub use routes::{ModelRoute, RouteFailure};
pub use tools::Tools;
#[cfg(test)]
pub(crate) use tools::{persona_suggest_edit_definition, session_instruction};
pub(crate) use routes::{redact, redact_credential};

use crate::runtime::{RuntimeArea, RuntimeContext};
use futures_util::StreamExt;
use genai::{
    chat::{
        Binary, ChatMessage, ChatOptions, ChatRequest, ChatRole, ChatStreamEvent, ContentPart,
        ReasoningEffort, StopReason, StreamEnd, ToolCall, ToolResponse, Usage,
    },
    Client, ModelSpec,
};
use serde_json::Value;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;
use tokio::sync::watch;

/// The failure of a turn whose wall deadline (`socialV2.turnTimeoutSecs`) ran out.
pub(crate) const DEADLINE_EXCEEDED: &str = "harness model deadline exceeded";

/// Stored in conversation history independently of the current participation mode name.
pub(crate) const MIMIC_PROFILE: &str = "reserved2";

/// Default cap, in characters, on the model copy of one tool result (`harness.toolResultChars`).
const TOOL_RESULT_CHARS: u64 = 8_000;

/// Captured per turn, independent of later configuration changes.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub(crate) max_steps: usize,
    pub(crate) max_tokens: u32,
    /// `harness.imageInput` (default true): the route accepts image parts. When false, every image
    /// part of a delivered request becomes `NO_IMAGE_INPUT` text (`model_messages`).
    image_input: bool,
    tool_result_chars: usize,
    /// The base wait of the route module's retries (`routes::Situation::unit`): one second; tests shorten it.
    retry_unit: Duration,
}

impl Limits {
    pub fn from_config(cfg: &Value) -> Self {
        Self {
            retry_unit: Duration::from_secs(1),
            max_steps: crate::settings::HARNESS_MAX_STEPS.integer(cfg) as usize,
            max_tokens: crate::settings::HARNESS_MAX_TOKENS.integer(cfg) as u32,
            image_input: cfg
                .pointer("/harness/imageInput")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            tool_result_chars: cfg
                .pointer("/harness/toolResultChars")
                .and_then(Value::as_f64)
                .map(|chars| chars.clamp(1_000.0, 100_000.0) as usize)
                .unwrap_or(TOOL_RESULT_CHARS as usize),
        }
    }

    /// The step and token budgets (tests).
    #[cfg(test)]
    pub(crate) fn budgets(&self) -> (usize, u32) {
        (self.max_steps, self.max_tokens)
    }

    /// These limits with retries waiting `unit` instead of one second (tests).
    #[cfg(test)]
    pub(crate) fn with_retry_unit(mut self, unit: Duration) -> Self {
        self.retry_unit = unit;
        self
    }
}

/// Turn-scoped `MemoryStore` shared lazily across wake recall, in-turn `memory_*` tools, and
/// Short-lived scoped provider for `MemoryStore` operations within a turn. Never caches an open
/// SQLite handle or `locks/restore-writers.lock` across dense inference waits, `.await`, or model
/// requests; every operation opens under the restore gate, runs synchronously, and drops immediately.
///
/// Lock order (`restore.rs`):
/// 1. `locks/restore-writers.lock` (shared, held only for the duration of one `with_store` call)
/// 2. `locks/social-v2.lock` (NEVER acquired while inside `with_store`)
#[derive(Clone, Default)]
pub(crate) struct TurnMemoryStore;

impl TurnMemoryStore {
    pub(crate) fn new() -> Self {
        Self
    }

    /// Run `f` against `memory.db` using default wait bounds.
    pub(crate) fn with_store<T>(
        &self,
        context: &RuntimeContext,
        cfg: &Value,
        f: impl FnOnce(&crate::memory::MemoryStore) -> T,
    ) -> Result<T, String> {
        let store = crate::memory::open_store(context, cfg)?;
        Ok(f(&store))
    }

    /// Run `f` against `memory.db` failing fast if opening exceeds `deadline`.
    pub(crate) fn with_store_within<T>(
        &self,
        context: &RuntimeContext,
        cfg: &Value,
        deadline: std::time::Instant,
        f: impl FnOnce(&crate::memory::MemoryStore) -> T,
    ) -> Result<T, String> {
        let store = crate::memory::open_store_within(context, cfg, deadline)?;
        Ok(f(&store))
    }

    /// Record confirmed recall hit counts once per turn receipt and expected DB incarnation.
    pub(crate) fn record_recall_hits_idempotent(
        &self,
        context: &RuntimeContext,
        receipt_id: &str,
        expected_incarnation: Option<&str>,
        ids: &[i64],
    ) -> Result<bool, String> {
        if ids.is_empty() {
            return Ok(true);
        }
        self.with_store(context, &Value::Null, |store| {
            store
                .record_hits_idempotent(receipt_id, expected_incarnation, ids)
                .map_err(|_| "memory recall hit count failed (database unavailable or update refused)".to_string())
        })?
    }
}

/// Reserved2 keeps the current wake's full form available if replay loses its base briefing.
#[derive(Default)]
pub(crate) struct TurnDelivery {
    pub recorder: Option<crate::turn_ledger::Recorder>,
    pub briefing: Option<Value>,
    pub full_prompt: Option<String>,
    pub full_instruction_spans: Vec<(usize, usize)>,
    pub full_material_span: Option<(usize, usize)>,
    pub prompt: Option<PromptSource>,
    pub recalled: Vec<i64>,
    pub memory_incarnation: Option<String>,
    pub reserved2_budget: Option<crate::pipeline::Reserved2Budget>,
    pub memory_store: Option<TurnMemoryStore>,
    pub wake_reason: Option<String>,
    pub self_identity_line: Option<String>,
    #[cfg(test)]
    pub cap_clock: Option<Arc<std::sync::atomic::AtomicI64>>,
}

/// How to produce a model copy of the first text part of a bridge user message.
#[derive(serde::Deserialize, serde::Serialize)]
pub(crate) enum PromptSource {
    Rendered {
        snapshot: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        briefing: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        history_slot: Option<history::index::Slot>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        material_span: Option<(usize, usize)>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        material_tracked: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        instruction_spans: Vec<(usize, usize)>,
    },
    Chat(crate::chat::Prompt),
}

// Keep the existing text part for canonical readers and for replay with older versions.
const PROMPT_SOURCE_TYPE: &str = "her_prompt_source";

fn bridge_user_message(mut message: ChatMessage, source: &PromptSource) -> ChatMessage {
    message.content.push(ContentPart::from_custom(
        serde_json::json!({"type": PROMPT_SOURCE_TYPE, "source": source}),
        None,
    ));
    message
}

const RECALL_FOOTER_END_MARKER: &str = "切勿直接回答记不清）";

fn snapshot_prefix_end(text: &str) -> usize {
    text.find("\n\n【本次消息快照】\n")
        .or_else(|| text.find("【本次消息快照】\n"))
        .unwrap_or(text.len())
}

/// Replace the Wake `RECALL_HEADER` Material block inside rendered user prompt text and shift
/// `material_span` plus any subsequent `instruction_spans` offsets when span metadata is supplied.
pub(super) fn replace_material_in_text(
    text: &str,
    mut material_span: Option<&mut Option<(usize, usize)>>,
    mut instruction_spans: Option<&mut Vec<(usize, usize)>>,
    replacement: &str,
) -> Option<String> {
    let valid_span = material_span.as_deref().copied().flatten().filter(|&(s, e)| {
        s < e
            && e <= text.len()
            && text.is_char_boundary(s)
            && text.is_char_boundary(e)
            && text[s..e].starts_with(crate::prompt::RECALL_HEADER)
    });
    let (start, end) = if let Some((s, e)) = valid_span {
        (s, e)
    } else {
        // Never match literal recall headers inside user snapshot payloads on untracked prompts.
        let prefix_end = snapshot_prefix_end(text);
        let start = text[..prefix_end].find(crate::prompt::RECALL_HEADER)?;
        let rest = &text[start..prefix_end];
        let footer_end = [
            crate::prompt::RECALL_FOOTER_EXACT,
            crate::prompt::RECALL_FOOTER_SPARSE_ONLY,
        ]
        .into_iter()
        .filter_map(|marker| rest.rfind(marker).map(|pos| pos + marker.len()))
        .max()
        .or_else(|| {
            rest.rfind(RECALL_FOOTER_END_MARKER)
                .map(|pos| pos + RECALL_FOOTER_END_MARKER.len())
        });
        let end = match footer_end {
            Some(rel_end) => {
                let mut end = (start + rel_end).min(prefix_end);
                if end + 2 <= prefix_end && text[end..].starts_with("\n\n") {
                    end += 2;
                } else if end < prefix_end && text[end..].starts_with('\n') {
                    end += 1;
                }
                end
            }
            None => prefix_end,
        };
        (start, end)
    };
    let old_len = end - start;
    let new_len = replacement.len();
    if &text[start..end] == replacement {
        return None;
    }
    let mut out = String::with_capacity(text.len() - old_len + new_len);
    out.push_str(&text[..start]);
    out.push_str(replacement);
    out.push_str(&text[end..]);
    if let Some(ref mut span_slot) = material_span {
        **span_slot = (!replacement.is_empty()).then_some((start, start + new_len));
    }
    if let Some(ref mut spans) = instruction_spans {
        for (s, e) in spans.iter_mut() {
            if *s >= end {
                *s = *s - old_len + new_len;
                *e = *e - old_len + new_len;
            }
        }
    }
    Some(out)
}

fn message_has_material(message: &ChatMessage) -> bool {
    if let Some(ContentPart::Custom(meta)) = message.content.iter().last() {
        if meta.typ() == Some(PROMPT_SOURCE_TYPE) {
            if let Ok(source) = serde_json::from_value::<PromptSource>(meta.data["source"].clone())
            {
                match source {
                    PromptSource::Chat(p) => return !p.material.is_empty(),
                    PromptSource::Rendered {
                        material_tracked: true,
                        material_span,
                        ..
                    } => return material_span.is_some(),
                    PromptSource::Rendered {
                        material_tracked: false,
                        material_span,
                        ..
                    } => {
                        if material_span.is_some() {
                            return true;
                        }
                    }
                }
            }
        }
    }
    message
        .content
        .first_text()
        .is_some_and(|t| t[..snapshot_prefix_end(t)].contains(crate::prompt::RECALL_HEADER))
}

/// Replace or strip the recalled Material block in a `ChatMessage` (covering both structured
/// `PromptSource::Chat` metadata and `PromptSource::Rendered` text spans).
pub(super) fn replace_material_in_message(message: &mut ChatMessage, replacement: &str) -> bool {
    let mut changed = false;
    let mut parts: Vec<ContentPart> = message.content.clone().into_iter().collect();
    if let Some((ContentPart::Custom(meta), rest_parts)) = parts.split_last_mut() {
        if meta.typ() == Some(PROMPT_SOURCE_TYPE) {
            if let Ok(mut source) =
                serde_json::from_value::<PromptSource>(meta.data["source"].clone())
            {
                match &mut source {
                    PromptSource::Chat(chat_prompt) => {
                        if chat_prompt.material != replacement {
                            chat_prompt.material = replacement.to_string();
                            if let Ok(value) = serde_json::to_value(&source) {
                                meta.data["source"] = value;
                                changed = true;
                            }
                        }
                        if changed {
                            message.content = parts.into();
                        }
                        return changed;
                    }
                    PromptSource::Rendered {
                        material_tracked: true,
                        material_span: None,
                        ..
                    } => {
                        return false;
                    }
                    PromptSource::Rendered {
                        material_span,
                        instruction_spans,
                        ..
                    } => {
                        if let Some(ContentPart::Text(text)) = rest_parts
                            .iter_mut()
                            .find(|part| matches!(part, ContentPart::Text(_)))
                        {
                            if let Some(updated) = replace_material_in_text(
                                text,
                                Some(material_span),
                                Some(instruction_spans),
                                replacement,
                            ) {
                                *text = updated;
                                if let Ok(value) = serde_json::to_value(&source) {
                                    meta.data["source"] = value;
                                    changed = true;
                                }
                            }
                        }
                        if changed {
                            message.content = parts.into();
                        }
                        return changed;
                    }
                }
            }
        }
    }
    if let Some(ContentPart::Text(text)) = parts
        .iter_mut()
        .find(|part| matches!(part, ContentPart::Text(_)))
    {
        if let Some(updated) = replace_material_in_text(text, None, None, replacement) {
            *text = updated;
            changed = true;
        }
    }
    if changed {
        message.content = parts.into();
    }
    changed
}

fn recover_unapplied_briefing_hits(
    context: &RuntimeContext,
    store: &store::Store,
    memory_store: &TurnMemoryStore,
    history: &store::History,
) {
    for (turn_id, expected_inc, ids) in &history.unapplied_hit_turns {
        if ids.is_empty() {
            continue;
        }
        let Some(expected) = expected_inc.as_deref() else {
            let _ = store.record_wake_briefing_hits_applied(turn_id, ids, false);
            continue;
        };
        match memory_store.record_recall_hits_idempotent(context, turn_id, Some(expected), ids) {
            Ok(true) => {
                let _ = store.record_wake_briefing_hits_applied(turn_id, ids, true);
            }
            Ok(false) => {
                let _ = store.record_wake_briefing_hits_applied(turn_id, ids, false);
            }
            Err(_) => {}
        }
    }
}

fn strip_user_material(messages: &mut [ChatMessage]) {
    for msg in messages {
        if msg.role == genai::chat::ChatRole::User {
            replace_material_in_message(msg, "");
        }
    }
}

fn is_memory_enabled(view: &Value) -> bool {
    view.pointer("/memory/enabled").and_then(Value::as_bool) != Some(false)
}

fn message_has_exact_history(message: &ChatMessage) -> bool {
    let has_marker = |t: &str| {
        t.contains("【简报节 history】")
            || t.contains("〔记录")
            || t.contains(crate::prompt::RECALL_FOOTER_EXACT)
    };
    for part in message.content.iter().rev() {
        if let ContentPart::Custom(meta) = part {
            if meta.typ() == Some(PROMPT_SOURCE_TYPE) {
                if let Ok(PromptSource::Chat(p)) =
                    serde_json::from_value::<PromptSource>(meta.data["source"].clone())
                {
                    return has_marker(&p.prefix) || has_marker(&p.material);
                }
            }
        }
    }
    message.content.first_text().is_some_and(has_marker)
}

fn render_revalidated_material_block(
    context: &RuntimeContext,
    projection_view: &Value,
    request: &TurnRequest,
    hits: &[her_memory::Hit],
    hint: (i64, &[String]),
    msg: &ChatMessage,
    budgets: &crate::briefing::Budgets,
) -> (String, Vec<i64>) {
    if hits.is_empty() {
        return (String::new(), Vec::new());
    }
    let items = crate::prompt::format_recall_items(hits, projection_view);
    let (rendered_block, surviving_ids) = crate::prompt::render_recall_block(
        hits,
        &items,
        hits.len().min(budgets.material_items),
        budgets.material,
        hint,
        message_has_exact_history(msg),
        projection_view,
    );
    let mut mask_tokens = crate::activity::known_session_tokens(context);
    if !request.generation.is_empty() && !mask_tokens.contains(&request.generation) {
        mask_tokens.push(request.generation.clone());
    }
    let sanitized = crate::activity::mask_session_tokens(
        &request.route.redact(&rendered_block),
        &mask_tokens,
    );
    (sanitized, surviving_ids)
}

fn filter_replay_material(
    context: &RuntimeContext,
    request: &TurnRequest,
    memory_store: &TurnMemoryStore,
    history: &mut store::History,
) {
    let is_closed_agent = request.profile == "closedagent"
        || request.tools.admitted_mode() == Some(crate::config::Mode::ClosedAgent);
    let cfg = context.load_config_document().unwrap_or_default();
    let view = crate::model_view::with_blacklist(context, &cfg);
    let memory_disabled = is_closed_agent || !is_memory_enabled(&view);
    let mut all_ids = Vec::new();
    if !memory_disabled {
        for round in &history.rounds {
            if round.confirmed {
                for &id in &round.confirmed_recalled {
                    if !all_ids.contains(&id) {
                        all_ids.push(id);
                    }
                }
            }
        }
    }
    let (visible_by_id, hint, current_inc) = if all_ids.is_empty() {
        (std::collections::HashMap::new(), (0, Vec::new()), None)
    } else {
        let now = crate::prompt::now_ms();
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
        memory_store
            .with_store_within(context, &view, deadline, |store| {
                let inc = crate::memory::run_sql_within(store.conn(), deadline, || {
                    store.incarnation().ok()
                })
                .ok()
                .flatten()?;
                let reader = store.for_reader(&request.conversation);
                let hits = crate::memory::run_sql_within(store.conn(), deadline, || {
                    reader
                        .visible_hits_by_ids_within(&all_ids, now, Some(deadline))
                        .ok()
                })
                .ok()
                .flatten()?;
                let hint = crate::memory::run_sql_within(store.conn(), deadline, || {
                    crate::memory::index_hint_within(&reader, &[], 8, Some(deadline)).ok()
                })
                .ok()
                .flatten()?;
                let map: std::collections::HashMap<i64, her_memory::Hit> =
                    hits.into_iter().map(|h| (h.id, h)).collect();
                Some((map, hint, Some(inc)))
            })
            .ok()
            .flatten()
            .unwrap_or_else(|| (std::collections::HashMap::new(), (0, Vec::new()), None))
    };
    let budgets = crate::briefing::Budgets::from_cfg(&view);
    for round in &mut history.rounds {
        if memory_disabled
            || !round.confirmed
            || (round.tracked_material && round.confirmed_recalled.is_empty())
        {
            strip_user_material(&mut round.messages);
            round.confirmed_recalled.clear();
            round.confirmed_incarnation = None;
            continue;
        }
        if round.confirmed_recalled.is_empty() {
            continue;
        }
        if round.confirmed_incarnation.is_none()
            || current_inc.is_none()
            || round.confirmed_incarnation.as_deref() != current_inc.as_deref()
        {
            strip_user_material(&mut round.messages);
            round.confirmed_recalled.clear();
            round.confirmed_incarnation = None;
            continue;
        }
        let surviving: Vec<her_memory::Hit> = round
            .confirmed_recalled
            .iter()
            .filter_map(|id| visible_by_id.get(id).cloned())
            .collect();
        if round.tracked_material || surviving.len() < round.confirmed_recalled.len() {
            if let Some(msg) = round.messages.first_mut() {
                if msg.role == genai::chat::ChatRole::User {
                    let (replacement, surviving_ids) = render_revalidated_material_block(
                        context,
                        &view,
                        request,
                        &surviving,
                        (hint.0, &hint.1),
                        msg,
                        &budgets,
                    );
                    replace_material_in_message(msg, &replacement);
                    round.confirmed_recalled = surviving_ids;
                }
            } else {
                round.confirmed_recalled.clear();
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn revalidate_all_material(
    context: &RuntimeContext,
    projection_view: &Value,
    request: &TurnRequest,
    memory_store: &TurnMemoryStore,
    user_msg: &mut ChatMessage,
    effective_recalled: &mut Vec<i64>,
    effective_incarnation: &mut Option<String>,
    effective_full_prompt: &mut Option<String>,
    effective_full_spans: &mut Vec<(usize, usize)>,
    mut effective_full_material_span: Option<&mut Option<(usize, usize)>>,
    replay: Option<(
        &mut [ChatMessage],
        &[std::ops::Range<usize>],
        &mut [Option<handover::ReplayRoundMaterial>],
    )>,
) -> bool {
    let is_closed_agent = request.profile == "closedagent"
        || request.tools.admitted_mode() == Some(crate::config::Mode::ClosedAgent);
    let memory_disabled = is_closed_agent || !is_memory_enabled(projection_view);

    let mut all_ids = Vec::new();
    if !memory_disabled {
        if effective_incarnation.is_some() {
            for &id in effective_recalled.iter() {
                if !all_ids.contains(&id) {
                    all_ids.push(id);
                }
            }
        }
        if let Some((_, _, ref replay_rounds)) = replay {
            for meta in replay_rounds.iter().flatten() {
                if meta.confirmed && meta.confirmed_incarnation.is_some() {
                    for &id in &meta.confirmed_recalled {
                        if !all_ids.contains(&id) {
                            all_ids.push(id);
                        }
                    }
                }
            }
        }
    }

    let lookup = if all_ids.is_empty() {
        None
    } else {
        let now = crate::prompt::now_ms();
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
        memory_store
            .with_store_within(context, projection_view, deadline, |store| {
                let inc = crate::memory::run_sql_within(store.conn(), deadline, || {
                    store.incarnation().ok()
                })
                .ok()
                .flatten()?;
                let reader = store.for_reader(&request.conversation);
                let hits = crate::memory::run_sql_within(store.conn(), deadline, || {
                    reader
                        .visible_hits_by_ids_within(&all_ids, now, Some(deadline))
                        .ok()
                })
                .ok()
                .flatten()?;
                let hint = crate::memory::run_sql_within(store.conn(), deadline, || {
                    crate::memory::index_hint_within(&reader, &[], 8, Some(deadline)).ok()
                })
                .ok()
                .flatten()?;
                let map: std::collections::HashMap<i64, her_memory::Hit> =
                    hits.into_iter().map(|h| (h.id, h)).collect();
                Some((map, hint, inc))
            })
            .ok()
            .flatten()
    };

    let budgets = crate::briefing::Budgets::from_cfg(projection_view);
    let mut changed = false;

    let current_inc_match = !memory_disabled
        && !effective_recalled.is_empty()
        && effective_incarnation
            .as_deref()
            .is_some_and(|exp| lookup.as_ref().is_some_and(|(_, _, inc)| inc == exp));
    if !current_inc_match {
        if !effective_recalled.is_empty() || effective_incarnation.is_some() || message_has_material(user_msg) {
            *effective_recalled = Vec::new();
            *effective_incarnation = None;
            changed |= replace_material_in_message(user_msg, "");
            if let Some(full) = effective_full_prompt.as_mut() {
                if let Some(updated) = replace_material_in_text(
                    full,
                    effective_full_material_span.as_deref_mut(),
                    Some(effective_full_spans),
                    "",
                ) {
                    *full = updated;
                    changed = true;
                }
            }
        }
    } else if let Some((visible_by_id, hint, _)) = lookup.as_ref() {
        let surviving: Vec<her_memory::Hit> = effective_recalled
            .iter()
            .filter_map(|id| visible_by_id.get(id).cloned())
            .collect();
        let (sanitized_block, surviving_ids) = render_revalidated_material_block(
            context,
            projection_view,
            request,
            &surviving,
            (hint.0, &hint.1),
            user_msg,
            &budgets,
        );
        *effective_recalled = surviving_ids;
        changed |= replace_material_in_message(user_msg, &sanitized_block);
        if let Some(full) = effective_full_prompt.as_mut() {
            if let Some(updated) = replace_material_in_text(
                full,
                effective_full_material_span,
                Some(effective_full_spans),
                &sanitized_block,
            ) {
                *full = updated;
                changed = true;
            }
        }
    }

    if let Some((prefix_msgs, rounds, replay_rounds)) = replay {
        for (range, maybe_meta) in rounds.iter().zip(replay_rounds.iter_mut()) {
            let Some(meta) = maybe_meta.as_mut() else {
                continue;
            };
            let Some(round_msgs) = prefix_msgs.get_mut(range.clone()) else {
                continue;
            };
            let round_inc_match = !memory_disabled
                && meta.confirmed
                && !meta.confirmed_recalled.is_empty()
                && meta
                    .confirmed_incarnation
                    .as_deref()
                    .is_some_and(|exp| lookup.as_ref().is_some_and(|(_, _, inc)| inc == exp));
            if memory_disabled
                || !meta.confirmed
                || (meta.tracked_material && meta.confirmed_recalled.is_empty())
                || (!meta.confirmed_recalled.is_empty() && !round_inc_match)
            {
                for msg in round_msgs.iter_mut() {
                    if msg.role == genai::chat::ChatRole::User
                        && replace_material_in_message(msg, "")
                    {
                        changed = true;
                    }
                }
                meta.confirmed_recalled.clear();
                meta.confirmed_incarnation = None;
                continue;
            }
            if meta.confirmed_recalled.is_empty() {
                continue;
            }
            let Some((visible_by_id, hint, _)) = lookup.as_ref() else {
                continue;
            };
            let surviving: Vec<her_memory::Hit> = meta
                .confirmed_recalled
                .iter()
                .filter_map(|id| visible_by_id.get(id).cloned())
                .collect();
            if meta.tracked_material || surviving.len() < meta.confirmed_recalled.len() {
                if let Some(msg) = round_msgs.first_mut() {
                    if msg.role == genai::chat::ChatRole::User {
                        let (replacement, surviving_ids) = render_revalidated_material_block(
                            context,
                            projection_view,
                            request,
                            &surviving,
                            (hint.0, &hint.1),
                            msg,
                            &budgets,
                        );
                        if replace_material_in_message(msg, &replacement) {
                            changed = true;
                        }
                        meta.confirmed_recalled = surviving_ids;
                    }
                } else {
                    meta.confirmed_recalled.clear();
                }
            }
        }
    }

    changed
}

#[cfg_attr(not(test), allow(dead_code))]
#[allow(clippy::too_many_arguments)]
fn revalidate_submission_material(
    context: &RuntimeContext,
    projection_view: &Value,
    request: &TurnRequest,
    memory_store: &TurnMemoryStore,
    user_msg: &mut ChatMessage,
    effective_recalled: &mut Vec<i64>,
    effective_incarnation: &mut Option<String>,
    effective_full_prompt: &mut Option<String>,
    effective_full_spans: &mut Vec<(usize, usize)>,
) -> bool {
    revalidate_all_material(
        context,
        projection_view,
        request,
        memory_store,
        user_msg,
        effective_recalled,
        effective_incarnation,
        effective_full_prompt,
        effective_full_spans,
        None,
        None,
    )
}

impl TurnDelivery {
    fn check_deadline(
        &self,
        context: &RuntimeContext,
        key: &str,
    ) -> Result<(), String> {
        if let Some(budget) = self.reserved2_budget {
            let state = context.read_social_state()?;
            #[cfg(test)]
            let now = self
                .cap_clock
                .as_ref()
                .map_or_else(crate::turn_ledger::now_ms, |c| {
                    c.load(std::sync::atomic::Ordering::Acquire)
                });
            #[cfg(not(test))]
            let now = crate::turn_ledger::now_ms();
            if budget.expired_at(now, &state["conversations"][key]) {
                return Err(DEADLINE_EXCEEDED.into());
            }
        }
        Ok(())
    }
}

pub struct TurnRequest {
    pub id: String,
    pub conversation: String,
    pub generation: String,
    pub prompt: String,
    /// Inbound media parts of the turn as `media::model_parts` renders them for DSH (`text` labels
    /// and normalized `image` parts, in order); empty for a text-only turn.
    pub media: Vec<Value>,
    pub profile: String,
    pub route: ModelRoute,
    pub deadline: Duration,
    pub tools: Tools,
    pub limits: Limits,
}

/// What a route without image input sees in place of each image part (`harness.imageInput: false`).
/// Model-visible: it names no model or maker (#142, `model_text_guard_tests`).
pub(crate) const NO_IMAGE_INPUT: &str = "（这张图片现在看不到）";

impl TurnRequest {
    /// The turn's canonical user message (`user_message`): stored at admission and sent live.
    pub(crate) fn user_message(&self) -> ChatMessage {
        user_message(&self.prompt, &self.media)
    }
}

/// The prompt, then each inbound media part in order: a `text` label as text, an `image` part as a
/// binary image. A text-only turn keeps the single-text user message. Parts of another shape, and
/// image parts without an image MIME type or data, are dropped.
pub(crate) fn user_message(prompt: &str, media: &[Value]) -> ChatMessage {
    if media.is_empty() {
        return ChatMessage::user(prompt.to_string());
    }
    let mut parts = vec![ContentPart::Text(prompt.to_string())];
    for part in media {
        match part["type"].as_str() {
            Some("text") => {
                if let Some(text) = part["text"].as_str() {
                    parts.push(ContentPart::Text(text.to_string()));
                }
            }
            Some("image") => {
                let mime = part["mediaType"]
                    .as_str()
                    .filter(|mime| mime.starts_with("image/"));
                let data = part["data"].as_str().filter(|data| !data.is_empty());
                if let (Some(mime), Some(data)) = (mime, data) {
                    let name = part["name"].as_str().map(str::to_string);
                    parts.push(ContentPart::Binary(Binary::from_base64(mime, data, name)));
                }
            }
            _ => {}
        }
    }
    ChatMessage::user(parts)
}

#[derive(Clone, Debug)]
pub enum Status {
    Running,
    Completed(String),
    ObservationSleep,
    Failed(String),
    Cancelled,
    Paused { reason: String, detail: String },
}

pub(crate) enum Failure {
    Failed(String),
    /// The owner received the timeout notice for this interaction.
    InteractionClosed,
    Cancelled,
    Uncertain(String),
}

impl Failure {
    fn into_abort(self) -> routes::StepAbort {
        match self {
            Failure::Cancelled => routes::StepAbort::Cancelled,
            Failure::Failed(reason) => routes::StepAbort::Failed(reason),
            Failure::InteractionClosed => routes::StepAbort::Failed(interactions::TIMED_OUT.into()),
            Failure::Uncertain(reason) => routes::StepAbort::Failed(reason),
        }
    }
}

enum ModelFailure {
    Cancelled(Option<Box<StreamEnd>>),
    Dropped(String),
    /// HTTP 429, with the wait the response asked for (`rate_limit_wait`).
    RateLimited {
        reason: String,
        wait: Option<Duration>,
        quota_signal: Option<crate::quota_backoff::QuotaSignal>,
    },
    /// A response that ended on a stop no answer may use (a content filter, or a stop other than completion or a
    /// tool call). Its usage is charged before the miss is decided, so a failover asks the next route for what is left.
    Stopped {
        reason: String,
        end: Box<StreamEnd>,
        quota_signal: Option<crate::quota_backoff::QuotaSignal>,
    },
    Terminal {
        reason: String,
        quota_signal: Option<crate::quota_backoff::QuotaSignal>,
    },
}

impl From<String> for ModelFailure {
    fn from(reason: String) -> Self {
        Self::Terminal {
            reason,
            quota_signal: None,
        }
    }
}

/// The routes a turn has used so far.
#[derive(Clone, Debug, Default)]
struct Progress {
    /// The model of the route the turn's last request went to.
    model: String,
    failures: Vec<RouteFailure>,
    route_chain_exhausted: bool,
    owner_interaction_closed: bool,
    deadline_revoked: bool,
}

impl From<String> for Failure {
    fn from(reason: String) -> Self {
        Self::Failed(reason)
    }
}

impl From<&str> for Failure {
    fn from(reason: &str) -> Self {
        Self::Failed(reason.into())
    }
}

#[derive(Clone, Debug)]
pub enum Event {
    Assistant {
        text: String,
        raw: Value,
        message: ChatMessage,
    },
}

pub struct Turn {
    sent: Arc<AtomicBool>,
    progress: Arc<std::sync::Mutex<Progress>>,
    status: watch::Receiver<Status>,
    cancel: watch::Sender<bool>,
    observation_sleep: Arc<AtomicBool>,
}

impl Turn {
    /// The model of the route the turn's last request went to (its start route before any request).
    pub fn model(&self) -> String {
        self.progress.lock().unwrap_or_else(|p| p.into_inner()).model.clone()
    }

    /// Each route request that failed over or ended the turn, in order.
    pub fn route_failures(&self) -> Vec<RouteFailure> {
        self.progress.lock().unwrap_or_else(|p| p.into_inner()).failures.clone()
    }

    pub(crate) fn route_chain_exhausted(&self) -> bool {
        self.progress.lock().unwrap_or_else(|p| p.into_inner()).route_chain_exhausted
    }

    pub(crate) fn owner_interaction_closed(&self) -> bool {
        self.progress.lock().unwrap_or_else(|p| p.into_inner()).owner_interaction_closed
    }

    pub(crate) fn deadline_revoked(&self) -> bool {
        self.progress.lock().unwrap_or_else(|p| p.into_inner()).deadline_revoked
    }

    pub fn sent_tool_reply(&self) -> bool {
        self.sent.load(Ordering::SeqCst)
    }

    pub fn status(&self) -> Status {
        self.status.borrow().clone()
    }
    pub fn cancel(&self) {
        let _ = self.cancel.send(true);
    }

    pub(crate) fn mark_observation_sleep(&self) {
        self.observation_sleep.store(true, Ordering::SeqCst);
    }

    pub async fn wait(&mut self) -> Result<String, String> {
        loop {
            match self.status() {
                Status::Running => {}
                Status::Completed(text) => return Ok(text),
                Status::ObservationSleep => return Ok(String::new()),
                Status::Failed(reason) => return Err(reason),
                Status::Cancelled => return Err("回合已取消（harness）".into()),
                Status::Paused { reason, detail } => {
                    return Err(format!("harness turn paused ({reason}): {detail}"))
                }
            }
            self.status
                .changed()
                .await
                .map_err(|_| "harness task ended without a result")?;
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub struct Harness {
    context: RuntimeContext,
    client: Client,
    store: Arc<store::Store>,
}

impl Harness {
    pub fn open(context: &RuntimeContext) -> Result<Self, String> {
        Ok(Self {
            context: context.clone(),
            store: Arc::new(store::Store::open(context)?),
            client: if context.scenario.is_some() {
                crate::local_egress::loopback_genai_client()
            } else {
                routes::shared_client()
            }
            .map_err(str::to_string)?,
        })
    }

    /// A durable status lookup also works after reopening the runtime.
    #[cfg(test)]
    pub fn status(&self, turn: &str) -> Result<Option<Status>, String> {
        self.store.status(turn)
    }

    #[cfg(test)]
    pub fn admit(&self, request: TurnRequest) -> Result<Turn, String> {
        self.admit_with_delivery(request, TurnDelivery::default())
    }

    pub(crate) fn wake_briefing(&self, conversation: &str, generation: &str) -> Result<Value, String> {
        self.store.wake_briefing(conversation, generation)
    }

    /// Read the latest persisted `wake_briefing` record only when `conversations.db` already exists
    /// (used by read-only previews so they never create `conversations.db`).
    pub(crate) fn wake_briefing_if_present(
        context: &RuntimeContext,
        conversation: &str,
        generation: &str,
    ) -> Result<Option<Value>, String> {
        store::Store::wake_briefing_if_present(context, conversation, generation)
    }

    #[cfg(test)]
    pub(crate) fn commit_test_wake_briefing(
        &self,
        cfg: &Value,
        conversation: &str,
        generation: &str,
        id: &str,
        prompt: &str,
        briefing: Value,
    ) -> Result<(), String> {
        let route = ModelRoute::for_conversation(&self.context, cfg, conversation)?;
        let req = TurnRequest {
            id: id.into(),
            conversation: conversation.into(),
            generation: generation.into(),
            prompt: prompt.into(),
            media: Vec::new(),
            profile: MIMIC_PROFILE.into(),
            route,
            deadline: Duration::from_secs(30),
            tools: Tools::empty(),
            limits: Limits::from_config(cfg),
        };
        self.store
            .admit_with_briefing(&req, &req.user_message(), Some(briefing))?;
        self.store.finish(
            id,
            &Status::Completed("done".into()),
            Some(&Event::Assistant {
                text: "done".into(),
                raw: Value::Null,
                message: ChatMessage::assistant("done"),
            }),
        )
    }

    pub(crate) fn admit_with_delivery(&self, mut request: TurnRequest, mut delivery: TurnDelivery) -> Result<Turn, String> {
        if request.id.is_empty() || request.conversation.is_empty() || request.generation.is_empty()
        {
            return Err("harness admission requires turn, conversation and generation".into());
        }
        if !request
            .tools
            .matches(&request.conversation, &request.generation)
        {
            return Err("harness tools belong to a different conversation generation".into());
        }
        // Reset probes the same OS lock across console/bridge processes. Acquire before
        // the authority check so reset cannot mistake an admitted handler for crashed work.
        let owner = turn_owner(&self.context, &request.id)?;
        request.tools.check().map_err(String::from)?;
        let route = &request.route;
        request.prompt = match &mut delivery.prompt {
            Some(PromptSource::Rendered {
                material_span,
                instruction_spans,
                ..
            }) => crate::model_view::transform_preserving_spans_and_material(
                &request.prompt,
                instruction_spans,
                Some(material_span),
                |text| route.redact(text),
            ),
            _ => route.redact(&request.prompt),
        };
        request.profile = route.redact(&request.profile);
        if let Some(full) = &mut delivery.full_prompt {
            *full = crate::model_view::transform_preserving_spans_and_material(
                full,
                &mut delivery.full_instruction_spans,
                Some(&mut delivery.full_material_span),
                |text| route.redact(text),
            );
        }
        // Media labels are text too; image data stays the bytes the pipeline normalized.
        for part in request.media.iter_mut() {
            let redacted = part["text"]
                .as_str()
                .map(|text| request.route.redact(text));
            if let Some(text) = redacted {
                part["text"] = Value::String(text);
            }
        }
        // The turn starts on the conversation's sticky degraded route (`routes::RouteMemory::start`).
        routes::select_start(&self.context, &mut request.route, &request.conversation, &request.generation);
        // The history after the session's newest checkpoint; the turn's task completes it (`handover::prepare`).
        if let Some(PromptSource::Chat(prompt)) = &mut delivery.prompt {
            prompt.map_text(|text| request.route.redact(text));
        }
        let mut user = request.user_message();
        if let Some(source) = &delivery.prompt {
            user = bridge_user_message(user, source);
        }
        let has_briefing_or_recall = delivery.briefing.is_some() || !delivery.recalled.is_empty();
        let mut history =
            self.store
                .admit_with_briefing(&request, &user, delivery.briefing.take())?;
        let instruction = request.tools.instruction();
        let memory_store = delivery
            .memory_store
            .take()
            .unwrap_or_else(|| request.tools.memory_store());
        recover_unapplied_briefing_hits(&self.context, &self.store, &memory_store, &history);
        filter_replay_material(&self.context, &request, &memory_store, &mut history);
        let store = self.store.clone();
        let (status_tx, status) = watch::channel(Status::Running);
        let (cancel, cancelled) = watch::channel(false);
        let client = self.client.clone();
        let context = self.context.clone();
        let sent = Arc::new(AtomicBool::new(false));
        let sent_flag = sent.clone();
        let progress = Arc::new(std::sync::Mutex::new(Progress {
            model: request.route.routes[request.route.start].model.clone(),
            ..Progress::default()
        }));
        let progress_for_task = progress.clone();
        let task_cancel = cancel.clone();
        let observation_sleep = Arc::new(AtomicBool::new(false));
        let task_observation = observation_sleep.clone();
        tokio::spawn(async move {
            // Keep ownership through result persistence and uncertainty publication.
            let _owner = owner;
            let mut assistant = None;
            let cancellation = cancelled.clone();
            let deadline = tokio::time::Instant::now() + request.deadline;
            let deadline_generation = std::sync::OnceLock::new();
            let mut recalled = delivery.recalled.clone();
            let mut memory_incarnation = delivery.memory_incarnation.clone();
            let mut full_prompt = delivery.full_prompt.clone();
            let mut full_instruction_spans = delivery.full_instruction_spans.clone();
            let mut full_material_span = delivery.full_material_span;
            let mut briefing_confirmed = false;
            let execution = tool_loop(
                &context,
                &client,
                &store,
                &request,
                history,
                user,
                &delivery,
                &memory_store,
                instruction,
                &sent_flag,
                &progress_for_task,
                deadline,
                &deadline_generation,
                cancellation,
                &mut recalled,
                &mut memory_incarnation,
                &mut full_prompt,
                &mut full_instruction_spans,
                &mut full_material_span,
                &mut briefing_confirmed,
                has_briefing_or_recall,
            );
            let (outcome, interrupted) = settle_turn(
                execution,
                delivery.reserved2_budget.is_none().then_some(deadline),
                &task_cancel,
                cancelled,
                &request.tools,
                &deadline_generation,
                Some(&progress_for_task),
            ).await;
            let mut result = match outcome {
                Err(Failure::Uncertain(detail)) => Status::Paused {
                    reason: "send-unresolved".into(),
                    detail,
                },
                Err(Failure::Cancelled) => interrupted.unwrap_or(Status::Cancelled),
                Err(Failure::InteractionClosed) => {
                    progress_for_task.lock().unwrap_or_else(|p| p.into_inner()).owner_interaction_closed = true;
                    interrupted.unwrap_or_else(|| Status::Failed(interactions::TIMED_OUT.into()))
                }
                Err(Failure::Failed(reason)) => interrupted.unwrap_or(Status::Failed(reason)),
                Ok(event) => match interrupted {
                    Some(status) => status,
                    None => match delivery.check_deadline(&context, &request.conversation) {
                        Err(reason) => Status::Failed(reason),
                        Ok(()) => {
                            let Event::Assistant { text, .. } = &event;
                            let status = Status::Completed(text.clone());
                            assistant = Some(event);
                            status
                        }
                    }
                },
            };
            let witnessed_cap = matches!(&result, Status::Failed(reason) if reason == DEADLINE_EXCEEDED)
                && delivery.reserved2_budget.is_some()
                && crate::social_state::observation_wait_turn(&context, &request.conversation)
                    .ok().flatten().as_deref() == Some(request.id.as_str());
            if (task_observation.load(Ordering::SeqCst) || witnessed_cap)
                && matches!(result, Status::Failed(_) | Status::Cancelled)
            {
                result = Status::ObservationSleep;
            }
            let reason = matches!(result, Status::ObservationSleep).then_some("observationSleep");
            let confirm_ids = (assistant.is_some() && !matches!(result, Status::ObservationSleep) && !briefing_confirmed)
                .then_some(recalled.as_slice());
            if let Err(err) = store.finish_confirming_briefing(
                &request.id,
                &result,
                assistant.as_ref(),
                reason,
                confirm_ids,
                memory_incarnation.as_deref(),
            ) {
                result = Status::Paused {
                    reason: "send-unresolved".into(),
                    detail: err,
                };
                assistant = None;
            }
            if let Status::Paused { reason, detail } = &result {
                if let Err(err) = request.tools.pause(&request.id, reason, detail) {
                    eprintln!("[harness] {} pause notification failed ({reason}): {err}", request.id);
                }
            }
            if assistant.is_some() && !recalled.is_empty() && !briefing_confirmed {
                if let Some(expected_inc) = memory_incarnation.as_deref() {
                    match memory_store.record_recall_hits_idempotent(
                        &context,
                        &request.id,
                        Some(expected_inc),
                        &recalled,
                    ) {
                        Ok(true) => {
                            let _ = store.record_wake_briefing_hits_applied(&request.id, &recalled, true);
                        }
                        Ok(false) => {
                            let _ = store.record_wake_briefing_hits_applied(&request.id, &recalled, false);
                        }
                        Err(_) => {}
                    }
                } else {
                    let _ = store.record_wake_briefing_hits_applied(&request.id, &recalled, false);
                }
            }
            let _ = status_tx.send(result);
        });
        Ok(Turn {
            sent,
            progress,
            status,
            cancel,
            observation_sleep,
        })
    }
}

async fn settle_turn<T>(
    execution: impl std::future::Future<Output = Result<T, Failure>>,
    deadline: Option<tokio::time::Instant>,
    cancel: &watch::Sender<bool>,
    mut cancelled: watch::Receiver<bool>,
    tools: &Tools,
    deadline_generation: &std::sync::OnceLock<String>,
    progress: Option<&Arc<std::sync::Mutex<Progress>>>,
) -> (Result<T, Failure>, Option<Status>) {
    tokio::pin!(execution);
    let interrupted = tokio::select! { biased;
        _ = cancelled.changed() => Status::Cancelled,
        _ = async {
            match deadline {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending().await,
            }
        } => Status::Failed(DEADLINE_EXCEEDED.into()),
        result = &mut execution => return (result, None),
    };

    // Keep ownership of the handler and result writer. A dispatched blocking handler
    // must settle under revoked authority.
    let _ = cancel.send(true);
    if matches!(interrupted, Status::Failed(_)) {
        if let Some(progress) = progress {
            progress.lock().unwrap_or_else(|p| p.into_inner()).deadline_revoked = true;
        }
    }
    let revoked = tools.revoke();
    if matches!(interrupted, Status::Failed(_)) {
        if let Ok(Some(generation)) = &revoked {
            let _ = deadline_generation.set(generation.clone());
        }
    }
    let settled = execution.await;
    let outcome = match revoked {
        Ok(_) => settled,
        Err(reason) => Err(Failure::Uncertain(reason)),
    };
    (outcome, Some(interrupted))
}

fn turn_owner(context: &RuntimeContext, turn: &str) -> Result<std::fs::File, String> {
    context.open_locked_file(
        RuntimeArea::Data,
        &format!("locks/harness-turn-{}.lock", crate::send_outbox::token_epoch(turn)),
    )
}

fn turn_is_live(context: &RuntimeContext, turn: &str) -> bool {
    matches!(turn_owner(context, turn), Err(error) if error == "runtime file is already locked")
}

/// Whether `(conversation, generation)` already completed at least one wake briefing.
pub(crate) fn has_briefing(
    context: &RuntimeContext,
    conversation: &str,
    generation: &str,
) -> Result<bool, String> {
    store::Store::has_briefing(context, conversation, generation)
}

/// Reset has already revoked the generation. A live owner must settle its handler;
/// paused/crashed work has no owner and can be resolved immediately.
/// False leaves both storage and ledger finalization to the live owner.
pub fn resolve_reset(context: &RuntimeContext, turn: &str) -> Result<bool, String> {
    let _owner = match turn_owner(context, turn) {
        Ok(owner) => owner,
        Err(error) if error == "runtime file is already locked" => return Ok(false),
        Err(error) => return Err(error),
    };
    resolve_interrupted(context, turn)?;
    Ok(true)
}

/// Settle only the resolved interrupted turn before releasing bridge-ledger input.
/// Repeated application is harmless; completed facts and unrelated turns stay intact.
pub fn resolve_interrupted(context: &RuntimeContext, turn: &str) -> Result<(), String> {
    let store = store::Store::open(context)?;
    if matches!(
        store.status(turn)?,
        Some(Status::Running | Status::Paused { .. })
    ) {
        store.finish(turn, &Status::Cancelled, None)?;
    }
    Ok(())
}

/// Settle a running interrupted turn in conversation storage according to its reconciled outcome.
/// Already-final turns are left untouched so recovery remains idempotent across retries.
pub(crate) fn resolve_interrupted_with(
    context: &RuntimeContext,
    turn: &str,
    status: &Status,
    reason: Option<&str>,
) -> Result<bool, String> {
    let store = store::Store::open(context)?;
    if matches!(store.status(turn)?, Some(Status::Running)) {
        store.finish_with_reason(turn, status, None, reason)?;
        return Ok(true);
    }
    Ok(false)
}

#[allow(clippy::too_many_arguments)]
async fn tool_loop(
    context: &RuntimeContext,
    client: &Client,
    store: &store::Store,
    request: &TurnRequest,
    history: store::History,
    user: ChatMessage,
    delivery: &TurnDelivery,
    memory_store: &TurnMemoryStore,
    instruction: String,
    sent: &AtomicBool,
    progress: &std::sync::Mutex<Progress>,
    deadline: tokio::time::Instant,
    deadline_generation: &std::sync::OnceLock<String>,
    mut cancelled: watch::Receiver<bool>,
    recalled: &mut Vec<i64>,
    memory_incarnation: &mut Option<String>,
    full_prompt: &mut Option<String>,
    full_instruction_spans: &mut Vec<(usize, usize)>,
    full_material_span: &mut Option<(usize, usize)>,
    briefing_confirmed: &mut bool,
    has_briefing_or_recall: bool,
) -> Result<Event, Failure> {
    let session = history.session.clone();
    let mut attempt_id = history.attempt.clone();
    // #6: the session's idle rotation and budget checkpoint, before the turn's first request.
    let (mut messages, rounds, mut replay_rounds, checkpoint_clipped) = handover::prepare(
        context,
        store,
        request,
        history,
        user,
        instruction,
        memory_store,
        &mut cancelled,
        deadline,
    )
    .await?;
    let mut chain = routes::ChainExecutor::new(routes::ChainConfig {
        context: context.clone(),
        route: request.route.clone(),
        key: request.conversation.clone(),
        generation: request.generation.clone(),
        usage_job: usage::TURN,
        track_steps: true,
        observe_health: true,
        use_failover_memory: true,
        record_events: true,
        record_usage: true,
        allow_retries: true,
        retry_empty: true,
        allow_stream_retry: true,
        complete_on_answer: false,
        fail_action: "the turn ends",
        deadline_error: DEADLINE_EXCEEDED,
        retry_unit: request.limits.retry_unit,
        max_steps: request.limits.max_steps,
        max_tokens: Some(request.limits.max_tokens),
        job_max_tokens: 0,
        deadline,
    });
    let mut cancel = routes::Cancellation::from_watch(cancelled.clone());
    loop {
        if chain.steps_used() >= request.limits.max_steps {
            return Err("harness step limit exceeded".into());
        }
        let outcome = {
            let mut turn_step = TurnStep {
                context,
                client,
                store,
                request,
                delivery,
                memory_store,
                rounds: &rounds,
                replay_rounds: &mut replay_rounds,
                messages: &mut messages,
                checkpoint_clipped,
                progress,
                deadline,
                cancelled: &cancelled,
                attempt_id: &mut attempt_id,
                effective_recalled: recalled,
                effective_incarnation: memory_incarnation,
                effective_full_prompt: full_prompt,
                effective_full_spans: full_instruction_spans,
                effective_full_material_span: full_material_span,
                has_briefing_or_recall,
            };
            chain.next_answer(&mut turn_step, &mut cancel).await
        };
        let (TurnStepOutput { event, calls }, spent) = match outcome {
            Ok(success) => (success.value, success.spent_tokens),
            Err(routes::ChainError::Cancelled) => return Err(Failure::Cancelled),
            Err(routes::ChainError::Aborted(reason)) => return Err(Failure::Failed(reason)),
            Err(routes::ChainError::Missed { summary, .. }) => {
                if chain.route_chain_exhausted() {
                    progress.lock().unwrap_or_else(|p| p.into_inner()).route_chain_exhausted = true;
                }
                return Err(Failure::Failed(summary));
            }
        };
        let Event::Assistant { message, .. } = &event;
        let message = message.clone();
        let exhausted = spent > request.limits.max_tokens
            || (spent == request.limits.max_tokens && !calls.is_empty());
        if calls.is_empty() {
            if exhausted {
                store.complete_step(&request.id, &event)?;
                return Err("harness token limit exceeded".into());
            }
            chain.mark_completed();
            return Ok(event);
        }
        let attempt = store.complete_step(&request.id, &event)?;
        messages.push(message);
        let mut call_ids = std::collections::HashSet::new();
        if calls
            .iter()
            .any(|call| call.call_id.is_empty() || !call_ids.insert(&call.call_id))
        {
            return Err("harness duplicate or empty tool call id".into());
        }
        drop(call_ids);
        for call in calls {
            let prepared = if exhausted {
                Err(tools::error("token limit exceeded"))
            } else {
                request.tools.prepare(&call)
            };
            // Revocation may precede the pipeline's cancellation notification. It ends
            // the turn, rather than becoming a refusal with a new durable tool intent.
            check_bound(request, &cancelled, deadline)?;
            delivery.check_deadline(context, &request.conversation)?;
            let confirm_ids = (!exhausted && prepared.is_ok() && !*briefing_confirmed)
                .then_some(recalled.as_slice());
            let run = store.tool_start_confirming_briefing(
                &request.id,
                &attempt,
                &call,
                confirm_ids,
                memory_incarnation.as_deref(),
            )?;
            if confirm_ids.is_some() {
                *briefing_confirmed = true;
                if !recalled.is_empty() {
                    if let Some(expected_inc) = memory_incarnation.as_deref() {
                        match memory_store.record_recall_hits_idempotent(
                            context,
                            &request.id,
                            Some(expected_inc),
                            recalled,
                        ) {
                            Ok(true) => {
                                let _ = store.record_wake_briefing_hits_applied(&request.id, recalled, true);
                            }
                            Ok(false) => {
                                let _ = store.record_wake_briefing_hits_applied(&request.id, recalled, false);
                            }
                            Err(_) => {}
                        }
                    } else {
                        let _ = store.record_wake_briefing_hits_applied(&request.id, recalled, false);
                    }
                }
            }
            // Once a validated handler is scheduled, its effects may escape even if
            // it reports an error. Never retry a later model stream in this turn.
            if prepared.is_ok() {
                chain.mark_dispatched();
            }
            let (mut outcome, stop) = match prepared {
                Err(outcome) => (outcome, None),
                Ok(args) if request.tools.handles_interaction(&call.fn_name) => {
                    let result = match &request.tools.interactions {
                        Some(mailbox) => {
                            let binding = interactions::Binding {
                                mailbox, key: &request.conversation, session: &session,
                                turn: &request.id, epoch: &request.generation, deadline, deadline_generation,
                            };
                            if call.fn_name == interactions::ASK {
                                binding.question(&args, cancelled.clone()).await
                            } else {
                                binding.group_send(&args, cancelled.clone()).await
                            }
                        }
                        None => Ok(tools::error("Owner interaction is unavailable.")),
                    };
                    match result {
                        Ok(outcome) => (outcome, None),
                        Err(reason) => {
                            let mut outcome = tools::error("Owner interaction ended.");
                            if matches!(&reason, Failure::Uncertain(_)) {
                                outcome["_meta"] = serde_json::json!({"herDelivery":"unknown"});
                            }
                            (outcome, Some(reason))
                        }
                    }
                }
                Ok(args) => {
                    let tools = request.tools.clone();
                    let invocation = call.clone();
                    let cancel = cancelled.clone();
                    let budget = delivery.reserved2_budget;
                    #[cfg(test)]
                    let cap_clock = delivery.cap_clock.clone();
                    let context = context.clone();
                    let key = request.conversation.clone();
                    tokio::task::spawn_blocking(move || {
                        if *cancel.borrow() || tokio::time::Instant::now() >= deadline {
                            return (tools::error("tool dispatch cancelled or expired"), None);
                        }
                        let check_delivery = TurnDelivery {
                            reserved2_budget: budget,
                            #[cfg(test)]
                            cap_clock,
                            ..Default::default()
                        };
                        if let Err(reason) = check_delivery.check_deadline(&context, &key) {
                            return (tools::error("tool dispatch cancelled or expired"), Some(reason.into()));
                        }
                        (tools.dispatch(&invocation, &args), None)
                    })
                    .await
                    .map_err(|_| {
                        Failure::Uncertain(
                            "harness tool worker failed before its effect could be settled".into(),
                        )
                    })?
                }
            };
            redact(&mut outcome, &request.route.credentials);
            let message = tool_message(&call, &outcome);
            store
                .tool_result(&request.id, &run, &message, &outcome)
                .map_err(Failure::Uncertain)?;
            if let Some(reason) = stop {
                return Err(reason);
            }
            if outcome["_meta"]["herDelivery"] == "unknown" {
                return Err(Failure::Uncertain("QQ send delivery could not be confirmed; administrator confirmation required before retry".into()));
            }
            if crate::pipeline::is_send_tool(&call.fn_name) && outcome["isError"] != true {
                sent.store(true, Ordering::SeqCst);
                chain.mark_sent();
            }
            // Settle the submitted handler first, even when authority changed in flight.
            check_bound(request, &cancelled, deadline)?;
            messages.push(message);
        }
        if exhausted {
            return Err("harness token limit exceeded".into());
        }
    }
}

struct TurnStepOutput {
    event: Event,
    calls: Vec<ToolCall>,
}

fn missed_step(
    class: &'static str,
    summary: String,
    kept: &[ChatMessage],
    response_usage: Option<Option<Usage>>,
    tokens_charged: u32,
    request_bytes: usize,
    quota_signal: Option<crate::quota_backoff::QuotaSignal>,
) -> routes::StepResult<TurnStepOutput> {
    let miss = if class == "empty-response" {
        routes::Miss::Empty
    } else {
        routes::Miss::Failed { class }
    };
    let message_refs = if class == "refusal" {
        model_request_refs(kept)
    } else {
        Vec::new()
    };
    routes::StepResult::Missed {
        miss,
        summary,
        response_usage,
        tokens_charged,
        request_bytes,
        message_refs,
        observe_health: true,
        quota_signal,
    }
}

/// Mechanical check after compaction or idle rotation: verifies the active persona core (or
/// approved compact form), forms of address, and (in owner private chat) the owner's active
/// impression card are present in the outgoing model request messages.
fn audit_request_identity(
    context: &RuntimeContext,
    cfg: &Value,
    request: &TurnRequest,
    delivery: &TurnDelivery,
    memory_store: &TurnMemoryStore,
    delivered: &[ChatMessage],
) -> Result<(), String> {
    let delivery_cfg = crate::model_view::with_blacklist(context, cfg);
    let tokens = crate::activity::known_session_tokens(context);
    let transform = |text: &str| -> String {
        let stripped = crate::model_view::strip_from_model_text(text, &delivery_cfg);
        let redacted = request.route.redact(&stripped);
        crate::activity::mask_session_tokens(&redacted, &tokens)
    };
    let joined: String = delivered
        .iter()
        .filter_map(|m| m.content.joined_texts())
        .collect::<Vec<_>>()
        .join("\n");

    match crate::persona::lookup(context, &request.conversation) {
        crate::persona::PersonaLookup::Unassigned => {}
        crate::persona::PersonaLookup::Unavailable { reason, .. } => return Err(reason),
        crate::persona::PersonaLookup::Active(active) => {
            let limit = crate::prompt::role_inject_limit(&delivery_cfg);
            let expected_core = transform(&crate::persona::format_block(
                &active.name,
                &active.core,
                limit,
            ));
            let expected_compact = active
                .compact
                .as_deref()
                .map(|c| transform(&crate::persona::format_block(&active.name, c, limit)));
            let has_core = joined.contains(expected_core.trim());
            let has_compact = expected_compact
                .as_deref()
                .is_some_and(|c| joined.contains(c.trim()));
            if !has_core && !has_compact {
                return Err("missing active persona core or approved compact form".to_string());
            }
            if let Some(primary) =
                crate::persona::active_forms_of_address(context, &request.conversation).first()
            {
                let expected_primary = transform(primary);
                if !expected_primary.trim().is_empty() && !joined.contains(expected_primary.trim())
                {
                    return Err("missing active persona primary form of address".to_string());
                }
            }

            let identity =
                crate::prompt::read_data_json(context, "identity.json").unwrap_or_default();
            let nick = identity["nickname"].as_str().unwrap_or("");
            let uid = identity["userId"].as_str().unwrap_or("");
            if !nick.is_empty() || !uid.is_empty() {
                let expected_line = transform(&crate::prompt::identity_line(
                    &crate::model_view::strip_from_model_text(nick, &delivery_cfg),
                    uid,
                ));
                if !joined.contains(expected_line.trim()) {
                    return Err("missing bot identity form of address".to_string());
                }
            } else if delivery.self_identity_line.is_some() && !joined.contains("【你的身份】") {
                return Err("missing bot identity form of address".to_string());
            }

            if !request.conversation.starts_with("private:") {
                let conv = crate::conversation_state::ConversationState::for_runtime(context)
                    .read_optional_document()
                    .ok()
                    .and_then(|doc| doc.conversation(&request.conversation))
                    .unwrap_or_default();
                let wake_line = crate::wake_words::briefing_line_for_model(
                    context,
                    &request.conversation,
                    &conv.to_value(),
                    &delivery_cfg,
                );
                if !wake_line.is_empty() && !joined.contains(transform(wake_line.trim()).as_str())
                {
                    return Err("missing active persona wake names".to_string());
                }
            }
        }
    }

    let owner = crate::config::owner_id(&delivery_cfg);
    let is_owner_private = owner
        .as_ref()
        .is_some_and(|id| id.matches_conversation(&request.conversation));
    if is_owner_private
        && crate::memory::db_path_for_runtime(context).is_ok_and(|p| p.exists())
    {
        let owner_card_lines = memory_store
            .with_store(context, &delivery_cfg, |store| {
                let reader = store.for_reader(&request.conversation);
                let owner_card = owner
                    .as_ref()
                    .and_then(|id| {
                        reader
                            .visible_card_for_person(id.as_str(), Some(&request.conversation))
                            .ok()
                            .flatten()
                    })
                    .or_else(|| {
                        reader.visible_cards().ok().and_then(|cards| {
                            cards
                                .into_iter()
                                .find(|c| c.card.scope == request.conversation)
                        })
                    });
                owner_card
                    .map(|vc| {
                        vc.version
                            .summary
                            .lines()
                            .map(str::trim)
                            .filter(|l| !l.is_empty())
                            .map(str::to_string)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        if !owner_card_lines.is_empty() {
            if !joined.contains("【对管理员的印象】") {
                return Err("missing owner active impression card marker".to_string());
            }
            for line in owner_card_lines {
                let expected = format!("- {}", transform(&line));
                if !joined.contains(&expected) {
                    return Err("missing owner active impression card summary".to_string());
                }
            }
        }
    }

    Ok(())
}

/// Streaming turn adapter for `routes::ChainExecutor`.
struct TurnStep<'turn> {
    context: &'turn RuntimeContext,
    client: &'turn Client,
    store: &'turn store::Store,
    request: &'turn TurnRequest,
    delivery: &'turn TurnDelivery,
    memory_store: &'turn TurnMemoryStore,
    rounds: &'turn [std::ops::Range<usize>],
    replay_rounds: &'turn mut [Option<handover::ReplayRoundMaterial>],
    messages: &'turn mut Vec<ChatMessage>,
    checkpoint_clipped: bool,
    progress: &'turn std::sync::Mutex<Progress>,
    deadline: tokio::time::Instant,
    cancelled: &'turn watch::Receiver<bool>,
    attempt_id: &'turn mut String,
    effective_recalled: &'turn mut Vec<i64>,
    effective_incarnation: &'turn mut Option<String>,
    effective_full_prompt: &'turn mut Option<String>,
    effective_full_spans: &'turn mut Vec<(usize, usize)>,
    effective_full_material_span: &'turn mut Option<(usize, usize)>,
    has_briefing_or_recall: bool,
}

impl<'turn> routes::RouteStep for TurnStep<'turn> {
    type Output = TurnStepOutput;

    fn attempt_id(&self) -> Option<&str> {
        Some(self.attempt_id.as_str())
    }

    fn step<'a>(
        &'a mut self,
        ctx: routes::StepContext<'a>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = routes::StepResult<Self::Output>> + Send + 'a>> {
        Box::pin(async move {
            let abort = |failure: Failure| routes::StepResult::Abort {
                abort: failure.into_abort(),
                response_usage: None,
                tokens_charged: 0,
            };
            if let Err(failure) = check_bound(self.request, self.cancelled, self.deadline) {
                return abort(failure);
            }
            if ctx.attempt_index > 0 {
                match self.store.next_attempt(self.request, ctx.route_idx) {
                    Ok(attempt) => *self.attempt_id = attempt,
                    Err(reason) => return abort(Failure::Failed(reason)),
                }
            }
            self.progress.lock().unwrap_or_else(|p| p.into_inner()).model = ctx.route.model.clone();
            self.request.tools.set_active_route(&ctx.route.id, &ctx.route.model);
            // #160: the menu is narrowed by the current authority and tool switches before every
            // request, a retry included; revoked authority ends the turn here, as in `check_bound`.
            let offered = match self.request.tools.model_tools() {
                Ok(offered) => offered,
                Err(tools::CheckError::Revoked(_)) => return abort(Failure::Cancelled),
                Err(tools::CheckError::Unavailable(reason)) => return abort(Failure::Failed(reason)),
            };
            // #6: the request fits its route's history budget by leaving out the oldest whole rounds;
            // #175: an oversized tool result reaches the model as a preview; #160: a replayed call to a
            // tool this request does not offer reaches it as text (`budget::fit`).
            let cfg = match self.context.load_config() {
                Ok(cfg) => cfg,
                Err(reason) => return abort(Failure::Failed(reason.into())),
            };
            let limit = budget::turn_limit(&cfg, &ctx.route.spec.id, self.request.limits);
            let current = self.rounds.last().map_or_else(
                || usize::from(self.messages.first().is_some_and(|message| message.role == ChatRole::System)),
                |last| last.end,
            );
            let fit_and_finalize = |messages: &[ChatMessage],
                                    full_prompt: Option<&str>,
                                    full_spans: &[(usize, usize)],
                                    full_material_span: Option<(usize, usize)>|
             -> Result<(Vec<ChatMessage>, Vec<ChatMessage>, Value), String> {
                let (filtered, mut projection_view) = filter_model_messages_with_snapshot(
                    self.context,
                    &self.request.conversation,
                    self.request.limits.tool_result_chars,
                    Some(current),
                    messages.to_vec(),
                )?;
                let (mut kept, mut delivered) = budget::fit(
                    filtered,
                    self.rounds,
                    &offered,
                    self.request.limits,
                    limit,
                );
                if let Some(full) =
                    full_prompt.filter(|_| self.checkpoint_clipped || kept.len() != messages.len())
                {
                    let mut with_full = messages.to_vec();
                    let user = user_message(full, &self.request.media);
                    let full_source = self.delivery.prompt.as_ref().map(|source| match source {
                        PromptSource::Rendered {
                            snapshot,
                            briefing,
                            history_slot,
                            ..
                        } => PromptSource::Rendered {
                            snapshot: *snapshot,
                            history_slot: *history_slot,
                            briefing: *briefing,
                            material_span: full_material_span,
                            material_tracked: true,
                            instruction_spans: full_spans.to_vec(),
                        },
                        PromptSource::Chat(chat) => PromptSource::Chat(chat.clone()),
                    });
                    with_full[current] = if let Some(source) = &full_source {
                        bridge_user_message(user, source)
                    } else {
                        user
                    };
                    let (re_filtered, re_view) = filter_model_messages_with_snapshot(
                        self.context,
                        &self.request.conversation,
                        self.request.limits.tool_result_chars,
                        Some(current),
                        with_full,
                    )?;
                    let (re_kept, re_delivered) = budget::fit(
                        re_filtered,
                        self.rounds,
                        &offered,
                        self.request.limits,
                        limit,
                    );
                    kept = re_kept;
                    delivered = re_delivered;
                    projection_view = re_view;
                }
                let finalized = finalize_model_messages_with_expected(
                    self.context,
                    delivered,
                    Some(&projection_view),
                )?;
                Ok((kept, finalized, projection_view))
            };
            let max_tokens = ctx.max_tokens;
            let (mut kept, mut delivered, mut projection_view) = match fit_and_finalize(
                self.messages,
                self.effective_full_prompt.as_deref(),
                self.effective_full_spans,
                *self.effective_full_material_span,
            ) {
                Ok(fitted) => fitted,
                Err(reason) => return abort(Failure::Failed(reason)),
            };
            if self.request.tools.admitted_mode() == Some(crate::config::Mode::Mimic)
                && crate::persona::applies(self.context)
            {
                let compacted = self.checkpoint_clipped
                    || match self
                        .store
                        .has_compaction_checkpoint(&self.request.conversation, &self.request.generation)
                    {
                        Ok(has) => has,
                        Err(reason) => return abort(Failure::Failed(reason)),
                    };
                if compacted {
                    let effective_memory_store = self
                        .delivery
                        .memory_store
                        .as_ref()
                        .unwrap_or(self.memory_store);
                    if let Err(miss_detail) = audit_request_identity(
                        self.context,
                        &cfg,
                        self.request,
                        self.delivery,
                        effective_memory_store,
                        &delivered,
                    ) {
                        let mut record = match self
                            .store
                            .wake_briefing(&self.request.conversation, &self.request.generation)
                        {
                            Ok(r) => r,
                            Err(reason) => return abort(Failure::Failed(reason)),
                        };
                        crate::briefing_delivery::next_generation(&mut record);
                        let gen_num = record["generation"].as_u64().unwrap_or(0);
                        crate::briefing::alert_compaction_miss(
                            self.context,
                            &cfg,
                            &self.request.conversation,
                            &self.request.generation,
                            &self.request.generation,
                            gen_num,
                            &miss_detail,
                        );
                        if let Err(reason) = self.store.append_wake_briefing(&self.request.id, &record) {
                            return abort(Failure::Failed(reason));
                        }
                        let mut reassembly_record = record.clone();
                        let ctx_clone = self.context.clone();
                        let cfg_clone = cfg.clone();
                        let key = self.request.conversation.clone();
                        let sid = self.request.generation.clone();
                        let turn_id = self.request.id.clone();
                        let wake_reason = self.delivery.wake_reason.clone();
                        let prebuilt = self
                            .delivery
                            .self_identity_line
                            .clone()
                            .unwrap_or_else(|| self.request.prompt.clone());
                        let orig_prompt = self.request.prompt.clone();
                        let memory_store = effective_memory_store.clone();
                        let rebuilt = tokio::task::spawn_blocking(move || {
                            let reason = wake_reason
                                .as_deref()
                                .filter(|r| *r != "wakeReminder")
                                .unwrap_or("atMention");
                            let mut wake = crate::briefing::reassemble_full_for_audit(
                                &ctx_clone,
                                &cfg_clone,
                                &key,
                                &sid,
                                &sid,
                                &turn_id,
                                reason,
                                &prebuilt,
                                &mut reassembly_record,
                                Some(&memory_store),
                            )?;
                            if wake_reason.as_deref() == Some("wakeReminder") {
                                let reminder_lines: Vec<&str> = orig_prompt
                                    .lines()
                                    .filter(|line| line.starts_with("【提醒】"))
                                    .collect();
                                if !reminder_lines.is_empty() {
                                    wake.text.push_str("\n\n");
                                    wake.text.push_str(&reminder_lines.join("\n"));
                                }
                            }
                            Ok::<_, crate::briefing::BriefingError>((wake, reassembly_record))
                        })
                        .await;
                        let (wake, mut reassembly_record) = match rebuilt {
                            Ok(Ok(pair)) => pair,
                            Ok(Err(err)) => return abort(Failure::Failed(err.into_message())),
                            Err(_) => {
                                return abort(Failure::Failed(
                                    "compaction audit briefing worker stopped".into(),
                                ))
                            }
                        };
                        let mut mask_tokens = crate::activity::known_session_tokens(self.context);
                        if !self.request.generation.is_empty()
                            && !mask_tokens.contains(&self.request.generation)
                        {
                            mask_tokens.push(self.request.generation.clone());
                        }
                        let mut spans = wake.instruction_spans;
                        let mut mat_span = wake.material_span;
                        let masked = crate::model_view::transform_preserving_spans_and_material(
                            &wake.text,
                            &mut spans,
                            Some(&mut mat_span),
                            |text| crate::activity::mask_session_tokens(text, &mask_tokens),
                        );
                        let redacted = crate::model_view::transform_preserving_spans_and_material(
                            &masked,
                            &mut spans,
                            Some(&mut mat_span),
                            |text| self.request.route.redact(text),
                        );
                        let rebuilt_user = bridge_user_message(
                            user_message(&redacted, &self.request.media),
                            &PromptSource::Rendered {
                                snapshot: wake.has_snapshot,
                                briefing: true,
                                history_slot: Some(wake.history_slot),
                                material_span: mat_span,
                                material_tracked: true,
                                instruction_spans: spans,
                            },
                        );
                        if let Err(reason) = self.store.commit_reassembled_wake_briefing(
                            &self.request.id,
                            &mut reassembly_record,
                            &redacted,
                            &rebuilt_user,
                        ) {
                            return abort(Failure::Failed(reason));
                        }
                        self.messages[current] = rebuilt_user;
                        let mut f_mat_span = wake.full_material_span;
                        *self.effective_full_prompt = wake.full_text.map(|full| {
                            let mut f_spans = wake.full_instruction_spans.clone();
                            let masked_f = crate::model_view::transform_preserving_spans_and_material(
                                &full,
                                &mut f_spans,
                                Some(&mut f_mat_span),
                                |text| crate::activity::mask_session_tokens(text, &mask_tokens),
                            );
                            let redacted_f = crate::model_view::transform_preserving_spans_and_material(
                                &masked_f,
                                &mut f_spans,
                                Some(&mut f_mat_span),
                                |text| self.request.route.redact(text),
                            );
                            *self.effective_full_spans = f_spans;
                            *self.effective_full_material_span = f_mat_span;
                            redacted_f
                        });
                        if self.effective_full_prompt.is_none() {
                            self.effective_full_spans.clear();
                            *self.effective_full_material_span = None;
                        }
                        *self.effective_recalled = wake.recalled;
                        *self.effective_incarnation = wake.memory_incarnation;
                        let (re_kept, refinalized, re_view) = match fit_and_finalize(
                            self.messages,
                            self.effective_full_prompt.as_deref(),
                            self.effective_full_spans,
                            *self.effective_full_material_span,
                        ) {
                            Ok(fitted) => fitted,
                            Err(reason) => return abort(Failure::Failed(reason)),
                        };
                        kept = re_kept;
                        delivered = refinalized;
                        projection_view = re_view;
                        if let Err(still_missing) = audit_request_identity(
                            self.context,
                            &cfg,
                            self.request,
                            self.delivery,
                            effective_memory_store,
                            &delivered,
                        ) {
                            return abort(Failure::Failed(format!(
                                "post-compaction identity missing after re-briefing: {still_missing}"
                            )));
                        }
                    }
                }
            }
            let revalidated = {
                let (replay_msgs, tail_msgs) = self.messages.split_at_mut(current);
                let tail_user = &mut tail_msgs[0];
                revalidate_all_material(
                    self.context,
                    &projection_view,
                    self.request,
                    self.delivery
                        .memory_store
                        .as_ref()
                        .unwrap_or(self.memory_store),
                    tail_user,
                    self.effective_recalled,
                    self.effective_incarnation,
                    self.effective_full_prompt,
                    self.effective_full_spans,
                    Some(self.effective_full_material_span),
                    Some((replay_msgs, self.rounds, self.replay_rounds)),
                )
            };
            if revalidated {
                let (re_kept, refinalized, _) = match fit_and_finalize(
                    self.messages,
                    self.effective_full_prompt.as_deref(),
                    self.effective_full_spans,
                    *self.effective_full_material_span,
                ) {
                    Ok(fitted) => fitted,
                    Err(reason) => return abort(Failure::Failed(reason)),
                };
                kept = re_kept;
                delivered = refinalized;
            }
            // #183: a capture the operator armed takes this request as `model_step` hands it to the
            // model client, which adds only the OpenAI wire framing.
            crate::upstream_capture::offer(self.context, crate::upstream_capture::Route::Harness, || {
                let chat = ChatRequest::new(model_messages(
                    delivered.clone(),
                    self.request.limits.image_input,
                ))
                .with_tools(offered.clone());
                ctx.capture_request(&chat, max_tokens)
            });
            let request_bytes = serde_json::to_vec(&delivered).map_or(0, |bytes| bytes.len());
            if let Err(failure) = check_bound(self.request, self.cancelled, self.deadline) {
                return abort(failure);
            }
            if let Err(reason) = self.delivery.check_deadline(self.context, &self.request.conversation) {
                return abort(Failure::Failed(reason));
            }
            if ctx.attempt_index == 0 {
                if let Some(recorder) = &self.delivery.recorder {
                    if let Err(reason) = recorder.started() {
                        return abort(Failure::Failed(reason));
                    }
                }
            }
            if self.has_briefing_or_recall {
                if let Err(reason) = self.store.record_wake_briefing_submitted(
                    &self.request.id,
                    self.attempt_id,
                    self.effective_recalled,
                    self.effective_incarnation.as_deref(),
                ) {
                    return abort(Failure::Failed(reason));
                }
            }
            let outcome = if let Some(shadow) = &self.context.shadow {
                let messages = model_messages(delivered, self.request.limits.image_input);
                shadow.model_request(messages.iter()
                    .filter_map(|m| m.content.joined_texts())
                    .collect::<Vec<_>>().join("\n"));
                Ok((StreamEnd {
                    captured_content: Some(ChatMessage::assistant("[SILENT]").content),
                    captured_stop_reason: Some(StopReason::Completed("stop".into())),
                    ..Default::default()
                }, None))
            } else {
                model_step(
                    self.context,
                    self.client,
                    ctx.route,
                    ctx.credentials,
                    delivered,
                    offered,
                    max_tokens,
                    self.request.limits.image_input,
                    self.cancelled,
                )
                .await
            };
            let (end, quota_signal) = match outcome {
                Ok(result) => result,
                Err(ModelFailure::Cancelled(end)) => {
                    return routes::StepResult::Abort {
                        abort: routes::StepAbort::Cancelled,
                        response_usage: end.map(|e| e.captured_usage),
                        tokens_charged: 0,
                    };
                }
                Err(ModelFailure::Stopped { reason, end, quota_signal }) => {
                    let response_usage = Some(end.captured_usage.clone());
                    let tokens_charged = match charge_of(&end) {
                        Ok(charged) => charged,
                        Err(err) => {
                            return routes::StepResult::Abort {
                                abort: routes::StepAbort::Failed(err.into()),
                                response_usage,
                                tokens_charged: 0,
                            };
                        }
                    };
                    let class = crate::model_failure::Failure::classify("", &reason).class;
                    return missed_step(
                        class,
                        reason,
                        &kept,
                        response_usage,
                        tokens_charged,
                        request_bytes,
                        quota_signal,
                    );
                }
                Err(ModelFailure::Dropped(reason)) => {
                    return routes::StepResult::Missed {
                        miss: routes::Miss::Dropped,
                        summary: reason,
                        response_usage: None,
                        tokens_charged: 0,
                        request_bytes,
                        message_refs: Vec::new(),
                        observe_health: true,
                        quota_signal: None,
                    };
                }
                Err(ModelFailure::RateLimited { reason, wait, quota_signal }) => {
                    return routes::StepResult::Missed {
                        miss: routes::Miss::RateLimited { wait },
                        summary: reason,
                        response_usage: None,
                        tokens_charged: 0,
                        request_bytes,
                        message_refs: Vec::new(),
                        observe_health: true,
                        quota_signal,
                    };
                }
                Err(ModelFailure::Terminal { reason, quota_signal }) => {
                    let class = crate::model_failure::Failure::classify("", &reason).class;
                    return missed_step(class, reason, &kept, None, 0, request_bytes, quota_signal);
                }
            };
            let response_usage = Some(end.captured_usage.clone());
            if let Err(failure) = check_bound(self.request, self.cancelled, self.deadline) {
                return routes::StepResult::Abort {
                    abort: failure.into_abort(),
                    response_usage,
                    tokens_charged: 0,
                };
            }
            let tokens_charged = match charge_of(&end) {
                Ok(charged) => charged,
                Err(err) => {
                    return routes::StepResult::Abort {
                        abort: routes::StepAbort::Failed(err.into()),
                        response_usage,
                        tokens_charged: 0,
                    };
                }
            };
            let mut raw = match serde_json::to_value(end) {
                Ok(raw) => raw,
                Err(_) => {
                    return routes::StepResult::Abort {
                        abort: routes::StepAbort::Failed("harness model response could not be recorded".into()),
                        response_usage,
                        tokens_charged,
                    };
                }
            };
            redact(&mut raw, ctx.credentials);
            let end: StreamEnd = match serde_json::from_value(raw.clone()) {
                Ok(end) => end,
                Err(_) => {
                    return routes::StepResult::Abort {
                        abort: routes::StepAbort::Failed("harness model response could not be recorded".into()),
                        response_usage,
                        tokens_charged,
                    };
                }
            };
            let content = end.captured_content.unwrap_or_default();
            let calls: Vec<_> = content.tool_calls().into_iter().cloned().collect();
            let text = content.joined_texts().unwrap_or_default();
            if calls.is_empty() {
                if let Some(failure) = crate::model_failure::plain_output_failure(&text) {
                    return missed_step(
                        failure.class,
                        failure.summary(),
                        &kept,
                        response_usage,
                        tokens_charged,
                        request_bytes,
                        quota_signal,
                    );
                }
            }
            let message =
                ChatMessage::assistant(content).with_reasoning_content(end.captured_reasoning_content);
            let event = Event::Assistant {
                text,
                raw,
                message,
            };
            routes::StepResult::Answered {
                value: TurnStepOutput { event, calls },
                response_usage,
                tokens_charged,
                quota_signal,
            }
        })
    }

    fn on_miss_transition(&mut self, _next: routes::Next) -> Result<(), routes::StepAbort> {
        check_bound(self.request, self.cancelled, self.deadline)
            .map_err(Failure::into_abort)?;
        self.store
            .fail_attempt(&self.request.id)
            .map_err(routes::StepAbort::Failed)?;
        Ok(())
    }

    fn on_route_failure(&mut self, failure: RouteFailure) {
        self.progress
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .failures
            .push(failure);
    }
}

fn check_bound(
    request: &TurnRequest,
    cancelled: &watch::Receiver<bool>,
    deadline: tokio::time::Instant,
) -> Result<(), Failure> {
    if *cancelled.borrow() {
        return Err(Failure::Cancelled);
    }
    if tokio::time::Instant::now() >= deadline {
        return Err(DEADLINE_EXCEEDED.into());
    }
    request.tools.check().map_err(|error| match error {
        tools::CheckError::Revoked(_) => Failure::Cancelled,
        tools::CheckError::Unavailable(reason) => Failure::Failed(reason),
    })
}

/// The tokens a model response is charged: its reported usage (total, else prompt plus completion), else its
/// serialized size, since a provider without usage is charged conservatively for its generated payload.
fn charge_of(end: &StreamEnd) -> Result<u32, &'static str> {
    let usage = end
        .captured_usage
        .as_ref()
        .and_then(|u| {
            u.total_tokens.or_else(|| {
                u.prompt_tokens
                    .zip(u.completion_tokens)
                    .map(|(a, b)| a.max(0).saturating_add(b.max(0)))
            })
        })
        .filter(|v| *v > 0)
        .map(|v| v as u32);
    match usage {
        Some(tokens) => Ok(tokens),
        None => {
            let raw = serde_json::to_value(end).map_err(|_| "harness model response could not be recorded")?;
            Ok(raw.to_string().len().min(u32::MAX as usize) as u32)
        }
    }
}

fn take_stream_quota(end: &mut StreamEnd) -> Option<crate::quota_backoff::QuotaSignal> {
    end.captured_response_headers
        .take()
        .as_ref()
        .and_then(routes::quota_signal_from_headers)
}

/// One model request on `route`; `max_tokens` is already capped by the route's limit.
async fn model_step(
    context: &RuntimeContext,
    client: &Client,
    route: &routes::Route,
    credentials: &[String],
    messages: Vec<ChatMessage>,
    tools: Vec<genai::chat::Tool>,
    max_tokens: u32,
    image_input: bool,
    cancelled: &watch::Receiver<bool>,
) -> Result<(StreamEnd, Option<crate::quota_backoff::QuotaSignal>), ModelFailure> {
    // The pinned adapter drops delta.refusal. Preserve only its presence at the wire
    // boundary; never retain the provider's refusal text in diagnostics or history.
    let refused = Arc::new(AtomicBool::new(false));
    let refusal_flag = refused.clone();
    let mut options = ChatOptions::default()
        .with_max_tokens(max_tokens)
        .with_stream_accumulation(true)
        .with_include_usage(true)
        .with_raw_frame_fn(move |_, frame| {
            if frame
                .json()
                .and_then(|value| {
                    value["choices"].as_array().map(|choices| {
                        choices.iter().any(|choice| {
                            choice["finish_reason"] == "content_filter"
                                || choice
                                    .pointer("/delta/refusal")
                                    .and_then(Value::as_str)
                                    .is_some_and(|text| !text.is_empty())
                        })
                    })
                })
                .unwrap_or(false)
            {
                refusal_flag.store(true, Ordering::SeqCst);
            }
        });
    // A route without an effort sends none, as before routes.
    if let Some(effort) = route.spec.effort.as_deref().and_then(ReasoningEffort::from_keyword) {
        options = options.with_reasoning_effort(effort);
    }
    let base_url = route.target.endpoint.base_url();
    let allowed = if context.scenario.is_some() {
        routes::local_model_allowed(context, base_url)
    } else {
        routes::ensure_endpoint_allowed(base_url).is_ok()
    };
    if !allowed {
        return Err(ModelFailure::Terminal {
            reason: crate::model_failure::Failure::new("network", "MODEL_CONNECTION_ERROR").summary(),
            quota_signal: None,
        });
    }
    // SDK errors may contain provider payloads or URLs. Never format them into HER diagnostics.
    let mut response = client
        .exec_chat_stream(
            ModelSpec::Target(route.target.clone()),
            ChatRequest::new(model_messages(messages, image_input)).with_tools(tools),
            Some(&options),
        )
        .await
        .map_err(|error| model_error(error, credentials))?;
    let mut cancel = routes::Cancellation::from_watch(cancelled.clone());
    let mut end = None;
    let mut end_quota_signal = None;
    loop {
        let next = tokio::select! { biased;
            event = response.stream.next() => event,
            _ = cancel.cancelled() => {
                return Err(ModelFailure::Cancelled(end.map(Box::new)));
            }
        };
        let Some(event) = next else {
            break;
        };
        match event {
            Ok(ChatStreamEvent::End(mut value)) => {
                end_quota_signal = take_stream_quota(&mut value);
                end = Some(value);
            }
            Ok(_) => {}
            // A refusal already seen is the answer's failure, whatever the stream does after it.
            Err(_) if refused.load(Ordering::SeqCst) => break,
            Err(error) => return Err(model_error(error, credentials)),
        }
    }
    if refused.load(Ordering::SeqCst) {
        let reason = crate::model_failure::Failure::new("refusal", "MODEL_REFUSAL").summary();
        // A refused answer that reached its end is charged its usage before the miss is decided (`Stopped`); a stream
        // that ended without its end has no usage to charge.
        return Err(match end {
            Some(end) => ModelFailure::Stopped {
                reason,
                end: Box::new(end),
                quota_signal: end_quota_signal,
            },
            None => reason.into(),
        });
    }
    let end = end.ok_or_else(|| {
        ModelFailure::Dropped(
            crate::model_failure::Failure::new("network", "INCOMPLETE_STREAM").summary(),
        )
    })?;
    if matches!(end.captured_stop_reason, Some(StopReason::ContentFilter(_))) {
        return Err(ModelFailure::Stopped {
            reason: crate::model_failure::Failure::new("refusal", "MODEL_REFUSAL").summary(),
            end: Box::new(end),
            quota_signal: end_quota_signal,
        });
    }
    if !matches!(
        end.captured_stop_reason,
        Some(StopReason::Completed(_) | StopReason::ToolCall(_))
    ) {
        return Err(ModelFailure::Stopped {
            reason: crate::model_failure::Failure::new("backend", "UNSAFE_FINISH_REASON").summary(),
            end: Box::new(end),
            quota_signal: end_quota_signal,
        });
    }
    Ok((end, end_quota_signal))
}

fn model_error(error: genai::Error, credentials: &[String]) -> ModelFailure {
    let (miss, reason, quota_signal) = routes::classify_genai_error_with_quota(&error, credentials);
    match miss {
        routes::Miss::Dropped => ModelFailure::Dropped(reason),
        routes::Miss::RateLimited { wait } => ModelFailure::RateLimited { reason, wait, quota_signal },
        routes::Miss::Empty | routes::Miss::Failed { .. } => ModelFailure::Terminal { reason, quota_signal },
    }
}

/// Structured source references carried by the model request's tool-result packets.
fn model_request_refs(messages: &[ChatMessage]) -> Vec<Value> {
    fn tool_refs(packet: &Value, refs: &mut Vec<Value>) {
        refs.extend(crate::model_failure::message_refs(packet));
        // MCP text blocks contain serialized structured packets. Decode only those
        // envelopes, never chat fields such as raw_message or ordinary user prose.
        if let Some(blocks) = packet["content"].as_array() {
            for block in blocks.iter().filter(|block| block["type"] == "text") {
                if let Some(packet) = block["text"]
                    .as_str()
                    .and_then(|text| serde_json::from_str::<Value>(text).ok())
                {
                    tool_refs(&packet, refs);
                }
            }
        }
    }
    let mut refs = Vec::new();
    for message in messages {
        for part in &message.content {
            if let ContentPart::ToolResponse(response) = part {
                if let Ok(packet) = serde_json::from_str::<Value>(&response.content) {
                    tool_refs(&packet, &mut refs);
                }
            }
        }
    }
    crate::model_failure::message_refs(&Value::Array(refs))
}

#[cfg(test)]
pub(crate) fn filter_tool_outcome_for_model(
    context: &RuntimeContext,
    tool: &str,
    outcome: &Value,
) -> Result<Value, String> {
    let call = ToolCall {
        call_id: "test-call".into(),
        fn_name: tool.into(),
        fn_arguments: Value::Object(Default::default()),
        thought_signatures: None,
    };
    let key = outcome["_meta"]["herHistory"]["key"].as_str().unwrap_or("");
    let filtered = filter_model_messages_for(context, key, usize::MAX, None, vec![tool_message(&call, outcome)])?;
    let content = filtered[0]
        .content
        .iter()
        .find_map(|part| match part {
            ContentPart::ToolResponse(resp) => Some(resp.content.as_str()),
            _ => None,
        })
        .ok_or_else(|| "missing filtered tool response".to_string())?;
    serde_json::from_str(content).map_err(|e| e.to_string())
}

#[cfg(test)]
fn filter_model_messages(context: &RuntimeContext, messages: Vec<ChatMessage>) -> Result<Vec<ChatMessage>, String> {
    filter_model_messages_for(context, "", usize::MAX, None, messages)
}

/// Filter delivery copies after history replay; never rewrite canonical conversation facts.
fn filter_model_messages_for(
    context: &RuntimeContext,
    conversation: &str,
    cap: usize,
    current: Option<usize>,
    messages: Vec<ChatMessage>,
) -> Result<Vec<ChatMessage>, String> {
    filter_model_messages_with_snapshot(context, conversation, cap, current, messages)
        .map(|(msgs, _)| msgs)
}

fn filter_model_messages_with_snapshot(
    context: &RuntimeContext,
    conversation: &str,
    cap: usize,
    current: Option<usize>,
    messages: Vec<ChatMessage>,
) -> Result<(Vec<ChatMessage>, Value), String> {
    let raw_cfg = context.load_config()?;
    let (cfg, blacklist_only, blacklist_items) =
        crate::model_view::with_blacklist_snapshot(context, &raw_cfg);
    let tokens = crate::activity::known_session_tokens(context);
    let mask = |text: &str| crate::activity::mask_session_tokens(text, &tokens);
    let mut result = Vec::new();
    for (position, mut message) in messages.into_iter().enumerate() {
        if message.role == ChatRole::System {
            let parts: Vec<_> = message
                .content
                .into_iter()
                .map(|part| match part {
                    ContentPart::Text(text) => ContentPart::Text(mask(&text)),
                    other => other,
                })
                .collect();
            message.content = parts.into();
            result.push(message);
            continue;
        }
        if message.role == ChatRole::User {
            handover::refresh_summary_with_view(context, conversation, &cfg, &mut message)?;
        }
        let mut content: Vec<_> = message.content.into_iter().collect();
        let mut source = match content.last() {
            Some(ContentPart::Custom(meta)) if message.role == ChatRole::User && meta.typ() == Some(PROMPT_SOURCE_TYPE) => {
                let source = serde_json::from_value(meta.data["source"].clone())
                    .map_err(|_| "harness prompt source is invalid")?;
                content.pop();
                Some(source)
            }
            _ => None,
        };
        let mut parts = Vec::with_capacity(content.len());
        for (index, part) in content.into_iter().enumerate() {
            parts.push(match part {
                ContentPart::Text(mut text) if message.role == ChatRole::User && index == 0 => {
                    if let Some(PromptSource::Rendered {
                        briefing: true,
                        history_slot: Some(slot),
                        material_span,
                        instruction_spans,
                        ..
                    }) = &mut source {
                        let replacement = if Some(position) == current {
                            let capacity = slot.capacity.min(crate::briefing::Budgets::from_cfg(&cfg).conversation);
                            history::index::current(context, conversation, &cfg, capacity)?.text
                        } else {
                            String::new()
                        };
                        text = slot.replace(
                            &text,
                            instruction_spans,
                            Some(material_span),
                            &replacement,
                        )?;
                    }
                    let delivered = match &source {
                        Some(PromptSource::Chat(prompt)) => mask(&prompt.render(&cfg)),
                        Some(PromptSource::Rendered { snapshot: true, instruction_spans, .. }) => {
                            let stripped = crate::model_view::redact_snapshot_with_instructions(
                                &text,
                                &cfg,
                                instruction_spans,
                            )
                            .unwrap_or_else(|| {
                                crate::model_view::strip_from_model_text_with_instructions(
                                    &text,
                                    &cfg,
                                    instruction_spans,
                                )
                            });
                            mask(&stripped)
                        }
                        Some(PromptSource::Rendered {
                            snapshot: false,
                            briefing: true,
                            instruction_spans,
                            ..
                        }) => mask(&crate::model_view::strip_from_model_text_with_instructions(
                            &text,
                            &cfg,
                            instruction_spans,
                        )),
                        Some(PromptSource::Rendered {
                            snapshot: false,
                            briefing: false,
                            ..
                        }) => crate::model_view::redact_tokens_then_blacklist(
                            &text,
                            &blacklist_only,
                            &tokens,
                        ),
                        None if text.starts_with(handover::SUMMARY_LABEL)
                            || text.starts_with('〔') =>
                        {
                            history::anchor::redact_preserving_citations(&text, &cfg, &tokens)
                        }
                        None => mask(&crate::model_view::strip_text(&text, &cfg)),
                    };
                    ContentPart::Text(delivered)
                }
                ContentPart::Text(text) => ContentPart::Text(
                    crate::model_view::redact_tokens_then_blacklist(&text, &cfg, &tokens),
                ),
                ContentPart::ReasoningContent(text) => ContentPart::ReasoningContent(
                    crate::model_view::redact_tokens_then_blacklist(&text, &cfg, &tokens),
                ),
                ContentPart::ToolCall(mut call) => {
                    call.fn_arguments = filter_tool_call_arguments(&call.fn_arguments, &cfg, &tokens);
                    ContentPart::ToolCall(call)
                }
                ContentPart::ToolResponse(mut response) => {
                    response.content = if let Some(name @ ("history_lookup" | "qq_get_message_detail")) = response.fn_name.as_deref() {
                        history::replay_with_view(
                            context,
                            conversation,
                            name,
                            Some(&raw_cfg),
                            Some(&blacklist_items),
                            &cfg,
                            &response.content,
                            cap,
                        )
                            .unwrap_or_else(|_| tools::error("当前无法读取这段记录。"))
                            .to_string()
                    } else {
                        mask(&filter_tool_text(&response.content, &cfg, response.fn_name.as_deref())?)
                    };
                    ContentPart::ToolResponse(response)
                }
                other => other,
            });
        }
        message.content = parts.into();
        result.push(message);
    }
    Ok((result, cfg))
}

fn filter_tool_call_arguments(value: &Value, cfg: &Value, tokens: &[String]) -> Value {
    match value {
        Value::String(s) => Value::String(crate::model_view::redact_tokens_then_blacklist(
            s, cfg, tokens,
        )),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|v| filter_tool_call_arguments(v, cfg, tokens))
                .collect(),
        ),
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            let mut collided = std::collections::HashSet::new();
            for (k, v) in map {
                if matches!(
                    k.as_str(),
                    "unansweredReachOuts"
                        | "lastReachOutTarget"
                        | "reachOutPending"
                        | "memberImpressions"
                        | "memberLastSeenAt"
                        | "activeTopics"
                        | "pendingThoughts"
                ) {
                    continue;
                }
                let masked_k = crate::model_view::redact_tokens_then_blacklist(k, cfg, tokens);
                if collided.contains(&masked_k) {
                    continue;
                }
                if out.contains_key(&masked_k) {
                    out.shift_remove(&masked_k);
                    collided.insert(masked_k);
                    continue;
                }
                out.insert(masked_k, filter_tool_call_arguments(v, cfg, tokens));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

#[cfg(test)]
fn finalize_model_messages(
    context: &RuntimeContext,
    messages: Vec<ChatMessage>,
) -> Result<Vec<ChatMessage>, String> {
    finalize_model_messages_with_expected(context, messages, None)
}

/// Apply final-copy session-token masking and `model_view` filtering AFTER `budget::fit`
/// (`preview_tool_results` / `off_menu_as_text`), failing closed if the merged blacklist
/// drifted since the preceding replay projection phase.
fn finalize_model_messages_with_expected(
    context: &RuntimeContext,
    messages: Vec<ChatMessage>,
    expected_view: Option<&Value>,
) -> Result<Vec<ChatMessage>, String> {
    let raw_cfg = context.load_config()?;
    let (cfg, _, _) = crate::model_view::with_blacklist_snapshot(context, &raw_cfg);
    if expected_view.is_some_and(|expected| {
        expected["socialV2"]["context"]["stripFromModelText"]
            != cfg["socialV2"]["context"]["stripFromModelText"]
    }) {
        return Err("model blacklist changed during projection".into());
    }
    let tokens = crate::activity::known_session_tokens(context);
    let mask = |text: &str| crate::activity::mask_session_tokens(text, &tokens);
    let mut result = Vec::with_capacity(messages.len());
    for mut message in messages {
        let role = message.role.clone();
        let mut parts = Vec::with_capacity(message.content.len());
        for (index, part) in message.content.into_iter().enumerate() {
            parts.push(match part {
                ContentPart::Text(text) => {
                    if role == ChatRole::User
                        && (text.starts_with(handover::SUMMARY_LABEL) || text.starts_with('〔'))
                    {
                        ContentPart::Text(history::anchor::redact_preserving_citations(
                            &text,
                            &cfg,
                            &tokens,
                        ))
                    } else if role == ChatRole::Assistant
                        || (role == ChatRole::User && index > 0)
                    {
                        ContentPart::Text(crate::model_view::redact_tokens_then_blacklist(
                            &text, &cfg, &tokens,
                        ))
                    } else {
                        ContentPart::Text(mask(&text))
                    }
                }
                ContentPart::ReasoningContent(text) => ContentPart::ReasoningContent(
                    crate::model_view::redact_tokens_then_blacklist(&text, &cfg, &tokens),
                ),
                ContentPart::ToolCall(mut call) => {
                    call.fn_arguments =
                        filter_tool_call_arguments(&call.fn_arguments, &cfg, &tokens);
                    ContentPart::ToolCall(call)
                }
                ContentPart::ToolResponse(mut response) => {
                    response.content = mask(&response.content);
                    ContentPart::ToolResponse(response)
                }
                other => other,
            });
        }
        message.content = parts.into();
        result.push(message);
    }
    Ok(result)
}

fn filter_tool_text(text: &str, cfg: &Value, tool: Option<&str>) -> Result<String, String> {
    let Ok(mut data) = serde_json::from_str::<Value>(text) else {
        return Ok(crate::model_view::strip_from_model_text(text, cfg));
    };
    if let (Some(tool), Some(source)) = (tool, data.pointer("/_meta/herMemoryResult")) {
        if !tool.starts_with("memory_") || source["v"] != 1 || source["name"] != tool {
            return Err("harness memory result source is invalid".into());
        }
        let rendered = crate::mcp::format_tool_result(tool, &source["args"], &source["data"], cfg)
            .map_err(|_| "harness memory result could not be formatted")?;
        data["content"] = serde_json::json!([{"type":"text","text":rendered}]);
        if let Some(meta) = data.get_mut("_meta").and_then(Value::as_object_mut) {
            meta.remove("herMemoryResult");
        }
        if data["_meta"]
            .as_object()
            .is_some_and(|meta| meta.is_empty())
        {
            if let Some(object) = data.as_object_mut() {
                object.remove("_meta");
            }
        }
        return Ok(data.to_string());
    }
    // Decode serialized QQ packets before stripping chat fields; IDs and cursors stay intact.
    if let Some(blocks) = data.get_mut("content").and_then(Value::as_array_mut) {
        for block in blocks {
            if block["type"] == "text" {
                if let Some(text) = block["text"].as_str() {
                    let copy = if tool == Some(interactions::ASK) {
                        crate::model_view::strip_from_model_text(text, cfg)
                    } else {
                        filter_tool_text(text, cfg, None)?
                    };
                    block["text"] = Value::String(copy);
                }
            }
        }
        return Ok(data.to_string());
    }
    Ok(crate::model_view::strip_model_chat_data(&data, cfg).to_string())
}

/// Preview every oversized tool response of a delivery copy; other parts, images included, pass unchanged.
fn preview_tool_results(messages: Vec<ChatMessage>, cap: usize) -> Vec<ChatMessage> {
    let mut result = Vec::new();
    for mut message in messages {
        let mut parts = Vec::new();
        for part in message.content {
            parts.push(match part {
                ContentPart::ToolResponse(mut response) => {
                    response.content = preview_tool_text(&response.content, cap);
                    ContentPart::ToolResponse(response)
                }
                other => other,
            });
        }
        message.content = parts.into();
        result.push(message);
    }
    result
}

/// The model copy of one tool result. A result longer than `cap` characters becomes one MCP result:
/// the longest leading part of its text that keeps the whole copy within `cap`, a note that the rest
/// was omitted, and the original error flag and class. Canonical facts keep the whole result.
fn preview_tool_text(text: &str, cap: usize) -> String {
    if text.chars().count() <= cap {
        return text.to_string();
    }
    let data = serde_json::from_str::<Value>(text).ok();
    let body = data
        .as_ref()
        .and_then(|data| data["content"].as_array())
        .map(|blocks| {
            blocks
                .iter()
                .filter(|block| block["type"] == "text")
                .filter_map(|block| block["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_else(|| text.to_string());
    let error_flag = data.as_ref().and_then(|data| data.get("isError"));
    let error_class = data.as_ref().and_then(|data| data.pointer("/structuredContent/class"));
    // Byte offsets of every character boundary, so a prefix never splits a character.
    let ends: Vec<usize> = body
        .char_indices()
        .map(|(at, _)| at)
        .chain(std::iter::once(body.len()))
        .collect();
    let total = ends.len() - 1;
    let build = |shown: usize| {
        let leading = &body[..ends[shown]];
        let note = format!("[Tool result too long: showing the first {shown} of {total} characters of its text; the rest of the result was omitted.]");
        let mut copy = serde_json::json!({"content":[
            {"type":"text","text":leading},
            {"type":"text","text":note}
        ]});
        if let Some(flag) = error_flag {
            copy["isError"] = flag.clone();
        }
        if let Some(class) = error_class {
            copy["structuredContent"] = serde_json::json!({"class": class});
        }
        copy.to_string()
    };
    // The serialized copy never shrinks as the prefix grows: bisect for the longest one that fits.
    let (mut low, mut high) = (0, total);
    while low < high {
        let mid = low + (high - low).div_ceil(2);
        if build(mid).chars().count() <= cap {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    build(low)
}

/// Keep binary image parts in the canonical tool fact; never embed their base64 in model text.
fn tool_message(call: &ToolCall, outcome: &Value) -> ChatMessage {
    let mut text = outcome.clone();
    let mut images = Vec::new();
    if let Some(blocks) = text["content"].as_array_mut() {
        blocks.retain(|block| {
            if block["type"] != "image" {
                return true;
            }
            if let (Some(mime), Some(data)) = (block["mimeType"].as_str(), block["data"].as_str()) {
                images.push(ContentPart::Binary(Binary::from_base64(mime, data, None)));
            }
            false
        });
    }
    let mut message = ChatMessage::tool(ToolResponse::from_tool_call(call, text.to_string()));
    message.content.extend(images);
    message
}

/// Chat Completions accepts vision on user messages. Complete every tool response in a round
/// before attaching its images, preserving provider call/result adjacency on live use and replay.
/// A route without image input (`image_input` false) gets `NO_IMAGE_INPUT` text in place of every
/// image part, inbound or from a tool, live and on replay; canonical facts keep the image.
fn model_messages(messages: Vec<ChatMessage>, image_input: bool) -> Vec<ChatMessage> {
    let mut result = Vec::new();
    let mut images = Vec::new();
    for mut message in messages {
        if message.role == ChatRole::Tool {
            let mut parts = Vec::new();
            for part in message.content {
                match part {
                    ContentPart::Binary(binary) => images.push(ContentPart::Binary(binary)),
                    ContentPart::ToolResponse(ref response) => {
                        images.push(ContentPart::Text(format!(
                            "Images from tool call {}:",
                            response.call_id
                        )));
                        parts.push(part);
                    }
                    _ => parts.push(part),
                }
            }
            message.content = parts.into();
        } else if !images.is_empty() {
            if images.iter().any(|p| matches!(p, ContentPart::Binary(_))) {
                result.push(ChatMessage::user(std::mem::take(&mut images)));
            } else {
                images.clear();
            }
        }
        result.push(message);
    }
    if images.iter().any(|p| matches!(p, ContentPart::Binary(_))) {
        result.push(ChatMessage::user(images));
    }
    if !image_input {
        for message in result
            .iter_mut()
            .filter(|message| message.role == ChatRole::User)
        {
            for part in message.content.iter_mut() {
                if matches!(part, ContentPart::Binary(binary) if binary.is_image()) {
                    *part = ContentPart::Text(NO_IMAGE_INPUT.to_string());
                }
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ticket219_core_turn_capture_masks_its_credential_snapshot() {
        let route = ModelRoute {
            endpoint: String::new(),
            credentials: vec!["fixture-previous-key".into()],
            routes: Vec::new(),
            configured: Vec::new(),
            start: 0,
        };
        let request = ChatRequest::new(vec![ChatMessage::user("before fixture-previous-key after")]);
        let capture = route.capture_request("fixture", 1, &request).to_string();
        assert!(capture.contains("before [REDACTED] after"), "turn capture missed the captured credential");
    }

    #[test]
    fn qq_tool_text_schemas_filter_delivery_and_replay_without_mutating_facts() {
        let cfg = json!({"socialV2":{"context":{"stripFromModelText":["WORD"]}}});
        for (field, value, expected) in [
            ("formatted", json!("WORD memory"), json!("【已隐藏】 memory")),
            ("block", json!("WORD slang"), json!("【已隐藏】 slang")),
            ("meaning", json!("WORD meaning"), json!("【已隐藏】 meaning")),
            ("usage", json!("WORD usage"), json!("【已隐藏】 usage")),
            ("example", json!("WORD example"), json!("【已隐藏】 example")),
            ("messages", json!("WORD message"), json!("【已隐藏】 message")),
            ("messages", json!(["WORD first","WORD second"]), json!(["【已隐藏】 first","【已隐藏】 second"])),
        ] {
            let packet = json!({field:value,"messageId":"WORD-id"});
            let original = json!({"content":[{"type":"text","text":packet.to_string()}]}).to_string();
            // Live delivery and history replay both regenerate from this same canonical fact.
            for _ in 0..2 {
                let copy: Value = serde_json::from_str(&filter_tool_text(&original, &cfg, Some("qq_read")).unwrap()).unwrap();
                let delivered: Value = serde_json::from_str(copy["content"][0]["text"].as_str().unwrap()).unwrap();
                assert_eq!(delivered[field], expected, "{field}");
                assert_eq!(delivered["messageId"], "WORD-id");
            }
            assert_eq!(filter_tool_text(&original, &json!({}), Some("qq_read")).unwrap(), original,
                "removing the filter restores the original {field}");
        }
    }

    #[test]
    fn prompt_text_delivery_filter_never_adds_a_denied_term() {
        // Replaying prompt facts preserves instructions and redacts only the chat payload.
        let root = crate::install_root::development_root(std::env::temp_dir().join(format!(
            "her-140-delivery-{}",
            crate::turn_ledger::mint_id("")
        )));
        for dir in ["config", "data", "resources"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let cfg = json!({"consoleToken":"fixture-console-token-140","socialV2":{"context":{"stripFromModelText":["鲸鱼","\n\n"]}}});
        std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
        std::fs::write(root.join("data/social-v2.json"), "{}").unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            r#"{"dsh":"http://127.0.0.1:43101","model":"http://127.0.0.1:43102","onebot":"http://127.0.0.1:43103"}"#,
        )
        .unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        let sent = vec![
            bridge_user_message(
                ChatMessage::user("【别像客服】D鲸鱼SH\n\n鲸鱼好"),
                &PromptSource::Chat(crate::chat::build_prompt("【别像客服】D鲸鱼SH", false, None, "鲸鱼好", "")),
            ),
            bridge_user_message(
                ChatMessage::user("【别像客服】D\n\nSH"),
                &PromptSource::Rendered { snapshot: false, briefing: false, history_slot: None, material_span: None, material_tracked: false, instruction_spans: Vec::new() },
            ),
            ChatMessage::assistant("a鲸鱼b"),
        ];
        let delivered = filter_model_messages(&context, sent).unwrap();
        let texts: Vec<String> = delivered.iter().map(|m| m.content.joined_texts().unwrap_or_default()).collect();
        std::fs::remove_dir_all(root).unwrap();
        for text in &texts {
            assert!(!crate::model_text_policy::denied_terms(text).contains(&"dsh".to_string()), "{text}");
        }
        assert_eq!(texts, ["【别像客服】D【已隐藏】SH【已隐藏】【已隐藏】好", "【别像客服】D\n\nSH", "a【已隐藏】b"]);
    }

    #[test]
    fn two_conversations_can_admit_together_on_a_fresh_database() {
        let root = crate::install_root::development_root(std::env::temp_dir().join(format!(
            "her-67-concurrent-{}",
            crate::turn_ledger::mint_id("")
        )));
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        for dir in ["config", "data", "resources"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        // Reserve the only model endpoint; cancellation happens before any request.
        let model = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let endpoint = format!("http://{}", model.local_addr().unwrap());
        let cfg =
            json!({"consoleToken":"fixture-console-token-67", "harness":{"model":"fake-chat"}});
        std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
        std::fs::write(
            root.join("config/harness-api-key"),
            "synthetic-concurrency-key",
        )
        .unwrap();
        std::fs::write(root.join("data/social-v2.json"), "{}").unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            json!({"dsh":endpoint,"model":endpoint,"onebot":endpoint}).to_string(),
        )
        .unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        let db = rusqlite::Connection::open(root.join("data/conversations.db")).unwrap();
        // No schema exists. Hold the first writer so both initializers start together.
        db.execute_batch("PRAGMA journal_mode=WAL; BEGIN IMMEDIATE;")
            .unwrap();
        let start = Arc::new(std::sync::Barrier::new(3));
        let (tx, rx) = std::sync::mpsc::channel();
        let workers: Vec<_> = (1..=2)
            .map(|n| {
                let (context, cfg, start, tx) =
                    (context.clone(), cfg.clone(), start.clone(), tx.clone());
                std::thread::spawn(move || {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .unwrap();
                    start.wait();
                    let result = runtime.block_on(async {
                        let harness = Harness::open(&context)?;
                        let id = format!("concurrent-{n}");
                        let mut turn = harness.admit(TurnRequest {
                            id: id.clone(),
                            conversation: format!("group:{n}"),
                            generation: "first".into(),
                            prompt: "simultaneous first input".into(),
                            media: Vec::new(),
                            profile: "plain".into(),
                            route: ModelRoute::from_runtime(&context, &cfg)?,
                            deadline: Duration::from_secs(3),
                            tools: Tools::empty(),
                            limits: Limits::from_config(&cfg),
                        })?;
                        turn.cancel();
                        let _ = turn.wait().await;
                        if !matches!(harness.status(&id)?, Some(Status::Cancelled)) {
                            return Err("admitted turn was not durably cancelled".to_string());
                        }
                        Ok(())
                    });
                    tx.send(result).unwrap();
                })
            })
            .collect();
        start.wait();
        let early = rx.recv_timeout(Duration::from_millis(400));
        db.execute_batch("COMMIT;").unwrap();
        for worker in workers {
            worker.join().unwrap();
        }
        assert!(
            early.is_err(),
            "admission escaped the held initialization lock: {early:?}"
        );
        for result in rx.try_iter() {
            assert!(
                result.is_ok(),
                "concurrent first admission failed: {result:?}"
            );
        }
        assert_eq!(
            db.query_row("SELECT count(*) FROM sessions", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            2
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM turns", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            2
        );
    }

    /// A one-text-block MCP result whose serialized form is exactly `chars` characters.
    fn tool_preview_result(chars: usize) -> String {
        let empty = json!({"content":[{"type":"text","text":""}]}).to_string();
        json!({"content":[{"type":"text","text":"a".repeat(chars - empty.chars().count())}]})
            .to_string()
    }

    /// The shown text, the note and the parsed copy of a preview, after checking it fits the cap.
    fn tool_preview_parts(copy: &str, cap: usize) -> (String, String, Value) {
        assert!(
            copy.chars().count() <= cap,
            "preview exceeds the cap: {} > {cap}",
            copy.chars().count()
        );
        let data: Value = serde_json::from_str(copy).unwrap();
        let blocks = data["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 2, "a preview holds its text and one note: {copy}");
        (
            blocks[0]["text"].as_str().unwrap().to_string(),
            blocks[1]["text"].as_str().unwrap().to_string(),
            data,
        )
    }

    #[test]
    fn tool_preview_keeps_a_result_at_the_cap_and_previews_one_character_over() {
        let at_cap = tool_preview_result(1_000);
        assert_eq!(at_cap.chars().count(), 1_000);
        assert_eq!(
            preview_tool_text(&at_cap, 1_000),
            at_cap,
            "a result at the cap is delivered whole"
        );
        let over = tool_preview_result(1_001);
        let (shown, note, data) = tool_preview_parts(&preview_tool_text(&over, 1_000), 1_000);
        assert!(
            !shown.is_empty() && shown.chars().all(|c| c == 'a'),
            "{shown}"
        );
        let total = 1_001
            - json!({"content":[{"type":"text","text":""}]})
                .to_string()
                .chars()
                .count();
        assert_eq!(
            note,
            format!(
                "[Tool result too long: showing the first {} of {total} characters of its text; the rest of the result was omitted.]",
                shown.chars().count()
            )
        );
        assert!(
            data.get("isError").is_none(),
            "a successful result stays successful: {data}"
        );
    }

    #[test]
    fn tool_preview_of_a_web_fetch_result_keeps_its_leading_text_and_error_flag_within_the_cap() {
        // The web_fetch outcome shape: the page as pretty JSON in one text block. Its quotes and
        // newlines are escaped again on the wire, so the copy is longer than the text it shows.
        let page = serde_json::to_string_pretty(&json!({
            "url": "https://example.invalid/long-page",
            "text": format!("HEAD175 {} TAIL175", "a \"quoted\" line\n".repeat(4_000)),
        }))
        .unwrap();
        for is_error in [false, true] {
            let mut outcome = json!({"content":[{"type":"text","text":page}]});
            outcome["isError"] = json!(is_error);
            let (shown, note, data) =
                tool_preview_parts(&preview_tool_text(&outcome.to_string(), 8_000), 8_000);
            assert!(page.starts_with(&shown), "the preview is the leading text");
            assert!(shown.contains("HEAD175") && !shown.contains("TAIL175"));
            assert!(
                note.contains(&format!("of {} characters", page.chars().count())),
                "{note}"
            );
            assert_eq!(data["isError"], json!(is_error), "{data}");
        }
    }

    #[test]
    fn tool_preview_counts_characters_not_bytes_and_accepts_plain_text() {
        let wide = json!({"content":[{"type":"text","text":"你".repeat(3_000)}]}).to_string();
        let (shown, note, _) = tool_preview_parts(&preview_tool_text(&wide, 1_000), 1_000);
        // The envelope and the note take under 200 characters; a byte count would show about 270.
        assert!(
            shown.chars().count() >= 800,
            "the preview was cut by bytes: {}",
            shown.chars().count()
        );
        assert!(
            note.contains(&format!(
                "the first {} of 3000 characters",
                shown.chars().count()
            )),
            "{note}"
        );
        let plain = "x".repeat(1_500);
        let (shown, _, _) = tool_preview_parts(&preview_tool_text(&plain, 1_000), 1_000);
        assert!(!shown.is_empty() && plain.starts_with(&shown), "{shown}");
    }

    #[test]
    fn tool_preview_of_a_memory_search_result_previews_the_rendered_model_copy() {
        let content = format!("HEAD175 {} TAIL175", "filler ".repeat(300));
        let hit = json!({"id":7,"owner_id":"private:8808","scope":"session","kind":"fact",
            "subject":null,"content":content,"score":1.0,"tags":null,"source":"agent",
            "importance":0.5,"pinned":0,"hits":0,"created_at":1,"last_used_at":null,
            "owner_type":"session","archived":0,"expires_at":null});
        let original = json!({"content":[{"type":"text","text":"canonical rendering"}],
            "_meta":{"herMemoryResult":{"v":1,"name":"memory_search","args":{},
            "data":{"ok":true,"count":1,"memories":[hit]}}}})
        .to_string();
        let filtered = filter_tool_text(&original, &json!({}), Some("memory_search")).unwrap();
        let (shown, _, data) = tool_preview_parts(&preview_tool_text(&filtered, 1_000), 1_000);
        assert!(shown.starts_with("1. [#7 推断·fact] HEAD175 filler"), "{shown}");
        assert!(!shown.contains("TAIL175"), "{shown}");
        assert!(
            data.get("_meta").is_none(),
            "the internal source never reaches the model: {data}"
        );
    }

    #[test]
    fn tool_preview_cap_defaults_to_8000_characters_and_is_clamped() {
        for (harness, expected) in [
            (json!({}), 8_000_usize),
            (json!({"toolResultChars":2_500}), 2_500),
            (json!({"toolResultChars":1}), 1_000),
            (json!({"toolResultChars":-1}), 1_000),
            (json!({"toolResultChars":2500.0}), 2_500),
            (json!({"toolResultChars":5_000_000}), 100_000),
            (json!({"toolResultChars":"large"}), 8_000),
        ] {
            assert_eq!(
                Limits::from_config(&json!({ "harness": harness })).tool_result_chars,
                expected,
                "{harness}"
            );
        }
    }

    #[test]
    fn tool_preview_shortens_each_long_tool_response_and_keeps_other_parts() {
        let call = |id: &str| ToolCall {
            call_id: id.into(),
            fn_name: "web_fetch".into(),
            fn_arguments: json!({}),
            thought_signatures: None,
        };
        let long = json!({"content":[{"type":"text","text":"b".repeat(2_000)},
            {"type":"image","mimeType":"image/png","data":"iVBORw0KGgo="}]});
        let short = json!({"content":[{"type":"text","text":"short result"}]});
        let prompt = "c".repeat(2_000);
        let delivered = preview_tool_results(
            vec![
                ChatMessage::user(prompt.clone()),
                tool_message(&call("long-call"), &long),
                tool_message(&call("short-call"), &short),
            ],
            1_000,
        );
        let responses: Vec<(String, String)> = delivered
            .iter()
            .flat_map(|m| &m.content)
            .filter_map(|part| match part {
                ContentPart::ToolResponse(r) => Some((r.call_id.clone(), r.content.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(responses.len(), 2);
        assert_eq!(responses[0].0, "long-call");
        tool_preview_parts(&responses[0].1, 1_000);
        assert_eq!(responses[1], ("short-call".to_string(), short.to_string()));
        assert!(
            delivered
                .iter()
                .flat_map(|m| &m.content)
                .any(|p| matches!(p, ContentPart::Text(text) if *text == prompt)),
            "user text is not a tool result"
        );
        assert!(
            delivered
                .iter()
                .flat_map(|m| &m.content)
                .any(|p| matches!(p, ContentPart::Binary(_))),
            "tool images are separate parts and stay"
        );
    }

    #[test]
    fn item13_blacklist_strips_rendered_without_snapshot_and_post_fit_masks_final_copy() {
        let root = crate::install_root::development_root(std::env::temp_dir().join(format!(
            "her-item13-harness-{}",
            crate::turn_ledger::mint_id("")
        )));
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        for dir in ["config", "data", "resources"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let cfg = json!({
            "consoleToken": "fixture-console-token-13",
            "socialV2": { "context": { "stripFromModelText": ["\n\n", "CFGSECRET"] } }
        });
        std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
        std::fs::write(
            root.join("config/model-text-blacklist.json"),
            r#"{"strip":["BLACKLISTED"]}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("data/social-v2.json"),
            r#"{"conversations":{"group:99":{"agentToken":"known-sess-tok-abcdef123456"}}}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            r#"{"model":"http://127.0.0.1:43102","onebot":"http://127.0.0.1:43103"}"#,
        )
        .unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        // PromptSource::Rendered { snapshot: false } preserves "\n\n" in role_prefix while stripping blacklist terms.
        let rendered_msg = bridge_user_message(
            ChatMessage::user("role_prefix\n\nBLACKLISTED"),
            &PromptSource::Rendered { snapshot: false, briefing: false, history_slot: None, material_span: None, material_tracked: false, instruction_spans: Vec::new() },
        );
        let filtered = filter_model_messages(&context, vec![rendered_msg]).unwrap();
        let text = filtered[0].content.joined_texts().unwrap_or_default();
        assert_eq!(
            text, "role_prefix\n\n【已隐藏】",
            "PromptSource::Rendered without snapshot must preserve \\n\\n and strip blacklist: {text}"
        );

        let lookup = ToolCall {
            call_id: "history-call".into(),
            fn_name: "history_lookup".into(),
            fn_arguments: json!({
                "keyword":"CFGSECRET", "speaker":"BLACKLISTED", "limit":7,
                "unexpected":{"BLACKLISTED":["CFGSECRET","known-sess-tok-abcdef123456"]}
            }),
            thought_signatures: None,
        };
        let message = ChatMessage::assistant(vec![ContentPart::ToolCall(lookup.clone())]);
        for filtered in [
            filter_model_messages(&context, vec![message.clone()]).unwrap(),
            finalize_model_messages(&context, vec![message]).unwrap(),
        ] {
            let Some(ContentPart::ToolCall(call)) = filtered[0].content.iter().next() else {
                panic!("history call missing")
            };
            let viewed = call.fn_arguments.to_string();
            assert_eq!(call.fn_arguments["limit"], 7);
            assert!(
                !viewed.contains("CFGSECRET")
                    && !viewed.contains("BLACKLISTED")
                    && !viewed.contains("known-sess-tok-abcdef123456"),
                "history tool arguments bypassed model filtering"
            );
        }
        assert_eq!(lookup.fn_arguments["keyword"], "CFGSECRET");

        // Post-fit final-copy filtering & masking after preview_tool_results + off_menu_as_text.
        let off_menu_call = ToolCall {
            call_id: "c1".into(),
            fn_name: "legacy_tool".into(),
            fn_arguments: json!({"token": "known-sess-tok-abcdef123456", "q": "CFGSECRET"}),
            thought_signatures: None,
        };
        let long_result = json!({
            "content": [{"type": "text", "text": format!("{} CFGSECRET known-sess-tok-abcdef123456", "a".repeat(200))}]
        });
        let post_fit = vec![
            ChatMessage::system("sys known-sess-tok-abcdef123456"),
            ChatMessage::assistant(vec![ContentPart::ToolCall(off_menu_call.clone())]),
            tool_message(&off_menu_call, &long_result),
        ];
        let filtered_pre = filter_model_messages(&context, post_fit).unwrap();
        let round_range = 1..3;
        let (_, fitted) = budget::fit(
            filtered_pre,
            std::slice::from_ref(&round_range),
            &[],
            Limits { tool_result_chars: 80, ..Limits::from_config(&cfg) },
            10_000,
        );
        let finalized = finalize_model_messages(&context, fitted).unwrap();
        let joined: Vec<String> = finalized
            .iter()
            .map(|m| m.content.joined_texts().unwrap_or_default())
            .collect();
        for item in &joined {
            assert!(
                !item.contains("known-sess-tok-abcdef123456"),
                "post-fit final copy leaked session token: {item}"
            );
            assert!(
                !item.contains("CFGSECRET"),
                "post-fit final copy leaked stripped term: {item}"
            );
        }
    }

    #[test]
    fn rendered_snapshot_true_redacts_non_object_fallback() {
        let root = crate::install_root::development_root(std::env::temp_dir().join(format!(
            "her-469-snap-fallback-{}",
            crate::turn_ledger::mint_id("")
        )));
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        for dir in ["config", "data", "resources"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let cfg = json!({
            "consoleToken": "fixture-console-token-469",
            "socialV2": { "context": { "stripFromModelText": ["CFGSECRET"] } }
        });
        std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
        std::fs::write(root.join("data/social-v2.json"), "{}").unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            r#"{"model":"http://127.0.0.1:43102","onebot":"http://127.0.0.1:43103"}"#,
        )
        .unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        let msg = bridge_user_message(
            ChatMessage::user("header CFGSECRET\n【本次消息快照】\n12345 CFGSECRET"),
            &PromptSource::Rendered { snapshot: true, briefing: true, history_slot: None, material_span: None, material_tracked: true, instruction_spans: Vec::new() },
        );
        let filtered = filter_model_messages(&context, vec![msg]).unwrap();
        let text = filtered[0].content.joined_texts().unwrap_or_default();
        assert!(
            !text.contains("CFGSECRET"),
            "non-object snapshot fallback must still redact text: {text}"
        );
    }

    #[test]
    fn delta_and_full_instruction_spans_survive_token_and_credential_transforms() {
        let root = crate::install_root::development_root(std::env::temp_dir().join(format!(
            "her-469-span-shift-{}",
            crate::turn_ledger::mint_id("")
        )));
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        for dir in ["config", "data", "resources"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let cfg = json!({
            "consoleToken": "fixture-console-token-469s",
            "socialV2": { "context": { "stripFromModelText": ["不能"] } }
        });
        std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
        std::fs::write(root.join("data/social-v2.json"), "{}").unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            r#"{"model":"http://127.0.0.1:43102","onebot":"http://127.0.0.1:43103"}"#,
        )
        .unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();

        let tok = "abcdef01abcdef01abcdef01abcdef01abcdef01abcdef01";
        let cred = "fixture-secret-credential-469";
        let instr = crate::prompt::BRIEFING_RETRIEVAL_TEXT;
        let prefix = format!("tok={tok} key={cred}\n");
        let start = prefix.len();
        let end = start + instr.len();
        let raw = format!("{prefix}{instr}\n【本次消息快照】\n{{\"messages\":[{{\"seq\":1,\"text\":\"不能msg\"}}]}}");
        let mut spans = vec![(start, end)];

        let masked = crate::model_view::transform_preserving_spans(&raw, &mut spans, |text| {
            crate::activity::mask_session_tokens(text, &[tok.to_string()])
        });
        let redacted = crate::model_view::transform_preserving_spans(&masked, &mut spans, |text| {
            routes::redact_credentials(text, &[cred.to_string()])
        });

        let msg = bridge_user_message(
            ChatMessage::user(&redacted),
            &PromptSource::Rendered {
                snapshot: true,
                briefing: true,
                history_slot: None,
                material_span: None,
                material_tracked: true,
                instruction_spans: spans,
            },
        );
        let delivered = filter_model_messages(&context, vec![msg]).unwrap();
        let out = delivered[0].content.joined_texts().unwrap_or_default();
        assert!(out.contains(instr), "remapped retrieval instruction must survive: {out}");
        assert!(!out.contains("不能msg"), "chat packet must still strip 不能: {out}");
        assert!(!out.contains(tok) && !out.contains(cred), "tokens and credentials must be masked: {out}");
    }

    #[test]
    fn rendered_briefing_without_snapshot_preserves_spans_and_strips_cfg() {
        let root = crate::install_root::development_root(std::env::temp_dir().join(format!(
            "her-briefing-nosnap-{}",
            crate::turn_ledger::mint_id("")
        )));
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        for dir in ["config", "data", "resources"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let cfg = json!({
            "consoleToken": "fixture-console-token-nosnap",
            "socialV2": { "context": { "stripFromModelText": ["不能", "CFGSECRET"] } }
        });
        std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
        std::fs::write(
            root.join("config/model-text-blacklist.json"),
            r#"{"strip":["BLACKLISTED","不能"]}"#,
        )
        .unwrap();
        std::fs::write(root.join("data/social-v2.json"), "{}").unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            r#"{"model":"http://127.0.0.1:43102","onebot":"http://127.0.0.1:43103"}"#,
        )
        .unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();

        let instr = crate::prompt::BRIEFING_RETRIEVAL_TEXT;
        let prefix = "CFGSECRET BLACKLISTED\n";
        let raw = format!("{prefix}{instr}tail 不能 CFGSECRET");
        let start = prefix.len();
        let end = start + instr.len();
        let full_msg = bridge_user_message(
            ChatMessage::user(&raw),
            &PromptSource::Rendered {
                snapshot: false,
                briefing: true,
                history_slot: None,
                material_span: None,
                material_tracked: true,
                instruction_spans: vec![(start, end)],
            },
        );
        let delta_msg = bridge_user_message(
            ChatMessage::user("delta CFGSECRET BLACKLISTED"),
            &PromptSource::Rendered {
                snapshot: false,
                briefing: true,
                history_slot: None,
                material_span: None,
                material_tracked: true,
                instruction_spans: Vec::new(),
            },
        );
        let delivered = filter_model_messages(&context, vec![full_msg, delta_msg]).unwrap();
        let full_out = delivered[0].content.joined_texts().unwrap_or_default();
        let delta_out = delivered[1].content.joined_texts().unwrap_or_default();
        assert!(full_out.contains(instr), "instruction_spans must survive without snapshot: {full_out}");
        assert!(!full_out.contains("CFGSECRET") && !full_out.contains("BLACKLISTED"), "{full_out}");
        assert!(!full_out.contains("tail 不能"), "outside spans must still strip 不能: {full_out}");
        assert_eq!(delta_out, "delta 【已隐藏】 【已隐藏】");
    }

    #[test]
    fn wave_d_tool_call_collision_empty_tokens_single_blacklist_read_and_citations() {
        let root = crate::install_root::development_root(std::env::temp_dir().join(format!(
            "her-wave-d-proj-{}",
            crate::turn_ledger::mint_id("")
        )));
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        for dir in ["config", "data", "resources"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let cfg = json!({
            "consoleToken": "fixture-console-token-wd",
            "socialV2": { "context": { "stripFromModelText": ["23", "SEC"] } }
        });
        std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
        std::fs::write(root.join("config/model-text-blacklist.json"), r#"{"strip":["BL"]}"#).unwrap();
        std::fs::write(root.join("data/social-v2.json"), "{}").unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            r#"{"model":"http://127.0.0.1:43102","onebot":"http://127.0.0.1:43103"}"#,
        )
        .unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();

        // 1. Key collision in ToolCall arguments drops colliding masked keys fail-closed;
        //    empty known session tokens still mask 48-hex shapes in ToolCall arguments.
        let hex48 = "ab".repeat(24);
        let call = ToolCall {
            call_id: "c-col".into(),
            fn_name: "any_tool".into(),
            fn_arguments: json!({
                "SECa": "v1",
                "BL": "v2",
                "SEC": "first",
                "k2": format!("tok={hex48}"),
            }),
            thought_signatures: None,
        };
        let call2 = ToolCall {
            call_id: "c-col2".into(),
            fn_name: "any_tool".into(),
            fn_arguments: json!({
                "SEC": "keep-or-drop",
                "BL": "collides-with-SEC-after-strip",
                "hex": hex48,
            }),
            thought_signatures: None,
        };
        let mut summary1 = handover::summary_message("〔记录 #123–#123｜2026-01-01〕\n讨论 #123 和 #45 和 BL");
        let summary2 = handover::summary_message("〔记录 #45–#45｜2026-01-01〕\n再次提到 #45 和 #123");
        let _ = &mut summary1;

        let probe = crate::model_view::install_blacklist_read_probe(&context);
        let filtered = filter_model_messages(
            &context,
            vec![
                summary1,
                ChatMessage::assistant(vec![ContentPart::ToolCall(call), ContentPart::ToolCall(call2)]),
                summary2,
            ],
        )
        .unwrap();
        assert_eq!(probe.reads(), 1, "projection phase must read model-text-blacklist.json once");

        let s1_text = filtered[0].content.joined_texts().unwrap_or_default();
        assert!(!s1_text.contains("#123") && !s1_text.contains("#1【"), "hit citation must not truncate digits: {s1_text}");
        assert!(s1_text.contains("〔编号不可用〕"), "{s1_text}");
        assert!(s1_text.contains("#45"), "unrelated citation must stay intact: {s1_text}");
        assert!(!s1_text.contains("BL"), "{s1_text}");

        let parts: Vec<_> = filtered[1].content.iter().collect();
        let ContentPart::ToolCall(c1) = parts[0] else { panic!("missing call1") };
        let ContentPart::ToolCall(c2) = parts[1] else { panic!("missing call2") };
        assert!(!c1.fn_arguments.to_string().contains(&hex48));
        assert!(!c2.fn_arguments.to_string().contains(&hex48));
        assert!(
            c2.fn_arguments.get("【已隐藏】").is_none(),
            "colliding masked keys must be dropped fail-closed: {}",
            c2.fn_arguments
        );
    }

    #[test]
    fn filter_tool_call_arguments_masks_token_before_blacklist() {
        let tok = "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6";
        assert_eq!(tok.len(), 48);
        let cfg = json!({"socialV2":{"context":{"stripFromModelText":["c3d4e5f6"]}}});
        let filtered = filter_tool_call_arguments(
            &json!({"arg": format!("token={tok}"), format!("k={tok}"): "ok"}),
            &cfg,
            &[tok.to_string()],
        );
        assert_eq!(filtered["arg"], json!("token=***"));
        assert_eq!(filtered["k=***"], json!("ok"));
    }

    #[test]
    fn replay_with_view_rejects_drifted_cfg_or_view() {
        let cfg = json!({
            "consoleToken": "fixture-token-s6-abcdefghijabcdef",
            "allow": {"groups": [42]},
            "socialV2": {
                "enabled": true,
                "context": {
                    "recentLimit": 20,
                    "allowHistoryTools": true,
                    "stripFromModelText": ["secret"]
                }
            }
        });
        let fixture = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("her-s6-replay-")),
            &cfg,
            &json!({"dsh": "http://127.0.0.1:1", "model": "http://127.0.0.1:1", "onebot": "http://127.0.0.1:1"}),
        );
        std::fs::write(fixture.0.join("data/mode.json"), r#"{"mode":"mimic"}"#).unwrap();
        let key = "group:42";
        std::fs::write(
            fixture.0.join("data/social-v2.json"),
            json!({"conversations":{(key):{"agentToken":"tok-s6"}}})
            .to_string(),
        )
        .unwrap();
        let context = crate::runtime::RuntimeContext::from_root(&fixture.0).unwrap();
        let loaded_cfg = context.load_config().unwrap();
        let seq = crate::social_state::record_reserved2_incoming(
            &context,
            &loaded_cfg,
            key,
            "in:s6-1",
            json!({"messageId": "101", "userId": "1001", "sender": "alice", "text": "replayed-verbatim-s6 secret", "time": 1_000}),
        )
        .unwrap();
        assert_eq!(seq, 1);
        let token = crate::social_state::token(&context, key).unwrap().unwrap();
        let (view, _, blacklist_items) =
            crate::model_view::with_blacklist_snapshot(&context, &loaded_cfg);
        let mut stale_raw = loaded_cfg.clone();
        stale_raw["socialV2"]["context"]["stripFromModelText"] = json!(["other"]);
        let drifted_view = crate::model_view::with_blacklist(&context, &stale_raw);
        let payload = history::lookup(
            &context,
            &json!({"key": key, "token": token, "fromSeq": 1, "toSeq": 1}),
            true,
        )
        .unwrap()
        .to_string();
        assert!(
            history::replay_with_view(
                &context,
                key,
                "history_lookup",
                Some(&loaded_cfg),
                Some(&blacklist_items),
                &view,
                &payload,
                500,
            )
            .is_ok(),
            "matching raw cfg and merged view must replay cleanly"
        );
        assert!(history::replay_with_view(
            &context,
            key,
            "history_lookup",
            Some(&stale_raw),
            Some(&blacklist_items),
            &view,
            &payload,
            500,
        )
        .is_err());
        assert!(history::replay_with_view(
            &context,
            key,
            "history_lookup",
            Some(&loaded_cfg),
            Some(&blacklist_items),
            &drifted_view,
            &payload,
            500,
        )
        .is_err());
        let probe = crate::model_view::install_blacklist_read_probe(&context);
        let msg = ChatMessage::tool(ToolResponse::from_tool_call(
            &ToolCall {
                call_id: "c-replay".into(),
                fn_name: "history_lookup".into(),
                fn_arguments: Value::Object(Default::default()),
                thought_signatures: None,
            },
            payload,
        ));
        let (projected, captured_view) =
            filter_model_messages_with_snapshot(&context, key, 500, None, vec![msg]).unwrap();
        let projected_text = projected[0]
            .content
            .iter()
            .find_map(|part| match part {
                ContentPart::ToolResponse(resp) => Some(resp.content.as_str()),
                _ => None,
            })
            .unwrap_or_default();
        assert!(
            projected_text.contains("replayed-verbatim-s6") && !projected_text.contains("secret"),
            "projected ToolResponse must contain redacted replayed verbatim entry: {projected_text}"
        );
        assert_eq!(probe.reads(), 1, "projection with history replay must read blacklist only once");
        assert!(
            finalize_model_messages_with_expected(
                &context,
                projected.clone(),
                Some(&captured_view),
            )
            .is_ok(),
            "matching finalization snapshot must succeed with one blacklist read"
        );
        assert_eq!(probe.reads(), 2);
        std::fs::write(
            fixture.0.join("config/model-text-blacklist.json"),
            r#"{"strip":["replayed-verbatim-s6"]}"#,
        )
        .unwrap();
        assert!(
            finalize_model_messages_with_expected(&context, projected, Some(&captured_view))
                .is_err(),
            "file-only blacklist change between projection phases must fail closed"
        );
        assert_eq!(probe.reads(), 3, "each phase must read blacklist at most once");
    }

    #[test]
    fn w2_delivery_lifecycle_interruption_boundaries_observation_sleep_revalidation_and_audit() {
        let root = crate::install_root::development_root(std::env::temp_dir().join(format!(
            "her-w2-lifecycle-{}",
            crate::turn_ledger::mint_id("")
        )));
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        for dir in ["config", "data", "resources", "locks"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let cfg = json!({
            "consoleToken": "fixture-console-token-w2",
            "ownerQQ": 8808,
            "allow": {"groups": [101]},
            "harness": {"model": "fake-m"},
            "memory": {"enabled": true}
        });
        std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
        std::fs::write(root.join("config/harness-api-key"), "synthetic-key").unwrap();
        std::fs::write(root.join("data/social-v2.json"), "{}").unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            r#"{"model":"http://127.0.0.1:43102","onebot":"http://127.0.0.1:43103"}"#,
        )
        .unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        let key = "group:101";
        let token = "epoch-w2";
        let route = ModelRoute::for_conversation(&context, &cfg, key).unwrap();
        let h_store = store::Store::open(&context).unwrap();
        let m_conn = crate::memory::open_ready_for_runtime(&context).unwrap();
        let mem1 = crate::memory::write_memory(
            &m_conn,
            &crate::memory::MemoryInput {
                owner_type: "session",
                owner_id: key,
                scope: "group",
                kind: "fact",
                subject: Some("主题一"),
                content: "第一条记忆生命周期测试",
                tags: None,
                source: "fixture",
                importance: 0.7,
            },
        )
        .unwrap();
        let mem2 = crate::memory::write_memory(
            &m_conn,
            &crate::memory::MemoryInput {
                owner_type: "session",
                owner_id: key,
                scope: "group",
                kind: "fact",
                subject: Some("主题二"),
                content: "第二条记忆生命周期测试",
                tags: None,
                source: "fixture",
                importance: 0.6,
            },
        )
        .unwrap();
        drop(m_conn);
        let mem_hits = |id: i64| -> i64 {
            crate::memory::open_ready_for_runtime(&context)
                .unwrap()
                .query_row("SELECT hits FROM memory WHERE id=?1", [id], |r| r.get(0))
                .unwrap()
        };
        let db_inc = {
            let mc = crate::memory::open_ready_for_runtime(&context).unwrap();
            her_memory::db_incarnation(&mc).unwrap()
        };
        let mk_briefing = |turn: &str, ids: &[i64]| {
            let mut rec = crate::briefing_delivery::fresh(key, token);
            let plan = crate::briefing_delivery::plan(&rec);
            let mut hashes = std::collections::BTreeMap::new();
            hashes.insert("identity", "h1".to_string());
            crate::briefing_delivery::hold(&mut rec, &plan, turn, "rev-1", &hashes, ids);
            rec["pending"]["memoryIncarnation"] = json!(db_inc);
            rec
        };
        let mk_req = |turn: &str, prompt: &str| TurnRequest {
            id: turn.into(),
            conversation: key.into(),
            generation: token.into(),
            prompt: prompt.into(),
            media: vec![],
            profile: MIMIC_PROFILE.into(),
            route: route.clone(),
            deadline: Duration::from_secs(30),
            tools: Tools::empty(),
            limits: Limits::from_config(&cfg),
        };
        let rendered_user = |prompt_text: &str| {
            bridge_user_message(
                ChatMessage::user(prompt_text),
                &PromptSource::Rendered {
                    snapshot: false,
                    briefing: true,
                    history_slot: None,
                    material_span: None,
                    material_tracked: false,
                    instruction_spans: vec![(0, 5)],
                },
            )
        };
        let turn_memory = TurnMemoryStore::new();

        // Boundary 1: admitted + pending wake_briefing, then ObservationSleep without submission/tool -> unconfirmed, stripped on replay.
        let mat_block = format!(
            "{}\n- [推断·fact·主题一] 第一条记忆生命周期测试\n{}\n\n",
            crate::prompt::RECALL_HEADER,
            crate::prompt::RECALL_FOOTER_SPARSE_ONLY
        );
        let r1 = mk_req("t-obs-unconfirmed", &format!("前缀头部\n\n{mat_block}规范事实一"));
        let _ = h_store
            .admit_with_briefing(&r1, &rendered_user(&r1.prompt), Some(mk_briefing(&r1.id, &[mem1])))
            .unwrap();
        assert!(!store::Store::has_briefing(&context, key, token).unwrap());
        h_store
            .finish(&r1.id, &Status::ObservationSleep, None)
            .unwrap();
        assert!(!store::Store::has_briefing(&context, key, token).unwrap(), "unconfirmed ObservationSleep must not install briefing");
        assert_eq!(mem_hits(mem1), 0);

        // Boundary 2: submitted -> failed before model/tool confirmation -> still unconfirmed, previous ObservationSleep Material stripped on replay.
        let r2 = mk_req("t-sub-fail", &format!("前缀头部\n\n{mat_block}规范事实二"));
        let mut h2 = h_store
            .admit_with_briefing(&r2, &rendered_user(&r2.prompt), Some(mk_briefing(&r2.id, &[mem1])))
            .unwrap();
        filter_replay_material(&context, &r2, &turn_memory, &mut h2);
        let replayed_t1 = h2.rounds[0].messages[0].content.first_text().unwrap().to_string();
        assert!(replayed_t1.contains("规范事实一") && !replayed_t1.contains("第一条记忆"), "unconfirmed replay must keep canonical user facts and strip Material: {replayed_t1}");
        h_store
            .record_wake_briefing_submitted(&r2.id, &h2.attempt, &[mem1], Some(&db_inc))
            .unwrap();
        h_store
            .finish(&r2.id, &Status::Failed("interrupted after submit".into()), None)
            .unwrap();
        assert!(!store::Store::has_briefing(&context, key, token).unwrap());
        assert_eq!(mem_hits(mem1), 0);

        // Validated tool step confirms -> subsequent ObservationSleep preserves confirmation.
        let r3 = mk_req("t-tool-then-obs", &format!("前缀头部\n\n{mat_block}规范事实三"));
        let h3 = h_store
            .admit_with_briefing(&r3, &rendered_user(&r3.prompt), Some(mk_briefing(&r3.id, &[mem1])))
            .unwrap();
        h_store
            .tool_start_confirming_briefing(
                &r3.id,
                &h3.attempt,
                &ToolCall {
                    call_id: "c-valid-1".into(),
                    fn_name: "qq_wait_for_messages".into(),
                    fn_arguments: json!({}),
                    thought_signatures: None,
                },
                Some(&[mem1]),
                Some(&db_inc),
            )
            .unwrap();
        h_store
            .finish(&r3.id, &Status::ObservationSleep, None)
            .unwrap();
        assert!(store::Store::has_briefing(&context, key, token).unwrap(), "validated tool step before ObservationSleep must stay confirmed");

        // Boundary 3 & 4: confirmed on t-tool-then-obs without hits applied yet -> next admit recovers idempotently & never double-counts.
        let r4 = mk_req("t-recover-hits", "下一轮事实");
        let h4 = h_store
            .admit_with_briefing(&r4, &ChatMessage::user("下一轮事实"), None)
            .unwrap();
        assert_eq!(h4.unapplied_hit_turns.len(), 1);
        recover_unapplied_briefing_hits(&context, &h_store, &turn_memory, &h4);
        assert_eq!(mem_hits(mem1), 1, "unapplied confirmed briefing hits must recover once");
        assert!(
            turn_memory.record_recall_hits_idempotent(&context, &r3.id, None, &[mem1]).unwrap(),
            "Boundary 4 duplicate hit application must return Ok(true) without double-counting"
        );
        assert_eq!(mem_hits(mem1), 1);
        assert!(
            !turn_memory
                .record_recall_hits_idempotent(&context, "t-stale-inc", Some("stale-incarnation"), &[mem1])
                .unwrap(),
            "stale incarnation must be rejected"
        );
        assert_eq!(mem_hits(mem1), 1);
        h_store.finish(&r4.id, &Status::Completed("ok".into()), None).unwrap();

        // Pre-submission Material & index_hint revalidation: archiving mem2 removes it cleanly and preserves post-span offsets.
        let pre_msg_text = format!(
            "头部{}\n- [推断·fact·主题一] 第一条记忆生命周期测试\n- [推断·fact·主题二] 第二条记忆生命周期测试\n{}\n\n尾部指令KEEP",
            crate::prompt::RECALL_HEADER,
            crate::prompt::RECALL_FOOTER_SPARSE_ONLY
        );
        let tail_start = pre_msg_text.find("尾部指令KEEP").unwrap();
        let mut sub_msg = bridge_user_message(
            ChatMessage::user(pre_msg_text.clone()),
            &PromptSource::Rendered {
                snapshot: false,
                briefing: true,
                history_slot: None,
                material_span: None,
                material_tracked: false,
                instruction_spans: vec![(tail_start, pre_msg_text.len())],
            },
        );
        let mut eff_recalled = vec![mem1, mem2];
        let mut eff_inc = Some(db_inc.clone());
        let mut eff_full = Some(pre_msg_text.clone());
        let mut eff_full_spans = vec![(tail_start, pre_msg_text.len())];
        let mut reval_req = mk_req("t-reval", &pre_msg_text);
        reval_req.id = "t-reval".into();
        let mc = crate::memory::open_ready_for_runtime(&context).unwrap();
        mc.execute("UPDATE memory SET archived=1 WHERE id=?1", [mem2]).unwrap();
        drop(mc);
        assert!(revalidate_submission_material(
            &context,
            &crate::model_view::with_blacklist(&context, &cfg),
            &reval_req,
            &turn_memory,
            &mut sub_msg,
            &mut eff_recalled,
            &mut eff_inc,
            &mut eff_full,
            &mut eff_full_spans,
        ));
        assert_eq!(eff_recalled, vec![mem1]);
        let updated_text = sub_msg.content.first_text().unwrap();
        assert!(updated_text.contains("第一条记忆") && !updated_text.contains("第二条记忆"));
        let full_now = eff_full.as_ref().unwrap();
        let (fs, fe) = eff_full_spans[0];
        assert_eq!(&full_now[fs..fe], "尾部指令KEEP", "instruction span must remain aligned after Material update");
    }

    #[test]
    fn w2_replay_partial_and_empty_confirmed_recalled_and_restore_mismatch() {
        let root = crate::install_root::development_root(std::env::temp_dir().join(format!(
            "her-harness-w2-lifecycle-{}",
            crate::turn_ledger::mint_id("")
        )));
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        for dir in ["config", "data", "resources", "locks"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let cfg = json!({
            "consoleToken": "fixture-console-token-w2-r",
            "ownerQQ": 8808,
            "allow": {"groups": [888, 889]},
            "harness": {"model": "fake-m"},
            "memory": {"enabled": true}
        });
        std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
        std::fs::write(root.join("config/harness-api-key"), "synthetic-key").unwrap();
        std::fs::write(root.join("data/social-v2.json"), "{}").unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            r#"{"model":"http://127.0.0.1:43104","onebot":"http://127.0.0.1:43105"}"#,
        )
        .unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        let key = "group:888";
        let token = "tok-w2";
        let route = ModelRoute::for_conversation(&context, &cfg, key).unwrap();
        let seed_turn_memory = |content_a: &str, content_b: &str| -> (i64, i64, String) {
            let mc = crate::memory::open_ready_for_runtime(&context).unwrap();
            let id_a = crate::memory::write_memory(
                &mc,
                &crate::memory::MemoryInput {
                    owner_type: "session",
                    owner_id: key,
                    scope: "group",
                    kind: "fact",
                    subject: Some("甲"),
                    content: content_a,
                    tags: None,
                    source: "fixture",
                    importance: 0.7,
                },
            )
            .unwrap();
            let id_b = crate::memory::write_memory(
                &mc,
                &crate::memory::MemoryInput {
                    owner_type: "session",
                    owner_id: key,
                    scope: "group",
                    kind: "fact",
                    subject: Some("乙"),
                    content: content_b,
                    tags: None,
                    source: "fixture",
                    importance: 0.7,
                },
            )
            .unwrap();
            let inc = her_memory::db_incarnation(&mc).unwrap();
            (id_a, id_b, inc)
        };
        let (mem_a, mem_b, inc_before) =
            seed_turn_memory("存活记忆条目Alpha", "待撤销记忆条目Beta");
        let h_store = store::Store::open(&context).unwrap();
        let turn_memory = TurnMemoryStore::new();

        // (a) Admitted with [mem_a, mem_b] in rendered text, confirmed only [mem_a] after pre-submit revocation.
        let both_block = format!(
            "{}\n- [手动·fact·甲] 存活记忆条目Alpha\n- [手动·fact·乙] 待撤销记忆条目Beta\n{}\n\n",
            crate::prompt::RECALL_HEADER,
            crate::prompt::RECALL_FOOTER_SPARSE_ONLY
        );
        let mk_req = |turn: &str, prompt: &str| TurnRequest {
            id: turn.into(),
            conversation: key.into(),
            generation: token.into(),
            prompt: prompt.into(),
            media: vec![],
            profile: MIMIC_PROFILE.into(),
            route: route.clone(),
            deadline: Duration::from_secs(30),
            tools: Tools::empty(),
            limits: Limits::from_config(&cfg),
        };
        let rendered_user = |prompt_text: &str| {
            bridge_user_message(
                ChatMessage::user(prompt_text),
                &PromptSource::Rendered {
                    snapshot: false,
                    briefing: true,
                    history_slot: None,
                    material_span: None,
                    material_tracked: false,
                    instruction_spans: vec![],
                },
            )
        };
        let mut rec1 = crate::briefing_delivery::fresh(key, token);
        let plan1 = crate::briefing_delivery::plan(&rec1);
        let hashes = std::collections::BTreeMap::from([("identity", "h1".to_string())]);
        crate::briefing_delivery::hold(&mut rec1, &plan1, "t-partial", "rev-1", &hashes, &[mem_a, mem_b]);
        rec1["pending"]["memoryIncarnation"] = json!(inc_before);
        let r1 = mk_req("t-partial", &format!("前缀\n\n{both_block}事实Alpha"));
        let _ = h_store
            .admit_with_briefing(&r1, &rendered_user(&r1.prompt), Some(rec1))
            .unwrap();
        let a1 = Event::Assistant {
            text: "收到".into(),
            raw: json!({}),
            message: ChatMessage::assistant("收到".to_string()),
        };
        h_store
            .finish_confirming_briefing(
                &r1.id,
                &Status::Completed("收到".into()),
                Some(&a1),
                None,
                Some(&[mem_a]),
                Some(&inc_before),
            )
            .unwrap();

        // Replay must reconstruct from [mem_a] and strip mem_b even though visible([mem_a]) == len(confirmed_recalled).
        let r2 = mk_req("t-empty", &format!("前缀\n\n{both_block}事实Beta"));
        let mut rec2 = crate::briefing_delivery::fresh(key, token);
        let plan2 = crate::briefing_delivery::plan(&rec2);
        crate::briefing_delivery::hold(&mut rec2, &plan2, "t-empty", "rev-1", &hashes, &[mem_a, mem_b]);
        rec2["pending"]["memoryIncarnation"] = json!(inc_before);
        let mut h2 = h_store
            .admit_with_briefing(&r2, &rendered_user(&r2.prompt), Some(rec2))
            .unwrap();
        filter_replay_material(&context, &r2, &turn_memory, &mut h2);
        let replay_t1 = h2.rounds[0].messages[0].content.first_text().unwrap();
        assert!(replay_t1.contains("存活记忆条目Alpha") && !replay_t1.contains("待撤销记忆条目Beta"));
        assert!(replay_t1.contains("事实Alpha"));

        // Revoke all pre-submission -> confirm_recalled = [] -> replay strips Material completely.
        let a2 = Event::Assistant {
            text: "收到二".into(),
            raw: json!({}),
            message: ChatMessage::assistant("收到二".to_string()),
        };
        h_store
            .finish_confirming_briefing(
                &r2.id,
                &Status::Completed("收到二".into()),
                Some(&a2),
                None,
                Some(&[]),
                Some(&inc_before),
            )
            .unwrap();

        // (c) Tool-confirmed failed turn keeps has_briefing == false while preserving confirmedRecalled.
        let fail_key = "group:889";
        let fail_token = "tok-w2-fail";
        let fail_route = ModelRoute::for_conversation(&context, &cfg, fail_key).unwrap();
        let r3 = TurnRequest {
            id: "t-tool-fail".into(),
            conversation: fail_key.into(),
            generation: fail_token.into(),
            prompt: "工具后失败".into(),
            media: vec![],
            profile: MIMIC_PROFILE.into(),
            route: fail_route.clone(),
            deadline: Duration::from_secs(30),
            tools: Tools::empty(),
            limits: Limits::from_config(&cfg),
        };
        let mut rec3 = crate::briefing_delivery::fresh(fail_key, fail_token);
        let plan3 = crate::briefing_delivery::plan(&rec3);
        crate::briefing_delivery::hold(&mut rec3, &plan3, "t-tool-fail", "rev-2", &hashes, &[mem_b]);
        rec3["pending"]["memoryIncarnation"] = json!(inc_before);
        let h3 = h_store
            .admit_with_briefing(&r3, &rendered_user(&r3.prompt), Some(rec3))
            .unwrap();
        h_store
            .tool_start_confirming_briefing(
                &r3.id,
                &h3.attempt,
                &ToolCall {
                    call_id: "c-fail-1".into(),
                    fn_name: "qq_wait_for_messages".into(),
                    fn_arguments: json!({}),
                    thought_signatures: None,
                },
                Some(&[mem_b]),
                Some(&inc_before),
            )
            .unwrap();
        h_store
            .finish_confirming_briefing(
                &r3.id,
                &Status::Failed("tool stream failed".into()),
                None,
                None,
                None,
                Some(&inc_before),
            )
            .unwrap();
        assert!(
            !store::Store::has_briefing(&context, fail_key, fail_token).unwrap(),
            "failed turn after tool confirmation must keep has_briefing == false"
        );
        let wb_after_fail =
            store::Store::wake_briefing_if_present(&context, fail_key, fail_token).unwrap().unwrap();
        let confirmed_arr = wb_after_fail["confirmedRecalled"].as_array().unwrap();
        assert!(confirmed_arr.iter().any(|v| v.as_i64() == Some(mem_b)));

        // (b) Rotate DB incarnation (simulating restore replacement) -> unapplied hits recover skips cleanly without crediting replacement row or looping on restart.
        crate::memory::rotate_incarnation_on_restore(&context).unwrap();
        let r4 = TurnRequest {
            id: "t-after-restore".into(),
            conversation: fail_key.into(),
            generation: fail_token.into(),
            prompt: "恢复后回合".into(),
            media: vec![],
            profile: MIMIC_PROFILE.into(),
            route: fail_route.clone(),
            deadline: Duration::from_secs(30),
            tools: Tools::empty(),
            limits: Limits::from_config(&cfg),
        };
        let h4 = h_store
            .admit_with_briefing(&r4, &ChatMessage::user("恢复后回合"), None)
            .unwrap();
        assert!(!h4.unapplied_hit_turns.is_empty());
        filter_replay_material(&context, &r4, &turn_memory, &mut h4.clone());
        recover_unapplied_briefing_hits(&context, &h_store, &turn_memory, &h4);
        let mc = crate::memory::open_ready_for_runtime(&context).unwrap();
        let hits_b: i64 = mc
            .query_row("SELECT hits FROM memory WHERE id=?1", [mem_b], |r| r.get(0))
            .unwrap();
        assert_eq!(hits_b, 0, "replacement DB incarnation mismatch must not increment hits");
        drop(mc);
        h_store
            .finish(&r4.id, &Status::Completed("done".into()), None)
            .unwrap();
        let r5_fail = TurnRequest {
            id: "t-restart-after-skip-fail".into(),
            conversation: fail_key.into(),
            generation: fail_token.into(),
            prompt: "再启动检查".into(),
            media: vec![],
            profile: MIMIC_PROFILE.into(),
            route: fail_route,
            deadline: Duration::from_secs(30),
            tools: Tools::empty(),
            limits: Limits::from_config(&cfg),
        };
        let h5_fail = h_store
            .admit_with_briefing(&r5_fail, &ChatMessage::user("再启动检查"), None)
            .unwrap();
        assert!(
            h5_fail.unapplied_hit_turns.is_empty(),
            "skipped mismatch must record wake_briefing_hits_applied so restart does not loop"
        );
        h_store
            .finish(&r5_fail.id, &Status::Completed("done".into()), None)
            .unwrap();
        let r5 = mk_req("t-restart-after-skip", "再启动检查");
        let mut h5 = h_store
            .admit_with_briefing(&r5, &ChatMessage::user("再启动检查"), None)
            .unwrap();
        filter_replay_material(&context, &r5, &turn_memory, &mut h5);
        let t1_replay_after_restore = h5.rounds[0].messages[0].content.first_text().unwrap();
        assert!(
            !t1_replay_after_restore.contains(crate::prompt::RECALL_HEADER),
            "replayed round recorded under an old DB incarnation must strip Material after restore even if IDs survive: {t1_replay_after_restore}"
        );
        let t2_replay = h5.rounds[1].messages[0].content.first_text().unwrap();
        assert!(!t2_replay.contains(crate::prompt::RECALL_HEADER), "confirmed empty recalled must strip Material on replay");
        h_store
            .finish(&r5.id, &Status::Completed("done".into()), None)
            .unwrap();
        drop(h_store);
        drop(context);
    }

    #[test]
    fn w2_revalidate_submission_strips_material_on_incarnation_mismatch() {
        let root = crate::install_root::development_root(std::env::temp_dir().join(format!(
            "her-harness-w2-inc-sub-{}",
            crate::turn_ledger::mint_id("")
        )));
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        for dir in ["config", "data", "resources", "locks"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let cfg = json!({
            "consoleToken": "fixture-console-inc-sub",
            "ownerQQ": 8808,
            "allow": {"groups": [888]},
            "harness": {"model": "fake-m"},
            "memory": {"enabled": true}
        });
        std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
        std::fs::write(root.join("config/harness-api-key"), "synthetic-key").unwrap();
        std::fs::write(root.join("data/social-v2.json"), "{}").unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            r#"{"model":"http://127.0.0.1:43104","onebot":"http://127.0.0.1:43105"}"#,
        )
        .unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        let key = "group:888";
        let mc = crate::memory::open_ready_for_runtime(&context).unwrap();
        let mem1 = crate::memory::write_memory(
            &mc,
            &crate::memory::MemoryInput {
                owner_type: "session",
                owner_id: key,
                scope: "group",
                kind: "fact",
                subject: Some("原库"),
                content: "恢复前记录的敏感条目",
                tags: None,
                source: "fixture",
                importance: 0.7,
            },
        )
        .unwrap();
        let db_inc = her_memory::db_incarnation(&mc).unwrap();
        drop(mc);

        // Rotate incarnation simulating restore replacement where identical integer ID `mem1` still exists.
        crate::memory::rotate_incarnation_on_restore(&context).unwrap();

        let prompt_text = format!(
            "前置\n\n{}\n- [手动·fact·原库] 恢复前记录的敏感条目\n{}\n\n正文KEEP",
            crate::prompt::RECALL_HEADER,
            crate::prompt::RECALL_FOOTER_SPARSE_ONLY
        );
        let tail_start = prompt_text.find("正文KEEP").unwrap();
        let mut msg = bridge_user_message(
            ChatMessage::user(prompt_text.clone()),
            &PromptSource::Rendered {
                snapshot: false,
                briefing: true,
                history_slot: None,
                material_span: None,
                material_tracked: false,
                instruction_spans: vec![(tail_start, prompt_text.len())],
            },
        );
        let mut eff_recalled = vec![mem1];
        let mut eff_inc = Some(db_inc);
        let mut eff_full = Some(prompt_text.clone());
        let mut eff_spans = vec![(tail_start, prompt_text.len())];
        let route = ModelRoute::for_conversation(&context, &cfg, key).unwrap();
        let req = TurnRequest {
            id: "t-inc-sub".into(),
            conversation: key.into(),
            generation: "tok-inc".into(),
            prompt: prompt_text,
            media: vec![],
            profile: MIMIC_PROFILE.into(),
            route,
            deadline: Duration::from_secs(30),
            tools: Tools::empty(),
            limits: Limits::from_config(&cfg),
        };
        let turn_memory = TurnMemoryStore::new();
        assert!(revalidate_submission_material(
            &context,
            &crate::model_view::with_blacklist(&context, &cfg),
            &req,
            &turn_memory,
            &mut msg,
            &mut eff_recalled,
            &mut eff_inc,
            &mut eff_full,
            &mut eff_spans,
        ));
        assert!(eff_recalled.is_empty());
        assert!(eff_inc.is_none());
        let msg_text = msg.content.first_text().unwrap();
        assert!(
            !msg_text.contains(crate::prompt::RECALL_HEADER) && msg_text.contains("正文KEEP"),
            "incarnation mismatch before submission must strip Material while preserving prompt: {msg_text}"
        );
        let full_now = eff_full.as_ref().unwrap();
        let (fs, fe) = eff_spans[0];
        assert_eq!(&full_now[fs..fe], "正文KEEP");
    }

    #[test]
    fn w2_material_span_strips_excerpt_with_footer_marker_cleanly() {
        let block = format!(
            "{}\n- [推断·fact·干扰] 摘录里含有 切勿直接回答记不清） 混淆词\n{}\n\n",
            crate::prompt::RECALL_HEADER,
            crate::prompt::RECALL_FOOTER_SPARSE_ONLY
        );
        let prefix = "头部\n\n";
        let tail = "TAIL_INSTR_KEEP";
        let full = format!("{prefix}{block}{tail}");
        let mat_span = (prefix.len(), prefix.len() + block.len());
        let tail_span = (mat_span.1, full.len());
        let mut msg = bridge_user_message(
            ChatMessage::user(full),
            &PromptSource::Rendered {
                snapshot: false,
                briefing: true,
                history_slot: None,
                material_span: Some(mat_span),
                material_tracked: true,
                instruction_spans: vec![tail_span],
            },
        );
        assert!(replace_material_in_message(&mut msg, ""));
        let stripped = msg.content.first_text().unwrap();
        assert_eq!(stripped, "头部\n\nTAIL_INSTR_KEEP");
        let meta = msg.content.iter().last().unwrap();
        let ContentPart::Custom(custom) = meta else {
            panic!("expected prompt source metadata");
        };
        let Ok(PromptSource::Rendered {
            material_span,
            instruction_spans,
            ..
        }) = serde_json::from_value::<PromptSource>(custom.data["source"].clone())
        else {
            panic!("expected Rendered prompt source");
        };
        assert_eq!(material_span, None);
        assert_eq!(instruction_spans.len(), 1);
        let (ts, te) = instruction_spans[0];
        assert_eq!(&stripped[ts..te], "TAIL_INSTR_KEEP");

        // Fallback without span still finds the last full footer or fails closed when stripping.
        let unspanned = format!(
            "前置\n{}\n- 干扰 切勿直接回答记不清） 尾段\n{}\n\n{}",
            crate::prompt::RECALL_HEADER,
            crate::prompt::RECALL_FOOTER_SPARSE_ONLY,
            tail
        );
        assert_eq!(
            replace_material_in_text(&unspanned, None, None, "").as_deref(),
            Some("前置\nTAIL_INSTR_KEEP")
        );
        let malformed = format!("前置\n{}\n无结尾片段", crate::prompt::RECALL_HEADER);
        assert_eq!(
            replace_material_in_text(&malformed, None, None, "").as_deref(),
            Some("前置\n")
        );
    }

    #[test]
    fn w2_chat_prompt_revalidation_preserves_exact_history_footer() {
        let root = crate::install_root::development_root(std::env::temp_dir().join(format!(
            "her-harness-w2-chat-mat-{}",
            crate::turn_ledger::mint_id("")
        )));
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        for dir in ["config", "data", "resources", "locks"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let key = "private:12345";
        let cfg = json!({
            "memory": { "enabled": true },
            "harness": { "model": "fake-m" },
            "consoleToken": "fixture-console-token-chat-mat",
            "allow": { "private": ["12345"] }
        });
        std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
        std::fs::write(root.join("config/harness-api-key"), "synthetic-key").unwrap();
        std::fs::write(root.join("config/model-text-blacklist.json"), "{}").unwrap();
        std::fs::write(root.join("data/social-v2.json"), "{}").unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            r#"{"model":"http://127.0.0.1:43102","onebot":"http://127.0.0.1:43103"}"#,
        )
        .unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        let seed_store = crate::memory::open_store(&context, &cfg).unwrap();
        let reader = seed_store.for_reader(key);
        let mem1 = reader
            .write(&crate::memory::NewMemory {
                owner_type: "session",
                scope: Some("private"),
                kind: "fact",
                subject: Some("聊天一"),
                content: "第一条保留",
                tags: None,
                source: "eval-seed",
                importance: 0.9,
            })
            .unwrap()
            .id;
        let mem2 = reader
            .write(&crate::memory::NewMemory {
                owner_type: "session",
                scope: Some("private"),
                kind: "fact",
                subject: Some("聊天二"),
                content: "第二条将隐藏",
                tags: None,
                source: "eval-seed",
                importance: 0.9,
            })
            .unwrap()
            .id;
        let inc = seed_store.incarnation().unwrap();
        drop(reader);
        drop(seed_store);
        let mc = crate::memory::open_ready_for_runtime(&context).unwrap();
        mc.execute("UPDATE memory SET archived=1 WHERE id=?1", [mem2])
            .unwrap();
        drop(mc);

        let initial_mat = format!(
            "{}\n- [推断·fact·聊天一] 第一条保留\n- [推断·fact·聊天二] 第二条将隐藏\n{}\n\n",
            crate::prompt::RECALL_HEADER,
            crate::prompt::RECALL_FOOTER_EXACT
        );
        let mut chat_prompt = crate::chat::Prompt::default();
        chat_prompt.prefix = "【简报节 history】\n〔记录 #1–#2｜2026-01-01〕\n\n".into();
        chat_prompt.material = initial_mat;
        let mut msg = bridge_user_message(
            ChatMessage::user("placeholder"),
            &PromptSource::Chat(chat_prompt),
        );
        let mut eff_recalled = vec![mem1, mem2];
        let mut eff_inc = Some(inc);
        let mut eff_full = None;
        let mut eff_spans = Vec::new();
        let route = ModelRoute::for_conversation(&context, &cfg, key).unwrap();
        let req = TurnRequest {
            id: "t-chat-exact".into(),
            conversation: key.into(),
            generation: "tok-chat-exact".into(),
            prompt: "placeholder".into(),
            media: vec![],
            profile: "chatonly".into(),
            route,
            deadline: Duration::from_secs(30),
            tools: Tools::empty(),
            limits: Limits::from_config(&cfg),
        };
        assert!(revalidate_submission_material(
            &context,
            &crate::model_view::with_blacklist(&context, &cfg),
            &req,
            &TurnMemoryStore::new(),
            &mut msg,
            &mut eff_recalled,
            &mut eff_inc,
            &mut eff_full,
            &mut eff_spans,
        ));
        assert_eq!(eff_recalled, vec![mem1]);
        let meta = msg.content.iter().last().unwrap();
        let ContentPart::Custom(custom) = meta else {
            panic!("expected prompt source custom part");
        };
        let Ok(PromptSource::Chat(updated_prompt)) =
            serde_json::from_value::<PromptSource>(custom.data["source"].clone())
        else {
            panic!("expected PromptSource::Chat");
        };
        assert!(updated_prompt.material.contains("第一条保留"));
        assert!(!updated_prompt.material.contains("第二条将隐藏"));
        assert!(
            updated_prompt
                .material
                .contains(crate::prompt::RECALL_FOOTER_EXACT),
            "ChatOnly exact-history message must keep RECALL_FOOTER_EXACT: {}",
            updated_prompt.material
        );
    }

    #[test]
    fn w2_mid_turn_replay_and_memory_disabled_revalidation() {
        let root = crate::install_root::development_root(std::env::temp_dir().join(format!(
            "her-harness-w2-midturn-replay-{}",
            crate::turn_ledger::mint_id("")
        )));
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        for dir in ["config", "data", "resources", "locks"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let key = "private:12345";
        let cfg = json!({
            "memory": { "enabled": true },
            "harness": { "model": "fake-m" },
            "consoleToken": "fixture-console-token-midturn",
            "allow": { "private": ["12345"] }
        });
        std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
        std::fs::write(root.join("config/harness-api-key"), "synthetic-key").unwrap();
        std::fs::write(root.join("config/model-text-blacklist.json"), "{}").unwrap();
        std::fs::write(root.join("data/social-v2.json"), "{}").unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            r#"{"model":"http://127.0.0.1:43102","onebot":"http://127.0.0.1:43103"}"#,
        )
        .unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        let seed_store = crate::memory::open_store(&context, &cfg).unwrap();
        let reader = seed_store.for_reader(key);
        let mem1 = reader
            .write(&crate::memory::NewMemory {
                owner_type: "session",
                scope: Some("private"),
                kind: "fact",
                subject: Some("主题甲"),
                content: "第一条历史记忆",
                tags: None,
                source: "eval-seed",
                importance: 0.9,
            })
            .unwrap()
            .id;
        let mem2 = reader
            .write(&crate::memory::NewMemory {
                owner_type: "session",
                scope: Some("private"),
                kind: "fact",
                subject: Some("主题乙"),
                content: "第二条被忘历史",
                tags: None,
                source: "eval-seed",
                importance: 0.9,
            })
            .unwrap()
            .id;
        let inc = seed_store.incarnation().unwrap();
        drop(reader);
        drop(seed_store);
        let mc = crate::memory::open_ready_for_runtime(&context).unwrap();
        mc.execute("UPDATE memory SET archived=1 WHERE id=?1", [mem2])
            .unwrap();
        drop(mc);

        let hist_prompt = format!(
            "历史前缀\n\n{}\n- [推断·fact·主题甲] 第一条历史记忆\n- [推断·fact·主题乙] 第二条被忘历史\n{}\n\n历史消息正文",
            crate::prompt::RECALL_HEADER,
            crate::prompt::RECALL_FOOTER_SPARSE_ONLY
        );
        let replay_user = bridge_user_message(
            ChatMessage::user(hist_prompt),
            &PromptSource::Rendered {
                snapshot: false,
                briefing: true,
                history_slot: None,
                material_span: None,
                material_tracked: false,
                instruction_spans: vec![],
            },
        );
        let mut replay_msgs = vec![replay_user, ChatMessage::assistant("历史回复")];
        let rounds = [std::ops::Range { start: 0, end: 2 }];
        let mut replay_rounds = vec![Some(handover::ReplayRoundMaterial {
            confirmed: true,
            tracked_material: true,
            confirmed_recalled: vec![mem1, mem2],
            confirmed_incarnation: Some(inc.clone()),
        })];
        let mut tail_user = ChatMessage::user("当前新消息");
        let mut eff_recalled = Vec::new();
        let mut eff_inc = None;
        let mut eff_full = None;
        let mut eff_spans = Vec::new();
        let route = ModelRoute::for_conversation(&context, &cfg, key).unwrap();
        let req = TurnRequest {
            id: "t-midturn-replay".into(),
            conversation: key.into(),
            generation: "tok-midturn".into(),
            prompt: "当前新消息".into(),
            media: vec![],
            profile: MIMIC_PROFILE.into(),
            route,
            deadline: Duration::from_secs(30),
            tools: Tools::empty(),
            limits: Limits::from_config(&cfg),
        };
        let turn_memory = TurnMemoryStore::new();
        assert!(revalidate_all_material(
            &context,
            &crate::model_view::with_blacklist(&context, &cfg),
            &req,
            &turn_memory,
            &mut tail_user,
            &mut eff_recalled,
            &mut eff_inc,
            &mut eff_full,
            &mut eff_spans,
            None,
            Some((&mut replay_msgs, &rounds, &mut replay_rounds)),
        ));
        let revalidated_hist = replay_msgs[0].content.first_text().unwrap();
        assert!(revalidated_hist.contains("第一条历史记忆"));
        assert!(!revalidated_hist.contains("第二条被忘历史"));
        assert_eq!(replay_rounds[0].as_ref().unwrap().confirmed_recalled, vec![mem1]);

        // memory.enabled == false must strip replay Material completely without querying hits.
        let disabled_cfg = json!({
            "memory": { "enabled": false },
            "consoleToken": "fixture-console-token-midturn",
            "allow": { "private": ["12345"] }
        });
        std::fs::write(root.join("config/config.json"), disabled_cfg.to_string()).unwrap();
        let mut disabled_history = store::History {
            session: "s-disabled".into(),
            attempt: "a-disabled".into(),
            summary: None,
            anchors: Vec::new(),
            rounds: vec![store::Round {
                through: 1,
                confirmed: true,
                tracked_material: true,
                confirmed_recalled: vec![mem1],
                confirmed_incarnation: Some(inc.clone()),
                messages: replay_msgs,
                pieces: Vec::new(),
            }],
            unapplied_hit_turns: Vec::new(),
            idle_from: None,
        };
        filter_replay_material(&context, &req, &turn_memory, &mut disabled_history);
        let stripped_hist = disabled_history.rounds[0].messages[0].content.first_text().unwrap();
        assert!(!stripped_hist.contains(crate::prompt::RECALL_HEADER));
        assert!(stripped_hist.contains("历史消息正文"));
        assert!(disabled_history.rounds[0].confirmed_recalled.is_empty());

        // Tracked zero-Material wake whose snapshot quotes literal RECALL_HEADER must stay untouched.
        let spoofed_snap = format!(
            "前置简报\n\n【本次消息快照】\n用户引用：\n{}\n- 伪造条目\n{}\n正文保留",
            crate::prompt::RECALL_HEADER,
            crate::prompt::RECALL_FOOTER_SPARSE_ONLY
        );
        let mut tracked_empty = bridge_user_message(
            ChatMessage::user(spoofed_snap.clone()),
            &PromptSource::Rendered {
                snapshot: true,
                briefing: true,
                history_slot: None,
                material_span: None,
                material_tracked: true,
                instruction_spans: vec![],
            },
        );
        assert!(!message_has_material(&tracked_empty));
        assert!(!replace_material_in_message(&mut tracked_empty, ""));
        assert_eq!(tracked_empty.content.first_text().unwrap(), spoofed_snap);

        // Legacy untracked prompt with literal RECALL_HEADER inside snapshot must not match or corrupt snapshot.
        let mut legacy_spoofed = bridge_user_message(
            ChatMessage::user(spoofed_snap.clone()),
            &PromptSource::Rendered {
                snapshot: true,
                briefing: true,
                history_slot: None,
                material_span: None,
                material_tracked: false,
                instruction_spans: vec![],
            },
        );
        assert!(!message_has_material(&legacy_spoofed));
        assert!(!replace_material_in_message(&mut legacy_spoofed, ""));
        assert_eq!(legacy_spoofed.content.first_text().unwrap(), spoofed_snap);

        // Legacy untracked prompt with truncated pre-snapshot Material must fail closed cleanly
        // up to snapshot boundary on both empty and non-empty replacement without corrupting snapshot.
        let truncated_legacy = format!(
            "前置\n{}\n- 半截旧记忆\n\n【本次消息快照】\n用户真实消息",
            crate::prompt::RECALL_HEADER
        );
        let rep = format!(
            "{}\n- 新记忆\n{}\n\n",
            crate::prompt::RECALL_HEADER,
            crate::prompt::RECALL_FOOTER_SPARSE_ONLY
        );
        let replaced = replace_material_in_text(&truncated_legacy, None, None, &rep).unwrap();
        assert!(replaced.starts_with(&format!("前置\n{rep}")));
        assert!(replaced.ends_with("【本次消息快照】\n用户真实消息"));

        // Closed/busy SQL deadline on replay revalidation must fail closed (strip Material).
        let locked_writer = rusqlite::Connection::open(context.data_dir().join("memory.db")).unwrap();
        let _: String = locked_writer
            .query_row("PRAGMA journal_mode=DELETE", [], |r| r.get(0))
            .unwrap();
        locked_writer
            .execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE;")
            .unwrap();
        let locked_cfg = json!({
            "memory": { "enabled": true },
            "consoleToken": "fixture-console-token-midturn",
            "allow": { "private": ["12345"] }
        });
        std::fs::write(root.join("config/config.json"), locked_cfg.to_string()).unwrap();
        let busy_store = TurnMemoryStore::new();
        let mut locked_hist = store::History {
            session: "s-locked".into(),
            attempt: "a-locked".into(),
            summary: None,
            anchors: Vec::new(),
            rounds: vec![store::Round {
                through: 1,
                confirmed: true,
                tracked_material: true,
                confirmed_recalled: vec![mem1],
                confirmed_incarnation: Some(inc),
                messages: vec![bridge_user_message(
                    ChatMessage::user(format!(
                        "前缀\n\n{}\n- [推断·fact·甲] 第一条历史记忆\n{}\n\n正文",
                        crate::prompt::RECALL_HEADER,
                        crate::prompt::RECALL_FOOTER_SPARSE_ONLY
                    )),
                    &PromptSource::Rendered {
                        snapshot: false,
                        briefing: true,
                        history_slot: None,
                        material_span: None,
                        material_tracked: false,
                        instruction_spans: vec![],
                    },
                )],
                pieces: Vec::new(),
            }],
            unapplied_hit_turns: Vec::new(),
            idle_from: None,
        };
        filter_replay_material(&context, &req, &busy_store, &mut locked_hist);
        let _ = locked_writer.execute_batch("ROLLBACK;");
        assert!(locked_hist.rounds[0].confirmed_recalled.is_empty());
        assert!(!locked_hist.rounds[0].messages[0]
            .content
            .first_text()
            .unwrap()
            .contains(crate::prompt::RECALL_HEADER));
    }
}

#[cfg(test)]
#[path = "harness/cancellation_tests.rs"]
mod cancellation_tests;

#[cfg(test)]
#[path = "harness/media_tests.rs"]
mod media_tests;

#[cfg(test)]
#[path = "harness/route_tests.rs"]
mod route_tests;

#[cfg(test)]
#[path = "harness/handover_tests.rs"]
mod handover_tests;
