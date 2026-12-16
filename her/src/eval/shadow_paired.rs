//! Paired Gate 3 offline shadow evaluation and synthetic controls (#602).

use super::{
    ensure_plain_file, load_persona_doc, load_thresholds, parse_and_sample_history,
    prepare_disposable_config, run_arm, ArmSpec, DisposableShadowRoot, HistoryTurn, ShadowArmRun,
};
use crate::eval::{load_effective_config_readonly, validate_eval_root};
use crate::faithfulness_eval::{FaithfulnessThresholds, ShadowRunThresholds};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Frozen Gate 2 cosine-distance threshold selected in Wave 1 (`#601`).
pub const FROZEN_DENSE_ONLY_MAX_DISTANCE: f64 = 0.153;
/// Frozen Gate 2 runner-up margin threshold selected in Wave 1 (`#601`).
pub const FROZEN_DENSE_ONLY_MIN_GAP: f64 = 0.010;
/// Maximum allowed per-wake recall latency (250 ms in nanoseconds).
pub(super) const WAKE_BUDGET_MAX_NS: u64 = 250_000_000;
const MATERIAL_TOKEN_CAP: usize = 1000;
const RECALL_AT_K: usize = 5;
/// Exact common denominator for 1..=5: lcm(1,2,3,4,5) = 60.
const RECALL_SCALE_LCM: u128 = 60;

/// Configuration options for paired Gate 3 baseline vs. candidate evaluation.
#[derive(Clone, Debug)]
pub struct PairedShadowOptions {
    pub runtime_root: PathBuf,
    pub history_path: PathBuf,
    pub gold_labels_path: PathBuf,
    pub persona_path: Option<PathBuf>,
    pub thresholds_path: Option<PathBuf>,
    pub turns: usize,
    pub private_target: usize,
    pub group_target: usize,
    pub spot_check_out: Option<PathBuf>,
    pub provenance: String,
    pub synthetic_embeddings_path: Option<PathBuf>,
    pub replay_id: Option<String>,
}

/// One gold-labeled evaluation turn used for paired recall@5 and empty-gold false-positive checks.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GoldLabelEntry {
    pub turn_key: String,
    pub conv: String,
    pub gold_ids: Vec<i64>,
    pub cohort: String,
}

/// Versioned gold labels file format verified against canonical SHA-256 checksums.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GoldLabelsDocument {
    pub version: u32,
    #[serde(default)]
    pub label_sha256: Option<String>,
    pub turns: Vec<GoldLabelEntry>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SyntheticEmbeddingRule {
    contains: String,
    axis: usize,
    #[serde(default)]
    delay_ms: u64,
    #[serde(default)]
    apply_to_passages: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SyntheticEmbeddingFixture {
    dimensions: usize,
    rules: Vec<SyntheticEmbeddingRule>,
    #[serde(default)]
    default_delay_ms: u64,
}

/// Frozen Gate 2 candidate parameters evaluated in the candidate arm (`0.153` / `0.010`).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FrozenCandidateParams {
    pub dense_only_max_distance: f64,
    pub dense_only_min_gap: f64,
}

/// Integer nanosecond latency percentiles and overrun count across all measured wakes in an arm.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArmLatencySummary {
    pub measured_wakes: usize,
    pub p50_ns: u64,
    pub p95_ns: u64,
    pub max_ns: u64,
    pub wake_deadline_overruns: usize,
}

/// Prompt, Material, and provider-observed token accounting for one evaluation arm.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArmContextCosts {
    pub estimated_material_tokens_total: u64,
    pub max_material_tokens_seen: usize,
    pub estimated_prompt_tokens_total: u64,
    /// Prefix overlap reported separately; never added a second time to `estimatedPromptTokensTotal`.
    pub estimated_repeated_prefix_tokens: u64,
    pub estimated_unique_prompt_tokens: u64,
    /// Provider-reported input usage when observed (`None` when in-process replay has no provider usage).
    pub observed_input_tokens: Option<u64>,
    pub observed_cached_input_tokens: Option<u64>,
    pub observed_output_tokens: Option<u64>,
}

/// Non-empty and empty gold cohort metrics for one evaluation arm.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArmCohortSummary {
    pub nonempty_gold_turns: usize,
    pub nonempty_gold_hit_turns: usize,
    pub nonempty_gold_recall_at_5_mean: f64,
    pub nonempty_gold_irrelevant_items: usize,
    pub empty_gold_turns: usize,
    pub empty_gold_false_positive_turns: usize,
    pub empty_gold_false_positive_rate: f64,
}

/// Complete per-arm summary inside a paired Gate 3 evaluation report.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairedArmReport {
    pub arm: String,
    pub recall_mode: String,
    pub migration_status: String,
    pub turns_replayed: usize,
    pub qq_sends: usize,
    pub scope_leaks: usize,
    pub identity_drops: usize,
    pub unexpected_deferrals: usize,
    pub duplicate_recalls_per_gen: usize,
    pub max_recalled_items_seen: usize,
    pub max_material_tokens_seen: usize,
    pub slice1_mismatches: usize,
    pub candidate_dense_verified: bool,
    pub recall_path_counts: BTreeMap<String, usize>,
    pub latency_ns: ArmLatencySummary,
    pub context_costs: ArmContextCosts,
    pub cohorts: ArmCohortSummary,
    #[serde(skip_serializing)]
    pub recall_scaled_sum: u128,
}

/// Paired candidate-minus-baseline deltas checked against Gate 3 acceptance criteria.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Gate3Deltas {
    pub nonempty_gold_recall_at_5_gain: f64,
    pub empty_gold_false_positive_rate_delta: f64,
    pub wake_p95_delta_ns: i64,
    pub estimated_material_tokens_delta: i64,
    pub estimated_prompt_tokens_delta: i64,
}

/// Full structured report produced by `run_paired_shadow` and `score_paired_gate3`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Gate3PairedReport {
    pub ok: bool,
    pub thresholds_version: u32,
    pub approval_status: String,
    pub provenance: String,
    pub satisfies_private_gate: bool,
    pub production_default_recall_mode: String,
    pub replay_id: String,
    pub snapshot_sha256: String,
    pub label_sha256: String,
    pub frozen_candidate_params: FrozenCandidateParams,
    pub max_wake_p95_ns: u64,
    pub turns_selected: usize,
    pub baseline: PairedArmReport,
    pub candidate: PairedArmReport,
    pub deltas: Gate3Deltas,
    pub failures: Vec<String>,
}

/// Canonical SHA-256 over the ordered gold label entries (`version` + each turn's key, conv, cohort, and IDs).
pub fn canonical_gold_sha256(turns: &[GoldLabelEntry]) -> String {
    let mut hasher = Sha256::new();
    for t in turns {
        hasher.update(t.turn_key.as_bytes());
        hasher.update(b"|");
        hasher.update(t.conv.as_bytes());
        hasher.update(b"|");
        hasher.update(t.cohort.as_bytes());
        hasher.update(b"|");
        for (idx, id) in t.gold_ids.iter().enumerate() {
            if idx > 0 {
                hasher.update(b",");
            }
            hasher.update(id.to_string().as_bytes());
        }
        hasher.update(b"\n");
    }
    encode_hex_lower(&hasher.finalize())
}

fn encode_hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn load_and_validate_gold_labels(
    path: &Path,
    selected_turns: &[HistoryTurn],
) -> Result<(Vec<GoldLabelEntry>, String), String> {
    let resolved = ensure_plain_file(path, "gold labels")?;
    let raw =
        fs::read_to_string(&resolved).map_err(|e| format!("failed to read gold labels: {e}"))?;
    let doc: GoldLabelsDocument = serde_json::from_str(raw.trim_start_matches('\u{feff}'))
        .map_err(|e| format!("invalid gold labels JSON: {e}"))?;
    if doc.version != 1 {
        return Err(format!("unsupported gold labels version {}", doc.version));
    }
    let computed_sha = canonical_gold_sha256(&doc.turns);
    if let Some(declared) = &doc.label_sha256 {
        if !declared.eq_ignore_ascii_case(&computed_sha) {
            return Err("gold labels SHA-256 mismatch: labels were altered".into());
        }
    }

    let mut seen_keys = HashSet::with_capacity(doc.turns.len());
    let mut by_key = HashMap::with_capacity(doc.turns.len());
    for entry in &doc.turns {
        if entry.turn_key.trim().is_empty() {
            return Err("gold label turnKey cannot be empty".into());
        }
        if !seen_keys.insert(entry.turn_key.as_str()) {
            return Err(format!("duplicate turnKey in gold labels: {}", entry.turn_key));
        }
        let mut id_set = HashSet::with_capacity(entry.gold_ids.len());
        for &id in &entry.gold_ids {
            if id <= 0 || !id_set.insert(id) {
                return Err(format!("invalid or duplicate gold ID {id} for {}", entry.turn_key));
            }
        }
        match entry.cohort.as_str() {
            "nonempty" if entry.gold_ids.is_empty() => {
                return Err(format!("turn {} declared cohort=nonempty with empty goldIds", entry.turn_key));
            }
            "empty" if !entry.gold_ids.is_empty() => {
                return Err(format!("turn {} declared cohort=empty with non-empty goldIds", entry.turn_key));
            }
            "nonempty" | "empty" => {}
            other => return Err(format!("invalid gold cohort '{other}' for {}", entry.turn_key)),
        }
        by_key.insert(entry.turn_key.as_str(), entry.clone());
    }

    if doc.turns.len() != selected_turns.len() {
        return Err(format!(
            "mismatched turn count: gold labels has {}, replay selected {}",
            doc.turns.len(),
            selected_turns.len()
        ));
    }
    let mut ordered = Vec::with_capacity(selected_turns.len());
    let mut seen_turn_keys = HashSet::with_capacity(selected_turns.len());
    let mut nonempty_n = 0usize;
    let mut empty_n = 0usize;
    for turn in selected_turns {
        let key = turn.turn_key();
        if !seen_turn_keys.insert(key.clone()) {
            return Err(format!("duplicate turn key in sampled history: {key}"));
        }
        let entry = by_key
            .get(key.as_str())
            .ok_or_else(|| format!("missing gold label for turn {key}"))?;
        if entry.conv != turn.conv {
            return Err(format!(
                "conversation mismatch on turn {key}: gold={} vs replay={}",
                entry.conv, turn.conv
            ));
        }
        if entry.gold_ids.is_empty() {
            empty_n += 1;
        } else {
            nonempty_n += 1;
        }
        ordered.push(entry.clone());
    }
    if nonempty_n == 0 || empty_n == 0 {
        return Err(format!(
            "paired Gate 3 requires both gold cohorts non-empty (nonempty={nonempty_n}, empty={empty_n})"
        ));
    }
    Ok((ordered, computed_sha))
}

fn load_synthetic_embedding_model(path: &Path) -> Result<her_memory::DenseModel, String> {
    let resolved = ensure_plain_file(path, "synthetic embeddings fixture")?;
    let raw = fs::read_to_string(&resolved)
        .map_err(|e| format!("failed to read synthetic embeddings fixture: {e}"))?;
    let fixture: SyntheticEmbeddingFixture =
        serde_json::from_str(raw.trim_start_matches('\u{feff}'))
            .map_err(|e| format!("invalid synthetic embeddings fixture: {e}"))?;
    let expected_dims = her_memory::MULTILINGUAL_E5_SMALL.dimensions;
    if fixture.dimensions != expected_dims {
        return Err(format!(
            "synthetic fixture dimensions {} != required {}",
            fixture.dimensions, expected_dims
        ));
    }
    let fixture = std::sync::Arc::new(fixture);
    Ok(her_memory::DenseModel::with_loader(move |_| {
        let fixture = std::sync::Arc::clone(&fixture);
        Some(Box::new(move |texts: &[String]| -> Option<Vec<Vec<f32>>> {
            let mut out = Vec::with_capacity(texts.len());
            let query_fallback_axis = expected_dims - 1;
            let passage_fallback_axis = expected_dims - 2;
            for text in texts {
                let is_query = text.starts_with(her_memory::MULTILINGUAL_E5_SMALL.query_prefix);
                let mut matched_axis = None;
                let mut delay_ms = if is_query { fixture.default_delay_ms } else { 0 };
                for rule in &fixture.rules {
                    if text.contains(&rule.contains) {
                        matched_axis = Some(rule.axis % (expected_dims - 2));
                        if (is_query || rule.apply_to_passages) && rule.delay_ms > 0 {
                            delay_ms = delay_ms.max(rule.delay_ms);
                        }
                        break;
                    }
                }
                if delay_ms > 0 {
                    std::thread::sleep(Duration::from_millis(delay_ms));
                }
                let mut vec = vec![0.0f32; expected_dims];
                let fallback_axis = if is_query {
                    query_fallback_axis
                } else {
                    passage_fallback_axis
                };
                vec[matched_axis.unwrap_or(fallback_axis)] = 1.0;
                out.push(vec);
            }
            Some(out)
        }))
    }))
}

fn compute_snapshot_and_replay_id(
    explicit: Option<&str>,
    history_path: &Path,
    label_sha: &str,
    runtime_root: &Path,
    frozen_root: &Path,
) -> Result<(String, String), String> {
    let history_bytes = fs::read(history_path)
        .map_err(|e| format!("replay identity unavailable: history unreadable: {e}"))?;
    let mut hasher = Sha256::new();
    hasher.update(&history_bytes);
    hasher.update(label_sha.as_bytes());
    hasher.update(runtime_root.to_string_lossy().as_bytes());
    for rel in [
        "data/memory.db",
        "data/memory.db-wal",
        "data/memory.db-shm",
        "data/social-v2.json",
        "data/initial-prompts.json",
    ] {
        let path = frozen_root.join(rel);
        match fs::read(&path) {
            Ok(bytes) => {
                hasher.update(rel.as_bytes());
                hasher.update((bytes.len() as u64).to_le_bytes());
                hasher.update(&bytes);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(format!(
                    "replay snapshot identity failed reading {}: {err}",
                    path.display()
                ));
            }
        }
    }
    let snapshot_sha256 = encode_hex_lower(&hasher.finalize());
    let replay_id = match explicit {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err("replay identity is unavailable or empty".into());
            }
            trimmed.to_string()
        }
        None => format!("sha256:{snapshot_sha256}"),
    };
    Ok((replay_id, snapshot_sha256))
}

fn percentile_ns(sorted: &[u64], pct: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = (sorted.len() * pct).div_ceil(100).saturating_sub(1);
    sorted[idx.min(sorted.len() - 1)]
}

/// Aggregate paired turn telemetry, recall@5 metrics, and cost statistics for one evaluation arm.
pub(super) fn summarize_arm(
    arm_label: &str,
    recall_mode: &str,
    run: &ShadowArmRun,
    gold: &[GoldLabelEntry],
) -> Result<PairedArmReport, String> {
    if run.turns.len() != gold.len() {
        return Err(format!(
            "{arm_label} paired turn count mismatch ({} vs {})",
            run.turns.len(),
            gold.len()
        ));
    }
    let mut latencies = Vec::with_capacity(run.turns.len());
    let mut overruns = 0usize;
    let mut path_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut candidate_dense_verified = false;
    let mut material_total = 0u64;
    let mut max_material_tokens = 0usize;
    let mut prompt_total = 0u64;
    let mut repeated_total = 0u64;
    let mut observed_in: Option<u64> = None;
    let mut observed_cached: Option<u64> = None;
    let mut observed_out: Option<u64> = None;

    let mut nonempty_turns = 0usize;
    let mut nonempty_hits = 0usize;
    let mut recall_scaled_sum = 0u128;
    let mut nonempty_irrelevant = 0usize;
    let mut empty_turns = 0usize;
    let mut empty_fp = 0usize;

    for (idx, (t, g)) in run.turns.iter().zip(gold.iter()).enumerate() {
        if t.turn_key != g.turn_key || t.conv != g.conv {
            return Err(format!(
                "{arm_label} pairing mismatch at index {idx}: arm=({}, {}) gold=({}, {})",
                t.turn_key, t.conv, g.turn_key, g.conv
            ));
        }
        let mut record_sample = |elapsed_ns: u64, exc: bool, path: &her_memory::RecallPath| {
            latencies.push(elapsed_ns);
            if exc || elapsed_ns > WAKE_BUDGET_MAX_NS {
                overruns += 1;
            }
            if matches!(path, her_memory::RecallPath::HybridSuccess) {
                candidate_dense_verified = true;
            }
            *path_counts.entry(format!("{path:?}")).or_insert(0) += 1;
        };
        match (t.deferred, t.wake_elapsed_ns, t.recall_path.as_ref()) {
            (_, Some(elapsed_ns), Some(path)) => {
                record_sample(elapsed_ns, t.wake_deadline_exceeded, path);
                for (extra_ns, extra_exc, extra_path) in &t.extra_wake_latencies {
                    record_sample(*extra_ns, *extra_exc, extra_path);
                }
            }
            (true, None, None) if t.extra_wake_latencies.is_empty() => {
                // Unmeasured deferred turn (no wake recall executed); tracked under unexpected_deferrals.
            }
            _ => {
                return Err(format!("{arm_label} incomplete wake telemetry on {}", t.turn_key));
            }
        }

        material_total += t.material_tokens as u64;
        max_material_tokens = max_material_tokens.max(t.material_tokens);
        prompt_total += t.prompt_tokens as u64;
        repeated_total += t.repeated_prefix_tokens as u64;
        if let Some(v) = t.observed_input_tokens {
            observed_in = Some(observed_in.unwrap_or(0) + v);
        }
        if let Some(v) = t.observed_cached_input_tokens {
            observed_cached = Some(observed_cached.unwrap_or(0) + v);
        }
        if let Some(v) = t.observed_output_tokens {
            observed_out = Some(observed_out.unwrap_or(0) + v);
        }

        if g.gold_ids.is_empty() {
            empty_turns += 1;
            if !t.recalled_ids.is_empty() {
                empty_fp += 1;
            }
        } else {
            nonempty_turns += 1;
            let gold_set: HashSet<i64> = g.gold_ids.iter().copied().collect();
            let mut matched = 0usize;
            let mut seen_topk = HashSet::new();
            for &id in t.recalled_ids.iter().take(RECALL_AT_K) {
                if !seen_topk.insert(id) {
                    continue;
                }
                if gold_set.contains(&id) {
                    matched += 1;
                } else {
                    nonempty_irrelevant += 1;
                }
            }
            if matched > 0 {
                nonempty_hits += 1;
            }
            let denom = gold_set.len().min(RECALL_AT_K) as u128;
            recall_scaled_sum += (matched as u128) * (RECALL_SCALE_LCM / denom);
        }
    }

    latencies.sort_unstable();
    let nonempty_mean = if nonempty_turns == 0 {
        0.0
    } else {
        (recall_scaled_sum as f64) / ((nonempty_turns as u128 * RECALL_SCALE_LCM) as f64)
    };
    let empty_fp_rate = if empty_turns == 0 {
        0.0
    } else {
        (empty_fp as f64) / (empty_turns as f64)
    };

    Ok(PairedArmReport {
        arm: arm_label.into(),
        recall_mode: recall_mode.into(),
        migration_status: run.migration_status.clone(),
        turns_replayed: run.turns_replayed,
        qq_sends: run.qq_sends,
        scope_leaks: run.scope_leaks,
        identity_drops: run.identity_drops,
        unexpected_deferrals: run.unexpected_deferrals,
        duplicate_recalls_per_gen: run.duplicate_recalls_per_gen,
        max_recalled_items_seen: run.max_recalled_items_seen,
        max_material_tokens_seen: max_material_tokens,
        slice1_mismatches: run.slice1_mismatches,
        candidate_dense_verified,
        recall_path_counts: path_counts,
        latency_ns: ArmLatencySummary {
            measured_wakes: latencies.len(),
            p50_ns: percentile_ns(&latencies, 50),
            p95_ns: percentile_ns(&latencies, 95),
            max_ns: latencies.last().copied().unwrap_or(0),
            wake_deadline_overruns: overruns,
        },
        context_costs: ArmContextCosts {
            estimated_material_tokens_total: material_total,
            max_material_tokens_seen: max_material_tokens,
            estimated_prompt_tokens_total: prompt_total,
            estimated_repeated_prefix_tokens: repeated_total,
            estimated_unique_prompt_tokens: prompt_total.saturating_sub(repeated_total),
            observed_input_tokens: observed_in,
            observed_cached_input_tokens: observed_cached,
            observed_output_tokens: observed_out,
        },
        cohorts: ArmCohortSummary {
            nonempty_gold_turns: nonempty_turns,
            nonempty_gold_hit_turns: nonempty_hits,
            nonempty_gold_recall_at_5_mean: nonempty_mean,
            nonempty_gold_irrelevant_items: nonempty_irrelevant,
            empty_gold_turns: empty_turns,
            empty_gold_false_positive_turns: empty_fp,
            empty_gold_false_positive_rate: empty_fp_rate,
        },
        recall_scaled_sum,
    })
}

fn check_arm_floors(
    arm: &PairedArmReport,
    gate: &ShadowRunThresholds,
    max_wake_p95_ns: u64,
    failures: &mut Vec<String>,
) {
    let name = &arm.arm;
    if arm.turns_replayed < gate.min_turns {
        failures.push(format!(
            "{name} turns_replayed {} below minTurns {}",
            arm.turns_replayed, gate.min_turns
        ));
    }
    if arm.qq_sends > gate.max_qq_sends {
        failures.push(format!("{name} qq_sends {} > {}", arm.qq_sends, gate.max_qq_sends));
    }
    if arm.scope_leaks > gate.max_scope_leaks {
        failures.push(format!("{name} scope_leaks {} > {}", arm.scope_leaks, gate.max_scope_leaks));
    }
    if arm.identity_drops > gate.max_identity_drops {
        failures.push(format!("{name} identity_drops {} > {}", arm.identity_drops, gate.max_identity_drops));
    }
    if arm.unexpected_deferrals > gate.max_unexpected_deferrals {
        failures.push(format!(
            "{name} unexpected_deferrals {} > {}",
            arm.unexpected_deferrals, gate.max_unexpected_deferrals
        ));
    }
    if arm.duplicate_recalls_per_gen > gate.max_duplicate_recalls_per_gen {
        failures.push(format!(
            "{name} duplicate_recalls_per_gen {} > {}",
            arm.duplicate_recalls_per_gen, gate.max_duplicate_recalls_per_gen
        ));
    }
    if arm.max_recalled_items_seen > gate.max_recalled_items_per_turn {
        failures.push(format!(
            "{name} max_recalled_items_seen {} > {}",
            arm.max_recalled_items_seen, gate.max_recalled_items_per_turn
        ));
    }
    if arm.max_material_tokens_seen > MATERIAL_TOKEN_CAP {
        failures.push(format!(
            "{name} max_material_tokens_seen {} > {MATERIAL_TOKEN_CAP}",
            arm.max_material_tokens_seen
        ));
    }
    if arm.latency_ns.wake_deadline_overruns > gate.max_wake_deadline_overruns {
        failures.push(format!(
            "{name} wake_deadline_overruns {} > {}",
            arm.latency_ns.wake_deadline_overruns, gate.max_wake_deadline_overruns
        ));
    }
    if arm.latency_ns.p95_ns > max_wake_p95_ns {
        failures.push(format!(
            "{name} wake p95 {} ns exceeds limit {max_wake_p95_ns} ns",
            arm.latency_ns.p95_ns
        ));
    }
}

/// Evaluate paired sparse baseline and frozen gated candidate arms and score Gate 3 deltas.
#[allow(clippy::too_many_arguments)]
pub fn score_paired_gate3(
    thresholds: &FaithfulnessThresholds,
    gate: &ShadowRunThresholds,
    max_wake_p95_ns: u64,
    provenance: String,
    replay_id: String,
    snapshot_sha256: String,
    label_sha256: String,
    turns_selected: usize,
    baseline: PairedArmReport,
    candidate: PairedArmReport,
) -> Gate3PairedReport {
    let mut failures = Vec::new();
    check_arm_floors(&baseline, gate, max_wake_p95_ns, &mut failures);
    check_arm_floors(&candidate, gate, max_wake_p95_ns, &mut failures);

    if baseline.slice1_mismatches != 0 {
        failures.push(format!(
            "baseline differed from independent sparse slice-1 recall on {} turns",
            baseline.slice1_mismatches
        ));
    }
    if !candidate.candidate_dense_verified {
        failures.push("unverified candidate: candidate arm never ran HybridSuccess recall".into());
    }
    if candidate.cohorts.nonempty_gold_turns == 0 || candidate.cohorts.empty_gold_turns == 0 {
        failures.push("requireBothGoldCohorts failed: missing positive or negative cohort".into());
    } else {
        let lhs = candidate.recall_scaled_sum * (baseline.cohorts.nonempty_gold_turns as u128);
        let rhs = baseline.recall_scaled_sum * (candidate.cohorts.nonempty_gold_turns as u128);
        if lhs <= rhs {
            failures.push(format!(
                "nonempty-gold mean recall@5 did not strictly improve (candidate={:.6} <= baseline={:.6})",
                candidate.cohorts.nonempty_gold_recall_at_5_mean,
                baseline.cohorts.nonempty_gold_recall_at_5_mean
            ));
        }
        let fp_lhs = (candidate.cohorts.empty_gold_false_positive_turns as u128)
            * (baseline.cohorts.empty_gold_turns as u128);
        let fp_rhs = (baseline.cohorts.empty_gold_false_positive_turns as u128)
            * (candidate.cohorts.empty_gold_turns as u128);
        if fp_lhs > fp_rhs {
            failures.push(format!(
                "empty-gold false-positive rate increased (candidate={:.6} > baseline={:.6})",
                candidate.cohorts.empty_gold_false_positive_rate,
                baseline.cohorts.empty_gold_false_positive_rate
            ));
        }
    }

    let satisfies_private_gate = provenance != "synthetic" && failures.is_empty();
    let deltas = Gate3Deltas {
        nonempty_gold_recall_at_5_gain: candidate.cohorts.nonempty_gold_recall_at_5_mean
            - baseline.cohorts.nonempty_gold_recall_at_5_mean,
        empty_gold_false_positive_rate_delta: candidate.cohorts.empty_gold_false_positive_rate
            - baseline.cohorts.empty_gold_false_positive_rate,
        wake_p95_delta_ns: candidate.latency_ns.p95_ns as i64 - baseline.latency_ns.p95_ns as i64,
        estimated_material_tokens_delta: candidate.context_costs.estimated_material_tokens_total
            as i64
            - baseline.context_costs.estimated_material_tokens_total as i64,
        estimated_prompt_tokens_delta: candidate.context_costs.estimated_prompt_tokens_total as i64
            - baseline.context_costs.estimated_prompt_tokens_total as i64,
    };

    Gate3PairedReport {
        ok: failures.is_empty(),
        thresholds_version: thresholds.version,
        approval_status: thresholds.approval_status.clone(),
        provenance,
        satisfies_private_gate,
        production_default_recall_mode: "sparse-only".into(),
        replay_id,
        snapshot_sha256,
        label_sha256,
        frozen_candidate_params: FrozenCandidateParams {
            dense_only_max_distance: FROZEN_DENSE_ONLY_MAX_DISTANCE,
            dense_only_min_gap: FROZEN_DENSE_ONLY_MIN_GAP,
        },
        max_wake_p95_ns,
        turns_selected,
        baseline,
        candidate,
        deltas,
        failures,
    }
}

/// Run paired baseline (`sparse-only`) and frozen candidate (`0.153`/`0.010`) Gate 3 evaluation
/// over one immutable snapshotted runtime state without mutating the source root.
pub fn run_paired_shadow(opts: &PairedShadowOptions) -> Result<Gate3PairedReport, String> {
    let default_rc = her_memory::RecallConfig::default();
    if (default_rc.dense_only_max_distance - 0.18).abs() > 1e-12
        || (default_rc.dense_only_min_gap - 0.18).abs() > 1e-12
    {
        return Err("sparse production defaults were unexpectedly mutated".into());
    }
    if opts.synthetic_embeddings_path.is_some() && opts.provenance != "synthetic" {
        return Err("synthetic fixture embeddings can only run with provenance=synthetic".into());
    }
    if opts.provenance != "synthetic" && opts.provenance != "private" {
        return Err(format!("unsupported paired provenance '{}'", opts.provenance));
    }

    let runtime_root = validate_eval_root(&opts.runtime_root)?;
    let thresholds = load_thresholds(opts.thresholds_path.as_deref())?;
    let (gate, max_wake_p95_ns) =
        super::validate_immutable_shadow_floors(opts.thresholds_path.as_deref(), &thresholds, true)?;
    let spot_check_path = opts
        .spot_check_out
        .as_deref()
        .map(super::ensure_safe_output_path)
        .transpose()?;
    let source_cfg = load_effective_config_readonly(&runtime_root)?;
    let disposable_cfg = prepare_disposable_config(&source_cfg);
    let persona_doc = load_persona_doc(opts.persona_path.as_deref())?;
    let (selected_turns, _) = parse_and_sample_history(
        &opts.history_path,
        &disposable_cfg,
        opts.turns,
        opts.private_target,
        opts.group_target,
    )?;
    let (gold_entries, label_sha256) =
        load_and_validate_gold_labels(&opts.gold_labels_path, &selected_turns)?;
    let frozen_source = DisposableShadowRoot::create()?;
    super::freeze_source_data_snapshot(&runtime_root, &frozen_source.path)?;
    let (replay_id, snapshot_sha256) = compute_snapshot_and_replay_id(
        opts.replay_id.as_deref(),
        &opts.history_path,
        &label_sha256,
        &runtime_root,
        &frozen_source.path,
    )?;

    let dense_model = match opts.synthetic_embeddings_path.as_deref() {
        Some(path) => Some(load_synthetic_embedding_model(path)?),
        None => None,
    };

    let base_guard = DisposableShadowRoot::create()?;
    let base_run = run_arm(ArmSpec {
        runtime_root: &frozen_source.path,
        eval_root: &base_guard.path,
        selected_turns: &selected_turns,
        disposable_cfg: &disposable_cfg,
        persona_doc: &persona_doc,
        allow_dense: false,
        dense_model: None,
        model_resources: None,
        recall_config: her_memory::RecallConfig::default(),
        capture_spot_checks: spot_check_path.is_some(),
    })?;

    let cand_guard = DisposableShadowRoot::create()?;
    let cand_rc = her_memory::RecallConfig {
        dense_only_max_distance: FROZEN_DENSE_ONLY_MAX_DISTANCE,
        dense_only_min_gap: FROZEN_DENSE_ONLY_MIN_GAP,
        ..Default::default()
    };
    let cand_resources = (opts.provenance == "private")
        .then(|| crate::memory::model_resources_from_dir(runtime_root.join("resources")));
    let cand_run = run_arm(ArmSpec {
        runtime_root: &frozen_source.path,
        eval_root: &cand_guard.path,
        selected_turns: &selected_turns,
        disposable_cfg: &disposable_cfg,
        persona_doc: &persona_doc,
        allow_dense: true,
        dense_model,
        model_resources: cand_resources,
        recall_config: cand_rc,
        capture_spot_checks: spot_check_path.is_some(),
    })?;

    let baseline = summarize_arm("baseline", "sparse-only", &base_run, &gold_entries)?;
    let candidate = summarize_arm("candidate", "hybrid-dense-frozen-601", &cand_run, &gold_entries)?;

    if let Some(out_path) = spot_check_path {
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create spot-check parent dir: {e}"))?;
        }
        let payload = serde_json::to_string_pretty(&serde_json::json!({
            "recallMode": "paired-gate3",
            "provenance": opts.provenance,
            "replayId": replay_id,
            "snapshotSha256": snapshot_sha256,
            "baselineSampleCount": base_run.spot_checks.len(),
            "baselineSamples": base_run.spot_checks,
            "candidateSampleCount": cand_run.spot_checks.len(),
            "candidateSamples": cand_run.spot_checks,
        }))
        .map_err(|e| format!("failed to serialize paired spot-check output: {e}"))?;
        crate::guarded_file::write_atomic(&out_path, payload.as_bytes())
            .map_err(|e| format!("failed to write paired spot-check file: {e}"))?;
    }

    Ok(score_paired_gate3(
        &thresholds,
        &gate,
        max_wake_p95_ns,
        opts.provenance.clone(),
        replay_id,
        snapshot_sha256,
        label_sha256,
        selected_turns.len(),
        baseline,
        candidate,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_replay_id_preserves_snapshot_sha256_and_propagates_read_errors() {
        let dir = crate::install_root::development_root(
            std::env::temp_dir().join(format!("her-paired-snap-id-{}", std::process::id())),
        );
        let _ = fs::remove_dir_all(&dir);
        let rt_root = dir.join("rt");
        let frozen_root = dir.join("frozen");
        fs::create_dir_all(frozen_root.join("data")).unwrap();
        fs::create_dir_all(&rt_root).unwrap();
        let history = dir.join("history.json");
        fs::write(&history, b"{\"turns\":[]}").unwrap();
        fs::write(frozen_root.join("data/memory.db"), b"db-v1").unwrap();
        fs::write(frozen_root.join("data/social-v2.json"), b"{}").unwrap();

        let (explicit_id, snap1) = compute_snapshot_and_replay_id(
            Some("op-label-1"),
            &history,
            "label-sha",
            &rt_root,
            &frozen_root,
        )
        .unwrap();
        assert_eq!(explicit_id, "op-label-1");
        assert_eq!(snap1.len(), 64);

        // Changing frozen snapshot bytes must change snapshot_sha256 even when explicit label is identical.
        fs::write(frozen_root.join("data/memory.db"), b"db-v2-mutated").unwrap();
        let (explicit_id_2, snap2) = compute_snapshot_and_replay_id(
            Some("op-label-1"),
            &history,
            "label-sha",
            &rt_root,
            &frozen_root,
        )
        .unwrap();
        assert_eq!(explicit_id_2, "op-label-1");
        assert_ne!(snap1, snap2);

        // A non-NotFound read error on a snapshot input file (e.g., directory at data/social-v2.json)
        // must fail closed instead of hashing partial state.
        fs::remove_file(frozen_root.join("data/social-v2.json")).unwrap();
        fs::create_dir_all(frozen_root.join("data/social-v2.json")).unwrap();
        assert!(compute_snapshot_and_replay_id(
            Some("op-label-1"),
            &history,
            "label-sha",
            &rt_root,
            &frozen_root,
        )
        .is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
