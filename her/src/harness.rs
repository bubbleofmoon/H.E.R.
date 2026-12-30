//! HER-owned model and tool turn execution. The pipeline retains admission authority and delivery.
pub(crate) mod budget;
pub(crate) mod decision;
mod frames;
pub(crate) mod handover;
pub(crate) mod history;
pub(crate) mod interactions;
pub(crate) mod one_shot;
pub(crate) mod profile;
mod reminders;
pub(crate) mod rotation;
pub(crate) mod route_health;
pub(crate) mod routes;
pub(crate) use search::search_policy_preview;
mod search;
pub(crate) mod store;
mod tools;
pub(crate) mod usage;
mod wire;
mod visuals;
mod visual_echo;

pub use routes::{ModelRoute, RouteFailure};
pub use tools::Tools;
#[cfg(test)]
pub(crate) use tools::{persona_suggest_edit_definition, session_instruction};
pub(crate) use routes::{redact, redact_credential};

use crate::briefing::{MaterialFit, RelationshipMiss, RelationshipReads};
use crate::runtime::{RuntimeArea, RuntimeContext};
use futures_util::{FutureExt, StreamExt};
use genai::{
    chat::{
        Binary, ChatMessage, ChatRequest, ChatRole, ChatStreamEvent, ContentPart,
        StopReason, StreamEnd, ToolCall, ToolResponse, Usage,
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

    /// These limits with retries waiting `unit` instead of one second (tests).
    #[cfg(test)]
    pub(crate) fn with_retry_unit(mut self, unit: Duration) -> Self {
        self.retry_unit = unit;
        self
    }
}

/// Short-lived scoped provider for `MemoryStore` operations within a turn. Never caches an open
/// SQLite handle or `locks/restore-writers.lock` across dense inference waits, `.await`, or model
/// requests; every operation opens under the restore gate, runs synchronously, and drops immediately.
///
/// Lock order (`restore.rs`):
/// 1. `locks/restore-writers.lock` (shared, held only for one store operation)
/// 2. `locks/social-v2.lock` (never acquired while using a scoped store)
#[derive(Clone, Default)]
pub(crate) struct TurnMemoryStore;

impl TurnMemoryStore {
    pub(crate) fn new() -> Self {
        Self
    }

    pub(crate) fn execute_tool(
        &self,
        context: &RuntimeContext,
        action: crate::memory_actions::AuthorizedToolAction,
    ) -> Result<Value, (u16, String)> {
        let context = &context.without_read_retries();
        if action.op.is_lookup() {
            return crate::memory_actions::execute_checked_lookup(
                context,
                &action.cfg,
                action.restore,
                action.deadline,
                action.op,
            )?
            .ok_or((503, "memory lookup busy".into()));
        }
        let store =
            crate::memory::open_tool_store(context, &action.cfg, action.restore, action.deadline)
                .map_err(|e| (500, format!("打开记忆库失败：{e}")))?;
        crate::memory_actions::execute_tool_action_with_store(context, &store, action.op)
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

    /// Revalidation cannot recreate an absent database or upgrade a replacement.
    fn read_for_delivery<T>(
        &self,
        context: &RuntimeContext,
        cfg: &Value,
        deadline: std::time::Instant,
        read: impl FnOnce(&crate::memory::MemoryStore) -> rusqlite::Result<T>,
    ) -> Result<T, String> {
        let store = crate::memory::open_read_only_for_wake(context, cfg, deadline)?;
        crate::memory::run_sql_within(store.conn(), deadline, || read(&store))?
            .map_err(|_| "memory delivery verification failed".into())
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
        crate::memory::record_confirmed_hits(context, receipt_id, expected_incarnation, ids)
    }
}

/// Bridge-owned Material boundary inside a rendered user prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MaterialOwnership {
    /// Exact byte range of bridge-owned Material inside the rendered text.
    KnownSpan(usize, usize),
    /// Bridge rendered this prompt with zero Material.
    KnownEmpty,
    /// Legacy untracked prompt without bridge-recorded Material ownership.
    LegacyUnknown,
}

impl MaterialOwnership {
    pub(crate) fn from_rendered(material_span: Option<(usize, usize)>, material_tracked: bool) -> Self {
        match (material_span, material_tracked) {
            (Some((s, e)), _) => Self::KnownSpan(s, e),
            (None, true) => Self::KnownEmpty,
            (None, false) => Self::LegacyUnknown,
        }
    }

    pub(crate) fn span(self) -> Option<(usize, usize)> {
        match self {
            Self::KnownSpan(s, e) => Some((s, e)),
            Self::KnownEmpty | Self::LegacyUnknown => None,
        }
    }

    fn owns_block_in(self, text: &str) -> bool {
        self.span()
            .and_then(|(start, end)| text.get(start..end))
            .is_some_and(|block| block.starts_with(crate::prompt::RECALL_HEADER))
    }

    pub(crate) fn is_tracked(self) -> bool {
        !matches!(self, Self::LegacyUnknown)
    }
}

/// Generated Relationship sections sit before Material and outside the snapshot.
/// Their revisions use the same digest as the admitted briefing's section map.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct RelationshipSpan {
    pub name: String,
    pub revision: String,
    pub start: usize,
    pub end: usize,
}

fn piecewise_transformed_bounds(
    text: &str,
    raw_output: &str,
    start: usize,
    end: usize,
    transform: &impl Fn(&str) -> String,
) -> Option<(usize, usize)> {
    if start >= end || end > text.len() || text.get(start..end).is_none() {
        return None;
    }
    let before = transform(&text[..start]);
    let inside = transform(&text[start..end]);
    let through = transform(&text[..end]);
    let after = transform(&text[end..]);
    let commutes_prefix = through.len() == before.len() + inside.len()
        && through.starts_with(&before)
        && through.ends_with(&inside);
    let commutes_suffix = raw_output.len() == through.len() + after.len()
        && raw_output.starts_with(&through)
        && raw_output.ends_with(&after);
    if !commutes_prefix || !commutes_suffix || before.len() >= through.len() {
        return None;
    }
    Some((before.len(), through.len()))
}

fn transform_rendered(
    text: &str,
    instructions: &mut Vec<(usize, usize)>,
    material: Option<&mut Option<(usize, usize)>>,
    relationships: &mut [RelationshipSpan],
    transform: impl Fn(&str) -> String,
) -> Option<String> {
    let orig_material = material.as_deref().copied().flatten();
    let mut mapped_material = None;
    let mut remapped_relationships = Vec::with_capacity(relationships.len());
    if !relationships.is_empty() || orig_material.is_some() {
        let raw_output = transform(text);
        if let Some((ms, me)) = orig_material {
            mapped_material = Some(piecewise_transformed_bounds(
                text,
                &raw_output,
                ms,
                me,
                &transform,
            )?);
        }
        let mut prev_end = 0usize;
        for section in relationships.iter() {
            if section.start < prev_end {
                return None;
            }
            if let Some((ms, me)) = orig_material {
                if section.start < me && section.end > ms {
                    return None;
                }
            }
            let mapped = piecewise_transformed_bounds(
                text,
                &raw_output,
                section.start,
                section.end,
                &transform,
            )?;
            remapped_relationships.push(mapped);
            prev_end = section.end;
        }
    }

    let mut next_instructions = instructions.clone();
    let mut next_material = material.as_deref().copied();
    let output = crate::model_view::transform_preserving_spans_and_material(
        text,
        &mut next_instructions,
        next_material.as_mut(),
        &transform,
    )?;
    let final_material = next_material.flatten();
    if !relationships.is_empty() {
        if let (Some((del_start, del_end)), None) = (mapped_material, final_material) {
            for (s, e) in &mut remapped_relationships {
                if *s >= del_end {
                    *s -= del_end - del_start;
                    *e -= del_end - del_start;
                } else if *e > del_start {
                    return None;
                }
            }
        }
        let mut prev_end = 0usize;
        for &(s, e) in &remapped_relationships {
            if s < prev_end || s >= e || e > output.len() || output.get(s..e).is_none() {
                return None;
            }
            if next_instructions.iter().any(|&(is, ie)| s < ie && e > is) {
                return None;
            }
            if let Some((ms, me)) = final_material {
                if s < me && e > ms {
                    return None;
                }
            }
            prev_end = e;
        }
        for (section, (s, e)) in relationships.iter_mut().zip(remapped_relationships) {
            section.start = s;
            section.end = e;
        }
    }
    *instructions = next_instructions;
    if let Some(slot) = material {
        *slot = final_material;
    }
    Some(output)
}

/// One structured description of rendered prompt text, bridge-owned instruction spans,
/// and Material ownership, shared by current rendering, full reconstruction, and replay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RenderedProjection {
    pub text: String,
    pub instruction_spans: Vec<(usize, usize)>,
    pub material: MaterialOwnership,
    pub relationships: Vec<RelationshipSpan>,
}

impl RenderedProjection {
    pub(crate) fn tracked(
        text: String,
        instruction_spans: Vec<(usize, usize)>,
        material_span: Option<(usize, usize)>,
    ) -> Self {
        Self {
            text,
            instruction_spans,
            material: MaterialOwnership::from_rendered(material_span, true),
            relationships: Vec::new(),
        }
    }

    pub(crate) fn has_material(&self) -> bool {
        match self.material {
            MaterialOwnership::KnownSpan(..) => true,
            MaterialOwnership::KnownEmpty => false,
            MaterialOwnership::LegacyUnknown => self.text.contains(crate::prompt::RECALL_HEADER),
        }
    }

    fn transformed(mut self, f: impl Fn(&str) -> String) -> Option<Self> {
        let mut span = self.material.span();
        self.text = transform_rendered(
            &self.text,
            &mut self.instruction_spans,
            self.material.is_tracked().then_some(&mut span),
            &mut self.relationships,
            f,
        )?;
        if self.material.is_tracked() {
            self.material = MaterialOwnership::from_rendered(span, true);
        }
        Some(self)
    }

    pub(crate) fn replace_material(&mut self, replacement: &str) -> bool {
        let retained = self.material.owns_block_in(&self.text);
        if let Some(updated) = replace_material_in_rendered(
            &self.text,
            &mut self.material,
            Some(&mut self.instruction_spans),
            &mut None,
            replacement,
        ) {
            if !retained {
                self.relationships.clear();
            }
            self.text = updated;
            return true;
        }
        false
    }
}

/// Reserved2 keeps the current wake's full form available if replay loses its base briefing.
#[derive(Default)]
pub(crate) struct TurnDelivery {
    pub visuals: Option<Arc<crate::media::visual::Batch>>,
    pub wake_visuals: Option<crate::media::visual::wake::Admission>,
    pub withheld_visual: bool,
    /// An attachment turn can stop during synchronous admission, before its task exists.
    pub media_cancel: Option<watch::Sender<bool>>,
    /// Original journal grant. A delayed dispatch cannot re-authorize a denied reply.
    pub inbound_learning_revision: Option<i64>,
    pub recorder: Option<crate::turn_ledger::Recorder>,
    pub briefing: Option<Value>,
    pub full_prompt: Option<RenderedProjection>,
    pub prompt: Option<PromptSource>,
    pub material_fit: Option<MaterialFit>,
    pub relationships: Vec<RelationshipSpan>,
    pub impression_speakers: Vec<(String, String)>,
    pub relationship_reads: RelationshipReads,
    pub recalled: Vec<i64>,
    pub memory_incarnation: Option<String>,
    pub reserved2_budget: Option<crate::pipeline::Reserved2Budget>,
    pub memory_store: Option<TurnMemoryStore>,
    pub wake_reason: Option<String>,
    pub self_identity_line: Option<String>,
    #[cfg(test)]
    pub cap_clock: Option<Arc<std::sync::atomic::AtomicI64>>,
}

impl TurnDelivery {
    fn admission_user(&self, request: &TurnRequest) -> Option<(&str, ChatMessage)> {
        let full = self.full_prompt.as_ref()?;
        Some((&full.text, self.full_user(request, full)))
    }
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

impl PromptSource {
    /// The projected body and every offset into it change as one unit.
    fn transform_text(
        &mut self,
        text: &str,
        relationships: &mut [RelationshipSpan],
        transform: impl Fn(&str) -> String,
    ) -> Option<String> {
        let Self::Rendered {
            instruction_spans,
            material_span,
            ..
        } = self
        else {
            return Some(transform(text));
        };
        transform_rendered(
            text,
            instruction_spans,
            Some(material_span),
            relationships,
            transform,
        )
    }
}

// Keep the existing text part for canonical readers and for replay with older versions.
const PROMPT_SOURCE_TYPE: &str = "her_prompt_source";

#[cfg(test)]
fn bridge_user_message(message: ChatMessage, source: &PromptSource) -> ChatMessage {
    projected_user_message(message, source, None, &[])
}

fn projected_user_message(
    mut message: ChatMessage,
    source: &PromptSource,
    material_fit: Option<MaterialFit>,
    relationships: &[RelationshipSpan],
) -> ChatMessage {
    let mut data = serde_json::json!({"type": PROMPT_SOURCE_TYPE, "source": source});
    if let Some(fit) = material_fit {
        data["materialFit"] = serde_json::json!(fit);
        if matches!(source, PromptSource::Rendered { briefing: true, .. }) {
            data["relationships"] = serde_json::json!(relationships);
        }
    }
    message.content.push(ContentPart::from_custom(data, None));
    message
}

impl TurnDelivery {
    /// The two forms share one pending receipt. If either loses its verified
    /// boundaries, neither can install sections or advance instruction cursors.
    pub(crate) fn transform_prompt(
        &mut self,
        text: &str,
        transform: impl Fn(&str) -> String,
    ) -> String {
        let current = match &mut self.prompt {
            Some(source) => source.transform_text(text, &mut self.relationships, &transform),
            None => Some(transform(text)),
        };
        if let Some(body) = current {
            let Some(full) = self.full_prompt.take() else {
                return body;
            };
            self.full_prompt = full.transformed(transform);
            if self.full_prompt.is_some() {
                return body;
            }
        }
        self.prompt = Some(PromptSource::Rendered {
            snapshot: false,
            briefing: true,
            history_slot: None,
            material_span: None,
            material_tracked: true,
            instruction_spans: Vec::new(),
        });
        self.full_prompt = None;
        self.briefing = None;
        self.relationships.clear();
        self.recalled.clear();
        self.memory_incarnation = None;
        LEGACY_MATERIAL_GAP.into()
    }

    fn full_user(&self, request: &TurnRequest, full: &RenderedProjection) -> ChatMessage {
        let user = user_message(&full.text, &request.media);
        let Some(PromptSource::Rendered {
            snapshot,
            history_slot,
            briefing,
            ..
        }) = &self.prompt
        else {
            return user;
        };
        projected_user_message(
            user,
            &PromptSource::Rendered {
                snapshot: *snapshot,
                history_slot: *history_slot,
                briefing: *briefing,
                material_span: full.material.span(),
                material_tracked: full.material.is_tracked(),
                instruction_spans: full.instruction_spans.clone(),
            },
            self.material_fit,
            &full.relationships,
        )
    }
}

/// An untracked legacy Briefing can contain a subject hint with no header.
/// Withhold it whenever the optional content has no verifiable boundaries.
pub(crate) const LEGACY_MATERIAL_GAP: &str =
    "（该历史轮次缺少结构化记忆边界，已省略未核验内容；如需核对原话请改用 history_lookup）";

/// Build a fail-closed gap projection preserving only independently identified instruction spans
/// (excluding any span containing `RECALL_HEADER`) plus any newly authorized `replacement` Material.
fn build_indeterminate_material_gap(
    text: &str,
    material: &mut MaterialOwnership,
    mut instruction_spans: Option<&mut Vec<(usize, usize)>>,
    history_slot: &mut Option<history::index::Slot>,
    replacement: &str,
) -> String {
    // The gap replaces the entire wake, including the clock and directory boundaries.
    *history_slot = None;
    let mut kept_slices: Vec<&str> = Vec::new();
    if let Some(ref spans) = instruction_spans {
        let mut sorted: Vec<(usize, usize)> = spans
            .iter()
            .copied()
            .filter(|&(s, e)| {
                s < e
                    && e <= text.len()
                    && text.is_char_boundary(s)
                    && text.is_char_boundary(e)
                    && !text[s..e].contains(crate::prompt::RECALL_HEADER)
            })
            .collect();
        sorted.sort_by_key(|&(s, e)| (s, e));
        let mut last_end = 0usize;
        for (s, e) in sorted {
            if s >= last_end {
                kept_slices.push(&text[s..e]);
                last_end = e;
            }
        }
    }
    let mut out = String::from(LEGACY_MATERIAL_GAP);
    *material = if replacement.is_empty() {
        MaterialOwnership::KnownEmpty
    } else {
        out.push_str("\n\n");
        let start = out.len();
        out.push_str(replacement);
        MaterialOwnership::KnownSpan(start, out.len())
    };
    let mut new_spans = Vec::with_capacity(kept_slices.len());
    for slice in kept_slices {
        out.push_str("\n\n");
        let start = out.len();
        out.push_str(slice);
        new_spans.push((start, out.len()));
    }
    if let Some(ref mut spans) = instruction_spans {
        **spans = new_spans;
    }
    out
}

/// Replace or strip Material inside rendered user prompt text using its explicit
/// `MaterialOwnership`. Known-empty prompts are never scanned; untracked legacy
/// Briefings fail closed to an explicit gap without guessing text cuts.
pub(super) fn replace_material_in_rendered(
    text: &str,
    material: &mut MaterialOwnership,
    mut instruction_spans: Option<&mut Vec<(usize, usize)>>,
    history_slot: &mut Option<history::index::Slot>,
    replacement: &str,
) -> Option<String> {
    match *material {
        MaterialOwnership::KnownEmpty => None,
        MaterialOwnership::KnownSpan(start, end) => {
            if !material.owns_block_in(text) {
                return Some(build_indeterminate_material_gap(
                    text,
                    material,
                    instruction_spans,
                    history_slot,
                    replacement,
                ));
            }
            if &text[start..end] == replacement {
                return None;
            }
            let old_len = end - start;
            let new_len = replacement.len();
            let mut out = String::with_capacity(text.len() - old_len + new_len);
            out.push_str(&text[..start]);
            out.push_str(replacement);
            out.push_str(&text[end..]);
            *material = if replacement.is_empty() {
                MaterialOwnership::KnownEmpty
            } else {
                MaterialOwnership::KnownSpan(start, start + new_len)
            };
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
        MaterialOwnership::LegacyUnknown => {
            Some(build_indeterminate_material_gap(
                text,
                material,
                instruction_spans,
                history_slot,
                replacement,
            ))
        }
    }
}

fn message_has_material(message: &ChatMessage) -> bool {
    if let Some(ContentPart::Custom(meta)) = message.content.iter().last() {
        if meta.typ() == Some(PROMPT_SOURCE_TYPE) {
            if let Ok(source) = serde_json::from_value::<PromptSource>(meta.data["source"].clone())
            {
                match source {
                    PromptSource::Chat(p) => return !p.material.is_empty(),
                    PromptSource::Rendered {
                        material_tracked,
                        material_span,
                        ..
                    } => {
                        return match MaterialOwnership::from_rendered(
                            material_span,
                            material_tracked,
                        ) {
                            MaterialOwnership::KnownSpan(..) => true,
                            MaterialOwnership::KnownEmpty => false,
                            MaterialOwnership::LegacyUnknown => message
                                .content
                                .first_text()
                                .is_some_and(|t| t.contains(crate::prompt::RECALL_HEADER)),
                        };
                    }
                }
            }
        }
    }
    message
        .content
        .first_text()
        .is_some_and(|t| t.contains(crate::prompt::RECALL_HEADER))
}

/// Replace or strip the recalled Material block in a `ChatMessage` (covering both structured
/// `PromptSource::Chat` metadata and `PromptSource::Rendered` tracked/legacy ownership).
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
                        material_span,
                        material_tracked,
                        instruction_spans,
                        history_slot,
                        briefing,
                        ..
                    } => {
                        let mut ownership =
                            MaterialOwnership::from_rendered(*material_span, *material_tracked);
                        if let Some(ContentPart::Text(text)) = rest_parts
                            .iter_mut()
                            .find(|part| matches!(part, ContentPart::Text(_)))
                        {
                            // An older Briefing can contain an index hint with
                            // no recall heading. Ordinary user text has no such layer.
                            if !*briefing && !ownership.is_tracked() && !text.contains(crate::prompt::RECALL_HEADER) {
                                return false;
                            }
                            let retained = ownership.owns_block_in(text);
                            if let Some(updated) = replace_material_in_rendered(
                                text,
                                &mut ownership,
                                Some(instruction_spans),
                                history_slot,
                                replacement,
                            ) {
                                *text = updated;
                                *material_span = ownership.span();
                                *material_tracked = ownership.is_tracked();
                                if !retained && meta.data.get("relationships").is_some() {
                                    meta.data["relationships"] = serde_json::json!([]);
                                }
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
        if !text.contains(crate::prompt::RECALL_HEADER) {
            return false;
        }
        let mut ownership = MaterialOwnership::LegacyUnknown;
        if let Some(updated) =
            replace_material_in_rendered(text, &mut ownership, None, &mut None, replacement)
        {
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
        apply_confirmed_hits(
            context,
            store,
            memory_store,
            turn_id,
            expected_inc.as_deref(),
            ids,
        );
    }
}

/// Keep failed writes pending. The memory receipt makes retry safe even when
/// the count committed before acknowledgement in the conversation store.
fn apply_confirmed_hits(
    context: &RuntimeContext,
    store: &store::Store,
    memory_store: &TurnMemoryStore,
    turn_id: &str,
    incarnation: Option<&str>,
    ids: &[i64],
) {
    if ids.is_empty() {
        return;
    }
    let applied = match incarnation {
        None => false,
        Some(inc) => {
            match memory_store.record_recall_hits_idempotent(context, turn_id, Some(inc), ids) {
                Ok(applied) => applied,
                Err(_) => {
                    crate::safe_eprintln!(
                        "[harness] confirmed memory hit accounting remains pending"
                    );
                    return;
                }
            }
        }
    };
    if store
        .record_wake_briefing_hits_applied(turn_id, ids, applied)
        .is_err()
    {
        crate::safe_eprintln!("[harness] memory hit acknowledgement remains pending");
    }
}

fn strip_user_material(messages: &mut [ChatMessage]) {
    for msg in messages {
        if msg.role == genai::chat::ChatRole::User {
            replace_material_in_message(msg, "");
        }
    }
}

/// Keep a previously delivered card or shared event only while it belongs
/// to the current reader's active sections. The stored fact remains intact.
fn project_relationships(
    message: &mut ChatMessage,
    sections: Option<&Value>,
    stale_legacy: bool,
) -> Result<(), String> {
    let meta = match message.content.iter().last() {
        Some(ContentPart::Custom(meta)) if meta.typ() == Some(PROMPT_SOURCE_TYPE) => Some(meta),
        _ => None,
    };
    let Some(meta) = meta else {
        if stale_legacy {
            *message = ChatMessage::user(LEGACY_MATERIAL_GAP);
        }
        return Ok(());
    };
    let invalid = "invalid briefing relationship projection";
    let legacy = meta.data.get("relationships").is_none();
    let spans: Vec<RelationshipSpan> = match meta.data.get("relationships") {
        Some(saved) => serde_json::from_value(saved.clone()).map_err(|_| invalid)?,
        None if stale_legacy => Vec::new(),
        None => return Ok(()),
    };
    if !spans.is_empty() {
        let text = message.content.first_text().ok_or(invalid)?;
        let mut end = 0;
        for span in &spans {
            if span.start < end || span.start >= span.end || text.get(span.start..span.end).is_none() {
                return Err(invalid.into());
            }
            end = span.end;
        }
    }
    let (mut kept, removed): (Vec<_>, Vec<_>) = spans.into_iter().partition(|section| {
        sections.and_then(|s| s[&section.name].as_str()) == Some(section.revision.as_str())
    });
    if !legacy && removed.is_empty() {
        return Ok(());
    }
    let mut source: PromptSource =
        serde_json::from_value(meta.data["source"].clone()).map_err(|_| invalid)?;
    let Some(ContentPart::Text(text)) = message.content.iter_mut().next() else {
        return Err(invalid.into());
    };
    let PromptSource::Rendered {
        instruction_spans,
        material_span,
        material_tracked,
        history_slot,
        ..
    } = &mut source
    else {
        return Err(invalid.into());
    };
    if legacy {
        // A receipt proves a now-withheld section was sent, but cannot
        // establish its byte range. Never scan chat for a matching label.
        *text = build_indeterminate_material_gap(
            text,
            &mut MaterialOwnership::KnownEmpty,
            Some(&mut *instruction_spans),
            history_slot,
            "",
        );
        *material_span = None;
        *material_tracked = true;
    }
    for section in removed.iter().rev() {
        let (start, end) = (section.start, section.end);
        // A later projection may retire another section from this same copy.
        for (s, e) in instruction_spans
            .iter_mut()
            .chain(material_span.iter_mut())
            .map(|span| (&mut span.0, &mut span.1))
            .chain(kept.iter_mut().map(|span| (&mut span.start, &mut span.end)))
        {
            if *s >= end {
                *s -= end - start;
                *e -= end - start;
            } else if *e > start {
                return Err(invalid.into());
            }
        }
        text.replace_range(start..end, "");
    }
    let Some(ContentPart::Custom(meta)) = message.content.iter_mut().last() else {
        return Err(invalid.into());
    };
    meta.data["source"] = serde_json::to_value(source).map_err(|_| invalid)?;
    meta.data["relationships"] = serde_json::to_value(kept).map_err(|_| invalid)?;
    Ok(())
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

/// Keep the admitted speaker selection in memory alongside the section hashes.
/// New messages affect the next wake, never the meaning of the current receipt.
struct PendingSections {
    hashes: Value,
    speakers: Vec<(String, String)>,
    reads: RelationshipReads,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SectionCheck {
    Current,
    Mismatched,
    Unavailable,
}

impl RelationshipReads {
    fn affects(self, section: &str) -> bool {
        if section == "impressions" {
            self.impressions_error || self.impressions_affinity_error
        } else {
            self.shared_history_error
        }
    }
}

impl PendingSections {
    // Both sides of a changed hash need complete reads. A proven mismatch
    // on another section remains a veto even if this section was unreadable.
    fn compare(&self, mut check: impl FnMut(&str, &Value) -> SectionCheck) -> SectionCheck {
        let mut result = SectionCheck::Current;
        for name in ["impressions", "shared_history"] {
            let Some(expected) = self.hashes.get(name) else {
                continue;
            };
            match check(name, expected) {
                SectionCheck::Current => {}
                SectionCheck::Mismatched if !self.reads.affects(name) => return SectionCheck::Mismatched,
                _ => result = SectionCheck::Unavailable,
            }
        }
        result
    }

    fn rebuilt(&self, next: &Value, reads: RelationshipReads) -> SectionCheck {
        self.compare(|name, revision| {
            if next.get(name) == Some(revision) {
                SectionCheck::Current
            } else if reads.affects(name) {
                SectionCheck::Unavailable
            } else {
                SectionCheck::Mismatched
            }
        })
    }
}

/// A grant or correction can change while a mandatory snapshot is in flight.
/// Recreate only sections whose text the pending briefing authorizes for
/// this request, including sections retained by a delta from prior rounds.
fn relationships_current(
    store: &crate::memory::MemoryStore,
    view: &Value,
    key: &str,
    sections: &PendingSections,
    credentials: &store::verbatim::Credentials,
    now: i64,
    deadline: std::time::Instant,
) -> SectionCheck {
    use sha2::{Digest, Sha256};
    let mask = |text: &str| credentials.mask_for_view(text, view);
    sections.compare(|name, expected| {
        let (groups, degraded) = if name == "impressions" {
            let impressions = crate::prompt::impression_groups_with_store(
                view,
                Some(store),
                crate::prompt::ImpressionSource::Selected(&sections.speakers),
                key,
                view,
                now,
                mask,
            );
            (impressions.groups, impressions.card_read_failed || impressions.affinity_read_failed)
        } else {
            let Ok(events) = crate::prompt::shared_history_groups_with_store(
                view, Some(store), key, view, mask,
            ) else {
                return SectionCheck::Unavailable;
            };
            (events, false)
        };
        let rendered = crate::briefing::render_groups(&groups);
        let changed = rendered.is_empty() || expected != &format!("{:x}", Sha256::digest(rendered.as_bytes()));
        if std::time::Instant::now() >= deadline || (changed && degraded) {
            SectionCheck::Unavailable
        } else if changed {
            SectionCheck::Mismatched
        } else {
            SectionCheck::Current
        }
    })
}

/// One read of the currently authorized rows per projection, shared by this
/// wake and all replayed rounds. Neither fallback nor replay ranks new rows.
struct MaterialView<'a> {
    view: &'a Value,
    request: &'a TurnRequest,
    budgets: crate::briefing::Budgets,
    credentials: Option<store::verbatim::Credentials>,
    incarnation: Option<String>,
    rows: std::collections::HashMap<i64, her_memory::Hit>,
    hint: (i64, Vec<String>),
    relationship: SectionCheck,
}

#[derive(Default)]
struct ProjectedMaterial {
    block: String,
    model_text: String,
    ids: Vec<i64>,
}

impl<'a> MaterialView<'a> {
    fn load(
        context: &RuntimeContext,
        view: &'a Value,
        request: &'a TurnRequest,
        memory_store: &TurnMemoryStore,
        mut ids: Vec<i64>,
        sections: Option<&PendingSections>,
    ) -> Self {
        let sections = sections.filter(|s| {
            s.hashes.get("impressions").is_some() || s.hashes.get("shared_history").is_some()
        });
        let mut result = Self {
            view,
            request,
            budgets: crate::briefing::Budgets::from_cfg(view),
            credentials: None,
            incarnation: None,
            rows: Default::default(),
            hint: Default::default(),
            relationship: if sections.is_some() {
                SectionCheck::Unavailable
            } else {
                SectionCheck::Current
            },
        };
        // Disabling automatic Material leaves the separately budgeted
        // Relationship sections subject to their usual verification.
        if !is_memory_enabled(view) {
            ids.clear();
        }
        if ids.is_empty() && sections.is_none() {
            return result;
        }
        if request.tools.admitted_mode() == Some(crate::config::Mode::ClosedAgent) {
            if sections.is_some() {
                result.relationship = SectionCheck::Mismatched;
            }
            return result;
        }
        ids.sort_unstable();
        ids.dedup();
        let deadline = std::time::Instant::now() + Duration::from_millis(250);
        let scoped = context.without_read_retries();
        let Ok(doc) = crate::conversation_state::ConversationState::for_runtime(&scoped)
            .read_optional_document()
        else {
            return result;
        };
        let Ok(credentials) =
            store::verbatim::Credentials::load_within(&scoped, deadline, Some(&doc))
        else {
            return result;
        };
        let lookup = memory_store.read_for_delivery(context, view, deadline, |store| {
            let tx = store.conn().unchecked_transaction()?;
            let incarnation = store.incarnation()?;
            // Credential loading and reader admission can outlast a row's expiry.
            let now = context
                .shadow
                .as_ref()
                .and_then(|s| s.recall_config().reference_now_ms)
                .unwrap_or_else(crate::prompt::now_ms);
            if let Some(sections) = sections {
                let checked = relationships_current(
                    store, view, &request.conversation, sections, &credentials, now, deadline,
                );
                if checked != SectionCheck::Current {
                    // Retain a verified veto even if the outer SQL clock subsequently expires.
                    result.relationship = checked;
                    return Ok(None);
                }
            }
            // An incomplete atomic snapshot remains unavailable for required sections.
            let (hits, hint) = if ids.is_empty() {
                // Keep the deadline check from the skipped empty hits lookup.
                if std::time::Instant::now() >= deadline {
                    return Ok(None);
                }
                (Vec::new(), Default::default())
            } else {
                let reader = store.for_reader(&request.conversation);
                let hits = reader.visible_hits_by_ids_within(&ids, now, Some(deadline))?;
                let hint = crate::memory::index_hint_within(&reader, &[], 8, now, Some(deadline))?;
                (hits, hint)
            };
            tx.commit()?;
            Ok(Some((incarnation, hits, hint)))
        });
        let (incarnation, hits, hint) = match lookup {
            Ok(Some(snapshot)) => snapshot,
            Ok(None) => return result,
            Err(_) => {
                crate::safe_eprintln!(
                    "[harness] omitted Material because delivery verification failed"
                );
                return result;
            }
        };
        result.incarnation = Some(incarnation);
        result.rows = hits.into_iter().map(|row| (row.id, row)).collect();
        result.hint = hint;
        result.credentials = Some(credentials);
        result.relationship = SectionCheck::Current;
        result
    }

    fn project(
        &self,
        msg: &ChatMessage,
        ids: &[i64],
        incarnation: Option<&str>,
    ) -> ProjectedMaterial {
        if ids.is_empty()
            || incarnation.is_none()
            || incarnation != self.incarnation.as_deref()
            || !message_has_material(msg)
        {
            return ProjectedMaterial::default();
        }
        let mut fit = MaterialFit {
            tokens: self.budgets.material,
            items: self.budgets.material_items,
            has_exact_history: false,
        };
        if let Some(ContentPart::Custom(meta)) = msg.content.iter().last() {
            if let Some(saved) = meta.data.get("materialFit") {
                let Ok(admitted) = serde_json::from_value::<MaterialFit>(saved.clone()) else {
                    return ProjectedMaterial::default();
                };
                fit.tokens = fit.tokens.min(admitted.tokens);
                fit.items = fit.items.min(admitted.items);
                fit.has_exact_history = admitted.has_exact_history;
            } else {
                fit.has_exact_history = message_has_exact_history(msg);
            }
        }
        // Preserve receipt order even when lookup and storage order differ.
        let mut seen = std::collections::HashSet::new();
        let hits: Vec<_> = ids
            .iter()
            .filter(|id| seen.insert(**id))
            .filter_map(|id| self.rows.get(id).cloned())
            .collect();
        let Some(credentials) = &self.credentials else {
            return ProjectedMaterial::default();
        };
        let generation = std::slice::from_ref(&self.request.generation);
        let sanitize = |s: &str| {
            crate::activity::mask_log_text(
                &self
                    .request
                    .route
                    .redact(&credentials.mask_for_view(s, self.view)),
                generation,
            )
        };
        let items = crate::prompt::format_masked_recall_items(&hits, self.view, sanitize);
        let visible = |s: &str| {
            crate::activity::mask_log_text(
                &crate::model_view::strip_from_model_text(s, self.view),
                generation,
            )
        };
        let (raw, ids) = crate::prompt::render_recall_block_with_projection(
            &hits,
            &items,
            fit.items,
            fit.tokens,
            (self.hint.0, &self.hint.1),
            fit.has_exact_history,
            self.view,
            sanitize,
            |s| visible(&sanitize(s)),
        );
        let block = sanitize(&raw);
        let model_text = visible(&block);
        ProjectedMaterial {
            block,
            model_text,
            ids,
        }
    }

    fn replay(
        &self,
        messages: &mut [ChatMessage],
        confirmed: bool,
        ids: &mut Vec<i64>,
        incarnation: &mut Option<String>,
    ) -> bool {
        let selected = messages
            .first()
            .filter(|m| confirmed && m.role == ChatRole::User)
            .map(|m| self.project(m, ids, incarnation.as_deref()))
            .unwrap_or_default();
        *ids = selected.ids;
        if ids.is_empty() {
            *incarnation = None;
        }
        let mut changed = false;
        for (i, msg) in messages.iter_mut().enumerate() {
            if msg.role == ChatRole::User {
                changed |=
                    replace_material_in_message(msg, if i == 0 { &selected.block } else { "" });
            }
        }
        changed
    }
}

fn filter_replay_material(
    context: &RuntimeContext,
    request: &TurnRequest,
    memory_store: &TurnMemoryStore,
    history: &mut store::History,
) {
    if history.rounds.is_empty() {
        return;
    }
    let Ok(view) = context
        .load_config()
        .and_then(|cfg| crate::model_view::with_blacklist_checked(context, &cfg))
    else {
        for round in &mut history.rounds {
            strip_user_material(&mut round.messages);
            round.confirmed_recalled.clear();
            round.confirmed_incarnation = None;
        }
        return;
    };
    let ids = history
        .rounds
        .iter()
        .filter(|r| r.confirmed && r.tracked_material)
        .flat_map(|r| r.confirmed_recalled.iter().copied())
        .collect();
    let material = MaterialView::load(context, &view, request, memory_store, ids, None);
    for round in &mut history.rounds {
        material.replay(
            &mut round.messages,
            round.confirmed && round.tracked_material,
            &mut round.confirmed_recalled,
            &mut round.confirmed_incarnation,
        );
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
    effective_full_prompt: &mut Option<RenderedProjection>,
    replay: Option<(
        &mut [ChatMessage],
        &[std::ops::Range<usize>],
        &mut [Option<handover::ReplayRoundMaterial>],
    )>,
    sections: Option<&PendingSections>,
) -> Result<(bool, String), String> {
    let mut ids = effective_recalled.clone();
    if let Some((_, _, rounds)) = &replay {
        ids.extend(
            rounds
                .iter()
                .flatten()
                .filter(|r| r.confirmed && r.tracked_material)
                .flat_map(|r| r.confirmed_recalled.iter().copied()),
        );
    }
    let material = MaterialView::load(
        context,
        projection_view,
        request,
        memory_store,
        ids,
        sections,
    );
    if material.relationship != SectionCheck::Current {
        if material.relationship == SectionCheck::Unavailable {
            crate::faithfulness::note_relationship(
                context, &request.conversation, &request.id, RelationshipMiss::Delivery,
            );
            crate::safe_eprintln!("[harness] wake relationship verification unavailable");
        } else {
            crate::safe_eprintln!("[harness] wake relationship verification did not match the admitted view");
        }
        return Err(crate::briefing::WAKE_BRIEFING_CHANGED.to_owned());
    }
    let selected = if effective_full_prompt
        .as_ref()
        .is_none_or(RenderedProjection::has_material)
    {
        material.project(
            user_msg,
            effective_recalled,
            effective_incarnation.as_deref(),
        )
    } else {
        ProjectedMaterial::default()
    };
    *effective_recalled = selected.ids;
    if effective_recalled.is_empty() {
        *effective_incarnation = None;
    }
    let mut changed = replace_material_in_message(user_msg, &selected.block);
    if let Some(full) = effective_full_prompt {
        changed |= full.replace_material(&selected.block);
    }
    if let Some((prefix, ranges, rounds)) = replay {
        for (range, meta) in ranges.iter().zip(rounds) {
            if let Some(meta) = meta {
                changed |= material.replay(
                    &mut prefix[range.clone()],
                    meta.confirmed && meta.tracked_material,
                    &mut meta.confirmed_recalled,
                    &mut meta.confirmed_incarnation,
                );
            }
        }
    }
    Ok((changed, selected.model_text))
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn revalidate_submission_material(
    context: &RuntimeContext,
    projection_view: &Value,
    request: &TurnRequest,
    memory_store: &TurnMemoryStore,
    user_msg: &mut ChatMessage,
    effective_recalled: &mut Vec<i64>,
    effective_incarnation: &mut Option<String>,
    effective_full_prompt: &mut Option<RenderedProjection>,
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
        None,
        None,
    )
    .unwrap()
    .0
}

impl TurnDelivery {
    /// A live Mimic briefing without a plan is deliberately receipt-free.
    /// Reminders have no initial plan either, but carry a non-briefing prompt.
    fn missing_wake_plan(&self) -> bool {
        self.briefing.is_none()
            && matches!(
                self.prompt,
                Some(PromptSource::Rendered { briefing: true, .. })
            )
    }

    fn visual_deadline(&self, context: &RuntimeContext, key: &str, deadline: std::time::Instant) -> Option<std::time::Instant> {
        let budget = self.reserved2_budget?;
        let state = context.read_social_state().ok()?;
        #[cfg(test)]
        let now = self.cap_clock.as_ref().map_or_else(crate::turn_ledger::now_ms, |clock| clock.load(Ordering::Acquire));
        #[cfg(not(test))]
        let now = crate::turn_ledger::now_ms();
        let remaining = budget.deadline_for(&state["conversations"][key])
            .saturating_sub(now).saturating_sub(crate::console::TURN_CLOSE_MARGIN_MS);
        (remaining > 0).then(|| deadline.min(std::time::Instant::now() + Duration::from_millis(remaining as u64)))
    }

    fn check_deadline(&self, context: &RuntimeContext, key: &str) -> Result<(), String> {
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
    Cancelled(Option<Usage>),
    InputLength(Option<crate::quota_backoff::QuotaSignal>),
    Dropped(String),
    /// HTTP 429, with the wait the response asked for (`rate_limit_wait`).
    RateLimited {
        reason: String,
        wait: Option<Duration>,
        rejected: bool,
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
    admission: store::AdmissionTiming,
    first_dispatch: Option<std::time::Instant>,
    first_useful: Option<std::time::Instant>,
    /// The model of the route the turn's last request went to.
    model: String,
    failures: Vec<RouteFailure>,
    route_chain_exhausted: bool,
    owner_interaction_closed: bool,
    // The confirmed provider result needs no more model or tool work.
    terminal_answer: bool,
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
    pub(crate) fn timing(
        &self,
        begun: std::time::Instant,
        capacity_wait: Duration,
    ) -> Vec<(&'static str, i64)> {
        let progress = self.progress.lock().unwrap_or_else(|p| p.into_inner());
        let admission = progress.admission;
        let mut segments = vec![
            ("historyUs", admission.history.as_micros() as i64),
            ("candidateVerifyUs", admission.verify.as_micros() as i64),
            ("writerWaitUs", admission.writer_wait.as_micros() as i64),
            ("capacityWaitUs", capacity_wait.as_micros() as i64),
        ];
        if let Some(first) = progress.first_dispatch {
            let dispatch = first.saturating_duration_since(begun);
            let setup = dispatch.saturating_sub(
                admission.history + admission.verify + admission.writer_wait + capacity_wait,
            );
            segments.push(("setupMs", setup.as_millis() as i64));
            segments.push(("firstDispatchMs", dispatch.as_millis() as i64));
        }
        if let Some(first) = progress.first_useful {
            segments.push((
                "firstUsefulReplyMs",
                first.saturating_duration_since(begun).as_millis() as i64,
            ));
        }
        segments
    }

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
        if matches!(*self.status.borrow(), Status::Running) {
            self.cancel();
        }
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static AFTER_STORE_ADMIT: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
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

    #[cfg(test)]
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
        wake: &crate::briefing::AssembledWake,
        briefing: Value,
    ) -> Result<(), String> {
        let route = ModelRoute::for_conversation(&self.context, cfg, conversation)?;
        let req = TurnRequest {
            id: id.into(),
            conversation: conversation.into(),
            generation: generation.into(),
            prompt: wake.text.clone(),
            media: Vec::new(),
            profile: MIMIC_PROFILE.into(),
            route,
            deadline: Duration::from_secs(30),
            tools: Tools::empty(),
            limits: Limits::from_config(cfg),
        };
        let mut user = projected_user_message(
            req.user_message(),
            &PromptSource::Rendered {
                snapshot: wake.has_snapshot,
                briefing: true,
                history_slot: Some(wake.history_slot),
                material_span: wake.material_span,
                material_tracked: true,
                instruction_spans: wake.instruction_spans.clone(),
            },
            Some(wake.material_fit),
            &wake.relationships,
        );
        self.store.admit_with_briefing(&req, &mut user, Some(briefing), None)?;
        self.store.start_test_attempt(&req)?;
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
        let deadline = tokio::time::Instant::now() + request.deadline;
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
        request.prompt = delivery.transform_prompt(&request.prompt, |text| route.redact(text));
        request.profile = route.redact(&request.profile);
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
            user = projected_user_message(
                user,
                source,
                delivery.material_fit,
                &delivery.relationships,
            );
        }
        let has_briefing_or_recall = delivery.briefing.is_some() || !delivery.recalled.is_empty();
        request.deadline = deadline.saturating_duration_since(tokio::time::Instant::now());
        let mut history = self.store.admit_with_briefing(
            &request, &mut user, delivery.briefing.clone(), Some(&delivery),
        )?;
        #[cfg(test)]
        if let Some(hook) = AFTER_STORE_ADMIT.take() {
            hook();
        }
        let instruction = request.tools.instruction();
        let memory_store = delivery
            .memory_store
            .take()
            .unwrap_or_else(|| request.tools.memory_store());
        recover_unapplied_briefing_hits(&self.context, &self.store, &memory_store, &history);
        filter_replay_material(&self.context, &request, &memory_store, &mut history);
        let store = self.store.clone();
        let (status_tx, status) = watch::channel(Status::Running);
        let (cancel, cancelled) = match delivery.media_cancel.take() {
            Some(cancel) => {
                let receiver = cancel.subscribe();
                (cancel, receiver)
            }
            None => watch::channel(false),
        };
        let client = self.client.clone();
        let context = self.context.clone();
        let sent = Arc::new(AtomicBool::new(false));
        let sent_flag = sent.clone();
        let progress = Arc::new(std::sync::Mutex::new(Progress {
            admission: history.timing,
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
            let deadline_generation = std::sync::OnceLock::new();
            let mut recalled = delivery.recalled.clone();
            let mut memory_incarnation = delivery.memory_incarnation.clone();
            let mut full_prompt = delivery.full_prompt.clone();
            let mut briefing_confirmed = false;
            let fixed_deadline = delivery.reserved2_budget.is_none().then_some(deadline);
            let execution = tool_loop(
                &context,
                &client,
                &store,
                &request,
                history,
                user,
                &mut delivery,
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
                &mut briefing_confirmed,
                has_briefing_or_recall,
            );
            let (outcome, interrupted) = settle_turn(
                execution,
                fixed_deadline,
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
                    None => {
                        let Event::Assistant { text, .. } = &event;
                        let status = Status::Completed(text.clone());
                        assistant = Some(event);
                        status
                    }
                },
            };
            let witnessed_cap = matches!(&result, Status::Failed(reason) if reason == DEADLINE_EXCEEDED)
                && delivery.reserved2_budget.is_some()
                && crate::social_state::observation_at_cap(
                    &context, &request.conversation, &request.id, delivery.reserved2_budget,
                );
            if (task_observation.load(Ordering::SeqCst) || witnessed_cap)
                && matches!(result, Status::Failed(_) | Status::Cancelled)
            {
                result = Status::ObservationSleep;
            }
            let reason = match &result {
                Status::ObservationSleep => Some("observationSleep"),
                Status::Failed(_) if progress_for_task.lock().unwrap_or_else(|p| p.into_inner()).route_chain_exhausted => {
                    Some("route-exhausted")
                }
                _ => None,
            };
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
            if assistant.is_some()
                && request.tools.admitted_mode() != Some(crate::config::Mode::Mimic)
                && matches!(&result, Status::Completed(text)
                    if !text.trim().is_empty() && !crate::pipeline::is_silent_marker(text.trim()))
            {
                progress_for_task.lock().unwrap_or_else(|p| p.into_inner())
                    .first_useful.get_or_insert_with(std::time::Instant::now);
            }
            if assistant.is_some() && confirm_ids.is_some() {
                apply_confirmed_hits(
                    &context,
                    &store,
                    &memory_store,
                    &request.id,
                    memory_incarnation.as_deref(),
                    &recalled,
                );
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
        _ = async { cancelled.wait_for(|stop| *stop).await.is_ok() } => Status::Cancelled,
        _ = async {
            match deadline {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending().await,
            }
        } => {
            // An accepted tool reply must settle under revoked authority. Only
            // an already verified terminal model answer can finish normally.
            if progress.is_some_and(|p| p.lock().unwrap_or_else(|p| p.into_inner()).terminal_answer) {
                let outcome = execution.await;
                return (outcome, (*cancelled.borrow()).then_some(Status::Cancelled));
            }
            Status::Failed(DEADLINE_EXCEEDED.into())
        },
        result = &mut execution => return (result, None),
    };

    // Keep ownership of the handler and result writer. A dispatched blocking handler
    // must settle under revoked authority.
    let _ = cancel.send(true);
    if matches!(interrupted, Status::Failed(_)) {
        if let Some(progress) = progress {
            progress
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .deadline_revoked = true;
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

fn turn_is_live(context: &RuntimeContext, turn: &str) -> Result<bool, String> {
    match turn_owner(context, turn) {
        Ok(_) => Ok(false),
        Err(error) if error == "runtime file is already locked" => Ok(true),
        Err(error) => Err(error),
    }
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

/// A global reset already has a durable decision. Never wait for a handler or
/// initialize its storage during repair. The owner lock precedes the ledger
/// transaction and stays held through the final state check and any write.
pub(crate) fn resolve_global_reset(
    context: &RuntimeContext,
    turn: &crate::turn_ledger::GlobalResetTurn<'_>,
) -> Result<bool, String> {
    let _owner = match turn_owner(&context.without_read_retries(), &turn.id) {
        Ok(owner) => owner,
        Err(error) if error == "runtime file is already locked" => return Ok(false),
        Err(error) => return Err(error),
    };
    store::Store::settle_global_reset(context, turn)?;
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
    store: &Arc<store::Store>,
    request: &TurnRequest,
    history: store::History,
    user: ChatMessage,
    delivery: &mut TurnDelivery,
    memory_store: &TurnMemoryStore,
    instruction: String,
    sent: &AtomicBool,
    progress: &std::sync::Mutex<Progress>,
    deadline: tokio::time::Instant,
    deadline_generation: &std::sync::OnceLock<String>,
    cancelled: watch::Receiver<bool>,
    recalled: &mut Vec<i64>,
    memory_incarnation: &mut Option<String>,
    full_prompt: &mut Option<RenderedProjection>,
    briefing_confirmed: &mut bool,
    has_briefing_or_recall: bool,
) -> Result<Event, Failure> {
    let session = history.session.clone();
    // An audit can replace the initial briefing, including on reminders.
    // Keep its authority through retries, route changes and later tool steps.
    let mut effective_sections = delivery
        .briefing
        .as_ref()
        .and_then(|doc| doc.pointer("/pending/sections"))
        .map(|hashes| PendingSections {
            hashes: hashes.clone(),
            speakers: delivery.impression_speakers.clone(),
            reads: delivery.relationship_reads,
        });
    let (mut messages, rounds, mut replay_rounds, checkpoint_clipped) =
        handover::prepare(context, &request.conversation, history, user, instruction)?;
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
        record_usage: context.shadow.is_none(),
        allow_retries: true,
        retry_empty: true,
        allow_stream_retry: true,
        complete_on_answer: false,
        fail_action: "the turn ends",
        deadline_error: DEADLINE_EXCEEDED,
        retry_unit: request.limits.retry_unit,
        job_max_tokens: None,
        deadline,
    });
    let mut cancel = routes::Cancellation::from_watch(cancelled.clone());
    // Pure reads can reuse a provider ID on a new attempt. Submitted effects
    // keep their identity for the turn, including across route changes.
    let mut effects = std::collections::HashSet::new();
    let mut wake = visuals::Wake::bind(request, delivery);
    loop {
        let outcome = {
            let mut turn_step = TurnStep {
                wake: wake.as_mut(),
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
                effective_recalled: recalled,
                effective_incarnation: memory_incarnation,
                effective_full_prompt: full_prompt,
                effective_sections: &mut effective_sections,
                has_briefing_or_recall,
                briefing_confirmed: *briefing_confirmed,
            };
            chain.next_answer(&mut turn_step, &mut cancel).await
        };
        let TurnStepOutput { event, calls, offered, route_idx } = match outcome {
            Ok(success) => success.value,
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
        if calls.is_empty() {
            chain.mark_completed();
            return Ok(event);
        }
        let mut call_ids = std::collections::HashSet::new();
        if calls.iter().any(|call| {
            call.call_id.is_empty() || !call_ids.insert(&call.call_id) || effects.contains(&call.call_id)
        }) {
            return Err("harness duplicate or empty tool call id".into());
        }
        let attempt = store.complete_step(&request.id, &event)?;
        messages.push(message);
        for call in calls {
            // A switch restored in flight cannot grant an earlier request an extra function.
            let route = &request.route.routes[route_idx];
            let prepared = if !offered.contains(&call.fn_name) {
                Err(tools::error("Tool not found in the submitted menu"))
            } else if call.fn_name == "web_search" &&
                search::current(context, &context.load_config()?, request, delivery, &route.spec)? != routes::Search::Managed {
                Err(tools::error("search permission changed"))
            } else {
                request.tools.prepare(&call)
            };
            // Revocation may precede the pipeline's cancellation notification. It ends
            // the turn, rather than becoming a refusal with a new durable tool intent.
            check_bound(request, &cancelled, deadline)?;
            delivery.check_deadline(context, &request.conversation)?;
            let confirm_ids = (prepared.is_ok() && !*briefing_confirmed)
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
                apply_confirmed_hits(
                    context,
                    store,
                    memory_store,
                    &request.id,
                    memory_incarnation.as_deref(),
                    recalled,
                );
            }
            // Once a validated handler is scheduled, its effects may escape even if
            // it reports an error. Never retry a later model stream in this turn.
            if prepared.is_ok() {
                if !tools::repeatable_read(&call.fn_name) {
                    effects.insert(call.call_id.clone());
                }
                chain.mark_dispatched();
            }
            let (mut outcome, stop) = match prepared {
                Err(outcome) => (outcome, None),
                Ok(args) if call.fn_name == "web_search" && request.tools.search.responses_model.is_some() => {
                    search::Managed { context, client, request, delivery, route, deadline, cancelled: &cancelled }
                        .execute(&args, &run).await
                }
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
                    let search_route = route.spec.clone();
                    let search_wake = delivery.wake_reason.clone();
                    let invocation = call.clone();
                    let turn = request.id.clone();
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
                        let outcome = if invocation.fn_name == "web_search" {
                            tools.dispatch_search(&args, &search_route, search_wake.as_deref(), || {
                                !*cancel.borrow()
                                    && tokio::time::Instant::now() < deadline
                                    && check_delivery.check_deadline(&context, &key).is_ok()
                            })
                        } else {
                            tools.dispatch_for_turn(&turn, &invocation, &args)
                        };
                        (outcome, None)
                    })
                    .await
                    .map_err(|_| {
                        Failure::Uncertain(
                            "harness tool worker failed before its effect could be settled".into(),
                        )
                    })?
                }
            };
            if call.fn_name == "web_search" && outcome["_meta"]["herSearch"].is_null() {
                outcome["_meta"]["herSearch"] = serde_json::json!({"mode":"managed","status":"refused","possibleCharge":false});
            }
            let uncertain_search = outcome["_meta"]["herSearch"]["status"] == "unknown";
            let uncertain_delivery = outcome["_meta"]["herDelivery"] == "unknown";
            let sources = if call.fn_name == "qq_wait_for_messages" {
                visuals::take_wait_sources(&mut outcome)
            } else { None };
            if let Some(wake) = wake.as_mut() {
                wake.result(request, &call, &outcome, sources);
            }
            redact(&mut outcome, &request.route.credentials);
            let message = tool_message(&call, &outcome);
            store
                .settle_tool(&request.id, &run, &message, &outcome, uncertain_search || uncertain_delivery)
                .map_err(Failure::Uncertain)?;
            if let Some(reason) = stop {
                return Err(reason);
            }
            if uncertain_search {
                return Err(Failure::Failed("search outcome unknown, possible charge".into()));
            }
            if uncertain_delivery {
                return Err(Failure::Uncertain("QQ send delivery could not be confirmed; administrator confirmation required before retry".into()));
            }
            if crate::pipeline::is_send_tool(&call.fn_name) && outcome["isError"] != true {
                progress
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .first_useful
                    .get_or_insert_with(std::time::Instant::now);
                sent.store(true, Ordering::SeqCst);
                chain.mark_sent();
            }
            // Settle the submitted handler first, even when authority changed in flight.
            check_bound(request, &cancelled, deadline)?;
            messages.push(message);
        }
    }
}

struct TurnStepOutput {
    route_idx: usize,
    event: Event,
    calls: Vec<ToolCall>,
    offered: std::collections::HashSet<String>,
}

fn missed_step(
    class: &'static str,
    summary: String,
    kept: &[ChatMessage],
    response_usage: Option<Option<Usage>>,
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
        request_bytes,
        message_refs,
        observe_health: true,
        quota_signal,
    }
}

/// Mechanical check after compaction or idle rotation: verifies the active persona core (or
/// approved compact form), forms of address, and (in owner private chat) the owner's active
/// impression card are present in the outgoing model request messages.
enum AuditIssue {
    Read,
    Identity,
    OwnerCard,
}

impl AuditIssue {
    fn unavailable(&self, projection: Option<RelationshipReads>) -> bool {
        matches!(self, Self::Read)
            || (matches!(self, Self::OwnerCard) && projection.is_some_and(|r| r.impressions_error))
    }
}

/// True only when the audit actually read and verified a nonempty owner card.
fn audit_request_identity(
    context: &RuntimeContext,
    cfg: &Value,
    request: &TurnRequest,
    delivery: &TurnDelivery,
    memory_store: &TurnMemoryStore,
    delivered: &[ChatMessage],
) -> Result<bool, (AuditIssue, String)> {
    let delivery_cfg = crate::model_view::with_blacklist_checked(context, cfg)
        .map_err(|reason| (AuditIssue::Read, reason.to_owned()))?;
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
        crate::persona::PersonaLookup::Unavailable { reason, id } => {
            let kind = if id.is_none() { AuditIssue::Read } else { AuditIssue::Identity };
            return Err((kind, reason));
        }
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
                return Err((AuditIssue::Identity, "missing active persona core or approved compact form".to_string()));
            }
            if let Some(primary) =
                crate::persona::active_forms_of_address(context, &request.conversation).first()
            {
                let expected_primary = transform(primary);
                if !expected_primary.trim().is_empty() && !joined.contains(expected_primary.trim())
                {
                    return Err((AuditIssue::Identity, "missing active persona primary form of address".to_string()));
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
                    return Err((AuditIssue::Identity, "missing bot identity form of address".to_string()));
                }
            } else if delivery.self_identity_line.is_some() && !joined.contains("【你的身份】") {
                return Err((AuditIssue::Identity, "missing bot identity form of address".to_string()));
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
                    return Err((AuditIssue::Identity, "missing active persona wake names".to_string()));
                }
            }
        }
    }

    if delivery.missing_wake_plan() {
        return Ok(false);
    }

    if let Some(owner) = crate::config::owner_id(&delivery_cfg)
        .filter(|id| id.matches_conversation(&request.conversation))
    {
        let read = |error| (AuditIssue::Read, error);
        if !crate::memory::db_exists_for_runtime(context).map_err(read)? {
            return Ok(false);
        }
        let deadline = std::time::Instant::now() + crate::briefing::WAKE_RECALL_BUDGET;
        let credentials = store::verbatim::Credentials::load_within(context, deadline, None).map_err(read)?;
        let owner_card_lines =
            memory_store.read_for_delivery(context, &delivery_cfg, deadline, |store| {
                let reader = store.for_reader(&request.conversation);
                let card =
                    reader.visible_card_for_person(owner.as_str(), Some(&request.conversation))?;
                Ok(card
                    .map(|card| {
                        crate::prompt::visible_card_lines(
                            &card.version.summary,
                            &delivery_cfg,
                            |text| credentials.mask_for_view(text, &delivery_cfg),
                        )
                    })
                    .unwrap_or_default())
            }).map_err(read)?;
        if !owner_card_lines.is_empty() {
            if !joined.contains("【对管理员的印象】") {
                return Err((AuditIssue::OwnerCard, "missing owner active impression card marker".to_string()));
            }
            for line in owner_card_lines {
                let expected = format!("- {}", transform(&line));
                if !joined.contains(&expected) {
                    return Err((AuditIssue::OwnerCard, "missing owner active impression card summary".to_string()));
                }
            }
            return Ok(true);
        }
    }

    Ok(false)
}

#[cfg(test)]
std::thread_local! {
    static AFTER_ATTEMPT_RESERVED: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
    pub(crate) static BEFORE_FINAL_CAPACITY: std::cell::Cell<Option<Box<dyn FnOnce(std::time::Instant)>>> = const { std::cell::Cell::new(None) };
    pub(crate) static AFTER_MEDIA_CAPTURE: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
    static BEFORE_MODEL_RECEIPT: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
    static BEFORE_MODEL_SUBMISSION: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
}

/// Streaming turn adapter for `routes::ChainExecutor`.
struct TurnStep<'turn> {
    wake: Option<&'turn mut visuals::Wake>,
    context: &'turn RuntimeContext,
    client: &'turn Client,
    store: &'turn Arc<store::Store>,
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
    effective_recalled: &'turn mut Vec<i64>,
    effective_incarnation: &'turn mut Option<String>,
    effective_full_prompt: &'turn mut Option<RenderedProjection>,
    effective_sections: &'turn mut Option<PendingSections>,
    has_briefing_or_recall: bool,
    briefing_confirmed: bool,
}

/// A reminder, or a full briefing that itself failed the identity audit, has
/// no prepared alternative. Refresh its protected sections without selecting
/// memories again. The submission pass still verifies the original IDs.
async fn refresh_full_briefing(
    context: &RuntimeContext,
    cfg: &Value,
    request: &TurnRequest,
    delivery: &TurnDelivery,
    memory_store: &TurnMemoryStore,
    mut record: Value,
    sections: Option<&PendingSections>,
) -> Result<(ChatMessage, Value, Vec<(String, String)>, RelationshipReads), String> {
    let speakers = sections.map(|s| s.speakers.clone());
    let ctx = context.clone();
    let cfg = cfg.clone();
    let key = request.conversation.clone();
    let sid = request.generation.clone();
    let turn = request.id.clone();
    let reason = delivery.wake_reason.clone();
    let prompt = request.prompt.clone();
    let identity = delivery.self_identity_line.clone();
    let store = memory_store.clone();
    let material = match &delivery.prompt {
        Some(PromptSource::Rendered {
            material_span: Some((start, end)),
            ..
        }) => prompt.get(*start..*end).unwrap_or_default().to_owned(),
        _ => String::new(),
    };
    let (wake, record) = tokio::task::spawn_blocking(move || {
        let mut wake = crate::briefing::reassemble_full_for_audit(
            &ctx,
            &cfg,
            &key,
            &sid,
            &sid,
            &turn,
            reason
                .as_deref()
                .filter(|r| *r != "wakeReminder")
                .unwrap_or("atMention"),
            identity.as_deref().unwrap_or(&prompt),
            &mut record,
            Some(&store),
            &material,
            speakers.as_deref(),
        )
        .map_err(crate::briefing::BriefingError::into_message)?;
        if reason.as_deref() == Some("wakeReminder") {
            for line in prompt.lines().filter(|line| line.starts_with("【提醒】")) {
                wake.text.push_str("\n\n");
                wake.text.push_str(line);
            }
        }
        Ok::<_, String>((wake, record))
    })
    .await
    .map_err(|_| "compaction audit briefing worker stopped")??;
    let mut tokens = crate::activity::known_session_tokens(context);
    tokens.push(request.generation.clone());
    let mut projection =
        RenderedProjection::tracked(wake.text, wake.instruction_spans, wake.material_span);
    projection.relationships = wake.relationships;
    let projection = projection
        .transformed(|text| crate::activity::mask_session_tokens(text, &tokens))
        .and_then(|full| full.transformed(|text| request.route.redact(text)))
        .ok_or(crate::briefing::WAKE_BRIEFING_CHANGED)?;
    let mut fit = wake.material_fit;
    if let Some(prior) = delivery.material_fit {
        fit.tokens = fit.tokens.min(prior.tokens);
        fit.items = fit.items.min(prior.items);
    }
    let user = projected_user_message(
        user_message(&projection.text, &request.media),
        &PromptSource::Rendered {
            snapshot: wake.has_snapshot,
            briefing: true,
            history_slot: Some(wake.history_slot),
            material_span: projection.material.span(),
            material_tracked: true,
            instruction_spans: projection.instruction_spans,
        },
        Some(fit),
        &projection.relationships,
    );
    Ok((user, record, wake.impression_speakers, wake.relationship_reads))
}

impl<'turn> routes::RouteStep for TurnStep<'turn> {
    type Output = TurnStepOutput;

    fn step<'a>(
        &'a mut self,
        mut ctx: routes::StepContext<'a>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = routes::StepResult<Self::Output>> + Send + 'a>,
    > {
        Box::pin(async move {
            let abort = |failure: Failure| routes::StepResult::Abort {
                abort: failure.into_abort(),
                response_usage: None,
            };
            if let Err(failure) = check_bound(self.request, self.cancelled, self.deadline) {
                return abort(failure);
            }
            self.progress
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .model = ctx.route.model.clone();
            self.request
                .tools
                .set_active_route(&ctx.route.id, &ctx.route.model);
            // #160: the menu is narrowed by the current authority and tool switches before every
            // request, a retry included; revoked authority ends the turn here, as in `check_bound`.
            let mut offered = match self.request.tools.model_tools() {
                Ok(offered) => offered,
                Err(tools::CheckError::Revoked(_)) => return abort(Failure::Cancelled),
                Err(tools::CheckError::Unavailable(reason)) => {
                    return abort(Failure::Failed(reason))
                }
            };
            // #6: the request fits its route's history budget by leaving out the oldest whole rounds;
            // #175: an oversized tool result reaches the model as a preview; #160: a replayed call to a
            // tool this request does not offer reaches it as text (`budget::fit`).
            let cfg = match self.context.load_config() {
                Ok(cfg) => cfg,
                Err(reason) => return abort(Failure::Failed(reason.into())),
            };
            let authority_menu = offered.clone();
            let permission = search::current(
                self.context,
                &cfg,
                self.request,
                self.delivery,
                &ctx.route.spec,
            )
            .and_then(|permission| {
                if permission != routes::Search::Off
                    && ctx.attempt_index > 0
                    && self.store.hosted_search_observed(&self.request.id)?
                {
                    return Ok(routes::Search::Off);
                }
                Ok(permission)
            });
            let search = match permission {
                Ok(permission) => search::menu(&mut offered, permission),
                Err(reason) => return abort(Failure::Failed(reason)),
            };
            let live = match ctx.route.current(&cfg) {
                Ok(live) => live,
                Err(reason) => return abort(Failure::Failed(reason)),
            };
            if ctx.repeats > 0 && ctx.route.spec.retry_429 && !live.retry_429 {
                return abort(Failure::Cancelled);
            }
            let max_tokens = ctx.max_tokens.min(live.max_output_tokens);
            let current_limits = Limits::from_config(&cfg);
            let limits = Limits {
                image_input: self.request.limits.image_input && current_limits.image_input,
                tool_result_chars: self
                    .request
                    .limits
                    .tool_result_chars
                    .min(current_limits.tool_result_chars),
                ..self.request.limits
            };
            let destination = budget::Destination {
                route: &ctx.route.spec,
                tools: &offered,
                limits,
                output: max_tokens,
                capacity: ctx.route.input_capacity(&cfg, &live, max_tokens),
                pressure: ctx
                    .route
                    .pressure
                    .min(budget::limit(&cfg, &ctx.route.spec.id)),
                rejected: ctx.rejected,
            };
            let current = self.rounds.last().map_or_else(
                || {
                    usize::from(
                        self.messages
                            .first()
                            .is_some_and(|message| message.role == ChatRole::System),
                    )
                },
                |last| last.end,
            );
            let stage_full = |user: &ChatMessage, record: &mut Value| -> Result<(), String> {
                // A tool step may have already confirmed this turn's original
                // projection. A later route must not replace that confirmation.
                if self.briefing_confirmed {
                    return Ok(());
                }
                let text = user
                    .content
                    .first_text()
                    .ok_or("reassembled briefing lacks a body")?;
                record["pending"]["full"] = serde_json::json!(true);
                self.store
                    .commit_reassembled_wake_briefing(&self.request.id, record, text, user)
            };
            let fit = |messages: &[ChatMessage]| -> Result<_, String> {
                let (filtered, view, start) = filter_model_messages_with_snapshot(
                    self.context,
                    &self.request.conversation,
                    limits.tool_result_chars,
                    Some((current, Some(&self.request.id))),
                    messages.to_vec(),
                )?;
                let fitted = destination.draft(filtered, self.rounds, |delivered| {
                    finalize_model_messages_with_expected(self.context, delivered, Some(&view))
                })?;
                Ok((fitted, view, start))
            };
            let fit_and_finalize = |messages: &mut [ChatMessage],
                                    full_prompt: &mut Option<RenderedProjection>|
             -> Result<_, String> {
                let (mut fitted, mut view, mut start) = fit(messages)?;
                if let Some(full) = full_prompt
                    .take_if(|_| self.checkpoint_clipped || fitted.kept.len() != messages.len())
                {
                    // A clipped base selects this wake's full projection once.
                    // Replays and retries must use the same body and ownership.
                    let user = self.delivery.full_user(self.request, &full);
                    if let Some(mut record) = self.delivery.briefing.clone() {
                        stage_full(&user, &mut record)?;
                    }
                    messages[current] = user;
                    (fitted, view, start) = fit(messages)?;
                }
                Ok((fitted, view, start))
            };
            // A newly active session token can mask an entire source after
            // fitting. Remember this view across acquisition and reservation.
            let mut visual_tokens = self.wake.as_ref().map(|_| crate::activity::known_session_tokens(self.context));
            let (mut fitted, mut projection_view, mut material_start) =
                match fit_and_finalize(self.messages, self.effective_full_prompt) {
                    Ok(fitted) => fitted,
                    Err(reason) => return abort(Failure::Failed(reason)),
                };
            let mut verified_owner_rebuild = false;
            if self.request.tools.admitted_mode() == Some(crate::config::Mode::Mimic)
                && crate::persona::applies(self.context)
            {
                let compacted = self.checkpoint_clipped
                    || match self.store.has_compaction_checkpoint(
                        &self.request.conversation,
                        &self.request.generation,
                    ) {
                        Ok(has) => has,
                        Err(reason) => return abort(Failure::Failed(reason)),
                    };
                if compacted {
                    let effective_memory_store = self
                        .delivery
                        .memory_store
                        .as_ref()
                        .unwrap_or(self.memory_store);
                    if let Err((issue, miss_detail)) = audit_request_identity(
                        self.context,
                        &cfg,
                        self.request,
                        self.delivery,
                        effective_memory_store,
                        &fitted.chat.messages,
                    ) {
                        if self.delivery.missing_wake_plan() {
                            if issue.unavailable(None)
                                && crate::faithfulness::relationship_missing(
                                    self.context, &self.request.conversation, &self.request.id,
                                ) == Some(RelationshipMiss::MissingPlan)
                            {
                                crate::faithfulness::note_relationship(
                                    self.context, &self.request.conversation, &self.request.id,
                                    RelationshipMiss::MissingPlanAbort,
                                );
                            }
                            // Rebuilding would introduce unverified relationship text and
                            // a new receipt in a generation admission could not establish.
                            return abort(Failure::Failed(miss_detail));
                        }
                        let mut record = match &self.delivery.briefing {
                            Some(record) => record.clone(),
                            None => match self
                                .store
                                .wake_briefing(&self.request.conversation, &self.request.generation)
                            {
                                Ok(record) => record,
                                Err(reason) => return abort(Failure::Failed(reason)),
                            },
                        };
                        let generation = record["generation"].as_u64().unwrap_or(0);
                        crate::briefing::alert_compaction_miss(
                            self.context,
                            &cfg,
                            &self.request.conversation,
                            &self.request.generation,
                            &self.request.generation,
                            generation,
                            &miss_detail,
                        );
                        // A missing base is a gap within this generation. The delta
                        // and its full view already share the same admitted selection.
                        let reused = self.effective_full_prompt.is_some();
                        let (rebuilt_user, speakers, reads) =
                            if let Some(full) = self.effective_full_prompt.take() {
                                (
                                    self.delivery.full_user(self.request, &full),
                                    self.delivery.impression_speakers.clone(),
                                    self.delivery.relationship_reads,
                                )
                            } else {
                                let (user, fresh, speakers, reads) = match refresh_full_briefing(
                                    self.context,
                                    &cfg,
                                    self.request,
                                    self.delivery,
                                    effective_memory_store,
                                    record,
                                    self.effective_sections.as_ref(),
                                )
                                .await
                                {
                                    Ok(pair) => pair,
                                    Err(reason) => return abort(Failure::Failed(reason)),
                                };
                                record = fresh;
                                if record["generation"] != generation
                                    || record["pending"]["memoryIncarnation"].as_str()
                                        != self.effective_incarnation.as_deref()
                                {
                                    self.effective_recalled.clear();
                                    *self.effective_incarnation = None;
                                }
                                (user, speakers, reads)
                            };
                        // Earlier rounds were admitted against the old revisions.
                        // Replacing only the current user cannot retract their text.
                        if let Some(previous) = self.effective_sections.as_ref() {
                            let next = &record["pending"]["sections"];
                            let check = previous.rebuilt(next, reads);
                            if check != SectionCheck::Current {
                                if check == SectionCheck::Unavailable {
                                    crate::faithfulness::note_relationship(
                                        self.context, &self.request.conversation, &self.request.id,
                                        RelationshipMiss::Audit,
                                    );
                                }
                                return abort(Failure::Failed(
                                    crate::briefing::WAKE_BRIEFING_CHANGED.into(),
                                ));
                            }
                        }
                        if let Err(reason) = stage_full(&rebuilt_user, &mut record) {
                            return abort(Failure::Failed(reason));
                        }
                        *self.effective_sections =
                            record
                                .pointer("/pending/sections")
                                .map(|hashes| PendingSections {
                                    hashes: hashes.clone(),
                                    speakers,
                                    reads,
                                });
                        self.messages[current] = rebuilt_user;
                        (fitted, projection_view, material_start) =
                            match fit_and_finalize(self.messages, self.effective_full_prompt) {
                                Ok(fitted) => fitted,
                                Err(reason) => return abort(Failure::Failed(reason)),
                            };
                        match audit_request_identity(
                            self.context,
                            &cfg,
                            self.request,
                            self.delivery,
                            effective_memory_store,
                            &fitted.chat.messages,
                        ) {
                            Ok(verified_owner) => {
                                verified_owner_rebuild = verified_owner && !reused
                                    && !reads.affects("impressions") && !reads.shared_history_error
                                    && record.pointer("/pending/sections/impressions").is_some();
                            }
                            Err((issue, still_missing)) => {
                                if issue.unavailable(Some(reads)) {
                                    crate::faithfulness::note_relationship(
                                        self.context, &self.request.conversation, &self.request.id,
                                        RelationshipMiss::Audit,
                                    );
                                }
                                return abort(Failure::Failed(format!(
                                    "post-compaction identity missing after re-briefing: {still_missing}"
                                )));
                            }
                        }
                    }
                }
            }
            // Finish potentially blocking start bookkeeping before opening the
            // scoped delivery reader. No writer wait can follow that snapshot.
            if let Err(failure) = check_bound(self.request, self.cancelled, self.deadline) {
                return abort(failure);
            }
            if let Err(reason) = self
                .delivery
                .check_deadline(self.context, &self.request.conversation)
            {
                return abort(Failure::Failed(reason));
            }
            // A reminder starts without a Briefing. An identity audit can
            // install one above. A delta still needs replay until a refit
            // consumes its full projection, including after preparation.
            let unbriefed_wake = self.wake.is_some()
                && self.effective_sections.is_none()
                && !matches!(self.delivery.prompt, Some(PromptSource::Rendered { briefing: true, .. }));
            let preserve_base = |full: &Option<RenderedProjection>| unbriefed_wake || full.is_some();
            // Prepare once on the actual masked and previewed delivery, after
            // every handler in the group settled. Never hold a store across I/O.
            if let Some(wake) = self.wake.as_deref_mut() {
                wake.check(&cfg);
                wake.check(&projection_view);
                let primary = limits.image_input && ctx.route_idx == 0
                    && ctx.route.matches_visual(&wake.batch.permission);
                let prepared = match wake.prepare(self.request, self.delivery, &fitted, self.context,
                    &projection_view, primary, self.deadline.into_std(), self.cancelled).await {
                    Ok(prepared) => prepared,
                    Err(failure) => return abort(failure),
                };
                if prepared {
                    if let Err(failure) = check_bound(self.request, self.cancelled, self.deadline) {
                        return abort(failure);
                    }
                    (fitted, projection_view, material_start) =
                        match fit_and_finalize(self.messages, self.effective_full_prompt) {
                            Ok(fitted) => fitted,
                            Err(reason) => return abort(Failure::Failed(reason)),
                        };
                    wake.trim(&fitted, &destination, &projection_view, preserve_base(self.effective_full_prompt));
                }
            }
            if ctx.attempt_index == 0 {
                if let Some(recorder) = &self.delivery.recorder {
                    if let Err(reason) = recorder.started() {
                        return abort(Failure::Failed(reason));
                    }
                }
            }
            #[cfg(test)]
            if let Some(change) = BEFORE_MODEL_SUBMISSION.take() {
                change();
            }
            let refit = |messages: &mut [ChatMessage],
                         full: &mut Option<RenderedProjection>|
             -> Result<_, String> {
                let (updated, view, start) = fit_and_finalize(messages, full)?;
                if view["socialV2"]["context"]["stripFromModelText"]
                    != projection_view["socialV2"]["context"]["stripFromModelText"]
                    || view["memory"] != projection_view["memory"]
                    || crate::config::owner_id(&view) != crate::config::owner_id(&projection_view)
                {
                    return Err("model view changed during Material projection".into());
                }
                Ok((updated, start))
            };
            let mut project = |fitted: &mut budget::Request,
                               start: &mut Option<usize>,
                               messages: &mut [ChatMessage],
                               recalled: &mut Vec<i64>,
                               incarnation: &mut Option<String>,
                               full: &mut Option<RenderedProjection>|
             -> Result<(bool, String), String> {
                let had_full = full.is_some();
                let (replay, tail) = messages.split_at_mut(current);
                let (changed, mut material) = revalidate_all_material(
                    self.context,
                    &projection_view,
                    self.request,
                    self.delivery
                        .memory_store
                        .as_ref()
                        .unwrap_or(self.memory_store),
                    &mut tail[0],
                    recalled,
                    incarnation,
                    full,
                    Some((replay, self.rounds, self.replay_rounds)),
                    self.effective_sections.as_ref(),
                )?;
                let mut updated = if changed {
                    Some(refit(messages, full)?)
                } else {
                    None
                };
                let (candidate, offset) = updated
                    .as_ref()
                    .map_or((&*fitted, *start), |(draft, offset)| (draft, *offset));
                // Quoted Material elsewhere in the request never confirms a receipt.
                if !recalled.is_empty()
                    && (material.is_empty()
                        || !candidate
                            .current_user_text
                            .as_deref()
                            .and_then(|text| text.get(offset?..))
                            .is_some_and(|owned| owned.starts_with(&material)))
                {
                    recalled.clear();
                    *incarnation = None;
                    material.clear();
                    replace_material_in_message(&mut messages[current], "");
                    if let Some(full) = full.as_mut() {
                        full.replace_material("");
                    }
                    updated = Some(refit(messages, full)?);
                }
                // Selecting a full projection can persist a new pending briefing.
                // Recheck after that write even when filtering produced identical bytes.
                let mut reserve_again = had_full && full.is_none();
                if let Some((draft, offset)) = updated {
                    reserve_again |= fitted.size != draft.size || fitted.payload != draft.payload;
                    *fitted = draft;
                    *start = offset;
                }
                Ok((reserve_again, material))
            };
            // Automatic originals are removable independently. Legacy image
            // parts already present in the fitted baseline keep their guard.
            let wake = self.wake.as_deref();
            let automatic = self.delivery.visuals.as_deref().or_else(|| wake.map(|w| &w.batch));
            let automatic_only = automatic.is_some() && fitted.chat.messages.iter().all(|message| {
                !message.content.iter().any(|part| matches!(part, ContentPart::Binary(data) if data.is_image()))
            });
            let current_capacity =
                |fresh: &Value, deadline: Option<std::time::Instant>| -> Result<u64, Failure> {
                    let live = ctx.route.current(fresh)?;
                    let now = Limits::from_config(fresh);
                    if max_tokens > live.max_output_tokens {
                        return Err(Failure::Failed(budget::overflow()));
                    }
                    if (ctx.repeats > 0 && ctx.route.spec.retry_429 && !live.retry_429)
                        || (limits.image_input && !now.image_input && !automatic_only)
                        || limits.tool_result_chars > now.tool_result_chars
                    {
                        return Err(Failure::Cancelled);
                    }
                    if self.context.shadow.is_none() {
                        ctx.route
                            .validate_binding_with_deadline(self.context, deadline)?;
                        if search != routes::Search::Off
                            && search::current_with_deadline(
                                self.context,
                                fresh,
                                self.request,
                                self.delivery,
                                &ctx.route.spec,
                                deadline,
                            )? != search
                        {
                            return Err(Failure::Failed(
                                "search permission changed before submission".into(),
                            ));
                        }
                    }
                    Ok(ctx.route.input_capacity(fresh, &live, max_tokens))
                };
            let mut can_refit = true;
            let readable = |view: &Value| {
                if let Some(wake) = wake {
                    wake.check(view);
                }
                Limits::from_config(view).image_input
            };
            let mut visuals = automatic;
            let mut offer_visuals = automatic.is_some() || self.delivery.withheld_visual;
            let (attempt, prefix, submitted_material, capture, visual_wire) = loop {
                if let Err(failure) = check_time(self.cancelled, self.deadline) {
                    return abort(failure);
                }
                let pending = match self.context.load_config() {
                    Ok(cfg) => cfg,
                    Err(reason) => return abort(Failure::Failed(reason.into())),
                };
                let capacity = match current_capacity(&pending, None) {
                    Ok(current) => current,
                    Err(failure) => return abort(failure),
                };
                if can_refit && destination.check(fitted.size, capacity).is_err() {
                    // A draft can exceed the limit because it still contains stale
                    // optional Material. Verify it before ruling out the required body.
                    if let Err(reason) = project(
                        &mut fitted,
                        &mut material_start,
                        self.messages,
                        self.effective_recalled,
                        self.effective_incarnation,
                        self.effective_full_prompt,
                    ) {
                        return abort(Failure::Failed(reason));
                    }
                }
                if let Err(reason) = destination.check(fitted.size, capacity) {
                    return abort(Failure::Failed(reason));
                }
                visuals = visuals.filter(|batch| {
                    let allowed = limits.image_input && ctx.route_idx == 0
                        && batch.permission.conversation == self.request.conversation
                        && ctx.route.matches_visual(&batch.permission)
                        && readable(&cfg) && readable(&projection_view) && readable(&pending);
                    batch.current(self.context, self.deadline.into_std(), allowed, crate::settings::VisualRead::Immediate)
                });
                let wire = if offer_visuals {
                    visuals::fit(
                        &fitted, &destination, capacity, visuals, &projection_view,
                        wake, preserve_base(self.effective_full_prompt),
                    )
                } else {
                    None
                };
                let scope = wake.map(visuals::Wake::scope);
                let outgoing = wire.as_ref().map_or(&fitted.payload, |w| &w.payload);
                let size = wire.as_ref().map_or(fitted.size, |w| w.size);
                let prefix = ctx.route.prefix(outgoing);
                let attempt = match self.store.next_attempt(
                    self.request,
                    ctx.route_idx,
                    size,
                    &prefix,
                    search,
                ) {
                    Ok(attempt) => attempt,
                    Err(reason) => return abort(Failure::Failed(reason)),
                };
                #[cfg(test)]
                if let Some(change) = AFTER_ATTEMPT_RESERVED.take() {
                    change();
                }
                let withdraw = |failure| match self.store.not_submitted(&self.request.id, &attempt)
                {
                    Ok(()) => abort(failure),
                    Err(error) => abort(Failure::Failed(error)),
                };
                if let Err(failure) = check_time(self.cancelled, self.deadline) {
                    return withdraw(failure);
                }
                // Snapshotting can block. Revalidate material and policy after
                // it, and discard the candidate on any refit or withdrawal.
                let capture = if automatic.is_some() {
                    None
                } else {
                    crate::upstream_capture::snapshot(self.context, || {
                        ctx.capture_request(&fitted.chat, max_tokens)
                    })
                };
                #[cfg(test)]
                if let Some(change) = AFTER_MEDIA_CAPTURE.take() {
                    change();
                }
                let policy_failure = |error| match error {
                    tools::CheckError::Revoked(_) => Failure::Cancelled,
                    tools::CheckError::Unavailable(reason) => Failure::Failed(reason),
                };
                let validation = project(
                    &mut fitted,
                    &mut material_start,
                    self.messages,
                    self.effective_recalled,
                    self.effective_incarnation,
                    self.effective_full_prompt,
                )
                .map_err(Failure::Failed)
                .and_then(|projected| {
                    let view_deadline = self
                        .deadline
                        .into_std()
                        .min(std::time::Instant::now() + crate::briefing::WAKE_RECALL_BUDGET);
                    let fresh = self.request.tools.submission_view(
                        self.context,
                        &authority_menu,
                        view_deadline,
                    ).map_err(policy_failure)?;
                    #[cfg(test)]
                    if let Some(change) = BEFORE_FINAL_CAPACITY.take() {
                        change(view_deadline);
                    }
                    let capacity = current_capacity(&fresh, Some(view_deadline))?;
                    destination.check(fitted.size, capacity)?;
                    if fresh["socialV2"]["context"]["stripFromModelText"]
                        != projection_view["socialV2"]["context"]["stripFromModelText"]
                        || fresh["memory"] != projection_view["memory"]
                        || crate::config::owner_id(&fresh) != crate::config::owner_id(&projection_view)
                    {
                        return Err(Failure::Failed("model view changed before submission".into()));
                    }
                    // A text-only fit or capacity loss cannot hide a withdrawal.
                    let revoked = visuals.is_some_and(|batch| {
                        !batch.current(self.context, view_deadline, readable(&fresh), crate::settings::VisualRead::Immediate)
                    });
                    let withdrawn = wire.is_some() && (revoked || destination.check(size, capacity).is_err());
                    let mut projected = projected;
                    if let Some(previous) = visual_tokens.as_mut() {
                        let current = crate::activity::known_session_tokens(self.context);
                        if current != *previous {
                            *previous = current;
                            let (updated, start) = refit(self.messages, self.effective_full_prompt)
                                .map_err(Failure::Failed)?;
                            projected.0 |= fitted.size != updated.size || fitted.payload != updated.payload;
                            fitted = updated;
                            material_start = start;
                        }
                    }
                    Ok((projected, fresh, withdrawn))
                });

                // Any synchronous policy read can cross a turn boundary. Preserve
                // an explicit revocation, then check the hard and live clocks
                // even when validation failed. Only a confirmed cap overrides
                // the original policy error.
                if matches!(validation, Err(Failure::Cancelled)) {
                    return withdraw(Failure::Cancelled);
                }
                if let Err(failure) = check_time(self.cancelled, self.deadline) {
                    return withdraw(failure);
                }
                let live_cap = self.delivery.check_deadline(
                    &self.context.without_read_retries(),
                    &self.request.conversation,
                );
                if let Err(failure) = check_time(self.cancelled, self.deadline) {
                    return withdraw(failure);
                }
                let ((reserve_again, submitted_material), fresh, withdrawn) = match (validation, live_cap) {
                    (_, Err(reason)) if reason == DEADLINE_EXCEEDED => {
                        return withdraw(Failure::Failed(reason));
                    }
                    (Err(failure), _) => return withdraw(failure),
                    (Ok(_), Err(reason)) => return withdraw(Failure::Failed(reason)),
                    (Ok(projected), Ok(())) => projected,
                };
                if withdrawn {
                    if let Err(reason) = self.store.not_submitted(&self.request.id, &attempt) {
                        return abort(Failure::Failed(reason));
                    }
                    // At most one optional notice attempt follows withdrawal.
                    // A notice that loses capacity falls back to pure text.
                    offer_visuals = visuals.take().is_some();
                    continue;
                }
                if wire.is_some() && scope != wake.map(visuals::Wake::scope) {
                    // Per-read permissions only narrow. Refit the surviving
                    // sources without charging a retry or replaying handlers.
                    if let Err(reason) = self.store.not_submitted(&self.request.id, &attempt) {
                        return abort(Failure::Failed(reason));
                    }
                    continue;
                }
                if reserve_again {
                    if !can_refit {
                        return withdraw(Failure::Failed(
                            crate::briefing::WAKE_BRIEFING_CHANGED.into(),
                        ));
                    }
                    if let Err(reason) = self.store.not_submitted(&self.request.id, &attempt) {
                        return abort(Failure::Failed(reason));
                    }
                    can_refit = false;
                    continue;
                }
                if !self.request.media.is_empty() || wire.is_some() {
                    let current = self.request.tools.check_dispatch_authority(self.context, &fresh)
                        .map_err(policy_failure)
                        .and_then(|_| check_time(self.cancelled, self.deadline));
                    if let Err(failure) = current {
                        return withdraw(failure);
                    }
                }
                break (attempt, prefix, submitted_material, capture, wire);
            };
            let budget::Request {
                kept,
                chat,
                payload,
                size,
                ..
            } = fitted;
            let (payload, size, selected, _wire_space) = visual_wire
                .map(|wire| (wire.payload, wire.size, wire.selected, Some(wire.space)))
                .unwrap_or((payload, size, Vec::new(), None));
            let request_bytes = size.bytes;
            if let Some(snapshot) = capture {
                snapshot.offer(self.context, crate::upstream_capture::Route::Harness);
            }
            if let Some(batch) = visuals {
                batch.note_submission(&selected);
            }
            // Only a freshly reconstructed, authorized owner projection can
            // repair this turn, and never after an earlier route saw a request.
            if verified_owner_rebuild && self.context.scenario.is_some()
                && crate::faithfulness::relationship_missing(
                    self.context, &self.request.conversation, &self.request.id,
                ) == Some(RelationshipMiss::Assembly)
            {
                let first = self.progress.lock().unwrap_or_else(|p| p.into_inner())
                    .first_dispatch.is_none();
                if first {
                    crate::faithfulness::relationship_recovered(
                        self.context, &self.request.conversation, &self.request.id,
                    );
                }
            }
            ctx.submit(attempt.clone(), prefix);
            self.progress
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .first_dispatch
                .get_or_insert_with(std::time::Instant::now);
            // Frames use only this short in-memory guard. Release it before recording
            // an observation or taking any other lock, and never hold it across await.
            let frames = Arc::new(std::sync::Mutex::new(frames::Frames::new(search)));
            let (outcome, arrival) = {
                let dispatch = async {
                    let answer = if let Some(shadow) = &self.context.shadow {
                        shadow.submitted_material(
                            crate::briefing::estimate_tokens(&submitted_material),
                            self.effective_recalled,
                        );
                        shadow.model_request(&chat.messages, &offered);
                        Ok((
                            StreamEnd {
                                captured_content: Some(ChatMessage::assistant("[SILENT]").content),
                                captured_stop_reason: Some(StopReason::Completed("stop".into())),
                                ..Default::default()
                            },
                            None,
                            false,
                        ))
                    } else {
                        let store = self.store.clone();
                        let turn = self.request.id.clone();
                        let observed_attempt = attempt.clone();
                        let credentials = ctx.credentials.to_vec();
                        model_step(
                            self.client,
                            ctx.route,
                            ctx.credentials,
                            payload,
                            self.cancelled,
                            &frames,
                            move |action| {
                                store.record_search(
                                    &turn,
                                    &observed_attempt,
                                    "search_observed",
                                    action,
                                    &credentials,
                                )
                            },
                        )
                        .await
                    };
                    // Capture the live observation cap at receipt, before any
                    // accounting writes can consume the remaining time.
                    let arrival = if answer.is_ok() {
                        self.delivery
                            .check_deadline(self.context, &self.request.conversation)
                    } else {
                        Ok(())
                    };
                    (answer, arrival)
                };
                tokio::pin!(dispatch);
                // Poll the client before persisting submitted IDs. A cancellation
                // while waiting for response headers must not erase the handoff.
                let immediate = dispatch.as_mut().now_or_never();
                if self.has_briefing_or_recall {
                    if let Err(reason) = self.store.record_wake_briefing_submitted(
                        &self.request.id,
                        &attempt,
                        self.effective_recalled,
                        self.effective_incarnation.as_deref(),
                    ) {
                        let response_usage = match immediate.as_ref().map(|(result, _)| result) {
                            Some(Ok((end, ..))) => Some(end.captured_usage.clone()),
                            Some(Err(ModelFailure::Stopped { end, .. })) => {
                                Some(end.captured_usage.clone())
                            }
                            Some(Err(ModelFailure::Cancelled(usage))) => Some(usage.clone()),
                            _ => frames
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .usage
                                .clone()
                                .map(Some),
                        };
                        return routes::StepResult::Abort {
                            abort: routes::StepAbort::Failed(reason),
                            response_usage,
                        };
                    }
                }
                match immediate {
                    Some(outcome) => outcome,
                    None => dispatch.await,
                }
            };
            let observed = frames
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .usage
                .clone();
            if self.context.shadow.is_none() {
                let mut report = {
                    let facts = frames.lock().unwrap_or_else(|p| p.into_inner());
                    if facts.search.prevent_replay(outcome.as_ref().err()) {
                        ctx.prevent_replay();
                    }
                    facts.search.report(outcome.as_ref().err())
                };
                if search == routes::Search::Managed
                    && outcome.as_ref().is_ok_and(|(end, _, _)| {
                        end.captured_content.as_ref().is_some_and(|content| {
                            content
                                .tool_calls()
                                .iter()
                                .any(|call| call.fn_name == "web_search")
                        })
                    })
                {
                    report["status"] = Value::from("requested");
                }
                if let Err(reason) = self.store.record_search(
                    &self.request.id,
                    &attempt,
                    "search",
                    report,
                    ctx.credentials,
                ) {
                    // Failure to persist the search receipt does not undo the submission
                    // or erase counters already observed on the provider response.
                    let response_usage = match &outcome {
                        Ok((end, ..)) => Some(end.captured_usage.clone()),
                        Err(ModelFailure::Stopped { end, .. }) => Some(end.captured_usage.clone()),
                        Err(ModelFailure::Cancelled(usage)) => Some(usage.clone()),
                        Err(_) => observed.clone().map(Some),
                    };
                    return routes::StepResult::Abort {
                        abort: routes::StepAbort::Failed(reason),
                        response_usage,
                    };
                }
            }
            let (outcome_kind, usage, late) = match &outcome {
                Ok((end, _, late)) => ("received", end.captured_usage.as_ref(), *late),
                Err(ModelFailure::InputLength(_)) => ("input-length", None, false),
                Err(ModelFailure::RateLimited { .. }) => ("quota", observed.as_ref(), false),
                Err(ModelFailure::Cancelled(usage)) => ("cancelled", usage.as_ref(), false),
                Err(ModelFailure::Stopped { reason, end, .. }) => (
                    crate::model_failure::Failure::classify("", reason).class,
                    end.captured_usage.as_ref(),
                    false,
                ),
                Err(ModelFailure::Terminal { reason, .. }) => {
                    let class = crate::model_failure::Failure::classify("", reason).class;
                    (
                        if matches!(class, "network" | "timeout") {
                            "unconfirmed"
                        } else {
                            class
                        },
                        observed.as_ref(),
                        false,
                    )
                }
                Err(ModelFailure::Dropped(_)) => ("unconfirmed", observed.as_ref(), false),
            };
            #[cfg(test)]
            if let Some(change) = BEFORE_MODEL_RECEIPT.take() {
                change();
            }
            if let Err(reason) =
                self.store
                    .model_receipt(&self.request.id, &attempt, outcome_kind, usage, late)
            {
                return routes::StepResult::Abort {
                    abort: routes::StepAbort::Failed(reason),
                    response_usage: usage.cloned().map(Some),
                };
            }
            let (end, quota_signal, late_usage) = match outcome {
                Ok(result) => result,
                Err(ModelFailure::InputLength(quota_signal)) => {
                    return routes::StepResult::Missed {
                        miss: routes::Miss::InputLength(size),
                        summary: budget::length_rejected(),
                        response_usage: None,
                        request_bytes,
                        message_refs: Vec::new(),
                        observe_health: false,
                        quota_signal,
                    };
                }
                Err(ModelFailure::Cancelled(usage)) => {
                    return routes::StepResult::Abort {
                        abort: routes::StepAbort::Cancelled,
                        response_usage: Some(usage),
                    };
                }
                Err(ModelFailure::Stopped {
                    reason,
                    end,
                    quota_signal,
                }) => {
                    let response_usage = Some(end.captured_usage.clone());
                    let class = crate::model_failure::Failure::classify("", &reason).class;
                    return missed_step(
                        class,
                        reason,
                        &kept,
                        response_usage,
                        request_bytes,
                        quota_signal,
                    );
                }
                Err(ModelFailure::Dropped(reason)) => {
                    return routes::StepResult::Missed {
                        miss: routes::Miss::Dropped,
                        summary: reason,
                        response_usage: observed.map(Some),
                        request_bytes,
                        message_refs: Vec::new(),
                        observe_health: true,
                        quota_signal: None,
                    };
                }
                Err(ModelFailure::RateLimited {
                    reason,
                    wait,
                    quota_signal,
                    ..
                }) => {
                    return routes::StepResult::Missed {
                        miss: routes::Miss::RateLimited { wait },
                        summary: reason,
                        response_usage: observed.map(Some),
                        request_bytes,
                        message_refs: Vec::new(),
                        observe_health: true,
                        quota_signal,
                    };
                }
                Err(ModelFailure::Terminal {
                    reason,
                    quota_signal,
                }) => {
                    let class = crate::model_failure::Failure::classify("", &reason).class;
                    return missed_step(
                        class,
                        reason,
                        &kept,
                        observed.map(Some),
                        request_bytes,
                        quota_signal,
                    );
                }
            };
            let response_usage = Some(end.captured_usage.clone());
            if let Err(reason) = arrival {
                return routes::StepResult::Abort {
                    abort: routes::StepAbort::Failed(reason),
                    response_usage,
                };
            }
            // A received terminal answer survives time spent settling its receipt.
            // New tools and subsequent requests still check the original deadline.
            if let Err(failure) = check_authority(self.request, self.cancelled) {
                return routes::StepResult::Abort {
                    abort: failure.into_abort(),
                    response_usage,
                };
            }
            let masked_search = search::credential_redacted_calls(&end, ctx.credentials);
            let mut raw = match serde_json::to_value(end) {
                Ok(raw) => raw,
                Err(_) => {
                    return routes::StepResult::Abort {
                        abort: routes::StepAbort::Failed(
                            "harness model response could not be recorded".into(),
                        ),
                        response_usage,
                    };
                }
            };
            // Check every field before recording any assistant output or dispatching
            // even a harmless sibling. A retry can still echo an earlier submission.
            if let Some(batch) = automatic {
                if visual_echo::refuses(&raw, batch.submitted(), wake.map(|w| &w.retired)) {
                    return routes::StepResult::Abort {
                        abort: routes::StepAbort::Failed(
                            crate::model_failure::Failure::new("refusal", "ATTACHMENT_ECHO").summary(),
                        ),
                        response_usage,
                    };
                }
            }
            raw["usage_late"] = Value::Bool(late_usage);
            redact(&mut raw, ctx.credentials);
            let end: StreamEnd = match serde_json::from_value(raw.clone()) {
                Ok(end) => end,
                Err(_) => {
                    return routes::StepResult::Abort {
                        abort: routes::StepAbort::Failed(
                            "harness model response could not be recorded".into(),
                        ),
                        response_usage,
                    };
                }
            };
            let content = end.captured_content.unwrap_or_default();
            let mut calls: Vec<_> = content.tool_calls().into_iter().cloned().collect();
            search::refuse_redacted_calls(&mut calls, &masked_search);
            if search != routes::Search::Managed && calls.iter().any(|c| c.fn_name == "web_search")
            {
                return routes::StepResult::Abort {
                    abort: routes::StepAbort::Failed("search function was not offered".into()),
                    response_usage,
                };
            }
            let text = content.joined_texts().unwrap_or_default();
            if calls.is_empty() {
                if let Some(failure) = crate::model_failure::plain_output_failure(&text) {
                    return missed_step(
                        failure.class,
                        failure.summary(),
                        &kept,
                        response_usage,
                        request_bytes,
                        quota_signal,
                    );
                }
            }
            let message = ChatMessage::assistant(content)
                .with_reasoning_content(end.captured_reasoning_content);
            if calls.is_empty() {
                self.progress
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .terminal_answer = true;
            }
            let event = Event::Assistant { text, raw, message };
            let offered = chat
                .tools
                .into_iter()
                .flatten()
                .filter_map(|tool| match tool.name {
                    genai::chat::ToolName::Custom(name) => Some(name),
                    genai::chat::ToolName::WebSearch => None,
                })
                .collect();
            routes::StepResult::Answered {
                value: TurnStepOutput {
                    event,
                    calls,
                    offered,
                    route_idx: ctx.route_idx,
                },
                response_usage,
                quota_signal,
            }
        })
    }

    fn on_miss_transition(&mut self, _next: routes::Next) -> Result<(), routes::StepAbort> {
        check_bound(self.request, self.cancelled, self.deadline).map_err(Failure::into_abort)?;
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

fn check_time(
    cancelled: &watch::Receiver<bool>,
    deadline: tokio::time::Instant,
) -> Result<(), Failure> {
    if *cancelled.borrow() {
        return Err(Failure::Cancelled);
    }
    if tokio::time::Instant::now() >= deadline {
        return Err(DEADLINE_EXCEEDED.into());
    }
    Ok(())
}

fn check_bound(
    request: &TurnRequest,
    cancelled: &watch::Receiver<bool>,
    deadline: tokio::time::Instant,
) -> Result<(), Failure> {
    check_time(cancelled, deadline)?;
    check_authority(request, cancelled)
}

fn check_authority(
    request: &TurnRequest,
    cancelled: &watch::Receiver<bool>,
) -> Result<(), Failure> {
    if *cancelled.borrow() {
        return Err(Failure::Cancelled);
    }
    request.tools.check().map_err(|error| match error {
        tools::CheckError::Revoked(_) => Failure::Cancelled,
        tools::CheckError::Unavailable(reason) => Failure::Failed(reason),
    })
}

fn take_stream_quota(end: &mut StreamEnd) -> Option<crate::quota_backoff::QuotaSignal> {
    end.captured_response_headers
        .take()
        .as_ref()
        .and_then(routes::quota_signal_from_headers)
}

/// Submit the exact body prepared for the selected route.
async fn model_step(
    client: &Client,
    route: &routes::Route,
    credentials: &[String],
    payload: Value,
    cancelled: &watch::Receiver<bool>,
    frames: &Arc<std::sync::Mutex<frames::Frames>>,
    observe: impl Fn(Value) -> Result<(), String> + Send + Sync + 'static,
) -> Result<(StreamEnd, Option<crate::quota_backoff::QuotaSignal>, bool), ModelFailure> {
    // Only the synchronous frame callback and this reader touch the guard. No nested locks or I/O.
    let sink = frames.clone();
    let protocol = route.spec.protocol;
    let options = wire::options(payload)
        .with_stream_accumulation(true)
        .with_include_usage(true)
        .with_raw_frame_fn(move |_, frame| {
            if let Some(value) = frame.json() {
                let observations = {
                    let mut facts = sink.lock().unwrap_or_else(|p| p.into_inner());
                    facts.observe(protocol, &value);
                    facts.search.observations()
                };
                for action in observations {
                    if observe(action).is_err() {
                        sink.lock().unwrap_or_else(|p| p.into_inner()).failure =
                            Some(crate::model_failure::Failure::new(
                                "backend",
                                "SEARCH_RECEIPT_UNAVAILABLE",
                            ));
                    }
                }
            }
        });
    // SDK errors may contain provider payloads or URLs. Never format them into HER diagnostics.
    let mut response = client
        .exec_chat_stream(
            ModelSpec::Target(route.target.clone()),
            ChatRequest::default(),
            Some(&options),
        )
        .await
        .map_err(|error| model_error(error, credentials, true))?;
    let mut cancel = routes::Cancellation::from_watch(cancelled.clone());
    let result = loop {
        let next = tokio::select! { biased;
            event = response.stream.next() => event,
            _ = cancel.cancelled() => {
                let usage = frames.lock().unwrap_or_else(|p| p.into_inner()).usage.take();
                return Err(ModelFailure::Cancelled(usage));
            }
        };
        match next {
            Some(Ok(ChatStreamEvent::End(end))) => break Ok(end),
            Some(Ok(_)) => {}
            Some(Err(error)) => {
                // The SDK opens the HTTP request lazily. Its first stream poll
                // can report the initial non-success status, before any frames.
                let opening = !frames.lock().unwrap_or_else(|p| p.into_inner()).received;
                break Err(model_error(error, credentials, opening));
            }
            None => {
                break Err(ModelFailure::Dropped(
                    crate::model_failure::Failure::new("network", "INCOMPLETE_STREAM").summary(),
                ))
            }
        }
    };
    let mut facts = frames.lock().unwrap_or_else(|p| p.into_inner());
    let mut end = match result {
        Ok(end) => end,
        // The SDK returns an error instead of a stream end for a failed response.
        // Keep any reported usage and the content-free terminal classification.
        Err(_) if facts.failure.is_some() => StreamEnd::default(),
        Err(error) => return Err(error),
    };
    let end_quota_signal = take_stream_quota(&mut end);
    end.captured_usage = facts.usage.clone();
    if let Err(failure) = facts.finish(protocol, &mut end) {
        let reason = routes::redact_credentials(&failure.summary(), credentials);
        if failure.code == "INCOMPLETE_STREAM" {
            return Err(ModelFailure::Dropped(reason));
        }
        return Err(ModelFailure::Stopped {
            reason,
            end: Box::new(end),
            quota_signal: end_quota_signal,
        });
    }
    Ok((end, end_quota_signal, facts.usage_late))
}

fn model_error(error: genai::Error, credentials: &[String], opening: bool) -> ModelFailure {
    let (miss, reason, quota_signal) = routes::classify_genai_error_with_quota(&error, credentials);
    match miss {
        // An accepted stream may already have performed a hosted action.
        // Only a definitive rejection while opening can authorize a smaller retry.
        routes::Miss::Failed {
            class: "input-length",
        }
        | routes::Miss::InputLength(_) => {
            if opening {
                ModelFailure::InputLength(quota_signal)
            } else {
                ModelFailure::Terminal {
                    reason: crate::model_failure::Failure::new("backend", "INCOMPLETE_STREAM")
                        .summary(),
                    quota_signal,
                }
            }
        }
        routes::Miss::Dropped => ModelFailure::Dropped(reason),
        routes::Miss::RateLimited { wait } => ModelFailure::RateLimited {
            reason,
            wait,
            quota_signal,
            rejected: opening && routes::http_status(&error) == Some(429),
        },
        routes::Miss::Empty | routes::Miss::Failed { .. } => ModelFailure::Terminal {
            reason,
            quota_signal,
        },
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

#[cfg(test)]
/// Filter delivery copies after history replay; never rewrite canonical conversation facts.
#[cfg(test)]
fn filter_model_messages_for(
    context: &RuntimeContext,
    conversation: &str,
    cap: usize,
    current: Option<usize>,
    messages: Vec<ChatMessage>,
) -> Result<Vec<ChatMessage>, String> {
    filter_model_messages_with_snapshot(context, conversation, cap, current.map(|i| (i, None)), messages)
        .map(|(msgs, _, _)| msgs)
}

struct MessageView {
    raw_cfg: Value,
    cfg: Value,
    blacklist_only: Value,
    blacklist_items: Vec<Value>,
    tokens: Vec<String>,
}

impl MessageView {
    fn load(context: &RuntimeContext) -> Result<Self, String> {
        let raw_cfg = context.load_config()?;
        let (cfg, blacklist_only, blacklist_items) =
            crate::model_view::with_blacklist_snapshot(context, &raw_cfg)?;
        Ok(Self {
            raw_cfg,
            cfg,
            blacklist_only,
            blacklist_items,
            tokens: crate::activity::known_session_tokens(context),
        })
    }
}

fn filter_model_messages_with_snapshot(
    context: &RuntimeContext,
    conversation: &str,
    cap: usize,
    current: Option<(usize, Option<&str>)>,
    messages: Vec<ChatMessage>,
) -> Result<(Vec<ChatMessage>, Value, Option<usize>), String> {
    let view = MessageView::load(context)?;
    let (filtered, start) = filter_model_messages_in_view(context, conversation, cap, current, messages, &view)?;
    Ok((filtered, view.cfg, start))
}

fn filter_model_messages_in_view(
    context: &RuntimeContext,
    conversation: &str,
    cap: usize,
    current: Option<(usize, Option<&str>)>,
    messages: Vec<ChatMessage>,
    view: &MessageView,
) -> Result<(Vec<ChatMessage>, Option<usize>), String> {
    let turn = current.and_then(|(_, turn)| turn);
    let current = current.map(|(position, _)| position);
    let MessageView { raw_cfg, cfg, blacklist_only, blacklist_items, tokens } = view;
    let mask = |text: &str| crate::activity::mask_session_tokens(text, tokens);
    let mut material_start = None;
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
            handover::refresh_summary_with_view(context, conversation, cfg, &mut message)?;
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
                            let capacity = slot.capacity.min(crate::briefing::Budgets::from_cfg(cfg).conversation);
                            history::index::current(context, conversation, cfg, capacity)
                                .inspect_err(|_| {
                                    if let Some(turn) = turn {
                                        crate::faithfulness::note_relationship(
                                            context, conversation, turn, RelationshipMiss::History,
                                        );
                                    }
                                })?
                                .text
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
                    let before_material = if Some(position) == current {
                        match &source {
                            Some(PromptSource::Chat(prompt)) if !prompt.material.is_empty() => {
                                Some(prompt.before_material())
                            }
                            Some(PromptSource::Rendered {
                                material_span: Some((start, _)),
                                instruction_spans,
                                ..
                            }) => text.get(..*start).map(|prefix| (prefix, instruction_spans.as_slice())),
                            _ => None,
                        }
                        .map(|(prefix, spans)| {
                            let mut spans = spans.iter().copied().filter(|&(_, end)| end <= prefix.len()).collect();
                            let masked = crate::model_view::transform_preserving_spans(prefix, &mut spans, mask);
                            let prefix = crate::model_view::strip_from_model_text_with_instructions(&masked, cfg, &spans);
                            crate::activity::mask_log_text(&prefix, tokens)
                        })
                    } else {
                        None
                    };
                    // Keep the original value intact until masking. A policy
                    // substitution inside it would leave only fragments.
                    match &mut source {
                        Some(PromptSource::Chat(prompt)) => prompt.map_text(mask),
                        Some(PromptSource::Rendered {
                            snapshot,
                            briefing,
                            instruction_spans,
                            ..
                        }) if *snapshot || *briefing => {
                            text = crate::model_view::transform_preserving_spans(
                                &text,
                                instruction_spans,
                                mask,
                            );
                        }
                        _ => {}
                    }
                    let mask = |text: &str| crate::activity::mask_log_text(text, tokens);
                    let delivered = match &source {
                        Some(PromptSource::Chat(prompt)) => mask(&prompt.render(cfg)),
                        Some(PromptSource::Rendered { snapshot: true, instruction_spans, .. }) => {
                            let stripped = crate::model_view::redact_snapshot_with_instructions(
                                &text,
                                cfg,
                                instruction_spans,
                            )
                            .unwrap_or_else(|| {
                                crate::model_view::strip_from_model_text_with_instructions(
                                    &text,
                                    cfg,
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
                            cfg,
                            instruction_spans,
                        )),
                        Some(PromptSource::Rendered {
                            snapshot: false,
                            briefing: false,
                            ..
                        }) => crate::model_view::redact_tokens_then_blacklist(
                            &text,
                            blacklist_only,
                            tokens,
                        ),
                        None if text.starts_with(handover::SUMMARY_LABEL)
                            || text.starts_with('〔') =>
                        {
                            history::anchor::redact_preserving_citations(&text, cfg, tokens)
                        }
                        None => mask(&crate::model_view::strip_text(
                            &crate::activity::mask_session_tokens(&text, tokens),
                            cfg,
                        )),
                    };
                    if let Some(prefix) = before_material.filter(|prefix| delivered.starts_with(prefix)) {
                        material_start = Some(prefix.len());
                    }
                    ContentPart::Text(delivered)
                }
                ContentPart::Text(text) => ContentPart::Text(
                    crate::model_view::redact_tokens_then_blacklist(&text, cfg, tokens),
                ),
                ContentPart::ReasoningContent(text) => ContentPart::ReasoningContent(
                    crate::model_view::redact_tokens_then_blacklist(&text, cfg, tokens),
                ),
                ContentPart::ToolCall(mut call) => {
                    call.fn_arguments = filter_tool_call_arguments(&call.fn_arguments, cfg, tokens);
                    ContentPart::ToolCall(call)
                }
                ContentPart::ToolResponse(mut response) => {
                    response.content = if let Some(name @ ("history_lookup" | "qq_get_message_detail")) = response.fn_name.as_deref() {
                        history::replay_with_view(
                            context,
                            conversation,
                            name,
                            Some(raw_cfg),
                            Some(blacklist_items),
                            cfg,
                            &response.content,
                            cap,
                        )
                            .unwrap_or_else(|_| tools::error("当前无法读取这段记录。"))
                            .to_string()
                    } else {
                        mask(&filter_tool_text(&mask(&response.content), cfg, response.fn_name.as_deref())?)
                    };
                    ContentPart::ToolResponse(response)
                }
                other => other,
            });
        }
        message.content = parts.into();
        result.push(message);
    }
    Ok((result, material_start))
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
    let (cfg, _, _) = crate::model_view::with_blacklist_snapshot(context, &raw_cfg)?;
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
    if call.fn_name == "web_search" {
        if let Some(fields) = text.as_object_mut() {
            fields.remove("_meta");
        }
    }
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
    indexed_model_messages(messages, image_input, |_| {})
}

fn indexed_model_messages(
    messages: Vec<ChatMessage>,
    image_input: bool,
    mut position: impl FnMut(usize),
) -> Vec<ChatMessage> {
    let mut result = Vec::new();
    let mut wire_index = 0;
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
                wire_index += 1;
            } else {
                images.clear();
            }
        }
        position(wire_index);
        wire_index += if message.role == ChatRole::Tool {
            message.content.tool_responses().len()
        } else {
            1
        };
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
            crate::model_view::with_blacklist_snapshot(&context, &loaded_cfg).unwrap();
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
        let (projected, captured_view, _) =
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

    fn delivery_fixture(label: &str, cfg: &Value) -> crate::runtime::tests::FixtureRoot {
        let fixture = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(crate::turn_ledger::mint_id(label)),
            cfg,
            &json!({"model":"http://127.0.0.1:43102","onebot":"http://127.0.0.1:43103"}),
        );
        std::fs::write(fixture.0.join("config/harness-api-key"), "synthetic-key").unwrap();
        fixture
    }

    // A real SELECT that cannot decode a stored summary is different from a
    // successful query that no longer authorizes the previously rendered card.
    fn check_card_delivery_read(owner: bool, affinity: bool, initial: bool) {
        use sha2::{Digest, Sha256};
        let cfg = json!({
            "consoleToken":"fixture-test", "ownerQQ":8808, "allow":{"groups":[101],"private":[8808]},
            "harness":{"model":"fake-m"}, "memory":{"enabled":true}
        });
        let root = delivery_fixture("relationship-read-", &cfg);
        let context = RuntimeContext::from_root(&root.0).unwrap();
        let (key, person, scope) = if owner {
            ("private:8808", "8808", "private")
        } else {
            ("group:101", "1001", "group")
        };
        let request = TurnRequest {
            id: "card-read".into(), conversation: key.into(), generation: "generation".into(),
            prompt: String::new(), media: vec![], profile: MIMIC_PROFILE.into(),
            route: ModelRoute::for_conversation(&context, &cfg, key).unwrap(),
            deadline: Duration::from_secs(30), tools: Tools::empty(), limits: Limits::from_config(&cfg),
        };
        let view = crate::model_view::with_blacklist(&context, &cfg);
        let speakers = vec![(person.to_owned(), "speaker".to_owned())];
        let seed = crate::memory::open_store(&context, &cfg).unwrap();
        seed.for_reader(key).save_card_version(&crate::memory::DigestCardWrite {
            person_id: person, scope: key, summary: "orchard", provenance: "inference",
            pending: false, source_run: None, superseded_evidence_ids: &[], clear_active: false,
            evidence: &[crate::memory::CardEvidenceInput {
                conversation: key.into(), scope: scope.into(), message_seq: Some(1),
                quote: "fixture".into(), owner_fact: false,
            }],
        }).unwrap();
        let groups = crate::prompt::impression_groups_with_store(
            &cfg, Some(&seed), crate::prompt::ImpressionSource::Selected(&speakers),
            key, &view, crate::prompt::now_ms(), str::to_owned,
        );
        let admitted = crate::briefing::render_groups(&groups.groups);
        assert!(admitted.contains("orchard"), "fixture must have a visible card");
        drop(seed);
        let sections = PendingSections {
            hashes: json!({"impressions":format!("{:x}", Sha256::digest(admitted.as_bytes()))}),
            speakers,
            reads: RelationshipReads::default(),
        };
        let delivery = TurnMemoryStore::new();
        let verify = |sections: &PendingSections| {
            MaterialView::load(&context, &view, &request, &delivery, vec![], Some(sections)).relationship
        };
        let verdict = || verify(&sections);
        assert!(verdict() == SectionCheck::Current, "fresh admission was not verified");
        let change = |statement: &str| {
            let db = crate::memory::open_store(&context, &cfg).unwrap();
            assert!(db.conn().execute(statement, []).is_ok_and(|n| n == 1), "fixture update missed its row");
        };
        if owner {
            change("UPDATE impression_card_versions SET summary='changed' WHERE status='active'");
        } else {
            change("UPDATE impression_card_evidence SET scope='private', conversation='private:9900'");
        }
        assert!(verdict() == SectionCheck::Mismatched, "a successful corrected or denied read is a real mismatch");
        if !owner {
            change("UPDATE impression_card_evidence SET scope='group', conversation='group:101'");
            assert!(verdict() == SectionCheck::Current, "restored evidence was not verified");
        }
        if owner {
            change("UPDATE impression_card_versions SET summary='orchard' WHERE status='active'");
            assert!(verdict() == SectionCheck::Current, "restored card was not verified");
        }
        {
            let db = crate::memory::open_store(&context, &cfg).unwrap();
            let reader = db.for_reader(key);
            if affinity {
                assert!(db.conn().execute(
                    "INSERT OR REPLACE INTO person_affinity
                     (person_id, canonical_scope, version, updated_at, last_interaction_at, last_decay_at)
                     VALUES (?1, ?2, 'unreadable', 0, 0, 0)",
                    rusqlite::params![person, key],
                ).is_ok_and(|rows| rows == 1), "affinity corruption fixture failed");
                assert!(reader.visible_card_for_person(person, Some(key)).is_ok_and(|c| c.is_some()));
                assert!(reader.affinity_for_person_at(person, crate::prompt::now_ms()).is_err(),
                    "affinity fixture did not reach the reader");
            } else {
                assert!(db.conn().execute(
                    "UPDATE impression_card_versions SET summary=CAST(X'FF' AS TEXT) WHERE status='active'",
                    [],
                ).is_ok_and(|rows| rows == 1), "card corruption fixture failed");
                assert!(reader.visible_card_for_person(person, Some(key)).is_err(),
                    "malformed row did not reach the reader");
            }
        }
        if owner {
            let audit = |messages: &[ChatMessage]| {
                audit_request_identity(&context, &cfg, &request, &TurnDelivery::default(), &delivery, messages)
            };
            if affinity {
                assert!(matches!(audit(&[ChatMessage::user(&admitted)]), Ok(true)));
                let Err((issue @ AuditIssue::OwnerCard, _)) = audit(&[]) else {
                    panic!("a verified owner card requires its marker and summary");
                };
                assert!(!issue.unavailable(None));
                assert!(!issue.unavailable(Some(RelationshipReads {
                    impressions_affinity_error: true, ..Default::default()
                })));
                let lost = RelationshipReads { impressions_error: true, ..Default::default() };
                assert!(issue.unavailable(Some(lost)));
                assert!(!AuditIssue::Identity.unavailable(Some(lost)));
                assert!(!AuditIssue::Identity.unavailable(None));
            } else {
                let Err((issue @ AuditIssue::Read, _)) = audit(&[]) else {
                    panic!("malformed owner card must fail the audit read");
                };
                assert!(issue.unavailable(None));
            }
        }
        if initial {
            let db = crate::memory::open_store(&context, &cfg).unwrap();
            let reduced = crate::prompt::impression_groups_with_store(
                &cfg, Some(&db), crate::prompt::ImpressionSource::Selected(&sections.speakers),
                key, &view, crate::prompt::now_ms(), str::to_owned,
            );
            let rendered = crate::briefing::render_groups(&reduced.groups);
            drop(db);
            assert!(rendered.contains("orchard") && !rendered.contains("亲密度") && admitted.contains("亲密度"),
                "affinity-only degradation must retain the card");
            let degraded = PendingSections {
                hashes: json!({"impressions":format!("{:x}", Sha256::digest(rendered.as_bytes()))}),
                speakers: sections.speakers.clone(),
                reads: RelationshipReads {
                    impressions_error: reduced.card_read_failed,
                    impressions_affinity_error: reduced.affinity_read_failed,
                    ..Default::default()
                },
            };
            assert!(degraded.hashes != sections.hashes, "affinity must change the admitted hash");
            change("DELETE FROM person_affinity");
            assert!(verdict() == SectionCheck::Current, "expected healthy restored projection");
            assert_eq!(verify(&degraded), SectionCheck::Unavailable);
            // Rebriefing consumes the same two real projections in either order.
            assert_eq!(degraded.rebuilt(&sections.hashes, sections.reads), SectionCheck::Unavailable);
            assert_eq!(sections.rebuilt(&degraded.hashes, degraded.reads), SectionCheck::Unavailable);
            assert_eq!(degraded.rebuilt(&degraded.hashes, degraded.reads), SectionCheck::Current);
            return;
        }
        assert!(verdict() == SectionCheck::Unavailable, "required hash read error was graded as a verified mismatch");
    }

    #[tokio::test]
    async fn only_a_failed_current_directory_read_marks_the_fitted_turn() {
        let cfg = json!({"consoleToken":"fixture-token"});
        let root = delivery_fixture("final-directory-", &cfg);
        let context = RuntimeContext::from_root(&root.0).unwrap();
        let key = "private:8808";
        let turn = "final-read";
        let fit = |ctx: &RuntimeContext, current: Option<usize>, text: &str| {
            let msg = bridge_user_message(
                ChatMessage::user(text),
                &PromptSource::Rendered {
                    snapshot: false, briefing: true,
                    history_slot: Some(history::index::Slot { capacity: 80, present: false }),
                    material_span: None, material_tracked: false, instruction_spans: vec![],
                },
            );
            filter_model_messages_with_snapshot(ctx, key, 500, current.map(|i| (i, Some(turn))), vec![msg])
        };
        let valid = "clock\n\n【唤醒增量】\nbody";
        let observed = crate::faithfulness::observe_relationship(&context, key, turn, |ctx| {
            assert!(history::index::current(ctx, key, &cfg, 80).is_ok_and(|index| index.text.is_empty()));
            assert!(fit(ctx, Some(0), valid).is_ok());
            assert!(fit(ctx, Some(0), "invalid-slot").is_err());
            assert_eq!(crate::faithfulness::relationship_missing(ctx, key, turn), None);
            std::fs::write(root.0.join("data/conversations.db"), b"malformed fixture").unwrap();
            assert!(history::index::current(ctx, key, &cfg, 80).is_err());
            assert!(fit(ctx, None, valid).is_ok());
            assert_eq!(crate::faithfulness::relationship_missing(ctx, key, turn), None);
            assert!(fit(ctx, Some(0), valid).is_err());
            assert_eq!(crate::faithfulness::relationship_missing(ctx, key, "other"), None);
        }).await;
        assert_eq!(observed, Some(RelationshipMiss::History));
    }

    #[test]
    fn omitted_speaker_affinity_cannot_excuse_a_visible_card_change() {
        let cfg = json!({"consoleToken":"fixture-token", "ownerQQ":8808});
        let root = delivery_fixture("omitted-affinity-", &cfg);
        let context = RuntimeContext::from_root(&root.0).unwrap();
        let db = crate::memory::open_store(&context, &cfg).unwrap();
        let key = "group:101";
        let reader = db.for_reader(key);
        let speakers = vec![("1001".into(), "first".into()), ("1002".into(), "second".into())];
        for (person, summary) in [("1001", "omit"), ("1002", "orchard")] {
            reader.save_card_version(&crate::memory::DigestCardWrite {
                person_id: person, scope: key, summary, provenance: "inference",
                pending: false, source_run: None, superseded_evidence_ids: &[], clear_active: false,
                evidence: &[crate::memory::CardEvidenceInput {
                    conversation: key.into(), scope: "group".into(), message_seq: Some(1),
                    quote: "fixture".into(), owner_fact: false,
                }],
            }).unwrap();
        }
        assert!(db.conn().execute(
            "INSERT OR REPLACE INTO person_affinity
             (person_id, canonical_scope, version, updated_at, last_interaction_at, last_decay_at)
             VALUES ('1001', ?1, 'unreadable', 0, 0, 0)", [key],
        ).is_ok_and(|n| n == 1));
        let now = crate::prompt::now_ms();
        assert!(reader.affinity_for_person_at("1001", now).is_err());
        assert!(reader.affinity_for_person_at("1002", now).is_ok());
        assert!(reader.visible_cards_for_people(&["1001", "1002"], None, 3).is_ok_and(|cards| cards.len() == 2));
        let reduced = crate::prompt::impression_groups_with_store(
            &cfg, Some(&db), crate::prompt::ImpressionSource::Selected(&speakers), key, &cfg, now,
            |text| if text == "omit" { String::new() } else { text.to_owned() },
        );
        assert!(reduced.speakers == speakers[1..]);
        use sha2::{Digest, Sha256};
        let revision = |text: &str| json!({"impressions": format!("{:x}", Sha256::digest(text.as_bytes()))});
        let before = crate::briefing::render_groups(&reduced.groups);
        assert!(before.contains("orchard"));
        let prior = PendingSections {
            hashes: revision(&before),
            speakers: reduced.speakers,
            reads: RelationshipReads {
                impressions_error: reduced.card_read_failed,
                impressions_affinity_error: reduced.affinity_read_failed,
                ..Default::default()
            },
        };
        assert!(db.conn().execute(
            "UPDATE impression_card_versions SET summary='corrected' WHERE summary='orchard'", [],
        ).is_ok_and(|n| n == 1));
        let fresh = crate::prompt::impression_groups_with_store(
            &cfg, Some(&db), crate::prompt::ImpressionSource::Selected(&prior.speakers),
            key, &cfg, now, str::to_owned,
        );
        let after = crate::briefing::render_groups(&fresh.groups);
        assert!(!fresh.card_read_failed && !fresh.affinity_read_failed && after.contains("corrected"));
        assert_eq!(prior.rebuilt(&revision(&after), RelationshipReads::default()), SectionCheck::Mismatched);
    }

    #[test]
    fn rebriefing_keeps_an_independent_verified_section_change() {
        let admitted = PendingSections {
            hashes: json!({"impressions":"before", "shared_history":"before"}),
            speakers: vec![],
            reads: RelationshipReads::default(),
        };
        let both = json!({"impressions":"after", "shared_history":"after"});
        for (name, reads) in [
            ("impressions", RelationshipReads { impressions_error: true, ..Default::default() }),
            ("shared_history", RelationshipReads { shared_history_error: true, ..Default::default() }),
        ] {
            let mut changed = admitted.hashes.clone();
            changed[name] = json!("after");
            let prior = PendingSections { hashes: changed.clone(), speakers: vec![], reads };
            assert_eq!(admitted.rebuilt(&changed, reads), SectionCheck::Unavailable);
            assert_eq!(prior.rebuilt(&admitted.hashes, admitted.reads), SectionCheck::Unavailable);
            assert_eq!(admitted.rebuilt(&changed, admitted.reads), SectionCheck::Mismatched);
            assert_eq!(admitted.rebuilt(&both, reads), SectionCheck::Mismatched);
        }
    }

    #[test]
    fn owner_card_delivery_preserves_the_read_failure() {
        check_card_delivery_read(true, false, false);
    }

    #[test]
    fn group_card_delivery_preserves_the_read_failure() {
        check_card_delivery_read(false, false, false);
    }

    #[test]
    fn owner_affinity_delivery_preserves_the_read_failure() {
        check_card_delivery_read(true, true, false);
    }

    #[test]
    fn group_affinity_delivery_preserves_the_read_failure() {
        check_card_delivery_read(false, true, false);
    }

    #[test]
    fn initial_affinity_delivery_preserves_the_read_failure() {
        check_card_delivery_read(true, true, true);
    }

    #[test]
    fn w2_delivery_lifecycle_interruption_boundaries_observation_sleep_revalidation_and_audit() {
        let cfg = json!({
            "consoleToken": "fixture-console-token-w2",
            "ownerQQ": 8808,
            "allow": {"groups": [101]},
            "harness": {"model": "fake-m"},
            "memory": {"enabled": true}
        });
        let fixture = delivery_fixture("her-w2-lifecycle-", &cfg);
        let root = &fixture.0;
        let context = RuntimeContext::from_root(root).unwrap();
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
        let turn_memory = TurnMemoryStore::new();
        let prefix = "前缀头部\n\n";
        let mat_block = format!(
            "{}\n- [推断·fact·主题一] 第一条记忆生命周期测试\n{}\n\n",
            crate::prompt::RECALL_HEADER,
            crate::prompt::RECALL_FOOTER_SPARSE_ONLY
        );
        // A current rendering knows its section boundaries at assembly time. A legacy
        // record can contain exactly the same bytes without proof of those boundaries.
        let rendered_user = |prompt_text: &str, tracked: bool| {
            bridge_user_message(
                ChatMessage::user(prompt_text),
                &PromptSource::Rendered {
                    snapshot: false,
                    briefing: true,
                    history_slot: None,
                    material_span: tracked.then_some((prefix.len(), prefix.len() + mat_block.len())),
                    material_tracked: tracked,
                    instruction_spans: vec![(0, prefix.trim_end().len())],
                },
            )
        };

        // Boundary 1: admitted + pending wake_briefing, then ObservationSleep without submission/tool -> unconfirmed, stripped on replay.
        let r1 = mk_req("t-obs-unconfirmed", &format!("{prefix}{mat_block}规范事实一"));
        let _ = h_store
            .admit_with_briefing(&r1, &mut rendered_user(&r1.prompt, true), Some(mk_briefing(&r1.id, &[mem1])), None)
            .unwrap();
        assert!(!store::Store::has_briefing(&context, key, token).unwrap());
        h_store
            .finish(&r1.id, &Status::ObservationSleep, None)
            .unwrap();
        assert!(!store::Store::has_briefing(&context, key, token).unwrap(), "unconfirmed ObservationSleep must not install briefing");
        assert_eq!(mem_hits(mem1), 0);

        // Boundary 2: submitted -> failed before model/tool confirmation -> still unconfirmed, previous ObservationSleep Material stripped on replay.
        let legacy = mk_req("t-legacy", &r1.prompt);
        h_store
            .admit_with_briefing(&legacy, &mut rendered_user(&legacy.prompt, false), Some(mk_briefing(&legacy.id, &[mem1])), None)
            .unwrap();
        h_store.finish(&legacy.id, &Status::ObservationSleep, None).unwrap();
        let r2 = mk_req("t-sub-fail", &format!("{prefix}{mat_block}规范事实二"));
        let mut h2 = h_store
            .admit_with_briefing(&r2, &mut rendered_user(&r2.prompt, true), Some(mk_briefing(&r2.id, &[mem1])), None)
            .unwrap();
        assert_eq!(h2.rounds.len(), 2);
        for round in &h2.rounds {
            assert_eq!(round.messages[0].content.first_text().unwrap(), r1.prompt);
        }
        filter_replay_material(&context, &r2, &turn_memory, &mut h2);
        let replayed_t1 = h2.rounds[0].messages[0].content.first_text().unwrap().to_string();
        assert!(replayed_t1.contains("规范事实一") && !replayed_t1.contains("第一条记忆"), "unconfirmed replay must keep canonical user facts and strip Material: {replayed_t1}");
        let legacy_text = h2.rounds[1].messages[0].content.first_text().unwrap();
        assert!(legacy_text.contains(LEGACY_MATERIAL_GAP));
        assert!(legacy_text.contains(prefix.trim_end()));
        assert!(!legacy_text.contains("第一条记忆") && !legacy_text.contains("规范事实一"));
        h_store
            .record_wake_briefing_submitted(&r2.id, &h_store.start_test_attempt(&r2).unwrap(), &[mem1], Some(&db_inc))
            .unwrap();
        h_store
            .finish(&r2.id, &Status::Failed("interrupted after submit".into()), None)
            .unwrap();
        assert!(!store::Store::has_briefing(&context, key, token).unwrap());
        assert_eq!(mem_hits(mem1), 0);

        // Validated tool step confirms -> subsequent ObservationSleep preserves confirmation.
        let r3 = mk_req("t-tool-then-obs", &format!("{prefix}{mat_block}规范事实三"));
        h_store
            .admit_with_briefing(&r3, &mut rendered_user(&r3.prompt, true), Some(mk_briefing(&r3.id, &[mem1])), None)
            .unwrap();
        h_store
            .tool_start_confirming_briefing(
                &r3.id,
                &h_store.start_test_attempt(&r3).unwrap(),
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
            .admit_with_briefing(&r4, &mut ChatMessage::user("下一轮事实"), None, None)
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
        let pre_prefix = "头部";
        let pre_mat = format!(
            "{}\n- [推断·fact·主题一] 第一条记忆生命周期测试\n- [推断·fact·主题二] 第二条记忆生命周期测试\n{}\n\n",
            crate::prompt::RECALL_HEADER,
            crate::prompt::RECALL_FOOTER_SPARSE_ONLY
        );
        let pre_msg_text = format!("{pre_prefix}{pre_mat}尾部指令KEEP");
        let pre_mat_span = (pre_prefix.len(), pre_prefix.len() + pre_mat.len());
        let tail_start = pre_msg_text.find("尾部指令KEEP").unwrap();
        let mut sub_msg = bridge_user_message(
            ChatMessage::user(pre_msg_text.clone()),
            &PromptSource::Rendered {
                snapshot: false,
                briefing: true,
                history_slot: None,
                material_span: Some(pre_mat_span),
                material_tracked: true,
                instruction_spans: vec![(tail_start, pre_msg_text.len())],
            },
        );
        let mut eff_recalled = vec![mem1, mem2];
        let mut eff_inc = Some(db_inc.clone());
        let mut eff_full = Some(RenderedProjection::tracked(
            pre_msg_text.clone(),
            vec![(tail_start, pre_msg_text.len())],
            Some(pre_mat_span),
        ));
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
        ));
        assert_eq!(eff_recalled, vec![mem1]);
        let updated_text = sub_msg.content.first_text().unwrap();
        assert!(updated_text.contains("第一条记忆") && !updated_text.contains("第二条记忆"));
        let full_now = eff_full.as_ref().unwrap();
        let (fs, fe) = full_now.instruction_spans[0];
        assert_eq!(&full_now.text[fs..fe], "尾部指令KEEP", "instruction span must remain aligned after Material update");
    }

    #[test]
    fn w2_replay_partial_and_empty_confirmed_recalled_and_restore_mismatch() {
        let cfg = json!({
            "consoleToken": "fixture-console-token-w2-r",
            "ownerQQ": 8808,
            "allow": {"groups": [888, 889]},
            "harness": {"model": "fake-m"},
            "memory": {"enabled": true}
        });
        let fixture = delivery_fixture("her-harness-w2-lifecycle-", &cfg);
        let root = &fixture.0;
        let context = RuntimeContext::from_root(root).unwrap();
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
            let mat_span = prompt_text
                .find(&both_block)
                .map(|s| (s, s + both_block.len()));
            bridge_user_message(
                ChatMessage::user(prompt_text),
                &PromptSource::Rendered {
                    snapshot: false,
                    briefing: true,
                    history_slot: None,
                    material_span: mat_span,
                    material_tracked: true,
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
            .admit_with_briefing(&r1, &mut rendered_user(&r1.prompt), Some(rec1), None)
            .unwrap();
        h_store.start_test_attempt(&r1).unwrap();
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
            .admit_with_briefing(&r2, &mut rendered_user(&r2.prompt), Some(rec2), None)
            .unwrap();
        filter_replay_material(&context, &r2, &turn_memory, &mut h2);
        let replay_t1 = h2.rounds[0].messages[0].content.first_text().unwrap();
        assert!(replay_t1.contains("存活记忆条目Alpha") && !replay_t1.contains("待撤销记忆条目Beta"));
        assert!(replay_t1.contains("事实Alpha"));

        // Revoke all pre-submission -> confirm_recalled = [] -> replay strips Material completely.
        h_store.start_test_attempt(&r2).unwrap();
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
        h_store
            .admit_with_briefing(&r3, &mut rendered_user(&r3.prompt), Some(rec3), None)
            .unwrap();
        h_store
            .tool_start_confirming_briefing(
                &r3.id,
                &h_store.start_test_attempt(&r3).unwrap(),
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
            .admit_with_briefing(&r4, &mut ChatMessage::user("恢复后回合"), None, None)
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
            .admit_with_briefing(&r5_fail, &mut ChatMessage::user("再启动检查"), None, None)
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
            .admit_with_briefing(&r5, &mut ChatMessage::user("再启动检查"), None, None)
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
        let cfg = json!({
            "consoleToken": "fixture-console-inc-sub",
            "ownerQQ": 8808,
            "allow": {"groups": [888]},
            "harness": {"model": "fake-m"},
            "memory": {"enabled": true}
        });
        let fixture = delivery_fixture("her-harness-w2-inc-sub-", &cfg);
        let root = &fixture.0;
        let context = RuntimeContext::from_root(root).unwrap();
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

        let mat_block = format!(
            "{}\n- [手动·fact·原库] 恢复前记录的敏感条目\n{}\n\n",
            crate::prompt::RECALL_HEADER,
            crate::prompt::RECALL_FOOTER_SPARSE_ONLY
        );
        let prefix = "前置\n\n";
        let prompt_text = format!("{prefix}{mat_block}正文KEEP");
        let mat_span = (prefix.len(), prefix.len() + mat_block.len());
        let tail_start = prompt_text.find("正文KEEP").unwrap();
        let mut msg = bridge_user_message(
            ChatMessage::user(prompt_text.clone()),
            &PromptSource::Rendered {
                snapshot: false,
                briefing: true,
                history_slot: None,
                material_span: Some(mat_span),
                material_tracked: true,
                instruction_spans: vec![(tail_start, prompt_text.len())],
            },
        );
        let mut eff_recalled = vec![mem1];
        let mut eff_inc = Some(db_inc);
        let mut eff_full = Some(RenderedProjection::tracked(
            prompt_text.clone(),
            vec![(tail_start, prompt_text.len())],
            Some(mat_span),
        ));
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
        ));
        assert!(eff_recalled.is_empty());
        assert!(eff_inc.is_none());
        let msg_text = msg.content.first_text().unwrap();
        assert!(
            !msg_text.contains(crate::prompt::RECALL_HEADER) && msg_text.contains("正文KEEP"),
            "incarnation mismatch before submission must strip Material while preserving prompt: {msg_text}"
        );
        let full_now = eff_full.as_ref().unwrap();
        assert_eq!(full_now.material, MaterialOwnership::KnownEmpty);
        let (fs, fe) = full_now.instruction_spans[0];
        assert_eq!(&full_now.text[fs..fe], "正文KEEP");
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

        // Legacy untracked prompt containing RECALL_HEADER never guesses a cut from wording:
        // it fails closed to LEGACY_MATERIAL_GAP while preserving independently identified instruction spans.
        let unspanned = format!(
            "前置\n{}\n- 干扰 切勿直接回答记不清） 尾段\n{}\n\n{}",
            crate::prompt::RECALL_HEADER,
            crate::prompt::RECALL_FOOTER_SPARSE_ONLY,
            tail
        );
        let unspanned_tail = unspanned.find(tail).unwrap();
        let mut legacy_own = MaterialOwnership::LegacyUnknown;
        let mut legacy_spans = vec![(unspanned_tail, unspanned.len())];
        let gapped = replace_material_in_rendered(
            &unspanned,
            &mut legacy_own,
            Some(&mut legacy_spans),
            &mut None,
            "",
        )
        .unwrap();
        assert_eq!(legacy_own, MaterialOwnership::KnownEmpty);
        assert!(gapped.contains(LEGACY_MATERIAL_GAP));
        assert!(!gapped.contains(crate::prompt::RECALL_HEADER));
        let (gs, ge) = legacy_spans[0];
        assert_eq!(&gapped[gs..ge], tail);

        let malformed = format!("前置\n{}\n无结尾片段", crate::prompt::RECALL_HEADER);
        let mut malformed_own = MaterialOwnership::LegacyUnknown;
        let malformed_out =
            replace_material_in_rendered(&malformed, &mut malformed_own, None, &mut None, "").unwrap();
        assert_eq!(malformed_out, LEGACY_MATERIAL_GAP);
        assert_eq!(malformed_own, MaterialOwnership::KnownEmpty);
    }

    #[test]
    fn w2_chat_prompt_revalidation_preserves_exact_history_footer() {
        let cfg = json!({
            "memory": { "enabled": true },
            "harness": { "model": "fake-m" },
            "consoleToken": "fixture-console-token-chat-mat",
            "allow": { "private": ["12345"] }
        });
        let key = "private:12345";
        let fixture = delivery_fixture("her-harness-w2-chat-mat-", &cfg);
        let root = &fixture.0;
        std::fs::write(
            root.join("config/model-text-blacklist.json"),
            r#"{"strip":[]}"#,
        )
        .unwrap();
        let context = RuntimeContext::from_root(root).unwrap();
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
        let cfg = json!({
            "memory": { "enabled": true },
            "harness": { "model": "fake-m" },
            "consoleToken": "fixture-console-token-midturn",
            "allow": { "private": ["12345"] }
        });
        let key = "private:12345";
        let fixture = delivery_fixture("her-harness-w2-midturn-replay-", &cfg);
        let root = &fixture.0;
        std::fs::write(
            root.join("config/model-text-blacklist.json"),
            r#"{"strip":[]}"#,
        )
        .unwrap();
        let context = RuntimeContext::from_root(root).unwrap();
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

        let hist_prefix = "历史前缀\n\n";
        let hist_mat = format!(
            "{}\n- [推断·fact·主题甲] 第一条历史记忆\n- [推断·fact·主题乙] 第二条被忘历史\n{}\n\n",
            crate::prompt::RECALL_HEADER,
            crate::prompt::RECALL_FOOTER_SPARSE_ONLY
        );
        let hist_prompt = format!("{hist_prefix}{hist_mat}历史消息正文");
        let hist_span = (hist_prefix.len(), hist_prefix.len() + hist_mat.len());
        let replay_user = bridge_user_message(
            ChatMessage::user(hist_prompt),
            &PromptSource::Rendered {
                snapshot: false,
                briefing: true,
                history_slot: None,
                material_span: Some(hist_span),
                material_tracked: true,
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
        assert!(
            revalidate_all_material(
                &context,
                &crate::model_view::with_blacklist(&context, &cfg),
                &req,
                &turn_memory,
                &mut tail_user,
                &mut eff_recalled,
                &mut eff_inc,
                &mut eff_full,
                Some((&mut replay_msgs, &rounds, &mut replay_rounds)),
                None,
            )
            .unwrap()
            .0
        );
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
            through: 0,
            gap: false,
            adopted: false,
            timing: Default::default(),
            summary: None,
            anchors: Vec::new(),
            rounds: vec![store::Round {
                through: 1,
                confirmed: true,
                tracked_material: true,
                confirmed_recalled: vec![mem1],
                confirmed_incarnation: Some(inc.clone()),
                messages: replay_msgs,
                positions: Vec::new(),
                pieces: Vec::new(),
            }],
            unapplied_hit_turns: Vec::new(),
            activity: None,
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

        // Legacy untracked prompt containing RECALL_HEADER anywhere has indeterminate ownership
        // and fails closed to LEGACY_MATERIAL_GAP without guessing a cut from wording.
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
        assert!(message_has_material(&legacy_spoofed));
        assert!(replace_material_in_message(&mut legacy_spoofed, ""));
        let legacy_spoofed_text = legacy_spoofed.content.first_text().unwrap();
        assert!(legacy_spoofed_text.contains(LEGACY_MATERIAL_GAP));
        assert!(!legacy_spoofed_text.contains(crate::prompt::RECALL_HEADER));

        // Legacy untracked prompt with truncated Material also fails closed to gap + authorized replacement.
        let truncated_legacy = format!(
            "前置\n{}\n- 半截旧记忆\n\n【本次消息快照】\n用户真实消息",
            crate::prompt::RECALL_HEADER
        );
        let rep = format!(
            "{}\n- 新记忆\n{}\n\n",
            crate::prompt::RECALL_HEADER,
            crate::prompt::RECALL_FOOTER_SPARSE_ONLY
        );
        let mut trunc_own = MaterialOwnership::LegacyUnknown;
        let replaced =
            replace_material_in_rendered(&truncated_legacy, &mut trunc_own, None, &mut None, &rep).unwrap();
        assert!(replaced.starts_with(LEGACY_MATERIAL_GAP));
        assert!(replaced.contains("- 新记忆"));
        assert!(!replaced.contains("半截旧记忆"));
        assert!(matches!(trunc_own, MaterialOwnership::KnownSpan(..)));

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
            through: 0,
            gap: false,
            adopted: false,
            timing: Default::default(),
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
                positions: Vec::new(),
                pieces: Vec::new(),
            }],
            unapplied_hit_turns: Vec::new(),
            activity: None,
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

    #[test]
    fn w2_material_gap_discards_all_relationship_offsets_in_full_form() {
        let mut projection = RenderedProjection::tracked("card".into(), vec![], Some((2, 12)));
        projection.relationships.push(RelationshipSpan {
            name: "impressions".into(),
            revision: "first".into(),
            start: 0,
            end: 4,
        });
        assert!(projection.replace_material(""));
        assert_eq!(projection.text, LEGACY_MATERIAL_GAP);
        assert!(projection.relationships.is_empty());
    }

    #[test]
    fn w2_material_partial_rotation_keeps_the_surviving_section_addressable() {
        let source = PromptSource::Rendered {
            snapshot: false,
            briefing: true,
            history_slot: None,
            material_span: None,
            material_tracked: true,
            instruction_spans: vec![],
        };
        let mut message = projected_user_message(
            ChatMessage::user("card event tail"),
            &source,
            Some(MaterialFit::default()),
            &[
                RelationshipSpan {
                    name: "impressions".into(),
                    revision: "first".into(),
                    start: 0,
                    end: 5,
                },
                RelationshipSpan {
                    name: "shared_history".into(),
                    revision: "second".into(),
                    start: 5,
                    end: 11,
                },
            ],
        );
        let current = json!({"shared_history": "second"});
        project_relationships(&mut message, Some(&current), false).unwrap();
        assert_eq!(message.content.first_text(), Some("event tail"));
        project_relationships(&mut message, Some(&current), false).unwrap();
        assert_eq!(message.content.first_text(), Some("event tail"));
        project_relationships(&mut message, None, false).unwrap();
        assert_eq!(message.content.first_text(), Some("tail"));
    }

    #[test]
    fn w2_material_first_text_masks_the_whole_fixture_value_before_filtering() {
        let cfg = json!({
            "consoleToken": "fixture-render",
            "socialV2": {"context": {"stripFromModelText": ["orchard", "不能"]}}
        });
        let fixture = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("her-filter-")),
            &cfg,
            &json!({"model": "http://127.0.0.1:1", "onebot": "http://127.0.0.1:1"}),
        );
        let context = RuntimeContext::from_root(&fixture.0).unwrap();
        std::fs::write(
            fixture.0.join("data/social-v2.json"),
            json!({"conversations":{"group:1":{"agentToken":"red-orchard-apple"}}}).to_string(),
        )
        .unwrap();
        let rule = crate::prompt::BRIEFING_RETRIEVAL_TEXT;
        let prefix = "red-orchard-apple ";
        let rendered = |snapshot| {
            let mut text = format!("{prefix}{rule}");
            if snapshot {
                text.push_str("【本次消息快照】\n{\"text\":\"red-orchard-apple\"}");
            }
            bridge_user_message(
                ChatMessage::user(text),
                &PromptSource::Rendered {
                    snapshot,
                    briefing: true,
                    history_slot: None,
                    material_span: None,
                    material_tracked: true,
                    instruction_spans: vec![(prefix.len(), prefix.len() + rule.len())],
                },
            )
        };
        let prompt = serde_json::from_value(json!({
            "prefix": "", "text": prefix, "suffix": ""
        }))
        .unwrap();
        let messages = vec![
            ChatMessage::user(prefix),
            bridge_user_message(ChatMessage::user(prefix), &PromptSource::Chat(prompt)),
            rendered(false),
            rendered(true),
        ];
        let filtered = filter_model_messages(&context, messages).unwrap();
        for (index, message) in filtered.iter().enumerate() {
            let text = message.content.first_text().unwrap();
            assert!(text.starts_with("*** "), "partial marker at {index}");
            assert!(!text.contains("apple"));
            if index >= 2 {
                assert!(text.contains(rule));
            }
        }
    }

    #[test]
    fn replay_delivers_material_gap_after_dropping_the_wake_history_directory() {
        let fixture = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("her-replay-directory-")),
            &json!({"consoleToken": "fixture-replay-directory"}),
            &json!({"model": "http://127.0.0.1:1", "onebot": "http://127.0.0.1:1"}),
        );
        let context = RuntimeContext::from_root(&fixture.0).unwrap();
        let prefix = "时钟\n\n【简报节 history】\n旧目录\n\n【唤醒增量】\n";
        let block = format!("{}\n旧记忆\n\n", crate::prompt::RECALL_HEADER);
        let instruction = "【检索指令】";
        let original = format!("{prefix}{block}{instruction}\n用户正文");
        let start = prefix.len() + block.len();
        let replay = |material_tracked, material_span| {
            let mut messages = vec![bridge_user_message(
                ChatMessage::user(&original),
                &PromptSource::Rendered {
                    snapshot: false,
                    briefing: true,
                    history_slot: Some(history::index::Slot {
                        capacity: 80,
                        present: true,
                    }),
                    material_span,
                    material_tracked,
                    instruction_spans: vec![(start, start + instruction.len())],
                },
            )];
            strip_user_material(&mut messages);
            filter_model_messages(&context, messages)
                .expect("replayed wake must reach the model even when Material boundaries are lost")[0]
                .content
                .joined_texts()
                .unwrap()
        };

        let ordinary = format!("时钟\n\n【唤醒增量】\n{instruction}\n用户正文");
        assert_eq!(replay(true, Some((prefix.len(), start))), ordinary);
        assert_eq!(
            replay(true, None),
            format!("时钟\n\n【唤醒增量】\n{block}{instruction}\n用户正文")
        );
        let gap = format!("{LEGACY_MATERIAL_GAP}\n\n{instruction}");
        assert_eq!(replay(false, None), gap);
        assert_eq!(replay(true, Some((0, start))), gap);
    }

    #[test]
    fn r5_01_material_ownership_full_empty_and_legacy_delimiter() {
        let cfg = json!({
            "consoleToken": "fixture-console-r5-01",
            "ownerQQ": 8808,
            "allow": {"groups": [889]},
            "harness": {"model": "fake-m"},
            "memory": {"enabled": false}
        });
        let key = "group:889";
        let fixture = delivery_fixture("her-harness-r5-01-", &cfg);
        let root = &fixture.0;
        std::fs::write(
            root.join("config/model-text-blacklist.json"),
            r#"{"strip":[]}"#,
        )
        .unwrap();
        let context = RuntimeContext::from_root(root).unwrap();
        let route = ModelRoute::for_conversation(&context, &cfg, key).unwrap();

        // 1. Tracked zero-Material full reconstruction quoting literal RECALL_HEADER before snapshot
        //    must keep briefing text and instruction spans intact.
        let instr = "【系统规则保留】";
        let quoted_body = format!(
            "【简报节 history】\n旧记录引用：\n{}\n不是记忆块的正文\n\n{}\n\n【本次消息快照】\n用户真实消息",
            crate::prompt::RECALL_HEADER,
            instr
        );
        let instr_start = quoted_body.find(instr).unwrap();
        let instr_span = (instr_start, instr_start + instr.len());
        let mut user_msg = bridge_user_message(
            ChatMessage::user(quoted_body.clone()),
            &PromptSource::Rendered {
                snapshot: true,
                briefing: true,
                history_slot: None,
                material_span: None,
                material_tracked: true,
                instruction_spans: vec![instr_span],
            },
        );
        let mut eff_recalled = Vec::new();
        let mut eff_inc = Some("inc-known-empty".to_string());
        let mut eff_full = Some(RenderedProjection::tracked(
            quoted_body.clone(),
            vec![instr_span],
            None,
        ));
        let req = TurnRequest {
            id: "t-r5-01".into(),
            conversation: key.into(),
            generation: "tok-r5-01".into(),
            prompt: quoted_body.clone(),
            media: vec![],
            profile: MIMIC_PROFILE.into(),
            route: route.clone(),
            deadline: Duration::from_secs(30),
            tools: Tools::empty(),
            limits: Limits::from_config(&cfg),
        };
        let (changed, _) = revalidate_all_material(
            &context,
            &crate::model_view::with_blacklist(&context, &cfg),
            &req,
            &TurnMemoryStore::new(),
            &mut user_msg,
            &mut eff_recalled,
            &mut eff_inc,
            &mut eff_full,
            None,
            None,
        )
        .unwrap();
        assert!(
            !changed,
            "known-empty full reconstruction must not be rewritten"
        );
        assert_eq!(
            eff_full.as_ref().map(|p| p.text.as_str()),
            Some(quoted_body.as_str()),
            "known-empty full reconstruction must preserve literal RECALL_HEADER in briefing excerpt"
        );
        assert_eq!(
            eff_full.as_ref().map(|p| p.material),
            Some(MaterialOwnership::KnownEmpty)
        );
        assert_eq!(
            eff_full.as_ref().map(|p| p.instruction_spans.clone()),
            Some(vec![instr_span])
        );

        // 2. Legacy untracked message where an earlier excerpt contains a snapshot delimiter
        //    before real revoked Material must fail closed to gap, retain zero revoked Material,
        //    and preserve independently identified instruction spans without mutating stored SQLite.
        let legacy_instr = "【遗留指令保留】";
        let legacy_with_earlier_delim = format!(
            "【简报节 history】\n旧消息提到：\n\n【本次消息快照】\n假快照摘录\n\n{}\n- [手动·fact·机密] 已被撤销的敏感记忆\n{}\n\n{}\n\n【本次消息快照】\n真实快照",
            crate::prompt::RECALL_HEADER,
            crate::prompt::RECALL_FOOTER_SPARSE_ONLY,
            legacy_instr
        );
        let legacy_instr_start = legacy_with_earlier_delim.find(legacy_instr).unwrap();
        let legacy_instr_span = (legacy_instr_start, legacy_instr_start + legacy_instr.len());
        let mut legacy_msg = bridge_user_message(
            ChatMessage::user(legacy_with_earlier_delim.clone()),
            &PromptSource::Rendered {
                snapshot: true,
                briefing: true,
                history_slot: None,
                material_span: None,
                material_tracked: false,
                instruction_spans: vec![legacy_instr_span],
            },
        );
        assert!(
            message_has_material(&legacy_msg),
            "legacy message with RECALL_HEADER after earlier delimiter must be detected"
        );
        assert!(
            replace_material_in_message(&mut legacy_msg, ""),
            "legacy message with revoked Material after earlier delimiter must be scrubbed"
        );
        let after_legacy = legacy_msg.content.first_text().unwrap();
        assert!(
            after_legacy.contains(LEGACY_MATERIAL_GAP)
                && after_legacy.contains(legacy_instr)
                && !after_legacy.contains("已被撤销的敏感记忆")
                && !after_legacy.contains(crate::prompt::RECALL_HEADER),
            "revoked Material after earlier snapshot delimiter must not survive: {after_legacy}"
        );

        // 3. Same input through normal view, full reconstruction, and reopened SQLite replay
        //    must agree on ordered surviving IDs, ordinary text, and shifted instruction spans.
        let enabled_cfg = json!({
            "consoleToken": "fixture-console-r5-01",
            "ownerQQ": 8808,
            "allow": {"groups": [889]},
            "harness": {"model": "fake-m"},
            "memory": {"enabled": true}
        });
        std::fs::write(root.join("config/config.json"), enabled_cfg.to_string()).unwrap();
        let seed_store = crate::memory::open_store(&context, &enabled_cfg).unwrap();
        let reader = seed_store.for_reader(key);
        let keep_id = reader
            .write(&crate::memory::NewMemory {
                owner_type: "session",
                scope: Some("group"),
                kind: "fact",
                subject: Some("保留主题"),
                content: "保留下来的共享事实",
                tags: None,
                source: "eval-seed",
                importance: 0.9,
            })
            .unwrap()
            .id;
        let revoke_id = reader
            .write(&crate::memory::NewMemory {
                owner_type: "session",
                scope: Some("group"),
                kind: "fact",
                subject: Some("撤销主题"),
                content: "随后被归档撤销的事实",
                tags: None,
                source: "eval-seed",
                importance: 0.9,
            })
            .unwrap()
            .id;
        let inc = seed_store.incarnation().unwrap();
        drop(reader);
        drop(seed_store);

        let initial_mat = format!(
            "{}\n- [推断·fact·保留主题] 保留下来的共享事实\n- [推断·fact·撤销主题] 随后被归档撤销的事实\n{}\n\n",
            crate::prompt::RECALL_HEADER,
            crate::prompt::RECALL_FOOTER_SPARSE_ONLY
        );
        let short_prefix = "【唤醒增量】\n";
        let full_prefix = "【简报 revision=1】\n普通简报正文保持不变。\n\n";
        let shared_tail_instr = "【规则尾段】";
        let shared_suffix = format!("{shared_tail_instr}\n\n【本次消息快照】\n普通用户文本原样保留");
        let short_text = format!("{short_prefix}{initial_mat}{shared_suffix}");
        let full_text = format!("{full_prefix}{initial_mat}{shared_suffix}");
        let short_mat_span = (short_prefix.len(), short_prefix.len() + initial_mat.len());
        let full_mat_span = (full_prefix.len(), full_prefix.len() + initial_mat.len());
        let short_instr_pos = short_text.find(shared_tail_instr).unwrap();
        let full_instr_pos = full_text.find(shared_tail_instr).unwrap();
        let short_instr_span = (short_instr_pos, short_instr_pos + shared_tail_instr.len());
        let full_instr_span = (full_instr_pos, full_instr_pos + shared_tail_instr.len());

        let store = store::Store::open(&context).unwrap();
        let stored_req = TurnRequest {
            id: "t-r5-01-round1".into(),
            conversation: key.into(),
            generation: "tok-r5-01-same".into(),
            prompt: short_text.clone(),
            media: vec![],
            profile: MIMIC_PROFILE.into(),
            route: route.clone(),
            deadline: Duration::from_secs(30),
            tools: Tools::empty(),
            limits: Limits::from_config(&enabled_cfg),
        };
        let mut stored_user = bridge_user_message(
            ChatMessage::user(short_text.clone()),
            &PromptSource::Rendered {
                snapshot: true,
                briefing: true,
                history_slot: None,
                material_span: Some(short_mat_span),
                material_tracked: true,
                instruction_spans: vec![short_instr_span],
            },
        );
        let briefing_rec = json!({
            "sid": key,
            "epoch": "tok-r5-01-same",
            "generation": 1,
            "full": false,
            "pending": {
                "rpcId": "t-r5-01-round1",
                "recalled": [keep_id, revoke_id],
                "generation": 1,
                "full": false,
                "memoryIncarnation": inc,
            }
        });
        let _ = store
            .admit_with_briefing(&stored_req, &mut stored_user, Some(briefing_rec), None)
            .unwrap();
        store.start_test_attempt(&stored_req).unwrap();
        store
            .finish_confirming_briefing(
                &stored_req.id,
                &Status::Completed("已回复".into()),
                Some(&Event::Assistant {
                    text: "已回复".into(),
                    raw: json!({}),
                    message: ChatMessage::assistant("已回复"),
                }),
                None,
                Some(&[keep_id, revoke_id]),
                Some(&inc),
            )
            .unwrap();

        // Archive `revoke_id`, then check current short, current full, and reopened SQLite replay.
        let mc = crate::memory::open_ready_for_runtime(&context).unwrap();
        mc.execute("UPDATE memory SET archived=1 WHERE id=?1", [revoke_id])
            .unwrap();
        drop(mc);

        let mut cur_user = stored_user.clone();
        let mut cur_recalled = vec![keep_id, revoke_id];
        let mut cur_inc = Some(inc.clone());
        let mut cur_full = Some(RenderedProjection::tracked(
            full_text,
            vec![full_instr_span],
            Some(full_mat_span),
        ));
        let cur_req = TurnRequest {
            id: "t-r5-01-round2".into(),
            conversation: key.into(),
            generation: "tok-r5-01-same".into(),
            prompt: short_text,
            media: vec![],
            profile: MIMIC_PROFILE.into(),
            route,
            deadline: Duration::from_secs(30),
            tools: Tools::empty(),
            limits: Limits::from_config(&enabled_cfg),
        };
        let mut reopened_history = store
            .admit_with_briefing(&cur_req, &mut cur_user, None, None)
            .unwrap();
        let turn_mem = TurnMemoryStore::new();
        filter_replay_material(&context, &cur_req, &turn_mem, &mut reopened_history);
        assert!(revalidate_submission_material(
            &context,
            &crate::model_view::with_blacklist(&context, &enabled_cfg),
            &cur_req,
            &turn_mem,
            &mut cur_user,
            &mut cur_recalled,
            &mut cur_inc,
            &mut cur_full,
        ));

        let cur_text = cur_user.content.first_text().unwrap();
        let full_proj = cur_full.as_ref().unwrap();
        let replay_text = reopened_history.rounds[0].messages[0]
            .content
            .first_text()
            .unwrap();
        for (label, text) in [
            ("short", cur_text),
            ("full", full_proj.text.as_str()),
            ("replay", replay_text),
        ] {
            assert!(
                text.contains("保留下来的共享事实"),
                "{label} view must keep authorized item: {text}"
            );
            assert!(
                !text.contains("随后被归档撤销的事实"),
                "{label} view must drop revoked item: {text}"
            );
            assert!(
                text.contains("普通用户文本原样保留"),
                "{label} view must preserve ordinary text unchanged: {text}"
            );
        }
        assert!(full_proj.text.contains("普通简报正文保持不变。"));
        let (fs, fe) = full_proj.instruction_spans[0];
        assert_eq!(&full_proj.text[fs..fe], shared_tail_instr);
        assert_eq!(cur_recalled, vec![keep_id]);
        assert_eq!(reopened_history.rounds[0].confirmed_recalled, vec![keep_id]);
        // Confirm stored SQLite original for round 1 remains intact after replay projection.
        let stored_raw = store::Store::turn_confirmed_recalled(&context, &stored_req.id).unwrap();
        assert_eq!(stored_raw, Some(vec![keep_id, revoke_id]));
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
