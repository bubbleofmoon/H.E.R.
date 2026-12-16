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
    /// Material is filled in by the caller once recall has run (`material_fit`).
    pub counts: Counts,
    pub cut: Counts,
    /// What Identity and Relationship left of Material's budget.
    pub material_tokens: usize,
    /// Whole directory rows must fit what remains of Conversation.
    pub history_capacity: usize,
    pub material_items: usize,
}

impl Assembly {
    /// How many leading recalled items (best ranked first) fit Material's remaining budget and item cap.
    /// `overhead` is the header, footer and index hint the recall block adds around its items.
    pub fn material_fit(&self, items: &[String], overhead: usize) -> usize {
        if overhead > self.material_tokens { return 0; }
        let mut used = overhead;
        items.iter().take(self.material_items)
            .take_while(|item| { used += estimate_tokens(item); used <= self.material_tokens })
            .count()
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
    pub full_text: Option<String>,
    pub has_snapshot: bool,
    pub history_slot: crate::harness::history::index::Slot,
    pub instruction_spans: Vec<(usize, usize)>,
    pub full_instruction_spans: Vec<(usize, usize)>,
    /// Exact UTF-8 byte span of the injected Material recall block inside `text`.
    pub material_span: Option<(usize, usize)>,
    /// Exact UTF-8 byte span of the injected Material recall block inside `full_text`.
    pub full_material_span: Option<(usize, usize)>,
    pub recalled: Vec<i64>,
    pub recall_block: String,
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
    #[cfg_attr(not(test), allow(dead_code))]
    pub recall_path: her_memory::RecallPath,
    /// Measured Wake recall duration in nanoseconds.
    #[cfg_attr(not(test), allow(dead_code))]
    pub wake_elapsed_ns: u64,
    /// Whether the total Wake recall phase exceeded `WAKE_RECALL_BUDGET`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub wake_deadline_exceeded: bool,
    /// Database incarnation observed during Wake snapshot preparation.
    #[cfg_attr(not(test), allow(dead_code))]
    pub memory_incarnation: Option<String>,
}

struct CoreAssembly {
    text: String,
    full_text: Option<String>,
    has_snapshot: bool,
    history_slot: crate::harness::history::index::Slot,
    instruction_spans: Vec<(usize, usize)>,
    full_instruction_spans: Vec<(usize, usize)>,
    material_span: Option<(usize, usize)>,
    full_material_span: Option<(usize, usize)>,
    recalled: Vec<i64>,
    recall_block: String,
    layers: Counts,
    cut: Counts,
    revision: String,
    hashes: BTreeMap<&'static str, String>,
    carried: Vec<i64>,
    delivery_cfg: Value,
    admit_ai_through_seq: i64,
    crisis_through_seq: i64,
    crisis_alert: Option<crate::rules::CrisisMatch>,
    recall_path: her_memory::RecallPath,
    wake_elapsed_ns: u64,
    wake_deadline_exceeded: bool,
    memory_incarnation: Option<String>,
}

/// Outcome of bounded sparse-first / optional dense Wake Material recall.
pub(crate) struct WakeRecallOutcome {
    pub recall_block: String,
    pub recalled: Vec<i64>,
    pub offered: usize,
    pub recall_path: her_memory::RecallPath,
    pub wake_elapsed_ns: u64,
    pub wake_deadline_exceeded: bool,
    pub briefing_generation: u64,
    pub persona: Option<String>,
    pub memory_incarnation: Option<String>,
}

const WAKE_RECALL_BUDGET: std::time::Duration = std::time::Duration::from_millis(250);
const DENSE_FALLBACK_MARGIN: std::time::Duration = std::time::Duration::from_millis(40);

struct InitialWakeMemoryData {
    impression_groups: Vec<(String, Vec<String>)>,
    shared_history_groups: Vec<(String, Vec<String>)>,
    proactive_target: Option<String>,
    observed_incarnation: Option<String>,
    sparse_snapshot: Option<her_memory::SparseSnapshot>,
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
    held: &[i64],
    top_k: usize,
    observed_incarnation: Option<String>,
    sparse_snapshot: Option<her_memory::SparseSnapshot>,
    index_hint: (i64, Vec<String>),
    recall_error: Option<her_memory::RecallPath>,
    material_items_limit: usize,
    material_tokens_budget: usize,
    overhead: usize,
    fit_fn: &dyn Fn(&[String], usize) -> usize,
    has_exact_history: bool,
    wake_started: std::time::Instant,
    wake_deadline: std::time::Instant,
) -> WakeRecallOutcome {
    let has_sparse_snapshot = sparse_snapshot.is_some();
    let has_recall_error = recall_error.is_some();
    let record_done = |block: String,
                       recalled: Vec<i64>,
                       offered: usize,
                       recall_path: her_memory::RecallPath,
                       incarnation: Option<String>| {
        let total = wake_started.elapsed();
        let elapsed_ns = total.as_nanos().min(u64::MAX as u128) as u64;
        let deadline_exceeded = total > WAKE_RECALL_BUDGET;
        if let Some(shadow) = &context.shadow {
            shadow.record_wake_telemetry(
                elapsed_ns,
                deadline_exceeded,
                recall_path.clone(),
                estimate_tokens(&block),
                recalled.len(),
            );
            if has_sparse_snapshot && !has_recall_error {
                let result = if wake_query.sparse_query.trim().is_empty()
                    || top_k == 0
                    || !crate::memory::db_exists_for_runtime(context).unwrap_or(false)
                {
                    Ok(Vec::new())
                } else {
                    crate::memory::open_read_only_for_runtime(context)
                        .and_then(|conn| {
                            her_memory::MemoryStore::open_read_only_prepared(
                                conn,
                                crate::social_state::owner_conversation(cfg),
                            )
                        })
                        .and_then(|base_store| {
                            let base_reader = base_store.for_reader(key);
                            let base_rc = her_memory::RecallConfig {
                                reference_now_ms: shadow.recall_config().reference_now_ms,
                                ..her_memory::RecallConfig::default()
                            };
                            let rows = her_memory::recall_with_config(
                                &base_reader,
                                &wake_query.sparse_query,
                                None,
                                None,
                                top_k,
                                held,
                                &base_rc,
                            )
                            .map_err(|e| format!("independent shadow sparse recall failed: {e}"))?;
                            let items = crate::prompt::format_recall_items(&rows, cfg);
                            let fit_kept =
                                fit_fn(&items, overhead).min(material_items_limit);
                            let (_, kept_ids) = crate::prompt::render_recall_block(
                                &rows,
                                &items,
                                fit_kept,
                                material_tokens_budget,
                                (index_hint.0, index_hint.1.as_slice()),
                                has_exact_history,
                                cfg,
                            );
                            Ok(rows
                                .into_iter()
                                .filter(|h| kept_ids.contains(&h.id))
                                .collect())
                        })
                };
                shadow.record_sparse_baseline_result(wake_query.sparse_query.clone(), result);
            } else if matches!(recall_path, her_memory::RecallPath::VerifiedEmpty) {
                shadow.record_sparse_baseline_result(String::new(), Ok(Vec::new()));
            }
        }
        WakeRecallOutcome {
            recall_block: block,
            recalled,
            offered,
            recall_path,
            wake_elapsed_ns: elapsed_ns,
            wake_deadline_exceeded: deadline_exceeded,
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
            String::new(),
            Vec::new(),
            0,
            her_memory::RecallPath::DenseFallback(her_memory::DenseFallbackReason::Disabled),
            None,
        );
    }

    if let Some(err_path) = recall_error {
        if let Some(shadow) = &context.shadow {
            shadow.recall_failed();
        }
        return record_done(String::new(), Vec::new(), 0, err_path, None);
    }

    let hint_ref = (index_hint.0, index_hint.1.as_slice());
    let Some(snapshot) = sparse_snapshot else {
        return record_done(
            String::new(),
            Vec::new(),
            0,
            her_memory::RecallPath::VerifiedEmpty,
            observed_incarnation,
        );
    };
    let snap_incarnation = (!snapshot.incarnation.is_empty())
        .then(|| snapshot.incarnation.clone())
        .or(observed_incarnation);

    let sparse_items = crate::prompt::format_recall_items(&snapshot.fallback, cfg);
    let sparse_offered = sparse_items.len();
    let sparse_kept = fit_fn(&sparse_items, overhead).min(material_items_limit);
    let (sparse_block, sparse_recalled) = crate::prompt::render_recall_block(
        &snapshot.fallback,
        &sparse_items,
        sparse_kept,
        material_tokens_budget,
        hint_ref,
        has_exact_history,
        cfg,
    );

    if !snapshot.eligible || wake_query.dense_query.trim().is_empty() {
        let path = if sparse_recalled.is_empty() {
            her_memory::RecallPath::VerifiedEmpty
        } else {
            her_memory::RecallPath::SparseSuccess
        };
        return record_done(sparse_block, sparse_recalled, sparse_offered, path, snap_incarnation);
    }

    let Some(model) = dense_enabled_for_wake(context, cfg, recall_cfg) else {
        let (_, dense_channel) = recall_cfg.channel_policy();
        let reason = if dense_channel {
            her_memory::DenseFallbackReason::NotConfigured
        } else {
            her_memory::DenseFallbackReason::Disabled
        };
        return record_done(
            sparse_block,
            sparse_recalled,
            sparse_offered,
            her_memory::RecallPath::DenseFallback(reason),
            snap_incarnation,
        );
    };

    let dense_deadline = wake_deadline
        .checked_sub(DENSE_FALLBACK_MARGIN)
        .unwrap_or(wake_started);
    if std::time::Instant::now() >= dense_deadline {
        return record_done(
            sparse_block,
            sparse_recalled,
            sparse_offered,
            her_memory::RecallPath::DenseFallback(her_memory::DenseFallbackReason::DeadlineExceeded),
            snap_incarnation,
        );
    }

    let resources = crate::memory::model_resources(context);
    let pending = match model.try_start_query(resources, wake_query.dense_query.clone(), dense_deadline) {
        Ok(pending) => pending,
        Err(reason) => {
            return record_done(
                sparse_block,
                sparse_recalled,
                sparse_offered,
                her_memory::RecallPath::DenseFallback(map_dense_unavailable(reason)),
                snap_incarnation,
            );
        }
    };

    let (fingerprint, query_vec) = match pending.recv_before(dense_deadline) {
        Ok(pair) => pair,
        Err(reason) => {
            return record_done(
                sparse_block,
                sparse_recalled,
                sparse_offered,
                her_memory::RecallPath::DenseFallback(map_dense_unavailable(reason)),
                snap_incarnation,
            );
        }
    };

    if std::time::Instant::now() >= dense_deadline {
        return record_done(
            sparse_block,
            sparse_recalled,
            sparse_offered,
            her_memory::RecallPath::DenseFallback(her_memory::DenseFallbackReason::DeadlineExceeded),
            snap_incarnation,
        );
    }

    let ro_store = match crate::memory::open_read_only_for_wake(context, cfg, dense_deadline) {
        Ok(store) => store,
        Err(err) => {
            let reason = if err.contains("budget expired") || err.contains("timed out") {
                her_memory::DenseFallbackReason::DeadlineExceeded
            } else {
                her_memory::DenseFallbackReason::Unavailable
            };
            return record_done(
                sparse_block,
                sparse_recalled,
                sparse_offered,
                her_memory::RecallPath::DenseFallback(reason),
                snap_incarnation,
            );
        }
    };

    let top_k = crate::prompt::recall_top_k(cfg);
    let ro_reader = ro_store.for_reader(key);
    let hybrid_result = her_memory::complete_hybrid_from_snapshot_within(
        &ro_reader,
        &snapshot,
        &query_vec,
        &fingerprint,
        top_k,
        recall_cfg,
        Some(dense_deadline),
    );
    drop(ro_store);

    if std::time::Instant::now() >= wake_deadline {
        return record_done(
            sparse_block,
            sparse_recalled,
            sparse_offered,
            her_memory::RecallPath::DenseFallback(her_memory::DenseFallbackReason::DeadlineExceeded),
            snap_incarnation,
        );
    }

    match hybrid_result {
        Ok(Ok(hybrid_rows)) => {
            let hybrid_items = crate::prompt::format_recall_items(&hybrid_rows, cfg);
            let hybrid_offered = hybrid_items.len();
            let hybrid_kept = fit_fn(&hybrid_items, overhead).min(material_items_limit);
            let (hybrid_block, hybrid_recalled) = crate::prompt::render_recall_block(
                &hybrid_rows,
                &hybrid_items,
                hybrid_kept,
                material_tokens_budget,
                hint_ref,
                has_exact_history,
                cfg,
            );
            if std::time::Instant::now() >= wake_deadline {
                return record_done(
                    sparse_block,
                    sparse_recalled,
                    sparse_offered,
                    her_memory::RecallPath::DenseFallback(
                        her_memory::DenseFallbackReason::DeadlineExceeded,
                    ),
                    snap_incarnation,
                );
            }
            let path = if hybrid_recalled.is_empty() && sparse_recalled.is_empty() {
                her_memory::RecallPath::VerifiedEmpty
            } else {
                her_memory::RecallPath::HybridSuccess
            };
            record_done(hybrid_block, hybrid_recalled, hybrid_offered, path, snap_incarnation)
        }
        Ok(Err(reason)) => record_done(
            sparse_block,
            sparse_recalled,
            sparse_offered,
            her_memory::RecallPath::DenseFallback(reason),
            snap_incarnation,
        ),
        Err(_) => record_done(
            sparse_block,
            sparse_recalled,
            sparse_offered,
            her_memory::RecallPath::DenseFallback(her_memory::DenseFallbackReason::Unavailable),
            snap_incarnation,
        ),
    }
}

fn run_bounded_sql<T>(
    conn: &rusqlite::Connection,
    deadline: std::time::Instant,
    op: impl FnOnce() -> T,
) -> Result<T, String> {
    let guard = her_memory::SqlDeadlineGuard::arm(conn, deadline).map_err(str::to_string)?;
    let out = op();
    if guard.finish() {
        return Err("memory wake budget expired".to_string());
    }
    Ok(out)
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
    store: &crate::memory::MemoryStore,
    key: &str,
    wake_query: &crate::prompt::WakeRecallQuery,
    top_k: usize,
    held: &[i64],
    recall_cfg: &her_memory::RecallConfig,
    want_dense: bool,
    deadline: std::time::Instant,
) -> Result<(Option<her_memory::SparseSnapshot>, (i64, Vec<String>), Option<her_memory::RecallPath>), String> {
    let reader = store.for_reader(key);
    let hint = run_bounded_sql(store.conn(), deadline, || {
        match crate::memory::index_hint_within(&reader, &[], 8, Some(deadline)) {
            Ok(h) => Ok(h),
            Err(rusqlite::Error::SqliteFailure(code, _))
                if code.code == rusqlite::ErrorCode::OperationInterrupted =>
            {
                Err("memory wake budget expired".to_string())
            }
            Err(_) => Ok((0, Vec::new())),
        }
    })??;
    if wake_query.sparse_query.is_empty() && wake_query.dense_query.is_empty() {
        return Ok((None, hint, None));
    }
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
        Ok(snap) => Ok((Some(snap), hint, None)),
        Err(ref err) if sql_deadline_error(err) == "memory wake budget expired" => {
            Err("memory wake budget expired".to_string())
        }
        Err(_) => Ok((None, hint, Some(her_memory::RecallPath::SparseUnavailable))),
    }
}

fn with_wake_store_within<T>(
    context: &RuntimeContext,
    cfg: &Value,
    memory_store: Option<&crate::harness::TurnMemoryStore>,
    deadline: std::time::Instant,
    on_store: impl FnOnce(&crate::memory::MemoryStore) -> Result<T, String>,
    on_absent: impl FnOnce() -> T,
) -> Result<T, String> {
    match memory_store {
        Some(ts) => ts
            .with_store_within(context, cfg, deadline, on_store)
            .and_then(std::convert::identity),
        None if crate::memory::db_exists_for_runtime(context).unwrap_or(false) => {
            let store = crate::memory::open_store_within(context, cfg, deadline)?;
            on_store(&store)
        }
        None => Ok(on_absent()),
    }
}

/// Bounded 3-slot Wake Recall for admitted `chatonly` turns.
pub(crate) fn build_chatonly_material(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    generation: &str,
    conv: &crate::conversation_state::Conversation,
    messages: &[&str],
    memory_store: Option<&crate::harness::TurnMemoryStore>,
) -> WakeRecallOutcome {
    let wake_started = std::time::Instant::now();
    let wake_deadline = wake_started + WAKE_RECALL_BUDGET;
    let view = crate::model_view::with_blacklist(context, cfg);
    let budgets = Budgets::from_cfg(&view);
    let assembly = assemble(Vec::new(), &budgets);
    let wake_query = crate::prompt::build_wake_recall_query_within(
        context,
        conv,
        key,
        generation,
        crate::prompt::WakeInputMode::ChatOnly(messages),
        &view,
        Some(wake_deadline),
    );
    let has_exact_history = wake_query.has_eligible_checkpoint;
    let overhead = estimate_tokens(crate::prompt::RECALL_HEADER)
        + estimate_tokens(crate::prompt::recall_footer(has_exact_history))
        + crate::prompt::RECALL_HINT_MAX
        + 4;
    let recall_cfg = context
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
    let mut recall_error = None;
    let mut briefing_gen = 0u64;
    let mut held = Vec::new();
    let mut current_persona = crate::persona::briefing_identity(context, key);

    let fit_fn = |items: &[String], ovh: usize| assembly.material_fit(items, ovh);
    match crate::harness::store::Store::wake_briefing_if_present_within(
        context,
        key,
        generation,
        wake_deadline,
    ) {
        Err(err) => {
            recall_error = Some(classify_store_error(&err));
        }
        Ok(maybe_rec) => {
            let rec_opt = maybe_rec.map(|mut rec| {
                current_persona = apply_persona_bump(context, key, &mut rec);
                let plan = crate::briefing_delivery::plan(&rec);
                briefing_gen = plan.generation;
                held = plan.held;
                rec
            });

            if memory_enabled
                && (!wake_query.sparse_query.is_empty() || !wake_query.dense_query.is_empty())
            {
                let res = with_wake_store_within(
                    context,
                    &view,
                    memory_store,
                    wake_deadline,
                    |store| {
                        let cur_inc = run_bounded_sql(store.conn(), wake_deadline, || {
                            store.incarnation().ok()
                        })?;
                        if let Some(rec) = rec_opt.as_ref() {
                            crate::briefing_delivery::filter_held_for_incarnation(
                                rec,
                                &mut held,
                                cur_inc.as_deref(),
                            );
                        }
                        let (snap, hint, err) = collect_wake_snapshot_on_store(
                            store,
                            key,
                            &wake_query,
                            top_k,
                            &held,
                            &recall_cfg,
                            want_dense,
                            wake_deadline,
                        )?;
                        Ok((cur_inc, snap, hint, err))
                    },
                    || {
                        (
                            None,
                            Some(her_memory::SparseSnapshot {
                                incarnation: String::new(),
                                eligible: false,
                                fallback: Vec::new(),
                                fusion: Vec::new(),
                                excluded_sql: String::new(),
                            }),
                            (0, Vec::new()),
                            None,
                        )
                    },
                );
                match res {
                    Ok((cur_inc, snap, hint, err)) => {
                        observed_incarnation = cur_inc;
                        sparse_snapshot = snap;
                        index_hint = hint;
                        recall_error = err;
                    }
                    Err(err) => recall_error = Some(classify_store_error(&err)),
                }
            } else if memory_enabled {
                if let Ok(cur_inc) = with_wake_store_within(
                    context,
                    &view,
                    memory_store,
                    wake_deadline,
                    |store| {
                        run_bounded_sql(store.conn(), wake_deadline, || store.incarnation().ok())
                    },
                    || None,
                ) {
                    observed_incarnation = cur_inc;
                }
            }
        }
    }

    let mut outcome = finish_wake_recall_after_snapshot(
        context,
        &view,
        key,
        &wake_query,
        &recall_cfg,
        &held,
        top_k,
        observed_incarnation,
        sparse_snapshot,
        index_hint,
        recall_error,
        assembly.material_items,
        assembly.material_tokens,
        overhead,
        &fit_fn,
        has_exact_history,
        wake_started,
        wake_deadline,
    );
    outcome.briefing_generation = briefing_gen;
    outcome.persona = current_persona;
    outcome
}

#[allow(clippy::too_many_arguments)]
fn assemble_core(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    epoch_token: &str,
    turn_id: &str,
    reason: &str,
    prebuilt: &str,
    conv: &crate::conversation_state::Conversation,
    delivery: &crate::briefing_delivery::WakePlan,
    briefing_record: Option<&Value>,
    include_token: bool,
    redact_model_view: bool,
    redact_snapshot_in_assembler: bool,
    snapshot: &dyn WakeSnapshot,
    recall_store: Option<&crate::harness::TurnMemoryStore>,
    run_after_sections_hook: bool,
) -> Result<CoreAssembly, BriefingError> {
    use sha2::{Digest, Sha256};

    // Load the blacklist overlay at most once per wake so every section, recall item,
    // and snapshot formatting sees one consistent view.
    let delivery_cfg = if redact_model_view {
        crate::model_view::with_blacklist(context, cfg)
    } else {
        cfg.clone()
    };
    let cfg = &delivery_cfg;
    let budgets = Budgets::from_cfg(cfg);
    let persona_identity =
        crate::prompt::resolve_identity_for_budget(context, cfg, key, budgets.identity)?;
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
    let now = crate::prompt::now_ms();
    let generation_str = crate::social_state::generation(epoch_token);
    let memory_enabled = cfg
        .get("memory")
        .and_then(|m| m.get("enabled"))
        .and_then(Value::as_bool)
        != Some(false);
    let recall_cfg = context
        .shadow
        .as_ref()
        .map_or_else(her_memory::RecallConfig::default, |s| s.recall_config());
    let top_k = crate::prompt::recall_top_k(cfg);
    let want_dense = dense_enabled_for_wake(context, cfg, &recall_cfg).is_some();

    let history_view;
    let view = if redact_model_view {
        cfg
    } else {
        history_view = crate::model_view::with_blacklist(context, cfg);
        &history_view
    };
    let history_collected = crate::harness::history::index::collect(context, key, view)?;

    let operator_text = crate::initial_prompts::format_injection(context, cfg, key);
    let participation_text = format!(
        "参与参考基准：最后活动时间 {activity_at}\n{}",
        crate::prompt::participation_block_at(conv, activity_at)
    );
    let behaviour_text = crate::prompt_text::behaviour(context, cfg);
    let stickers_text = crate::prompt::sticker_line_with_view(context, cfg, cfg);
    let voice_text = crate::prompt::voice_tts_line_with_runtime(context, cfg, key);
    let sending_text = format!(
        "【发送规则】直接输出的文字不会发往 QQ；任何消息均须通过发送工具投递。\n\n{}",
        crate::prompt::recommendation_line(cfg, "send", "发送节奏")
    );
    let reply_text = crate::prompt::reply_line(cfg, &json!({}));
    let pre_sleep_text = crate::prompt::pre_sleep_line(cfg, key);
    let wake_rec_text = crate::prompt::recommendation_line(cfg, "wake", "唤醒建议");
    let wake_words_text = crate::wake_words::briefing_line_for_model(context, key, st, cfg);
    let rules_text = crate::rules::boundary_core_block(cfg).trim_end().to_string();

    // Contiguous end-to-end 250 ms Wake Recall phase holding one TurnMemoryStore open across cards,
    // shared history, and sparse/dense retrieval.
    let wake_started = std::time::Instant::now();
    let wake_deadline = wake_started + WAKE_RECALL_BUDGET;
    let wake_query = if memory_enabled {
        crate::prompt::build_wake_recall_query_within(
            context,
            conv,
            key,
            &generation_str,
            crate::prompt::WakeInputMode::Conversation,
            cfg,
            Some(wake_deadline),
        )
    } else {
        crate::prompt::WakeRecallQuery::default()
    };

    let fallback_initial = |err: Option<her_memory::RecallPath>, held_now: Vec<i64>| {
        (
            InitialWakeMemoryData {
                impression_groups: crate::prompt::impression_groups_with_store(cfg, None, conv, key, cfg),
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

    let (initial_data, effective_held) = match with_wake_store_within(
        context,
        cfg,
        recall_store,
        wake_deadline,
        |store| {
            let mut effective_held = delivery.held.clone();
            let cur_inc = run_bounded_sql(store.conn(), wake_deadline, || {
                store.incarnation().ok()
            })?;
            if let Some(rec) = briefing_record {
                crate::briefing_delivery::filter_held_for_incarnation(
                    rec,
                    &mut effective_held,
                    cur_inc.as_deref(),
                );
            }
            let impression_groups = run_bounded_sql(store.conn(), wake_deadline, || {
                crate::prompt::impression_groups_with_store(cfg, Some(store), conv, key, cfg)
            })?;
            let shared_history_groups = run_bounded_sql(store.conn(), wake_deadline, || {
                crate::prompt::shared_history_groups_with_store(cfg, Some(store), key, cfg)
            })?;
            let proactive_target = if reason == "proactiveCheck" {
                run_bounded_sql(store.conn(), wake_deadline, || {
                    crate::wake_sm::proactive_target_label_with_store(conv, key, Some(store))
                })?
            } else {
                None
            };
            let (sparse_snapshot, index_hint, recall_error) = if memory_enabled {
                collect_wake_snapshot_on_store(
                    store,
                    key,
                    &wake_query,
                    top_k,
                    &effective_held,
                    &recall_cfg,
                    want_dense,
                    wake_deadline,
                )?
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
        Err(err) => fallback_initial(
            memory_enabled.then(|| classify_store_error(&err)),
            delivery.held.clone(),
        ),
    };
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
                impression_groups,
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
    let overhead = estimate_tokens(crate::prompt::RECALL_HEADER)
        + estimate_tokens(crate::prompt::recall_footer(has_exact_history))
        + crate::prompt::RECALL_HINT_MAX
        + 4;
    let fit_fn = |items: &[String], ovh: usize| assembly.material_fit(items, ovh);
    let wake_recall = finish_wake_recall_after_snapshot(
        context,
        cfg,
        key,
        &wake_query,
        &recall_cfg,
        &effective_held,
        top_k,
        observed_incarnation,
        sparse_snapshot,
        index_hint,
        recall_error,
        assembly.material_items,
        assembly.material_tokens,
        overhead,
        &fit_fn,
        has_exact_history,
        wake_started,
        wake_deadline,
    );

    let sections = &assembly.sections;
    if run_after_sections_hook {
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
    let header = |full| -> (String, Vec<(usize, usize)>) {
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
        for (name, text) in sections {
            if full {
                if !text.is_empty() {
                    body.push_str(&format!("【简报节 {name}】\n"));
                    let start = body.len();
                    body.push_str(text);
                    if *name == "retrieval" || *name == "rules" {
                        spans.push((start, body.len()));
                    }
                    body.push_str("\n\n");
                }
            } else if delivery.changed(name, hashes.get(name).map(String::as_str)) {
                if text.is_empty() {
                    body.push_str(&format!("【删除简报节 {name}】旧内容已失效。\n\n"));
                } else {
                    body.push_str(&format!("【替换简报节 {name}】完整替换旧节：\n"));
                    let start = body.len();
                    body.push_str(text);
                    if *name == "retrieval" || *name == "rules" {
                        spans.push((start, body.len()));
                    }
                    body.push_str("\n\n");
                }
            }
        }
        if !full {
            body.push_str("【本轮发送】文本输出不会发送到 QQ；本轮要发言请调用发送工具。\n\n");
        }
        (body, spans)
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

    let held = effective_held;
    let (recall_block, recalled) = (wake_recall.recall_block, wake_recall.recalled);
    let mut layers = assembly.counts;
    layers.conversation += history.count;
    layers.material = recalled.len();
    let mut cut = assembly.cut;
    cut.conversation += history.cut;
    cut.material = wake_recall.offered.saturating_sub(recalled.len());
    let delta_material_span = (!recall_block.is_empty()).then(|| {
        let start = delta.len();
        delta.push_str(&recall_block);
        (start, delta.len())
    });
    delta.push_str(&crate::schedule::reminder_line_for_model(context, reason, cfg));
    delta.push_str(&crate::prompt::tail_for_model_with_target(
        reason,
        key,
        crate::wake::required_pre_sleep_ms(cfg, key),
        proactive_target.as_deref(),
        cfg,
    ));

    let packet = snapshot.fetch(key, epoch_token, turn_id)?;
    let through = st["lastReadThroughSeq"]
        .as_i64()
        .unwrap_or(0)
        .max(delivery.admit_ai_through_seq);
    let crisis_through = st["lastReadThroughSeq"]
        .as_i64()
        .unwrap_or(0)
        .max(delivery.crisis_through_seq);
    let mut admit_ai_through_seq = delivery.admit_ai_through_seq;
    let mut crisis_through_seq = delivery.crisis_through_seq;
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
                        owner_label: m.field("ownerLabel").and_then(Value::as_str).unwrap_or(""),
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
    let carried = held.iter().chain(&recalled).copied().collect();
    let clock = format!("{}\n\n{}", crate::prompt::clock_line(cfg, now), history.text);
    let shift = |spans: Vec<(usize, usize)>, extra_offset: usize| -> Vec<(usize, usize)> {
        spans
            .into_iter()
            .map(|(s, e)| (s + extra_offset, e + extra_offset))
            .collect()
    };
    let (hdr, hdr_spans) = header(full);
    let mut instruction_spans = shift(hdr_spans, clock.len());
    instruction_spans.extend(shift(delta_spans.clone(), clock.len() + hdr.len()));
    let material_span = delta_material_span
        .map(|(s, e)| (s + clock.len() + hdr.len(), e + clock.len() + hdr.len()));
    let text = format!("{clock}{hdr}{delta}{snapshot_text}");
    let (full_text, full_instruction_spans, full_material_span) = if !include_token && !full {
        let (full_hdr, full_hdr_spans) = header(true);
        let mut full_spans = shift(full_hdr_spans, clock.len());
        full_spans.extend(shift(delta_spans, clock.len() + full_hdr.len()));
        let full_mat_span = delta_material_span
            .map(|(s, e)| (s + clock.len() + full_hdr.len(), e + clock.len() + full_hdr.len()));
        (
            Some(format!("{clock}{full_hdr}{delta}{snapshot_text}")),
            full_spans,
            full_mat_span,
        )
    } else {
        (None, Vec::new(), None)
    };
    Ok(CoreAssembly {
        text,
        full_text,
        has_snapshot: !snapshot_text.is_empty(),
        history_slot: crate::harness::history::index::Slot {
            capacity: assembly.history_capacity,
            present: history.count != 0,
        },
        instruction_spans,
        full_instruction_spans,
        material_span,
        full_material_span,
        recalled,
        recall_block,
        layers,
        cut,
        revision,
        hashes,
        carried,
        delivery_cfg,
        admit_ai_through_seq,
        crisis_through_seq,
        crisis_alert,
        recall_path: wake_recall.recall_path,
        wake_elapsed_ns: wake_recall.wake_elapsed_ns,
        wake_deadline_exceeded: wake_recall.wake_deadline_exceeded,
        memory_incarnation: wake_recall.memory_incarnation,
    })
}

fn apply_persona_bump(
    context: &RuntimeContext,
    key: &str,
    record: &mut Value,
) -> Option<String> {
    let persona = crate::persona::briefing_identity(context, key);
    let identity = json!(persona);
    let active_in_gen = (record["installed"].is_object()
        && record["installed"]["generation"] == record["generation"])
        || (record["confirmedRecalled"].is_array()
            && record["confirmedGeneration"].as_u64() == record["generation"].as_u64()
            && record["persona"].is_string());
    if active_in_gen && record["persona"] != identity {
        crate::briefing_delivery::next_generation(record);
    }
    record["persona"] = identity;
    persona
}

/// Assemble a wake briefing, check persona generation races, hold the pending briefing in `record`,
/// and emit at-most-once empty protected-layer owner alerts. Recall hits are NOT counted here; callers
/// must call `record_recall_hits` only once delivery is accepted.
pub(crate) fn assemble_wake(
    req: &WakeRequest<'_>,
    record: &mut Value,
) -> Result<AssembledWake, BriefingError> {
    let persona = apply_persona_bump(req.context, req.key, record);
    let delivery = crate::briefing_delivery::plan(record);
    let conv = crate::conversation_state::ConversationState::for_runtime(req.context)
        .read_optional_document()
        .map_err(|(_, e)| e)?
        .conversation(req.key)
        .unwrap_or_default();
    if conv.token() != Some(req.token) {
        return Err(BriefingError::Other("wake epoch changed before briefing".into()));
    }
    let out = match assemble_core(
        req.context,
        req.cfg,
        req.key,
        req.token,
        req.turn_id,
        req.reason,
        req.prebuilt,
        &conv,
        &delivery,
        Some(record),
        req.include_token,
        true,
        req.include_token,
        req.snapshot,
        req.memory_store,
        true,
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
    if crate::persona::briefing_identity(req.context, req.key) != persona {
        return Err(BriefingError::Other(WAKE_BRIEFING_CHANGED.into()));
    }
    if !crate::briefing_delivery::hold(
        record,
        &delivery,
        req.receipt_id,
        &out.revision,
        &out.hashes,
        &out.carried,
    ) {
        return Err(BriefingError::Other(WAKE_BRIEFING_CHANGED.into()));
    }
    crate::briefing_delivery::note_admit_ai_seq(record, out.admit_ai_through_seq);
    crate::briefing_delivery::note_crisis_seq(record, out.crisis_through_seq);
    if let (Some(inc), Some(pending)) = (
        out.memory_incarnation.as_deref(),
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
    Ok(AssembledWake {
        #[cfg(test)]
        record: record.clone(),
        text: out.text,
        full_text: out.full_text,
        has_snapshot: out.has_snapshot,
        history_slot: out.history_slot,
        instruction_spans: out.instruction_spans,
        full_instruction_spans: out.full_instruction_spans,
        material_span: out.material_span,
        full_material_span: out.full_material_span,
        recalled: out.recalled,
        recall_block: out.recall_block,
        layers: out.layers,
        cut: out.cut,
        alerted,
        generation: delivery.generation,
        full: delivery.full,
        recall_path: out.recall_path,
        wake_elapsed_ns: out.wake_elapsed_ns,
        wake_deadline_exceeded: out.wake_deadline_exceeded,
        memory_incarnation: out.memory_incarnation,
    })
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
) -> Result<AssembledWake, BriefingError> {
    let _ = apply_persona_bump(context, key, record);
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
    let out = match assemble_core(
        context,
        cfg,
        key,
        token,
        turn_id,
        reason,
        prebuilt,
        &conv,
        &delivery,
        Some(record),
        false,
        true,
        false,
        &snapshot,
        memory_store,
        false,
    ) {
        Ok(out) => out,
        Err(BriefingError::IdentityUnavailable(err)) => {
            alert_identity_unavailable(context, cfg, key, sid, alert_epoch, delivery.generation, &err);
            return Err(BriefingError::IdentityUnavailable(err));
        }
        Err(other) => return Err(other),
    };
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
            out.memory_incarnation.as_deref(),
            record.get_mut("pending").and_then(Value::as_object_mut),
        ) {
            pending.insert("memoryIncarnation".into(), json!(inc));
        }
    }
    Ok(AssembledWake {
        #[cfg(test)]
        record: record.clone(),
        text: out.text,
        full_text: out.full_text,
        has_snapshot: out.has_snapshot,
        history_slot: out.history_slot,
        instruction_spans: out.instruction_spans,
        full_instruction_spans: out.full_instruction_spans,
        material_span: out.material_span,
        full_material_span: out.full_material_span,
        recalled: out.recalled,
        recall_block: out.recall_block,
        layers: out.layers,
        cut: out.cut,
        alerted: Vec::new(),
        generation: delivery.generation,
        full: true,
        recall_path: out.recall_path,
        wake_elapsed_ns: out.wake_elapsed_ns,
        wake_deadline_exceeded: out.wake_deadline_exceeded,
        memory_incarnation: out.memory_incarnation,
    })
}

#[cfg(test)]
pub(crate) fn assemble_test_wake(req: &WakeRequest<'_>) -> Result<AssembledWake, BriefingError> {
    let epoch = crate::social_state::generation(req.token);
    let mut record = crate::harness::Harness::wake_briefing_if_present(req.context, req.key, &epoch)?
        .unwrap_or_else(|| crate::briefing_delivery::fresh(req.key, &epoch));
    assemble_wake(req, &mut record)
}

/// Preview the next wake briefing or recall block using identical delta, fallback, budgeting,
/// persona-bump, and empty-layer detection rules, without granting receipts, mutating briefing state,
/// sending owner alerts, or counting recall hits.
pub(crate) fn preview_wake(req: &WakePreviewRequest<'_>) -> Result<AssembledWake, BriefingError> {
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
    let mut record = if !token.is_empty() {
        let gen_epoch = crate::send_outbox::token_epoch(token);
        if let Some(rec) = crate::harness::Harness::wake_briefing_if_present(req.context, req.key, &gen_epoch)?
            .filter(|rec| rec["installed"].is_object() || rec["confirmedRecalled"].is_array())
        {
            rec
        } else {
            crate::briefing_delivery::fresh(req.key, &gen_epoch)
        }
    } else {
        crate::briefing_delivery::fresh(req.key, "")
    };
    let _ = apply_persona_bump(req.context, req.key, &mut record);
    let delivery = crate::briefing_delivery::plan(&record);
    let out = assemble_core(
        req.context,
        req.cfg,
        req.key,
        token,
        "",
        req.reason,
        req.prebuilt,
        conv,
        &delivery,
        Some(&record),
        req.include_token,
        req.redact_model_view,
        req.redact_model_view,
        req.snapshot,
        req.recall_store,
        false,
    )?;
    let alerted = empty_protected(&out.layers, req.key, &out.delivery_cfg);
    Ok(AssembledWake {
        #[cfg(test)]
        record: record.clone(),
        text: out.text,
        full_text: out.full_text,
        has_snapshot: out.has_snapshot,
        history_slot: out.history_slot,
        instruction_spans: out.instruction_spans,
        full_instruction_spans: out.full_instruction_spans,
        material_span: out.material_span,
        full_material_span: out.full_material_span,
        recalled: out.recalled,
        recall_block: out.recall_block,
        layers: out.layers,
        cut: out.cut,
        alerted,
        generation: delivery.generation,
        full: delivery.full,
        recall_path: out.recall_path,
        wake_elapsed_ns: out.wake_elapsed_ns,
        wake_deadline_exceeded: out.wake_deadline_exceeded,
        memory_incarnation: out.memory_incarnation,
    })
}

/// Render the recall block that the next wake would inject for `st` using the shared assembler
/// budgets and held-memory rules, without holding a `MemoryStore` across dense inference,
/// granting receipts, or counting search hits.
pub(crate) fn preview_recall_block(
    context: &RuntimeContext,
    cfg: &Value,
    st: &Value,
    key: &str,
) -> String {
    let turn_store = crate::harness::TurnMemoryStore::new();
    preview_recall_block_inner(context, cfg, st, key, Some(&turn_store))
}

fn preview_recall_block_inner(
    context: &RuntimeContext,
    cfg: &Value,
    st: &Value,
    key: &str,
    recall_store: Option<&crate::harness::TurnMemoryStore>,
) -> String {
    struct EmptyWakeSnapshot;
    impl WakeSnapshot for EmptyWakeSnapshot {
        fn fetch(&self, _key: &str, _token: &str, _turn_id: &str) -> Result<Option<Value>, String> {
            Ok(None)
        }
    }
    let conv = crate::conversation_state::Conversation::from_value(st).unwrap_or_default();
    preview_wake(&WakePreviewRequest {
        context,
        cfg,
        key,
        reason: "atMention",
        prebuilt: "",
        conversation: Some(&conv),
        include_token: false,
        redact_model_view: true,
        snapshot: &EmptyWakeSnapshot,
        recall_store,
    })
    .map(|preview| preview.recall_block)
    .unwrap_or_default()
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
        let items: Vec<String> = ["- [fact] 第一条", "- [fact] 第二条", "- [fact] 第三条"].map(String::from).to_vec();
        let one = estimate_tokens(&items[0]);
        let mut a = assemble(Vec::new(), &Budgets { material: one * 2, ..defaults() });
        assert_eq!(a.material_fit(&items, 0), 2);
        a.material_items = 1;
        assert_eq!(a.material_fit(&items, 0), 1);
        a.material_tokens = 0;
        assert_eq!(a.material_fit(&items, 0), 0);
    }

    #[test]
    fn material_fit_counts_the_recall_block_overhead_against_the_budget() {
        let ten = "小".repeat(10);
        let eleven = "小".repeat(11);
        let items = vec![ten.clone()];
        let a = assemble(Vec::new(), &Budgets { material: 17, ..defaults() });
        assert_eq!(a.material_fit(&items, 7), 1, "overhead 7 + a 10-token item fits 17");
        assert_eq!(a.material_fit(&[eleven], 7), 0, "overhead 7 + an 11-token item does not fit 17");
        assert_eq!(a.material_fit(&items, 8), 0, "overhead 8 + a 10-token item does not fit 17");
        assert_eq!(a.material_fit(&items, 18), 0, "an overhead above the budget fits nothing");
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
            &[],
            5,
            None,
            None,
            (0, Vec::new()),
            Some(err_path),
            5,
            1000,
            20,
            &|items, _ovh| items.len(),
            false,
            std::time::Instant::now(),
            expired,
        );
        assert_eq!(outcome.recall_path, her_memory::RecallPath::SparseTimeout);
        assert!(outcome.recalled.is_empty());
        let _ = conv;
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
        let turn_store = crate::harness::TurnMemoryStore;
        let outcome = build_chatonly_material(
            &context,
            &cfg,
            key,
            "tok-ve",
            &state.read(key).unwrap().unwrap(),
            &[""],
            Some(&turn_store),
        );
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
        let user_msg = genai::chat::ChatMessage::user("你好");
        let _ = h_store.admit_with_briefing(&req, &user_msg, Some(rec)).unwrap();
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
