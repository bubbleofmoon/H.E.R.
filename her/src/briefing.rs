//! Briefing assembly over the four Memory layers (GLOSSARY "Memory layers"), each with a budget.
//!
//! The briefing sections belong to Identity, Relationship or Conversation; the wake delta's automatic
//! recall is Material. Budgets are runtime configuration (`memory.layers`, read every wake) in estimated
//! tokens. Identity and Relationship are never cut: what they use beyond their own budgets comes out of
//! Material first, then Conversation. Conversation is cut to what is left from its last section backwards,
//! oldest line first; Material keeps the leading (best ranked) recalled items that fit. Sections outside the
//! layers (behaviour, tool and sending rules) are never cut or counted.

use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::runtime::RuntimeContext;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layer { Identity, Relationship, Conversation, Material }

impl Layer {
    pub const ALL: [Layer; 4] = [Layer::Identity, Layer::Relationship, Layer::Conversation, Layer::Material];
    pub fn name(self) -> &'static str {
        match self {
            Layer::Identity => "identity",
            Layer::Relationship => "relationship",
            Layer::Conversation => "conversation",
            Layer::Material => "material",
        }
    }
}

/// `memory.layers.*`: estimated tokens per layer and the most recalled items Material carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budgets {
    pub identity: usize,
    pub relationship: usize,
    pub conversation: usize,
    pub material: usize,
    pub material_items: usize,
}

impl Budgets {
    /// The memory layer budgets the settings registry resolves for this wake.
    pub fn from_cfg(cfg: &Value) -> Self {
        use crate::settings::{material_item_limit, LAYER_CONVERSATION, LAYER_IDENTITY, LAYER_MATERIAL, LAYER_RELATIONSHIP};
        Self {
            identity: LAYER_IDENTITY.integer(cfg) as usize,
            relationship: LAYER_RELATIONSHIP.integer(cfg) as usize,
            conversation: LAYER_CONVERSATION.integer(cfg) as usize,
            material: (LAYER_MATERIAL.integer(cfg) as usize).min(1_000),
            material_items: material_item_limit(cfg).min(5),
        }
    }
}

/// Estimated model tokens: one per non-ASCII character (Han text), one per four ASCII characters.
pub fn estimate_tokens(text: &str) -> usize {
    let ascii = text.chars().filter(|c| c.is_ascii()).count();
    text.chars().count() - ascii + ascii.div_ceil(4)
}

/// Items per layer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub identity: usize,
    pub relationship: usize,
    pub conversation: usize,
    pub material: usize,
}

impl Counts {
    pub fn get(&self, layer: Layer) -> usize {
        match layer {
            Layer::Identity => self.identity,
            Layer::Relationship => self.relationship,
            Layer::Conversation => self.conversation,
            Layer::Material => self.material,
        }
    }
    fn add(&mut self, layer: Layer, n: usize) {
        match layer {
            Layer::Identity => self.identity += n,
            Layer::Relationship => self.relationship += n,
            Layer::Conversation => self.conversation += n,
            Layer::Material => self.material += n,
        }
    }
    pub fn to_json(self) -> Value {
        Value::Object(Layer::ALL.iter().map(|l| (l.name().to_string(), json!(self.get(*l)))).collect())
    }
}

enum Body {
    /// Rendered back to back; each non-empty part is one item.
    Parts(Vec<String>),
    /// `(heading, lines)` groups (`render_groups`); each line is one item.
    Groups(Vec<(String, Vec<String>)>),
}

/// One briefing section and the layer it belongs to (`None`: a rule section, never cut or counted).
pub struct Section {
    name: &'static str,
    layer: Option<Layer>,
    body: Body,
}

impl Section {
    pub fn parts(name: &'static str, layer: Option<Layer>, parts: Vec<String>) -> Self {
        Section { name, layer, body: Body::Parts(parts) }
    }
    pub fn groups(name: &'static str, layer: Option<Layer>, groups: Vec<(String, Vec<String>)>) -> Self {
        Section { name, layer, body: Body::Groups(groups) }
    }
    fn render(&self) -> String {
        match &self.body {
            Body::Parts(parts) => parts.concat(),
            Body::Groups(groups) => render_groups(groups),
        }
    }
    fn items(&self) -> usize {
        match &self.body {
            Body::Parts(parts) => parts.iter().filter(|p| !p.is_empty()).count(),
            Body::Groups(groups) => groups.iter().map(|(_, lines)| lines.len()).sum(),
        }
    }
    /// Remove one item: the last non-empty part, or the first (oldest) line of the last non-empty group.
    fn cut_one(&mut self) -> bool {
        match &mut self.body {
            Body::Parts(parts) => match parts.iter_mut().rev().find(|p| !p.is_empty()) {
                Some(part) => { part.clear(); true }
                None => false,
            },
            Body::Groups(groups) => match groups.iter_mut().rev().find(|(_, lines)| !lines.is_empty()) {
                Some((_, lines)) => { lines.remove(0); true }
                None => false,
            },
        }
    }
}

/// Non-empty groups as `heading\nline\nline`, joined by a newline and closed by a blank line; nothing when empty.
pub fn render_groups(groups: &[(String, Vec<String>)]) -> String {
    let parts: Vec<String> = groups.iter().filter(|(_, lines)| !lines.is_empty())
        .map(|(head, lines)| std::iter::once(head.as_str()).chain(lines.iter().map(String::as_str)).collect::<Vec<_>>().join("\n"))
        .collect();
    if parts.is_empty() { String::new() } else { format!("{}\n\n", parts.join("\n")) }
}

/// The briefing sections after the budgets, with the items each layer injects and lost.
pub struct Assembly {
    pub sections: BTreeMap<&'static str, String>,
    /// Material is filled in by the caller once recall has run.
    pub counts: Counts,
    pub cut: Counts,
    /// What Identity and Relationship left of Material's budget.
    pub material_tokens: usize,
    /// Whole directory rows must fit what remains of Conversation.
    pub history_capacity: usize,
    pub material_items: usize,
}

/// Fit the actual formatted prefix. An optional hint must never displace a hit.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct MaterialFit {
    pub items: usize,
    pub tokens: usize,
    pub has_exact_history: bool,
}

#[derive(Default)]
pub(crate) struct FittedMaterial<'a> {
    pub block: String,
    pub recalled: Vec<i64>,
    offered: &'a [her_memory::Hit],
}

impl MaterialFit {
    #[cfg(test)]
    pub(crate) fn render<'a>(
        self,
        rows: &'a [her_memory::Hit],
        hint: (i64, &[String]),
        view: &Value,
    ) -> FittedMaterial<'a> {
        self.render_masked(rows, hint, view, |text| {
            crate::activity::mask_log_text(text, &[])
        })
    }

    pub(crate) fn render_masked<'a>(
        self,
        rows: &'a [her_memory::Hit],
        hint: (i64, &[String]),
        view: &Value,
        mask: impl Fn(&str) -> String,
    ) -> FittedMaterial<'a> {
        let items = crate::prompt::format_masked_recall_items(rows, view, &mask);
        let (block, recalled) = crate::prompt::render_recall_block_with_projection(
            rows,
            &items,
            self.items,
            self.tokens,
            hint,
            self.has_exact_history,
            view,
            mask,
            |text| crate::model_view::strip_from_model_text(text, view),
        );
        FittedMaterial {
            block,
            recalled,
            offered: rows,
        }
    }
}

pub fn assemble(mut sections: Vec<Section>, budgets: &Budgets) -> Assembly {
    let tokens = |sections: &[Section], layer: Layer| -> usize {
        sections.iter().filter(|s| s.layer == Some(layer)).map(|s| estimate_tokens(&s.render())).sum()
    };
    let over = tokens(&sections, Layer::Identity).saturating_sub(budgets.identity)
        + tokens(&sections, Layer::Relationship).saturating_sub(budgets.relationship);
    let from_material = over.min(budgets.material);
    let conversation_budget = budgets.conversation.saturating_sub(over - from_material);
    let mut cut = Counts::default();
    let order: Vec<usize> = (0..sections.len()).rev()
        .filter(|&i| sections[i].layer == Some(Layer::Conversation)).collect();
    for i in order {
        while tokens(&sections, Layer::Conversation) > conversation_budget && sections[i].cut_one() {
            cut.conversation += 1;
        }
    }
    let mut counts = Counts::default();
    for section in &sections {
        if let Some(layer) = section.layer { counts.add(layer, section.items()); }
    }
    Assembly {
        sections: sections.iter().map(|s| (s.name, s.render())).collect(),
        counts,
        cut,
        material_tokens: budgets.material - from_material,
        history_capacity: conversation_budget.saturating_sub(tokens(&sections, Layer::Conversation)),
        material_items: budgets.material_items,
    }
}

/// Failure during wake briefing assembly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BriefingError {
    /// An assigned persona core exceeded `Budgets.identity` or failed to load, and no
    /// owner-approved compact form is available.
    IdentityUnavailable(String),
    /// Any other briefing assembly error.
    Other(String),
}

impl BriefingError {
    pub(crate) fn into_message(self) -> String {
        match self {
            Self::IdentityUnavailable(msg) | Self::Other(msg) => msg,
        }
    }
}

impl std::fmt::Display for BriefingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::IdentityUnavailable(msg) | Self::Other(msg) => f.write_str(msg),
        }
    }
}

impl From<String> for BriefingError {
    fn from(msg: String) -> Self {
        Self::Other(msg)
    }
}

impl From<&str> for BriefingError {
    fn from(msg: &str) -> Self {
        Self::Other(msg.to_string())
    }
}

/// Identity is checked in every conversation; Relationship only in the owner's private chat until impression
/// cards exist (#26).
fn empty_protected(counts: &Counts, key: &str, cfg: &Value) -> Vec<Layer> {
    let mut empty = Vec::new();
    if counts.identity == 0 { empty.push(Layer::Identity); }
    if counts.relationship == 0
        && crate::config::owner_id(cfg).is_some_and(|id| id.matches_conversation(key))
    {
        empty.push(Layer::Relationship);
    }
    empty
}

static RAISED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

#[cfg(test)]
pub(crate) fn retains_runtime_for_test(context: &crate::runtime::RuntimeContext) -> bool {
    let prefix = format!("{}\n", context.runtime_root().display());
    RAISED
        .get()
        .is_some_and(|set| set.lock().unwrap().iter().any(|v| v.starts_with(&prefix)))
}

fn claim_alert_slot(
    context: &RuntimeContext,
    key: &str,
    sid: &str,
    epoch: &str,
    generation: u64,
    slot: &str,
) -> bool {
    let scope = context.runtime_root().to_string_lossy();
    context
        .with_cache(
            &RAISED,
            |local| &local.briefing,
            |raised| {
                if raised.len() >= 4096 {
                    raised.clear();
                }
                raised.insert(format!(
                    "{scope}\n{key}\n{sid}\n{epoch}\n{generation}\n{slot}"
                ))
            },
        )
        .unwrap_or(false)
}

/// Alert the owner when a protected layer injected nothing, once per conversation, session, epoch, generation and
/// layer in this process; returns the layers whose alert was attempted now.
pub fn alert_empty(context: &RuntimeContext, cfg: &Value, key: &str, sid: &str, epoch: &str, generation: u64, counts: &Counts) -> Vec<Layer> {
    alert_empty_with(context, cfg, key, sid, epoch, generation, counts, &|text, dedupe| crate::admin_alert::notify_memory(context, cfg, text, dedupe))
}

fn alert_empty_with(context: &RuntimeContext, cfg: &Value, key: &str, sid: &str, epoch: &str, generation: u64, counts: &Counts,
    notify: &dyn Fn(&str, &str) -> bool) -> Vec<Layer> {
    let mut alerted = Vec::new();
    for layer in empty_protected(counts, key, cfg) {
        if claim_alert_slot(context, key, sid, epoch, generation, layer.name()) {
            let (label, meaning) = if layer == Layer::Identity { ("身份", "自己是谁") } else { ("关系", "在和谁说话") };
            notify(&format!("会话 {key} 的简报没有注入任何{label}层内容，她可能不知道{meaning}。"),
                &format!("memory-layer-{}-{key}", layer.name()));
            alerted.push(layer);
        }
    }
    alerted
}

/// Alert the owner when an assigned persona cannot fit or load and has no approved compact form,
/// deduplicated per conversation, session, epoch, and generation.
pub(crate) fn alert_identity_unavailable(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    sid: &str,
    epoch: &str,
    generation: u64,
    detail: &str,
) -> bool {
    alert_identity_unavailable_with(
        context,
        key,
        sid,
        epoch,
        generation,
        detail,
        &|text, dedupe| crate::admin_alert::notify_memory(context, cfg, text, dedupe),
    )
}

pub(crate) fn alert_identity_unavailable_with(
    context: &RuntimeContext,
    key: &str,
    sid: &str,
    epoch: &str,
    generation: u64,
    detail: &str,
    notify: &dyn Fn(&str, &str) -> bool,
) -> bool {
    if !claim_alert_slot(context, key, sid, epoch, generation, "identity-unavailable") {
        return false;
    }
    let text = format!(
        "会话 {key} 的身份层人设无法加载或超出预算，且没有已批准的精简版人设，本轮回复已暂缓。（{detail}）"
    );
    notify(&text, &format!("memory-identity-unavailable-{key}"));
    true
}

/// Alert the owner when a post-compaction or post-rotation outgoing request missed the active
/// persona core/compact or forms of address, deduplicated per conversation, session, epoch, and generation.
pub(crate) fn alert_compaction_miss(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    sid: &str,
    epoch: &str,
    generation: u64,
    detail: &str,
) -> bool {
    if !claim_alert_slot(context, key, sid, epoch, generation, "compaction-audit") {
        return false;
    }
    let text = format!(
        "会话 {key} 在历史压缩或轮换后未能保留人设核心、身份称呼或管理员印象卡，已触发完整简报重发。（{detail}）"
    );
    crate::admin_alert::notify_memory(context, cfg, &text, &format!("memory-compaction-audit-{key}"));
    true
}

/// Error returned when the session, epoch, persona, or briefing generation changed while a wake
/// was assembled. Nothing was submitted; callers prepare once more without reporting a backend failure.
pub(crate) const WAKE_BRIEFING_CHANGED: &str =
    "wake session, epoch or briefing generation changed before submission";

/// Adapter seam for fetching the wake message snapshot packet.
pub(crate) trait WakeSnapshot {
    /// Fetch the raw (unredacted) snapshot packet (`None` when disabled or absent).
    /// Implementations must not re-read `model-text-blacklist.json`; the assembler
    /// applies the single-pass overlaid configuration when formatting.
    fn fetch(&self, key: &str, token: &str, turn_id: &str) -> Result<Option<Value>, String>;
}

/// Live runtime snapshot adapter calling the console's `/api/socialV2/wake-snapshot` route.
pub(crate) struct ConsoleHttpWakeSnapshot<'a> {
    pub context: &'a RuntimeContext,
    pub cfg: &'a Value,
}

impl WakeSnapshot for ConsoleHttpWakeSnapshot<'_> {
    fn fetch(&self, key: &str, token: &str, turn_id: &str) -> Result<Option<Value>, String> {
        crate::qq_tools::fetch_wake_snapshot_packet(self.context, self.cfg, key, token, turn_id)
    }
}

/// Deterministic in-memory snapshot adapter for unit and seam tests (zero TCP sockets).
#[cfg(test)]
pub(crate) struct InMemoryWakeSnapshot<'a> {
    source: InMemorySnapshotSource<'a>,
}

#[cfg(test)]
enum InMemorySnapshotSource<'a> {
    Fixed(Result<Option<Value>, String>),
    Runtime {
        context: &'a RuntimeContext,
        cfg: &'a Value,
    },
}

#[cfg(test)]
impl<'a> InMemoryWakeSnapshot<'a> {
    pub fn fixed(packet: Result<Option<Value>, String>) -> Self {
        Self {
            source: InMemorySnapshotSource::Fixed(packet),
        }
    }

    pub fn empty() -> Self {
        Self::fixed(Ok(None))
    }

    pub fn from_runtime(context: &'a RuntimeContext, cfg: &'a Value) -> Self {
        Self {
            source: InMemorySnapshotSource::Runtime { context, cfg },
        }
    }
}

#[cfg(test)]
impl WakeSnapshot for InMemoryWakeSnapshot<'_> {
    fn fetch(&self, key: &str, _token: &str, _turn_id: &str) -> Result<Option<Value>, String> {
        match &self.source {
            InMemorySnapshotSource::Fixed(result) => result.clone(),
            InMemorySnapshotSource::Runtime { context, cfg } => {
                let conv = crate::conversation_state::ConversationState::for_runtime(context)
                    .read_optional_document()
                    .map_err(|(_, e)| e)?
                    .conversation(key)
                    .unwrap_or_default();
                Ok(crate::wake_snapshot::build_wake_snapshot_conv(
                    context, cfg, key, &conv,
                ))
            }
        }
    }
}

/// Read-only preview snapshot adapter: computes the snapshot packet in memory without
/// granting tool read receipts or mutating briefing state.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct PreviewWakeSnapshot<'a> {
    pub context: &'a RuntimeContext,
    pub cfg: &'a Value,
    pub conversation: Option<&'a crate::conversation_state::Conversation>,
}

impl WakeSnapshot for PreviewWakeSnapshot<'_> {
    fn fetch(&self, key: &str, _token: &str, _turn_id: &str) -> Result<Option<Value>, String> {
        let owned;
        let conv = match self.conversation {
            Some(c) => c,
            None => {
                owned = crate::conversation_state::ConversationState::for_runtime(self.context)
                    .read_optional_document()
                    .map_err(|(_, e)| e)?
                    .conversation(key)
                    .unwrap_or_default();
                &owned
            }
        };
        Ok(crate::wake_snapshot::build_wake_snapshot_conv(
            self.context,
            self.cfg,
            key,
            conv,
        ))
    }
}

/// Inputs for live or in-memory wake briefing assembly.
pub(crate) struct WakeRequest<'a> {
    pub context: &'a RuntimeContext,
    pub cfg: &'a Value,
    pub key: &'a str,
    pub sid: &'a str,
    pub alert_epoch: &'a str,
    pub token: &'a str,
    pub turn_id: &'a str,
    pub receipt_id: &'a str,
    pub reason: &'a str,
    pub prebuilt: &'a str,
    pub include_token: bool,
    pub snapshot: &'a dyn WakeSnapshot,
    pub memory_store: Option<&'a crate::harness::TurnMemoryStore>,
}

/// Inputs for a side-effect-free prompt/recall preview.
pub(crate) struct WakePreviewRequest<'a> {
    pub context: &'a RuntimeContext,
    pub cfg: &'a Value,
    pub key: &'a str,
    pub reason: &'a str,
    pub prebuilt: &'a str,
    pub conversation: Option<&'a crate::conversation_state::Conversation>,
    pub include_token: bool,
    pub redact_model_view: bool,
    pub snapshot: &'a dyn WakeSnapshot,
    pub recall_store: Option<&'a crate::harness::TurnMemoryStore>,
}

/// Assembled wake briefing or preview output.
#[derive(Debug)]
pub(crate) struct AssembledWake {
    #[cfg(test)]
    pub record: Value,
    pub text: String,
    full_prompt: Option<crate::harness::RenderedProjection>,
    pub has_snapshot: bool,
    pub history_slot: crate::harness::history::index::Slot,
    pub instruction_spans: Vec<(usize, usize)>,
    pub relationships: Vec<crate::harness::RelationshipSpan>,
    pub impression_speakers: Vec<(String, String)>,
    pub relationship_reads: RelationshipReads,
    /// Exact UTF-8 byte span of the injected Material recall block inside `text`.
    pub material_span: Option<(usize, usize)>,
    pub recalled: Vec<i64>,
    pub recall_block: String,
    pub material_fit: MaterialFit,
    pub layers: Counts,
    pub cut: Counts,
    #[cfg_attr(not(test), allow(dead_code))]
    pub alerted: Vec<Layer>,
    /// Briefing generation index active when this wake assembled.
    #[cfg_attr(not(test), allow(dead_code))]
    pub generation: u64,
    /// Whether this assembly emitted a full briefing instead of a delta.
    #[cfg_attr(not(test), allow(dead_code))]
    pub full: bool,
    /// Recall execution path taken within the Wake budget.
    pub recall_path: her_memory::RecallPath,
    /// Measured Wake recall duration in nanoseconds.
    pub wake_elapsed_ns: u64,
    /// Whether the total Wake recall phase exceeded `WAKE_RECALL_BUDGET`.
    pub wake_deadline_exceeded: bool,
    /// Database incarnation observed during Wake snapshot preparation.
    #[cfg_attr(not(test), allow(dead_code))]
    pub memory_incarnation: Option<String>,
}

impl AssembledWake {
    /// Keep ownership and instruction offsets together during full reconstruction.
    pub(crate) fn full_projection(&self) -> Option<crate::harness::RenderedProjection> {
        self.full_prompt.clone()
    }
}

/// Evidence for the disposable evaluator only. A missed read need not abort a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RelationshipMiss {
    Assembly,
    MissingPlan,
    Delivery,
    Audit,
    History,
    MissingPlanAbort,
}

impl RelationshipMiss {
    pub(crate) fn aborts(self) -> bool {
        matches!(self, Self::Delivery | Self::Audit | Self::History | Self::MissingPlanAbort)
    }
}

/// Keep read provenance with the exact in-memory projection, never its persisted hashes.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct RelationshipReads {
    pub impressions_error: bool,
    pub impressions_affinity_error: bool,
    pub shared_history_error: bool,
}

impl RelationshipReads {
    const UNAVAILABLE: Self = Self {
        impressions_error: true,
        impressions_affinity_error: false,
        shared_history_error: true,
    };
}

struct CoreAssembly {
    relationship_reads: RelationshipReads,
    impression_speakers: Vec<(String, String)>,
    current: crate::harness::RenderedProjection,
    full_prompt: Option<crate::harness::RenderedProjection>,
    has_snapshot: bool,
    history_slot: crate::harness::history::index::Slot,
    recall: WakeRecallOutcome,
    layers: Counts,
    cut: Counts,
    revision: String,
    hashes: BTreeMap<&'static str, String>,
    carried: Vec<i64>,
    delivery_cfg: Value,
    admit_ai_through_seq: i64,
    crisis_through_seq: i64,
    crisis_alert: Option<crate::rules::CrisisMatch>,
}

impl CoreAssembly {
    fn into_wake(
        self,
        _record: &Value,
        delivery: &crate::briefing_delivery::WakePlan,
        alerted: Vec<Layer>,
    ) -> AssembledWake {
        AssembledWake {
            #[cfg(test)]
            record: _record.clone(),
            text: self.current.text,
            full_prompt: self.full_prompt,
            has_snapshot: self.has_snapshot,
            history_slot: self.history_slot,
            instruction_spans: self.current.instruction_spans,
            relationships: self.current.relationships,
            impression_speakers: self.impression_speakers,
            relationship_reads: self.relationship_reads,
            material_span: self.current.material.span(),
            recalled: self.recall.recalled,
            recall_block: self.recall.recall_block,
            material_fit: self.recall.material_fit,
            layers: self.layers,
            cut: self.cut,
            alerted,
            generation: delivery.generation,
            full: delivery.full,
            recall_path: self.recall.recall_path,
            wake_elapsed_ns: self.recall.wake_elapsed_ns,
            wake_deadline_exceeded: self.recall.wake_deadline_exceeded,
            memory_incarnation: self.recall.memory_incarnation,
        }
    }
}

/// Outcome of bounded sparse-first / optional dense Wake Material recall.
pub(crate) struct WakeRecallOutcome {
    pub recall_block: String,
    pub material_fit: MaterialFit,
    pub recalled: Vec<i64>,
    pub offered: usize,
    pub recall_path: her_memory::RecallPath,
    pub wake_elapsed_ns: u64,
    pub wake_deadline_exceeded: bool,
    pub briefing_generation: u64,
    pub persona: Option<String>,
    pub memory_incarnation: Option<String>,
}

impl WakeRecallOutcome {
    /// The ChatOnly caller owns the handoff. Include queue and join time, and
    /// report failure even when the worker could not return an observation.
    pub(crate) fn finish_chatonly(
        context: &RuntimeContext,
        started: Instant,
        result: Result<Self, &'static str>,
    ) -> Self {
        let mut outcome = match result {
            Ok(outcome) => outcome,
            Err(reason) => {
                crate::safe_eprintln!("[turn] ChatOnly Material omitted ({reason})");
                Self::omitted(her_memory::RecallPath::SparseUnavailable)
            }
        };
        outcome.finish(context, WakeClock::new(started));
        outcome
    }

    fn omitted(recall_path: her_memory::RecallPath) -> Self {
        Self {
            recall_block: String::new(),
            material_fit: MaterialFit::default(),
            recalled: Vec::new(),
            offered: 0,
            recall_path,
            wake_elapsed_ns: 0,
            wake_deadline_exceeded: false,
            briefing_generation: 0,
            persona: None,
            memory_incarnation: None,
        }
    }

    /// Observe usable output, including both prompt variants. Return whether a late
    /// selection must be stripped from already rendered copies.
    fn finish(&mut self, context: &RuntimeContext, clock: WakeClock) -> bool {
        let elapsed = clock.started.elapsed();
        self.wake_elapsed_ns = elapsed.as_nanos().min(u64::MAX as u128) as u64;
        self.wake_deadline_exceeded = elapsed > WAKE_RECALL_BUDGET;
        let discard = self.wake_deadline_exceeded && !self.recall_block.is_empty();
        if self.wake_deadline_exceeded {
            self.recall_path = her_memory::RecallPath::SparseTimeout;
            self.recall_block.clear();
            self.recalled.clear();
        }
        if let Some(shadow) = &context.shadow {
            shadow.record_wake_telemetry(
                self.wake_elapsed_ns,
                self.wake_deadline_exceeded,
                self.recall_path.clone(),
                estimate_tokens(&self.recall_block),
                self.recalled.len(),
            );
        }
        discard
    }
}

pub(crate) const WAKE_RECALL_BUDGET: Duration = Duration::from_millis(250);

/// All cutoffs are measured from admission, including time in the blocking pool.
/// History leaves time for independent sparse retrieval. All store reads and dense
/// inference leave time for fallback, formatting and handoff to the caller.
#[derive(Clone, Copy)]
struct WakeClock {
    started: Instant,
    deadline: Instant,
}

impl WakeClock {
    fn new(started: Instant) -> Self {
        Self {
            started,
            deadline: started + WAKE_RECALL_BUDGET,
        }
    }

    fn history(self) -> Instant {
        self.deadline - Duration::from_millis(100)
    }

    fn search(self) -> Instant {
        self.deadline - Duration::from_millis(40)
    }

    // A timed wait can resume a scheduler tick late. Keep another 25 ms
    // between optional completion and the outer handoff timer.
    fn dense(self) -> Instant {
        self.deadline - Duration::from_millis(50)
    }

    fn handoff(self) -> tokio::time::Instant {
        (self.deadline - Duration::from_millis(25)).into()
    }
}

#[derive(Default)]
struct WakeCues {
    credentials: Option<crate::harness::store::verbatim::Credentials>,
    query: crate::prompt::WakeRecallQuery,
    directory: crate::harness::history::index::Collected,
    failure: Option<her_memory::RecallPath>,
}

impl WakeCues {
    fn unavailable(path: her_memory::RecallPath) -> Self {
        Self {
            failure: Some(path),
            ..Self::default()
        }
    }
}

/// Inputs confirmed for this assembly only. A later preview publication and a
/// later model submission each obtain their own current read.
#[derive(Default)]
struct WakeInputs<'a> {
    history: Option<crate::harness::store::WakeHistory>,
    social: Option<&'a crate::conversation_state::SocialDocument>,
}

fn wake_cues(
    context: &RuntimeContext,
    view: &Value,
    conv: &crate::conversation_state::Conversation,
    key: &str,
    generation: &str,
    mode: crate::prompt::WakeInputMode<'_>,
    inputs: WakeInputs<'_>,
    clock: WakeClock,
) -> WakeCues {
    use crate::harness::store::verbatim::read::Reader;
    let deadline = clock.history();
    let reader = match Reader::for_wake(
        context, key, view, Some(deadline), inputs.history, inputs.social,
    ) {
        Ok(reader) => reader,
        Err(err) => {
            let failure = if Instant::now() >= deadline {
                her_memory::RecallPath::SparseTimeout
            } else {
                classify_store_error(&err)
            };
            if let Some(shadow) = &context.shadow {
                shadow.failed_read("history reader");
            }
            return WakeCues::unavailable(failure);
        }
    };
    let query = if view.pointer("/memory/enabled") == Some(&Value::Bool(false)) {
        crate::prompt::WakeRecallQuery::default()
    } else {
        crate::prompt::build_wake_recall_query_within(
            conv,
            generation,
            mode,
            Some(deadline),
            &reader,
        )
    };
    if Instant::now() >= deadline && query.sparse_query.is_empty() && query.dense_query.is_empty() {
        if let Some(shadow) = &context.shadow {
            shadow.failed_read("history cues");
        }
        return WakeCues::unavailable(her_memory::RecallPath::SparseTimeout);
    }
    let directory = if matches!(mode, crate::prompt::WakeInputMode::Conversation)
        && Instant::now() < deadline
    {
        let result = crate::harness::history::index::collect(&reader, view, Some(deadline));
        // Never publish an interrupted prefix or consume the sparse reserve.
        if Instant::now() >= deadline {
            Default::default()
        } else {
            match result {
                Ok(directory) => directory,
                Err(err) => {
                    if let Some(shadow) = &context.shadow {
                        shadow.failed_read("history directory");
                    }
                    return WakeCues::unavailable(classify_store_error(&err));
                }
            }
        }
    } else {
        Default::default()
    };
    WakeCues {
        credentials: Some(reader.into_credentials()),
        query,
        directory,
        failure: None,
    }
}

/// A Shadow reference owns separately scored rows. Both selections can be
/// fitted after the scoped SQLite handle and restore gate have been released.
struct WakeSparseSnapshot {
    candidate: her_memory::SparseSnapshot,
    reference: Option<Result<Vec<her_memory::Hit>, String>>,
}

struct InitialWakeMemoryData {
    impression_groups: crate::prompt::Impressions,
    shared_history_groups: Vec<(String, Vec<String>)>,
    proactive_target: Option<String>,
    observed_incarnation: Option<String>,
    sparse_snapshot: Option<WakeSparseSnapshot>,
    index_hint: (i64, Vec<String>),
    recall_error: Option<her_memory::RecallPath>,
}

fn dense_enabled_for_wake(
    context: &RuntimeContext,
    cfg: &Value,
    recall_cfg: &her_memory::RecallConfig,
) -> Option<her_memory::DenseModel> {
    if cfg
        .get("memory")
        .and_then(|m| m.get("enabled"))
        .and_then(Value::as_bool)
        == Some(false)
    {
        return None;
    }
    let (_, dense_channel) = recall_cfg.channel_policy();
    if !dense_channel {
        return None;
    }
    crate::memory::dense_model_for_wake(context)
}

fn classify_store_error(err: &str) -> her_memory::RecallPath {
    if err.contains("budget expired")
        || err.contains("timed out")
        || err.contains("restore is in progress")
    {
        her_memory::RecallPath::SparseTimeout
    } else {
        her_memory::RecallPath::SparseUnavailable
    }
}

fn map_dense_unavailable(reason: her_memory::DenseUnavailableReason) -> her_memory::DenseFallbackReason {
    match reason {
        her_memory::DenseUnavailableReason::Busy => her_memory::DenseFallbackReason::Busy,
        her_memory::DenseUnavailableReason::DeadlineExceeded => {
            her_memory::DenseFallbackReason::DeadlineExceeded
        }
        her_memory::DenseUnavailableReason::Unavailable => {
            her_memory::DenseFallbackReason::Unavailable
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn finish_wake_recall_after_snapshot(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    wake_query: &crate::prompt::WakeRecallQuery,
    recall_cfg: &her_memory::RecallConfig,
    top_k: usize,
    observed_incarnation: Option<String>,
    sparse_snapshot: Option<WakeSparseSnapshot>,
    index_hint: (i64, Vec<String>),
    recall_error: Option<her_memory::RecallPath>,
    fit: MaterialFit,
    credentials: Option<crate::harness::store::verbatim::Credentials>,
    mut selection: Option<&mut Vec<her_memory::Hit>>,
    clock: WakeClock,
) -> WakeRecallOutcome {
    let mask_text =
        |text: &str,
         view: &Value,
         credentials: Option<&crate::harness::store::verbatim::Credentials>| {
            match credentials {
                Some(credentials) => credentials.mask_for_view(text, view),
                None => crate::activity::mask_log_text(text, &[]),
            }
        };
    let mask = |text: &str| mask_text(text, cfg, credentials.as_ref());
    let sparse_snapshot = sparse_snapshot.map(|snapshot| {
        if let (Some(shadow), Some(reference)) = (&context.shadow, snapshot.reference) {
            let baseline = reference.map(|mut rows| {
                let kept = fit
                    .render_masked(&rows, (index_hint.0, &index_hint.1), cfg, mask)
                    .recalled
                    .len();
                rows.truncate(kept);
                rows
            });
            #[cfg(test)]
            tests::SHADOW_BASELINE.with(|slot| {
                if let Some(inspect) = slot.take() {
                    inspect(&baseline);
                }
            });
            shadow.record_sparse_baseline_result(wake_query.sparse_query.clone(), baseline);
        }
        snapshot.candidate
    });
    if sparse_snapshot.is_none() && recall_error.is_none() {
        if let Some(shadow) = &context.shadow {
            shadow.record_sparse_baseline_result(String::new(), Ok(Vec::new()));
        }
    }
    let mut record_done = |material: FittedMaterial<'_>,
                           recall_path: her_memory::RecallPath,
                           incarnation: Option<String>| {
        let FittedMaterial {
            block,
            recalled,
            offered,
        } = material;
        if let Some(selected) = selection.as_deref_mut() {
            selected.extend_from_slice(&offered[..recalled.len()]);
        }
        WakeRecallOutcome {
            recall_block: block,
            material_fit: fit,
            recalled,
            offered: offered.len(),
            recall_path,
            wake_elapsed_ns: 0,
            wake_deadline_exceeded: false,
            briefing_generation: 0,
            persona: None,
            memory_incarnation: incarnation,
        }
    };

    if cfg
        .get("memory")
        .and_then(|m| m.get("enabled"))
        .and_then(Value::as_bool)
        == Some(false)
    {
        return record_done(
            FittedMaterial::default(),
            her_memory::RecallPath::DenseFallback(her_memory::DenseFallbackReason::Disabled),
            None,
        );
    }

    if let Some(err_path) = recall_error {
        return record_done(FittedMaterial::default(), err_path, None);
    }

    let hint_ref = (index_hint.0, index_hint.1.as_slice());
    let Some(snapshot) = sparse_snapshot else {
        return record_done(
            FittedMaterial::default(),
            her_memory::RecallPath::VerifiedEmpty,
            observed_incarnation,
        );
    };
    let snap_incarnation = (!snapshot.incarnation.is_empty())
        .then(|| snapshot.incarnation.clone())
        .or(observed_incarnation);

    let snapshot = std::sync::Arc::new(snapshot);
    let sparse = fit.render_masked(&snapshot.fallback, hint_ref, cfg, mask);

    if !snapshot.eligible || wake_query.dense_query.trim().is_empty() {
        let path = if sparse.recalled.is_empty() {
            her_memory::RecallPath::VerifiedEmpty
        } else {
            her_memory::RecallPath::SparseSuccess
        };
        return record_done(sparse, path, snap_incarnation);
    }

    let Some(model) = dense_enabled_for_wake(context, cfg, recall_cfg) else {
        let (_, dense_channel) = recall_cfg.channel_policy();
        let reason = if dense_channel {
            her_memory::DenseFallbackReason::NotConfigured
        } else {
            her_memory::DenseFallbackReason::Disabled
        };
        return record_done(
            sparse,
            her_memory::RecallPath::DenseFallback(reason),
            snap_incarnation,
        );
    };

    let dense_deadline = clock.dense();
    if std::time::Instant::now() >= dense_deadline {
        return record_done(
            sparse,
            her_memory::RecallPath::DenseFallback(
                her_memory::DenseFallbackReason::DeadlineExceeded,
            ),
            snap_incarnation,
        );
    }

    // The caller keeps the fitted sparse answer. The model's single permit
    // covers the optional reader, ranking, close and fit, even on timeout.
    let Ok(lease) = crate::eval::shadow::ShadowCapture::reader_lease(context) else {
        return record_done(
            sparse,
            her_memory::RecallPath::DenseFallback(her_memory::DenseFallbackReason::Unavailable),
            snap_incarnation,
        );
    };
    let reader_context = context.clone();
    let reader_view = cfg.clone();
    let reader_key = key.to_owned();
    let reader_snapshot = snapshot.clone();
    let config = *recall_cfg;
    let completion = model.try_start_query_with(
        crate::memory::model_resources(context),
        wake_query.dense_query.clone(),
        dense_deadline,
        move |(fingerprint, query_vec)| {
            let _lease = lease;
            use her_memory::DenseFallbackReason::{DeadlineExceeded, Unavailable};
            let store = crate::memory::open_read_only_for_wake(
                &reader_context,
                &reader_view,
                dense_deadline,
            )
            .map_err(|error| {
                if error.contains("budget expired") || error.contains("timed out") {
                    DeadlineExceeded
                } else {
                    Unavailable
                }
            })?;
            let rows = her_memory::complete_hybrid_from_snapshot_within(
                &store.for_reader(&reader_key),
                &reader_snapshot,
                &query_vec,
                &fingerprint,
                top_k,
                &config,
                Some(dense_deadline),
            )
            .map_err(|_| Unavailable)??;
            drop(store);
            if Instant::now() >= dense_deadline {
                return Err(DeadlineExceeded);
            }
            let FittedMaterial {
                block, recalled, ..
            } = fit.render_masked(&rows, (index_hint.0, &index_hint.1), &reader_view, |text| {
                mask_text(text, &reader_view, credentials.as_ref())
            });
            Ok((block, recalled, rows))
        },
    );
    let selected = completion
        .and_then(|pending| pending.recv_before(dense_deadline))
        .map_err(map_dense_unavailable)
        .flatten();
    match selected {
        Ok((block, recalled, rows)) => {
            let path = if recalled.is_empty() && sparse.recalled.is_empty() {
                her_memory::RecallPath::VerifiedEmpty
            } else {
                her_memory::RecallPath::HybridSuccess
            };
            record_done(
                FittedMaterial {
                    block,
                    recalled,
                    offered: &rows,
                },
                path,
                snap_incarnation,
            )
        }
        Err(reason) => record_done(
            sparse,
            her_memory::RecallPath::DenseFallback(reason),
            snap_incarnation,
        ),
    }
}

fn run_bounded_sql<T>(
    conn: &rusqlite::Connection,
    deadline: std::time::Instant,
    op: impl FnOnce() -> T,
) -> Result<T, String> {
    her_memory::run_sql_within(conn, deadline, op).map_err(str::to_string)
}

fn sql_deadline_error(err: &rusqlite::Error) -> &'static str {
    if matches!(
        err,
        rusqlite::Error::SqliteFailure(e, _)
            if e.code == rusqlite::ErrorCode::OperationInterrupted
    ) {
        "memory wake budget expired"
    } else {
        "sparse recall failed"
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_wake_snapshot_on_store(
    context: &RuntimeContext,
    store: &crate::memory::MemoryStore,
    key: &str,
    wake_query: &crate::prompt::WakeRecallQuery,
    top_k: usize,
    held: &[i64],
    recall_cfg: &mut her_memory::RecallConfig,
    want_dense: bool,
    deadline: std::time::Instant,
) -> Result<(Option<WakeSparseSnapshot>, (i64, Vec<String>), Option<her_memory::RecallPath>), String> {
    if wake_query.sparse_query.is_empty() && wake_query.dense_query.is_empty() {
        return Ok((None, (0, Vec::new()), None));
    }
    let reader = store.for_reader(key);
    // Use one expiry boundary for this hint, sparse snapshot and detached
    // dense completion. Shadow already supplied its own reference time.
    let now = *recall_cfg
        .reference_now_ms
        .get_or_insert_with(crate::prompt::now_ms);
    let hint = run_bounded_sql(store.conn(), deadline, || {
        match crate::memory::index_hint_within(&reader, &[], 8, now, Some(deadline)) {
            Ok(h) => Ok(h),
            Err(rusqlite::Error::SqliteFailure(code, _))
                if code.code == rusqlite::ErrorCode::OperationInterrupted =>
            {
                Err("memory wake budget expired".to_string())
            }
            Err(_) => Err("memory index hint unavailable".to_string()),
        }
    })??;
    #[cfg(test)]
    let deadline = if context.shadow.as_ref().is_some_and(|arm| {
        arm.expire_sparse.swap(false, std::sync::atomic::Ordering::Relaxed)
    }) {
        Instant::now() - Duration::from_millis(1)
    } else {
        deadline
    };
    let snap_res = run_bounded_sql(store.conn(), deadline, || {
        her_memory::prepare_sparse_snapshot_within(
            &reader,
            &wake_query.sparse_query,
            top_k,
            held,
            recall_cfg,
            want_dense,
            Some(deadline),
        )
    })?;
    match snap_res {
        Ok(candidate) => {
            let reference = context.shadow.as_ref().map(|_| {
                // Run the independently configured sparse scorer on the same reader.
                // No model, cached candidate rows or fresh time allowance participates.
                let base_cfg = her_memory::RecallConfig {
                    reference_now_ms: Some(now),
                    ..her_memory::RecallConfig::default()
                };
                run_bounded_sql(store.conn(), deadline, || {
                    her_memory::recall_with_config(
                        &reader,
                        &wake_query.sparse_query,
                        None,
                        None,
                        top_k,
                        held,
                        &base_cfg,
                    )
                })?
                .map_err(|_| "independent shadow sparse recall failed".to_string())
            });
            Ok((Some(WakeSparseSnapshot { candidate, reference }), hint, None))
        }
        Err(ref err) if sql_deadline_error(err) == "memory wake budget expired" => {
            Err("memory wake budget expired".to_string())
        }
        Err(_) => Ok((None, hint, Some(her_memory::RecallPath::SparseUnavailable))),
    }
}

/// A shared turn provider grants write access only to the admitted live Wake.
/// Preview and ChatOnly always use a fresh non-creating reader on the same clock.
enum WakeStore<'a> {
    Live(Option<&'a crate::harness::TurnMemoryStore>),
    ReadOnly,
    MissingPlan,
}

fn with_wake_store_within<T>(
    context: &RuntimeContext,
    cfg: &Value,
    access: WakeStore<'_>,
    deadline: std::time::Instant,
    on_store: impl FnOnce(&crate::memory::MemoryStore) -> Result<T, String>,
    on_absent: impl FnOnce() -> T,
) -> Result<T, String> {
    if std::time::Instant::now() >= deadline {
        return Err("memory wake budget expired".into());
    }
    let store = match access {
        WakeStore::MissingPlan => return Ok(on_absent()),
        WakeStore::Live(Some(provider)) => {
            return provider.with_store_within(context, cfg, deadline, on_store)?;
        }
        _ if !crate::memory::db_exists_for_runtime(context)? => return Ok(on_absent()),
        WakeStore::Live(None) => crate::memory::open_store_within(context, cfg, deadline)?,
        WakeStore::ReadOnly => crate::memory::open_read_only_for_wake(context, cfg, deadline)?,
    };
    on_store(&store)
}

fn wake_incarnation(
    store: &crate::memory::MemoryStore,
    deadline: std::time::Instant,
) -> Result<String, String> {
    run_bounded_sql(store.conn(), deadline, || store.incarnation())?
        .map_err(|err| sql_deadline_error(&err).to_string())
        .and_then(|value| {
            if value.is_empty() {
                Err("memory store identity unavailable".into())
            } else {
                Ok(value)
            }
        })
}

/// Bound both queued and running optional reads. Each job holds its permit
/// until its blocking closure exits, including after a caller timeout.
static CHAT_READS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

pub(crate) async fn chatonly_recall(
    context: RuntimeContext,
    cfg: Value,
    key: String,
    generation: String,
    prompt: crate::chat::Prompt,
    started: Instant,
) -> Result<WakeRecallOutcome, &'static str> {
    let timeout = || WakeRecallOutcome::omitted(her_memory::RecallPath::SparseTimeout);
    let Ok(permit) = CHAT_READS.try_acquire() else {
        return Ok(WakeRecallOutcome::omitted(
            her_memory::RecallPath::SparseUnavailable,
        ));
    };
    let clock = WakeClock::new(started);
    let lease = crate::eval::shadow::ShadowCapture::reader_lease(&context)?;
    let mut worker = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let _lease = lease;
        if Instant::now() >= clock.history() {
            return Ok(timeout());
        }
        let social = crate::conversation_state::ConversationState::for_runtime(&context)
            .read_optional_document()
            .map_err(|_| "social state unavailable")?;
        let conv = social.conversation(&key).unwrap_or_default();
        Ok(build_chatonly_material(
            &context,
            &cfg,
            &key,
            &generation,
            &conv,
            &prompt,
            started,
        ))
    });
    match tokio::time::timeout_at(clock.handoff(), &mut worker).await {
        Ok(result) => result.map_err(|_| "recall worker stopped")?,
        Err(_) => {
            // Abort a queued job. A started job finishes its scoped reads on
            // the original clock and releases its permit in the worker.
            worker.abort();
            Ok(timeout())
        }
    }
}

/// Prepare Material in the blocking worker. The receiving task calls
/// `WakeRecallOutcome::finish_chatonly` before using the selection.
pub(crate) fn build_chatonly_material(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    generation: &str,
    conv: &crate::conversation_state::Conversation,
    prompt: &crate::chat::Prompt,
    wake_started: std::time::Instant,
) -> WakeRecallOutcome {
    let clock = WakeClock::new(wake_started);
    let wake_deadline = clock.search();
    let Ok(view) = crate::model_view::with_blacklist_checked(context, cfg) else {
        return WakeRecallOutcome::omitted(her_memory::RecallPath::SparseUnavailable);
    };
    let budgets = Budgets::from_cfg(&view);
    let assembly = assemble(Vec::new(), &budgets);
    let (history, mut prior) = match crate::harness::store::WakeHistory::with_plan(
        context, key, generation, clock.history(),
    ) {
        Ok(result) => result,
        Err(err) => return WakeRecallOutcome::omitted(classify_store_error(&err)),
    };
    let WakeCues {
        credentials,
        query: wake_query,
        failure: mut recall_error,
        ..
    } = wake_cues(
        context,
        &view,
        conv,
        key,
        generation,
        crate::prompt::WakeInputMode::ChatOnly {
            messages: &[prompt.raw_text()],
            sender: prompt.group_sender().filter(|_| key.starts_with("group:")),
            affixes: prompt.input_affixes(),
        },
        WakeInputs {
            history: Some(history),
            social: None,
        },
        clock,
    );
    let has_exact_history = wake_query.has_eligible_checkpoint;
    let mut recall_cfg = context
        .shadow
        .as_ref()
        .map_or_else(her_memory::RecallConfig::default, |s| s.recall_config());
    let memory_enabled = view
        .pointer("/memory/enabled")
        .and_then(Value::as_bool)
        != Some(false);
    let top_k = crate::prompt::recall_top_k(&view);
    let want_dense = dense_enabled_for_wake(context, &view, &recall_cfg).is_some();

    let mut observed_incarnation = None;
    let mut sparse_snapshot = None;
    let mut index_hint = (0, Vec::new());
    let mut briefing_gen = 0u64;
    let mut held = Vec::new();
    let current_persona = if let Some(rec) = prior.as_mut() {
        let persona = apply_persona_bump(context, key, rec);
        let plan = crate::briefing_delivery::plan(rec);
        briefing_gen = plan.generation;
        held = plan.held;
        persona
    } else {
        crate::persona::briefing_identity(context, key)
    };
    if memory_enabled && recall_error.is_none() {
        let result = with_wake_store_within(
            context,
            &view,
            WakeStore::ReadOnly,
            wake_deadline,
            |store| {
                let incarnation = wake_incarnation(store, wake_deadline)?;
                if let Some(rec) = prior.as_ref() {
                    crate::briefing_delivery::filter_held_for_incarnation(
                        rec,
                        &mut held,
                        Some(&incarnation),
                    );
                }
                let (snapshot, hint, error) = collect_wake_snapshot_on_store(
                    context,
                    store,
                    key,
                    &wake_query,
                    top_k,
                    &held,
                    &mut recall_cfg,
                    want_dense,
                    wake_deadline,
                )?;
                Ok((Some(incarnation), snapshot, hint, error))
            },
            || (None, None, (0, Vec::new()), None),
        );
        match result {
            Ok((incarnation, snapshot, hint, error)) => {
                observed_incarnation = incarnation;
                sparse_snapshot = snapshot;
                index_hint = hint;
                recall_error = error;
            }
            Err(err) => recall_error = Some(classify_store_error(&err)),
        }
    }

    let mut outcome = finish_wake_recall_after_snapshot(
        context,
        &view,
        key,
        &wake_query,
        &recall_cfg,
        top_k,
        observed_incarnation,
        sparse_snapshot,
        index_hint,
        recall_error,
        MaterialFit {
            items: assembly.material_items,
            tokens: assembly.material_tokens,
            has_exact_history,
        },
        credentials,
        None,
        clock,
    );
    outcome.briefing_generation = briefing_gen;
    outcome.persona = current_persona;
    outcome
}

enum WakeSource<'a> {
    Live,
    MissingPlan(her_memory::RecallPath),
    Audit(&'a str, Option<&'a [(String, String)]>, &'a str),
    #[cfg(test)]
    Preview,
    /// The caller supplied a merged model view and needs the original selected rows.
    RecallPreview(&'a mut Vec<her_memory::Hit>),
}

#[allow(clippy::too_many_arguments)]
fn assemble_core(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    epoch_token: &str,
    reason: &str,
    prebuilt: &str,
    conv: &crate::conversation_state::Conversation,
    persona: crate::persona::PersonaLookup,
    delivery: &crate::briefing_delivery::WakePlan,
    briefing_record: &Value,
    inputs: WakeInputs<'_>,
    include_token: bool,
    redact_model_view: bool,
    recall_store: Option<&crate::harness::TurnMemoryStore>,
    mut source: WakeSource<'_>,
    clock: WakeClock,
) -> Result<CoreAssembly, BriefingError> {
    use sha2::{Digest, Sha256};

    // Load the blacklist overlay at most once per wake so every section, recall item,
    // and snapshot formatting sees one consistent view.
    let delivery_cfg = match (&source, redact_model_view) {
        (WakeSource::RecallPreview(_), _) | (_, false) => cfg.clone(),
        _ => crate::model_view::with_blacklist_checked(context, cfg)?,
    };
    let cfg = &delivery_cfg;
    let budgets = Budgets::from_cfg(cfg);
    let persona_identity =
        crate::prompt::resolve_identity_for_budget(&persona, cfg, budgets.identity)?;
    let st_val = conv.to_value();
    let st = &st_val;
    let (generation, full) = (delivery.generation, delivery.full);

    let identity = crate::prompt::read_data_json(context, "identity.json").unwrap_or_else(|| json!({}));
    let nickname = crate::model_view::strip_from_model_text(
        identity["nickname"].as_str().unwrap_or(""),
        cfg,
    );
    let saved_identity =
        crate::prompt::identity_line(&nickname, identity["userId"].as_str().unwrap_or(""));
    let live_identity = if saved_identity.is_empty() {
        prebuilt
            .lines()
            .find(|line| line.starts_with("【你的身份】"))
            .map(|line| format!("{}\n\n", crate::model_view::strip_from_model_text(line, cfg)))
            .unwrap_or_default()
    } else {
        saved_identity
    };
    let activity_at = st["lastIncomingAt"]
        .as_i64()
        .unwrap_or(0)
        .max(st["lastAiReplyAt"].as_i64().unwrap_or(0));
    let slang = if cfg.pointer("/slang/enabled") != Some(&json!(false)) {
        crate::prompt::slang_for_model(
            &crate::slang::load_entries_for_runtime(context),
            cfg.pointer("/slang/injectMax"),
            cfg,
        )
    } else {
        String::new()
    };
    let generation_str = crate::social_state::generation(epoch_token);
    let memory_enabled = cfg
        .get("memory")
        .and_then(|m| m.get("enabled"))
        .and_then(Value::as_bool)
        != Some(false);
    let mut recall_cfg = context
        .shadow
        .as_ref()
        .map_or_else(her_memory::RecallConfig::default, |s| s.recall_config());
    // A paired replay uses the same wall clock in both arms. The Wake
    // deadline still uses real monotonic time.
    let now = recall_cfg.reference_now_ms.unwrap_or_else(crate::prompt::now_ms);
    let top_k = crate::prompt::recall_top_k(cfg);
    let want_dense = !matches!(source, WakeSource::Audit(..) | WakeSource::MissingPlan(_))
        && dense_enabled_for_wake(context, cfg, &recall_cfg).is_some();

    let history_view;
    let view = if redact_model_view {
        cfg
    } else {
        history_view = crate::model_view::with_blacklist_checked(context, cfg)?;
        &history_view
    };
    let WakeCues {
        credentials,
        query: wake_query,
        directory: history_collected,
        failure,
    } = match &source {
        WakeSource::Audit(_, _, turn) => WakeCues {
            credentials: Some(crate::harness::store::verbatim::Credentials::load_within(
                context,
                clock.history(),
                inputs.social,
            ).inspect_err(|_| {
                crate::faithfulness::note_relationship(context, key, turn, RelationshipMiss::Audit);
            })?),
            ..WakeCues::default()
        },
        WakeSource::MissingPlan(path) => {
            if let Some(shadow) = &context.shadow {
                shadow.failed_read("briefing plan");
            }
            WakeCues::unavailable(path.clone())
        }
        _ => wake_cues(
            context,
            view,
            conv,
            key,
            &generation_str,
            crate::prompt::WakeInputMode::Conversation,
            inputs,
            clock,
        ),
    };

    let operator_text = crate::initial_prompts::format_injection(context, cfg, key);
    let participation_text = format!(
        "参与参考基准：最后活动时间 {activity_at}\n{}",
        crate::prompt::participation_block_at(conv, activity_at)
    );
    let wake_deadline = clock.search();
    let (behaviour_text, stickers_text) = {
        let inventory = crate::prompt::wake_sticker_inventory(context, cfg, cfg);
        let rules = crate::prompt_text::PromptText::for_wake(context, cfg, wake_deadline, inventory.as_deref());
        let stickers = crate::prompt::sticker_line_for(inventory.as_deref(), |key| rules.get(key));
        (rules.behaviour(), stickers)
    };
    let voice_text = crate::prompt::voice_tts_line_within(context, cfg, key, wake_deadline);
    let sending_text = format!(
        "【发送规则】直接输出的文字不会发往 QQ；任何消息均须通过发送工具投递。\n\n{}",
        crate::prompt::recommendation_line(cfg, "send", "发送节奏")
    );
    let reply_text = crate::prompt::reply_line(cfg, &json!({}));
    let pre_sleep_text = crate::prompt::pre_sleep_line(cfg, key);
    let wake_rec_text = crate::prompt::recommendation_line(cfg, "wake", "唤醒建议");
    let wake_words_text = match persona {
        crate::persona::PersonaLookup::Active(active) => {
            crate::wake_words::briefing_line_for_names(active.names, key, st, cfg)
        }
        _ => String::new(),
    };
    let rules_text = crate::rules::boundary_core_block(cfg).trim_end().to_string();

    let fallback_initial = |err: Option<her_memory::RecallPath>, held_now: Vec<i64>| {
        (
            InitialWakeMemoryData {
                impression_groups: Default::default(),
                shared_history_groups: Vec::new(),
                proactive_target: (reason == "proactiveCheck")
                    .then(|| crate::wake_sm::proactive_target_label_with_store(conv, key, None))
                    .flatten(),
                observed_incarnation: None,
                sparse_snapshot: None,
                index_hint: (0, Vec::new()),
                recall_error: err,
            },
            held_now,
        )
    };

    let access = match source {
        // No pending receipt can certify a relationship revision in this case.
        WakeSource::MissingPlan(_) => WakeStore::MissingPlan,
        WakeSource::Live if memory_enabled => WakeStore::Live(recall_store),
        _ => WakeStore::ReadOnly,
    };
    let mut relationship_reads = if credentials.is_some() {
        RelationshipReads::default()
    } else {
        RelationshipReads::UNAVAILABLE
    };
    let mut stage = "memory open";
    let (initial_data, effective_held) = match with_wake_store_within(
        context,
        cfg,
        access,
        wake_deadline,
        |store| {
            stage = "memory identity";
            let mut effective_held = delivery.held.clone();
            let cur_inc = Some(wake_incarnation(store, wake_deadline)?);
            crate::briefing_delivery::filter_held_for_incarnation(
                briefing_record,
                &mut effective_held,
                cur_inc.as_deref(),
            );
            stage = "relationship";
            let (impression_groups, shared_history_groups) = match credentials.as_ref() {
                Some(credentials) => {
                    let mask = |text: &str| credentials.mask_for_view(text, cfg);
                    let cards = run_bounded_sql(store.conn(), wake_deadline, || {
                        crate::prompt::impression_groups_with_store(
                            cfg,
                            Some(store),
                            match &source {
                                WakeSource::Audit(_, Some(speakers), _) => {
                                    crate::prompt::ImpressionSource::Selected(speakers)
                                }
                                _ => crate::prompt::ImpressionSource::Recent(conv),
                            },
                            key,
                            cfg,
                            now,
                            mask,
                        )
                    })?;
                    let events = run_bounded_sql(store.conn(), wake_deadline, || {
                        crate::prompt::shared_history_groups_with_store(
                            cfg,
                            Some(store),
                            key,
                            cfg,
                            mask,
                        )
                    })?;
                    relationship_reads = RelationshipReads {
                        impressions_error: cards.card_read_failed,
                        impressions_affinity_error: cards.affinity_read_failed,
                        shared_history_error: events.is_err(),
                    };
                    // A failed event read still omits only that section.
                    (cards, events.unwrap_or_default())
                }
                None => (Default::default(), Vec::new()),
            };
            let proactive_target = if reason == "proactiveCheck" {
                run_bounded_sql(store.conn(), wake_deadline, || {
                    crate::wake_sm::proactive_target_label_with_store(conv, key, Some(store))
                })?
            } else {
                None
            };
            stage = "sparse snapshot";
            let (sparse_snapshot, index_hint, recall_error) = if memory_enabled && failure.is_none()
            {
                match collect_wake_snapshot_on_store(
                    context,
                    store,
                    key,
                    &wake_query,
                    top_k,
                    &effective_held,
                    &mut recall_cfg,
                    want_dense,
                    wake_deadline,
                ) {
                    // Only optional Material failed. Delivery still rechecks the
                    // Relationship sections read under this Wake's credentials.
                    Err(err) if matches!(source, WakeSource::Live) && credentials.is_some() => {
                        let (mut fallback, held) =
                            fallback_initial(Some(classify_store_error(&err)), effective_held);
                        fallback.impression_groups = impression_groups;
                        fallback.shared_history_groups = shared_history_groups;
                        return Ok((fallback, held));
                    }
                    result => result?,
                }
            } else {
                (None, (0, Vec::new()), None)
            };
            Ok((
                InitialWakeMemoryData {
                    impression_groups,
                    shared_history_groups,
                    proactive_target,
                    observed_incarnation: cur_inc,
                    sparse_snapshot,
                    index_hint,
                    recall_error,
                },
                effective_held,
            ))
        },
        || fallback_initial(None, delivery.held.clone()),
    ) {
        Ok(pair) => pair,
        Err(err) => {
            // This path discards the groups. A later optional sparse failure
            // returned them above and does not enter this fallback.
            relationship_reads = RelationshipReads::UNAVAILABLE;
            fallback_initial(
                memory_enabled.then(|| classify_store_error(&err)),
                delivery.held.clone(),
            )
        }
    };
    if initial_data.recall_error.is_some() && !matches!(source, WakeSource::Audit(..)) {
        if let Some(shadow) = &context.shadow {
            shadow.failed_read(stage);
        }
    }
    let InitialWakeMemoryData {
        impression_groups,
        shared_history_groups,
        proactive_target,
        observed_incarnation,
        sparse_snapshot,
        index_hint,
        recall_error,
    } = initial_data;
    let assembly = assemble(
        vec![
            Section::parts(
                "identity",
                Some(Layer::Identity),
                vec![
                    persona_identity.block().to_string(),
                    live_identity,
                ],
            ),
            Section::parts("operator", Some(Layer::Relationship), vec![operator_text]),
            Section::groups(
                "impressions",
                Some(Layer::Relationship),
                impression_groups.groups,
            ),
            Section::groups(
                "shared_history",
                Some(Layer::Relationship),
                shared_history_groups,
            ),
            Section::parts(
                "participation",
                Some(Layer::Conversation),
                vec![participation_text],
            ),
            Section::parts("slang", Some(Layer::Conversation), vec![slang]),
            Section::parts("behaviour", None, vec![behaviour_text]),
            Section::parts("stickers", None, vec![stickers_text]),
            Section::parts("voice", None, vec![voice_text]),
            Section::parts("sending", None, vec![sending_text]),
            Section::parts("reply", None, vec![reply_text]),
            Section::parts("sleep", None, vec![pre_sleep_text, wake_rec_text]),
            Section::parts(
                "retrieval",
                None,
                vec![crate::prompt::BRIEFING_RETRIEVAL_TEXT.to_string()],
            ),
            Section::parts("wakeWords", None, vec![wake_words_text]),
            Section::parts("rules", None, vec![rules_text]),
        ],
        &budgets,
    );
    let history = history_collected.fit(assembly.history_capacity);
    let has_exact_history = history.count != 0 || wake_query.has_eligible_checkpoint;
    let material_fit = MaterialFit {
        items: assembly.material_items,
        tokens: assembly.material_tokens,
        has_exact_history,
    };
    let sections = &assembly.sections;
    if matches!(source, WakeSource::Live) {
        crate::prompt::after_sections();
    }
    let hashes: BTreeMap<&str, String> = sections
        .iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(k, v)| (*k, format!("{:x}", Sha256::digest(v.as_bytes()))))
        .collect();
    let revision = format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&hashes).map_err(|e| e.to_string())?)
    );
    let header = |full: bool| {
        let mut body = if full {
            format!(
                "【简报 revision={revision} generation={generation}】\n以下各节是本代会话的当前完整简报。\n\n"
            )
        } else {
            format!(
                "【唤醒增量】沿用简报；当前 revision={revision} generation={generation}。仅下列替换/删除改变旧简报。\n\n"
            )
        };
        let mut spans = Vec::new();
        let mut relationships = Vec::new();
        for (name, text) in sections {
            if !full && !delivery.changed(name, hashes.get(name).map(String::as_str)) {
                continue;
            }
            if text.is_empty() {
                if !full {
                    body.push_str(&format!("【删除简报节 {name}】旧内容已失效。\n\n"));
                }
                continue;
            }
            let section_start = body.len();
            if full {
                body.push_str(&format!("【简报节 {name}】\n"));
            } else {
                body.push_str(&format!("【替换简报节 {name}】完整替换旧节：\n"));
            }
            let start = body.len();
            body.push_str(text);
            if matches!(*name, "retrieval" | "rules") {
                spans.push((start, body.len()));
            }
            body.push_str("\n\n");
            if matches!(*name, "impressions" | "shared_history") {
                relationships.push(crate::harness::RelationshipSpan {
                    name: (*name).to_owned(),
                    revision: hashes[*name].clone(),
                    start: section_start,
                    end: body.len(),
                });
            }
        }
        if !full {
            body.push_str("【本轮发送】文本输出不会发送到 QQ；本轮要发言请调用发送工具。\n\n");
        }
        (body, spans, relationships)
    };
    let mut delta = String::new();
    if include_token {
        delta.push_str(&crate::prompt::token_line(epoch_token));
    }
    delta.push_str(&format!(
        "【此刻状态】未读 {} 条；lastReplyAt={}\n\n",
        conv.unread_count(),
        st["lastAiReplyAt"]
    ));
    delta.push_str(&crate::prompt::wake_line(st));
    let wake_config = crate::wake::without_wake_bookkeeping(st["wakeConfig"].clone());
    let wake_config = crate::model_view::strip_model_chat_data(&wake_config, cfg);
    delta.push_str(&format!("【当前唤醒配置】{wake_config}\n\n"));
    delta.push_str("【回复节奏】要回话时经发送接口递出消息即可，发件停顿与时机由桥接层统一调度；如返回修订标志，先查看新来消息再决定改发或放弃，睡前守候另行计算。\n\n");
    delta.push_str(&format!(
        "【观察状态】当前距离本轮睡前静默观察达标尚余如下毫秒数值，供后续安排等待调用时核对并决定时长参考：preSleepWaitRemainingMs={}\n\n",
        crate::wake::pre_sleep_remaining(st, cfg, key, now).unwrap_or(0)
    ));
    if !full {
        delta.push_str(&crate::prompt::wait_limit_line(cfg));
    }

    let material_start = delta.len();
    delta.push_str(&crate::schedule::reminder_line_for_model(context, reason, cfg));
    delta.push_str(&crate::prompt::tail_for_model_with_target(
        reason,
        key,
        crate::wake::required_pre_sleep_ms(cfg, key),
        proactive_target.as_deref(),
        cfg,
    ));

    let current_header = header(full);
    let full_header = (!include_token && !full).then(|| header(true));
    // Fit both variants before fetching the mandatory snapshot.
    let wake_recall = if let WakeSource::Audit(material, _, _) = &source {
        // Reconstruct the original owned slot. Delivery revalidates the original
        // selection against this capacity. No fresh query, telemetry or hit claim.
        WakeRecallOutcome {
            recall_block: (*material).to_owned(),
            material_fit,
            briefing_generation: delivery.generation,
            memory_incarnation: observed_incarnation,
            ..WakeRecallOutcome::omitted(her_memory::RecallPath::VerifiedEmpty)
        }
    } else {
        finish_wake_recall_after_snapshot(
            context,
            cfg,
            key,
            &wake_query,
            &recall_cfg,
            top_k,
            observed_incarnation,
            sparse_snapshot,
            index_hint,
            failure.or(recall_error),
            material_fit,
            credentials,
            match &mut source {
                WakeSource::RecallPreview(selected) => Some(&mut **selected),
                _ => None,
            },
            clock,
        )
    };

    let clock_text = format!(
        "{}\n\n{}",
        crate::prompt::clock_line(cfg, now),
        history.text
    );
    let (before, after) = delta.split_at(material_start);
    let render = |(hdr, spans, mut relationships): (
        String,
        Vec<(usize, usize)>,
        Vec<crate::harness::RelationshipSpan>,
    )| {
        let block = &wake_recall.recall_block;
        let offset = clock_text.len() + hdr.len();
        let start = offset + before.len();
        let material = (!block.is_empty()).then_some((start, start + block.len()));
        let instructions = spans
            .into_iter()
            .map(|(s, e)| (s + clock_text.len(), e + clock_text.len()))
            .collect();
        for section in &mut relationships {
            section.start += clock_text.len();
            section.end += clock_text.len();
        }
        let mut projection = crate::harness::RenderedProjection::tracked(
            format!("{clock_text}{hdr}{before}{block}{after}"),
            instructions,
            material,
        );
        projection.relationships = relationships;
        projection
    };
    let current = render(current_header);
    let full_prompt = full_header.map(render);
    let mut layers = assembly.counts;
    layers.conversation += history.count;
    layers.material = wake_recall.recalled.len();
    let mut cut = assembly.cut;
    cut.conversation += history.cut;
    cut.material = wake_recall
        .offered
        .saturating_sub(wake_recall.recalled.len());
    Ok(CoreAssembly {
        relationship_reads,
        impression_speakers: impression_groups.speakers,
        current,
        full_prompt,
        has_snapshot: false,
        history_slot: crate::harness::history::index::Slot {
            capacity: assembly.history_capacity,
            present: history.count != 0,
        },
        recall: wake_recall,
        layers,
        cut,
        revision,
        hashes,
        carried: effective_held,
        delivery_cfg,
        admit_ai_through_seq: delivery.admit_ai_through_seq,
        crisis_through_seq: delivery.crisis_through_seq,
        crisis_alert: None,
    })
}

impl CoreAssembly {
    /// Only the recipient can accept a selection. Until then, carried contains
    /// just the IDs confirmed in the previous briefing.
    fn receive(&mut self, context: &RuntimeContext, clock: WakeClock) {
        if self.recall.finish(context, clock) {
            self.discard_material();
        }
        self.carried.extend_from_slice(&self.recall.recalled);
    }

    fn discard_material(&mut self) {
        self.current.replace_material("");
        if let Some(full) = &mut self.full_prompt {
            full.replace_material("");
        }
        self.cut.material = self.recall.offered;
        self.layers.material = 0;
    }

    /// Snapshot-dependent rules and incoming messages follow the fitted prefix.
    /// Offset them independently in the current and full projections.
    fn append_snapshot(
        &mut self,
        context: &RuntimeContext,
        key: &str,
        epoch_token: &str,
        turn_id: &str,
        conv: &crate::conversation_state::Conversation,
        snapshot: &dyn WakeSnapshot,
        redact_snapshot_in_assembler: bool,
    ) -> Result<(), BriefingError> {
        let cfg = &self.delivery_cfg;
        let st = conv.to_value();
        let packet = snapshot.fetch(key, epoch_token, turn_id)?;
        let mut delta = String::new();
        let through = st["lastReadThroughSeq"]
            .as_i64()
            .unwrap_or(0)
            .max(self.admit_ai_through_seq);
        let crisis_through = st["lastReadThroughSeq"]
            .as_i64()
            .unwrap_or(0)
            .max(self.crisis_through_seq);
        let mut admit_ai_through_seq = self.admit_ai_through_seq;
        let mut crisis_through_seq = self.crisis_through_seq;
        let mut delta_spans: Vec<(usize, usize)> = Vec::new();
        let mut incoming_texts: Vec<&str> = Vec::new();
        let mut crisis_candidates: Vec<crate::rules::CrisisCandidate<'_>> = Vec::new();
        let recent_full_text = |seq: i64| -> Option<&str> {
            (seq > 0)
                .then(|| {
                    st["recentMessages"].as_array().and_then(|arr| {
                        arr.iter()
                            .find(|rm| rm["seq"].as_i64() == Some(seq))
                            .and_then(|rm| rm["fullText"].as_str())
                    })
                })
                .flatten()
        };
        for m in conv.unread() {
            let seq = m.safe_seq().or_else(|| m.raw_i64_seq()).unwrap_or(0);
            if seq > admit_ai_through_seq {
                admit_ai_through_seq = seq;
            }
            if seq > crisis_through_seq {
                crisis_through_seq = seq;
            }
            let msg_text = m
                .field("textTruncated")
                .and_then(Value::as_bool)
                .filter(|&tr| tr)
                .and_then(|_| recent_full_text(seq))
                .or_else(|| m.field("plain").and_then(Value::as_str))
                .or_else(|| m.text());
            if !m.is_self() {
                if let Some(t) = msg_text {
                    if m.safe_seq().is_none_or(|s| s > through) {
                        incoming_texts.push(t);
                    }
                    if m.safe_seq().is_none_or(|s| s > crisis_through) {
                        crisis_candidates.push(crate::rules::CrisisCandidate {
                            seq,
                            sender: m.field("sender").and_then(Value::as_str).unwrap_or(""),
                            user_id: crate::chat::scalar_raw(m.field("userId")),
                            owner_label: m
                                .field("ownerLabel")
                                .and_then(Value::as_str)
                                .unwrap_or(""),
                            message: t,
                        });
                    }
                }
            }
        }
        if conv.unread().is_empty() {
            if let Some(arr) = packet.as_ref().and_then(|p| p["messages"].as_array()) {
                for m in arr {
                    let seq = m["seq"].as_i64().unwrap_or(0);
                    if seq > admit_ai_through_seq {
                        admit_ai_through_seq = seq;
                    }
                    if seq > crisis_through_seq {
                        crisis_through_seq = seq;
                    }
                    if m["isSelf"].as_bool() != Some(true) {
                        if let Some(t) = m["plain"].as_str().or_else(|| m["text"].as_str()) {
                            if seq == 0 || seq > through {
                                incoming_texts.push(t);
                            }
                            if seq == 0 || seq > crisis_through {
                                crisis_candidates.push(crate::rules::CrisisCandidate {
                                    seq,
                                    sender: m["sender"].as_str().unwrap_or(""),
                                    user_id: crate::chat::scalar_raw(m.get("userId")),
                                    owner_label: m["ownerLabel"].as_str().unwrap_or(""),
                                    message: t,
                                });
                            }
                        }
                    }
                }
            }
        }
        if let Some(instr) = crate::rules::admit_ai_instruction_for_messages(cfg, incoming_texts) {
            let start = delta.len();
            delta.push_str(instr);
            delta_spans.push((start, delta.len()));
            delta.push_str("\n\n");
        }
        let crisis_alert = if crate::persona::applies(context) {
            if let Some(instr) = crate::rules::crisis_instruction_for_messages(
                cfg,
                crisis_candidates.iter().map(|c| c.message),
            ) {
                let start = delta.len();
                delta.push_str(instr);
                delta_spans.push((start, delta.len()));
                delta.push_str("\n\n");
            }
            crate::rules::crisis_match_for_candidates(cfg, &crisis_candidates)
        } else {
            None
        };
        let snapshot_text = crate::qq_tools::format_wake_snapshot(
            packet.as_ref(),
            cfg,
            redact_snapshot_in_assembler,
        );
        self.has_snapshot = !snapshot_text.is_empty();
        self.admit_ai_through_seq = admit_ai_through_seq;
        self.crisis_through_seq = crisis_through_seq;
        self.crisis_alert = crisis_alert;
        delta.push_str(&snapshot_text);
        for projection in std::iter::once(&mut self.current).chain(self.full_prompt.as_mut()) {
            let offset = projection.text.len();
            projection.instruction_spans.extend(
                delta_spans
                    .iter()
                    .map(|(start, end)| (offset + start, offset + end)),
            );
            projection.text.push_str(&delta);
        }
        Ok(())
    }
}

fn apply_persona_bump(
    context: &RuntimeContext,
    key: &str,
    record: &mut Value,
) -> Option<String> {
    let persona = crate::persona::briefing_identity(context, key);
    note_persona(record, persona.as_deref());
    persona
}

fn note_persona(record: &mut Value, persona: Option<&str>) {
    let identity = json!(persona);
    let active_in_gen = (record["installed"].is_object()
        && record["installed"]["generation"] == record["generation"])
        || (record["confirmedRecalled"].is_array()
            && record["confirmedGeneration"].as_u64() == record["generation"].as_u64()
            && record.get("persona").is_some());
    if active_in_gen && record["persona"] != identity {
        crate::briefing_delivery::next_generation(record);
    }
    record["persona"] = identity;
}

/// An owned live request crosses the two blocking phases. No store or
/// lock survives the first phase.
pub(crate) struct MimicWake {
    pub context: RuntimeContext,
    pub cfg: Value,
    pub key: String,
    pub token: String,
    pub turn: String,
    pub alert_epoch: String,
    pub reason: String,
    pub prebuilt: String,
    pub memory_store: crate::harness::TurnMemoryStore,
    pub preview_snapshot: bool,
}

impl WakeSnapshot for MimicWake {
    fn fetch(&self, key: &str, token: &str, turn: &str) -> Result<Option<Value>, String> {
        if self.preview_snapshot {
            PreviewWakeSnapshot {
                context: &self.context,
                cfg: &self.cfg,
                conversation: None,
            }
            .fetch(key, token, turn)
        } else {
            ConsoleHttpWakeSnapshot {
                context: &self.context,
                cfg: &self.cfg,
            }
            .fetch(key, token, turn)
        }
    }
}

impl MimicWake {
    fn request(&self) -> WakeRequest<'_> {
        WakeRequest {
            context: &self.context,
            cfg: &self.cfg,
            key: &self.key,
            sid: &self.alert_epoch,
            alert_epoch: &self.alert_epoch,
            token: &self.token,
            turn_id: &self.turn,
            receipt_id: &self.turn,
            reason: &self.reason,
            prebuilt: &self.prebuilt,
            include_token: false,
            snapshot: self,
            memory_store: Some(&self.memory_store),
        }
    }
}

struct PreparedWake {
    core: CoreAssembly,
    conv: crate::conversation_state::Conversation,
    persona: Option<String>,
    delivery: crate::briefing_delivery::WakePlan,
    record: Value,
    verified: bool,
}

/// Never replace durable delivery evidence when the prior generation is unknown.
fn prepare_runtime_wake(
    req: &WakeRequest<'_>,
    clock: WakeClock,
) -> Result<PreparedWake, BriefingError> {
    let epoch = crate::social_state::generation(req.token);
    let (record, source, history) = match crate::harness::store::WakeHistory::with_plan(
        req.context,
        req.key,
        &epoch,
        clock.history(),
    ) {
        Ok((history, prior)) => (
            prior.unwrap_or_else(|| crate::briefing_delivery::fresh(req.key, &epoch)),
            WakeSource::Live,
            Some(history),
        ),
        Err(err) => (
            crate::briefing_delivery::fresh(req.key, &epoch),
            WakeSource::MissingPlan(classify_store_error(&err)),
            None,
        ),
    };
    prepare_wake(req, record, source, history, clock)
}

fn prepare_wake(
    req: &WakeRequest<'_>,
    mut record: Value,
    source: WakeSource<'_>,
    history: Option<crate::harness::store::WakeHistory>,
    clock: WakeClock,
) -> Result<PreparedWake, BriefingError> {
    let verified = matches!(source, WakeSource::Live);
    let scoped = req.context.without_read_retries();
    let req = &WakeRequest { context: &scoped, ..*req };
    let (persona, selected) = crate::persona::briefing_persona(req.context, req.key);
    note_persona(&mut record, persona.as_deref());
    let delivery = crate::briefing_delivery::plan(&record);
    let social = crate::conversation_state::ConversationState::for_runtime(req.context)
        .read_optional_document()
        .map_err(|(_, e)| e)?;
    let conv = social.conversation(req.key).unwrap_or_default();
    if conv.token() != Some(req.token) {
        return Err(BriefingError::Other("wake epoch changed before briefing".into()));
    }
    let out = match assemble_core(
        req.context,
        req.cfg,
        req.key,
        req.token,
        req.reason,
        req.prebuilt,
        &conv,
        selected,
        &delivery,
        &record,
        WakeInputs {
            history,
            social: Some(&social),
        },
        req.include_token,
        true,
        req.memory_store,
        source,
        clock,
    ) {
        Ok(out) => out,
        Err(BriefingError::IdentityUnavailable(reason)) => {
            alert_identity_unavailable(
                req.context,
                req.cfg,
                req.key,
                req.sid,
                req.alert_epoch,
                delivery.generation,
                &reason,
            );
            return Err(BriefingError::IdentityUnavailable(reason));
        }
        Err(other) => return Err(other),
    };
    if !verified || out.relationship_reads.impressions_error {
        let miss = if verified { RelationshipMiss::Assembly } else { RelationshipMiss::MissingPlan };
        crate::faithfulness::note_relationship(req.context, req.key, req.turn_id, miss);
    }
    Ok(PreparedWake {
        core: out,
        conv,
        persona,
        delivery,
        record,
        verified,
    })
}

impl PreparedWake {
    fn hold(&mut self, receipt: &str) -> Result<(), BriefingError> {
        if !crate::briefing_delivery::hold(
            &mut self.record,
            &self.delivery,
            receipt,
            &self.core.revision,
            &self.core.hashes,
            &self.core.carried,
        ) {
            return Err(BriefingError::Other(WAKE_BRIEFING_CHANGED.into()));
        }
        Ok(())
    }

    fn complete(
        self,
        req: &WakeRequest<'_>,
    ) -> Result<(AssembledWake, Option<Value>), BriefingError> {
        let Self {
            core: mut out,
            conv,
            persona,
            delivery,
            mut record,
            verified,
        } = self;
        let scoped = req.context.without_read_retries();
        let req = &WakeRequest {
            context: &scoped,
            ..*req
        };
        out.append_snapshot(
            req.context,
            req.key,
            req.token,
            req.turn_id,
            &conv,
            req.snapshot,
            req.include_token,
        )?;
        if crate::persona::briefing_identity(req.context, req.key) != persona {
            return Err(BriefingError::Other(WAKE_BRIEFING_CHANGED.into()));
        }
        crate::briefing_delivery::note_admit_ai_seq(&mut record, out.admit_ai_through_seq);
        crate::briefing_delivery::note_crisis_seq(&mut record, out.crisis_through_seq);
        if let (Some(inc), Some(pending)) = (
            out.recall.memory_incarnation.as_deref(),
            record.get_mut("pending").and_then(Value::as_object_mut),
        ) {
            pending.insert("memoryIncarnation".into(), json!(inc));
        }
        if let Some(matched) = out.crisis_alert.as_ref() {
            let tag = if matched.seq > 0 {
                format!("seq:{}", matched.seq)
            } else {
                format!("turn:{}", req.turn_id)
            };
            crate::rules::maybe_notify_crisis_alert(req.context, req.cfg, req.key, &tag, matched);
        }
        let alerted = alert_empty(
            req.context,
            &out.delivery_cfg,
            req.key,
            req.sid,
            req.alert_epoch,
            delivery.generation,
            &out.layers,
        );
        let wake = out.into_wake(&record, &delivery, alerted);
        Ok((wake, verified.then_some(record)))
    }
}

/// The turn receives fitted Material first. Mandatory snapshot work can then
/// continue even when the blocking pool missed the optional recall deadline.
pub(crate) async fn assemble_runtime_wake(
    input: MimicWake,
    started: Instant,
) -> Result<(AssembledWake, Option<Value>, Duration), BriefingError> {
    receive_mimic(input, started, || {}, |_, _| {}).await
}

async fn receive_mimic(
    input: MimicWake,
    started: Instant,
    before_receive: impl FnOnce(),
    on_ready: impl FnOnce(Option<&PreparedWake>, u64),
) -> Result<(AssembledWake, Option<Value>, Duration), BriefingError> {
    let clock = WakeClock::new(started);
    let context = input.context.clone();
    let stopped = |_| BriefingError::Other("wake briefing worker stopped".to_owned());
    let (admit, admitted) = tokio::sync::oneshot::channel();
    let queued = Instant::now();
    let mut worker = tokio::task::spawn_blocking(move || {
        let waited = queued.elapsed();
        // A closed receiver means the caller has already omitted recall.
        // The worker still owes the mandatory parts of this same turn.
        let _ = admit.send(());
        let prepared = prepare_runtime_wake(&input.request(), clock)?;
        Ok::<_, BriefingError>((input, prepared, waited))
    });

    // A queued worker cannot start a verified plan after the history cutoff.
    // Once admitted, reserve time for fitting, scheduler jitter and receipt.
    let ready = match tokio::time::timeout_at(clock.history().into(), admitted).await {
        Ok(Ok(())) => tokio::time::timeout_at(clock.handoff(), &mut worker).await,
        Ok(Err(_)) => return Err(BriefingError::Other("wake briefing worker stopped".into())),
        Err(timeout) => Err(timeout),
    };
    let (input, prepared, waited) = match ready {
        Ok(joined) => {
            let (input, mut prepared, waited) = joined.map_err(stopped)??;
            before_receive();
            prepared.core.receive(&context, clock);
            prepared.hold(input.request().receipt_id)?;
            on_ready(Some(&prepared), prepared.core.recall.wake_elapsed_ns);
            (input, prepared, waited)
        }
        Err(_) => {
            let mut timeout = WakeRecallOutcome::omitted(her_memory::RecallPath::SparseTimeout);
            timeout.finish(&context, clock);
            on_ready(None, timeout.wake_elapsed_ns);
            // Drain the original job once for its mandatory input. Never let
            // that late job report a second result or add IDs to the receipt.
            let (input, mut prepared, waited) = worker.await.map_err(stopped)??;
            prepared.core.discard_material();
            timeout.material_fit = prepared.core.recall.material_fit;
            timeout.memory_incarnation = prepared.core.recall.memory_incarnation;
            prepared.core.recall = timeout;
            prepared.hold(input.request().receipt_id)?;
            (input, prepared, waited)
        }
    };
    let (wake, record) = tokio::task::spawn_blocking(move || prepared.complete(&input.request()))
        .await
        .map_err(stopped)??;
    Ok((wake, record, waited))
}

#[cfg(test)]
pub(crate) async fn observe_mimic_handoff(
    context: RuntimeContext,
    cfg: Value,
    key: &str,
    token: &str,
    turn: String,
    started: Instant,
    before_receive: impl FnOnce(),
    on_ready: impl FnOnce(&[i64], bool, u64),
) -> Result<(AssembledWake, Option<Value>), BriefingError> {
    let input = MimicWake {
        context,
        cfg,
        key: key.into(),
        token: token.into(),
        turn,
        alert_epoch: token.into(),
        reason: "atMention".into(),
        prebuilt: String::new(),
        memory_store: crate::harness::TurnMemoryStore::new(),
        preview_snapshot: false,
    };
    receive_mimic(input, started, before_receive, |ready, elapsed| {
        if let Some(prepared) = ready {
            let view = &prepared.core.current;
            let recall = &prepared.core.recall;
            let fitted = view.material.span().and_then(|(s, e)| view.text.get(s..e))
                == Some(recall.recall_block.as_str())
                && prepared.record["pending"]["recalled"] == json!(prepared.core.carried);
            on_ready(&recall.recalled, fitted, elapsed);
        } else {
            on_ready(&[], false, elapsed);
        }
    })
    .await
    .map(|(wake, record, _)| (wake, record))
}

#[cfg(test)]
pub(crate) fn assemble_wake(
    req: &WakeRequest<'_>,
    record: &mut Value,
) -> Result<AssembledWake, BriefingError> {
    let clock = WakeClock::new(Instant::now());
    let mut prepared = prepare_wake(req, record.clone(), WakeSource::Live, None, clock)?;
    prepared.core.receive(req.context, clock);
    prepared.hold(req.receipt_id)?;
    let (wake, updated) = prepared.complete(req)?;
    *record = updated.expect("fixture supplied the plan");
    Ok(wake)
}

/// Re-assemble a full briefing immediately during a post-compaction/rotation audit miss.
/// Always renders a full briefing (`delivery.full = true`) and emits an owner alert if
/// Identity cannot be loaded/fit.
pub(crate) fn reassemble_full_for_audit(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    sid: &str,
    alert_epoch: &str,
    turn_id: &str,
    reason: &str,
    prebuilt: &str,
    record: &mut Value,
    memory_store: Option<&crate::harness::TurnMemoryStore>,
    material: &str,
    impression_speakers: Option<&[(String, String)]>,
) -> Result<AssembledWake, BriefingError> {
    let clock = WakeClock::new(Instant::now());
    let context = &context.without_read_retries();
    let (persona, selected) = crate::persona::briefing_persona(context, key);
    note_persona(record, persona.as_deref());
    let mut delivery = crate::briefing_delivery::plan(record);
    delivery.full = true;
    let conv = crate::conversation_state::ConversationState::for_runtime(context)
        .read_optional_document()
        .map_err(|(_, e)| e)?
        .conversation(key)
        .unwrap_or_default();
    let token = conv.token().unwrap_or("");
    let snapshot = PreviewWakeSnapshot {
        context,
        cfg,
        conversation: Some(&conv),
    };
    let mut out = match assemble_core(
        context,
        cfg,
        key,
        token,
        reason,
        prebuilt,
        &conv,
        selected,
        &delivery,
        record,
        WakeInputs::default(),
        false,
        true,
        memory_store,
        WakeSource::Audit(material, impression_speakers, turn_id),
        clock,
    ) {
        Ok(out) => out,
        Err(BriefingError::IdentityUnavailable(err)) => {
            alert_identity_unavailable(context, cfg, key, sid, alert_epoch, delivery.generation, &err);
            return Err(BriefingError::IdentityUnavailable(err));
        }
        Err(other) => return Err(other),
    };
    if out.relationship_reads.impressions_error {
        crate::faithfulness::note_relationship(context, key, turn_id, RelationshipMiss::Assembly);
    }
    out.append_snapshot(context, key, token, turn_id, &conv, &snapshot, false)?;
    let held = crate::briefing_delivery::hold(
        record,
        &delivery,
        turn_id,
        &out.revision,
        &out.hashes,
        &out.carried,
    );
    if held {
        crate::briefing_delivery::note_admit_ai_seq(record, out.admit_ai_through_seq);
        crate::briefing_delivery::note_crisis_seq(record, out.crisis_through_seq);
        if let (Some(inc), Some(pending)) = (
            out.recall.memory_incarnation.as_deref(),
            record.get_mut("pending").and_then(Value::as_object_mut),
        ) {
            pending.insert("memoryIncarnation".into(), json!(inc));
        }
    }
    Ok(out.into_wake(record, &delivery, Vec::new()))
}

#[cfg(test)]
pub(crate) fn assemble_test_wake(req: &WakeRequest<'_>) -> Result<AssembledWake, BriefingError> {
    let clock = WakeClock::new(Instant::now());
    let mut prepared = prepare_runtime_wake(req, clock)?;
    prepared.core.receive(req.context, clock);
    prepared.hold(req.receipt_id)?;
    prepared.complete(req).map(|(wake, _)| wake)
}

/// Preview the next wake briefing or recall block using identical delta, fallback, budgeting,
/// persona-bump, and empty-layer detection rules, without granting receipts, mutating briefing state,
/// sending owner alerts, or counting recall hits.
#[cfg(test)]
pub(crate) fn preview_wake(req: &WakePreviewRequest<'_>) -> Result<AssembledWake, BriefingError> {
    preview_wake_within(req, std::time::Instant::now(), WakeSource::Preview)
}

/// Observe the currently installed and confirmed IDs without installing a preview.
pub(crate) fn preview_plan_within(
    context: &RuntimeContext,
    key: &str,
    token: &str,
    deadline: std::time::Instant,
) -> Result<(Value, crate::briefing_delivery::WakePlan, crate::harness::store::WakeHistory), String> {
    let epoch = if token.is_empty() { String::new() } else { crate::send_outbox::token_epoch(token) };
    let (history, prior) = crate::harness::store::WakeHistory::with_plan(context, key, &epoch, deadline)?;
    let mut record = prior.unwrap_or_else(|| crate::briefing_delivery::fresh(key, &epoch));
    apply_persona_bump(context, key, &mut record);
    let plan = crate::briefing_delivery::plan(&record);
    Ok((record, plan, history))
}

fn preview_wake_within(
    req: &WakePreviewRequest<'_>,
    started: std::time::Instant,
    source: WakeSource<'_>,
) -> Result<AssembledWake, BriefingError> {
    let scoped = req.context.without_read_retries();
    let req = &WakePreviewRequest { context: &scoped, ..*req };
    let owned_conv;
    let conv = match req.conversation {
        Some(c) => c,
        None => {
            owned_conv = crate::conversation_state::ConversationState::for_runtime(req.context)
                .read_optional_document()
                .map_err(|(_, e)| e)?
                .conversation(req.key)
                .unwrap_or_default();
            &owned_conv
        }
    };
    let token = conv.token().unwrap_or("");
    let clock = WakeClock::new(started);
    let (record, delivery, history) =
        preview_plan_within(req.context, req.key, token, clock.history())?;
    let mut out = assemble_core(
        req.context,
        req.cfg,
        req.key,
        token,
        req.reason,
        req.prebuilt,
        conv,
        crate::persona::lookup(req.context, req.key),
        &delivery,
        &record,
        WakeInputs { history: Some(history), social: None },
        req.include_token,
        req.redact_model_view,
        req.recall_store,
        source,
        clock,
    )?;
    out.append_snapshot(
        req.context,
        req.key,
        token,
        "",
        conv,
        req.snapshot,
        req.redact_model_view,
    )?;
    out.receive(req.context, clock);
    let alerted = empty_protected(&out.layers, req.key, &out.delivery_cfg);
    Ok(out.into_wake(&record, &delivery, alerted))
}

/// Structured output of a read-only recall preview, preserving selection identities,
/// database incarnation, and recall outcome for post-inference publication validation.
#[derive(Debug, Clone)]
pub(crate) struct PreviewRecallResult {
    pub block: String,
    pub generation: u64,
    pub recalled: Vec<i64>,
    pub selected: Vec<her_memory::Hit>,
    pub material_fit: MaterialFit,
    pub memory_incarnation: Option<String>,
    pub recall_path: her_memory::RecallPath,
    pub ok: bool,
}

/// Render a read-only preview with the caller's already merged model view and original clock.
pub(crate) fn preview_recall(
    context: &RuntimeContext,
    cfg: &Value,
    st: &Value,
    key: &str,
    started: std::time::Instant,
) -> PreviewRecallResult {
    struct EmptyWakeSnapshot;
    impl WakeSnapshot for EmptyWakeSnapshot {
        fn fetch(&self, _key: &str, _token: &str, _turn_id: &str) -> Result<Option<Value>, String> {
            Ok(None)
        }
    }
    let conv = crate::conversation_state::Conversation::from_value(st).unwrap_or_default();
    let mut selected = Vec::new();
    match preview_wake_within(
        &WakePreviewRequest {
            context,
            cfg,
            key,
            reason: "atMention",
            prebuilt: "",
            conversation: Some(&conv),
            include_token: false,
            redact_model_view: true,
            snapshot: &EmptyWakeSnapshot,
            recall_store: None,
        },
        started,
        WakeSource::RecallPreview(&mut selected),
    ) {
        Ok(preview) => {
            selected.truncate(preview.recalled.len());
            PreviewRecallResult {
                block: preview.recall_block,
                generation: preview.generation,
                selected,
                material_fit: preview.material_fit,
                recalled: preview.recalled,
                memory_incarnation: preview.memory_incarnation,
                recall_path: preview.recall_path,
                ok: true,
            }
        }
        Err(error) => PreviewRecallResult {
            block: String::new(),
            generation: 0,
            selected: Vec::new(),
            material_fit: MaterialFit::default(),
            recalled: Vec::new(),
            memory_incarnation: None,
            recall_path: classify_store_error(&error.into_message()),
            ok: false,
        },
    }
}

#[cfg(test)]
pub(crate) fn preview_recall_block(
    context: &RuntimeContext,
    cfg: &Value,
    st: &Value,
    key: &str,
) -> String {
    let started = std::time::Instant::now();
    let view = crate::model_view::with_blacklist_checked(context, cfg).unwrap();
    preview_recall(context, &view, st, key, started).block
}

/// Count one use of each memory an accepted wake prompt carried.
#[cfg(test)]
pub(crate) fn record_recall_hits(context: &RuntimeContext, ids: &[i64]) {
    if ids.is_empty() {
        return;
    }
    let counted = crate::memory::open_store(context, &Value::Null).and_then(|store| {
        store
            .record_hits(ids)
            .map_err(|error| crate::memory::search_error_message(&error))
    });
    if counted.is_err() {
        eprintln!("memory recall hit count failed (database unavailable or update refused)");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wake_plan_replacing_an_unassigned_persona_after_empty_confirmation_rotates() {
        let mut state = json!({
            "generation":1,"persona":null,"installed":{"generation":0},
            "confirmedGeneration":1,"confirmedRecalled":[]
        });
        note_persona(&mut state, Some("next"));
        assert_eq!(state["generation"], 2);
        assert!(crate::briefing_delivery::plan(&state).full);
    }

    fn defaults() -> Budgets { Budgets::from_cfg(&json!({})) }

    fn layered() -> Vec<Section> {
        vec![
            Section::parts("identity", Some(Layer::Identity), vec!["【你的身份】小鲸鱼\n\n".into(), String::new()]),
            Section::parts("operator", Some(Layer::Relationship), vec!["背景\n\n".into()]),
            Section::groups("impressions", Some(Layer::Relationship), vec![("【对群友的印象】".into(), vec!["- 甲：爱猫".into(), "- 乙：爱狗".into()])]),
            Section::groups("memory", Some(Layer::Conversation), vec![
                ("【进行中的话题】".into(), vec!["- 旧话题".into(), "- 新话题".into()]),
                ("【未说出的念头】".into(), vec!["- 旧想法".into(), "- 新想法".into()])]),
            Section::parts("participation", Some(Layer::Conversation), vec!["参与度\n\n".into()]),
            Section::parts("behaviour", None, vec!["行为规则\n\n".into()]),
        ]
    }

    #[test]
    fn within_budget_every_section_renders_as_given_and_counts_items_per_layer() {
        let a = assemble(layered(), &defaults());
        assert_eq!(a.sections["identity"], "【你的身份】小鲸鱼\n\n");
        assert_eq!(a.sections["impressions"], "【对群友的印象】\n- 甲：爱猫\n- 乙：爱狗\n\n");
        assert_eq!(a.sections["memory"], "【进行中的话题】\n- 旧话题\n- 新话题\n【未说出的念头】\n- 旧想法\n- 新想法\n\n");
        assert_eq!(a.sections["behaviour"], "行为规则\n\n");
        assert_eq!(a.counts, Counts { identity: 1, relationship: 3, conversation: 5, material: 0 });
        assert_eq!(a.cut, Counts::default());
        assert_eq!((a.material_tokens, a.material_items), (1000, 5));
    }

    #[test]
    fn identity_and_relationship_overflow_comes_out_of_material_first_then_conversation() {
        let full = assemble(layered(), &defaults());
        let identity = estimate_tokens(&full.sections["identity"]);
        let conversation = estimate_tokens(&full.sections["memory"]) + estimate_tokens(&full.sections["participation"]);
        // Identity is 5 over its budget; Material holds 3 of it, Conversation gives up the other 2.
        let a = assemble(layered(), &Budgets { identity: identity - 5, conversation, material: 3, ..defaults() });
        assert_eq!(a.sections["identity"], "【你的身份】小鲸鱼\n\n", "identity is never cut");
        assert_eq!(a.material_tokens, 0);
        assert_eq!(a.sections["participation"], "", "conversation loses its last section first");
        assert_eq!(a.sections["memory"], full.sections["memory"]);
        assert_eq!(a.cut.conversation, 1);
        assert_eq!(a.counts.relationship, 3);
    }

    #[test]
    fn conversation_is_cut_from_the_last_section_backwards_and_oldest_line_first() {
        let kept = "【进行中的话题】\n- 旧话题\n- 新话题\n【未说出的念头】\n- 新想法\n\n";
        let a = assemble(layered(), &Budgets { conversation: estimate_tokens(kept), ..defaults() });
        assert_eq!(a.sections["participation"], "");
        assert_eq!(a.sections["memory"], kept);
        assert_eq!((a.cut.conversation, a.counts.conversation), (2, 3));
        let a = assemble(layered(), &Budgets { conversation: 1, ..defaults() });
        assert_eq!(a.sections["memory"], "");
        assert_eq!((a.cut.conversation, a.counts.conversation), (5, 0));
        assert_eq!(a.sections["impressions"], "【对群友的印象】\n- 甲：爱猫\n- 乙：爱狗\n\n", "relationship is never cut");
    }

    #[test]
    fn material_keeps_the_leading_items_that_fit_its_remaining_budget_and_item_cap() {
        let (_root, context) = alert_fixture();
        let cfg = json!({});
        let conn = crate::memory::open_ready_for_runtime(&context).unwrap();
        for content in ["first", "second", "third"] {
            crate::memory::write_memory(
                &conn,
                &crate::memory::MemoryInput {
                    owner_type: "session",
                    owner_id: "group:6",
                    scope: "group",
                    kind: "fact",
                    subject: None,
                    content,
                    tags: None,
                    source: "fixture",
                    importance: 0.5,
                },
            )
            .unwrap();
        }
        drop(conn);
        let store = crate::memory::open_store(&context, &cfg).unwrap();
        let rows = store
            .for_reader("group:6")
            .visible_hits_by_ids(&[1, 2, 3], 1)
            .unwrap();
        let mut fit = MaterialFit {
            items: 2,
            tokens: 1000,
            has_exact_history: true,
        };
        let two = fit.render(&rows, (0, &[]), &cfg);
        assert_eq!(two.recalled, [1, 2]);
        assert!(two.block.contains(crate::prompt::RECALL_FOOTER_EXACT));
        fit.items = 3;
        fit.tokens = estimate_tokens(&two.block);
        assert_eq!(fit.render(&rows, (0, &[]), &cfg).recalled, [1, 2]);
        fit.tokens -= 1;
        assert_eq!(fit.render(&rows, (0, &[]), &cfg).recalled, [1]);
        fit.tokens = 0;
        assert!(fit.render(&rows, (0, &[]), &cfg).recalled.is_empty());
    }

    #[test]
    fn budgets_are_read_from_runtime_configuration_with_the_starting_defaults() {
        assert_eq!(defaults(), Budgets { identity: 1500, relationship: 1500, conversation: 800, material: 1000, material_items: 5 });
        let cfg = json!({"memory":{"layers":{"identityTokens":900,"relationshipTokens":700,"conversationTokens":300,"materialTokens":200,"materialItems":2}}});
        assert_eq!(Budgets::from_cfg(&cfg), Budgets { identity: 900, relationship: 700, conversation: 300, material: 200, material_items: 2 });
        let bad = json!({"memory":{"layers":{"identityTokens":0,"conversationTokens":"300","materialItems":21}}});
        assert_eq!(Budgets::from_cfg(&bad), defaults());
    }

    #[test]
    fn material_items_default_to_the_recall_depth_unless_configured() {
        let depth = |k: u64| json!({"memory":{"inject":{"relatedTopK":k}}});
        assert_eq!(Budgets::from_cfg(&depth(8)).material_items, 5, "the default follows relatedTopK capped at 5");
        assert_eq!(Budgets::from_cfg(&depth(21)).material_items, 5, "an out-of-range relatedTopK uses the starting default");
        let both = json!({"memory":{"inject":{"relatedTopK":8},"layers":{"materialItems":3}}});
        assert_eq!(Budgets::from_cfg(&both).material_items, 3, "an explicit materialItems wins");
    }

    #[test]
    fn token_estimate_counts_han_characters_one_each_and_ascii_by_fours() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("小鲸鱼"), 3);
        assert_eq!(estimate_tokens("abcd"), 1);
        assert_eq!(estimate_tokens("abcde"), 2);
        assert_eq!(estimate_tokens("小a"), 2);
    }

    fn alert_fixture() -> (crate::runtime::tests::FixtureRoot, RuntimeContext) {
        let path = crate::install_root::development_root(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("her-briefing-alert-")),
        );
        let fix = crate::runtime::tests::runtime_fixture(
            path.clone(),
            &json!({"consoleToken":"fixture"}),
            &json!({"model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}),
        );
        (fix, RuntimeContext::from_root(&path).unwrap())
    }

    #[test]
    fn an_empty_identity_alerts_once_per_generation_and_relationship_only_in_the_owner_chat() {
        let sent = std::cell::RefCell::new(Vec::<String>::new());
        let notify = |text: &str, key: &str| { sent.borrow_mut().push(format!("{key}|{text}")); true };
        let cfg = json!({"ownerQQ": 8808});
        let empty = Counts::default();
        let (_fix, context) = alert_fixture();
        let scope = &context;
        assert_eq!(alert_empty_with(scope, &cfg, "group:5", "s", "e", 1, &empty, &notify), vec![Layer::Identity], "relationship is not checked in a group");
        assert_eq!(alert_empty_with(scope, &cfg, "group:5", "s", "e", 1, &empty, &notify), Vec::<Layer>::new(), "once per generation");
        assert_eq!(alert_empty_with(scope, &cfg, "group:5", "s", "e", 2, &empty, &notify), vec![Layer::Identity], "a new generation alerts again");
        assert_eq!(alert_empty_with(scope, &cfg, "private:8808", "s", "e", 1, &empty, &notify), vec![Layer::Identity, Layer::Relationship]);
        let full = Counts { identity: 1, relationship: 1, conversation: 0, material: 0 };
        assert_eq!(alert_empty_with(scope, &cfg, "private:8808", "s", "e", 3, &full, &notify), Vec::<Layer>::new(), "empty conversation or material never alerts");
        let sent = sent.into_inner();
        assert_eq!(sent.len(), 4, "{sent:?}");
        assert!(sent[0].starts_with("memory-layer-identity-group:5|") && sent[0].contains("身份"), "{sent:?}");
        assert!(sent[3].starts_with("memory-layer-relationship-private:8808|") && sent[3].contains("关系"), "{sent:?}");
    }

    #[test]
    fn an_empty_identity_alerts_again_for_another_session_of_the_same_key() {
        let notify = |_: &str, _: &str| true;
        let cfg = json!({"ownerQQ": 8808});
        let empty = Counts::default();
        let (_fix, context) = alert_fixture();
        let scope = &context;
        assert_eq!(alert_empty_with(scope, &cfg, "group:6", "sid-a", "epoch-1", 0, &empty, &notify), vec![Layer::Identity]);
        assert_eq!(alert_empty_with(scope, &cfg, "group:6", "sid-a", "epoch-1", 0, &empty, &notify), Vec::<Layer>::new(), "once per session");
        assert_eq!(alert_empty_with(scope, &cfg, "group:6", "sid-b", "epoch-1", 0, &empty, &notify), vec![Layer::Identity], "another session of the same key and generation alerts again");
        assert_eq!(alert_empty_with(scope, &cfg, "group:6", "sid-a", "epoch-2", 0, &empty, &notify), vec![Layer::Identity], "another epoch of the same session alerts again");
    }

    thread_local! {
        pub(super) static SHADOW_BASELINE: std::cell::Cell<
            Option<fn(&Result<Vec<her_memory::Hit>, String>)>,
        > = const { std::cell::Cell::new(None) };
    }

    #[test]
    fn w2_wake_shadow_reuses_one_reader_for_an_independent_sparse_reference() {
        use std::{cell::Cell, rc::Rc, sync::Arc};

        let (_root, mut context) = alert_fixture();
        let cfg = json!({"memory":{"enabled":true,"inject":{"relatedTopK":2}}});
        let conn = crate::memory::open_ready_for_runtime(&context).unwrap();
        for (content, importance) in [
            ("orchard compass lantern one", 0.0),
            ("orchard compass lantern two", 1.0),
        ] {
            crate::memory::write_memory(
                &conn,
                &crate::memory::MemoryInput {
                    owner_type: "session",
                    owner_id: "group:6",
                    scope: "group",
                    kind: "fact",
                    subject: None,
                    content,
                    tags: None,
                    source: "fixture",
                    importance,
                },
            )
            .unwrap();
        }
        // Only the frozen reference time keeps the later, higher-ranked row visible.
        conn.execute("UPDATE memory SET expires_at=101 WHERE id=2", [])
            .unwrap();
        drop(conn);
        context.shadow = Some(Arc::new(crate::eval::shadow::ShadowCapture::new_for_test(
            100,
            false,
            None,
            None,
            her_memory::RecallConfig {
                max_items: 1,
                ..Default::default()
            },
        )));
        SHADOW_BASELINE.with(|slot| {
            slot.set(Some(|baseline| {
                let rows = baseline.as_ref().expect("reference scoring failed");
                let ids: Vec<_> = rows.iter().map(|row| row.id).collect();
                assert_eq!(
                    ids,
                    [2, 1],
                    "the reference must use the default depth and frozen clock"
                );
            }))
        });
        let opens = Rc::new(Cell::new(0));
        let observed = Rc::clone(&opens);
        crate::memory::AFTER_WAKE_OPEN.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |_, error| {
                assert!(error.is_none(), "fixture must use an available store");
                observed.set(observed.get() + 1);
            }));
        });
        let started = Instant::now();
        let candidate = build_chatonly_material(
            &context,
            &cfg,
            "group:6",
            "active",
            &Default::default(),
            &crate::chat::Prompt::from("orchard compass lantern"),
            started,
        );
        let candidate = WakeRecallOutcome::finish_chatonly(&context, started, Ok(candidate));
        crate::memory::AFTER_WAKE_OPEN.with(|hook| drop(hook.borrow_mut().take()));
        assert!(
            SHADOW_BASELINE.with(|slot| slot.take().is_none()),
            "missing reference result"
        );
        assert_eq!(
            candidate.recalled,
            [2],
            "the candidate must keep its own depth"
        );
        eprintln!(
            "shadow reader opens={} candidate_ids={:?} reference_ids=[2,1] elapsed_ns={}",
            opens.get(),
            candidate.recalled,
            candidate.wake_elapsed_ns
        );
        assert_eq!(
            opens.get(),
            1,
            "reference scoring reopened the scoped store"
        );
    }

    #[test]
    fn w2_sql_deadline_expiry_on_wake_snapshot_falls_back_to_sparse_timeout() {
        let (_fix, context) = alert_fixture();
        let cfg = json!({"memory":{"enabled":true}});
        let conv = crate::conversation_state::Conversation::default();
        let store = crate::memory::open_store(&context, &cfg).unwrap();
        let expired = std::time::Instant::now() - std::time::Duration::from_millis(1);
        assert!(
            her_memory::SqlDeadlineGuard::arm(store.conn(), expired).is_err(),
            "expired wake deadline must trip SqlDeadlineGuard before running sparse snapshot SQL"
        );
        let err_path = classify_store_error("memory wake budget expired");
        assert_eq!(err_path, her_memory::RecallPath::SparseTimeout);
        let outcome = finish_wake_recall_after_snapshot(
            &context,
            &cfg,
            "group:6",
            &crate::prompt::WakeRecallQuery::default(),
            &her_memory::RecallConfig::default(),
            5,
            None,
            None,
            (0, Vec::new()),
            Some(err_path),
            MaterialFit {
                items: 5,
                tokens: 1000,
                has_exact_history: false,
            },
            None,
            None,
            WakeClock::new(expired - WAKE_RECALL_BUDGET),
        );
        assert_eq!(outcome.recall_path, her_memory::RecallPath::SparseTimeout);
        assert!(outcome.recalled.is_empty());
        let _ = conv;
    }

    #[test]
    fn missing_plan_cannot_admit_unverifiable_relationship_sections() {
        let (_fixture, context) = alert_fixture();
        let cfg = json!({"ownerQQ": 8808, "memory":{"enabled": true}});
        let key = "private:8808";
        let token = crate::social_state::ensure_or_rotate(&context, key, false).unwrap();
        crate::memory::open_store(&context, &cfg)
            .unwrap()
            .correct_card_line("8808", key, None, "fixture orchard", Some("owner:console"))
            .unwrap();
        let request = WakeRequest {
            context: &context,
            cfg: &cfg,
            key,
            token: &token,
            turn_id: "missing",
            receipt_id: "missing",
            sid: "missing",
            alert_epoch: "missing",
            reason: "private",
            prebuilt: "",
            include_token: false,
            snapshot: &InMemoryWakeSnapshot::empty(),
            memory_store: None,
        };
        let render = |source| {
            prepare_wake(
                &request,
                crate::briefing_delivery::fresh(key, &token),
                source,
                None,
                WakeClock::new(Instant::now()),
            )
            .unwrap()
        };
        let live = render(WakeSource::Live);
        assert!(live.core.current.text.contains("*** orchard"));
        assert!(!live.core.current.text.contains("fixture orchard"));
        let failed = render(WakeSource::MissingPlan(
            her_memory::RecallPath::SparseUnavailable,
        ));
        assert!(!failed.verified && failed.core.current.relationships.is_empty());
        assert!(!failed.core.current.text.contains("orchard"));
    }

    #[test]
    fn verified_empty_wake_preserves_observed_incarnation_and_keeps_installed_recalled() {
        let (_fix, context) = alert_fixture();
        let cfg = json!({"memory":{"enabled":true}, "harness":{"model":"fake-m"}});
        let store = crate::memory::open_store(&context, &cfg).unwrap();
        let db_inc = store.incarnation().unwrap();
        drop(store);

        let key = "group:890";
        crate::conversation_state::update_raw(&context, |doc| {
            doc["conversations"][key] = json!({
                "agentToken": "tok-ve",
                "unread": []
            });
            Ok(())
        })
        .map_err(|(_, e)| e)
        .unwrap();
        let state = crate::conversation_state::ConversationState::for_runtime(&context);

        let h_store = crate::harness::store::Store::open(&context).unwrap();
        let started = std::time::Instant::now();
        let outcome = build_chatonly_material(
            &context,
            &cfg,
            key,
            "tok-ve",
            &state.read(key).unwrap().unwrap(),
            &crate::chat::Prompt::from(""),
            started,
        );
        let outcome = WakeRecallOutcome::finish_chatonly(&context, started, Ok(outcome));
        assert_eq!(outcome.recall_path, her_memory::RecallPath::VerifiedEmpty);
        assert_eq!(
            outcome.memory_incarnation.as_deref(),
            Some(db_inc.as_str()),
            "VerifiedEmpty on healthy DB must preserve active DB incarnation"
        );

        let mut rec = crate::briefing_delivery::fresh(key, "tok-ve");
        rec["installed"] = json!({
            "generation": 0,
            "recalled": [42, 99],
            "memoryIncarnation": db_inc,
        });
        let plan = crate::briefing_delivery::plan(&rec);
        let hashes = BTreeMap::from([("identity", "h1".to_string())]);
        crate::briefing_delivery::hold(&mut rec, &plan, "t-ve-2", "rev-2", &hashes, &[]);
        rec["pending"]["memoryIncarnation"] = json!(outcome.memory_incarnation.clone().unwrap());

        std::fs::write(
            context.config_file().with_file_name("harness-api-key"),
            "synthetic-key",
        )
        .unwrap();
        let route = crate::harness::ModelRoute::for_conversation(&context, &cfg, key).unwrap();
        let req = crate::harness::TurnRequest {
            id: "t-ve-2".into(),
            conversation: key.into(),
            generation: "tok-ve".into(),
            prompt: "你好".into(),
            media: vec![],
            profile: crate::harness::MIMIC_PROFILE.into(),
            route,
            deadline: std::time::Duration::from_secs(10),
            tools: crate::harness::Tools::empty(),
            limits: crate::harness::Limits::from_config(&cfg),
        };
        let mut user_msg = genai::chat::ChatMessage::user("你好");
        h_store.admit_with_briefing(&req, &mut user_msg, Some(rec), None).unwrap();
        h_store.start_test_attempt(&req).unwrap();
        let ast = crate::harness::Event::Assistant {
            text: "在呢".into(),
            raw: json!({}),
            message: genai::chat::ChatMessage::assistant("在呢".to_string()),
        };
        h_store
            .finish_confirming_briefing(
                &req.id,
                &crate::harness::Status::Completed("在呢".into()),
                Some(&ast),
                None,
                Some(&[]),
                outcome.memory_incarnation.as_deref(),
            )
            .unwrap();
        let next_rec = h_store.wake_briefing(key, "tok-ve").unwrap();
        assert_eq!(
            next_rec["installed"]["recalled"],
            json!([42, 99]),
            "empty wake on same healthy DB must retain installed recalled IDs: {next_rec}"
        );
    }

    #[test]
    fn verbatim_reader_open_within_does_not_wait_wal_switch_on_locked_settings_db() {
        let (_fix, context) = alert_fixture();
        let settings_db = context.data_dir().join("settings.db");
        let writer = rusqlite::Connection::open(&settings_db).unwrap();
        writer
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS lock_probe(id INTEGER PRIMARY KEY);
                 PRAGMA locking_mode=EXCLUSIVE;
                 BEGIN EXCLUSIVE;",
            )
            .unwrap();

        let started = std::time::Instant::now();
        let deadline = started + std::time::Duration::from_millis(80);
        let view = json!({});
        let res = crate::harness::store::verbatim::read::Reader::open_within(
            &context,
            "private:1",
            &view,
            Some(deadline),
        );
        let elapsed = started.elapsed();
        let _ = writer.execute_batch("ROLLBACK;");
        assert!(
            res.is_err(),
            "locked settings.db under tight deadline must abort instead of waiting 5s WAL_SWITCH_WAIT"
        );
        assert!(
            elapsed < std::time::Duration::from_millis(400),
            "Reader::open_within blocked too long ({elapsed:?}), expected strict deadline bounding"
        );
    }
}
