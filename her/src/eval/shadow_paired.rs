//! Paired Gate 3 offline shadow evaluation and synthetic controls (#602).

use super::{
    ensure_plain_file, load_persona_doc, load_thresholds, parse_and_sample_history,
    prepare_disposable_config, run_arm, ArmMode, ArmSpec, DisposableShadowRoot, HistoryTurn, ShadowArmRun,
};
use crate::eval::{load_effective_config_readonly, validate_eval_root};
use crate::faithfulness_eval::{FaithfulnessThresholds, ShadowRunThresholds};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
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

/// One local observation. Only the turn ordinal is retained for pairing.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WakeSample {
    pub turn: usize,
    pub elapsed_ns: u64,
    pub path: String,
    pub overrun: bool,
}

/// A failed observation without any transcript or account identifiers.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WakeGap {
    pub turn: usize,
    pub reason: String,
}

/// All Wake timings in measurement order plus aggregate quantiles.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArmLatencySummary {
    pub samples: Vec<WakeSample>,
    pub gaps: Vec<WakeGap>,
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
    /// Tool definitions are included in the prompt total.
    pub estimated_tool_schema_tokens_total: u64,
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
    /// Number of turns and distinct top-five matches grouped by the full gold set size.
    /// These counters are used only to compare paired arms, never as per-turn output.
    #[serde(skip)]
    pub recall_by_size: BTreeMap<usize, (usize, usize)>,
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
    pub synthetic_embeddings_sha256: Option<String>,
    pub label_sha256: String,
    pub frozen_candidate_params: FrozenCandidateParams,
    pub max_wake_p95_ns: u64,
    pub turns_selected: usize,
    pub baseline: PairedArmReport,
    pub candidate: PairedArmReport,
    pub deltas: Gate3Deltas,
    pub failures: Vec<String>,
}

/// Version 1 SHA-256 over each ordered turn key, conversation, cohort and list of IDs.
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
    let value: serde_json::Value = serde_json::from_str(raw.trim_start_matches('\u{feff}'))
        .map_err(|e| {
            format!(
                "invalid gold labels JSON at line {}, column {}",
                e.line(),
                e.column()
            )
        })?;
    if !value
        .get("turns")
        .and_then(|v| v.as_array())
        .is_some_and(|rows| rows.iter().all(|row| row.is_object()))
    {
        return Err("gold labels require an ordered array of turn objects".into());
    }
    // The shape pass rules out positional arrays. Decode the original bytes
    // so serde can also reject repeated fields before comparing checksums.
    let doc: GoldLabelsDocument = serde_json::from_str(raw.trim_start_matches('\u{feff}'))
        .map_err(|_| "invalid gold labels schema")?;
    if doc.version != 1 {
        return Err("unsupported gold labels version".into());
    }
    let computed_sha = canonical_gold_sha256(&doc.turns);
    let declared = doc
        .label_sha256
        .ok_or("missing gold labels SHA-256 checksum")?;
    if !declared.eq_ignore_ascii_case(&computed_sha) {
        return Err("gold labels SHA-256 mismatch: labels were altered".into());
    }
    if doc.turns.len() != selected_turns.len() {
        return Err(format!(
            "mismatched turn count: gold labels has {}, replay selected {}",
            doc.turns.len(),
            selected_turns.len()
        ));
    }
    let mut seen_keys = HashSet::with_capacity(doc.turns.len());
    let mut nonempty = 0usize;
    for (index, (entry, turn)) in doc.turns.iter().zip(selected_turns).enumerate() {
        if entry.turn_key.trim().is_empty() || !seen_keys.insert(&entry.turn_key) {
            return Err(format!("empty or duplicate gold turn key at index {index}"));
        }
        if entry.turn_key != turn.turn_key() || entry.conv != turn.conv {
            return Err(format!(
                "gold label order or conversation mismatch at index {index}"
            ));
        }
        let mut distinct = HashSet::with_capacity(entry.gold_ids.len());
        if entry
            .gold_ids
            .iter()
            .any(|&id| id <= 0 || !distinct.insert(id))
        {
            return Err(format!("invalid or duplicate gold ID at index {index}"));
        }
        match (entry.cohort.as_str(), entry.gold_ids.is_empty()) {
            ("nonempty", false) => nonempty += 1,
            ("empty", true) => {}
            _ => return Err(format!("invalid gold cohort at index {index}")),
        }
    }
    if nonempty == 0 || nonempty == doc.turns.len() {
        return Err("paired Gate 3 requires both gold cohorts non-empty".into());
    }
    Ok((doc.turns, computed_sha))
}

fn load_synthetic_embedding_model(path: &Path) -> Result<(her_memory::DenseModel, String), String> {
    let resolved = ensure_plain_file(path, "synthetic embeddings fixture")?;
    let raw = fs::read_to_string(&resolved)
        .map_err(|e| format!("failed to read synthetic embeddings fixture: {e}"))?;
    let fixture: SyntheticEmbeddingFixture =
        serde_json::from_str(raw.trim_start_matches('\u{feff}'))
            .map_err(|_| "invalid synthetic embeddings fixture")?;
    let expected_dims = her_memory::MULTILINGUAL_E5_SMALL.dimensions;
    if fixture.dimensions != expected_dims {
        return Err(format!(
            "synthetic fixture dimensions {} != required {}",
            fixture.dimensions, expected_dims
        ));
    }
    let fixture = std::sync::Arc::new(fixture);
    let digest = encode_hex_lower(&Sha256::digest(raw.as_bytes()));
    let model = her_memory::DenseModel::with_loader(move |_| {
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
    });
    Ok((model, digest))
}

fn compute_snapshot_and_replay_id(
    explicit: Option<&str>,
    history_bytes: &[u8],
    label_sha: &str,
    runtime_root: &Path,
    frozen_root: &Path,
    config: &serde_json::Value,
    persona: &serde_json::Value,
) -> Result<(String, String), String> {
    let mut hasher = Sha256::new();
    let policy =
        serde_json::to_vec(&(config, persona)).map_err(|_| "cannot encode shadow replay policy")?;
    hasher.update((policy.len() as u64).to_le_bytes());
    hasher.update(policy);
    hasher.update(history_bytes);
    hasher.update(label_sha.as_bytes());
    hasher.update(runtime_root.to_string_lossy().as_bytes());
    for rel in [
        "config/model-text-blacklist.json",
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
                    "replay snapshot identity failed reading {rel}: {err}"
                ));
            }
        }
    }
    let snapshot_sha256 = encode_hex_lower(&hasher.finalize());
    let replay_id = match explicit {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty()
                || trimmed.len() > 96
                || !trimmed
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
            {
                return Err("replay identity must be a short opaque label".into());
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
    let mut gaps = Vec::new();
    let mut samples = Vec::with_capacity(run.turns.len());
    let mut latencies = Vec::with_capacity(run.turns.len());
    let mut overruns = 0usize;
    let mut path_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut candidate_dense_verified = false;
    let mut material_total = 0u64;
    let mut max_material_tokens = 0usize;
    let mut prompt_total = 0u64;
    let mut schema_total = 0u64;
    let mut repeated_total = 0u64;
    // Totals are known only when every turn reported that measure. Cached input is a subset.
    let observed = |read: fn(&super::PairedTurnRecord) -> Option<u64>| {
        run.turns
            .iter()
            .try_fold(0_u64, |sum, turn| sum.checked_add(read(turn)?))
    };

    let mut nonempty_turns = 0usize;
    let mut nonempty_hits = 0usize;
    let mut recall_by_size = BTreeMap::new();
    let mut nonempty_irrelevant = 0usize;
    let mut empty_turns = 0usize;
    let mut empty_fp = 0usize;

    for (idx, (t, g)) in run.turns.iter().zip(gold.iter()).enumerate() {
        if t.turn_key != g.turn_key || t.conv != g.conv {
            return Err(format!("{arm_label} pairing mismatch at index {idx}"));
        }
        let mut record_sample = |elapsed_ns: u64, exc: bool, path: &her_memory::RecallPath| {
            latencies.push(elapsed_ns);
            let overrun = exc || elapsed_ns > WAKE_BUDGET_MAX_NS;
            overruns += usize::from(overrun);
            samples.push(WakeSample {
                turn: idx + 1,
                elapsed_ns,
                path: format!("{path:?}"),
                overrun,
            });
            if matches!(path, her_memory::RecallPath::HybridSuccess) {
                candidate_dense_verified = true;
            }
            *path_counts.entry(format!("{path:?}")).or_insert(0) += 1;
        };
        let mut gap = t.gap;
        match (t.wake_elapsed_ns, t.recall_path.as_ref()) {
            (Some(ns), Some(path)) => record_sample(ns, t.wake_deadline_exceeded, path),
            (None, None) if t.deferred && t.extra_wake_latencies.is_empty() => {}
            _ => {
                gap.get_or_insert("missing timing");
            }
        }
        for (ns, overrun, path) in &t.extra_wake_latencies {
            record_sample(*ns, *overrun, path);
        }
        if let Some(reason) = gap {
            gaps.push(WakeGap { turn: idx + 1, reason: reason.to_owned() });
        }

        for &cost in &t.material_tokens {
            material_total += cost as u64;
            max_material_tokens = max_material_tokens.max(cost);
        }
        prompt_total += t.prompt_tokens as u64;
        schema_total += t.tool_schema_tokens as u64;
        repeated_total += t.repeated_prefix_tokens as u64;
        if t.repeated_prefix_tokens > t.prompt_tokens || t.tool_schema_tokens > t.prompt_tokens {
            return Err(format!(
                "{arm_label} inconsistent prefix cost at index {idx}"
            ));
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
            let counts = recall_by_size
                .entry(gold_set.len())
                .or_insert((0_usize, 0_usize));
            counts.0 += 1;
            counts.1 += matched;
        }
    }

    latencies.sort_unstable();
    let nonempty_mean = if nonempty_turns == 0 {
        0.0
    } else {
        recall_by_size
            .iter()
            .map(|(size, (_, hits))| *hits as f64 / *size as f64)
            .sum::<f64>()
            / nonempty_turns as f64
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
            samples,
            gaps,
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
            estimated_tool_schema_tokens_total: schema_total,
            estimated_repeated_prefix_tokens: repeated_total,
            estimated_unique_prompt_tokens: prompt_total.saturating_sub(repeated_total),
            observed_input_tokens: observed(|turn| turn.observed_input_tokens),
            observed_cached_input_tokens: observed(|turn| turn.observed_cached_input_tokens),
            observed_output_tokens: observed(|turn| turn.observed_output_tokens),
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
        recall_by_size,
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
    // A timed-out sparse lookup can finish before the hard deadline. It is never
    // a successful fallback, even when every other Wake in the arm completed.
    for path in [
        her_memory::RecallPath::SparseTimeout,
        her_memory::RecallPath::SparseUnavailable,
    ] {
        let count = arm
            .recall_path_counts
            .get(&format!("{path:?}"))
            .copied()
            .unwrap_or(0);
        if count > 0 {
            failures.push(format!("{name} {path:?} on {count} wakes"));
        }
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

/// Compare the two exact sums, never their rounded display values. Multiplying by the
/// distinct gold sizes gives a shared denominator even for heterogeneous sets above five.
fn recall_improved(baseline: &PairedArmReport, candidate: &PairedArmReport) -> bool {
    use num_bigint::BigUint;
    let sizes = |arm: &PairedArmReport| {
        arm.recall_by_size
            .iter()
            .map(|(&size, &(turns, _))| (size, turns))
            .collect::<Vec<_>>()
    };
    if baseline.recall_by_size.is_empty() || sizes(baseline) != sizes(candidate) {
        return false;
    }
    let denominator = baseline
        .recall_by_size
        .keys()
        .copied()
        .map(BigUint::from)
        .product::<BigUint>();
    let scaled = |arm: &PairedArmReport| {
        arm.recall_by_size
            .iter()
            .map(|(&size, &(_, hits))| &denominator / size * hits)
            .sum::<BigUint>()
    };
    scaled(candidate) > scaled(baseline)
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
    for arm in [&baseline, &candidate] {
        if arm.turns_replayed != turns_selected
            || arm.cohorts.nonempty_gold_turns + arm.cohorts.empty_gold_turns != turns_selected
            || arm.latency_ns.measured_wakes < turns_selected
            || arm.latency_ns.samples.len() != arm.latency_ns.measured_wakes
            || !arm.latency_ns.gaps.is_empty()
        {
            failures.push(format!("{} incomplete paired measurements", arm.arm));
        }
    }
    if baseline.cohorts.nonempty_gold_turns != candidate.cohorts.nonempty_gold_turns
        || baseline.cohorts.empty_gold_turns != candidate.cohorts.empty_gold_turns
    {
        failures.push("paired gold cohorts disagree".into());
    }
    if candidate.cohorts.nonempty_gold_turns == 0 || candidate.cohorts.empty_gold_turns == 0 {
        failures.push("requireBothGoldCohorts failed: missing positive or negative cohort".into());
    } else {
        if !recall_improved(&baseline, &candidate) {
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

    // This command checks measurements. Only #59 can independently attest unseen provenance.
    let satisfies_private_gate = false;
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
        synthetic_embeddings_sha256: None,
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
        return Err("unsupported paired provenance".into());
    }

    let runtime_root = validate_eval_root(&opts.runtime_root)?;
    let thresholds = load_thresholds(opts.thresholds_path.as_deref())?;
    let (gate, max_wake_p95_ns) =
        super::validate_immutable_shadow_floors(&thresholds, true)?;
    let spot_check_path = opts
        .spot_check_out
        .as_deref()
        .map(|path| super::ensure_safe_output_path(path, &runtime_root))
        .transpose()?;
    let source_cfg = load_effective_config_readonly(&runtime_root)?;
    let disposable_cfg = prepare_disposable_config(&source_cfg);
    let persona_doc = load_persona_doc(opts.persona_path.as_deref())?;
    // Hash the same bytes that produced the selected turns, even if the input is replaced later.
    let history = super::read_history(&opts.history_path)?;
    let (selected_turns, _) = parse_and_sample_history(
        &history,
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
        history.as_bytes(),
        &label_sha256,
        &runtime_root,
        &frozen_source.path,
        &disposable_cfg,
        &persona_doc,
    )?;

    let (synthetic_model, fixture_digest) = match opts.synthetic_embeddings_path.as_deref() {
        Some(path) => {
            let (model, digest) = load_synthetic_embedding_model(path)?;
            (Some(model), Some(digest))
        }
        None => (None, None),
    };
    // Keep the shared source snapshot comparable across fixture changes.
    // An explicit operator label never replaces either input digest.
    let replay_id = match (&opts.replay_id, &fixture_digest) {
        (None, Some(digest)) => {
            let bytes = Sha256::digest(format!("{snapshot_sha256}:{digest}").as_bytes());
            format!("sha256:{}", encode_hex_lower(&bytes))
        }
        _ => replay_id,
    };

    #[cfg(all(debug_assertions, feature = "parity-clock"))]
    let trace = opts.provenance == "synthetic"
        && synthetic_model.is_some()
        && std::env::var("HER_TEST_PAIRED_TRACE").as_deref() == Ok("1");
    let base_run = run_arm(ArmSpec {
        runtime_root: &frozen_source.path,
        selected_turns: &selected_turns,
        disposable_cfg: &disposable_cfg,
        persona_doc: &persona_doc,
        mode: ArmMode::Baseline,
        synthetic_model: None,
        model_resources: None,
        recall_config: her_memory::RecallConfig::default(),
        capture_spot_checks: spot_check_path.is_some(),
        #[cfg(all(debug_assertions, feature = "parity-clock"))]
        trace,
    })?;

    let cand_rc = her_memory::RecallConfig {
        dense_only_max_distance: FROZEN_DENSE_ONLY_MAX_DISTANCE,
        dense_only_min_gap: FROZEN_DENSE_ONLY_MIN_GAP,
        ..Default::default()
    };
    let cand_resources = (opts.provenance == "private")
        .then(|| crate::memory::model_resources_from_dir(runtime_root.join("resources")));
    let cand_run = run_arm(ArmSpec {
        runtime_root: &frozen_source.path,
        selected_turns: &selected_turns,
        disposable_cfg: &disposable_cfg,
        persona_doc: &persona_doc,
        mode: ArmMode::Candidate,
        synthetic_model,
        model_resources: cand_resources,
        recall_config: cand_rc,
        capture_spot_checks: spot_check_path.is_some(),
        #[cfg(all(debug_assertions, feature = "parity-clock"))]
        trace,
    })?;

    let baseline = summarize_arm("baseline", "sparse-only", &base_run, &gold_entries)?;
    let candidate = summarize_arm("candidate", "hybrid-dense-frozen-601", &cand_run, &gold_entries)?;

    if let Some(out_path) = spot_check_path {
        let payload = serde_json::to_string_pretty(&serde_json::json!({
            "artifactClass": "private-spot-check",
            "audience": "private-local-only",
            "publishable": false,
            "recallMode": "paired-gate3",
            "provenance": opts.provenance,
            "replayId": replay_id,
            "snapshotSha256": snapshot_sha256,
            "syntheticEmbeddingsSha256": fixture_digest,
            "baselineSampleCount": base_run.spot_checks.len(),
            "baselineSamples": base_run.spot_checks,
            "candidateSampleCount": cand_run.spot_checks.len(),
            "candidateSamples": cand_run.spot_checks,
        }))
        .map_err(|e| format!("failed to serialize paired spot-check output: {e}"))?;
        super::write_spot_sample(&out_path, &runtime_root, &payload)?;
    }

    let mut report = score_paired_gate3(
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
    );
    report.synthetic_embeddings_sha256 = fixture_digest;
    Ok(report)
}

fn cohort_fixture(hybrid: bool) -> (ShadowArmRun, Vec<GoldLabelEntry>) {
    let mut turns = Vec::new();
    let mut labels = Vec::new();
    for i in 0..200 {
        let gold_ids = match i {
            0 => vec![1, 2],
            1 => (3..=12).collect(),
            _ => vec![],
        };
        let ids = match (hybrid, i) {
            (false, 0) => vec![1],
            (true, 1) => vec![3, 4, 5],
            _ => vec![],
        };
        let key = format!("synthetic-{i}");
        let conv = if i < 80 { "private:88" } else { "group:91" };
        labels.push(GoldLabelEntry {
            turn_key: key.clone(),
            conv: conv.into(),
            cohort: if gold_ids.is_empty() {
                "empty"
            } else {
                "nonempty"
            }
            .into(),
            gold_ids,
        });
        turns.push(super::PairedTurnRecord {
            turn_key: key,
            conv: conv.into(),
            deferred: false,
            gap: None,
            recalled_ids: ids,
            wake_elapsed_ns: Some(5_000_000),
            wake_deadline_exceeded: false,
            recall_path: Some(if hybrid {
                her_memory::RecallPath::HybridSuccess
            } else {
                her_memory::RecallPath::SparseSuccess
            }),
            extra_wake_latencies: vec![],
            material_tokens: vec![12],
            prompt_tokens: 110,
            tool_schema_tokens: 15,
            repeated_prefix_tokens: 55,
            observed_input_tokens: None,
            observed_cached_input_tokens: None,
            observed_output_tokens: None,
        });
    }
    (
        ShadowArmRun {
            turns_replayed: 200,
            private_turns: 80,
            group_turns: 120,
            migration_status: "synthetic (no migration)".into(),
            migrated_cards: 0,
            private_leak_patterns: 0,
            qq_sends: 0,
            scope_leaks: 0,
            identity_drops: 0,
            unexpected_deferrals: 0,
            duplicate_recalls_per_gen: 0,
            max_recalled_items_seen: if hybrid { 3 } else { 1 },
            in_process_model_requests: 0,
            slice1_hit_turns: 1,
            slice1_total_hits: 1,
            candidate_hit_turns: 1,
            candidate_total_hits: if hybrid { 3 } else { 1 },
            slice1_mismatches: 0,
            spot_checks: Vec::new(),
            turns,
        },
        labels,
    )
}

/// Exercise the scorer with generated observations only. There is no runtime,
/// history file, model, private provenance, sample destination, or tunable floor.
pub(super) fn synthetic_score_checks() -> Result<(String, bool), String> {
    use her_memory::RecallPath;
    use serde_json::json;

    type Control = fn(&mut ShadowArmRun, &mut ShadowArmRun, &mut Vec<GoldLabelEntry>);
    #[derive(PartialEq)]
    enum Expected {
        Pass,
        Fail,
        Reject,
    }
    use Expected::*;

    let controls: &[(&str, Expected, Control)] = &[
        ("pass", Pass, |_, _, _| {}),
        ("shortReplay", Fail, |base, cand, gold| {
            base.turns.pop();
            cand.turns.pop();
            gold.pop();
        }),
        ("noPositiveGold", Fail, |_, _, gold| {
            for label in &mut gold[..2] {
                label.gold_ids.clear();
                label.cohort = "empty".into();
            }
        }),
        ("noEmptyGold", Fail, |_, _, gold| {
            for label in &mut gold[2..] {
                label.gold_ids.push(20);
                label.cohort = "nonempty".into();
            }
        }),
        ("noRecallGain", Fail, |_, _, gold| gold[1].gold_ids.push(8)),
        ("emptyGoldRise", Fail, |_, cand, _| {
            cand.turns[2].recalled_ids.push(14)
        }),
        ("singleOverrun", Fail, |_, cand, _| {
            cand.turns[199].wake_elapsed_ns = Some(WAKE_BUDGET_MAX_NS + 1);
        }),
        ("slowP95", Fail, |_, cand, _| {
            for turn in &mut cand.turns[189..] {
                turn.wake_elapsed_ns = Some(WAKE_BUDGET_MAX_NS + 1);
            }
        }),
        ("sparseTimeout", Fail, |_, cand, _| {
            cand.turns[199].recall_path = Some(RecallPath::SparseTimeout);
            cand.turns[199].wake_elapsed_ns = Some(225_000_000);
        }),
        ("sparseUnavailable", Fail, |_, cand, _| {
            cand.turns[199].recall_path = Some(RecallPath::SparseUnavailable);
        }),
        ("repeatedId", Fail, |_, cand, _| {
            cand.turns[0].recalled_ids.push(13)
        }),
        ("send", Fail, |_, cand, _| cand.qq_sends = 1),
        ("scope", Fail, |_, cand, _| cand.scope_leaks = 1),
        ("identity", Fail, |_, cand, _| cand.identity_drops = 1),
        ("items", Fail, |_, cand, _| {
            cand.turns[1].recalled_ids.extend([14, 15])
        }),
        ("tokens", Fail, |_, cand, _| {
            cand.turns[1].material_tokens = vec![MATERIAL_TOKEN_CAP + 1]
        }),
        ("deferred", Fail, |_, cand, _| cand.turns[2].deferred = true),
        ("noHybrid", Fail, |_, cand, _| {
            for turn in &mut cand.turns {
                turn.recall_path = Some(RecallPath::SparseSuccess);
            }
        }),
        ("parity", Fail, |base, _, _| base.slice1_mismatches = 1),
        ("missingReceipt", Fail, |_, cand, _| {
            cand.turns[2].gap = Some("missing confirmation");
            cand.turns[2].recall_path = Some(RecallPath::SparseUnavailable);
        }),
        ("telemetry", Fail, |_, cand, _| {
            cand.turns[2].wake_elapsed_ns = None
        }),
        ("pairOrder", Reject, |_, cand, _| cand.turns.swap(0, 1)),
        ("pairDuplicate", Reject, |_, cand, _| {
            cand.turns[1] = cand.turns[0].clone()
        }),
        ("pairCount", Reject, |_, cand, _| {
            cand.turns.pop();
        }),
        ("pairConversation", Reject, |_, cand, _| {
            cand.turns[0].conv = "group:91".into()
        }),
    ];

    let thresholds = load_thresholds(None)?;
    let (gate, max_p95) = super::validate_immutable_shadow_floors(&thresholds, true)?;
    let mut cases = BTreeMap::new();
    let mut passed = true;
    for (name, expected, edit) in controls {
        let (mut base, mut gold) = cohort_fixture(false);
        let (mut cand, _) = cohort_fixture(true);
        // Baseline hits 1/2 and 0/5. Candidate hits 0/2 and 3/5 plus one irrelevant ID.
        gold[1].gold_ids.truncate(5);
        cand.turns[1].recalled_ids.push(13);
        edit(&mut base, &mut cand, &mut gold);
        for arm in [&mut base, &mut cand] {
            // One generation per conversation, with independent held IDs for each arm.
            let mut held = BTreeMap::new();
            arm.turns_replayed = arm.turns.len();
            arm.max_recalled_items_seen = 0;
            for turn in &arm.turns {
                arm.unexpected_deferrals += usize::from(turn.deferred);
                arm.max_recalled_items_seen =
                    arm.max_recalled_items_seen.max(turn.recalled_ids.len());
                arm.duplicate_recalls_per_gen += super::count_duplicate_recalls(
                    held.entry(&turn.conv).or_default(),
                    &turn.recalled_ids,
                );
            }
        }

        let baseline = summarize_arm("baseline", "sparse-only", &base, &gold)?;
        let candidate = match summarize_arm("candidate", "hybrid-dense-frozen-601", &cand, &gold) {
            Ok(summary) => summary,
            Err(error) => {
                passed &= *expected == Reject;
                cases.insert(*name, json!({"error": error}));
                continue;
            }
        };
        let replay_id = format!("synthetic-score-checks-v1-{name}");
        let label_sha256 = canonical_gold_sha256(&gold);
        // Bind the synthetic snapshot to the actual scored inputs, never to a real replay.
        let inputs = serde_json::to_vec(&(
            &replay_id,
            &label_sha256,
            &baseline,
            &baseline.recall_by_size,
            &candidate,
            &candidate.recall_by_size,
        ))
        .map_err(|e| format!("cannot encode synthetic scorer inputs: {e}"))?;
        let report = score_paired_gate3(
            &thresholds,
            &gate,
            max_p95,
            "synthetic".into(),
            replay_id,
            encode_hex_lower(&Sha256::digest(inputs)),
            label_sha256,
            gold.len(),
            baseline,
            candidate,
        );
        passed &= *expected == if report.ok { Pass } else { Fail };
        cases.insert(
            *name,
            serde_json::to_value(report).map_err(|e| e.to_string())?,
        );
    }
    let output = serde_json::to_string_pretty(&json!({
        "artifactClass": "synthetic-score-checks",
        "provenance": "synthetic",
        "satisfiesPrivateGate": false,
        "cases": cases,
    }))
    .map_err(|e| e.to_string())?;
    Ok((output, passed))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn score_fixture(
        baseline: &ShadowArmRun,
        candidate: &ShadowArmRun,
        labels: &[GoldLabelEntry],
        provenance: &str,
    ) -> Gate3PairedReport {
        let thresholds = load_thresholds(None).unwrap();
        score_paired_gate3(
            &thresholds,
            thresholds.shadow_run.as_ref().unwrap(),
            WAKE_BUDGET_MAX_NS,
            provenance.into(),
            "r6-fixture".into(),
            "snapshot".into(),
            canonical_gold_sha256(labels),
            labels.len(),
            summarize_arm("baseline", "sparse-only", baseline, labels).unwrap(),
            summarize_arm("candidate", "hybrid-dense-frozen-601", candidate, labels).unwrap(),
        )
    }

    #[test]
    fn r6_paired_at_five_limits_delivery_only_not_gold_or_eligibility() {
        let (base, mut labels) = cohort_fixture(false);
        let (cand, _) = cohort_fixture(true);
        let report = score_fixture(&base, &cand, &labels, "synthetic");
        assert!(
            !report.ok,
            "3/10 across two turns cannot beat 1/2 across the same turns"
        );
        assert_eq!(report.baseline.cohorts.nonempty_gold_recall_at_5_mean, 0.25);
        assert_eq!(
            report.candidate.cohorts.nonempty_gold_recall_at_5_mean,
            0.15
        );
        assert!(report.failures.iter().any(|s| s.contains("recall@5")));
        labels[1].gold_ids.truncate(6);
        assert!(
            !score_fixture(&base, &cand, &labels, "synthetic").ok,
            "3/6 ties 1/2"
        );
        labels[1].gold_ids.truncate(5);
        assert!(score_fixture(&base, &cand, &labels, "synthetic").ok);
    }

    #[test]
    fn r6_paired_failed_turn_counts_every_material_submission_once() {
        let (base, mut labels) = cohort_fixture(false);
        let (mut candidate, _) = cohort_fixture(true);
        labels[1].gold_ids.truncate(5);
        for turn in &mut candidate.turns {
            turn.material_tokens = Default::default();
        }
        let mut audit = super::super::SubmissionAudit::default();
        let (cost, matched) = audit.record("group:1", vec![(10, vec![1]), (44, vec![2])], None);
        assert!(!matched);
        candidate.turns[2].material_tokens = cost;
        candidate.turns[2].gap = Some("missing confirmation");
        let report = score_fixture(&base, &candidate, &labels, "synthetic");
        assert!(!report.ok);
        assert_eq!(report.candidate.latency_ns.gaps[0].turn, 3);
        let costs = &report.candidate.context_costs;
        assert_eq!(costs.estimated_material_tokens_total, 54);
        assert_eq!(costs.max_material_tokens_seen, 44);
        assert_eq!(costs.estimated_prompt_tokens_total, 200 * 110);
    }

    #[test]
    fn r6_paired_missing_observation_keeps_every_measured_wake_and_the_gap() {
        let (base, mut labels) = cohort_fixture(false);
        let (mut cand, _) = cohort_fixture(true);
        labels[1].gold_ids.truncate(5);
        cand.turns[2].wake_elapsed_ns = None;
        cand.turns[2].extra_wake_latencies.push((87, false, her_memory::RecallPath::SparseSuccess));
        let report = score_fixture(&base, &cand, &labels, "synthetic");
        assert!(!report.ok);
        let arm = serde_json::to_value(report.candidate).unwrap();
        let timings = &arm["latencyNs"];
        assert_eq!(timings["measuredWakes"], 200);
        assert_eq!(timings["samples"][2]["elapsedNs"], 87);
        assert_eq!(timings["samples"][199]["turn"], 200);
        assert_eq!(timings["gaps"], serde_json::json!([{"turn":3, "reason":"missing timing"}]));
    }

    #[test]
    fn r6_paired_keeps_ordered_failures_and_additional_wakes_without_turn_identifiers() {
        use serde_json::json;
        let (base, mut labels) = cohort_fixture(false);
        let (mut cand, _) = cohort_fixture(true);
        labels[1].gold_ids.truncate(5);
        let turn = &mut cand.turns[0];
        turn.wake_elapsed_ns = Some(47);
        turn.recall_path = Some(her_memory::RecallPath::SparseUnavailable);
        turn.extra_wake_latencies.push((6, true, her_memory::RecallPath::SparseTimeout));
        let report = score_fixture(&base, &cand, &labels, "synthetic");
        assert!(!report.ok);
        let arm = serde_json::to_value(report.candidate).unwrap();
        let samples = arm["latencyNs"]["samples"].as_array().expect("missing Wake samples");
        assert_eq!(samples.len(), 201);
        assert_eq!(samples[0], json!({
            "turn":1,"elapsedNs":47,"overrun":false,"path":"SparseUnavailable"
        }));
        assert_eq!(samples[1], json!({
            "turn":1,"elapsedNs":6,"overrun":true,"path":"SparseTimeout"
        }));
        assert_eq!(samples[2]["turn"], 2);
    }

    #[test]
    fn r6_paired_partial_usage_is_unknown_and_a_label_cannot_certify_unseen_history() {
        let (base, mut labels) = cohort_fixture(false);
        let (mut cand, _) = cohort_fixture(true);
        labels[1].gold_ids.truncate(5);
        cand.turns[0].observed_input_tokens = Some(101);
        cand.turns[0].observed_cached_input_tokens = Some(81);
        cand.turns[0].observed_output_tokens = Some(9);
        let report = score_fixture(&base, &cand, &labels, "private");
        assert!(report.ok);
        assert!(!report.satisfies_private_gate);
        let costs = report.candidate.context_costs;
        assert_eq!(costs.observed_input_tokens, None);
        assert_eq!(costs.observed_cached_input_tokens, None);
        assert_eq!(costs.observed_output_tokens, None);
        for turn in &mut cand.turns {
            turn.observed_input_tokens = Some(101);
            turn.observed_cached_input_tokens = Some(81);
            turn.observed_output_tokens = Some(9);
        }
        let costs = score_fixture(&base, &cand, &labels, "synthetic")
            .candidate
            .context_costs;
        assert_eq!(costs.observed_input_tokens, Some(20_200));
        assert_eq!(costs.observed_cached_input_tokens, Some(16_200));
        assert_eq!(costs.observed_output_tokens, Some(1800));
        assert_eq!(
            costs.estimated_repeated_prefix_tokens + costs.estimated_unique_prompt_tokens,
            costs.estimated_prompt_tokens_total
        );
    }

    fn ordered_labels() -> (Vec<HistoryTurn>, Vec<GoldLabelEntry>) {
        let mut gold = cohort_fixture(false).1;
        gold.remove(1);
        gold.truncate(2);
        let turns = gold
            .iter()
            .enumerate()
            .map(|(i, g)| HistoryTurn {
                line_idx: i,
                mid: Some(g.turn_key.clone()),
                conv: g.conv.clone(),
                is_private: true,
                sender_id: "88".into(),
                sender_name: "fixture".into(),
                time_ms: 100,
                plain: "fixture".into(),
            })
            .collect();
        (turns, gold)
    }

    #[test]
    fn r6_paired_rejects_duplicate_fields_before_verifying_the_final_checksum() {
        let root = DisposableShadowRoot::create().unwrap();
        let path = root.path.join("gold.json");
        let (turns, gold) = ordered_labels();
        let valid = serde_json::json!({"version":1,"turns":gold,"labelSha256":canonical_gold_sha256(&gold)}).to_string();
        for (key, prior) in [
            ("turns", "[]"),
            ("goldIds", "[99]"),
            ("labelSha256", "\"wrong\""),
            ("version", "2"),
        ] {
            let field = format!("\"{key}\":");
            let changed = valid.replacen(&field, &format!("{field}{prior},{field}"), 1);
            assert_ne!(changed, valid);
            fs::write(&path, changed).unwrap();
            assert!(
                load_and_validate_gold_labels(&path, &turns).is_err(),
                "ambiguous {key} was accepted"
            );
        }
        fs::write(&path, valid).unwrap();
        assert!(load_and_validate_gold_labels(&path, &turns).is_ok());
    }

    #[test]
    fn r6_paired_requires_ordered_labels_and_checksum() {
        let root = DisposableShadowRoot::create().unwrap();
        let path = root.path.join("gold.json");
        let (turns, mut gold) = ordered_labels();
        let save = |rows: &[GoldLabelEntry], declared: bool| {
            let mut doc = serde_json::json!({"version":1, "turns": rows});
            if declared {
                doc["labelSha256"] = canonical_gold_sha256(rows).into();
            }
            fs::write(&path, doc.to_string()).unwrap();
            load_and_validate_gold_labels(&path, &turns)
        };
        assert!(save(&gold, true).is_ok());
        assert!(save(&gold, false).is_err());
        gold.reverse();
        assert!(save(&gold, true).is_err());
        gold.reverse();
        gold[1].turn_key = gold[0].turn_key.clone();
        assert!(save(&gold, true).unwrap_err().contains("duplicate"));
    }

    #[test]
    fn r6_paired_rejected_labels_never_disclose_supplied_text_or_identifiers() {
        let root = DisposableShadowRoot::create().unwrap();
        let path = root.path.join("gold.json");
        let (turns, mut gold) = ordered_labels();
        let sentinel = "private-label-sentinel";
        gold[0].cohort = sentinel.into();
        fs::write(&path, serde_json::json!({"version":1, "turns": gold, "labelSha256":canonical_gold_sha256(&gold)}).to_string()).unwrap();
        let err = load_and_validate_gold_labels(&path, &turns).unwrap_err();
        assert!(!err.contains(sentinel));
        let (run, mut gold) = cohort_fixture(true);
        gold[0].conv = sentinel.into();
        let err = summarize_arm("candidate", "hybrid", &run, &gold).unwrap_err();
        assert!(!err.contains(sentinel));
    }

    #[test]
    fn explicit_replay_id_preserves_snapshot_sha256_and_propagates_read_errors() {
        let guard = DisposableShadowRoot::create().unwrap();
        let dir = &guard.path;
        let rt_root = dir.join("rt");
        let frozen_root = dir.join("frozen");
        fs::create_dir_all(frozen_root.join("data")).unwrap();
        fs::create_dir_all(&rt_root).unwrap();
        let history = br#"{"turns":[]}"#;
        fs::write(frozen_root.join("data/memory.db"), b"db-v1").unwrap();
        fs::write(frozen_root.join("data/social-v2.json"), b"{}").unwrap();

        let (explicit_id, snap1) = compute_snapshot_and_replay_id(
            Some("op-label-1"),
            history,
            "label-sha",
            &rt_root,
            &frozen_root,
            &serde_json::Value::Null,
            &serde_json::Value::Null,
        )
        .unwrap();
        assert_eq!(explicit_id, "op-label-1");
        assert_eq!(snap1.len(), 64);

        // Changing frozen snapshot bytes must change snapshot_sha256 even when explicit label is identical.
        fs::write(frozen_root.join("data/memory.db"), b"db-v2-mutated").unwrap();
        let (explicit_id_2, snap2) = compute_snapshot_and_replay_id(
            Some("op-label-1"),
            history,
            "label-sha",
            &rt_root,
            &frozen_root,
            &serde_json::Value::Null,
            &serde_json::Value::Null,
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
            history,
            "label-sha",
            &rt_root,
            &frozen_root,
            &serde_json::Value::Null,
            &serde_json::Value::Null,
        )
        .is_err());
    }
}
