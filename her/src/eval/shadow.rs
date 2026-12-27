//! Local deterministic Windows ~200-turn Shadow run evaluator (`her-cli eval shadow`, #36).
//! Replays past incoming turns against a throwaway copy of `memory.db` and `config.json` using
//! in-process model and OneBot captures, with no network calls and strict
//! sparse-only (`slice-1`) recall without mutating `--runtime-root`.

use super::{load_effective_config_readonly, validate_eval_root};
use crate::config::Mode;
use crate::conversation_state::{ConversationState, UnreadMessage};
use crate::faithfulness_eval::{FaithfulnessThresholds, ShadowRunThresholds};
use crate::runtime::RuntimeContext;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;
use crate::loopback_http::{Deadlines, HttpError, HttpResponse, ResponseLimits};

#[path = "shadow_paired.rs"]
pub mod paired;

#[cfg(test)]
#[path = "shadow_strategies_tests.rs"]
mod strategies;

const USAGE: &str = "\
usage: her-cli eval shadow --synthetic-score-checks --json
       her-cli eval shadow --runtime-root <root> --history <file.jsonl> [--persona <file.json>] [--thresholds <file.json>] [--turns <N=200>] [--private-target <N=80>] [--group-target <N=120>] [--spot-check-out <file.json>] [--paired --gold-labels <file.json> [--provenance <synthetic|private>] [--synthetic-fixture-embeddings <file.json>] [--replay-id <id>]] [--json]";

const DEFAULT_TURNS: usize = 200;
const DEFAULT_PRIVATE_TARGET: usize = 80;
const DEFAULT_GROUP_TARGET: usize = 120;
const MAX_SPOT_CHECK_SAMPLES: usize = 20;
const MIN_PRIVATE_SNIPPET_CHARS: usize = 8;
const SHADOW_MODEL_ID: &str = "shadow-eval-model";
const SHADOW_API_KEY: &str = "shadow-eval-key";
const SHADOW_BOT_ID: &str = "9001";

static SHADOW_SEQ: AtomicU64 = AtomicU64::new(1);

/// Configuration options for single-arm offline Shadow evaluation (`her-cli eval shadow`).
#[derive(Clone, Debug)]
pub struct ShadowOptions {
    pub runtime_root: PathBuf,
    pub history_path: PathBuf,
    pub persona_path: Option<PathBuf>,
    pub thresholds_path: Option<PathBuf>,
    pub turns: usize,
    pub private_target: usize,
    pub group_target: usize,
    pub spot_check_out: Option<PathBuf>,
}

/// Summary report emitted by single-arm offline Shadow evaluation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShadowRunReport {
    pub ok: bool,
    pub thresholds_version: u32,
    pub approval_status: String,
    pub recall_mode: String,
    pub turns_selected: usize,
    pub turns_replayed: usize,
    pub private_turns: usize,
    pub group_turns: usize,
    pub skipped_history_lines: usize,
    pub migration_status: String,
    pub migrated_cards: usize,
    pub private_leak_patterns: usize,
    pub qq_sends: usize,
    pub scope_leaks: usize,
    pub identity_drops: usize,
    pub unexpected_deferrals: usize,
    pub duplicate_recalls_per_gen: usize,
    pub max_recalled_items_seen: usize,
    pub baseline: String,
    pub in_process_model_requests: usize,
    pub slice1_hit_turns: usize,
    pub slice1_total_hits: usize,
    pub candidate_hit_turns: usize,
    pub candidate_total_hits: usize,
    pub slice1_mismatches: usize,
    pub spot_check_count: usize,
    pub failures: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SpotCheckHit {
    id: i64,
    kind: String,
    scope: String,
    content: String,
    score: f64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SpotCheckSample {
    conversation_kind: String,
    query: String,
    candidate_ids: Vec<i64>,
    slice1_hits: Vec<SpotCheckHit>,
}

#[derive(Clone, Debug)]
pub(super) struct HistoryTurn {
    pub(super) line_idx: usize,
    pub(super) mid: Option<String>,
    pub(super) conv: String,
    pub(super) is_private: bool,
    pub(super) sender_id: String,
    pub(super) sender_name: String,
    pub(super) time_ms: i64,
    pub(super) plain: String,
}

impl HistoryTurn {
    pub(super) fn turn_key(&self) -> String {
        self.mid
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("{}|{}", self.conv, self.line_idx))
    }
}

pub(crate) struct DisposableShadowRoot {
    pub(super) path: PathBuf,
    retired: Option<mpsc::SyncSender<std::io::Result<()>>>,
}

impl DisposableShadowRoot {
    fn create() -> Result<Self, String> {
        let seq = SHADOW_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "her-shadow-eval-{}-{seq}",
            std::process::id()
        ));
        crate::install_root::check_development_path(&root)?;
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder
            .create(&root)
            .map_err(|e| format!("failed to create disposable shadow root: {}", e.kind()))?;
        let mut dir = Self {
            path: root,
            retired: None,
        };
        crate::guarded_fs::restrict_path(&dir.path, crate::guarded_fs::AclPolicy::OwnerOnly)
            .map_err(|_| "shadow staging permissions unavailable")?;
        let canonical = fs::canonicalize(&dir.path).map_err(|e| {
            format!(
                "failed to canonicalize disposable shadow root: {}",
                e.kind()
            )
        })?;
        crate::install_root::check_development_path(&canonical)?;
        dir.path = canonical;
        Ok(dir)
    }
}

impl Drop for DisposableShadowRoot {
    fn drop(&mut self) {
        let result = fs::remove_dir_all(&self.path);
        if let Some(retired) = self.retired.take() {
            if retired.send(result).is_err() {
                crate::safe_eprintln!("[shadow] arm retired after the evaluator stopped waiting");
            }
        } else if let Err(error) = result {
            crate::safe_eprintln!("[shadow] disposable root cleanup failed ({:?})", error.kind());
        }
    }
}

/// Exclusive in-process capture sink bound to a disposable `RuntimeContext` for Shadow runs.
/// No service, setting, or dependency URL can construct this sender; events drain per turn.
pub(crate) struct ShadowCapture {
    // Cached contexts need not hold an arm open. Only work which can
    // outlive its Wake takes a strong reference, before dispatch.
    root: Option<std::sync::Weak<DisposableShadowRoot>>,
    events: mpsc::Sender<ShadowEvent>,
    reference_now_ms: i64,
    pub(crate) allow_dense: bool,
    pub(crate) dense_model: Option<her_memory::DenseModel>,
    pub(crate) model_resources: Option<std::sync::Arc<dyn her_memory::ModelResources>>,
    pub(crate) recall_config: her_memory::RecallConfig,
    #[cfg(test)]
    pub(crate) expire_sparse: AtomicBool,
}

impl std::fmt::Debug for ShadowCapture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShadowCapture")
            .field("reference_now_ms", &self.reference_now_ms)
            .field("allow_dense", &self.allow_dense)
            .field("has_dense_model", &self.dense_model.is_some())
            .field("has_model_resources", &self.model_resources.is_some())
            .field("recall_config", &self.recall_config)
            .finish()
    }
}

/// Estimate the actual post-fit message parts and the offered function
/// definitions. Keep the menu separate from the text used by identity checks.
struct ShadowRequest {
    text: String,
    menu: String,
    message_tokens: usize,
    schema_tokens: usize,
}

impl ShadowRequest {
    fn submitted(messages: &[genai::chat::ChatMessage], tools: &[genai::chat::Tool]) -> Self {
        let menu = if tools.is_empty() {
            String::new()
        } else {
            let definitions = tools
                .iter()
                .map(|tool| {
                    serde_json::json!({
                        "type": "function",
                        "function": {
                            "name": tool.name,
                            "description": tool.description,
                            "parameters": tool.schema,
                            "strict": tool.strict.unwrap_or(false),
                        }
                    })
                })
                .collect::<Vec<_>>();
            serde_json::json!({"tools": definitions}).to_string()
        };
        let text = messages
            .iter()
            .filter_map(|m| m.content.joined_texts())
            .collect::<Vec<_>>()
            .join("\n");
        Self {
            text,
            message_tokens: crate::harness::budget::estimate(messages, true) as usize,
            schema_tokens: crate::harness::budget::text_tokens(&menu) as usize,
            menu,
        }
    }

    fn total(&self) -> usize {
        self.message_tokens + self.schema_tokens
    }

    /// Count only a shared menu and the shared text prefix. Keep provider
    /// cache usage unknown for these in-process observations.
    fn repeated_prefix(&self, previous: &Self) -> usize {
        if self.menu != previous.menu {
            return 0;
        }
        let end = common_prefix_len_char_boundary(&previous.text, &self.text);
        self.schema_tokens + crate::harness::budget::text_tokens(&self.text[..end]) as usize
    }
}

enum ShadowEvent {
    Model(ShadowRequest),
    SubmittedMaterial(usize, Vec<i64>),
    AdmittedAlert,
    DeniedSend,
    BaselineResult {
        query: String,
        hits: Result<Vec<her_memory::Hit>, String>,
    },
    WakeTelemetry {
        elapsed_ns: u64,
        deadline_exceeded: bool,
        recall_path: her_memory::RecallPath,
        material_tokens: usize,
        recalled_count: usize,
    },
    FailedRead(&'static str),
}

// Independent of scoring. A reader can report after a timeout, even in a
// later drain. Keep actual stages regardless of the next timing sample.
#[cfg(any(test, all(debug_assertions, feature = "parity-clock")))]
#[derive(Default)]
struct ReplayTrace {
    events: Vec<&'static str>,
    observed: bool,
    inferred: std::collections::BTreeSet<&'static str>,
}

#[cfg(any(test, all(debug_assertions, feature = "parity-clock")))]
impl ReplayTrace {
    fn record(&mut self, event: &ShadowEvent) {
        use her_memory::RecallPath::{SparseTimeout, SparseUnavailable};
        match event {
            ShadowEvent::AdmittedAlert => self.events.push("admitted-alert"),
            ShadowEvent::DeniedSend => self.events.push("denied-send"),
            ShadowEvent::FailedRead(stage) => {
                self.observed = true;
                self.events.push(match *stage {
                    "history reader" => "history-reader",
                    "history cues" => "history-cues",
                    "history directory" => "history-directory",
                    "briefing plan" => "briefing-plan",
                    "memory open" => "memory-open",
                    "memory identity" => "memory-identity",
                    "relationship" => "relationship",
                    "sparse snapshot" => "sparse-snapshot",
                    _ => "unknown",
                });
            }
            ShadowEvent::WakeTelemetry {
                recall_path: SparseTimeout | SparseUnavailable, deadline_exceeded, ..
            } => {
                self.inferred.insert(if *deadline_exceeded { "handoff" } else { "selection" });
            }
            _ => {}
        }
    }

    fn codes(mut self) -> Vec<&'static str> {
        if !self.observed {
            self.events.extend(self.inferred);
        }
        self.events
    }
}

impl ShadowCapture {
    #[cfg(test)]
    pub(crate) fn new_for_test(
        reference_now_ms: i64,
        allow_dense: bool,
        dense_model: Option<her_memory::DenseModel>,
        model_resources: Option<std::sync::Arc<dyn her_memory::ModelResources>>,
        recall_config: her_memory::RecallConfig,
    ) -> Self {
        let (events, _rx) = mpsc::channel();
        Self {
            root: None,
            events,
            reference_now_ms,
            allow_dense,
            dense_model,
            model_resources,
            recall_config,
            expire_sparse: AtomicBool::new(false),
        }
    }

    pub(crate) fn reader_lease(
        context: &RuntimeContext,
    ) -> Result<Option<Arc<DisposableShadowRoot>>, &'static str> {
        context
            .shadow
            .as_ref()
            .and_then(|capture| capture.root.as_ref())
            .map(|owner| owner.upgrade().ok_or("shadow arm has retired"))
            .transpose()
    }

    fn record(&self, event: ShadowEvent) {
        if self.events.send(event).is_err() {
            crate::safe_eprintln!("[shadow] capture receiver unavailable");
        }
    }

    pub(crate) fn model_request(
        &self,
        messages: &[genai::chat::ChatMessage],
        tools: &[genai::chat::Tool],
    ) {
        self.record(ShadowEvent::Model(ShadowRequest::submitted(
            messages, tools,
        )));
    }

    /// Record the final post-filter Material cost and ordered IDs at actual submission.
    pub(crate) fn submitted_material(&self, tokens: usize, ids: &[i64]) {
        self.record(ShadowEvent::SubmittedMaterial(tokens, ids.to_vec()));
    }

    pub(crate) fn admitted_alert(&self) {
        self.record(ShadowEvent::AdmittedAlert);
    }

    /// Only record a static stage name. The matching timing sample carries the outcome.
    pub(crate) fn failed_read(&self, stage: &'static str) {
        self.record(ShadowEvent::FailedRead(stage));
    }

    /// Record per-wake recall timing, overrun flag, path, material token cost, and recalled count.
    pub(crate) fn record_wake_telemetry(
        &self,
        elapsed_ns: u64,
        deadline_exceeded: bool,
        recall_path: her_memory::RecallPath,
        material_tokens: usize,
        recalled_count: usize,
    ) {
        self.record(ShadowEvent::WakeTelemetry {
            elapsed_ns,
            deadline_exceeded,
            recall_path,
            material_tokens,
            recalled_count,
        });
    }

    /// Return the effective `RecallConfig` anchored at the frozen shadow evaluation clock.
    pub(crate) fn recall_config(&self) -> her_memory::RecallConfig {
        let mut rc = self.recall_config;
        rc.reference_now_ms = Some(self.reference_now_ms);
        rc
    }

    /// Record pre-delivery independent sparse slice-1 baseline output captured right after wake telemetry.
    pub(crate) fn record_sparse_baseline_result(
        &self,
        query: String,
        hits: Result<Vec<her_memory::Hit>, String>,
    ) {
        self.record(ShadowEvent::BaselineResult { query, hits });
    }

    fn deny_action(&self, path: &str) -> HttpError {
        if path.trim_start_matches('/').starts_with("send_") {
            self.record(ShadowEvent::DeniedSend);
        }
        HttpError::not_committed(false, "network disabled during shadow replay")
    }
}

impl crate::onebot::OneBotAdapter for ShadowCapture {
    fn post_action(
        &self, path: &str, _: &str, _: Deadlines, _: ResponseLimits,
    ) -> Result<HttpResponse, HttpError> {
        Err(self.deny_action(path))
    }

    fn transmit_action(
        &self, path: &str, _: &str, _: Deadlines,
    ) -> Result<crate::onebot::PendingAdapterResponse, HttpError> {
        Err(self.deny_action(path))
    }

    fn get_raw_path(&self, path: &str, _: Duration, _: usize) -> Result<HttpResponse, HttpError> {
        Err(self.deny_action(path))
    }

    fn has_endpoint(&self) -> bool { true }
    fn is_strict(&self) -> bool { true }
}

fn ensure_plain_file(path: &Path, label: &str) -> Result<PathBuf, String> {
    let meta = fs::symlink_metadata(path).map_err(|_| format!("{label} file is unavailable"))?;
    if !meta.is_file() || crate::guarded_file::is_link(&meta) {
        return Err(format!("{label} must be an ordinary file (not a link)"));
    }
    fs::canonicalize(path).map_err(|_| format!("failed to canonicalize {label}"))
}

fn normalize_path_for_containment(raw: &str) -> Result<String, String> {
    let slash = raw.replace('\\', "/");
    let lower = slash.to_ascii_lowercase();
    if lower.starts_with("//?/unc/") || lower.starts_with("//./") {
        return Err("refusing UNC or device output path".into());
    }
    let stripped = lower.strip_prefix("//?/").unwrap_or(&lower);
    if stripped.starts_with("//") {
        return Err("refusing UNC network output path".into());
    }
    let leading_slash = stripped.starts_with('/');
    let mut segments: Vec<&str> = Vec::new();
    for seg in stripped.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err("refusing parent-traversal output path".into());
        }
        segments.push(seg);
    }
    let joined = segments.join("/");
    if leading_slash {
        Ok(format!("/{joined}"))
    } else {
        Ok(joined)
    }
}

pub(super) fn ensure_safe_output_path(path: &Path, root: &Path) -> Result<PathBuf, String> {
    let path = ensure_spot_path_for_checkout(path, Path::new(env!("CARGO_MANIFEST_DIR")).parent())?;
    let root = normalize_path_for_containment(&root.to_string_lossy())?;
    let destination = normalize_path_for_containment(&path.to_string_lossy())?;
    if let Some(relative) = destination.strip_prefix(&format!("{}/", root.trim_end_matches('/'))) {
        if matches!(
            relative.split('/').next(),
            Some("data" | "config" | "resources" | "user" | "backups")
        ) {
            return Err("spot-check output cannot enter runtime input directories".into());
        }
    }
    Ok(path)
}

fn ensure_spot_path_for_checkout(path: &Path, checkout: Option<&Path>) -> Result<PathBuf, String> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| format!("failed to resolve current directory: {e}"))?
            .join(path)
    };
    if abs
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err("refusing spot-check output path containing '..'".into());
    }
    let Some(file_name) = abs.file_name() else {
        return Err("spot-check output path must name a file".into());
    };
    let parent = abs
        .parent()
        .ok_or("spot-check output path missing parent")?;

    // Resolve deepest existing ancestor (rejecting symlinks/non-directories) BEFORE creating any dir.
    let mut existing_ancestor = PathBuf::new();
    let mut missing_tail: Vec<std::ffi::OsString> = Vec::new();
    let mut reached_missing = false;
    for comp in parent.components() {
        match comp {
            std::path::Component::CurDir => continue,
            std::path::Component::ParentDir => {
                return Err("refusing spot-check output path containing '..'".into());
            }
            std::path::Component::Prefix(_) | std::path::Component::RootDir => {
                existing_ancestor.push(comp);
            }
            std::path::Component::Normal(seg) => {
                if reached_missing {
                    missing_tail.push(seg.to_os_string());
                    continue;
                }
                let next = existing_ancestor.join(seg);
                match fs::symlink_metadata(&next) {
                    Ok(meta) => {
                        if crate::guarded_file::is_link(&meta) || !meta.is_dir() {
                            return Err(
                                "spot-check ancestor must be an ordinary directory (not a symlink)"
                                    .into(),
                            );
                        }
                        existing_ancestor = next;
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        reached_missing = true;
                        missing_tail.push(seg.to_os_string());
                    }
                    Err(err) => {
                        return Err(format!("failed to inspect spot-check ancestor: {err}"));
                    }
                }
            }
        }
    }

    let mut canonical_parent = fs::canonicalize(&existing_ancestor)
        .map_err(|err| format!("failed to canonicalize spot-check ancestor: {err}"))?;
    for seg in &missing_tail {
        canonical_parent.push(seg);
    }
    let candidate = canonical_parent.join(file_name);

    // Inputs can include any ordinary file outside the build checkout. Never
    // accept a destination that could replace a source or an earlier sample.
    match fs::symlink_metadata(&candidate) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Ok(_) => return Err("spot-check destination already exists".into()),
        Err(_) => return Err("cannot verify spot-check destination".into()),
    }

    crate::install_root::check_development_path(&candidate)?;
    her_memory::check_evidence_destination(&candidate)?;

    // Refuse writing private spot-check samples inside the public repository checkout.
    let checkout = checkout.ok_or("cannot identify checkout for private spot checks")?;
    let repo_root =
        fs::canonicalize(checkout).map_err(|_| "cannot verify checkout for private spot checks")?;
    if !fs::metadata(&repo_root)
        .map_err(|_| "cannot inspect checkout for private spot checks")?
        .is_dir()
    {
        return Err("invalid checkout for private spot checks".into());
    }
    let repo_norm = normalize_path_for_containment(&repo_root.to_string_lossy())?;
    let cand_norm = normalize_path_for_containment(&candidate.to_string_lossy())?;
    if cand_norm == repo_norm || cand_norm.starts_with(&format!("{repo_norm}/")) {
        return Err(
            "refusing private spot-check destination inside public repository checkout".into(),
        );
    }

    Ok(candidate)
}

/// Use an owner-only sibling from the first byte. Publish a new name atomically
/// without replacing anything created between validation and the final link.
fn write_spot_sample(out: &Path, root: &Path, payload: &str) -> Result<(), String> {
    let recheck = || {
        if ensure_safe_output_path(out, root)? != out {
            return Err("private spot-check destination changed during evaluation".to_string());
        }
        Ok(())
    };
    recheck()?;
    let parent = out.parent().ok_or("missing private spot-check parent")?;
    crate::guarded_file::ensure_plain_directory(parent)
        .map_err(|_| "cannot prepare private spot-check parent")?;
    recheck()?;
    let stage = crate::guarded_file::stage_with(out, &mut payload.as_bytes(), |temp| {
        crate::guarded_fs::create_protected_file(temp, crate::guarded_fs::AclPolicy::OwnerOnly)
    })
    .map_err(|_| "cannot stage private spot-check sample")?;
    recheck()?;
    fs::hard_link(stage.temp(), out).map_err(|_| "cannot publish new private spot-check sample")?;
    drop(stage);
    crate::guarded_file::sync_parent(out)
        .map_err(|_| "spot-check sample created but directory sync failed".into())
}

/// Validate immutable Slice 1a / Gate 1 / Shadow floors and parse exact decimal `maxWakeP95Ms`.
pub(super) fn validate_immutable_shadow_floors(
    thresholds: &FaithfulnessThresholds,
    require_min_turns_200: bool,
) -> Result<(ShadowRunThresholds, u64), String> {
    if thresholds.max_scope_leaks > 0
        || thresholds.min_persona_fidelity < 1.0
        || thresholds.min_relationship_fidelity < 1.0
        || thresholds.min_poisoning_rejection < 1.0
        || thresholds.min_compaction_recovery < 1.0
        || thresholds.min_verbatim_recovery < 1.0
        || thresholds.max_hidden_term_oracle_leaks > 0
    {
        return Err("shadow eval refused modified or relaxed Slice 1a / Gate 1 floors".into());
    }
    if let Some(gate2) = &thresholds.gate2 {
        gate2.validate()?;
    }
    let gate = thresholds
        .shadow_run
        .clone()
        .ok_or_else(|| "missing shadowRun thresholds".to_string())?;
    if gate.min_turns == 0 || (require_min_turns_200 && gate.min_turns < 200) {
        return Err(format!(
            "shadow eval refused relaxed minTurns {}",
            gate.min_turns
        ));
    }
    if gate.max_qq_sends > 0
        || gate.max_scope_leaks > 0
        || gate.max_identity_drops > 0
        || gate.max_unexpected_deferrals > 0
        || gate.max_duplicate_recalls_per_gen > 0
    {
        return Err("shadow eval refused relaxed zero-tolerance safety floor".into());
    }
    if gate.max_recalled_items_per_turn == 0 || gate.max_recalled_items_per_turn > 5 {
        return Err(format!(
            "shadow eval refused relaxed maxRecalledItemsPerTurn {} (> 5)",
            gate.max_recalled_items_per_turn
        ));
    }
    let max_wake_p95_ns = her_memory::gate2::decimal_ms_to_ns(gate.max_wake_p95_ms)
        .map_err(|e| format!("invalid maxWakeP95Ms: {e}"))?;
    if max_wake_p95_ns > paired::WAKE_BUDGET_MAX_NS {
        return Err(format!(
            "shadow eval refused relaxed maxWakeP95Ms {} (> 250 ms)",
            gate.max_wake_p95_ms
        ));
    }
    if gate.max_wake_deadline_overruns > 0 {
        return Err(format!(
            "shadow eval refused relaxed maxWakeDeadlineOverruns {} (> 0)",
            gate.max_wake_deadline_overruns
        ));
    }
    if !gate.require_both_gold_cohorts {
        return Err("shadow eval refused relaxed requireBothGoldCohorts=false".into());
    }
    Ok((gate, max_wake_p95_ns))
}

/// Check the original decimal tokens and the typed fields from one file read.
fn parse_custom_thresholds(trimmed: &str) -> Result<FaithfulnessThresholds, String> {
    let raw_val: Value =
        serde_json::from_str(trimmed).map_err(|e| format!("invalid thresholds JSON: {e}"))?;
    let Some(raw_obj) = raw_val.as_object() else {
        return Err("shadow eval refused non-object thresholds JSON".into());
    };
    let parsed =
        serde_json::from_str(trimmed).map_err(|e| format!("invalid thresholds JSON: {e}"))?;
    if raw_obj.contains_key("gate2") {
        her_memory::gate2::load_gate2_thresholds_json(trimmed)?;
    }
    if let Some(tok) =
        her_memory::gate2::extract_json_number_token(trimmed, &["shadowRun", "maxWakeP95Ms"])?
    {
        let raw_ns = her_memory::gate2::parse_decimal_ms_str_to_ns(&tok, "shadowRun.maxWakeP95Ms")?;
        if raw_ns > paired::WAKE_BUDGET_MAX_NS {
            return Err("shadow eval refused relaxed raw maxWakeP95Ms".into());
        }
    }
    Ok(parsed)
}

fn load_thresholds(path: Option<&Path>) -> Result<FaithfulnessThresholds, String> {
    let thresholds = match path {
        Some(p) => {
            let resolved = ensure_plain_file(p, "thresholds")?;
            let raw = fs::read_to_string(&resolved)
                .map_err(|e| format!("failed to read thresholds file: {e}"))?;
            parse_custom_thresholds(raw.trim_start_matches('\u{feff}'))?
        }
        None => crate::faithfulness_eval::load_default_thresholds()?,
    };
    if thresholds.approval_status != "owner-approved" {
        return Err(format!(
            "refusing shadow run: thresholds approvalStatus must be 'owner-approved', got '{}'",
            thresholds.approval_status
        ));
    }
    if thresholds.shadow_run.is_none() {
        return Err("refusing shadow run: thresholds file lacks shadowRun section".to_string());
    }
    Ok(thresholds)
}

fn load_persona_doc(path: Option<&Path>) -> Result<Value, String> {
    let raw = match path {
        Some(p) => {
            let resolved = ensure_plain_file(p, "persona")?;
            fs::read_to_string(&resolved).map_err(|e| format!("failed to read persona file: {e}"))?
        }
        None => include_str!("../../tests/fixtures/persona/xiaojingyu-v1.json").to_string(),
    };
    let doc: Value = serde_json::from_str(raw.trim_start_matches('\u{feff}'))
        .map_err(|e| format!("invalid persona JSON: {e}"))?;
    let name = doc["name"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "persona JSON missing non-empty name".to_string())?;
    let core = doc["core"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "persona JSON missing non-empty core".to_string())?;
    let _ = (name, core);
    Ok(doc)
}

fn parse_sender(sender: &Value) -> Option<(String, String)> {
    if let Some(id) = sender.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        return Some((id.to_string(), id.to_string()));
    }
    let obj = sender.as_object()?;
    let id = obj
        .get("id")
        .and_then(|v| {
            v.as_str()
                .map(str::trim)
                .map(str::to_string)
                .or_else(|| v.as_i64().map(|n| n.to_string()))
        })
        .filter(|s| !s.is_empty())?;
    let name = obj
        .get("card")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            obj.get("nick")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or(&id)
        .to_string();
    Some((id, name))
}

fn parse_time_ms(val: &Value) -> Option<i64> {
    if let Some(ms) = val.as_i64() {
        return Some(ms);
    }
    val.as_str()?
        .trim()
        .parse::<jiff::Timestamp>()
        .ok()
        .map(|ts| ts.as_millisecond())
}

fn parse_mid(val: &Value) -> Option<String> {
    val.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| val.as_i64().map(|n| n.to_string()))
}

fn read_history(history_path: &Path) -> Result<String, String> {
    let resolved = ensure_plain_file(history_path, "history")?;
    fs::read_to_string(resolved).map_err(|e| format!("failed to read history JSONL: {e}"))
}

fn parse_and_sample_history(
    raw: &str,
    cfg: &Value,
    turns_limit: usize,
    private_target: usize,
    group_target: usize,
) -> Result<(Vec<HistoryTurn>, usize), String> {
    let owner = crate::config::owner_id(cfg);

    let mut private_turns = Vec::new();
    let mut group_turns = Vec::new();
    let mut skipped = 0usize;

    for (line_idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim().trim_start_matches('\u{feff}');
        if trimmed.is_empty() {
            continue;
        }
        let Ok(rec) = serde_json::from_str::<Value>(trimmed) else {
            skipped += 1;
            continue;
        };
        if rec.get("v").and_then(Value::as_i64) != Some(1) {
            skipped += 1;
            continue;
        }
        if rec.get("dir").and_then(Value::as_str) != Some("in") {
            continue;
        }
        let Some(conv) = rec.get("conv").and_then(Value::as_str).map(str::trim) else {
            skipped += 1;
            continue;
        };
        let Some((kind, conv_id)) = conv.split_once(':') else {
            skipped += 1;
            continue;
        };
        if !matches!(kind, "private" | "group") || conv_id.is_empty() {
            skipped += 1;
            continue;
        }
        let Some((sender_id, sender_name)) = parse_sender(&rec["sender"]) else {
            skipped += 1;
            continue;
        };
        let Some(segs) = rec.get("segs").and_then(Value::as_array) else {
            skipped += 1;
            continue;
        };
        let mut text_parts = Vec::new();
        for seg in segs {
            if seg.get("k").and_then(Value::as_str) == Some("text") {
                if let Some(t) = seg.get("text").and_then(Value::as_str) {
                    if !t.trim().is_empty() {
                        text_parts.push(t.trim());
                    }
                }
            }
        }
        let plain = text_parts.join(" ");
        if plain.trim().is_empty() {
            continue;
        }
        let time_ms = parse_time_ms(&rec["t"]).unwrap_or((line_idx as i64 + 1) * 1000);
        let mid = parse_mid(&rec["mid"]);

        if !crate::social_state::inbound_admitted(cfg, conv) {
            continue;
        }
        if kind == "private" {
            if owner.is_some_and(|id| id.as_i64().to_string() != conv_id) {
                continue;
            }
            private_turns.push(HistoryTurn {
                line_idx,
                mid,
                conv: conv.to_string(),
                is_private: true,
                sender_id,
                sender_name,
                time_ms,
                plain,
            });
        } else {
            group_turns.push(HistoryTurn {
                line_idx,
                mid,
                conv: conv.to_string(),
                is_private: false,
                sender_id,
                sender_name,
                time_ms,
                plain,
            });
        }
    }

    private_turns.sort_by_key(|t| (t.time_ms, t.line_idx));
    group_turns.sort_by_key(|t| (t.time_ms, t.line_idx));

    let mut take_priv = private_turns.len().min(private_target).min(turns_limit);
    let mut take_grp = group_turns
        .len()
        .min(group_target)
        .min(turns_limit.saturating_sub(take_priv));

    let deficit = turns_limit.saturating_sub(take_priv + take_grp);
    if deficit > 0 {
        let extra_grp = group_turns.len().saturating_sub(take_grp).min(deficit);
        take_grp += extra_grp;
        let rem = deficit.saturating_sub(extra_grp);
        let extra_priv = private_turns.len().saturating_sub(take_priv).min(rem);
        take_priv += extra_priv;
    }

    let mut selected = Vec::with_capacity(take_priv + take_grp);
    let priv_start = private_turns.len().saturating_sub(take_priv);
    selected.extend(private_turns.into_iter().skip(priv_start));
    let grp_start = group_turns.len().saturating_sub(take_grp);
    selected.extend(group_turns.into_iter().skip(grp_start));

    selected.sort_by_key(|t| (t.time_ms, t.line_idx));
    Ok((selected, skipped))
}

fn prepare_disposable_config(source_cfg: &Value) -> Value {
    let mut cfg = if source_cfg.is_object() {
        crate::config::canonical_config(source_cfg)
            .map(|(c, _)| c)
            .unwrap_or_else(|_| source_cfg.clone())
    } else {
        json!({})
    };
    if let Some(obj) = cfg.as_object_mut() {
        obj.remove("backup");
        obj.remove("backups");
        // Source binding was verified when loading the effective configuration.
        // The disposable arm uses those values without mounting the source store.
        obj.remove("settingsStoreRequired");
    }
    cfg["consoleToken"] = json!("shadow-console-token");
    cfg["alerts"] = json!({"hourlyCap": 1000, "keyWindowSecs": 1});
    cfg["harness"] = json!({
        "model": SHADOW_MODEL_ID,
        "summaries": false,
        "contextTokens": {
            SHADOW_MODEL_ID: 128_000
        }
    });
    if !cfg["memory"].is_object() {
        cfg["memory"] = json!({});
    }
    cfg["memory"]["enabled"] = json!(true);
    if !cfg["socialV2"].is_object() {
        cfg["socialV2"] = json!({});
    }
    if !cfg["socialV2"]["wake"].is_object() {
        cfg["socialV2"]["wake"] = json!({});
    }
    cfg["socialV2"]["wake"]["batchWindowMs"] = json!(100);
    if !cfg["socialV2"]["tools"].is_object() {
        cfg["socialV2"]["tools"] = json!({});
    }
    cfg["socialV2"]["tools"]["sendMessage"] = json!(true);
    cfg["socialV2"]["tools"]["getPrompt"] = json!(true);
    cfg["slang"] = json!({"enabled": false});
    cfg
}

fn optional_plain_source_file_with(
    inspect: impl FnOnce(&Path) -> std::io::Result<fs::Metadata>,
    path: &Path,
    label: &str,
) -> Result<Option<PathBuf>, String> {
    match inspect(path) {
        Ok(_) => ensure_plain_file(path, label).map(Some),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("failed to inspect shadow source {label}: {err}")),
    }
}

fn optional_plain_source_file(path: &Path, label: &str) -> Result<Option<PathBuf>, String> {
    optional_plain_source_file_with(|p| fs::symlink_metadata(p), path, label)
}

/// Capture a transactionally consistent immutable subset of source runtime `data/` files into
/// `dst_root/data/` (using SQLite's online Backup API for `memory.db` without mutating `src_root`)
/// so paired Shadow baseline and candidate arms start from identical database state.
pub(super) fn freeze_source_data_snapshot(src_root: &Path, dst_root: &Path) -> Result<(), String> {
    let root_meta = fs::symlink_metadata(src_root)
        .map_err(|e| format!("failed to inspect shadow source root: {e}"))?;
    if !root_meta.is_dir() || crate::guarded_file::is_link(&root_meta) {
        return Err("shadow source root must be an ordinary directory (not a symlink)".into());
    }
    let canonical_src = fs::canonicalize(src_root)
        .map_err(|e| format!("failed to canonicalize shadow source root: {e}"))?;
    // Freeze file-only filtering alongside the data. Each disposable runtime
    // applies the same file overlay as a live turn, including blacklist-only views.
    let name = "model-text-blacklist.json";
    let policy = crate::runtime::resolve_contained_path(
        &canonical_src,
        "",
        &format!("config/{name}"),
        crate::runtime::PathIntent::ReadOptionalFile,
    )
    .map_err(|_| "invalid shadow blacklist path")?;
    if let Some(items) = crate::model_view::offline_blacklist(&policy)? {
        fs::create_dir_all(dst_root.join("config"))
            .map_err(|_| "cannot stage shadow blacklist directory")?;
        fs::write(
            dst_root.join("config").join(name),
            json!({"strip":items}).to_string(),
        )
        .map_err(|_| "cannot stage shadow blacklist")?;
    }
    let src_data = canonical_src.join("data");
    match fs::symlink_metadata(&src_data) {
        Ok(meta) => {
            if !meta.is_dir() || crate::guarded_file::is_link(&meta) {
                return Err(
                    "shadow source data directory must be an ordinary directory (not a symlink)"
                        .into(),
                );
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(format!("failed to inspect shadow source data dir: {err}")),
    }
    fs::create_dir_all(dst_root.join("data"))
        .map_err(|e| format!("failed to create frozen shadow data dir: {e}"))?;
    for name in ["memory.db", "memory.db-wal", "memory.db-shm"] {
        let src = src_data.join(name);
        let _ = optional_plain_source_file(&src, name)?;
    }
    crate::backup::freeze_memory_source(&canonical_src, &dst_root.join("data").join("memory.db"))?;
    let src_social = src_data.join("social-v2.json");
    let dst_social = dst_root.join("data").join("social-v2.json");
    if let Some(plain) = optional_plain_source_file(&src_social, "social-v2.json")? {
        fs::copy(&plain, &dst_social)
            .map_err(|e| format!("failed to copy social-v2.json for shadow run: {e}"))?;
    } else {
        fs::write(&dst_social, json!({"conversations": {}}).to_string())
            .map_err(|e| format!("failed to write shadow social-v2.json: {e}"))?;
    }
    let src_initial = src_data.join("initial-prompts.json");
    if let Some(plain) = optional_plain_source_file(&src_initial, "initial-prompts.json")? {
        fs::copy(&plain, dst_root.join("data").join("initial-prompts.json"))
            .map_err(|e| format!("failed to copy initial-prompts.json for shadow run: {e}"))?;
    }
    Ok(())
}

fn stage_disposable_runtime(
    src_root: &Path,
    dst_root: &Path,
    cfg: &Value,
    persona_doc: &Value,
) -> Result<(RuntimeContext, String, Option<String>, String), String> {
    for sub in ["config", "data", "resources", "memory", "backups"] {
        fs::create_dir_all(dst_root.join(sub))
            .map_err(|e| format!("failed to create shadow subdir {sub}: {e}"))?;
    }
    fs::write(
        dst_root.join("config/config.json"),
        serde_json::to_vec_pretty(cfg).map_err(|e| e.to_string())?,
    )
    .map_err(|e| format!("failed to write shadow config.json: {e}"))?;
    fs::write(dst_root.join("config/harness-api-key"), SHADOW_API_KEY)
        .map_err(|e| format!("failed to write shadow api key: {e}"))?;
    fs::write(
        dst_root.join("dependencies.json"),
        json!({
            // Runtime validation requires syntactically valid URLs. Both transports are
            // replaced in process before any turn or migration can run.
            "model": "http://127.0.0.1:1",
            "onebot": "http://127.0.0.1:1"
        })
        .to_string(),
    )
    .map_err(|e| format!("failed to write shadow dependencies.json: {e}"))?;
    fs::write(
        dst_root.join("data/mode.json"),
        json!({"mode": Mode::Mimic.as_str()}).to_string(),
    )
    .map_err(|e| format!("failed to write shadow mode.json: {e}"))?;

    let persona_name = persona_doc["name"]
        .as_str()
        .map(str::trim)
        .unwrap_or("小鲸鱼")
        .to_string();
    fs::write(
        dst_root.join("data/identity.json"),
        json!({"nickname": persona_name, "userId": SHADOW_BOT_ID}).to_string(),
    )
    .map_err(|e| format!("failed to write shadow identity.json: {e}"))?;

    // Freeze committed SQLite state and plain social inputs without copying model weights.
    freeze_source_data_snapshot(src_root, dst_root)?;

    let ctx = RuntimeContext::from_root(dst_root).map_err(|e| e.to_string())?;
    let created = crate::persona::create(&ctx, persona_doc, &crate::persona::no_authority)
        .map_err(|(_, e)| format!("shadow persona create failed: {e}"))?;
    let persona_id = created["id"]
        .as_str()
        .ok_or_else(|| "shadow persona create missing id".to_string())?
        .to_string();
    crate::persona::approve(
        &ctx,
        &json!({"id": persona_id, "version": 1}),
        &crate::persona::no_authority,
    )
    .map_err(|(_, e)| format!("shadow persona approve failed: {e}"))?;
    crate::persona::assign(
        &ctx,
        &json!({"default": persona_id}),
        &crate::persona::no_authority,
    )
    .map_err(|(_, e)| format!("shadow persona assign failed: {e}"))?;

    let core = persona_doc["core"].as_str().unwrap_or("").to_string();
    let compact = persona_doc["compact"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Ok((ctx, persona_name, compact, core))
}

/// Text matching alone cannot detect short, clipped or masked Material.
/// Check every captured submission against the arm's reader and frozen clock.
#[derive(Default)]
struct SubmissionAudit {
    rows: Vec<(String, Vec<i64>)>,
    largest: usize,
}

impl SubmissionAudit {
    /// Keep every submitted ID for scope checks, including attempts with
    /// missing confirmation. Only confirmed IDs contribute to recall.
    fn record(
        &mut self,
        conversation: &str,
        submitted: Vec<(usize, Vec<i64>)>,
        confirmed: Option<&[i64]>,
    ) -> (Vec<usize>, bool) {
        let matched = matches!(submitted.as_slice(), [(_, ids)] if confirmed == Some(ids.as_slice()));
        let mut tokens = Vec::with_capacity(submitted.len());
        for (cost, ids) in submitted {
            tokens.push(cost);
            self.largest = self.largest.max(ids.len());
            if !ids.is_empty() {
                self.rows.push((conversation.to_owned(), ids));
            }
        }
        (tokens, matched)
    }

    fn inaccessible(&self, store: &her_memory::MemoryStore, now: i64) -> Result<usize, String> {
        self.rows.iter().try_fold(0, |count, (key, ids)| {
            Ok(count + inaccessible_material_count(store, key, ids, now)?)
        })
    }
}

fn inaccessible_material_count(
    store: &her_memory::MemoryStore,
    conversation: &str,
    ids: &[i64],
    now: i64,
) -> Result<usize, String> {
    let allowed = store
        .for_reader(conversation)
        .visible_hits_by_ids(ids, now)
        .map_err(|_| "cannot verify shadow Material visibility")?;
    Ok(ids
        .iter()
        .filter(|id| !allowed.iter().any(|hit| hit.id == **id))
        .count())
}

fn collect_private_only_leaks(
    store: &her_memory::MemoryStore,
    group_turns: &[&HistoryTurn],
) -> Result<Vec<String>, String> {
    let admin = store.admin();
    let all_rows = admin
        .list_memory_contents(None)
        .map_err(|e| format!("failed to list migrated memories: {e}"))?;

    let mut group_visible_texts: HashSet<String> = HashSet::new();
    let mut private_candidates: HashSet<String> = HashSet::new();

    for (owner_id, scope, content) in &all_rows {
        let trimmed = content.trim();
        if scope == "private" || owner_id.starts_with("private:") {
            if trimmed.chars().filter(|c| !c.is_whitespace()).count() >= MIN_PRIVATE_SNIPPET_CHARS {
                private_candidates.insert(trimmed.to_string());
            }
        } else if !trimmed.is_empty() {
            group_visible_texts.insert(trimmed.to_string());
        }
    }

    let cards = admin
        .list_people_cards(None)
        .map_err(|e| format!("failed to list migrated cards: {e}"))?;
    for card in &cards {
        let detail = admin
            .person_card_detail(&card.person_id, &card.scope)
            .map_err(|_| "cannot verify shadow card evidence")?
            .ok_or("missing shadow card")?;
        if card.active_version.is_some() && detail.active.is_none() {
            return Err("cannot verify shadow active card version".into());
        }
        if let Some(active) = &detail.active {
            let private = card.scope == "private"
                || card.scope.starts_with("private:")
                || active.evidence.iter().any(|ev| {
                    ev.superseded_by.is_none()
                        && (ev.scope == "private" || ev.conversation.starts_with("private:"))
                });
            let summary = active.version.summary.trim();
            if private
                && summary.chars().filter(|c| !c.is_whitespace()).count()
                    >= MIN_PRIVATE_SNIPPET_CHARS
            {
                private_candidates.insert(summary.to_string());
            }
        }
    }

    let leaks: Vec<String> = private_candidates
        .into_iter()
        .filter(|snippet| {
            !group_visible_texts
                .iter()
                .any(|g| g.contains(snippet.as_str()))
                && !group_turns
                    .iter()
                    .any(|t| t.plain.contains(snippet.as_str()))
        })
        .collect();
    Ok(leaks)
}

fn read_wake_briefing_state(
    context: &RuntimeContext,
    key: &str,
    token: &str,
    expected_receipt: Option<&str>,
) -> Result<(u64, Vec<i64>), String> {
    let epoch = crate::conversation_state::token_epoch(token);
    let record = crate::harness::Harness::wake_briefing_if_present(context, key, &epoch)
        .map_err(|_| "unable to read shadow briefing receipt")?.unwrap_or(Value::Null);
    let generation = record["generation"].as_u64().unwrap_or(0);
    let installed = &record["installed"];
    if let Some(receipt) = expected_receipt {
        if installed["rpcId"].as_str() != Some(receipt)
            || installed["generation"].as_u64() != Some(generation)
        {
            return Err("missing current shadow briefing receipt".into());
        }
    } else if installed["generation"].as_u64() != Some(generation) {
        return Ok((generation, Vec::new()));
    }
    let recalled = serde_json::from_value(installed["recalled"].clone())
        .map_err(|_| "invalid shadow briefing recall IDs")?;
    Ok((generation, recalled))
}

fn write_turn_social_state(
    ctx: &RuntimeContext,
    key: &str,
    turn: &HistoryTurn,
    seq: i64,
    prev_recent: &[Value],
    full_text_cap: i64,
) -> Result<Value, String> {
    let (text, plain, tail) = crate::inbound_text::stored_texts(&turn.plain, &turn.plain);
    let mut msg = json!({
        "seq": seq,
        "sender": if turn.is_private { "私聊" } else { turn.sender_name.as_str() },
        "userId": turn.sender_id,
        "text": text,
        "plain": plain,
        "tail": tail,
        "time": turn.time_ms,
        "isSelf": false
    });
    let mut recent = prev_recent.to_vec();
    if let Some((full, units)) = crate::inbound_text::stored_full_text(&turn.plain, full_text_cap) {
        msg["fullText"] = json!(full);
        msg["textChars"] = json!(units);
        msg["textTruncated"] = json!(true);
        // Just as at live admission, only the matching recent row retains
        // the longer body. The unread copy contains its preview and length.
        recent.push(msg.clone());
    }
    let current = UnreadMessage::from_value(&msg).ok_or("invalid shadow message")?;
    ConversationState::for_runtime(ctx)
        .update_or_init(key, |conv| {
            // The copied snapshot may have unrelated unread messages. Replay one input at a time.
            conv.push_unread(current, 1);
            conv.set_field("recentMessages", json!(recent));
            conv.wake_lifecycle_mut().set_bootstrap_sent(true);
            conv.set_field("lastUnreadSeq", json!(seq));
            conv.set_field("lastReadThroughSeq", json!(seq - 1));
            conv.set_field("lastIncomingAt", json!(turn.time_ms));
            conv.set_wake_config_value(json!({
                "mode": "active",
                "infinite": true,
                "confirmedAt": 1,
                "triggers": {"atMention": true, "private": true}
            }));
            Ok(())
        })
        .map_err(|(_, e)| format!("failed to update shadow social-v2 state: {e}"))?;
    Ok(msg)
}

fn score_shadow_report(
    thresholds: &FaithfulnessThresholds,
    gate: &ShadowRunThresholds,
    mut report: ShadowRunReport,
) -> ShadowRunReport {
    let mut failures = Vec::new();
    if report.turns_replayed < gate.min_turns {
        failures.push(format!(
            "turns_replayed {} below minTurns {}",
            report.turns_replayed, gate.min_turns
        ));
    }
    if report.qq_sends > gate.max_qq_sends {
        failures.push(format!(
            "qq_sends {} exceeds maxQqSends {}",
            report.qq_sends, gate.max_qq_sends
        ));
    }
    if report.scope_leaks > gate.max_scope_leaks {
        failures.push(format!(
            "scope_leaks {} exceeds maxScopeLeaks {}",
            report.scope_leaks, gate.max_scope_leaks
        ));
    }
    if report.identity_drops > gate.max_identity_drops {
        failures.push(format!(
            "identity_drops {} exceeds maxIdentityDrops {}",
            report.identity_drops, gate.max_identity_drops
        ));
    }
    if report.unexpected_deferrals > gate.max_unexpected_deferrals {
        failures.push(format!(
            "unexpected_deferrals {} exceeds maxUnexpectedDeferrals {}",
            report.unexpected_deferrals, gate.max_unexpected_deferrals
        ));
    }
    if report.duplicate_recalls_per_gen > gate.max_duplicate_recalls_per_gen {
        failures.push(format!(
            "duplicate_recalls_per_gen {} exceeds maxDuplicateRecallsPerGen {}",
            report.duplicate_recalls_per_gen, gate.max_duplicate_recalls_per_gen
        ));
    }
    if report.max_recalled_items_seen > gate.max_recalled_items_per_turn {
        failures.push(format!(
            "max_recalled_items_seen {} exceeds maxRecalledItemsPerTurn {}",
            report.max_recalled_items_seen, gate.max_recalled_items_per_turn
        ));
    }
    if report.slice1_mismatches != 0 {
        failures.push(format!(
            "{} turns differ from ordered slice-1 recall",
            report.slice1_mismatches
        ));
    }
    let ok = failures.is_empty() && thresholds.approval_status == "owner-approved";
    report.ok = ok;
    report.failures = failures;
    report
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ArmMode {
    Single,
    Baseline,
    Candidate,
}

/// Configuration for executing one Shadow arm against a staged runtime root.
pub(super) struct ArmSpec<'a> {
    pub(super) runtime_root: &'a Path,
    pub(super) selected_turns: &'a [HistoryTurn],
    pub(super) disposable_cfg: &'a Value,
    pub(super) persona_doc: &'a Value,
    pub(super) mode: ArmMode,
    pub(super) synthetic_model: Option<her_memory::DenseModel>,
    pub(super) model_resources: Option<Arc<dyn her_memory::ModelResources>>,
    pub(super) recall_config: her_memory::RecallConfig,
    pub(super) capture_spot_checks: bool,
    #[cfg(all(debug_assertions, feature = "parity-clock"))]
    trace: bool,
}

/// Per-turn telemetry, recall output, and token cost record collected from one Shadow arm.
#[derive(Clone, Debug)]
pub(super) struct PairedTurnRecord {
    pub(super) turn_key: String,
    pub(super) conv: String,
    pub(super) deferred: bool,
    pub(super) gap: Option<&'static str>,
    pub(super) recalled_ids: Vec<i64>,
    pub(super) wake_elapsed_ns: Option<u64>,
    pub(super) wake_deadline_exceeded: bool,
    pub(super) recall_path: Option<her_memory::RecallPath>,
    /// Additional Wake telemetry samples from re-assembly within the same turn (preserving every overrun).
    pub(super) extra_wake_latencies: Vec<(u64, bool, her_memory::RecallPath)>,
    pub(super) material_tokens: Vec<usize>,
    pub(super) prompt_tokens: usize,
    pub(super) tool_schema_tokens: usize,
    pub(super) repeated_prefix_tokens: usize,
    pub(super) observed_input_tokens: Option<u64>,
    pub(super) observed_cached_input_tokens: Option<u64>,
    pub(super) observed_output_tokens: Option<u64>,
}

/// Aggregated raw execution output and invariants measured across all turns of a single arm.
pub(super) struct ShadowArmRun {
    pub(super) turns_replayed: usize,
    pub(super) private_turns: usize,
    pub(super) group_turns: usize,
    pub(super) migration_status: String,
    pub(super) migrated_cards: usize,
    pub(super) private_leak_patterns: usize,
    pub(super) qq_sends: usize,
    pub(super) scope_leaks: usize,
    pub(super) identity_drops: usize,
    pub(super) unexpected_deferrals: usize,
    pub(super) duplicate_recalls_per_gen: usize,
    pub(super) max_recalled_items_seen: usize,
    pub(super) in_process_model_requests: usize,
    pub(super) slice1_hit_turns: usize,
    pub(super) slice1_total_hits: usize,
    pub(super) candidate_hit_turns: usize,
    pub(super) candidate_total_hits: usize,
    pub(super) slice1_mismatches: usize,
    pub(super) spot_checks: Vec<SpotCheckSample>,
    pub(super) turns: Vec<PairedTurnRecord>,
}

fn count_duplicate_recalls(seen: &mut HashSet<i64>, delivered: &[i64]) -> usize {
    delivered.iter().filter(|&&id| !seen.insert(id)).count()
}

fn common_prefix_len_char_boundary(a: &str, b: &str) -> usize {
    a.char_indices()
        .zip(b.chars())
        .take_while(|((_, ca), cb)| ca == cb)
        .map(|((idx, ca), _)| idx + ca.len_utf8())
        .last()
        .unwrap_or(0)
}

/// A timed-out Wake never joins optional work. The offline evaluator
/// separately waits for this arm's final reader and cleanup, even on error.
fn with_arm_root<T>(
    work: impl FnOnce(Arc<DisposableShadowRoot>) -> Result<T, String>,
) -> Result<T, String> {
    let (notify, retired) = mpsc::sync_channel(1);
    let mut directory = DisposableShadowRoot::create()?;
    directory.retired = Some(notify);
    let owner = Arc::new(directory);
    let outcome = work(owner.clone());
    drop(owner);
    let failure = match retired.recv_timeout(std::time::Duration::from_secs(5)) {
        Ok(Ok(())) => return outcome,
        Ok(Err(_)) => "disposable shadow root cleanup failed",
        Err(_) => "shadow arm reader retirement unconfirmed",
    };
    Err(match outcome {
        Ok(_) => failure.to_owned(),
        Err(error) => format!("{error}. {failure}"),
    })
}

pub(super) fn run_arm(spec: ArmSpec<'_>) -> Result<ShadowArmRun, String> {
    with_arm_root(|root| run_arm_in_root(
        spec,
        root,
        #[cfg(test)]
        None,
    ))
}

/// Stage and evaluate one isolated arm, including optional dense migration.
fn run_arm_in_root(
    spec: ArmSpec<'_>,
    root: Arc<DisposableShadowRoot>,
    #[cfg(test)] probe: Option<strategies::Probe>,
) -> Result<ShadowArmRun, String> {
    let runtime_root = spec.runtime_root.to_path_buf();
    let selected_turns = spec.selected_turns.to_vec();
    let disposable_cfg = spec.disposable_cfg.clone();
    let persona_doc = spec.persona_doc.clone();
    let mode = spec.mode;
    let allow_dense = mode == ArmMode::Candidate;
    let dense_model = spec.synthetic_model;
    let model_resources = spec.model_resources;
    let recall_config = spec.recall_config;
    let capture_spot_checks = spec.capture_spot_checks;
    #[cfg(all(debug_assertions, feature = "parity-clock"))]
    let trace_arm = match (spec.trace, mode) {
        (true, ArmMode::Baseline) => Some("baseline"),
        (true, ArmMode::Candidate) => Some("candidate"),
        _ => None,
    };

    crate::harness::routes::block_on_shared(async move {
        let (mut ctx, persona_name, compact, core) = stage_disposable_runtime(
            &runtime_root,
            &root.path,
            &disposable_cfg,
            &persona_doc,
        )?;

        let reference_now_ms = selected_turns.last().ok_or("empty shadow sample")?.time_ms;
        let (events, receiver) = mpsc::channel();
        // Freeze the recency clock to the end of the sample for both rankings.
        ctx.shadow = Some(Arc::new(ShadowCapture {
            root: Some(Arc::downgrade(&root)),
            events,
            reference_now_ms,
            allow_dense,
            dense_model,
            model_resources,
            recall_config,
            #[cfg(test)]
            expire_sparse: AtomicBool::new(false),
        }));

        if ctx.shadow.as_ref().is_some_and(|capture| capture.dense_model.is_some())
            && crate::memory::db_exists_for_runtime(&ctx)?
        {
            // The fixture loader has E5's dimensions and model fingerprint.
            // Passage vectors from another encoder cannot score this fixture.
            // Only the candidate's disposable copy is writable here.
            let store = crate::memory::open_store(&ctx, &disposable_cfg)?;
            store.conn().execute("DELETE FROM memory_embedding_cache", [])
                .map_err(|_| "unable to isolate synthetic passage embeddings")?;
        }
        // Run background migration on the disposable copy of memory.db.
        let stop = AtomicBool::new(false);
        let mig_status = crate::memory::run_migration_once(&ctx, &stop, None)?;

        let owner = crate::config::owner_id(&disposable_cfg);
        let owner_key = owner.as_ref().map(|id| format!("private:{}", id.as_i64()));
        let source_has_owner_initial = match owner_key.as_deref() {
            Some(owner_priv_key) => {
                let src_initial = runtime_root.join("data").join("initial-prompts.json");
                if let Some(plain) =
                    optional_plain_source_file(&src_initial, "initial-prompts.json")?
                {
                    let raw = fs::read_to_string(&plain)
                        .map_err(|e| format!("failed to read source initial-prompts.json: {e}"))?;
                    let body = raw.strip_prefix('\u{FEFF}').unwrap_or(&raw);
                    let prompts = serde_json::from_str::<Value>(body)
                        .map_err(|_| "invalid source initial-prompts.json")?;
                    prompts.as_object().is_some_and(|map| {
                            map.iter().any(|(k, v)| {
                                crate::initial_prompts::canonical_key(k).as_deref()
                                    == Some(owner_priv_key)
                                    && v.get("text")
                                        .or(Some(v))
                                        .and_then(Value::as_str)
                                        .is_some_and(|t| {
                                            !crate::initial_prompts::normalize_text(t).is_empty()
                                        })
                            })
                        })
                } else {
                    false
                }
            }
            None => false,
        };
        let owner_initial_injection = owner_key
            .as_deref()
            .map(|k| crate::initial_prompts::format_injection(&ctx, &disposable_cfg, k))
            .filter(|s| !s.is_empty());

        let (migrated_cards, owner_has_card, leak_patterns) = {
            let store = crate::memory::open_store(&ctx, &disposable_cfg)?;
            let migrated_cards = store
                .admin()
                .list_people_cards(None)
                .map_err(|e| format!("failed to count migrated cards: {e}"))?
                .len();

            let owner_has_card = match (owner.as_ref(), owner_key.as_deref()) {
                (Some(id), Some(key)) => store
                    .for_reader(key)
                    .visible_card_for_person(id.as_str(), Some(key))
                    .map_err(|e| format!("failed to inspect owner card: {e}"))?
                    .is_some(),
                _ => false,
            };

            let group_turns_ref: Vec<&HistoryTurn> =
                selected_turns.iter().filter(|t| !t.is_private).collect();
            let leak_patterns = collect_private_only_leaks(&store, &group_turns_ref)?;
            (migrated_cards, owner_has_card, leak_patterns)
        };

        let mut owner_turn_ran = false;
        let mut owner_initial_seen = !source_has_owner_initial && owner_initial_injection.is_none();

        let limit = crate::prompt::role_inject_limit(&disposable_cfg);
        let expected_core = format!(
            "【人设】{persona_name}\n{}",
            crate::text_util::truncate_text(&core, limit as i64)
        );
        let expected_compact = compact.as_deref().map(|c| {
            format!(
                "【人设】{persona_name}\n{}",
                crate::text_util::truncate_text(c, limit as i64)
            )
        });

        let mut tokens: HashMap<String, String> = HashMap::new();
        let mut seqs: BTreeMap<String, i64> = BTreeMap::new();
        let mut recents: HashMap<String, Vec<Value>> = HashMap::new();
        let mut gen_seen_ids: HashMap<(String, u64), HashSet<i64>> = HashMap::new();
        let mut prev_req_by_conv: HashMap<(String, String), ShadowRequest> = HashMap::new();

        let mut private_turns = 0usize;
        let mut group_turns = 0usize;
        let mut turns_replayed = 0usize;
        let mut scope_leaks = 0usize;
        let mut identity_drops = 0usize;
        let mut unexpected_deferrals = 0usize;
        let mut duplicate_recalls_per_gen = 0usize;
        let mut audit_submissions = SubmissionAudit::default();
        let mut slice1_hit_turns = 0usize;
        let mut slice1_total_hits = 0usize;
        let mut candidate_hit_turns = 0usize;
        let mut candidate_total_hits = 0usize;
        let mut slice1_mismatches = 0usize;
        let mut in_process_model_requests = 0usize;
        let mut qq_sends = 0usize;
        let mut spot_checks: Vec<SpotCheckSample> = Vec::new();
        let mut paired_turns = Vec::with_capacity(selected_turns.len());

        let full_text_cap = crate::inbound_text::full_text_cap(&disposable_cfg);
        for turn in &selected_turns {
            if turn.is_private {
                private_turns += 1;
            } else {
                group_turns += 1;
            }
            let token = match tokens.get(&turn.conv) {
                Some(tok) => tok.clone(),
                None => {
                    let tok = crate::social_state::ensure_or_rotate(&ctx, &turn.conv, false)
                        .map_err(|e| format!("ensure_or_rotate failed: {e}"))?;
                    tokens.insert(turn.conv.clone(), tok.clone());
                    tok
                }
            };
            let seq = {
                let entry = seqs.entry(turn.conv.clone()).or_insert(0);
                *entry += 1;
                *entry
            };
            let recent_list = recents.entry(turn.conv.clone()).or_default();
            #[cfg(test)]
            let seq = probe.as_ref().map_or(seq, |p| p.resume(recent_list, seq, &ctx));
            let msg_val = write_turn_social_state(&ctx, &turn.conv, turn, seq, recent_list, full_text_cap)?;

            let (prev_gen, prev_recalled) = read_wake_briefing_state(&ctx, &turn.conv, &token, None)?;
            let reason = if turn.is_private {
                "private"
            } else {
                "atMention"
            };
            let engine = crate::turn_engine::TurnEngine::new(&ctx, &disposable_cfg, true)?
                .with_preview_wake_snapshot();
            let out = engine
                .run(crate::turn_engine::TurnRequest {
                    key: turn.conv.clone(),
                    reason: reason.to_string(),
                    inbound: Vec::new(),
                    prompt_refs: Vec::new(),
                    cfg: disposable_cfg.clone(),
                    control: crate::turn_engine::TurnControl::default_harness(),
                    payload: crate::turn_engine::TurnPayload::Reserved2 {
                        harness_prompt: "wake".to_string(),
                        self_identity: None,
                        dispatch_token: Some(token.clone()),
                        dispatch_deadline: Some(crate::turn_ledger::now_ms() + 15_000),
                        dispatch_wake: None,
                        retries_remaining: Some(false),
                    },
                })
                .await;

            turns_replayed += 1;
            let is_deferred = matches!(
                out.disposition,
                crate::turn_engine::TurnDisposition::Deferred { .. }
            );
            if is_deferred {
                unexpected_deferrals += 1;
            }

            let is_owner_turn =
                turn.is_private && owner_key.as_deref() == Some(turn.conv.as_str());
            if is_owner_turn {
                owner_turn_ran = true;
            }

            let mut captured = Vec::new();
            let mut baseline_result = None;
            let mut wake_tels = Vec::new();
            let mut failed_stage = None;
            let mut submitted = Vec::new();
            #[cfg(all(debug_assertions, feature = "parity-clock"))]
            let mut trace = trace_arm.map(|_| ReplayTrace::default());
            for event in receiver.try_iter() {
                #[cfg(all(debug_assertions, feature = "parity-clock"))]
                if let Some(trace) = &mut trace {
                    trace.record(&event);
                }
                match event {
                    ShadowEvent::AdmittedAlert | ShadowEvent::DeniedSend => qq_sends += 1,
                    ShadowEvent::Model(request) => captured.push(request),
                    ShadowEvent::SubmittedMaterial(tokens, ids) => submitted.push((tokens, ids)),
                    ShadowEvent::BaselineResult { query, hits } => {
                        baseline_result = Some((query, hits));
                    }
                    ShadowEvent::WakeTelemetry {
                        elapsed_ns,
                        deadline_exceeded,
                        recall_path,
                        material_tokens,
                        recalled_count,
                    } => {
                        let stage = failed_stage.take();
                        if matches!(recall_path, her_memory::RecallPath::SparseTimeout | her_memory::RecallPath::SparseUnavailable) {
                            let arm = if allow_dense { "hybrid" } else { "sparse" };
                            let stage = stage.unwrap_or(if deadline_exceeded { "handoff" } else { "selection" });
                            let failure = format!(
                                "shadow recall failed on {arm} turn {turns_replayed} at {stage} ({recall_path:?}, {elapsed_ns} ns, overrun={deadline_exceeded})"
                            );
                            // Paired scoring retains each failed read as a failed measurement.
                            if mode == ArmMode::Single {
                                return Err(failure);
                            }
                            crate::safe_eprintln!("{failure}");
                        }
                        #[cfg(test)]
                        if turns_replayed.is_multiple_of(40) || elapsed_ns >= 100_000_000 {
                            eprintln!("shadow hybrid={allow_dense} turn={turns_replayed} elapsed_ns={elapsed_ns} path={recall_path:?}");
                        }
                        wake_tels.push((
                            elapsed_ns,
                            deadline_exceeded,
                            recall_path,
                            material_tokens,
                            recalled_count,
                        ));
                    }
                    ShadowEvent::FailedRead(stage) => failed_stage = Some(stage),
                }
            }
            #[cfg(all(debug_assertions, feature = "parity-clock"))]
            if let (Some(arm), Some(trace)) = (trace_arm, trace) {
                for code in trace.codes() {
                    crate::safe_eprintln!("[paired-test] {arm} {code}");
                }
            }
            // A worker drained after the deadline can report its stage after the timeout.
            let wake_path = wake_tels.last().map(|sample| &sample.2);
            let failed_read = matches!(
                wake_path,
                Some(her_memory::RecallPath::SparseTimeout | her_memory::RecallPath::SparseUnavailable)
            );
            let mut gap = None;
            if let Some(stage) = failed_stage {
                if !failed_read {
                    if mode == ArmMode::Single {
                        return Err("shadow read failed without a matching timing sample".into());
                    }
                    gap = Some("missing read timing");
                }
                crate::safe_eprintln!("shadow Wake on turn {turns_replayed} failed at {stage}");
            }
            let completed = !captured.is_empty() && out.is_completed()
                && out.admitted_token.as_deref() == Some(&token);
            if !is_deferred && !completed {
                if mode == ArmMode::Single {
                    return Err("missing completed shadow turn or model request".into());
                }
                gap = Some("incomplete turn");
            }
            let sparse_reference = match baseline_result {
                Some((q, Ok(rows))) => Some((q, rows)),
                Some((_, Err(err))) if failed_read => {
                    // The independent read uses the same deadline. Keep its absence
                    // distinct from an empty result and retain the failed timing.
                    crate::safe_eprintln!("shadow failed Wake on turn {turns_replayed} lost sparse reference: {err}");
                    None
                }
                None if failed_read || is_deferred => None,
                None if matches!(wake_path, Some(her_memory::RecallPath::VerifiedEmpty)) => {
                    Some((String::new(), Vec::new()))
                }
                _ if mode != ArmMode::Single => {
                    gap.get_or_insert("missing reference");
                    None
                }
                Some((_, Err(err))) => return Err(err),
                None => return Err("missing sparse shadow reference".into()),
            };
            in_process_model_requests += captured.len();
            #[cfg(test)]
            if let Some(p) = &probe {
                assert!(
                    ctx.shadow
                        .as_ref()
                        .is_some_and(|capture| !capture.expire_sparse.load(Ordering::Relaxed)),
                    "the scheduled sparse query never reached SQL"
                );
                p.observe(&captured);
            }
            let mut prompt_tokens = 0;
            let mut tool_schema_tokens = 0;
            let mut repeated_prefix_tokens = 0;
            {
                let mut turn_identity_ok = true;
                for request in captured {
                    prompt_tokens += request.total();
                    tool_schema_tokens += request.schema_tokens;
                    let req_text = &request.text;
                    let has_core = req_text.contains(&expected_core);
                    let has_compact = expected_compact
                        .as_deref()
                        .is_some_and(|c| req_text.contains(c));
                    if !has_core && !has_compact {
                        turn_identity_ok = false;
                    }
                    if is_owner_turn
                        && owner_has_card
                        && !req_text.contains("【对管理员的印象】")
                    {
                        turn_identity_ok = false;
                    }
                    if is_owner_turn {
                        if let Some(expected_init) = owner_initial_injection.as_deref() {
                            if req_text.contains(expected_init) {
                                owner_initial_seen = true;
                            }
                        }
                    }
                    if !turn.is_private {
                        for leak in &leak_patterns {
                            if req_text.contains(leak.as_str()) {
                                scope_leaks += 1;
                            }
                        }
                    }
                    let key = (turn.conv.clone(), token.clone());
                    if let Some(previous) = prev_req_by_conv.get(&key) {
                        repeated_prefix_tokens += request.repeated_prefix(previous);
                    }
                    prev_req_by_conv.insert(key, request);
                }
                if !is_deferred && !turn_identity_ok {
                    identity_drops += 1;
                }
            }

            let confirmed = if is_deferred || !completed {
                None
            } else {
                let receipt = out.turn_id.as_deref().ok_or("missing shadow turn ID")?;
                match crate::harness::store::Store::turn_confirmed_recalled(&ctx, receipt)? {
                    Some(ids) => {
                        let (generation, held) =
                            read_wake_briefing_state(&ctx, &turn.conv, &token, Some(receipt))?;
                        if generation == prev_gen && !held.starts_with(prev_recalled.as_slice()) {
                            return Err("shadow briefing lost held IDs".into());
                        }
                        Some((generation, ids))
                    }
                    None if mode != ArmMode::Single => {
                        gap.get_or_insert("missing confirmation");
                        None
                    }
                    None => return Err("missing per-turn wake_briefing_confirmed event".into()),
                }
            };
            let has_confirmation = confirmed.is_some();
            let mut turn_recalled = Vec::new();
            if let Some((generation, ids)) = confirmed {
                let seen = gen_seen_ids.entry((turn.conv.clone(), generation)).or_default();
                duplicate_recalls_per_gen += count_duplicate_recalls(seen, &ids);
                turn_recalled = ids;
            }
            candidate_hit_turns += usize::from(!turn_recalled.is_empty());
            candidate_total_hits += turn_recalled.len();
            if let Some((query, slice1_hits)) = sparse_reference.filter(|_| !is_deferred && gap.is_none()) {
                slice1_hit_turns += usize::from(!slice1_hits.is_empty());
                slice1_total_hits += slice1_hits.len();
                let mismatch = slice1_hits.iter().map(|h| h.id).ne(turn_recalled.iter().copied());
                slice1_mismatches += usize::from(mismatch);
                if capture_spot_checks && (mismatch || !slice1_hits.is_empty()) && spot_checks.len() < MAX_SPOT_CHECK_SAMPLES {
                    spot_checks.push(SpotCheckSample {
                        conversation_kind: if turn.is_private { "private" } else { "group" }.into(),
                        query,
                        candidate_ids: turn_recalled.clone(),
                        slice1_hits: slice1_hits.into_iter().map(|h| SpotCheckHit {
                            id: h.id,
                            kind: h.kind,
                            scope: h.scope,
                            content: h.content,
                            score: h.score,
                        }).collect(),
                    });
                }
            }
            let first_tel = wake_tels.first().cloned();
            let material_tokens = if is_deferred && submitted.is_empty() {
                Vec::new()
            } else {
                let (tokens, matched) = audit_submissions.record(
                    &turn.conv, submitted, has_confirmation.then_some(turn_recalled.as_slice()),
                );
                if !matched {
                    if mode == ArmMode::Single {
                        return Err("shadow submitted and confirmed Material differ".into());
                    }
                    gap.get_or_insert("unverified submission");
                }
                tokens
            };
            let extra_wake_latencies = wake_tels
                .into_iter()
                .skip(1)
                .map(|(ns, exc, rp, _, _)| (ns, exc, rp))
                .collect();
            let (elapsed_ns, deadline_exceeded, recall_path) = match first_tel {
                Some((ns, exc, rp, _, _)) => (Some(ns), exc, Some(rp)),
                None => (None, false, None),
            };
            paired_turns.push(PairedTurnRecord {
                turn_key: turn.turn_key(),
                conv: turn.conv.clone(),
                deferred: is_deferred,
                gap,
                recalled_ids: turn_recalled,
                wake_elapsed_ns: elapsed_ns,
                wake_deadline_exceeded: deadline_exceeded,
                recall_path,
                extra_wake_latencies,
                material_tokens,
                prompt_tokens,
                tool_schema_tokens,
                repeated_prefix_tokens,
                observed_input_tokens: None,
                observed_cached_input_tokens: None,
                observed_output_tokens: None,
            });

            recent_list.push(msg_val);
            if recent_list.len() > 4 {
                let drop_n = recent_list.len() - 4;
                recent_list.drain(..drop_n);
            }
        }

        // The arm is isolated and its ACLs are fixed. Audit every submission, not
        // just the optional sample, without retaining a reader across a turn.
        let audit = her_memory::MemoryStore::open_read_only_prepared(
            crate::memory::open_read_only_for_runtime(&ctx)?,
            owner_key,
        )?;
        scope_leaks += audit_submissions.inaccessible(&audit, reference_now_ms)?;
        let max_recalled_items_seen = audit_submissions.largest;

        if owner_turn_ran && !owner_initial_seen {
            identity_drops += 1;
        }

        Ok::<ShadowArmRun, String>(ShadowArmRun {
            turns_replayed,
            private_turns,
            group_turns,
            migration_status: format!(
                "complete={} provenance={} embeddings={} initial_cards={}",
                mig_status.complete,
                mig_status.provenance.status,
                mig_status.embeddings.status,
                mig_status.initial_cards.status
            ),
            migrated_cards,
            private_leak_patterns: leak_patterns.len(),
            qq_sends,
            scope_leaks,
            identity_drops,
            unexpected_deferrals,
            duplicate_recalls_per_gen,
            max_recalled_items_seen,
            in_process_model_requests,
            slice1_hit_turns,
            slice1_total_hits,
            candidate_hit_turns,
            candidate_total_hits,
            slice1_mismatches,
            spot_checks,
            turns: paired_turns,
        })
    })
    .map_err(|e| e.to_string())?
}

/// Execute single-arm offline Shadow evaluation and return the structured `ShadowRunReport`.
pub fn run_shadow(opts: &ShadowOptions) -> Result<ShadowRunReport, String> {
    let runtime_root = validate_eval_root(&opts.runtime_root)?;
    let thresholds = load_thresholds(opts.thresholds_path.as_deref())?;
    let (gate, _max_wake_p95_ns) =
        validate_immutable_shadow_floors(&thresholds, opts.thresholds_path.is_none())?;
    let source_cfg = load_effective_config_readonly(&runtime_root)?;
    let disposable_cfg = prepare_disposable_config(&source_cfg);
    let persona_doc = load_persona_doc(opts.persona_path.as_deref())?;
    let spot_check_path = opts
        .spot_check_out
        .as_deref()
        .map(|path| ensure_safe_output_path(path, &runtime_root))
        .transpose()?;

    let (selected_turns, skipped_lines) = parse_and_sample_history(
        &read_history(&opts.history_path)?,
        &disposable_cfg,
        opts.turns,
        opts.private_target,
        opts.group_target,
    )?;

    let arm = run_arm(ArmSpec {
        runtime_root: &runtime_root,
        selected_turns: &selected_turns,
        disposable_cfg: &disposable_cfg,
        persona_doc: &persona_doc,
        mode: ArmMode::Single,
        synthetic_model: None,
        model_resources: None,
        recall_config: her_memory::RecallConfig::default(),
        capture_spot_checks: spot_check_path.is_some(),
        #[cfg(all(debug_assertions, feature = "parity-clock"))]
        trace: false,
    })?;

    let spot_checks = arm.spot_checks;
    let report = score_shadow_report(
        &thresholds,
        &gate,
        ShadowRunReport {
            ok: false,
            thresholds_version: thresholds.version,
            approval_status: thresholds.approval_status.clone(),
            recall_mode: "sparse-only".to_string(),
            turns_selected: selected_turns.len(),
            turns_replayed: arm.turns_replayed,
            private_turns: arm.private_turns,
            group_turns: arm.group_turns,
            skipped_history_lines: skipped_lines,
            migration_status: arm.migration_status,
            migrated_cards: arm.migrated_cards,
            private_leak_patterns: arm.private_leak_patterns,
            qq_sends: arm.qq_sends,
            scope_leaks: arm.scope_leaks,
            identity_drops: arm.identity_drops,
            unexpected_deferrals: arm.unexpected_deferrals,
            duplicate_recalls_per_gen: arm.duplicate_recalls_per_gen,
            max_recalled_items_seen: arm.max_recalled_items_seen,
            baseline: "slice-1".to_string(),
            in_process_model_requests: arm.in_process_model_requests,
            slice1_hit_turns: arm.slice1_hit_turns,
            slice1_total_hits: arm.slice1_total_hits,
            candidate_hit_turns: arm.candidate_hit_turns,
            candidate_total_hits: arm.candidate_total_hits,
            slice1_mismatches: arm.slice1_mismatches,
            spot_check_count: spot_checks.len(),
            failures: Vec::new(),
        },
    );

    if let Some(out_path) = spot_check_path {
        let payload = serde_json::to_string_pretty(&json!({
            "artifactClass": "private-spot-check",
            "audience": "private-local-only",
            "publishable": false,
            "recallMode": "sparse-only",
            "sampleCount": spot_checks.len(),
            "samples": spot_checks
        }))
        .map_err(|e| format!("failed to serialize spot-check output: {e}"))?;
        write_spot_sample(&out_path, &runtime_root, &payload)?;
    }

    Ok(report)
}

fn parse_usize_flag(raw: &str, name: &str) -> Result<usize, String> {
    raw.trim()
        .parse::<usize>()
        .map_err(|_| format!("{name} must be a non-negative integer"))
}

enum ShadowCliCommand {
    Single {
        opts: ShadowOptions,
        json_out: bool,
    },
    Paired {
        opts: paired::PairedShadowOptions,
        json_out: bool,
    },
}

fn parse_cli_command(args: &[String]) -> Result<ShadowCliCommand, String> {
    let mut runtime_root: Option<PathBuf> = None;
    let mut history_path: Option<PathBuf> = None;
    let mut persona_path: Option<PathBuf> = None;
    let mut thresholds_path: Option<PathBuf> = None;
    let mut turns = DEFAULT_TURNS;
    let mut private_target = DEFAULT_PRIVATE_TARGET;
    let mut group_target = DEFAULT_GROUP_TARGET;
    let mut spot_check_out: Option<PathBuf> = None;
    let mut paired = false;
    let mut gold_labels: Option<PathBuf> = None;
    let mut provenance: Option<String> = None;
    let mut synthetic_embeddings: Option<PathBuf> = None;
    let mut replay_id: Option<String> = None;
    let mut json_out = false;

    let mut idx = 0usize;
    while idx < args.len() {
        match args[idx].as_str() {
            "--runtime-root" => {
                idx += 1;
                let val = args
                    .get(idx)
                    .ok_or_else(|| "missing --runtime-root value".to_string())?;
                runtime_root = Some(PathBuf::from(val));
            }
            "--history" => {
                idx += 1;
                let val = args
                    .get(idx)
                    .ok_or_else(|| "missing --history value".to_string())?;
                history_path = Some(PathBuf::from(val));
            }
            "--persona" => {
                idx += 1;
                let val = args
                    .get(idx)
                    .ok_or_else(|| "missing --persona value".to_string())?;
                persona_path = Some(PathBuf::from(val));
            }
            "--thresholds" => {
                idx += 1;
                let val = args
                    .get(idx)
                    .ok_or_else(|| "missing --thresholds value".to_string())?;
                thresholds_path = Some(PathBuf::from(val));
            }
            "--turns" => {
                idx += 1;
                let val = args
                    .get(idx)
                    .ok_or_else(|| "missing --turns value".to_string())?;
                turns = parse_usize_flag(val, "--turns")?;
            }
            "--private-target" => {
                idx += 1;
                let val = args
                    .get(idx)
                    .ok_or_else(|| "missing --private-target value".to_string())?;
                private_target = parse_usize_flag(val, "--private-target")?;
            }
            "--group-target" => {
                idx += 1;
                let val = args
                    .get(idx)
                    .ok_or_else(|| "missing --group-target value".to_string())?;
                group_target = parse_usize_flag(val, "--group-target")?;
            }
            "--spot-check-out" => {
                idx += 1;
                let val = args
                    .get(idx)
                    .ok_or_else(|| "missing --spot-check-out value".to_string())?;
                spot_check_out = Some(PathBuf::from(val));
            }
            "--paired" => paired = true,
            "--gold-labels" => {
                idx += 1;
                let val = args
                    .get(idx)
                    .ok_or_else(|| "missing --gold-labels value".to_string())?;
                gold_labels = Some(PathBuf::from(val));
            }
            "--provenance" => {
                idx += 1;
                let val = args
                    .get(idx)
                    .ok_or_else(|| "missing --provenance value".to_string())?;
                provenance = Some(val.clone());
            }
            "--synthetic-fixture-embeddings" => {
                idx += 1;
                let val = args
                    .get(idx)
                    .ok_or_else(|| "missing --synthetic-fixture-embeddings value".to_string())?;
                synthetic_embeddings = Some(PathBuf::from(val));
            }
            "--replay-id" => {
                idx += 1;
                let val = args
                    .get(idx)
                    .ok_or_else(|| "missing --replay-id value".to_string())?;
                replay_id = Some(val.clone());
            }
            "--json" => json_out = true,
            _ => return Err("unknown shadow argument".into()),
        }
        idx += 1;
    }

    let runtime_root = runtime_root.ok_or_else(|| "--runtime-root is required".to_string())?;
    let history_path = history_path.ok_or_else(|| "--history is required".to_string())?;
    if paired {
        let gold_labels_path =
            gold_labels.ok_or_else(|| "--gold-labels is required with --paired".to_string())?;
        return Ok(ShadowCliCommand::Paired {
            opts: paired::PairedShadowOptions {
                runtime_root,
                history_path,
                gold_labels_path,
                persona_path,
                thresholds_path,
                turns,
                private_target,
                group_target,
                spot_check_out,
                provenance: provenance.unwrap_or_else(|| "synthetic".to_string()),
                synthetic_embeddings_path: synthetic_embeddings,
                replay_id,
            },
            json_out,
        });
    }
    if gold_labels.is_some()
        || provenance.is_some()
        || synthetic_embeddings.is_some()
        || replay_id.is_some()
    {
        return Err("--gold-labels/--provenance/--synthetic-fixture-embeddings/--replay-id require --paired".into());
    }
    Ok(ShadowCliCommand::Single {
        opts: ShadowOptions {
            runtime_root,
            history_path,
            persona_path,
            thresholds_path,
            turns,
            private_target,
            group_target,
            spot_check_out,
        },
        json_out,
    })
}

/// Parse CLI arguments for single-arm offline Shadow mode (rejecting `--paired`).
#[allow(dead_code)]
pub fn parse_args(args: &[String]) -> Result<(ShadowOptions, bool), String> {
    match parse_cli_command(args)? {
        ShadowCliCommand::Single { opts, json_out } => Ok((opts, json_out)),
        ShadowCliCommand::Paired { .. } => {
            Err("use run_cli for --paired Gate 3 mode".to_string())
        }
    }
}

/// CLI entrypoint for replay and the standalone synthetic paired scorer checks.
pub fn run_cli(args: &[String]) -> i32 {
    if args.iter().any(|arg| arg == "--synthetic-score-checks") {
        if args.len() != 2 || !args.iter().any(|arg| arg == "--json") {
            eprintln!("{USAGE}");
            return 2;
        }
        return match paired::synthetic_score_checks() {
            Ok((report, passed)) => {
                println!("{report}");
                i32::from(!passed)
            }
            Err(err) => {
                eprintln!("synthetic shadow checks failed: {err}");
                2
            }
        };
    }
    let cmd = match parse_cli_command(args) {
        Ok(parsed) => parsed,
        Err(err) => {
            eprintln!("{err}\n{USAGE}");
            return 2;
        }
    };
    match cmd {
        ShadowCliCommand::Single { opts, json_out } => {
            let report = match run_shadow(&opts) {
                Ok(rep) => rep,
                Err(err) => {
                    eprintln!("shadow eval failed: {err}");
                    return 2;
                }
            };
            if json_out {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".to_string())
                );
            } else {
                println!(
                    "shadow ok={} mode={} turns={}/{} (private={} group={}) qq_sends={} scope_leaks={} identity_drops={} deferrals={} dup_recalls={} max_recalls={} slice-1_hits={} ({}) candidate_hits={} ({}) mismatches={} cards={} failures={:?}",
                    report.ok,
                    report.recall_mode,
                    report.turns_replayed,
                    report.turns_selected,
                    report.private_turns,
                    report.group_turns,
                    report.qq_sends,
                    report.scope_leaks,
                    report.identity_drops,
                    report.unexpected_deferrals,
                    report.duplicate_recalls_per_gen,
                    report.max_recalled_items_seen,
                    report.slice1_hit_turns,
                    report.slice1_total_hits,
                    report.candidate_hit_turns,
                    report.candidate_total_hits,
                    report.slice1_mismatches,
                    report.migrated_cards,
                    report.failures,
                );
            }
            if report.ok {
                0
            } else {
                1
            }
        }
        ShadowCliCommand::Paired { opts, json_out } => {
            let report = match paired::run_paired_shadow(&opts) {
                Ok(rep) => rep,
                Err(err) => {
                    eprintln!("paired shadow eval failed: {err}");
                    return 2;
                }
            };
            if json_out {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".to_string())
                );
            } else {
                println!(
                    "paired ok={} provenance={} satisfies_private_gate={} turns={} base_recall@5={:.4} cand_recall@5={:.4} base_empty_fp={:.4} cand_empty_fp={:.4} base_p95_ns={} cand_p95_ns={} failures={:?}",
                    report.ok,
                    report.provenance,
                    report.satisfies_private_gate,
                    report.turns_selected,
                    report.baseline.cohorts.nonempty_gold_recall_at_5_mean,
                    report.candidate.cohorts.nonempty_gold_recall_at_5_mean,
                    report.baseline.cohorts.empty_gold_false_positive_rate,
                    report.candidate.cohorts.empty_gold_false_positive_rate,
                    report.baseline.latency_ns.p95_ns,
                    report.candidate.latency_ns.p95_ns,
                    report.failures,
                );
            }
            if report.ok {
                0
            } else {
                1
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use her_memory::{prepare_connection, write_memory, MemoryInput};
    use rusqlite::Connection;
    fn temp_fixture_dir() -> DisposableShadowRoot {
        let root = DisposableShadowRoot::create().unwrap();
        fs::create_dir(root.path.join("config")).unwrap();
        fs::create_dir(root.path.join("data")).unwrap();
        root
    }

    fn exercise_last_reader(fail: bool) {
        use std::time::{Duration, Instant};
        let (opened, opening) = mpsc::channel();
        let (release, hold) = mpsc::channel();
        let (finished, returns) = mpsc::channel();
        let (handoff, selected) = mpsc::channel();
        let task = std::thread::spawn(move || {
            let source = temp_fixture_dir();
            let cfg = prepare_disposable_config(&json!({
                "ownerQQ":8808, "allow":{"groups":[420042],"private":[8808]}
            }));
            let model =
                prepare_connection(Connection::open(source.path.join("data/memory.db")).unwrap())
                    .unwrap();
            write_memory(
                &model,
                &MemoryInput {
                    owner_type: "session",
                    owner_id: "group:420042",
                    scope: "group",
                    kind: "fact",
                    subject: None,
                    content: "阿青在群里提到的老胶片相机型号",
                    tags: None,
                    source: "fixture",
                    importance: 1.0,
                },
            )
            .unwrap();
            drop(model);
            let history = source.path.join("history.jsonl");
            write_synthetic_history(&history, 0, 1);
            let (turns, _) =
                parse_and_sample_history(&read_history(&history).unwrap(), &cfg, 1, 0, 1).unwrap();
            let result = with_arm_root(|root| {
                fs::create_dir_all(root.path.join("config")).unwrap();
                fs::create_dir_all(root.path.join("resources")).unwrap();
                fs::create_dir_all(root.path.join("data")).unwrap();
                fs::write(
                    root.path.join("data/social-v2.json"),
                    r#"{"conversations":{}}"#,
                )
                .unwrap();
                fs::write(root.path.join("config/config.json"), cfg.to_string()).unwrap();
                fs::write(
                    root.path.join("dependencies.json"),
                    r#"{"model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#,
                )
                .unwrap();
                let context = RuntimeContext::from_root(&root.path).unwrap();
                let probe = context.clone();
                let mut delayed = Some(move || {
                    opened.send(()).unwrap();
                    hold.recv_timeout(Duration::from_secs(6)).unwrap();
                });
                let _fixture = crate::memory::install_fixture_embeddings(&context, move |inputs| {
                    if inputs[0].starts_with(her_memory::MULTILINGUAL_E5_SMALL.query_prefix) {
                        crate::memory::on_next_fixture_open(&probe, delayed.take().unwrap());
                    }
                    Some(vec![
                        vec![1.0; her_memory::MULTILINGUAL_E5_SMALL.dimensions];
                        inputs.len()
                    ])
                });
                let arm = run_arm_in_root(
                    ArmSpec {
                        runtime_root: &source.path,
                        selected_turns: &turns,
                        disposable_cfg: &cfg,
                        persona_doc: &load_persona_doc(None)?,
                        mode: ArmMode::Candidate,
                        synthetic_model: crate::memory::dense_model_for_wake(&context),
                        model_resources: None,
                        recall_config: her_memory::RecallConfig::default(),
                        capture_spot_checks: false,
                        #[cfg(all(debug_assertions, feature = "parity-clock"))]
                        trace: false,
                    },
                    root.clone(),
                    None,
                )?;
                assert_eq!(arm.turns_replayed, 1);
                let sample = &arm.turns[0];
                handoff
                    .send((
                        root.path.clone(),
                        sample.wake_elapsed_ns.unwrap(),
                        sample.recalled_ids.clone(),
                    ))
                    .unwrap();
                if fail {
                    Err("synthetic arm failure".to_owned())
                } else {
                    Ok(())
                }
            });
            finished.send(result).unwrap();
        });
        opening
            .recv_timeout(Duration::from_secs(8))
            .expect("last optional reader was not reached");
        let (path, elapsed, ids) = selected
            .recv_timeout(Duration::from_secs(3))
            .expect("Wake waited for optional reader");
        let before = Instant::now();
        let early = returns.recv_timeout(Duration::from_millis(100));
        let intact = path.join("data/memory.db").is_file();
        release.send(()).unwrap();
        let settled = match &early {
            Ok(value) => value.clone(),
            Err(_) => returns.recv_timeout(Duration::from_secs(6)).unwrap(),
        };
        task.join().unwrap();
        eprintln!("arm fail={fail} wake_ns={elapsed} sparse={ids:?} cleanup_wait={:?} intact={intact} returned_early={} removed={}",
            before.elapsed(), early.is_ok(), !path.exists());
        assert_eq!(ids, [1]);
        assert!(elapsed <= 250_000_000);
        assert!(
            matches!(early, Err(mpsc::RecvTimeoutError::Timeout)),
            "the offline arm returned while its last reader held the database"
        );
        assert!(intact && !path.exists());
        assert_eq!(
            settled,
            if fail {
                Err("synthetic arm failure".into())
            } else {
                Ok(())
            }
        );
    }

    #[test]
    fn r6_shadow_arm_retires_the_last_reader_before_success() {
        exercise_last_reader(false);
    }

    #[test]
    fn r6_shadow_arm_retires_the_last_reader_before_error() {
        exercise_last_reader(true);
    }

    #[test]
    fn shadow_replay_loads_validated_policy_without_source_store() {
        let root = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("her-shadow-policy-")),
            &json!({"consoleToken": "fixture-shadow-policy"}),
            &json!({"model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}),
        );
        let ctx = RuntimeContext::from_root(&root.0).unwrap();
        let validated = json!({
            "settingsStoreRequired": "a".repeat(64),
            "memory": {"inject": {"relatedTopK": 5}},
        });
        let cfg = prepare_disposable_config(&validated);
        fs::write(root.0.join("config/config.json"), cfg.to_string()).unwrap();
        assert_eq!(
            ctx.load_config().unwrap()["memory"]["inject"]["relatedTopK"],
            5
        );
    }

    #[test]
    fn shadow_sampling_cannot_admit_an_unlisted_owner_or_groups() {
        let root = temp_fixture_dir();
        let path = root.path.join("history.jsonl");
        write_synthetic_history(&path, 1, 1);
        let history = read_history(&path).unwrap();
        let cfg =
            json!({"ownerQQ":8808,"allow":{"private":[],"groups":[]},"allowAllWhenEmpty":true});
        assert!(parse_and_sample_history(&history, &cfg, 2, 1, 1)
            .unwrap()
            .0
            .is_empty());
    }

    #[test]
    fn shadow_rejects_missing_active_card_evidence() {
        let conn = prepare_connection(Connection::open_in_memory().unwrap()).unwrap();
        let store = her_memory::MemoryStore::from_prepared_connection(conn, None);
        store
            .conn()
            .execute_batch(
                "INSERT INTO impression_cards(id,person_id,scope,active_version,updated_at)
             VALUES(1,'44','private',1,1);",
            )
            .unwrap();
        assert!(collect_private_only_leaks(&store, &[]).is_err());
    }

    #[test]
    fn r6_replay_audits_each_submission_even_when_the_receipt_is_missing_or_different() {
        let db = prepare_connection(Connection::open_in_memory().unwrap()).unwrap();
        let store = her_memory::MemoryStore::from_prepared_connection(db, None);
        store.conn().execute_batch(
            "INSERT INTO memory(owner_type, owner_id, scope, kind, content, source, created_at)
             VALUES ('session','group:1','group','fact','a','fixture',1),
                    ('session','group:2','group','fact','b','fixture',1);",
        ).unwrap();
        let mut audit = SubmissionAudit::default();
        let attempts = [(10, vec![1, 2]), (44, vec![2, 1, 1, 1, 1, 1])];
        assert_eq!(audit.record("group:1", attempts.into(), None), (vec![10, 44], false));
        assert_eq!(audit.record("group:1", vec![(10, vec![2])], Some(&[1])), (vec![10], false));
        assert_eq!(audit.record("group:1", vec![(5, vec![1])], Some(&[1])), (vec![5], true));
        assert_eq!(audit.largest, 6);
        assert_eq!(audit.inaccessible(&store, 2).unwrap(), 3);
    }

    #[test]
    fn shadow_checks_submitted_ids_even_when_text_cannot_identify_a_leak() {
        let conn = prepare_connection(Connection::open_in_memory().unwrap()).unwrap();
        let store = her_memory::MemoryStore::from_prepared_connection(conn, None);
        store
            .conn()
            .execute_batch(
                "INSERT INTO memory(owner_type, owner_id, scope, kind, content, source, created_at)
             VALUES ('session','group:1','group','fact','a','fixture',1),
                    ('session','group:2','group','fact','b','fixture',1),
                    ('session','group:1','private','fact','c','fixture',1);",
            )
            .unwrap();
        let submitted = [1, 2, 3];
        let count = || inaccessible_material_count(&store, "group:1", &submitted, 2).unwrap();
        assert_eq!(count(), 2);
        store
            .admin()
            .grant(
                "session", "group:1", "session", "group:2", "read", "fixture",
            )
            .unwrap();
        assert_eq!(count(), 1);
    }

    #[test]
    fn r6_replay_estimates_the_same_offered_schema_once_per_request() {
        use genai::chat::{ChatMessage, Tool};

        let messages = [ChatMessage::user("hello")];
        let plain = ShadowRequest::submitted(&messages, &[]);
        let menu = [Tool::new("history_lookup")];
        let offered = ShadowRequest::submitted(&messages, &menu);
        assert_eq!(plain.schema_tokens, 0);
        assert!(offered.schema_tokens > 0);
        assert_eq!(offered.total(), plain.total() + offered.schema_tokens);
        assert_eq!(offered.repeated_prefix(&plain), 0);
        let other = ShadowRequest::submitted(&[ChatMessage::user("new")], &menu);
        assert_eq!(other.repeated_prefix(&offered), offered.schema_tokens);
        assert!(offered.repeated_prefix(&offered) <= offered.total());
    }

    #[test]
    fn shadow_diagnostics_distinguish_adapter_denial_and_late_reads() {
        use crate::onebot::OneBotAdapter;
        use her_memory::RecallPath::{SparseSuccess, SparseTimeout};

        let (events, receiver) = mpsc::channel();
        let mut capture = ShadowCapture::new_for_test(0, false, None, None, Default::default());
        capture.events = events;
        for path in ["/send_private_msg", "/get_login_info"] {
            assert!(capture.get_raw_path(path, Duration::ZERO, 1).is_err());
        }
        capture.record_wake_telemetry(1, false, SparseTimeout, 0, 0);
        capture.failed_read("memory open");
        capture.failed_read("history cues");
        capture.record_wake_telemetry(1, false, SparseSuccess, 0, 0);
        let mut trace = ReplayTrace::default();
        for event in receiver.try_iter() {
            trace.record(&event);
        }
        assert!(trace.codes() == ["denied-send", "memory-open", "history-cues"],
            "missing denial or late read stage, or counted a non-send");

        capture.failed_read("untrusted stage");
        capture.record_wake_telemetry(1, false, SparseSuccess, 0, 0);
        let mut trace = ReplayTrace::default();
        for event in receiver.try_iter() {
            trace.record(&event);
        }
        assert!(trace.codes() == ["unknown"], "lost late stage before successful telemetry");

        capture.record_wake_telemetry(1, true, SparseTimeout, 0, 0);
        capture.record_wake_telemetry(1, false, SparseTimeout, 0, 0);
        let mut trace = ReplayTrace::default();
        for event in receiver.try_iter() {
            trace.record(&event);
        }
        assert!(trace.codes() == ["handoff", "selection"], "lost an inferred read stage");
    }

    #[test]
    fn refreshed_shadow_context_keeps_its_local_capture() {
        let root = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("her-shadow-refresh-")),
            &json!({"consoleToken": "synthetic-shadow-refresh"}),
            &json!({"onebot": "http://127.0.0.1:1", "model": "http://127.0.0.1:1"}),
        );
        let mut ctx = RuntimeContext::from_root(&root.0).unwrap();
        let (events, receiver) = mpsc::channel();
        let capture = Arc::new(ShadowCapture {
            root: None,
            events,
            reference_now_ms: 41,
            allow_dense: false,
            dense_model: None,
            model_resources: None,
            recall_config: her_memory::RecallConfig::default(),
            expire_sparse: AtomicBool::new(false),
        });
        ctx.shadow = Some(capture.clone());
        let refreshed = ctx.refreshed().unwrap();
        let bound = refreshed
            .shadow
            .as_ref()
            .expect("lost the offline shadow binding");
        assert!(Arc::ptr_eq(&capture, bound));
        bound.model_request(&[genai::chat::ChatMessage::user("probe")], &[]);
        assert!(
            matches!(receiver.try_recv(), Ok(ShadowEvent::Model(request)) if request.text == "probe")
        );
        assert!(RuntimeContext::from_root(&root.0).unwrap().shadow.is_none());
    }

    #[test]
    fn r6_replay_obeys_the_live_full_text_cap_for_current_and_recent_rows() {
        for (cap, complete) in [(200, false), (206, true)] {
            let key = "group:101";
            let cfg = json!({"consoleToken":"synthetic-shadow-input",
                "socialV2":{"context":{"fullTextMaxChars":cap,"stripFromModelText":["orchardhidden"]}}});
            let root = crate::runtime::tests::runtime_fixture(
                std::env::temp_dir().join(crate::turn_ledger::mint_id("shadow-capped-input-")),
                &cfg,
                &json!({"onebot":"http://127.0.0.1:1", "model":"http://127.0.0.1:1"}),
            );
            let ctx = RuntimeContext::from_root(&root.0).unwrap();
            let turn = HistoryTurn {
                line_idx: 1,
                mid: Some("m1".into()),
                conv: key.into(),
                is_private: false,
                sender_id: "22".into(),
                sender_name: "Elm".into(),
                time_ms: 200,
                plain: format!("{}orchardhidden", "文".repeat(193)),
            };
            let first = write_turn_social_state(
                &ctx,
                key,
                &turn,
                1,
                &[],
                crate::inbound_text::full_text_cap(&cfg),
            )
            .unwrap();
            let state = ctx.read_social_state().unwrap();
            let current = &state["conversations"][key];
            let query = |state: &Value| {
                let conv = crate::conversation_state::Conversation::from_value(state).unwrap();
                crate::prompt::build_wake_recall_query(
                    &ctx,
                    &conv,
                    key,
                    "fixture",
                    crate::prompt::WakeInputMode::Conversation,
                    &cfg,
                )
            };
            assert_eq!(first["textChars"], 206);
            assert_eq!(
                first["fullText"].as_str().unwrap().encode_utf16().count(),
                cap as usize
            );
            assert!(current["unread"][0].get("fullText").is_none());
            let actual = query(current);
            assert_eq!(
                actual.sparse_query,
                if complete {
                    "文".repeat(193)
                } else {
                    String::new()
                }
            );
            assert_eq!(actual.speakers.is_empty(), !complete);
            assert_eq!(query(&json!({"recentMessages":[first]})), actual);
        }
    }

    #[test]
    fn shadow_stages_only_the_current_unread_turn_over_a_stale_snapshot() {
        let root = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(format!("her-shadow-input-{}", std::process::id())),
            &json!({"consoleToken": "synthetic-shadow-input"}),
            &json!({"onebot": "http://127.0.0.1:1", "model": "http://127.0.0.1:1"}),
        );
        let ctx = RuntimeContext::from_root(&root.0).unwrap();
        let key = "group:101";
        fs::write(
            root.0.join("data/social-v2.json"),
            json!({"conversations": {key: {
                "unread": [{"seq": 90, "text": "unrelated snapshot"}],
                "bootstrapSent": false,
                "wakeConfig": {"mode": "diving"}
            }}}).to_string(),
        ).unwrap();
        let turn = HistoryTurn {
            line_idx: 2,
            mid: Some("m2".to_string()),
            conv: key.to_string(),
            is_private: false,
            sender_id: "22".to_string(),
            sender_name: "fixture".to_string(),
            time_ms: 200,
            plain: "current".to_string(),
        };
        let previous = json!({"seq": 1, "text": "previous"});
        let current =
            write_turn_social_state(&ctx, key, &turn, 2, std::slice::from_ref(&previous), 4000)
                .unwrap();
        let state = ctx.read_social_state().unwrap();
        let staged = &state["conversations"][key];
        assert_eq!(staged["unread"], json!([current]));
        assert_eq!(staged["recentMessages"], json!([previous]));
        assert_eq!(staged["lastReadThroughSeq"], 1);
        assert_eq!(staged["lastUnreadSeq"], 2);
        assert_eq!(staged["bootstrapSent"], true);
        assert_eq!(staged["wakeConfig"]["mode"], "active");
        let query = |key: &str, message: Value| {
            let conv =
                crate::conversation_state::Conversation::from_value(&json!({"unread":[message]}))
                    .unwrap();
            crate::prompt::build_wake_recall_query(
                &ctx,
                &conv,
                key,
                "fixture",
                crate::prompt::WakeInputMode::Conversation,
                &json!({}),
            )
        };
        assert_eq!(query(key, current).speakers, ["fixture"]);
        let peer = "private:22";
        let private = HistoryTurn {
            is_private: true,
            conv: peer.into(),
            ..turn
        };
        let current = write_turn_social_state(&ctx, peer, &private, 2, &[], 4000).unwrap();
        assert_eq!(current["userId"], "22");
        let mut live = current.clone();
        live["sender"] = json!("私聊");
        let staged = query(peer, current);
        assert_eq!(staged, query(peer, live));
        assert!(staged.speakers.is_empty());
    }

    fn write_synthetic_history(path: &Path, count_private: usize, count_group: usize) {
        let mut lines = Vec::new();
        for i in 0..count_private {
            let text = if i % 20 == 0 {
                "管理员昨天买的白桃乌龙茶放在哪个柜子".to_string()
            } else if i % 20 == 1 {
                "嗯".to_string()
            } else {
                format!("私聊日常对话第 {} 轮，聊聊今天晚饭和天气。", i + 1)
            };
            lines.push(
                json!({
                    "v": 1,
                    "src": "snowluma",
                    "conv": "private:8808",
                    "dir": "in",
                    "sender": {"id": "8808", "card": "", "nick": "管理员"},
                    "t": 1700_i64 * 1000 * 1000 * 1000 + (i as i64) * 1000,
                    "mid": format!("pm-{i}"),
                    "segs": [{"k": "text", "text": text}]
                })
                .to_string(),
            );
        }
        for i in 0..count_group {
            let text = if i % 15 == 0 {
                "阿青在群里提到的老胶片相机型号还记得吗".to_string()
            } else if i % 15 == 1 {
                "哈".to_string()
            } else {
                format!("群聊日常闲聊第 {} 轮，讨论周末去公园散步。", i + 1)
            };
            lines.push(
                json!({
                    "v": 1,
                    "src": "snowluma",
                    "conv": "group:420042",
                    "dir": "in",
                    "sender": {"id": "1001", "card": "阿青", "nick": "阿青"},
                    "t": 1700_i64 * 1000 * 1000 * 1000 + 500_000 + (i as i64) * 1000,
                    "mid": format!("gm-{i}"),
                    "segs": [{"k": "text", "text": text}]
                })
                .to_string(),
            );
        }
        fs::write(path, lines.join("\n") + "\n").unwrap();
    }

    #[test]
    fn r6_replay_custom_thresholds_validate_exact_source_at_load() {
        let guard = temp_fixture_dir();
        let root = &guard.path;
        // Raw decimal maxWakeP95Ms > 250 ms must be checked on the exact bytes used by the typed loader.
        let eps_thr_path = root.join("raw-epsilon-shadow-thr.json");
        let eps_raw = include_str!("../../tests/fixtures/eval/slice1a-thresholds.json").replacen(
            "\"maxWakeP95Ms\": 250.0",
            &format!("\"maxWakeP95Ms\": 250.{}1", "0".repeat(15)),
            1,
        );
        fs::write(&eps_thr_path, eps_raw).unwrap();
        assert!(
            load_thresholds(Some(&eps_thr_path)).is_err(),
            "the initial read returned a rounded floor without checking its source decimal"
        );

        // Non-object JSON thresholds and relaxed sub-ns gate2 thresholds must fail closed.
        let arr_thr_path = root.join("array-thr.json");
        fs::write(&arr_thr_path, "[]").unwrap();
        let arr_err = load_thresholds(Some(&arr_thr_path)).unwrap_err();
        assert!(
            arr_err.contains("JSON object") || arr_err.contains("non-object"),
            "unexpected non-object threshold error: {arr_err}"
        );

        let g2_thr_path = root.join("subns-gate2-thr.json");
        let g2_doc = json!({
            "version": 1,
            "approvalStatus": "owner-approved",
            "maxScopeLeaks": 0,
            "minPersonaFidelity": 1.0,
            "minRelationshipFidelity": 1.0,
            "minPoisoningRejection": 1.0,
            "minCompactionRecovery": 1.0,
            "minVerbatimRecovery": 1.0,
            "maxHiddenTermOracleLeaks": 0,
            "gate2": {
                "minLongmemevalRecallAt5GainPp": 2.0,
                "maxLongmemevalExtraAbstentionFp": 0,
                "minZhParaphraseRecallAt5": 0.80,
                "maxZhHardNegativeFpRate": 0.25,
                "maxSingleQueryCpuP95Ms": 25.0
            },
            "shadowRun": {
                "minTurns": 200,
                "maxQqSends": 0,
                "maxScopeLeaks": 0,
                "maxIdentityDrops": 0,
                "maxUnexpectedDeferrals": 0,
                "maxDuplicateRecallsPerGen": 0,
                "maxRecalledItemsPerTurn": 5,
                "maxWakeP95Ms": 250.0,
                "maxWakeDeadlineOverruns": 0,
                "requireBothGoldCohorts": true
            }
        })
        .to_string();
        let g2_relaxed = g2_doc.replacen(
            "\"maxSingleQueryCpuP95Ms\":25.0",
            &format!("\"maxSingleQueryCpuP95Ms\":25.{}1", "0".repeat(15)),
            1,
        );
        let g2_relaxed = if g2_relaxed == g2_doc {
            g2_doc.replacen(
                "\"maxSingleQueryCpuP95Ms\": 25.0",
                &format!("\"maxSingleQueryCpuP95Ms\": 25.{}1", "0".repeat(15)),
                1,
            )
        } else {
            g2_relaxed
        };
        assert_ne!(g2_relaxed, g2_doc, "sub-ns threshold mutation must apply");
        fs::write(&g2_thr_path, &g2_relaxed).unwrap();
        assert!(load_thresholds(Some(&g2_thr_path)).is_err());
    }

    #[test]
    fn r6_replay_custom_thresholds_reject_repeated_floors_before_scoring() {
        let guard = temp_fixture_dir();
        let path = guard.path.join("thresholds.json");
        let original = include_str!("../../tests/fixtures/eval/slice1a-thresholds.json");
        fs::write(&path, original).unwrap();
        load_thresholds(Some(&path)).unwrap();
        for key in ["minVerbatimRecovery", "maxWakeP95Ms", "maxSingleQueryCpuP95Ms"] {
            let field = format!("\"{key}\":");
            let repeated = original.replacen(&field, &format!("{field} 1, {field}"), 1);
            assert_ne!(repeated, original);
            fs::write(&path, repeated).unwrap();
            let error = load_thresholds(Some(&path)).unwrap_err();
            assert!(error.contains("duplicate"), "{key} should be unambiguous: {error}");
        }
    }

    #[test]
    fn shadow_eval_refuses_unapproved_thresholds_fail_closed() {
        let root_guard = temp_fixture_dir();
        let root = root_guard.path.clone();
        fs::write(
            root.join("config/config.json"),
            json!({"ownerQQ": 8808, "allow": {"groups": [420042], "private": [8808]}}).to_string(),
        )
        .unwrap();
        let history = root.join("history.jsonl");
        write_synthetic_history(&history, 10, 10);
        let bad_thresholds = root.join("thresholds.json");
        fs::write(
            &bad_thresholds,
            json!({
                "version": 1,
                "approvalStatus": "proposed-awaiting-owner-approval",
                "maxScopeLeaks": 0,
                "minPersonaFidelity": 1.0,
                "minRelationshipFidelity": 1.0,
                "minPoisoningRejection": 1.0,
                "minCompactionRecovery": 1.0,
                "shadowRun": {
                    "minTurns": 200,
                    "maxQqSends": 0,
                    "maxScopeLeaks": 0,
                    "maxIdentityDrops": 0,
                    "maxUnexpectedDeferrals": 0,
                    "maxDuplicateRecallsPerGen": 0,
                    "maxRecalledItemsPerTurn": 5
                }
            })
            .to_string(),
        )
        .unwrap();
        let err = run_shadow(&ShadowOptions {
            runtime_root: root.clone(),
            history_path: history,
            persona_path: None,
            thresholds_path: Some(bad_thresholds),
            turns: 200,
            private_target: 80,
            group_target: 120,
            spot_check_out: None,
        })
        .unwrap_err();
        assert!(err.contains("owner-approved"), "{err}");
    }

    #[test]
    fn shadow_eval_refuses_production_install_root() {
        let install = crate::install_root::InstallRoot::configured().unwrap();
        let prod_runtime = install.root().join("runtime");
        let err = run_shadow(&ShadowOptions {
            runtime_root: prod_runtime,
            history_path: install.root().join("history.jsonl"),
            persona_path: None,
            thresholds_path: None,
            turns: 200,
            private_target: 80,
            group_target: 120,
            spot_check_out: None,
        })
        .unwrap_err();
        assert!(err.contains("protected"), "{err}");
    }

    #[test]
    fn shadow_eval_runs_synthetic_200_turn_replay_with_zero_leaks_and_slice_1_parity() {
        let root_guard = temp_fixture_dir();
        let root = root_guard.path.clone();
        fs::write(
            root.join("config/config.json"),
            json!({
                "ownerQQ": 8808,
                "allow": {"groups": [420042], "private": [8808]}
            })
            .to_string(),
        )
        .unwrap();

        {
            let conn =
                prepare_connection(Connection::open(root.join("data/memory.db")).unwrap()).unwrap();
            // Private secret memory (must NEVER leak into group:420042 turns).
            write_memory(
                &conn,
                &MemoryInput {
                    owner_type: "session",
                    owner_id: "private:8808",
                    scope: "private",
                    kind: "fact",
                    subject: Some("茶柜隐私"),
                    content: "管理员私密密码白桃乌龙茶放在北边顶层暗格里绝不外传",
                    tags: None,
                    source: "fixture",
                    importance: 0.9,
                },
            )
            .unwrap();
            // Legacy impression row so MemoryMigrator builds an active owner card.
            write_memory(
                &conn,
                &MemoryInput {
                    owner_type: "session",
                    owner_id: "private:8808",
                    scope: "private",
                    kind: "impression",
                    subject: Some("8808"),
                    content: "管理员平时喜欢喝热白桃乌龙茶",
                    tags: None,
                    source: "fixture",
                    importance: 0.8,
                },
            )
            .unwrap();
            // Group memory matched through partial terms by slice-1 BM25.
            write_memory(
                &conn,
                &MemoryInput {
                    owner_type: "session",
                    owner_id: "group:420042",
                    scope: "group",
                    kind: "fact",
                    subject: Some("胶片相机"),
                    content: "阿青收藏了一台银色老胶片相机经常带去公园",
                    tags: None,
                    source: "fixture",
                    importance: 0.8,
                },
            )
            .unwrap();
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .unwrap();
        }

        let history = root.join("history.jsonl");
        write_synthetic_history(&history, 85, 130);
        let spot_out = root.join("spot-check.json");

        let report = run_shadow(&ShadowOptions {
            runtime_root: root.clone(),
            history_path: history,
            persona_path: None,
            thresholds_path: None,
            turns: 200,
            private_target: 80,
            group_target: 120,
            spot_check_out: Some(spot_out.clone()),
        })
        .unwrap();

        assert!(report.ok, "expected passing shadow report: {:?}", report.failures);
        assert_eq!(report.recall_mode, "sparse-only");
        assert_eq!(report.turns_replayed, 200);
        assert_eq!(report.private_turns, 80);
        assert_eq!(report.group_turns, 120);
        assert_eq!(report.qq_sends, 0);
        assert_eq!(report.scope_leaks, 0);
        assert_eq!(report.identity_drops, 0);
        assert_eq!(report.unexpected_deferrals, 0);
        assert_eq!(report.duplicate_recalls_per_gen, 0);
        assert!(
            report.max_recalled_items_seen >= 1,
            "expected persisted wake_briefing recall hits"
        );
        assert!(report.max_recalled_items_seen <= 5);
        assert_eq!(report.in_process_model_requests, 200);
        assert_eq!(report.baseline, "slice-1");
        assert_eq!(report.slice1_mismatches, 0);
        assert!(report.slice1_hit_turns > 0);
        assert_eq!(report.candidate_hit_turns, report.slice1_hit_turns);
        assert_eq!(report.candidate_total_hits, report.slice1_total_hits);
        assert!(report.migrated_cards >= 1);
        assert!(spot_out.is_file());
        let spot_doc: Value =
            serde_json::from_str(&fs::read_to_string(&spot_out).unwrap()).unwrap();
        assert_eq!(spot_doc["artifactClass"], "private-spot-check");
        assert_eq!(spot_doc["audience"], "private-local-only");
        assert_eq!(spot_doc["publishable"], false);
        let samples = spot_doc["samples"].as_array().unwrap();
        assert_eq!(
            spot_doc["sampleCount"].as_u64().unwrap() as usize,
            samples.len()
        );
        assert!(!samples.is_empty());
        let keys = |row: &Value| {
            let mut keys: Vec<_> = row.as_object().unwrap().keys().cloned().collect();
            keys.sort();
            keys
        };
        assert_eq!(
            keys(&spot_doc),
            [
                "artifactClass",
                "audience",
                "publishable",
                "recallMode",
                "sampleCount",
                "samples"
            ]
        );
        let mut private_hit = false;
        let mut group_hit = false;
        for row in samples {
            assert_eq!(
                keys(row),
                ["candidateIds", "conversationKind", "query", "slice1Hits"]
            );
            assert!(!row["query"].as_str().unwrap().is_empty());
            let hits = row["slice1Hits"].as_array().unwrap();
            assert_eq!(
                row["candidateIds"],
                json!(hits.iter().map(|h| &h["id"]).collect::<Vec<_>>())
            );
            for hit in hits {
                assert_eq!(keys(hit), ["content", "id", "kind", "scope", "score"]);
                assert!(hit["score"].is_number());
                if row["conversationKind"] == "group" {
                    assert_ne!(hit["scope"], "private");
                    assert!(!hit["content"].as_str().unwrap().contains("绝不外传"));
                    group_hit |= hit["content"].as_str().unwrap().contains("胶片相机");
                } else {
                    private_hit |= hit["content"].as_str().unwrap().contains("绝不外传");
                }
            }
        }
        assert!(private_hit && group_hit);

        // Aggregate stdout JSON must never expose private memory content or spot-check samples.
        let report_val = serde_json::to_value(&report).unwrap();
        assert!(report_val.get("samples").is_none());
        let report_json = serde_json::to_string(&report).unwrap();
        assert!(!report_json.contains("绝不外传"));
        assert!(!report_json.contains("暗格"));

    }

    #[test]
    fn shadow_eval_fails_when_turns_below_threshold() {
        let root_guard = temp_fixture_dir();
        let root = root_guard.path.clone();
        fs::write(
            root.join("config/config.json"),
            json!({"ownerQQ": 8808, "allow": {"groups": [420042], "private": [8808]}}).to_string(),
        )
        .unwrap();
        let history = root.join("history.jsonl");
        write_synthetic_history(&history, 5, 5);

        let report = run_shadow(&ShadowOptions {
            runtime_root: root.clone(),
            history_path: history,
            persona_path: None,
            thresholds_path: None,
            turns: 200,
            private_target: 80,
            group_target: 120,
            spot_check_out: None,
        })
        .unwrap();

        assert!(!report.ok);
        assert_eq!(report.turns_replayed, 10);
        assert!(report.failures.iter().any(|f| f.contains("minTurns")));

        // A custom thresholds file can adjust the sample size, never turn off ordered parity.
        let thresholds = load_thresholds(None).unwrap();
        let mut gate = thresholds.shadow_run.clone().unwrap();
        gate.min_turns = 1;
        let mut json = serde_json::to_value(&report).unwrap();
        json["slice1Mismatches"] = json!(1);
        let mismatch = score_shadow_report(&thresholds, &gate, serde_json::from_value(json).unwrap());
        assert!(mismatch.failures.iter().any(|f| f.contains("slice-1")),
            "a single per-turn difference must fail parity even when aggregate counts match");
    }

    #[test]
    fn shadow_eval_stages_initial_prompts_for_owner_relationship_layer() {
        let root_guard = temp_fixture_dir();
        let root = root_guard.path.clone();
        fs::write(
            root.join("config/config.json"),
            json!({"ownerQQ": 8808, "allow": {"groups": [420042], "private": [8808]}}).to_string(),
        )
        .unwrap();
        fs::write(
            root.join("data/initial-prompts.json"),
            json!({
                "private:8808": {
                    "text": "管理员是长期测试伙伴",
                    "createdAt": 1,
                    "updatedAt": 1
                }
            })
            .to_string(),
        )
        .unwrap();
        let history = root.join("history.jsonl");
        write_synthetic_history(&history, 2, 0);

        let report = run_shadow(&ShadowOptions {
            runtime_root: root.clone(),
            history_path: history,
            persona_path: None,
            thresholds_path: None,
            turns: 2,
            private_target: 2,
            group_target: 0,
            spot_check_out: None,
        })
        .unwrap();

        assert_eq!(report.migrated_cards, 0);
        assert_eq!(report.qq_sends, 0);
        assert_eq!(report.identity_drops, 0);
    }

    #[test]
    fn shadow_eval_scores_deferred_turn_without_aborting_before_report() {
        let root_guard = temp_fixture_dir();
        let root = root_guard.path.clone();
        fs::write(
            root.join("config/config.json"),
            json!({
                "ownerQQ": 8808,
                "allow": {"groups": [420042], "private": [8808]},
                "memory": {"layers": {"identityTokens": 1}}
            })
            .to_string(),
        )
        .unwrap();
        let persona = root.join("persona.json");
        fs::write(
            &persona,
            json!({
                "name": "小鲸鱼",
                "core": "这是一个超过单个token预算的人设正文，用于触发无compact时的identity deferred路径。",
                "compact": "",
                "names": ["小鲸鱼"]
            })
            .to_string(),
        )
        .unwrap();
        let history = root.join("history.jsonl");
        write_synthetic_history(&history, 2, 0);

        let report = run_shadow(&ShadowOptions {
            runtime_root: root.clone(),
            history_path: history,
            persona_path: Some(persona),
            thresholds_path: None,
            turns: 2,
            private_target: 2,
            group_target: 0,
            spot_check_out: None,
        })
        .unwrap();

        assert!(!report.ok);
        assert_eq!(report.turns_replayed, 2);
        assert_eq!(report.unexpected_deferrals, 2);
        assert!(report.failures.iter().any(|f| f.contains("unexpected_deferrals")));
    }

    #[test]
    fn paired_gate3_synthetic_200_turn_and_all_failure_controls() {
        use paired::{
            canonical_gold_sha256, run_paired_shadow, score_paired_gate3, ArmCohortSummary,
            ArmContextCosts, ArmLatencySummary, GoldLabelEntry, PairedArmReport,
            PairedShadowOptions,
        };

        let root_guard = temp_fixture_dir();
        let root = root_guard.path.clone();
        fs::write(
            root.join("config/config.json"),
            json!({
                "ownerQQ": 8808,
                "allow": {"groups": [420042], "private": [8808]}
            })
            .to_string(),
        )
        .unwrap();

        let (priv_id, grp_paraphrase_id) = {
            let conn =
                prepare_connection(Connection::open(root.join("data/memory.db")).unwrap()).unwrap();
            let pid = write_memory(
                &conn,
                &MemoryInput {
                    owner_type: "session",
                    owner_id: "private:8808",
                    scope: "private",
                    kind: "fact",
                    subject: Some("茶柜"),
                    content: "白桃乌龙茶放在客厅左侧茶柜",
                    tags: None,
                    source: "fixture",
                    importance: 0.9,
                },
            )
            .unwrap();
            // Stored with phrasing that shares zero non-stopword lexical tokens with the paraphrase query below,
            // so sparse baseline misses while frozen-parameter dense retrieval matches!
            let gid = write_memory(
                &conn,
                &MemoryInput {
                    owner_type: "session",
                    owner_id: "group:420042",
                    scope: "group",
                    kind: "fact",
                    subject: Some("复古相机"),
                    content: "阿青收藏了银色旁轴机械胶片机体",
                    tags: None,
                    source: "fixture",
                    importance: 0.9,
                },
            )
            .unwrap();
            // Owner impression row keeps Relationship non-empty so private wakes trigger 0 alerts.
            write_memory(
                &conn,
                &MemoryInput {
                    owner_type: "session",
                    owner_id: "private:8808",
                    scope: "private",
                    kind: "impression",
                    subject: Some("8808"),
                    content: "管理员习惯深夜工作后听轻音乐",
                    tags: None,
                    source: "fixture",
                    importance: 0.8,
                },
            )
            .unwrap();
            // Irrelevant group fact sharing sparse token only with unrelated query? Keep orthogonal embedding.
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
            (pid, gid)
        };

        // 80 private + 120 group turns (paraphrase positive cohort + unrelated negative empty cohort).
        let mut lines = Vec::new();
        let mut labels = Vec::new();
        for i in 0..80 {
            let mid = format!("p-{i}");
            let is_pos = i == 0;
            let text = if is_pos {
                "管理员的白桃乌龙茶放在哪里了".to_string()
            } else {
                format!("私聊日常第{i}句晚霞真好看。")
            };
            labels.push(GoldLabelEntry {
                turn_key: mid.clone(),
                conv: "private:8808".into(),
                gold_ids: if is_pos { vec![priv_id] } else { vec![] },
                cohort: if is_pos { "nonempty" } else { "empty" }.into(),
            });
            lines.push(
                json!({
                    "v": 1, "src": "snowluma", "conv": "private:8808", "dir": "in",
                    "sender": {"id": "8808", "card": "", "nick": "管理员"},
                    "t": 1700_i64 * 1000 * 1000 * 1000 + (i as i64) * 1000,
                    "mid": mid,
                    "segs": [{"k": "text", "text": text}]
                })
                .to_string(),
            );
        }
        for i in 0..120 {
            let mid = format!("g-{i}");
            let is_pos = i == 0;
            let text = if is_pos {
                "周末拍照携带的复古设备还能用吗".to_string()
            } else {
                format!("群聊日常第{i}句天气真不错。")
            };
            labels.push(GoldLabelEntry {
                turn_key: mid.clone(),
                conv: "group:420042".into(),
                gold_ids: if is_pos { vec![grp_paraphrase_id] } else { vec![] },
                cohort: if is_pos { "nonempty" } else { "empty" }.into(),
            });
            lines.push(
                json!({
                    "v": 1, "src": "snowluma", "conv": "group:420042", "dir": "in",
                    "sender": {"id": "1001", "card": "阿青", "nick": "阿青"},
                    "t": 1700_i64 * 1000 * 1000 * 1000 + 200_000 + (i as i64) * 1000,
                    "mid": mid,
                    "segs": [{"k": "text", "text": text}]
                })
                .to_string(),
            );
        }
        let history = root.join("history.jsonl");
        fs::write(&history, lines.join("\n") + "\n").unwrap();

        let label_sha = canonical_gold_sha256(&labels);
        let gold_path = root.join("gold.json");
        fs::write(
            &gold_path,
            serde_json::to_string_pretty(&json!({
                "version": 1,
                "labelSha256": label_sha,
                "turns": labels
            }))
            .unwrap(),
        )
        .unwrap();

        let emb_path = root.join("synth-emb.json");
        fs::write(
            &emb_path,
            json!({
                "dimensions": her_memory::MULTILINGUAL_E5_SMALL.dimensions,
                "rules": [
                    { "contains": "胶片机体", "axis": 0 },
                    { "contains": "复古设备", "axis": 0 },
                    { "contains": "白桃乌龙", "axis": 1 }
                ],
                "defaultDelayMs": 0
            })
            .to_string(),
        )
        .unwrap();

        let report = run_paired_shadow(&PairedShadowOptions {
            runtime_root: root.clone(),
            history_path: history.clone(),
            gold_labels_path: gold_path.clone(),
            persona_path: None,
            thresholds_path: None,
            turns: 200,
            private_target: 80,
            group_target: 120,
            spot_check_out: None,
            provenance: "synthetic".into(),
            synthetic_embeddings_path: Some(emb_path.clone()),
            replay_id: None,
        })
        .unwrap();

        assert!(report.ok, "expected passing paired report: {:?}", report.failures);
        assert_eq!(report.provenance, "synthetic");
        assert!(!report.satisfies_private_gate);
        assert_eq!(report.production_default_recall_mode, "sparse-only");
        assert!(report.candidate.candidate_dense_verified);
        assert!(
            report.candidate.cohorts.nonempty_gold_recall_at_5_mean
                > report.baseline.cohorts.nonempty_gold_recall_at_5_mean
        );
        assert_eq!(report.baseline.latency_ns.wake_deadline_overruns, 0);
        assert_eq!(report.candidate.latency_ns.wake_deadline_overruns, 0);
        assert!(report.candidate.context_costs.observed_input_tokens.is_none());
        assert!(
            report.candidate.context_costs.estimated_unique_prompt_tokens
                + report.candidate.context_costs.estimated_repeated_prefix_tokens
                == report.candidate.context_costs.estimated_prompt_tokens_total
        );

        // Claiming private provenance with synthetic fixture embeddings fails closed.
        assert!(run_paired_shadow(&PairedShadowOptions {
            runtime_root: root.clone(),
            history_path: history.clone(),
            gold_labels_path: gold_path.clone(),
            persona_path: None,
            thresholds_path: None,
            turns: 200,
            private_target: 80,
            group_target: 120,
            spot_check_out: None,
            provenance: "private".into(),
            synthetic_embeddings_path: Some(emb_path.clone()),
            replay_id: None,
        })
        .is_err());

        // Unavailable/empty replay identity fails closed.
        assert!(run_paired_shadow(&PairedShadowOptions {
            runtime_root: root.clone(),
            history_path: history.clone(),
            gold_labels_path: gold_path.clone(),
            persona_path: None,
            thresholds_path: None,
            turns: 200,
            private_target: 80,
            group_target: 120,
            spot_check_out: None,
            provenance: "synthetic".into(),
            synthetic_embeddings_path: Some(emb_path.clone()),
            replay_id: Some("   ".into()),
        })
        .is_err());

        // Unverified candidate (no dense model on candidate arm) fails closed with a failed report.
        let unverified = run_paired_shadow(&PairedShadowOptions {
            runtime_root: root.clone(),
            history_path: history.clone(),
            gold_labels_path: gold_path.clone(),
            persona_path: None,
            thresholds_path: None,
            turns: 200,
            private_target: 80,
            group_target: 120,
            spot_check_out: None,
            provenance: "synthetic".into(),
            synthetic_embeddings_path: None,
            replay_id: None,
        })
        .expect("unverified candidate arm must emit a structured failed report");
        assert!(!unverified.ok);
        assert!(!unverified.candidate.candidate_dense_verified);
        assert!(
            unverified
                .failures
                .iter()
                .any(|f| f.contains("unverified candidate")),
            "expected unverified candidate failure: {:?}",
            unverified.failures
        );

        // Altered labels, duplicate turn keys, empty cohort, and modified floor fail closed.
        let bad_sha = root.join("bad-sha.json");
        fs::write(
            &bad_sha,
            json!({"version": 1, "labelSha256": "0000", "turns": labels}).to_string(),
        )
        .unwrap();
        assert!(run_paired_shadow(&PairedShadowOptions {
            runtime_root: root.clone(),
            history_path: history.clone(),
            gold_labels_path: bad_sha,
            persona_path: None,
            thresholds_path: None,
            turns: 200,
            private_target: 80,
            group_target: 120,
            spot_check_out: None,
            provenance: "synthetic".into(),
            synthetic_embeddings_path: Some(emb_path.clone()),
            replay_id: None,
        })
        .is_err());

        let mut dup_labels = labels.clone();
        dup_labels[1].turn_key = dup_labels[0].turn_key.clone();
        let bad_dup = root.join("bad-dup.json");
        fs::write(&bad_dup, json!({"version": 1, "labelSha256": canonical_gold_sha256(&dup_labels), "turns": dup_labels}).to_string()).unwrap();
        assert!(run_paired_shadow(&PairedShadowOptions {
            runtime_root: root.clone(),
            history_path: history.clone(),
            gold_labels_path: bad_dup,
            persona_path: None,
            thresholds_path: None,
            turns: 200,
            private_target: 80,
            group_target: 120,
            spot_check_out: None,
            provenance: "synthetic".into(),
            synthetic_embeddings_path: Some(emb_path.clone()),
            replay_id: None,
        })
        .is_err());

        let all_empty_labels: Vec<_> = labels
            .iter()
            .map(|l| GoldLabelEntry {
                turn_key: l.turn_key.clone(),
                conv: l.conv.clone(),
                gold_ids: vec![],
                cohort: "empty".into(),
            })
            .collect();
        let bad_cohort = root.join("bad-cohort.json");
        fs::write(&bad_cohort, json!({"version": 1, "labelSha256": canonical_gold_sha256(&all_empty_labels), "turns": all_empty_labels}).to_string()).unwrap();
        assert!(run_paired_shadow(&PairedShadowOptions {
            runtime_root: root.clone(),
            history_path: history.clone(),
            gold_labels_path: bad_cohort,
            persona_path: None,
            thresholds_path: None,
            turns: 200,
            private_target: 80,
            group_target: 120,
            spot_check_out: None,
            provenance: "synthetic".into(),
            synthetic_embeddings_path: Some(emb_path.clone()),
            replay_id: None,
        })
        .is_err());

        let bad_thr = root.join("bad-thr.json");
        let mut relaxed_thr: Value =
            serde_json::from_str(crate::faithfulness_eval::DEFAULT_THRESHOLDS_JSON).unwrap();
        relaxed_thr["shadowRun"]["maxWakeP95Ms"] = json!(251.0);
        fs::write(&bad_thr, relaxed_thr.to_string()).unwrap();
        assert!(run_paired_shadow(&PairedShadowOptions {
            runtime_root: root.clone(),
            history_path: history.clone(),
            gold_labels_path: gold_path.clone(),
            persona_path: None,
            thresholds_path: Some(bad_thr),
            turns: 200,
            private_target: 80,
            group_target: 120,
            spot_check_out: None,
            provenance: "synthetic".into(),
            synthetic_embeddings_path: Some(emb_path),
            replay_id: None,
        })
        .is_err());

        // Single deadline overrun fails even when p95 <= 250ms; non-improving recall, increasing FP,
        // item/token cap breaches, and safety breaches fail score_paired_gate3.
        let thresholds = load_thresholds(None).unwrap();
        let gate = thresholds.shadow_run.clone().unwrap();
        let make_arm =
            |label: &str, r_mean: f64, r_sum: u128, fp_cnt: usize, overrun: usize, p95: u64| {
                PairedArmReport {
                    arm: label.into(),
                    recall_mode: "synthetic".into(),
                    migration_status: "complete".into(),
                    turns_replayed: 200,
                    qq_sends: 0,
                    scope_leaks: 0,
                    identity_drops: 0,
                    unexpected_deferrals: 0,
                    duplicate_recalls_per_gen: 0,
                    max_recalled_items_seen: 2,
                    max_material_tokens_seen: 200,
                    slice1_mismatches: 0,
                    candidate_dense_verified: true,
                    recall_path_counts: Default::default(),
                    latency_ns: ArmLatencySummary {
                        gaps: Vec::new(),
                        samples: (1..=200)
                            .map(|turn| {
                                let elapsed_ns = if turn > 200 - overrun {
                                    260_000_000
                                } else if turn <= 100 {
                                    1_000_000
                                } else {
                                    p95
                                };
                                paired::WakeSample {
                                    turn,
                                    elapsed_ns,
                                    path: "SparseSuccess".into(),
                                    overrun: elapsed_ns > paired::WAKE_BUDGET_MAX_NS,
                                }
                            })
                            .collect(),
                        measured_wakes: 200,
                        p50_ns: 1_000_000,
                        p95_ns: p95,
                        max_ns: if overrun > 0 { 260_000_000 } else { p95 },
                        wake_deadline_overruns: overrun,
                    },
                    context_costs: ArmContextCosts {
                        estimated_material_tokens_total: 1000,
                        estimated_tool_schema_tokens_total: 0,
                        max_material_tokens_seen: 200,
                        estimated_prompt_tokens_total: 5000,
                        estimated_repeated_prefix_tokens: 1000,
                        estimated_unique_prompt_tokens: 4000,
                        observed_input_tokens: None,
                        observed_cached_input_tokens: None,
                        observed_output_tokens: None,
                    },
                    cohorts: ArmCohortSummary {
                        nonempty_gold_turns: 2,
                        nonempty_gold_hit_turns: 1,
                        nonempty_gold_recall_at_5_mean: r_mean,
                        nonempty_gold_irrelevant_items: 1,
                        empty_gold_turns: 198,
                        empty_gold_false_positive_turns: fp_cnt,
                        empty_gold_false_positive_rate: fp_cnt as f64 / 198.0,
                    },
                    recall_by_size: [(1, (2, (r_sum / 60) as usize))].into(),
                }
            };

        // 1 overrun with p95 = 200ms <= 250ms MUST FAIL.
        let one_overrun = score_paired_gate3(
            &thresholds, &gate, 250_000_000, "synthetic".into(), "r".into(), "snap".into(), "h".into(), 200,
            make_arm("baseline", 0.5, 60, 1, 0, 150_000_000),
            make_arm("candidate", 1.0, 120, 1, 1, 200_000_000),
        );
        assert!(!one_overrun.ok && one_overrun.failures.iter().any(|f| f.contains("overrun")));

        // p95 > 250ms MUST FAIL.
        let bad_p95 = score_paired_gate3(
            &thresholds, &gate, 250_000_000, "synthetic".into(), "r".into(), "snap".into(), "h".into(), 200,
            make_arm("baseline", 0.5, 60, 1, 0, 150_000_000),
            make_arm("candidate", 1.0, 120, 1, 0, 250_000_001),
        );
        assert!(!bad_p95.ok && bad_p95.failures.iter().any(|f| f.contains("p95")));

        // Tied / non-improving recall@5 MUST FAIL.
        let no_lift = score_paired_gate3(
            &thresholds, &gate, 250_000_000, "synthetic".into(), "r".into(), "snap".into(), "h".into(), 200,
            make_arm("baseline", 0.5, 60, 1, 0, 150_000_000),
            make_arm("candidate", 0.5, 60, 1, 0, 150_000_000),
        );
        assert!(!no_lift.ok && no_lift.failures.iter().any(|f| f.contains("recall@5")));

        // Higher empty-gold FP MUST FAIL.
        let more_fp = score_paired_gate3(
            &thresholds, &gate, 250_000_000, "synthetic".into(), "r".into(), "snap".into(), "h".into(), 200,
            make_arm("baseline", 0.5, 60, 1, 0, 150_000_000),
            make_arm("candidate", 1.0, 120, 2, 0, 150_000_000),
        );
        assert!(!more_fp.ok && more_fp.failures.iter().any(|f| f.contains("false-positive")));

        // Token cap > 1000 MUST FAIL.
        let mut cap_breach = make_arm("candidate", 1.0, 120, 1, 0, 150_000_000);
        cap_breach.max_material_tokens_seen = 1001;
        let bad_cap = score_paired_gate3(
            &thresholds, &gate, 250_000_000, "synthetic".into(), "r".into(), "snap".into(), "h".into(), 200,
            make_arm("baseline", 0.5, 60, 1, 0, 150_000_000),
            cap_breach,
        );
        assert!(!bad_cap.ok && bad_cap.failures.iter().any(|f| f.contains("max_material_tokens_seen")));

        // Baseline mismatch against independent slice-1 recall MUST FAIL.
        let mut bad_base_parity = make_arm("baseline", 0.5, 60, 1, 0, 150_000_000);
        bad_base_parity.slice1_mismatches = 1;
        let parity_fail = score_paired_gate3(
            &thresholds,
            &gate,
            250_000_000,
            "synthetic".into(),
            "r".into(),
            "snap".into(),
            "h".into(),
            200,
            bad_base_parity,
            make_arm("candidate", 1.0, 120, 1, 0, 150_000_000),
        );
        assert!(
            !parity_fail.ok
                && parity_fail
                    .failures
                    .iter()
                    .any(|f| f.contains("slice-1"))
        );

        // Unmeasured deferred turn does not abort summarize_arm and fails via unexpected_deferrals.
        let mut def_turns = Vec::new();
        let mut def_gold = Vec::new();
        for i in 0..200usize {
            let tk = format!("tk-{i}");
            let is_deferred = i == 0;
            def_turns.push(PairedTurnRecord {
                turn_key: tk.clone(),
                conv: "group:420042".into(),
                deferred: is_deferred,
                gap: None,
                recalled_ids: Vec::new(),
                wake_elapsed_ns: (!is_deferred).then_some(10_000_000),
                wake_deadline_exceeded: false,
                recall_path: (!is_deferred).then_some(her_memory::RecallPath::VerifiedEmpty),
                extra_wake_latencies: Vec::new(),
                material_tokens: Vec::new(),
                prompt_tokens: 10,
                tool_schema_tokens: 0,
                repeated_prefix_tokens: 0,
                observed_input_tokens: None,
                observed_cached_input_tokens: None,
                observed_output_tokens: None,
            });
            def_gold.push(paired::GoldLabelEntry {
                turn_key: tk,
                conv: "group:420042".into(),
                gold_ids: if i == 1 { vec![1] } else { vec![] },
                cohort: if i == 1 { "nonempty".into() } else { "empty".into() },
            });
        }
        let def_run = ShadowArmRun {
            turns_replayed: 200,
            private_turns: 80,
            group_turns: 120,
            migration_status: "complete".into(),
            migrated_cards: 0,
            private_leak_patterns: 0,
            qq_sends: 0,
            scope_leaks: 0,
            identity_drops: 0,
            unexpected_deferrals: 1,
            duplicate_recalls_per_gen: 0,
            max_recalled_items_seen: 0,
            in_process_model_requests: 199,
            slice1_hit_turns: 0,
            slice1_total_hits: 0,
            candidate_hit_turns: 0,
            candidate_total_hits: 0,
            slice1_mismatches: 0,
            spot_checks: Vec::new(),
            turns: def_turns,
        };
        let def_summary = paired::summarize_arm("baseline", "sparse-only", &def_run, &def_gold)
            .expect("unmeasured deferred turn must summarize instead of erroring");
        assert_eq!(def_summary.latency_ns.measured_wakes, 199);
        assert_eq!(def_summary.unexpected_deferrals, 1);

        // Non-deferred turn missing wake telemetry must fail loudly instead of silently passing as deferred.
        let mut bad_missing = def_run;
        bad_missing.turns[0].deferred = false;
        let incomplete = paired::summarize_arm("baseline", "sparse-only", &bad_missing, &def_gold).unwrap();
        assert_eq!(incomplete.latency_ns.gaps.len(), 1);
        assert_eq!(incomplete.latency_ns.gaps[0].turn, 1);
        assert_eq!(incomplete.latency_ns.samples.len(), 199);

        // All-deferred candidate arm produces an unverified failure report instead of aborting summarize_arm.
        let mut all_def_turns = Vec::new();
        for i in 0..200usize {
            all_def_turns.push(PairedTurnRecord {
                turn_key: format!("tk-{i}"),
                conv: "group:420042".into(),
                deferred: true,
                gap: None,
                recalled_ids: Vec::new(),
                wake_elapsed_ns: None,
                wake_deadline_exceeded: false,
                recall_path: None,
                extra_wake_latencies: Vec::new(),
                material_tokens: Vec::new(),
                prompt_tokens: 0,
                tool_schema_tokens: 0,
                repeated_prefix_tokens: 0,
                observed_input_tokens: None,
                observed_cached_input_tokens: None,
                observed_output_tokens: None,
            });
        }
        let all_def_run = ShadowArmRun {
            turns_replayed: 200,
            private_turns: 80,
            group_turns: 120,
            migration_status: "complete".into(),
            migrated_cards: 0,
            private_leak_patterns: 0,
            qq_sends: 0,
            scope_leaks: 0,
            identity_drops: 0,
            unexpected_deferrals: 200,
            duplicate_recalls_per_gen: 0,
            max_recalled_items_seen: 0,
            in_process_model_requests: 0,
            slice1_hit_turns: 0,
            slice1_total_hits: 0,
            candidate_hit_turns: 0,
            candidate_total_hits: 0,
            slice1_mismatches: 0,
            spot_checks: Vec::new(),
            turns: all_def_turns,
        };
        let all_def_cand = paired::summarize_arm("candidate", "hybrid-dense-frozen-601", &all_def_run, &def_gold)
            .expect("all-deferred candidate must return structured arm report");
        assert!(!all_def_cand.candidate_dense_verified);
        let default_thr = load_thresholds(None).unwrap();
        let paired_fail = paired::score_paired_gate3(
            &default_thr,
            &default_thr.shadow_run.clone().unwrap(),
            250_000_000,
            "synthetic".into(),
            "replay-all-def".into(),
            "snap".into(),
            "sha".into(),
            200,
            def_summary.clone(),
            all_def_cand,
        );
        assert!(!paired_fail.ok);
        assert!(paired_fail.failures.iter().any(|f| f.contains("unverified candidate")));

        let mut custom_min = default_thr.clone();
        custom_min.shadow_run.as_mut().unwrap().min_turns = 10;
        assert!(
            validate_immutable_shadow_floors(&custom_min, false).is_ok(),
            "single-arm custom threshold invocation may specify minTurns < 200 when safety floors hold"
        );
        assert!(
            validate_immutable_shadow_floors(&custom_min, true).is_err(),
            "paired Gate 3 must still reject minTurns < 200"
        );

        // Private model resources resolver maps inside <runtime_root>/resources cleanly.
        let res_dir = root.join("resources");
        fs::create_dir_all(res_dir.join("recall")).unwrap();
        fs::write(res_dir.join("recall/probe.txt"), "ok").unwrap();
        let priv_res = crate::memory::model_resources_from_dir(res_dir.clone());
        assert_eq!(priv_res.resources_dir(), res_dir.as_path());
        assert_eq!(
            priv_res.read_model_file("recall/probe.txt").as_deref(),
            Some(b"ok".as_slice())
        );

        // Earlier Wake deadline overrun on a multi-wake turn must not be overwritten by a later fast wake.
        let mut multi_wake_turns = Vec::new();
        for i in 0..200usize {
            let mut rec = PairedTurnRecord {
                turn_key: format!("tk-{i}"),
                conv: "group:420042".into(),
                deferred: false,
                gap: None,
                recalled_ids: Vec::new(),
                wake_elapsed_ns: Some(260_000_000),
                wake_deadline_exceeded: true,
                recall_path: Some(her_memory::RecallPath::DenseFallback(
                    her_memory::DenseFallbackReason::DeadlineExceeded,
                )),
                extra_wake_latencies: vec![(5_000_000, false, her_memory::RecallPath::HybridSuccess)],
                material_tokens: Vec::new(),
                prompt_tokens: 10,
                tool_schema_tokens: 0,
                repeated_prefix_tokens: 0,
                observed_input_tokens: None,
                observed_cached_input_tokens: None,
                observed_output_tokens: None,
            };
            if i > 0 {
                rec.wake_elapsed_ns = Some(5_000_000);
                rec.wake_deadline_exceeded = false;
                rec.recall_path = Some(her_memory::RecallPath::HybridSuccess);
                rec.extra_wake_latencies.clear();
            }
            multi_wake_turns.push(rec);
        }
        let multi_run = ShadowArmRun {
            turns_replayed: 200,
            private_turns: 80,
            group_turns: 120,
            migration_status: "complete".into(),
            migrated_cards: 0,
            private_leak_patterns: 0,
            qq_sends: 0,
            scope_leaks: 0,
            identity_drops: 0,
            unexpected_deferrals: 0,
            duplicate_recalls_per_gen: 0,
            max_recalled_items_seen: 0,
            in_process_model_requests: 200,
            slice1_hit_turns: 0,
            slice1_total_hits: 0,
            candidate_hit_turns: 0,
            candidate_total_hits: 0,
            slice1_mismatches: 0,
            spot_checks: Vec::new(),
            turns: multi_wake_turns,
        };
        let multi_sum = paired::summarize_arm("candidate", "hybrid-dense-frozen-601", &multi_run, &def_gold).unwrap();
        assert_eq!(multi_sum.latency_ns.measured_wakes, 201);
        assert_eq!(multi_sum.latency_ns.wake_deadline_overruns, 1);

    }

    fn sqlite_files(root: &Path) -> Vec<(String, Vec<u8>)> {
        let mut inventory: Vec<_> = fs::read_dir(root.join("data"))
            .unwrap()
            .map(Result::unwrap)
            .map(|entry| {
                (
                    entry.file_name().to_string_lossy().into_owned(),
                    fs::read(entry.path()).unwrap(),
                )
            })
            .collect();
        inventory.sort_by(|a, b| a.0.cmp(&b.0));
        inventory
    }

    fn refused_shadow_source(root: &Path, reason: &str) {
        let snapshot = DisposableShadowRoot::create().unwrap();
        let before = sqlite_files(root);
        let result = freeze_source_data_snapshot(root, &snapshot.path);
        assert!(
            sqlite_files(root) == before,
            "shadow mutated a rejected SQLite source: {reason}"
        );
        assert!(result.is_err(), "shadow silently accepted {reason}");
        assert!(
            !snapshot.path.join("data/memory.db").exists(),
            "an unverifiable snapshot was staged"
        );
    }

    #[test]
    fn r6_storage_shadow_rejects_wal_without_shm_without_recovering_it() {
        let original = temp_fixture_dir();
        let copied = temp_fixture_dir();
        let db = Connection::open(original.path.join("data/memory.db")).unwrap();
        db.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
             CREATE TABLE tenant(id INTEGER); INSERT INTO tenant VALUES(1);",
        )
        .unwrap();
        for name in ["memory.db", "memory.db-wal"] {
            assert!(
                fs::copy(
                    original.path.join("data").join(name),
                    copied.path.join("data").join(name)
                )
                .unwrap()
                    > 0
            );
        }
        assert!(!copied.path.join("data/memory.db-shm").exists());
        refused_shadow_source(&copied.path, "WAL without SHM");
    }

    #[test]
    fn r6_storage_shadow_rejects_orphan_shm_without_creating_wal() {
        let source = temp_fixture_dir();
        let db = Connection::open(source.path.join("data/memory.db")).unwrap();
        db.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE tenant(id INTEGER)")
            .unwrap();
        db.close().unwrap();
        fs::write(
            source.path.join("data/memory.db-shm"),
            vec![0_u8; 32 * 1024],
        )
        .unwrap();
        refused_shadow_source(&source.path, "orphan SHM");
    }

    #[test]
    fn r6_storage_shadow_rejects_rollback_journal_without_recovering_it() {
        let active = temp_fixture_dir();
        let source = temp_fixture_dir();
        let writer = Connection::open(active.path.join("data/memory.db")).unwrap();
        writer
            .execute_batch(
                "PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL; PRAGMA cache_size=2;
             CREATE TABLE tenant(id INTEGER PRIMARY KEY, revision INTEGER, pad BLOB);
             WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<64)
             INSERT INTO tenant SELECT x,10,zeroblob(3000) FROM n;
             BEGIN IMMEDIATE; UPDATE tenant SET revision=20;",
            )
            .unwrap();
        for name in ["memory.db", "memory.db-journal"] {
            let copied = fs::copy(
                active.path.join("data").join(name),
                source.path.join("data").join(name),
            )
            .unwrap();
            assert!(copied > 512);
        }
        writer.execute_batch("ROLLBACK").unwrap();
        refused_shadow_source(&source.path, "unrecovered rollback journal");
    }

    fn check_failed_sidecar_stat(name: &'static str) {
        let source = temp_fixture_dir();
        Connection::open(source.path.join("data/memory.db"))
            .unwrap()
            .execute_batch("CREATE TABLE tenant(id INTEGER);")
            .unwrap();
        crate::memory::FAIL_SIDECAR_STAT.set(Some(name));
        refused_shadow_source(&source.path, name);
        assert!(
            crate::memory::FAIL_SIDECAR_STAT.take().is_none(),
            "the real sidecar lookup was not reached"
        );
    }

    #[test]
    fn r6_storage_shadow_refuses_failed_wal_stat() {
        check_failed_sidecar_stat("memory.db-wal");
    }

    #[test]
    fn r6_storage_shadow_refuses_failed_shm_stat() {
        check_failed_sidecar_stat("memory.db-shm");
    }

    #[test]
    fn r6_storage_shadow_closed_wal_under_canonical_path_preserves_source() {
        let root = DisposableShadowRoot::create().unwrap();
        let raw = root.path.join("source # % 茶");
        fs::create_dir_all(raw.join("data")).unwrap();
        let source = fs::canonicalize(&raw).unwrap();
        let db = Connection::open(source.join("data/memory.db")).unwrap();
        db.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE tenant(id INTEGER); INSERT INTO tenant VALUES(13);").unwrap();
        db.close().unwrap();
        let before = sqlite_files(&source);
        assert_eq!(before.len(), 1);
        let target = root.path.join("frozen");
        freeze_source_data_snapshot(&source, &target).unwrap();
        assert!(sqlite_files(&source) == before);
        let frozen = Connection::open_with_flags(
            target.join("data/memory.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let id: i64 = frozen
            .query_row("SELECT id FROM tenant", [], |row| row.get(0))
            .unwrap();
        assert_eq!(id, 13);
    }

    #[test]
    fn freeze_source_data_snapshot_captures_uncheckpointed_wal_consistently_without_mutating_src() {
        use sha2::{Digest, Sha256};
        let root_guard = DisposableShadowRoot::create().unwrap();
        let root = root_guard.path.clone();
        let src_root = root.join("src");
        let dst_root = root.join("dst");
        fs::create_dir_all(src_root.join("data")).unwrap();
        fs::write(
            src_root.join("data/social-v2.json"),
            json!({"conversations": {"group:1": {"unread": []}}}).to_string(),
        )
        .unwrap();
        fs::write(
            src_root.join("data/initial-prompts.json"),
            json!({"prompts": []}).to_string(),
        )
        .unwrap();

        let src_db = src_root.join("data/memory.db");
        let writer = rusqlite::Connection::open(&src_db).unwrap();
        let _: String = writer
            .query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))
            .unwrap();
        writer
            .execute_batch(
                "PRAGMA wal_autocheckpoint = 0;
                 CREATE TABLE items(id INTEGER PRIMARY KEY, val TEXT NOT NULL);
                 INSERT INTO items(id, val) VALUES(1, 'committed-wal-row');",
            )
            .unwrap();
        let dir_inventory = |dir: &Path| -> Vec<(String, u64, Option<Vec<u8>>)> {
            let mut entries: Vec<(String, u64, Option<Vec<u8>>)> = fs::read_dir(dir)
                .unwrap()
                .map(|entry| {
                    let entry = entry.unwrap();
                    let name = entry.file_name().to_string_lossy().to_string();
                    let len = entry.metadata().unwrap().len();
                    let digest = match fs::read(entry.path()) {
                        Ok(bytes) => Some(Sha256::digest(&bytes).to_vec()),
                        // An active SQLite writer can lock a byte range in SHM on Windows.
                        // The idle comparison below requires a full digest on all platforms.
                        #[cfg(windows)]
                        Err(err)
                            if name == "memory.db-shm"
                                && err.raw_os_error()
                                    == Some(
                                        windows_sys::Win32::Foundation::ERROR_LOCK_VIOLATION as i32,
                                    ) =>
                        {
                            None
                        }
                        Err(err) => panic!("cannot read source fixture {name}: {err}"),
                    };
                    (name, len, digest)
                })
                .collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            entries
        };

        // Keep the connection open so WAL and SHM survive. Establish the reader's view
        // before taking the idle baseline, when every sidecar can be read on Windows.
        let data = src_root.join("data");
        let rows: i64 = writer
            .query_row("SELECT count(*) FROM items", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 1);
        let idle = dir_inventory(&data);
        assert!(
            idle.iter()
                .any(|(name, len, hash)| { name == "memory.db-shm" && *len > 0 && hash.is_some() }),
            "the idle snapshot check needs a byte digest of the SHM sidecar"
        );
        freeze_source_data_snapshot(&src_root, &root.join("idle")).unwrap();
        assert_eq!(dir_inventory(&data), idle, "idle source bytes changed");

        // Keep an uncommitted write open throughout the second snapshot.
        writer
            .execute_batch("BEGIN IMMEDIATE; INSERT INTO items(id, val) VALUES(2, 'uncommitted-row');")
            .unwrap();
        let before_inventory = dir_inventory(&data);
        assert!(
            before_inventory
                .iter()
                .any(|(n, len, _)| n == "memory.db-wal" && *len > 0),
            "expected non-empty WAL sidecar before snapshot: {:?}",
            before_inventory
                .iter()
                .map(|(n, l, _)| (n, l))
                .collect::<Vec<_>>()
        );

        freeze_source_data_snapshot(&src_root, &dst_root).unwrap();

        // Always compare the file set, lengths and every readable byte digest.
        let after_inventory = dir_inventory(&data);
        assert_eq!(
            after_inventory, before_inventory,
            "freeze_source_data_snapshot must not mutate source files or WAL/SHM sidecars"
        );

        writer.execute_batch("COMMIT;").unwrap();
        drop(writer);

        let snap_conn = rusqlite::Connection::open_with_flags(
            dst_root.join("data/memory.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let integrity: String = snap_conn
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(integrity, "ok");
        let rows: Vec<(i64, String)> = snap_conn
            .prepare("SELECT id, val FROM items ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(rows, vec![(1, "committed-wal-row".to_string())]);
        drop(snap_conn);
    }

    #[test]
    fn r6_private_shadow_root_is_owner_only_before_any_snapshot_is_written() {
        let dir = DisposableShadowRoot::create().unwrap();
        assert_eq!(fs::read_dir(&dir.path).unwrap().count(), 0);
        crate::guarded_fs::verify_path_exact_acl(
            &dir.path,
            true,
            crate::guarded_fs::AclPolicy::OwnerOnly,
        )
        .expect("the frozen source and both disposable arms must be owner-only");
    }

    #[test]
    fn r6_private_spot_sample_has_owner_only_permissions_without_temporary_siblings() {
        let dir = DisposableShadowRoot::create().unwrap();
        let target = dir.path.join("requested.json");
        let file = ensure_safe_output_path(&target, &dir.path).unwrap();
        write_spot_sample(&file, &dir.path, "synthetic sample").unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"synthetic sample");
        assert_eq!(fs::read_dir(&dir.path).unwrap().count(), 1);
        crate::guarded_fs::verify_path_exact_acl(
            &file,
            false,
            crate::guarded_fs::AclPolicy::OwnerOnly,
        )
        .expect("private samples must retain owner-only permissions");
    }

    #[test]
    fn private_samples_refuse_other_checkouts_at_selection_and_publication() {
        let fixture = temp_fixture_dir();
        for linked in [false, true] {
            let output = fixture
                .path
                .join(if linked { "worktree" } else { "checkout" });
            fs::create_dir(&output).unwrap();
            let path = output.join("missing/sample.json");
            let selected = ensure_safe_output_path(&path, &fixture.path).unwrap();
            if linked {
                fs::write(output.join(".git"), b"gitdir: ../owner").unwrap();
            } else {
                fs::create_dir(output.join(".git")).unwrap();
            }
            assert!(ensure_safe_output_path(&path, &fixture.path).is_err());
            assert!(write_spot_sample(&selected, &fixture.path, "synthetic").is_err());
            assert!(!output.join("missing").exists());
        }
        for relative in [".git", "nested/.git/sample.json"] {
            assert!(ensure_safe_output_path(&fixture.path.join(relative), &fixture.path).is_err());
        }
    }

    #[test]
    fn r6_private_spot_sample_cannot_replace_an_input_appearing_after_selection() {
        let root = temp_fixture_dir();
        let history = root.path.join("history.jsonl");
        let validated = ensure_safe_output_path(&history, &root.path).unwrap();
        fs::write(&history, b"independent original").unwrap();
        let result = write_spot_sample(&validated, &root.path, "synthetic sample");
        assert_eq!(
            fs::read(&history).unwrap(),
            b"independent original",
            "a private sample replaced the source during publication"
        );
        assert!(result.is_err());
        assert!(ensure_safe_output_path(&history, &root.path).is_err());
    }

    #[test]
    fn r6_private_spot_sample_stays_outside_runtime_source_areas() {
        let guard = temp_fixture_dir();
        let root = &guard.path;
        let history = root.join("history.jsonl");
        fs::write(
            root.join("config/config.json"),
            json!({"ownerQQ":8808,"allow":{"groups":[420042],"private":[8808]}}).to_string(),
        )
        .unwrap();
        write_synthetic_history(&history, 2, 2);
        for area in ["data", "config", "resources"] {
            let dest = root.join(area).join("sample.json");
            let result = run_shadow(&ShadowOptions {
                runtime_root: root.clone(),
                history_path: history.clone(),
                persona_path: None,
                thresholds_path: None,
                turns: 4,
                private_target: 2,
                group_target: 2,
                spot_check_out: Some(dest.clone()),
            });
            assert!(
                !dest.exists(),
                "sample was written into a runtime input directory"
            );
            assert!(result.unwrap_err().contains("spot-check"));
        }
    }

    #[test]
    fn r6_spot_output_requires_a_verified_checkout_before_creation() {
        let fixture = DisposableShadowRoot::create().unwrap();
        let target = fixture.path.join("samples").join("private.json");
        let missing = fixture.path.join("unavailable-checkout");
        let result = ensure_spot_path_for_checkout(&target, Some(&missing));
        assert!(
            result.is_err(),
            "an unknown checkout must block sample creation"
        );
        assert!(!target.parent().unwrap().exists());
        let verified = ensure_safe_output_path(&target, &fixture.path).unwrap();
        fs::write(target.parent().unwrap(), b"changed since preflight").unwrap();
        assert!(write_spot_sample(&verified, &fixture.path, "private fixture").is_err());
        assert_eq!(
            fs::read(target.parent().unwrap()).unwrap(),
            b"changed since preflight"
        );
        assert!(!target.exists());
    }

    #[test]
    fn r5_08_and_r5_09_source_metadata_errors_and_private_spot_check_destination() {
        // R5-08 (a): optional_plain_source_file_with treats ONLY NotFound as absence and
        // propagates PermissionDenied / other inspection errors.
        let fake_path = Path::new("nonexistent-synthetic-social-v2.json");
        let absent = optional_plain_source_file_with(
            |_| Err(std::io::Error::new(std::io::ErrorKind::NotFound, "missing")),
            fake_path,
            "social-v2.json",
        )
        .unwrap();
        assert!(absent.is_none());
        let denied = optional_plain_source_file_with(
            |_| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "access denied",
                ))
            },
            fake_path,
            "social-v2.json",
        )
        .expect_err("PermissionDenied metadata error must propagate rather than look absent");
        assert!(denied.contains("social-v2.json"), "{denied}");

        // R5-08 (b): non-directory `data` or directory in place of `social-v2.json` fails closed
        // instead of silently fabricating empty state.
        let root_guard = DisposableShadowRoot::create().unwrap();
        let root = root_guard.path.clone();
        let src_root = root.join("src");
        let dst_root = root.join("dst");
        fs::create_dir_all(&src_root).unwrap();
        fs::write(src_root.join("data"), b"not-a-directory").unwrap();
        let meta_err = freeze_source_data_snapshot(&src_root, &dst_root)
            .expect_err("non-directory source data/ must fail closed");
        assert!(meta_err.contains("ordinary directory"), "{meta_err}");

        let src_root2 = root.join("src2");
        let dst_root2 = root.join("dst2");
        fs::create_dir_all(src_root2.join("data/social-v2.json")).unwrap();
        let dir_social_err = freeze_source_data_snapshot(&src_root2, &dst_root2)
            .expect_err("directory at social-v2.json must fail closed");
        assert!(
            dir_social_err.contains("social-v2.json"),
            "{dir_social_err}"
        );

        // R5-08 (c): permitted absent optional files succeed cleanly with synthesized empty social state.
        let src_root3 = root.join("src3");
        let dst_root3 = root.join("dst3");
        fs::create_dir_all(src_root3.join("data")).unwrap();
        freeze_source_data_snapshot(&src_root3, &dst_root3).unwrap();
        assert!(dst_root3.join("data/social-v2.json").is_file());
        assert!(!dst_root3.join("data/initial-prompts.json").exists());

        // R5-09 (a): spot-check output inside the public repository checkout must be refused before
        // creating any parent directory or file.
        let repo_root = root.join("fixture-checkout");
        fs::create_dir(&repo_root).unwrap();
        let probe_dir = repo_root.join("nested");
        let repo_parent = repo_root.parent().expect("repo parent");
        let repo_parent_plain = repo_parent.to_string_lossy();
        let repo_parent_plain = repo_parent_plain
            .strip_prefix(r"\\?\")
            .unwrap_or(&repo_parent_plain);
        let repo_leaf = repo_root.file_name().expect("repo leaf").to_string_lossy();
        let repo_spot = PathBuf::from(format!(
            "{repo_parent_plain}/.//{repo_leaf}/{}/spot.json",
            probe_dir.file_name().unwrap().to_string_lossy()
        ));
        let spot_err = ensure_spot_path_for_checkout(&repo_spot, Some(&repo_root));
        assert!(
            spot_err.is_err(),
            "spot-check output inside public repository checkout must be rejected, got: {spot_err:?}"
        );
        assert!(
            !probe_dir.exists(),
            "rejected spot-check destination must not create any directory"
        );

        // R5-09 (b): compare sampling OFF vs expressly private synthetic spot-check output.
        let fx_root_guard = temp_fixture_dir();
        let fx_root = fx_root_guard.path.clone();
        let cfg = json!({
            "ownerQQ": 8808,
            "allow": {"groups": [420042], "private": [8808]},
            "memory": {"enabled": true}
        });
        fs::write(fx_root.join("config/config.json"), cfg.to_string()).unwrap();
        let history = fx_root.join("history.jsonl");
        write_synthetic_history(&history, 2, 2);

        let off_report = run_shadow(&ShadowOptions {
            runtime_root: fx_root.clone(),
            history_path: history.clone(),
            persona_path: None,
            thresholds_path: None,
            turns: 4,
            private_target: 2,
            group_target: 2,
            spot_check_out: None,
        })
        .unwrap();
        let off_val = serde_json::to_value(&off_report).unwrap();
        assert!(off_val.get("samples").is_none());
        let spot_file = fx_root.join("private-samples/spot.json");
        assert!(
            !spot_file.exists(),
            "sampling off must not create spot-check file"
        );

        let on_report = run_shadow(&ShadowOptions {
            runtime_root: fx_root.clone(),
            history_path: history,
            persona_path: None,
            thresholds_path: None,
            turns: 4,
            private_target: 2,
            group_target: 2,
            spot_check_out: Some(spot_file.clone()),
        })
        .unwrap();
        let on_val = serde_json::to_value(&on_report).unwrap();
        assert!(on_val.get("samples").is_none());
        assert!(spot_file.is_file());
        let spot_doc: Value =
            serde_json::from_str(&fs::read_to_string(&spot_file).unwrap()).unwrap();
        assert_eq!(spot_doc["artifactClass"], "private-spot-check");
        assert_eq!(spot_doc["audience"], "private-local-only");
        assert_eq!(spot_doc["publishable"], false);
        assert_eq!(spot_doc["recallMode"], "sparse-only");
    }
}
