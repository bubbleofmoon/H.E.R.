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

const USAGE: &str = "\
usage: her-cli eval shadow --runtime-root <root> --history <file.jsonl> [--persona <file.json>] [--thresholds <file.json>] [--turns <N=200>] [--private-target <N=80>] [--group-target <N=120>] [--spot-check-out <file.json>] [--paired --gold-labels <file.json> [--provenance <synthetic|private>] [--synthetic-fixture-embeddings <file.json>] [--replay-id <id>]] [--json]";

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

pub(super) struct DisposableShadowRoot {
    pub(super) path: PathBuf,
}

impl DisposableShadowRoot {
    fn create() -> Result<Self, String> {
        let seq = SHADOW_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "her-shadow-eval-{}-{seq}",
            std::process::id()
        ));
        crate::install_root::check_development_path(&root)?;
        fs::create_dir(&root)
            .map_err(|e| format!("failed to create disposable shadow root: {e}"))?;
        let canonical = fs::canonicalize(&root)
            .map_err(|e| format!("failed to canonicalize disposable shadow root: {e}"))?;
        crate::install_root::check_development_path(&canonical)?;
        Ok(Self { path: canonical })
    }
}

impl Drop for DisposableShadowRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Exclusive in-process capture sink bound to a disposable `RuntimeContext` for Shadow runs.
/// No service, setting, or dependency URL can construct this sender; events drain per turn.
pub(crate) struct ShadowCapture {
    events: mpsc::Sender<ShadowEvent>,
    reference_now_ms: i64,
    pub(crate) allow_dense: bool,
    pub(crate) dense_model: Option<her_memory::DenseModel>,
    pub(crate) model_resources: Option<std::sync::Arc<dyn her_memory::ModelResources>>,
    pub(crate) recall_config: her_memory::RecallConfig,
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

enum ShadowEvent {
    Model(String),
    QqSend,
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
    RecallFailed,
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
            events,
            reference_now_ms,
            allow_dense,
            dense_model,
            model_resources,
            recall_config,
        }
    }

    fn record(&self, event: ShadowEvent) {
        if self.events.send(event).is_err() {
            crate::safe_eprintln!("[shadow] capture receiver unavailable");
        }
    }

    /// Record one captured model request payload JSON.
    pub(crate) fn model_request(&self, messages: String) {
        self.record(ShadowEvent::Model(messages));
    }

    /// Record an outbound QQ send attempt.
    pub(crate) fn qq_send(&self) {
        self.record(ShadowEvent::QqSend);
    }

    /// Record a Wake recall failure event.
    pub(crate) fn recall_failed(&self) {
        self.record(ShadowEvent::RecallFailed);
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
            self.qq_send();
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
    let meta = fs::symlink_metadata(path)
        .map_err(|_| format!("{label} file is unavailable: {}", path.display()))?;
    if !meta.is_file() || crate::guarded_file::is_link(&meta) {
        return Err(format!("{label} must be an ordinary file (not a link)"));
    }
    fs::canonicalize(path).map_err(|_| format!("failed to canonicalize {label}"))
}

fn ensure_safe_output_path(path: &Path) -> Result<PathBuf, String> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| format!("failed to resolve current directory: {e}"))?
            .join(path)
    };
    crate::install_root::check_development_path(&abs)?;
    Ok(abs)
}

/// Validate immutable Slice 1a / Gate 1 / Shadow floors and parse exact decimal `maxWakeP95Ms`.
pub(super) fn validate_immutable_shadow_floors(
    thresholds_path: Option<&Path>,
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
    if let Some(path) = thresholds_path {
        let raw_text = fs::read_to_string(ensure_plain_file(path, "thresholds")?)
            .map_err(|e| format!("failed to read thresholds file: {e}"))?;
        let trimmed = raw_text.trim_start_matches('\u{feff}');
        let raw_val: Value = serde_json::from_str(trimmed)
            .map_err(|e| format!("invalid thresholds JSON: {e}"))?;
        let Some(raw_obj) = raw_val.as_object() else {
            return Err("shadow eval refused non-object thresholds JSON".into());
        };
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
        if raw_val
            .pointer("/shadowRun/requireBothGoldCohorts")
            .and_then(Value::as_bool)
            == Some(false)
        {
            return Err("shadow eval refused raw requireBothGoldCohorts=false".into());
        }
    }
    Ok((gate, max_wake_p95_ns))
}

fn load_thresholds(path: Option<&Path>) -> Result<FaithfulnessThresholds, String> {
    let thresholds = match path {
        Some(p) => {
            let resolved = ensure_plain_file(p, "thresholds")?;
            let raw = fs::read_to_string(&resolved)
                .map_err(|e| format!("failed to read thresholds file: {e}"))?;
            serde_json::from_str::<FaithfulnessThresholds>(raw.trim_start_matches('\u{feff}'))
                .map_err(|e| format!("invalid thresholds JSON: {e}"))?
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

fn allow_id_set(list: &Value) -> HashSet<String> {
    list.as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| {
                    v.as_i64()
                        .map(|n| n.to_string())
                        .or_else(|| v.as_str().map(|s| s.trim().to_string()))
                        .filter(|s| !s.is_empty())
                })
                .collect()
        })
        .unwrap_or_default()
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

fn parse_and_sample_history(
    history_path: &Path,
    cfg: &Value,
    turns_limit: usize,
    private_target: usize,
    group_target: usize,
) -> Result<(Vec<HistoryTurn>, usize), String> {
    let resolved = ensure_plain_file(history_path, "history")?;
    let raw = fs::read_to_string(&resolved)
        .map_err(|e| format!("failed to read history JSONL: {e}"))?;

    let owner = crate::config::owner_id(cfg);
    let allow_groups = allow_id_set(&cfg["allow"]["groups"]);
    let deny_groups = allow_id_set(&cfg["deny"]["groups"]);
    let allow_private = allow_id_set(&cfg["allow"]["private"]);
    let deny_private = allow_id_set(&cfg["deny"]["private"]);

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

        if kind == "private" {
            if deny_private.contains(conv_id) {
                continue;
            }
            let allowed = owner.is_some_and(|id| id.as_i64().to_string() == conv_id)
                || (owner.is_none() && (allow_private.is_empty() || allow_private.contains(conv_id)));
            if !allowed {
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
            if deny_groups.contains(conv_id) {
                continue;
            }
            if !allow_groups.is_empty() && !allow_groups.contains(conv_id) {
                continue;
            }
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
    fs::create_dir_all(dst_root.join("data"))
        .map_err(|e| format!("failed to create frozen shadow data dir: {e}"))?;
    for name in ["memory.db", "memory.db-wal", "memory.db-shm"] {
        let src = canonical_src.join("data").join(name);
        if fs::symlink_metadata(&src).is_ok() {
            let _ = ensure_plain_file(&src, name)?;
        }
    }
    if let Some(ro_conn) = crate::memory::open_sqlite_read_only(&canonical_src, "data", "memory.db")? {
        crate::backup::online_snapshot(
            ro_conn,
            &dst_root.join("data").join("memory.db"),
            "shadow-memory",
            &|| Ok(()),
        )?;
    }
    let src_social = canonical_src.join("data").join("social-v2.json");
    let dst_social = dst_root.join("data").join("social-v2.json");
    if fs::symlink_metadata(&src_social).is_ok() {
        let plain = ensure_plain_file(&src_social, "social-v2.json")?;
        fs::copy(&plain, &dst_social)
            .map_err(|e| format!("failed to copy social-v2.json for shadow run: {e}"))?;
    } else {
        fs::write(&dst_social, json!({"conversations": {}}).to_string())
            .map_err(|e| format!("failed to write shadow social-v2.json: {e}"))?;
    }
    let src_initial = canonical_src.join("data").join("initial-prompts.json");
    if fs::symlink_metadata(&src_initial).is_ok() {
        let plain = ensure_plain_file(&src_initial, "initial-prompts.json")?;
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

    // Copy plain data/memory.db (+ -wal/-shm sidecars) and data/social-v2.json (never ONNX weights).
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
        if scope == "private" && owner_id.starts_with("private:") {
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
        if let Ok(Some(detail)) = admin.person_card_detail(&card.person_id, &card.scope) {
            if let Some(active) = &detail.active {
                let has_private_ev = active
                    .evidence
                    .iter()
                    .any(|ev| ev.superseded_by.is_none() && ev.scope == "private");
                let summary = active.version.summary.trim();
                if has_private_ev
                    && summary.chars().filter(|c| !c.is_whitespace()).count()
                        >= MIN_PRIVATE_SNIPPET_CHARS
                {
                    private_candidates.insert(summary.to_string());
                }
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
) -> Result<Value, String> {
    let msg = json!({
        "seq": seq,
        "sender": turn.sender_name,
        "userId": turn.sender_id,
        "text": turn.plain,
        "plain": turn.plain,
        "time": turn.time_ms,
        "isSelf": false
    });
    let current = UnreadMessage::from_value(&msg).ok_or("invalid shadow message")?;
    ConversationState::for_runtime(ctx)
        .update_or_init(key, |conv| {
            // The copied snapshot may have unrelated unread messages. Replay one input at a time.
            conv.push_unread(current, 1);
            conv.set_field("recentMessages", json!(prev_recent));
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

/// Configuration for executing one paired Shadow arm against a staged runtime root.
pub(super) struct ArmSpec<'a> {
    pub(super) runtime_root: &'a Path,
    pub(super) eval_root: &'a Path,
    pub(super) selected_turns: &'a [HistoryTurn],
    pub(super) disposable_cfg: &'a Value,
    pub(super) persona_doc: &'a Value,
    pub(super) allow_dense: bool,
    pub(super) dense_model: Option<her_memory::DenseModel>,
    pub(super) model_resources: Option<Arc<dyn her_memory::ModelResources>>,
    pub(super) recall_config: her_memory::RecallConfig,
    pub(super) capture_spot_checks: bool,
}

/// Per-turn telemetry, recall output, and token cost record collected from one Shadow arm.
#[derive(Clone, Debug)]
pub(super) struct PairedTurnRecord {
    pub(super) turn_key: String,
    pub(super) conv: String,
    pub(super) deferred: bool,
    pub(super) recalled_ids: Vec<i64>,
    pub(super) wake_elapsed_ns: Option<u64>,
    pub(super) wake_deadline_exceeded: bool,
    pub(super) recall_path: Option<her_memory::RecallPath>,
    /// Additional Wake telemetry samples from re-assembly within the same turn (preserving every overrun).
    pub(super) extra_wake_latencies: Vec<(u64, bool, her_memory::RecallPath)>,
    pub(super) material_tokens: usize,
    pub(super) prompt_tokens: usize,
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

fn common_prefix_len_char_boundary(a: &str, b: &str) -> usize {
    a.char_indices()
        .zip(b.chars())
        .take_while(|((_, ca), cb)| ca == cb)
        .map(|((idx, ca), _)| idx + ca.len_utf8())
        .last()
        .unwrap_or(0)
}

/// Stage an isolated runtime directory for one arm, run optional dense backfill/migration,
/// execute every selected turn, and return collected telemetry and invariant counts.
pub(super) fn run_arm(spec: ArmSpec<'_>) -> Result<ShadowArmRun, String> {
    let runtime_root = spec.runtime_root.to_path_buf();
    let eval_root = spec.eval_root.to_path_buf();
    let selected_turns = spec.selected_turns.to_vec();
    let disposable_cfg = spec.disposable_cfg.clone();
    let persona_doc = spec.persona_doc.clone();
    let allow_dense = spec.allow_dense;
    let dense_model = spec.dense_model;
    let model_resources = spec.model_resources;
    let recall_config = spec.recall_config;
    let capture_spot_checks = spec.capture_spot_checks;

    crate::harness::routes::block_on_shared(async move {
        let (mut ctx, persona_name, compact, core) = stage_disposable_runtime(
            &runtime_root,
            &eval_root,
            &disposable_cfg,
            &persona_doc,
        )?;

        let reference_now_ms = selected_turns.last().ok_or("empty shadow sample")?.time_ms;
        let (events, receiver) = mpsc::channel();
        // Freeze the recency clock to the end of the sample for both rankings.
        ctx.shadow = Some(Arc::new(ShadowCapture {
            events,
            reference_now_ms,
            allow_dense,
            dense_model,
            model_resources,
            recall_config,
        }));

        // Run background migration on the disposable copy of memory.db.
        let stop = AtomicBool::new(false);
        let mig_status = crate::memory::run_migration_once(&ctx, &stop, None)?;

        let owner_key =
            crate::config::owner_id(&disposable_cfg).map(|id| format!("private:{}", id.as_i64()));
        let source_has_owner_initial = match owner_key.as_deref() {
            Some(owner_priv_key) => {
                let src_initial = runtime_root.join("data").join("initial-prompts.json");
                if fs::symlink_metadata(&src_initial).is_ok() {
                    let plain = ensure_plain_file(&src_initial, "initial-prompts.json")?;
                    let raw = fs::read_to_string(&plain)
                        .map_err(|e| format!("failed to read source initial-prompts.json: {e}"))?;
                    let body = raw.strip_prefix('\u{FEFF}').unwrap_or(&raw);
                    serde_json::from_str::<Value>(body)
                        .ok()
                        .and_then(|v| v.as_object().cloned())
                        .is_some_and(|map| {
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

            let owner_has_card = match owner_key.as_deref() {
                Some(owner_priv_key) => store
                    .admin()
                    .list_people_cards(Some(owner_priv_key))
                    .map_err(|e| format!("failed to inspect owner card: {e}"))?
                    .iter()
                    .any(|c| c.active_version.is_some()),
                None => false,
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
        let mut prev_req_by_conv: HashMap<(String, String), String> = HashMap::new();

        let mut private_turns = 0usize;
        let mut group_turns = 0usize;
        let mut turns_replayed = 0usize;
        let mut scope_leaks = 0usize;
        let mut identity_drops = 0usize;
        let mut unexpected_deferrals = 0usize;
        let mut duplicate_recalls_per_gen = 0usize;
        let mut max_recalled_items_seen = 0usize;
        let mut slice1_hit_turns = 0usize;
        let mut slice1_total_hits = 0usize;
        let mut candidate_hit_turns = 0usize;
        let mut candidate_total_hits = 0usize;
        let mut slice1_mismatches = 0usize;
        let mut in_process_model_requests = 0usize;
        let mut qq_sends = 0usize;
        let mut spot_checks: Vec<SpotCheckSample> = Vec::new();
        let mut paired_turns = Vec::with_capacity(selected_turns.len());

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
            let msg_val = write_turn_social_state(&ctx, &turn.conv, turn, seq, recent_list)?;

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
            for event in receiver.try_iter() {
                match event {
                    ShadowEvent::QqSend => qq_sends += 1,
                    ShadowEvent::Model(text) => captured.push(text),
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
                        wake_tels.push((
                            elapsed_ns,
                            deadline_exceeded,
                            recall_path,
                            material_tokens,
                            recalled_count,
                        ));
                    }
                    ShadowEvent::RecallFailed => return Err("shadow recall failed".into()),
                }
            }
            if is_deferred {
                let first_tel = wake_tels.first().cloned();
                let material_tokens = wake_tels.last().map_or(0, |(_, _, _, mt, _)| *mt);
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
                    deferred: true,
                    recalled_ids: Vec::new(),
                    wake_elapsed_ns: elapsed_ns,
                    wake_deadline_exceeded: deadline_exceeded,
                    recall_path,
                    extra_wake_latencies,
                    material_tokens,
                    prompt_tokens: 0,
                    repeated_prefix_tokens: 0,
                    observed_input_tokens: None,
                    observed_cached_input_tokens: None,
                    observed_output_tokens: None,
                });
                recent_list.push(msg_val);
                if recent_list.len() > 4 {
                    let drop_n = recent_list.len() - 4;
                    recent_list.drain(..drop_n);
                }
                continue;
            }
            if captured.is_empty() || !out.is_completed() || out.admitted_token.as_deref() != Some(&token) {
                return Err("missing completed shadow turn or model request".into());
            }
            let wake_path = wake_tels.last().map(|t| t.2.clone());
            let (query, slice1_hits) = match baseline_result {
                Some((q, Ok(rows))) => (q, rows),
                Some((_, Err(err))) => return Err(err),
                None if matches!(wake_path, Some(her_memory::RecallPath::VerifiedEmpty)) => {
                    (String::new(), Vec::new())
                }
                None => return Err("missing sparse shadow reference".into()),
            };
            in_process_model_requests += captured.len();
            let prompt_tokens: usize = captured
                .iter()
                .map(|r| crate::briefing::estimate_tokens(r))
                .sum();
            let repeated_prefix_tokens = captured
                .first()
                .map(|first_req| {
                    let k = (turn.conv.clone(), token.clone());
                    let rep = prev_req_by_conv
                        .get(&k)
                        .map_or(0, |prev| {
                            let end = common_prefix_len_char_boundary(prev, first_req);
                            crate::briefing::estimate_tokens(&first_req[..end])
                        });
                    prev_req_by_conv.insert(k, first_req.clone());
                    rep
                })
                .unwrap_or(0);
            {
                let mut turn_identity_ok = true;
                for req_text in &captured {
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
                }
                if !turn_identity_ok {
                    identity_drops += 1;
                }
            }

            let receipt = out.turn_id.as_deref().ok_or("missing shadow turn ID")?;
            let (cur_gen, cur_recalled) = read_wake_briefing_state(&ctx, &turn.conv, &token, Some(receipt))?;
            if cur_gen == prev_gen && !cur_recalled.starts_with(prev_recalled.as_slice()) {
                return Err("shadow briefing lost held IDs".into());
            }
            let turn_recalled = crate::harness::store::Store::turn_confirmed_recalled(&ctx, receipt)?
                .ok_or_else(|| "missing per-turn wake_briefing_confirmed event".to_string())?;
            slice1_hit_turns += usize::from(!slice1_hits.is_empty());
            slice1_total_hits += slice1_hits.len();
            candidate_hit_turns += usize::from(!turn_recalled.is_empty());
            candidate_total_hits += turn_recalled.len();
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
            max_recalled_items_seen = max_recalled_items_seen.max(turn_recalled.len());
            let seen = gen_seen_ids
                .entry((turn.conv.clone(), cur_gen))
                .or_default();
            for &id in &turn_recalled {
                if !seen.insert(id) {
                    duplicate_recalls_per_gen += 1;
                }
            }

            let first_tel = wake_tels.first().cloned();
            let material_tokens = wake_tels.last().map_or(0, |(_, _, _, mt, _)| *mt);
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
                deferred: false,
                recalled_ids: turn_recalled,
                wake_elapsed_ns: elapsed_ns,
                wake_deadline_exceeded: deadline_exceeded,
                recall_path,
                extra_wake_latencies,
                material_tokens,
                prompt_tokens,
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
    let (gate, _max_wake_p95_ns) = validate_immutable_shadow_floors(
        opts.thresholds_path.as_deref(),
        &thresholds,
        opts.thresholds_path.is_none(),
    )?;
    let source_cfg = load_effective_config_readonly(&runtime_root)?;
    let disposable_cfg = prepare_disposable_config(&source_cfg);
    let persona_doc = load_persona_doc(opts.persona_path.as_deref())?;
    let spot_check_path = opts
        .spot_check_out
        .as_deref()
        .map(ensure_safe_output_path)
        .transpose()?;

    let (selected_turns, skipped_lines) = parse_and_sample_history(
        &opts.history_path,
        &disposable_cfg,
        opts.turns,
        opts.private_target,
        opts.group_target,
    )?;

    let root_guard = DisposableShadowRoot::create()?;
    let arm = run_arm(ArmSpec {
        runtime_root: &runtime_root,
        eval_root: &root_guard.path,
        selected_turns: &selected_turns,
        disposable_cfg: &disposable_cfg,
        persona_doc: &persona_doc,
        allow_dense: false,
        dense_model: None,
        model_resources: None,
        recall_config: her_memory::RecallConfig::default(),
        capture_spot_checks: spot_check_path.is_some(),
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
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create spot-check parent dir: {e}"))?;
        }
        let payload = serde_json::to_string_pretty(&json!({
            "recallMode": "sparse-only",
            "sampleCount": spot_checks.len(),
            "samples": spot_checks
        }))
        .map_err(|e| format!("failed to serialize spot-check output: {e}"))?;
        crate::guarded_file::write_atomic(&out_path, payload.as_bytes())
            .map_err(|e| format!("failed to write spot-check file: {e}"))?;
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
            other => return Err(format!("unknown shadow argument: {other}")),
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

/// CLI entrypoint for `her-cli eval shadow` (both single-arm and paired Gate 3 modes).
pub fn run_cli(args: &[String]) -> i32 {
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
    use std::sync::atomic::AtomicU64;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    fn temp_fixture_dir(tag: &str) -> PathBuf {
        let dir = crate::install_root::development_root(std::env::temp_dir().join(format!(
            "her-shadow-unit-{tag}-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        )));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("config")).unwrap();
        fs::create_dir_all(dir.join("data")).unwrap();
        dir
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
            events,
            reference_now_ms: 41,
            allow_dense: false,
            dense_model: None,
            model_resources: None,
            recall_config: her_memory::RecallConfig::default(),
        });
        ctx.shadow = Some(capture.clone());
        let refreshed = ctx.refreshed().unwrap();
        let bound = refreshed
            .shadow
            .as_ref()
            .expect("lost the offline shadow binding");
        assert!(Arc::ptr_eq(&capture, bound));
        bound.model_request("probe".to_owned());
        assert!(matches!(receiver.try_recv(), Ok(ShadowEvent::Model(text)) if text == "probe"));
        assert!(RuntimeContext::from_root(&root.0).unwrap().shadow.is_none());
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
        let current = write_turn_social_state(&ctx, key, &turn, 2, std::slice::from_ref(&previous)).unwrap();
        let state = ctx.read_social_state().unwrap();
        let staged = &state["conversations"][key];
        assert_eq!(staged["unread"], json!([current]));
        assert_eq!(staged["recentMessages"], json!([previous]));
        assert_eq!(staged["lastReadThroughSeq"], 1);
        assert_eq!(staged["lastUnreadSeq"], 2);
        assert_eq!(staged["bootstrapSent"], true);
        assert_eq!(staged["wakeConfig"]["mode"], "active");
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
    fn shadow_eval_refuses_unapproved_thresholds_fail_closed() {
        let root = temp_fixture_dir("unapproved");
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
        let _ = fs::remove_dir_all(&root);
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
        let root = temp_fixture_dir("200turns");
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

        // Aggregate stdout JSON must never expose private memory content.
        let report_json = serde_json::to_string(&report).unwrap();
        assert!(!report_json.contains("绝不外传"));
        assert!(!report_json.contains("暗格"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn shadow_eval_fails_when_turns_below_threshold() {
        let root = temp_fixture_dir("short");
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
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn shadow_eval_stages_initial_prompts_for_owner_relationship_layer() {
        let root = temp_fixture_dir("initial-prompts");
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
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn shadow_eval_scores_deferred_turn_without_aborting_before_report() {
        let root = temp_fixture_dir("deferred");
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
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn paired_gate3_synthetic_200_turn_and_all_failure_controls() {
        use paired::{
            canonical_gold_sha256, run_paired_shadow, score_paired_gate3, ArmCohortSummary,
            ArmContextCosts, ArmLatencySummary, GoldLabelEntry, PairedArmReport,
            PairedShadowOptions,
        };

        let root = temp_fixture_dir("paired-200");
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
        fs::write(&bad_dup, json!({"version": 1, "turns": dup_labels}).to_string()).unwrap();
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
        fs::write(&bad_cohort, json!({"version": 1, "turns": all_empty_labels}).to_string()).unwrap();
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
        let make_arm = |label: &str, r_mean: f64, r_sum: u128, fp_cnt: usize, overrun: usize, p95: u64| PairedArmReport {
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
                measured_wakes: 200,
                p50_ns: 1_000_000,
                p95_ns: p95,
                max_ns: if overrun > 0 { 260_000_000 } else { p95 },
                wake_deadline_overruns: overrun,
            },
            context_costs: ArmContextCosts {
                estimated_material_tokens_total: 1000,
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
            recall_scaled_sum: r_sum,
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
                recalled_ids: Vec::new(),
                wake_elapsed_ns: (!is_deferred).then_some(10_000_000),
                wake_deadline_exceeded: false,
                recall_path: (!is_deferred).then_some(her_memory::RecallPath::VerifiedEmpty),
                extra_wake_latencies: Vec::new(),
                material_tokens: 0,
                prompt_tokens: 10,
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
        assert!(
            paired::summarize_arm("baseline", "sparse-only", &bad_missing, &def_gold).is_err(),
            "non-deferred turn with missing wake telemetry must error"
        );

        // All-deferred candidate arm produces an unverified failure report instead of aborting summarize_arm.
        let mut all_def_turns = Vec::new();
        for i in 0..200usize {
            all_def_turns.push(PairedTurnRecord {
                turn_key: format!("tk-{i}"),
                conv: "group:420042".into(),
                deferred: true,
                recalled_ids: Vec::new(),
                wake_elapsed_ns: None,
                wake_deadline_exceeded: false,
                recall_path: None,
                extra_wake_latencies: Vec::new(),
                material_tokens: 0,
                prompt_tokens: 0,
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

        // Raw decimal maxWakeP95Ms > 250 ms before f64 rounding must fail closed in validate_immutable_shadow_floors.
        let eps_thr_path = root.join("raw-epsilon-shadow-thr.json");
        let eps_raw = include_str!("../../tests/fixtures/eval/slice1a-thresholds.json").replacen(
            "\"maxWakeP95Ms\": 250.0",
            &format!("\"maxWakeP95Ms\": 250.{}1", "0".repeat(15)),
            1,
        );
        fs::write(&eps_thr_path, eps_raw).unwrap();
        let eps_thr = load_thresholds(Some(&eps_thr_path)).unwrap();
        assert!(validate_immutable_shadow_floors(Some(&eps_thr_path), &eps_thr, true).is_err());
        let mut custom_min = eps_thr.clone();
        custom_min.shadow_run.as_mut().unwrap().max_wake_p95_ms = 250.0;
        custom_min.shadow_run.as_mut().unwrap().min_turns = 10;
        assert!(
            validate_immutable_shadow_floors(None, &custom_min, false).is_ok(),
            "single-arm custom threshold invocation may specify minTurns < 200 when safety floors hold"
        );
        assert!(
            validate_immutable_shadow_floors(None, &custom_min, true).is_err(),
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

        // Non-object JSON thresholds and relaxed sub-ns gate2 thresholds must fail closed.
        let arr_thr_path = root.join("array-thr.json");
        fs::write(&arr_thr_path, "[]").unwrap();
        let arr_err =
            validate_immutable_shadow_floors(Some(&arr_thr_path), &default_thr, true).unwrap_err();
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
        let g2_loaded = load_thresholds(Some(&g2_thr_path)).unwrap();
        assert!(validate_immutable_shadow_floors(Some(&g2_thr_path), &g2_loaded, true).is_err());

        // Earlier Wake deadline overrun on a multi-wake turn must not be overwritten by a later fast wake.
        let mut multi_wake_turns = Vec::new();
        for i in 0..200usize {
            let mut rec = PairedTurnRecord {
                turn_key: format!("tk-{i}"),
                conv: "group:420042".into(),
                deferred: false,
                recalled_ids: Vec::new(),
                wake_elapsed_ns: Some(260_000_000),
                wake_deadline_exceeded: true,
                recall_path: Some(her_memory::RecallPath::DenseFallback(
                    her_memory::DenseFallbackReason::DeadlineExceeded,
                )),
                extra_wake_latencies: vec![(5_000_000, false, her_memory::RecallPath::HybridSuccess)],
                material_tokens: 0,
                prompt_tokens: 10,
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

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn freeze_source_data_snapshot_captures_uncheckpointed_wal_consistently_without_mutating_src() {
        let root = crate::install_root::development_root(
            std::env::temp_dir().join(format!("her-shadow-wal-snap-{}", std::process::id())),
        );
        let _ = fs::remove_dir_all(&root);
        let src_root = root.join("src");
        let dst_root = root.join("dst");
        fs::create_dir_all(src_root.join("data")).unwrap();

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
        // Start an uncommitted transaction holding a pending row in WAL while freeze runs.
        writer
            .execute_batch("BEGIN IMMEDIATE; INSERT INTO items(id, val) VALUES(2, 'uncommitted-row');")
            .unwrap();

        freeze_source_data_snapshot(&src_root, &dst_root).unwrap();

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
        let _ = fs::remove_dir_all(&root);
    }
}
