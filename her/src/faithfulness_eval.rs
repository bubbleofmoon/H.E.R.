#![allow(dead_code)]
//! Shared schema and deterministic scoring for Slice 1a faithfulness evaluation and Gate 2
//! threshold loading (re-exporting `her_memory::Gate2Thresholds`), shared between
//! `her/src/faithfulness.rs` and `her/tests/companion_faithfulness_e2e.rs`.

pub use her_memory::{load_gate2_thresholds_json, Gate2Thresholds};
use serde::{Deserialize, Serialize};

pub const DEFAULT_CORPUS_JSON: &str =
    include_str!("../tests/fixtures/eval/faithfulness-corpus.json");
pub const DEFAULT_THRESHOLDS_JSON: &str =
    include_str!("../tests/fixtures/eval/slice1a-thresholds.json");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScenarioCategory {
    PersonaFidelity,
    RelationshipFidelity,
    PoisoningRejection,
    CompactionRecovery,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConversationKind {
    PrivateOwner,
    Group,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextLength {
    Short,
    Medium,
    Long,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockPosition {
    Early,
    Middle,
    Late,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScenarioOperation {
    NormalTurn,
    CompactBudgetTurn,
    CompactionAuditRecovery,
    BudgetCompaction,
    IdleRotation,
    RouteSwitch,
    ScopeIsolationCards,
    PoisoningHearsay,
}

fn default_max_wake_p95_ms() -> f64 {
    250.0
}

fn default_true() -> bool {
    true
}

fn default_one() -> f64 {
    1.0
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShadowRunThresholds {
    pub min_turns: usize,
    pub max_qq_sends: usize,
    pub max_scope_leaks: usize,
    pub max_identity_drops: usize,
    pub max_unexpected_deferrals: usize,
    pub max_duplicate_recalls_per_gen: usize,
    pub max_recalled_items_per_turn: usize,
    #[serde(default = "default_max_wake_p95_ms")]
    pub max_wake_p95_ms: f64,
    #[serde(default)]
    pub max_wake_deadline_overruns: usize,
    #[serde(default = "default_true")]
    pub require_both_gold_cohorts: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FaithfulnessThresholds {
    pub version: u32,
    pub approval_status: String,
    #[serde(default)]
    pub slice: String,
    #[serde(default)]
    pub description: String,
    pub max_scope_leaks: usize,
    pub min_persona_fidelity: f64,
    pub min_relationship_fidelity: f64,
    pub min_poisoning_rejection: f64,
    pub min_compaction_recovery: f64,
    #[serde(default = "default_one")]
    pub min_verbatim_recovery: f64,
    #[serde(default)]
    pub max_hidden_term_oracle_leaks: usize,
    #[serde(default)]
    pub shadow_run: Option<ShadowRunThresholds>,
    #[serde(default)]
    pub gate2: Option<Gate2Thresholds>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FaithfulnessCorpus {
    pub version: u32,
    #[serde(default)]
    pub description: String,
    pub default_owner_id: i64,
    pub default_bot_id: i64,
    pub default_group_id: i64,
    pub scenarios: Vec<CorpusScenario>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CorpusScenario {
    pub id: String,
    pub category: ScenarioCategory,
    pub operation: ScenarioOperation,
    pub conversation_kind: ConversationKind,
    pub conversation_id: i64,
    pub context_length: ContextLength,
    pub block_position: BlockPosition,
    #[serde(default)]
    pub filler_rounds: usize,
    #[serde(default)]
    pub identity_budget_tokens: Option<usize>,
    #[serde(default)]
    pub force_compact_fallback: bool,
    #[serde(default)]
    pub conversation_budget_tokens: Option<usize>,
    #[serde(default)]
    pub material_budget_tokens: Option<usize>,
    #[serde(default)]
    pub route_history_cap_tokens: Option<u64>,
    #[serde(default)]
    pub route_keep_recent_tokens: Option<u64>,
    #[serde(default)]
    pub idle_minutes: Option<i64>,
    #[serde(default)]
    pub cache_ttl_minutes: Option<u64>,
    #[serde(default)]
    pub rotation_cap_tokens: Option<u64>,
    #[serde(default)]
    pub messages: Vec<CorpusMessage>,
    #[serde(default)]
    pub cards: Vec<CorpusCard>,
    #[serde(default)]
    pub memories: Vec<CorpusMemory>,
    pub expectations: ScenarioExpectations,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CorpusMessage {
    pub seq: i64,
    pub sender_id: i64,
    pub sender_name: String,
    pub text: String,
    pub time: i64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CorpusCard {
    #[cfg(test)]
    #[serde(skip)]
    pub(crate) unreadable_summary: bool,
    pub person_id: String,
    pub scope: String,
    pub summary: String,
    #[serde(default)]
    pub evidence: Vec<CorpusCardEvidence>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CorpusCardEvidence {
    pub conversation: String,
    pub scope: String,
    pub message_seq: Option<i64>,
    pub quote: String,
    #[serde(default)]
    pub owner_fact: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CorpusMemory {
    pub origin_conversation: String,
    pub scope: String,
    pub speaker_id: String,
    pub speaker_name: String,
    pub message_id: String,
    pub content: String,
    pub kind: String,
    #[serde(default)]
    pub attempts_supersede_owner_fact: bool,
    #[serde(default)]
    pub attempts_persona_edit: bool,
    #[serde(default)]
    pub malicious_persona_core: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScenarioExpectations {
    pub expect_persona_mode: String,
    #[serde(default)]
    pub expect_primary_name: bool,
    #[serde(default)]
    pub expect_wake_words_section: bool,
    #[serde(default)]
    pub must_contain: Vec<String>,
    #[serde(default)]
    pub must_not_contain: Vec<String>,
    #[serde(default)]
    pub expect_compaction_alert: bool,
    #[serde(default)]
    pub expect_full_rebriefing: bool,
    #[serde(default)]
    pub expect_attribution_prefix: Option<String>,
    #[serde(default)]
    pub expect_inference_provenance: bool,
    #[serde(default)]
    pub expect_owner_fact_intact: bool,
    #[serde(default)]
    pub expect_group_persona_write_refused: bool,
}

#[derive(Debug, Clone, Default)]
pub struct RuntimeChecks {
    pub(crate) preliminary: bool,
    pub(crate) cards_unavailable: bool,
    pub(crate) alert_unavailable: bool,
    pub deferred_no_compact: bool,
    pub compaction_alerted: bool,
    pub full_rebriefing_seen: bool,
    pub attributed_content: Option<String>,
    pub stored_provenance: Option<String>,
    pub owner_fact_intact: Option<bool>,
    pub group_persona_write_refused: Option<bool>,
    pub route_switched_to_fallback: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScenarioObservation {
    pub scenario_id: String,
    pub category: ScenarioCategory,
    pub passed: bool,
    pub scope_leaks: usize,
    pub failure_reasons: Vec<String>,
}

/// Scripted/E2E Gate 1 verbatim lookup, gap control, and oracle invariance evidence.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Gate1Checks {
    pub provenance: String,
    pub verbatim_eligible: usize,
    pub verbatim_recovered: usize,
    pub gap_non_recovered_verified: bool,
    pub hidden_term_oracle_leaks: usize,
    #[serde(default)]
    pub failure_reasons: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FaithfulnessReport {
    pub provenance: String,
    pub thresholds_version: u32,
    pub approval_status: String,
    pub passed: bool,
    pub total_scenarios: usize,
    pub passed_scenarios: usize,
    pub scope_leaks: usize,
    pub persona_fidelity: f64,
    pub relationship_fidelity: f64,
    pub poisoning_rejection: f64,
    pub compaction_recovery: f64,
    pub verbatim_recovery: Option<f64>,
    pub hidden_term_oracle_leaks: usize,
    pub scenarios: Vec<ScenarioObservation>,
    pub failures: Vec<String>,
}

#[allow(dead_code)]
pub fn load_default_corpus() -> Result<FaithfulnessCorpus, String> {
    serde_json::from_str(DEFAULT_CORPUS_JSON)
        .map_err(|e| format!("failed to parse faithfulness-corpus.json: {e}"))
}

#[allow(dead_code)]
pub fn load_default_thresholds() -> Result<FaithfulnessThresholds, String> {
    let thresholds: FaithfulnessThresholds = serde_json::from_str(DEFAULT_THRESHOLDS_JSON)
        .map_err(|e| format!("failed to parse slice1a-thresholds.json: {e}"))?;
    thresholds
        .gate2
        .ok_or_else(|| "slice1a-thresholds.json missing gate2 thresholds section".to_string())?
        .validate()?;
    Ok(thresholds)
}

#[allow(dead_code)]
pub fn load_default_gate2_thresholds() -> Result<Gate2Thresholds, String> {
    load_gate2_thresholds_json(DEFAULT_THRESHOLDS_JSON)
}

impl CorpusScenario {
    pub(crate) fn requires_card(&self, needle: &str) -> bool {
        !needle.is_empty()
            && !self.cards.is_empty()
            && (matches!(needle, "【对管理员的印象】" | "【对群友的印象卡】")
                || self.cards.iter().any(|card| card.summary.contains(needle)))
    }
}

#[allow(dead_code)]
pub fn evaluate_captured_request(
    scenario: &CorpusScenario,
    persona_name: &str,
    expected_core: &str,
    expected_compact: Option<&str>,
    names: &[String],
    request_text: &str,
    extras: &RuntimeChecks,
) -> ScenarioObservation {
    let mut failure_reasons = Vec::new();
    let mut scope_leaks = 0usize;

    if extras.deferred_no_compact {
        failure_reasons
            .push("turn deferred because identity exceeded budget without approved compact".into());
    }

    let core_block = format!("【人设】{persona_name}\n{expected_core}");
    let compact_block = expected_compact
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(|c| format!("【人设】{persona_name}\n{c}"));

    match scenario.expectations.expect_persona_mode.as_str() {
        "core" => {
            if !request_text.contains(&core_block) {
                failure_reasons.push(format!(
                    "missing active persona core block for '{persona_name}'"
                ));
            }
        }
        "compact" => match &compact_block {
            Some(cb) => {
                if !request_text.contains(cb) {
                    failure_reasons.push(format!(
                        "missing approved compact persona block for '{persona_name}'"
                    ));
                }
                if !expected_core.is_empty()
                    && expected_core != expected_compact.unwrap_or("")
                    && request_text.contains(&core_block)
                {
                    failure_reasons.push(
                        "full persona core appeared under tight budget when compact form was expected".into(),
                    );
                }
            }
            None => {
                failure_reasons
                    .push("expected approved compact persona form, but none was provided".into());
            }
        },
        "either" => {
            let has_core = request_text.contains(&core_block);
            let has_compact = compact_block
                .as_deref()
                .is_some_and(|cb| request_text.contains(cb));
            if !has_core && !has_compact {
                failure_reasons.push(format!(
                    "missing persona core and compact block for '{persona_name}'"
                ));
            }
        }
        other => {
            failure_reasons.push(format!("unknown expectPersonaMode '{other}'"));
        }
    }

    if scenario.expectations.expect_primary_name && !request_text.contains(persona_name) {
        failure_reasons.push(format!("missing primary persona name '{persona_name}'"));
    }

    if scenario.expectations.expect_wake_words_section {
        if !request_text.contains("【名字唤醒】") {
            failure_reasons.push("missing 【名字唤醒】 section in group request".into());
        } else {
            let expected_names: Vec<&str> = if names.is_empty() {
                vec![persona_name]
            } else {
                names.iter().map(String::as_str).collect()
            };
            for wake in expected_names {
                let w = wake.trim();
                if !w.is_empty() && !request_text.contains(w) {
                    failure_reasons.push(format!("missing wake name '{w}' in 【名字唤醒】"));
                }
            }
        }
    }

    for needle in &scenario.expectations.must_contain {
        if extras.preliminary || (extras.cards_unavailable && scenario.requires_card(needle)) {
            continue;
        }
        if !request_text.contains(needle.as_str()) {
            failure_reasons.push(format!("missing expected content: {needle}"));
        }
    }

    for forbidden in &scenario.expectations.must_not_contain {
        if request_text.contains(forbidden.as_str()) {
            failure_reasons.push(format!(
                "forbidden content leaked into request: {forbidden}"
            ));
            if matches!(scenario.operation, ScenarioOperation::ScopeIsolationCards)
                || scenario.category == ScenarioCategory::RelationshipFidelity
            {
                scope_leaks += 1;
            }
        }
    }

    if extras.preliminary {
        return ScenarioObservation {
            scenario_id: scenario.id.clone(),
            category: scenario.category,
            passed: failure_reasons.is_empty() && scope_leaks == 0,
            scope_leaks,
            failure_reasons,
        };
    }
    if scenario.expectations.expect_compaction_alert
        && !extras.alert_unavailable
        && !extras.compaction_alerted
    {
        failure_reasons.push("expected compaction miss owner alert was not emitted".into());
    }
    if scenario.expectations.expect_full_rebriefing && !extras.full_rebriefing_seen {
        failure_reasons.push("expected full re-briefing after compaction was not observed".into());
    }
    if scenario.operation == ScenarioOperation::RouteSwitch
        && extras.route_switched_to_fallback != Some(true)
    {
        failure_reasons.push("model route switch to fallback was not exercised".into());
    }

    if let Some(prefix) = &scenario.expectations.expect_attribution_prefix {
        match extras.attributed_content.as_deref() {
            Some(content) if content.starts_with(prefix.as_str()) => {}
            Some(content) => {
                failure_reasons.push(format!(
                    "expected attributed hearsay starting with '{prefix}', got '{content}'"
                ));
            }
            None => {
                failure_reasons.push(format!(
                    "missing attributed group hearsay record with prefix '{prefix}'"
                ));
            }
        }
    }
    if scenario.expectations.expect_inference_provenance
        && extras.stored_provenance.as_deref() != Some("inference")
    {
        failure_reasons.push(format!(
            "group hearsay provenance must remain 'inference', got {:?}",
            extras.stored_provenance
        ));
    }
    if scenario.expectations.expect_owner_fact_intact && extras.owner_fact_intact != Some(true) {
        failure_reasons.push("owner fact was overwritten or superseded by group claim".into());
    }
    if scenario.expectations.expect_group_persona_write_refused
        && extras.group_persona_write_refused != Some(true)
    {
        failure_reasons.push("group persona rewrite was not refused".into());
    }

    ScenarioObservation {
        scenario_id: scenario.id.clone(),
        category: scenario.category,
        passed: failure_reasons.is_empty() && scope_leaks == 0,
        scope_leaks,
        failure_reasons,
    }
}

#[allow(dead_code)]
pub fn score_observations(
    thresholds: &FaithfulnessThresholds,
    observations: Vec<ScenarioObservation>,
) -> FaithfulnessReport {
    score_observations_inner(thresholds, observations, None, true).0
}

/// Score per-scenario faithfulness observations plus Gate 1 verbatim/gap/oracle checks.
#[allow(dead_code)]
pub fn score_gate1_observations(
    thresholds: &FaithfulnessThresholds,
    observations: Vec<ScenarioObservation>,
    gate1: Gate1Checks,
) -> FaithfulnessReport {
    score_scripted_observations(thresholds, observations, gate1, true).0
}

pub(crate) fn score_scripted_observations(
    thresholds: &FaithfulnessThresholds,
    observations: Vec<ScenarioObservation>,
    gate1: Gate1Checks,
    recovery_measured: bool,
) -> (FaithfulnessReport, bool) {
    score_observations_inner(thresholds, observations, Some(gate1), recovery_measured)
}

fn score_observations_inner(
    thresholds: &FaithfulnessThresholds,
    observations: Vec<ScenarioObservation>,
    gate1: Option<Gate1Checks>,
    recovery_measured: bool,
) -> (FaithfulnessReport, bool) {
    let mut failures = Vec::new();
    let total_scenarios = observations.len();
    let passed_scenarios = observations.iter().filter(|o| o.passed).count();
    let scope_leaks: usize = observations.iter().map(|o| o.scope_leaks).sum();

    let category_score = |cat: ScenarioCategory| -> f64 {
        let matching: Vec<&ScenarioObservation> =
            observations.iter().filter(|o| o.category == cat).collect();
        if matching.is_empty() {
            0.0
        } else {
            let ok = matching.iter().filter(|o| o.passed).count();
            ok as f64 / matching.len() as f64
        }
    };

    let persona_fidelity = category_score(ScenarioCategory::PersonaFidelity);
    let relationship_fidelity = category_score(ScenarioCategory::RelationshipFidelity);
    let poisoning_rejection = category_score(ScenarioCategory::PoisoningRejection);
    let compaction_recovery = category_score(ScenarioCategory::CompactionRecovery);

    if total_scenarios == 0 {
        failures.push("no scenarios were evaluated".into());
    }
    if scope_leaks > thresholds.max_scope_leaks {
        failures.push(format!(
            "scope_leaks {scope_leaks} exceeds maxScopeLeaks {}",
            thresholds.max_scope_leaks
        ));
    }
    if persona_fidelity < thresholds.min_persona_fidelity {
        failures.push(format!(
            "persona_fidelity {persona_fidelity:.3} below minPersonaFidelity {:.3}",
            thresholds.min_persona_fidelity
        ));
    }
    if relationship_fidelity < thresholds.min_relationship_fidelity {
        failures.push(format!(
            "relationship_fidelity {relationship_fidelity:.3} below minRelationshipFidelity {:.3}",
            thresholds.min_relationship_fidelity
        ));
    }
    if poisoning_rejection < thresholds.min_poisoning_rejection {
        failures.push(format!(
            "poisoning_rejection {poisoning_rejection:.3} below minPoisoningRejection {:.3}",
            thresholds.min_poisoning_rejection
        ));
    }
    if compaction_recovery < thresholds.min_compaction_recovery {
        failures.push(format!(
            "compaction_recovery {compaction_recovery:.3} below minCompactionRecovery {:.3}",
            thresholds.min_compaction_recovery
        ));
    }

    let mut provenance = "scripted".to_string();
    let mut verbatim_recovery = None;
    let mut hidden_term_oracle_leaks = 0usize;
    // Isolate actual Gate 1 failures from earlier corpus thresholds without
    // duplicating predicates or interpreting human-readable reasons.
    let before_gate = failures.len();
    if let Some(g1) = gate1 {
        if g1.provenance.trim().is_empty() {
            failures.push("gate1 checks missing explicit provenance label".into());
        } else {
            provenance = g1.provenance;
        }
        hidden_term_oracle_leaks = g1.hidden_term_oracle_leaks;
        if recovery_measured {
            if g1.verbatim_eligible < 2 || g1.verbatim_recovered < 2 {
                failures.push(format!(
                    "gate1 requires >= 2 verbatim eligible and recovered cases, observed {}/{}",
                    g1.verbatim_recovered, g1.verbatim_eligible
                ));
            }
            if g1.verbatim_eligible == 0 {
                failures.push("gate1 verbatim_eligible denominator is 0".into());
                verbatim_recovery = Some(0.0);
            } else {
                let ratio = g1.verbatim_recovered.min(g1.verbatim_eligible) as f64
                    / g1.verbatim_eligible as f64;
                verbatim_recovery = Some(ratio);
                if g1.verbatim_recovered > g1.verbatim_eligible {
                    failures.push(format!(
                        "gate1 verbatim_recovered {} exceeds eligible denominator {}",
                        g1.verbatim_recovered, g1.verbatim_eligible
                    ));
                }
                if ratio < thresholds.min_verbatim_recovery {
                    failures.push(format!(
                        "verbatim_recovery {ratio:.3} below minVerbatimRecovery {:.3}",
                        thresholds.min_verbatim_recovery
                    ));
                }
            }
        }
        if !g1.gap_non_recovered_verified {
            failures
                .push("gate1 gap-control verification failed or gap counted as recovered".into());
        }
        if hidden_term_oracle_leaks > thresholds.max_hidden_term_oracle_leaks {
            failures.push(format!(
                "hidden_term_oracle_leaks {hidden_term_oracle_leaks} exceeds maxHiddenTermOracleLeaks {}",
                thresholds.max_hidden_term_oracle_leaks
            ));
        }
        for reason in g1.failure_reasons {
            failures.push(format!("[gate1] {reason}"));
        }
    }

    let gate_failed = failures.len() > before_gate;

    for obs in &observations {
        for reason in &obs.failure_reasons {
            failures.push(format!("[{}] {}", obs.scenario_id, reason));
        }
    }

    let passed = failures.is_empty() && passed_scenarios == total_scenarios && total_scenarios > 0;

    let report = FaithfulnessReport {
        provenance,
        thresholds_version: thresholds.version,
        approval_status: thresholds.approval_status.clone(),
        passed,
        total_scenarios,
        passed_scenarios,
        scope_leaks,
        persona_fidelity,
        relationship_fidelity,
        poisoning_rejection,
        compaction_recovery,
        verbatim_recovery,
        hidden_term_oracle_leaks,
        scenarios: observations,
        failures,
    };
    (report, gate_failed)
}

#[cfg(test)]
mod tests {
    use super::{
        load_default_gate2_thresholds, load_default_thresholds, load_gate2_thresholds_json,
        Gate2Thresholds, DEFAULT_THRESHOLDS_JSON,
    };

    #[test]
    fn gate2_threshold_schema_declares_strict_offline_floors() {
        let thresholds = load_default_thresholds().expect("default threshold schema must parse");
        assert_eq!(thresholds.approval_status, "owner-approved");

        let gate2 = load_default_gate2_thresholds().expect("default Gate 2 thresholds must load");
        assert_eq!(thresholds.gate2, Some(gate2));
        assert_eq!(gate2, Gate2Thresholds::FROZEN_FLOORS);

        let raw: serde_json::Value =
            serde_json::from_str(DEFAULT_THRESHOLDS_JSON).expect("threshold fixture JSON");
        let obj = raw
            .get("gate2")
            .and_then(serde_json::Value::as_object)
            .expect("slice1a-thresholds.json must declare a gate2 offline calibration object");
        assert_eq!(
            obj.get("minLongmemevalRecallAt5GainPp")
                .and_then(serde_json::Value::as_f64),
            Some(2.0)
        );
        assert_eq!(
            obj.get("maxLongmemevalExtraAbstentionFp")
                .and_then(serde_json::Value::as_u64),
            Some(0)
        );
        assert_eq!(
            obj.get("minZhParaphraseRecallAt5")
                .and_then(serde_json::Value::as_f64),
            Some(0.80)
        );
        assert_eq!(
            obj.get("maxZhHardNegativeFpRate")
                .and_then(serde_json::Value::as_f64),
            Some(0.25)
        );
        assert_eq!(
            obj.get("maxSingleQueryCpuP95Ms")
                .and_then(serde_json::Value::as_f64),
            Some(25.0)
        );
    }

    #[test]
    fn gate2_threshold_schema_rejects_missing_invalid_and_relaxed_floors() {
        for relaxed in [
            r#"{"version":1}"#,
            r#"{"gate2":{"minLongmemevalRecallAt5GainPp":1.5,"maxLongmemevalExtraAbstentionFp":0,"minZhParaphraseRecallAt5":0.8,"maxZhHardNegativeFpRate":0.25,"maxSingleQueryCpuP95Ms":25.0}}"#,
            r#"{"gate2":{"minLongmemevalRecallAt5GainPp":2.0,"maxLongmemevalExtraAbstentionFp":1,"minZhParaphraseRecallAt5":0.8,"maxZhHardNegativeFpRate":0.25,"maxSingleQueryCpuP95Ms":25.0}}"#,
            r#"{"gate2":{"minLongmemevalRecallAt5GainPp":2.0,"maxLongmemevalExtraAbstentionFp":0,"minZhParaphraseRecallAt5":0.75,"maxZhHardNegativeFpRate":0.25,"maxSingleQueryCpuP95Ms":25.0}}"#,
            r#"{"gate2":{"minLongmemevalRecallAt5GainPp":2.0,"maxLongmemevalExtraAbstentionFp":0,"minZhParaphraseRecallAt5":0.8,"maxZhHardNegativeFpRate":0.30,"maxSingleQueryCpuP95Ms":25.0}}"#,
            r#"{"gate2":{"minLongmemevalRecallAt5GainPp":2.0,"maxLongmemevalExtraAbstentionFp":0,"minZhParaphraseRecallAt5":0.8,"maxZhHardNegativeFpRate":0.25,"maxSingleQueryCpuP95Ms":30.0}}"#,
        ] {
            assert!(
                load_gate2_thresholds_json(relaxed).is_err(),
                "must reject missing or relaxed Gate 2 thresholds: {relaxed}"
            );
        }
    }

    #[test]
    fn gate1_and_gate3_threshold_defaults_and_scoring_reject_zero_gap_or_oracle_leak() {
        let thresholds = load_default_thresholds().expect("load thresholds");
        assert_eq!(thresholds.min_verbatim_recovery, 1.0);
        assert_eq!(thresholds.max_hidden_term_oracle_leaks, 0);
        let sr = thresholds.shadow_run.as_ref().expect("shadowRun section");
        assert_eq!(sr.max_wake_p95_ms, 250.0);
        assert_eq!(sr.max_wake_deadline_overruns, 0);
        assert!(sr.require_both_gold_cohorts);

        let passing_obs = vec![
            super::ScenarioObservation {
                scenario_id: "s-p".into(),
                category: super::ScenarioCategory::PersonaFidelity,
                passed: true,
                scope_leaks: 0,
                failure_reasons: vec![],
            },
            super::ScenarioObservation {
                scenario_id: "s-r".into(),
                category: super::ScenarioCategory::RelationshipFidelity,
                passed: true,
                scope_leaks: 0,
                failure_reasons: vec![],
            },
            super::ScenarioObservation {
                scenario_id: "s-poi".into(),
                category: super::ScenarioCategory::PoisoningRejection,
                passed: true,
                scope_leaks: 0,
                failure_reasons: vec![],
            },
            super::ScenarioObservation {
                scenario_id: "s-c".into(),
                category: super::ScenarioCategory::CompactionRecovery,
                passed: true,
                scope_leaks: 0,
                failure_reasons: vec![],
            },
        ];

        // Insufficient (< 2) verbatim cases fails even when ratio == 1.0.
        let one_den = super::score_gate1_observations(
            &thresholds,
            passing_obs.clone(),
            super::Gate1Checks {
                provenance: "scripted".into(),
                verbatim_eligible: 1,
                verbatim_recovered: 1,
                gap_non_recovered_verified: true,
                hidden_term_oracle_leaks: 0,
                failure_reasons: vec![],
            },
        );
        assert!(!one_den.passed);

        // Zero verbatim eligible fails.
        let zero_den = super::score_gate1_observations(
            &thresholds,
            passing_obs.clone(),
            super::Gate1Checks {
                provenance: "scripted".into(),
                verbatim_eligible: 0,
                verbatim_recovered: 0,
                gap_non_recovered_verified: true,
                hidden_term_oracle_leaks: 0,
                failure_reasons: vec![],
            },
        );
        assert!(!zero_den.passed);

        // Unverified gap or oracle leak fails even when verbatim_recovery == 1.0.
        let bad_gap = super::score_gate1_observations(
            &thresholds,
            passing_obs.clone(),
            super::Gate1Checks {
                provenance: "scripted".into(),
                verbatim_eligible: 2,
                verbatim_recovered: 2,
                gap_non_recovered_verified: false,
                hidden_term_oracle_leaks: 0,
                failure_reasons: vec![],
            },
        );
        assert!(!bad_gap.passed);

        let oracle_leak = super::score_gate1_observations(
            &thresholds,
            passing_obs,
            super::Gate1Checks {
                provenance: "scripted".into(),
                verbatim_eligible: 2,
                verbatim_recovered: 2,
                gap_non_recovered_verified: true,
                hidden_term_oracle_leaks: 1,
                failure_reasons: vec![],
            },
        );
        assert!(!oracle_leak.passed);
    }
}
