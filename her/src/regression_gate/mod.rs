//! Unified GUARD / RRSI-inspired Regression gate across `Persona`, Tier-2 `Playbook`,
//! and `Skill` evolution tiers (Track 12 #550, ADR 0013).
//!
//! Organizes the gate behind one `evaluate` seam over a typed `GateCandidate`:
//! - `layer1`: mandatory Layer-1 (`h_max = 0`) & leakage floor (`denied_terms`,
//!   `denied_provider_terms`, secrets, scope-key ban, 7+ digit ban, red-line tamper checks,
//!   and tier-specific structural caps/locks).
//! - `scoring`: paired directional regret, mastered-rule pinning, structural line pruning,
//!   RRSI token-cost regularization, and tier-specific Layer-2 / faithfulness / probe checks.
//! - `narrowing`: single-pass `[iff <condition>]` narrowing for isolated `Persona` Layer-2
//!   regressions.
//!
//! Zero locks are acquired across `.await` or faithfulness checks, and `regression_gate` holds
//! zero imports into `persona_suggestions`, `playbook`, or `hand_skills`.

use crate::runtime::RuntimeContext;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub(crate) mod layer1;
pub(crate) mod narrowing;
pub(crate) mod scoring;

#[cfg(test)]
pub(crate) mod diagnostics;
#[cfg(test)]
mod tests;

pub(crate) use layer1::{is_locked_part, split_evolving_core};
#[cfg_attr(not(test), allow(unused_imports))]
pub(crate) use scoring::{
    parse_checker_json, prune_text_lines, run_persona_checker, score_checklist_pair,
    PersonaCheckerRequest, MODEL_L2_SYSTEM_PROMPT,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ChecklistLayer {
    Layer1Invariant,
    Layer2Semantic,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RegretKind {
    Hurt,
    Gap,
    Gain,
    MasteredPinned,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ChecklistItem {
    pub id: String,
    pub layer: ChecklistLayer,
    pub description: String,
    pub baseline_pass: bool,
    pub candidate_pass: bool,
    pub pinned: bool,
    /// Priority for retries/narrowing: `0` = mastered & pinned, `1` = gain, `2` = static gap,
    /// `3` = Layer-2 hurt, `4` = Layer-1 invariant hurt (highest regret).
    pub priority: u8,
    pub regret_kind: RegretKind,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RegretReport {
    pub layer1_hurt: usize,
    pub delta_hurt: usize,
    pub delta_gap: usize,
    pub delta_gain: usize,
    pub pinned_count: usize,
    pub prioritized_regrets: Vec<ChecklistItem>,
    pub pinned_criteria: Vec<String>,
    pub gained_criteria: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LeakageFinding {
    pub kind: String,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GateSummary {
    pub passed: bool,
    pub deduplicated_rejection: bool,
    pub narrowed: bool,
    pub narrowing_attempts: u8,
    pub narrowed_condition: Option<String>,
    pub layer1_failures: Vec<String>,
    pub delta_hurt: usize,
    pub delta_gap: usize,
    pub delta_gain: usize,
    pub pinned_count: usize,
    pub delta_tokens: isize,
    pub cost_budget_tokens: isize,
    pub cost_ok: bool,
    pub leakage_ok: bool,
    pub leakage_findings: Vec<String>,
    pub pruned_lines: usize,
    pub regret_summary: Vec<String>,
    pub rejection_reason: Option<String>,
    pub faithfulness_passed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_l2_passed: Option<bool>,
}

#[derive(Clone, Debug)]
pub(crate) struct ModelLayer2Verdict {
    pub approved: bool,
    pub reason: String,
}

#[derive(Clone, Debug, Default)]
pub(crate) enum ModelLayer2Check {
    #[default]
    Skip,
    Precomputed(Result<ModelLayer2Verdict, String>),
    #[cfg_attr(not(test), allow(dead_code))]
    EvaluateWhenConfigured,
}

#[derive(Clone, Debug)]
pub(crate) struct GateOutcome {
    pub passed: bool,
    pub final_proposed_text: String,
    pub final_patch: Value,
    pub final_candidate: Value,
    pub summary: GateSummary,
}

pub(crate) struct PersonaCandidate<'a> {
    pub persona_id: &'a str,
    pub conversation: &'a str,
    pub baseline_version: &'a Value,
    pub part: &'a str,
    pub proposed_text: &'a str,
    pub patch: &'a Value,
    pub reason: &'a str,
    pub evidence_snippets: &'a [String],
    pub edit_fingerprint: &'a str,
    pub run_faithfulness_suite: bool,
    pub model_l2: ModelLayer2Check,
    pub redacted_cfg: Option<&'a Value>,
}

pub(crate) struct PlaybookCandidate<'a> {
    pub target: &'a str,
    pub baseline_text: &'a str,
    pub proposed_text: &'a str,
    pub rationale: &'a str,
    pub edit_fingerprint: &'a str,
    pub critic_result: Option<(bool, &'a str)>,
}

pub(crate) struct SkillProbeInput<'a> {
    pub case_id: &'a str,
    pub baseline_passed: bool,
    pub candidate_passed: bool,
    pub gained: bool,
    pub regressed: bool,
    pub observation: &'a str,
}

pub(crate) struct SkillCandidate<'a> {
    pub skill_id: &'a str,
    pub summary: &'a str,
    pub rationale: &'a str,
    pub is_invariant: bool,
    pub skill_md: &'a str,
    pub experience_md: &'a str,
    pub scripts: &'a [(String, String)],
    pub probe_outcomes: &'a [SkillProbeInput<'a>],
    pub pruned_lines: usize,
    pub edit_fingerprint: &'a str,
}

pub(crate) enum GateCandidate<'a> {
    Persona(PersonaCandidate<'a>),
    Tier2Playbook(PlaybookCandidate<'a>),
    Skill(SkillCandidate<'a>),
}

pub(crate) fn gate_summary_json(summary: &GateSummary) -> Value {
    serde_json::to_value(summary).unwrap_or_else(|_| json!({ "passed": summary.passed }))
}

fn minimal_rejected_summary(
    deduplicated_rejection: bool,
    layer1_failures: Vec<String>,
    delta_hurt: usize,
    leakage_findings: Vec<String>,
    regret_summary: Vec<String>,
    rejection_reason: String,
) -> GateSummary {
    let leakage_ok = leakage_findings.is_empty();
    GateSummary {
        passed: false,
        deduplicated_rejection,
        narrowed: false,
        narrowing_attempts: 0,
        narrowed_condition: None,
        layer1_failures,
        delta_hurt,
        delta_gap: 0,
        delta_gain: 0,
        pinned_count: 0,
        delta_tokens: 0,
        cost_budget_tokens: 0,
        cost_ok: true,
        leakage_ok,
        leakage_findings,
        pruned_lines: 0,
        regret_summary,
        rejection_reason: Some(rejection_reason),
        faithfulness_passed: None,
        model_l2_passed: None,
    }
}

pub(crate) fn rejected_patch_summary(err: &str) -> GateSummary {
    minimal_rejected_summary(
        false,
        vec![err.to_string()],
        1,
        Vec::new(),
        vec!["[p4:hurt] l1_patch_validation".to_string()],
        err.to_string(),
    )
}

/// Fast pre-screen of mandatory Layer-1 invariants (`h_max = 0`) and diff-level leakage critic
/// for `Persona` proposals without invoking Layer-2, faithfulness, or model checks.
fn check_layer1_and_leakage(
    context: &RuntimeContext,
    cfg: &Value,
    baseline_version: &Value,
    part: &str,
    proposed_text: &str,
    reason: &str,
    candidate_version: &Value,
) -> (Vec<String>, Vec<LeakageFinding>) {
    let (items, leakage) = layer1::evaluate_persona_layer1(
        context,
        cfg,
        baseline_version,
        part,
        proposed_text,
        reason,
        candidate_version,
    );
    let l1_failures: Vec<String> = items
        .into_iter()
        .filter(|i| !i.candidate_pass)
        .map(|i| format!("{}: {}", i.id, i.description))
        .collect();
    (l1_failures, leakage)
}

/// Pre-screens a `Persona` candidate against Layer-1 invariants (`h_max = 0`) and diff-level
/// leakage before queuing or invoking the independent checker, returning `(reason, GateSummary)`
/// when rejected.
pub(crate) fn prescreen_persona(
    context: &RuntimeContext,
    cfg: &Value,
    baseline_version: &Value,
    part: &str,
    proposed_text: &str,
    patch: &Value,
    reason: &str,
) -> Result<(), Box<(String, GateSummary)>> {
    let pre_candidate = overlay_patch(baseline_version, patch);
    let (l1_failures, leakage_findings) = check_layer1_and_leakage(
        context,
        cfg,
        baseline_version,
        part,
        proposed_text,
        reason,
        &pre_candidate,
    );
    if l1_failures.is_empty() && leakage_findings.is_empty() {
        return Ok(());
    }
    let leakage_msgs: Vec<String> = leakage_findings
        .iter()
        .map(|f| format!("{}: {}", f.kind, f.detail))
        .collect();
    let reason_text = if !l1_failures.is_empty() {
        format!(
            "Layer-1 不变量校验未通过（作用域/红线/锁定字段）：{}",
            l1_failures.join("; ")
        )
    } else {
        format!("差异泄露审查未通过（leakage）：{}", leakage_msgs.join("; "))
    };
    let delta_hurt = l1_failures.len();
    let summary = minimal_rejected_summary(
        false,
        l1_failures,
        delta_hurt,
        leakage_msgs,
        Vec::new(),
        reason_text.clone(),
    );
    Err(Box::new((reason_text, summary)))
}

fn deduplicated_outcome(
    proposed_text: String,
    patch: Value,
    candidate: Value,
    reason: &str,
) -> GateOutcome {
    let summary = minimal_rejected_summary(
        true,
        Vec::new(),
        0,
        Vec::new(),
        Vec::new(),
        reason.to_string(),
    );
    GateOutcome {
        passed: false,
        final_proposed_text: proposed_text,
        final_patch: patch,
        final_candidate: candidate,
        summary,
    }
}

fn overlay_patch(base: &Value, patch: &Value) -> Value {
    let mut cand = base.clone();
    if let Some(obj) = patch.as_object() {
        for (k, v) in obj {
            cand[k.as_str()] = v.clone();
        }
    }
    cand
}

/// Unified Regression gate entry point across `Persona`, Tier-2 `Playbook`, and `Skill` tiers:
/// 1. Bounded rejection-window deduplication (`evolution_ledger::is_recently_rejected`)
/// 2. Structural pruning of duplicate/inert lines (where applicable)
/// 3. Mandatory Layer-1 invariants (`h_max = 0`: `denied_terms`, `denied_provider_terms`,
///    secrets, scope-key ban, red-line tamper checks, tier bounds) + leakage critic (7+ digit
///    ban, scope-key ban, eval-log overfitting)
/// 4. Tier-specific Layer-2 evaluation, paired directional regret, Soft-HURT & RRSI cost gating,
///    and single-pass `[iff <condition>]` narrowing for isolated `Persona` regressions.
pub(crate) fn evaluate(
    context: &RuntimeContext,
    cfg: &Value,
    candidate: &GateCandidate<'_>,
) -> Result<GateOutcome, String> {
    match candidate {
        GateCandidate::Persona(p) => {
            let run = || evaluate_persona(context, cfg, p);
            #[cfg(test)]
            let run = || diagnostics::evaluate(run);
            run()
        }
        GateCandidate::Tier2Playbook(pb) => Ok(evaluate_playbook(context, cfg, pb)),
        GateCandidate::Skill(sk) => Ok(evaluate_skill(context, cfg, sk)),
    }
}

#[cfg(test)]
type PersonaEvaluationHook = Box<dyn FnOnce() -> Option<GateOutcome>>;

#[cfg(test)]
thread_local! {
    pub(crate) static PERSONA_EVALUATE_TEST_HOOK: std::cell::RefCell<Option<PersonaEvaluationHook>> =
        const { std::cell::RefCell::new(None) };
}

fn evaluate_persona(
    context: &RuntimeContext,
    cfg: &Value,
    p: &PersonaCandidate<'_>,
) -> Result<GateOutcome, String> {
    #[cfg(test)]
    if let Some(outcome) = PERSONA_EVALUATE_TEST_HOOK.with(|slot| slot.borrow_mut().take())
        .and_then(|hook| hook())
    {
        return Ok(outcome);
    }
    if !p.edit_fingerprint.trim().is_empty()
        && crate::evolution_ledger::is_recently_rejected(context, p.persona_id, p.edit_fingerprint)
            .unwrap_or(false)
    {
        return Ok(deduplicated_outcome(
            p.proposed_text.to_string(),
            p.patch.clone(),
            p.baseline_version.clone(),
            "candidate matches a recently rejected or reverted edit fingerprint",
        ));
    }

    let raw_candidate = overlay_patch(p.baseline_version, p.patch);
    let (pruned_proposed, pruned_patch, pruned_candidate, pruned_lines) =
        scoring::apply_structural_pruning(
            p.baseline_version,
            p.part,
            p.proposed_text,
            p.patch,
            &raw_candidate,
        );

    let (l1_items, leakage) = layer1::evaluate_persona_layer1(
        context,
        cfg,
        p.baseline_version,
        p.part,
        &pruned_proposed,
        p.reason,
        &pruned_candidate,
    );

    if l1_items.iter().any(|i| !i.candidate_pass) || !leakage.is_empty() {
        let empty_l2 = scoring::PersonaLayer2Eval {
            items: Vec::new(),
            narrowable_hurt_ids: Vec::new(),
            terminal_veto: false,
            faithfulness_passed: None,
            model_l2_passed: None,
            model_l2_failure: None,
        };
        return Ok(scoring::build_persona_outcome(
            context,
            p,
            pruned_proposed,
            pruned_patch,
            pruned_candidate,
            &l1_items,
            &empty_l2,
            &leakage,
            pruned_lines,
            false,
            0,
            None,
        ));
    }

    let (l2_eval, baseline_faith_cache) = scoring::evaluate_persona_layer2(
        context,
        cfg,
        p,
        &pruned_proposed,
        &pruned_candidate,
        None,
        &p.model_l2,
        #[cfg(test)]
        "candidate",
    )?;

    let initial_outcome = scoring::build_persona_outcome(
        context,
        p,
        pruned_proposed.clone(),
        pruned_patch.clone(),
        pruned_candidate.clone(),
        &l1_items,
        &l2_eval,
        &leakage,
        pruned_lines,
        false,
        0,
        None,
    );

    if initial_outcome.passed || l2_eval.terminal_veto {
        return Ok(initial_outcome);
    }

    let model_hurt = usize::from(l2_eval.model_l2_passed == Some(false));
    let l2_hurt_count = l2_eval
        .items
        .iter()
        .filter(|i| i.baseline_pass && !i.candidate_pass)
        .count();
    let deterministic_hurt_count = l2_hurt_count.saturating_sub(model_hurt);
    let deterministic_total = l2_eval.items.len().saturating_sub(model_hurt);
    let isolated_regression = deterministic_hurt_count > 0
        && deterministic_hurt_count < deterministic_total
        && initial_outcome.summary.delta_gain > 0
        && deterministic_hurt_count == l2_eval.narrowable_hurt_ids.len();

    if isolated_regression && narrowing::MAX_NARROWING_PASSES >= 1 {
        if let Some(condition) =
            narrowing::derive_iff_condition(p.conversation, &l2_eval.narrowable_hurt_ids)
        {
            if let Some((narrowed_proposed, narrowed_patch, narrowed_candidate)) =
                narrowing::try_build_iff_narrowed(
                    p.baseline_version,
                    p.part,
                    &pruned_proposed,
                    &pruned_candidate,
                    &condition,
                )
            {
                let (narrowed_l1, narrowed_leakage) = layer1::evaluate_persona_layer1(
                    context,
                    cfg,
                    p.baseline_version,
                    p.part,
                    &narrowed_proposed,
                    p.reason,
                    &narrowed_candidate,
                );
                if narrowed_l1.iter().all(|i| i.candidate_pass) && narrowed_leakage.is_empty() {
                    let narrowed_model_l2 = match &p.model_l2 {
                        ModelLayer2Check::Precomputed(Ok(v))
                            if !v.approved
                                && crate::harness::one_shot::has_persona_checker_configured(
                                    context, cfg,
                                ) =>
                        {
                            ModelLayer2Check::EvaluateWhenConfigured
                        }
                        other => other.clone(),
                    };
                    let (narrowed_l2, _) = scoring::evaluate_persona_layer2(
                        context,
                        cfg,
                        p,
                        &narrowed_proposed,
                        &narrowed_candidate,
                        baseline_faith_cache,
                        &narrowed_model_l2,
                        #[cfg(test)]
                        "narrowed",
                    )?;
                    return Ok(scoring::build_persona_outcome(
                        context,
                        p,
                        narrowed_proposed,
                        narrowed_patch,
                        narrowed_candidate,
                        &narrowed_l1,
                        &narrowed_l2,
                        &narrowed_leakage,
                        pruned_lines,
                        true,
                        1,
                        Some(condition),
                    ));
                }
            }
        }
    }

    Ok(initial_outcome)
}

fn evaluate_playbook(
    context: &RuntimeContext,
    cfg: &Value,
    pb: &PlaybookCandidate<'_>,
) -> GateOutcome {
    if !pb.edit_fingerprint.trim().is_empty()
        && crate::evolution_ledger::is_recently_rejected(context, pb.target, pb.edit_fingerprint)
            .unwrap_or(false)
    {
        return deduplicated_outcome(
            pb.proposed_text.to_string(),
            json!({ "text": pb.proposed_text }),
            json!({ "target": pb.target, "text": pb.proposed_text }),
            "proposal matches a recently rejected or reverted edit",
        );
    }

    let (l1_items, leakage) = layer1::evaluate_playbook_layer1(
        context,
        cfg,
        pb.target,
        pb.baseline_text,
        pb.proposed_text,
        pb.rationale,
    );
    scoring::build_playbook_outcome(pb, &l1_items, &leakage)
}

fn evaluate_skill(
    context: &RuntimeContext,
    cfg: &Value,
    sk: &SkillCandidate<'_>,
) -> GateOutcome {
    if !sk.edit_fingerprint.trim().is_empty()
        && crate::evolution_ledger::is_recently_rejected(context, sk.skill_id, sk.edit_fingerprint)
            .unwrap_or(false)
    {
        return deduplicated_outcome(
            sk.skill_md.to_string(),
            json!({
                "skillMd": sk.skill_md,
                "experienceMd": sk.experience_md,
            }),
            json!({
                "skillId": sk.skill_id,
                "summary": sk.summary,
            }),
            "skill draft matches a recently rejected or reverted edit",
        );
    }

    let (l1_items, leakage, skill_tokens, exp_tokens) = layer1::evaluate_skill_layer1(
        context,
        cfg,
        sk.summary,
        sk.rationale,
        sk.skill_md,
        sk.experience_md,
        sk.scripts,
    );
    scoring::build_skill_outcome(sk, &l1_items, &leakage, skill_tokens, exp_tokens)
}
