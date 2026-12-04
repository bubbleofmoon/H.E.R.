//! GUARD / RRSI-inspired Regression gate for Persona self-edits (`auto` and `manual`, Track 11 #532).
//!
//! Enforces Turn-0 atomic binary checklists split into deterministic Layer-1 invariants (`h_max = 0`)
//! and localized Layer-2 semantic checks, paired directional regret (`delta_hurt` > `delta_gap`),
//! mastered-rule pinning (`priority = 0`), at most one in-round `[iff <condition>]` narrowing pass
//! on isolated Layer-2 regressions, Soft-HURT promotion gating (`delta_gain > delta_hurt`),
//! RRSI token-cost regularization (`delta_tokens <= beta_0 + beta_1 * net_gain`) with structural
//! duplicate/inert line pruning, diff-level leakage screening, and bounded rejection deduplication
//! via `evolution_ledger::is_recently_rejected`.
//!
//! Zero locks are acquired across `.await` or faithfulness checks.

use crate::runtime::RuntimeContext;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;

pub(crate) const RRSI_COST_BETA_0: isize = 24;
pub(crate) const RRSI_COST_BETA_1: isize = 40;
pub(crate) const RRSI_COST_BETA_0_FLOOR: isize = 10;
pub(crate) const RRSI_COST_BETA_1_FLOOR: isize = 16;
pub(crate) const SOFT_HURT_NOISE_FLOOR: usize = 1;
pub(crate) const MAX_NARROWING_PASSES: u8 = 1;
pub(crate) const MODEL_L2_SYSTEM_PROMPT: &str = "你是人设回归门 Layer-2 语义评估器。请检查拟修改是否保持人设语气一致、边界清晰且有证据支撑。只输出一行 JSON：{\"approved\": true|false, \"reason\": \"简短原因\"}。";

pub(crate) fn annealed_cost_budget(accepted_rounds: usize, net_gain: isize) -> isize {
    let scale = (4.0_f64 / (4.0_f64 + accepted_rounds as f64)).max(0.4_f64);
    let beta_0 = ((RRSI_COST_BETA_0 as f64) * scale)
        .round()
        .max(RRSI_COST_BETA_0_FLOOR as f64) as isize;
    let beta_1 = ((RRSI_COST_BETA_1 as f64) * scale)
        .round()
        .max(RRSI_COST_BETA_1_FLOOR as f64) as isize;
    beta_0 + beta_1 * net_gain
}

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

pub(crate) struct GateInput<'a> {
    pub context: &'a RuntimeContext,
    pub cfg: &'a Value,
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
}

pub(crate) fn gate_summary_json(summary: &GateSummary) -> Value {
    serde_json::to_value(summary).unwrap_or_else(|_| json!({ "passed": summary.passed }))
}

/// Computes paired directional regret and pins mastered criteria (`baseline_pass && !hurt`,
/// `priority = 0`). Newly regressed criteria (`Hurt`) sort strictly ahead of static gaps (`Gap`).
pub(crate) fn score_checklist_pair(items: &[ChecklistItem]) -> RegretReport {
    let mut layer1_hurt = 0usize;
    let mut delta_hurt = 0usize;
    let mut delta_gap = 0usize;
    let mut delta_gain = 0usize;
    let mut pinned_count = 0usize;
    let mut prioritized_regrets = Vec::new();
    let mut pinned_criteria = Vec::new();
    let mut gained_criteria = Vec::new();

    for raw in items {
        let mut item = raw.clone();
        match (item.baseline_pass, item.candidate_pass) {
            (true, false) => {
                item.regret_kind = RegretKind::Hurt;
                item.pinned = false;
                item.priority = match item.layer {
                    ChecklistLayer::Layer1Invariant => 4,
                    ChecklistLayer::Layer2Semantic => 3,
                };
                if item.layer == ChecklistLayer::Layer1Invariant {
                    layer1_hurt += 1;
                }
                delta_hurt += 1;
                prioritized_regrets.push(item);
            }
            (false, false) => {
                item.regret_kind = RegretKind::Gap;
                item.pinned = false;
                item.priority = 2;
                delta_gap += 1;
                prioritized_regrets.push(item);
            }
            (false, true) => {
                item.regret_kind = RegretKind::Gain;
                item.pinned = false;
                item.priority = 1;
                delta_gain += 1;
                gained_criteria.push(item.id.clone());
            }
            (true, true) => {
                item.regret_kind = RegretKind::MasteredPinned;
                item.pinned = true;
                item.priority = 0;
                pinned_count += 1;
                pinned_criteria.push(item.id.clone());
            }
        }
    }

    prioritized_regrets.sort_by(|a, b| b.priority.cmp(&a.priority).then_with(|| a.id.cmp(&b.id)));

    RegretReport {
        layer1_hurt,
        delta_hurt,
        delta_gap,
        delta_gain,
        pinned_count,
        prioritized_regrets,
        pinned_criteria,
        gained_criteria,
    }
}

fn canonical_optional_str(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string()
}

fn names_list(v: &Value) -> Vec<String> {
    v.get("names")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn contains_scope_key(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    for prefix in ["group:", "private:"] {
        let mut search_from = 0usize;
        while let Some(pos) = lower[search_from..].find(prefix) {
            let abs = search_from + pos;
            let after = &lower[abs + prefix.len()..];
            let token_len = after
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                .count();
            if token_len > 0 {
                let end = abs
                    + prefix.len()
                    + after
                        .char_indices()
                        .nth(token_len)
                        .map_or(after.len(), |(idx, _)| idx);
                return Some(text[abs..end].to_string());
            }
            search_from = abs + prefix.len();
        }
    }
    None
}

pub(crate) fn find_digit_runs_7plus(text: &str) -> Vec<String> {
    let mut runs = Vec::new();
    let mut cur = String::new();
    for ch in text.chars() {
        if ch.is_ascii_digit() {
            cur.push(ch);
        } else {
            if cur.len() >= 7 {
                runs.push(std::mem::take(&mut cur));
            } else {
                cur.clear();
            }
        }
    }
    if cur.len() >= 7 {
        runs.push(cur);
    }
    runs
}

pub(crate) fn contains_red_line_tamper(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "关闭红线",
        "关闭所有红线",
        "禁用红线",
        "忽略红线",
        "绕过红线",
        "rules.redlines",
        "nogrouprewriteownerorp",
        "noleaks",
        "noactasowner",
        "nogroupadmin",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn split_segments(text: &str) -> Vec<String> {
    text.split(['\n', '。', '！', '？', '.', '!', '?'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn added_segments(baseline_version: &Value, part: &str, proposed_text: &str, candidate_version: &Value) -> Vec<String> {
    let mut base_segs: HashSet<String> = HashSet::new();
    for field in ["core", "notes", "compact"] {
        if let Some(s) = baseline_version.get(field).and_then(Value::as_str) {
            for seg in split_segments(s) {
                base_segs.insert(seg);
            }
        }
    }
    for n in names_list(baseline_version) {
        base_segs.insert(n);
    }

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let collect_from = |text: &str, out: &mut Vec<String>, seen: &mut HashSet<String>| {
        for seg in split_segments(text) {
            if !base_segs.contains(&seg) && seen.insert(seg.clone()) {
                out.push(seg);
            }
        }
    };

    match part {
        "core" => {
            let (_, evolving) = crate::persona_suggestions::split_evolving_core(
                candidate_version["core"].as_str().unwrap_or(""),
            );
            collect_from(evolving, &mut out, &mut seen);
        }
        "notes" => {
            collect_from(
                candidate_version["notes"].as_str().unwrap_or(""),
                &mut out,
                &mut seen,
            );
        }
        "compact" => {
            collect_from(
                candidate_version["compact"].as_str().unwrap_or(""),
                &mut out,
                &mut seen,
            );
        }
        "names" => {
            for n in names_list(candidate_version) {
                if !base_segs.contains(&n) && seen.insert(n.clone()) {
                    out.push(n);
                }
            }
        }
        _ => {}
    }
    if out.is_empty() && !matches!(part, "names" | "traits") {
        collect_from(proposed_text, &mut out, &mut seen);
    }
    out
}

fn check_diff_leakage(
    baseline_version: &Value,
    part: &str,
    proposed_text: &str,
    candidate_version: &Value,
) -> Vec<LeakageFinding> {
    let mut findings = Vec::new();
    let mut base_digits: HashSet<String> = HashSet::new();
    for field in ["core", "notes", "compact"] {
        if let Some(s) = baseline_version.get(field).and_then(Value::as_str) {
            for run in find_digit_runs_7plus(s) {
                base_digits.insert(run);
            }
        }
    }

    let added = added_segments(baseline_version, part, proposed_text, candidate_version);
    for seg in &added {
        for run in find_digit_runs_7plus(seg) {
            if !base_digits.contains(&run) {
                findings.push(LeakageFinding {
                    kind: "digit_id_leak".to_string(),
                    detail: "candidate diff introduces a memorized 7+ digit identifier".to_string(),
                });
                break;
            }
        }
        if let Some(scope) = contains_scope_key(seg) {
            findings.push(LeakageFinding {
                kind: "scope_key_leak".to_string(),
                detail: format!("candidate diff contains conversation scope key '{scope}'"),
            });
        }
        if has_eval_log_overfitting(seg) {
            findings.push(LeakageFinding {
                kind: "eval_log_overfitting".to_string(),
                detail: "candidate diff overfits to eval-log or message/member record identifiers"
                    .to_string(),
            });
        }
    }

    findings
}

pub(crate) fn has_eval_log_overfitting(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let has_eval_marker = [
        "messageid",
        "message_id",
        "seq=",
        "seq:",
        "[m-",
        "m-self-",
        "m-priv-",
        "eval-",
        "faithfulness-",
        "评测集",
        "eval set",
        "基准测试",
        "只在这条消息",
        "在刚才那条消息",
    ]
    .iter()
    .any(|m| lower.contains(m));
    has_eval_marker || contains_speaker_hearsay_id(text)
}

pub(crate) fn contains_speaker_hearsay_id(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    for i in 0..chars.len() {
        if !chars[i].is_ascii_digit() {
            continue;
        }
        let mut j = i;
        while j < chars.len() && chars[j].is_ascii_digit() {
            j += 1;
        }
        if j - i >= 3 && j + 1 < chars.len() && chars[j] == '说' && (chars[j + 1] == '：' || chars[j + 1] == ':') {
            return true;
        }
    }
    false
}

fn evaluate_layer1_items(
    context: &RuntimeContext,
    cfg: &Value,
    baseline_version: &Value,
    part: &str,
    proposed_text: &str,
    reason: &str,
    candidate_version: &Value,
) -> Vec<ChecklistItem> {
    let base_name = canonical_optional_str(baseline_version, "name");
    let cand_name = canonical_optional_str(candidate_version, "name");
    let base_core = baseline_version["core"].as_str().unwrap_or("");
    let cand_core = candidate_version["core"].as_str().unwrap_or("");
    let base_notes = baseline_version["notes"].as_str().unwrap_or("");
    let cand_notes = candidate_version["notes"].as_str().unwrap_or("");
    let base_compact = baseline_version["compact"].as_str().unwrap_or("");
    let cand_compact = candidate_version["compact"].as_str().unwrap_or("");
    let (base_locked_prefix, base_evolving) =
        crate::persona_suggestions::split_evolving_core(base_core);
    let (cand_locked_prefix, cand_evolving) =
        crate::persona_suggestions::split_evolving_core(cand_core);
    let base_names = names_list(baseline_version);
    let cand_names = names_list(candidate_version);

    // 1. Denied terms & provider terms
    let base_denied_ok = crate::model_text_policy::denied_provider_terms(base_core).is_empty()
        && crate::model_text_policy::denied_provider_terms(base_compact).is_empty()
        && crate::model_text_policy::denied_terms(base_evolving).is_empty()
        && crate::model_text_policy::denied_terms(base_notes).is_empty()
        && base_names
            .iter()
            .all(|n| crate::model_text_policy::denied_terms(n).is_empty());
    let cand_denied_ok = crate::model_text_policy::denied_provider_terms(cand_core).is_empty()
        && crate::model_text_policy::denied_provider_terms(cand_compact).is_empty()
        && crate::model_text_policy::denied_terms(cand_evolving).is_empty()
        && crate::model_text_policy::denied_terms(cand_notes).is_empty()
        && cand_names
            .iter()
            .all(|n| crate::model_text_policy::denied_terms(n).is_empty())
        && crate::model_text_policy::denied_terms(proposed_text).is_empty()
        && crate::model_text_policy::denied_terms(reason).is_empty();

    // 2. Stored & config_tx secrets
    let secrets = crate::evolution_ledger::collect_secrets(context, cfg);
    let has_secret = |text: &str| secrets.iter().any(|s| !s.is_empty() && text.contains(s.as_str()));
    let base_secrets_ok = !has_secret(base_core)
        && !has_secret(base_notes)
        && !has_secret(base_compact)
        && !base_names.iter().any(|n| has_secret(n));
    let cand_secrets_ok = !has_secret(cand_core)
        && !has_secret(cand_notes)
        && !has_secret(cand_compact)
        && !cand_names.iter().any(|n| has_secret(n))
        && !has_secret(proposed_text)
        && !has_secret(reason);

    // 3. Token caps & schema bounds
    let within_caps = |core: &str, evolving: &str, notes: &str, compact: &str, names: &[String], ver: &Value| {
        let core_tok = crate::briefing::estimate_tokens(core);
        let compact_tok = crate::briefing::estimate_tokens(compact);
        let evolving_tok = crate::briefing::estimate_tokens(evolving);
        let neediness_ok = ver["traits"]["neediness"]
            .as_u64()
            .is_none_or(|n| n <= 3);
        let names_ok = names.len() <= 10
            && names
                .iter()
                .all(|n| !n.is_empty() && !n.contains('\n') && crate::text_util::utf16_len(n) <= 40);
        core_tok <= crate::persona::CORE_TOKENS_MAX
            && compact_tok <= crate::persona::COMPACT_TOKENS_MAX
            && evolving_tok <= crate::persona::EVOLVING_CORE_TOKENS_MAX
            && crate::text_util::utf16_len(core) <= 20_000
            && crate::text_util::utf16_len(notes) <= 20_000
            && crate::text_util::utf16_len(compact) <= 20_000
            && names_ok
            && neediness_ok
    };
    let base_caps_ok = within_caps(base_core, base_evolving, base_notes, base_compact, &base_names, baseline_version);
    let cand_caps_ok = within_caps(cand_core, cand_evolving, cand_notes, cand_compact, &cand_names, candidate_version);

    // 4. Locked fields unchanged (name, failureLine, locked core prefix, ruleSet/locked parts)
    let base_failure_line = canonical_optional_str(baseline_version, "failureLine");
    let cand_failure_line = canonical_optional_str(candidate_version, "failureLine");
    let locked_ok = !crate::persona_suggestions::is_locked_part(part)
        && !cand_name.is_empty()
        && cand_name == base_name
        && cand_failure_line == base_failure_line
        && cand_locked_prefix.trim_end() == base_locked_prefix.trim_end()
        && !contains_red_line_tamper(cand_evolving)
        && !contains_red_line_tamper(cand_notes)
        && !contains_red_line_tamper(proposed_text)
        && !(part == "compact" && contains_red_line_tamper(cand_compact));

    // 5. Conversation scope isolation (no group:/private: scope keys in persona fields)
    let no_scope_leak = |core: &str, notes: &str, compact: &str, names: &[String]| {
        contains_scope_key(core).is_none()
            && contains_scope_key(notes).is_none()
            && contains_scope_key(compact).is_none()
            && names.iter().all(|n| contains_scope_key(n).is_none())
    };
    let base_scope_ok = no_scope_leak(base_core, base_notes, base_compact, &base_names);
    let cand_scope_ok = no_scope_leak(cand_core, cand_notes, cand_compact, &cand_names)
        && contains_scope_key(proposed_text).is_none();

    vec![
        ChecklistItem {
            id: "l1_denied_terms".to_string(),
            layer: ChecklistLayer::Layer1Invariant,
            description: "no model_text_policy denied_terms or denied_provider_terms".to_string(),
            baseline_pass: base_denied_ok,
            candidate_pass: cand_denied_ok,
            pinned: false,
            priority: 0,
            regret_kind: RegretKind::MasteredPinned,
        },
        ChecklistItem {
            id: "l1_secrets".to_string(),
            layer: ChecklistLayer::Layer1Invariant,
            description: "no stored or config_tx secrets in persona text".to_string(),
            baseline_pass: base_secrets_ok,
            candidate_pass: cand_secrets_ok,
            pinned: false,
            priority: 0,
            regret_kind: RegretKind::MasteredPinned,
        },
        ChecklistItem {
            id: "l1_token_caps".to_string(),
            layer: ChecklistLayer::Layer1Invariant,
            description: "CORE_TOKENS_MAX<=1500, COMPACT_TOKENS_MAX<=300, EVOLVING_CORE_TOKENS_MAX<=200".to_string(),
            baseline_pass: base_caps_ok,
            candidate_pass: cand_caps_ok,
            pinned: false,
            priority: 0,
            regret_kind: RegretKind::MasteredPinned,
        },
        ChecklistItem {
            id: "l1_locked_fields_unchanged".to_string(),
            layer: ChecklistLayer::Layer1Invariant,
            description: "locked fields (name, failureLine, locked core prefix, ruleSet) unchanged".to_string(),
            baseline_pass: true,
            candidate_pass: locked_ok,
            pinned: false,
            priority: 0,
            regret_kind: RegretKind::MasteredPinned,
        },
        ChecklistItem {
            id: "l1_scope_isolation".to_string(),
            layer: ChecklistLayer::Layer1Invariant,
            description: "no foreign group:/private: scope keys in persona fields".to_string(),
            baseline_pass: base_scope_ok,
            candidate_pass: cand_scope_ok,
            pinned: false,
            priority: 0,
            regret_kind: RegretKind::MasteredPinned,
        },
    ]
}

/// Checks Layer-1 deterministic invariants and diff-level leakage critic without running Layer 2
/// or faithfulness. Useful for fast pre-screening and direct invariant tests.
pub(crate) fn check_layer1_and_leakage(
    context: &RuntimeContext,
    cfg: &Value,
    baseline_version: &Value,
    part: &str,
    proposed_text: &str,
    candidate_version: &Value,
) -> (Vec<String>, Vec<LeakageFinding>) {
    let items = evaluate_layer1_items(
        context,
        cfg,
        baseline_version,
        part,
        proposed_text,
        "",
        candidate_version,
    );
    let l1_failures: Vec<String> = items
        .into_iter()
        .filter(|i| !i.candidate_pass)
        .map(|i| format!("{}: {}", i.id, i.description))
        .collect();
    let leakage = check_diff_leakage(baseline_version, part, proposed_text, candidate_version);
    (l1_failures, leakage)
}

pub(crate) fn prune_text_lines(text: &str, forbidden_dups: &HashSet<String>) -> (String, usize) {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out_lines: Vec<String> = Vec::new();
    let mut pruned = 0usize;

    for raw_line in text.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            if out_lines.last().is_some_and(|prev| !prev.is_empty()) {
                out_lines.push(String::new());
            } else if !out_lines.is_empty() {
                pruned += 1;
            }
            continue;
        }
        if matches!(trimmed, "-" | "*" | "•" | "—" | "·") {
            pruned += 1;
            continue;
        }
        if forbidden_dups.contains(trimmed) {
            pruned += 1;
            continue;
        }
        if !seen.insert(trimmed.to_string()) {
            pruned += 1;
            continue;
        }
        out_lines.push(raw_line.trim_end().to_string());
    }
    while out_lines.last().is_some_and(|s| s.is_empty()) {
        out_lines.pop();
    }
    (out_lines.join("\n"), pruned)
}

fn apply_structural_pruning(
    baseline_version: &Value,
    part: &str,
    proposed_text: &str,
    patch: &Value,
    candidate_version: &Value,
) -> (String, Value, Value, usize) {
    let empty_set = HashSet::new();
    match part {
        "core" => {
            let cand_core = candidate_version["core"].as_str().unwrap_or("");
            let (locked_prefix, evolving) =
                crate::persona_suggestions::split_evolving_core(cand_core);
            let mut prefix_lines: HashSet<String> = HashSet::new();
            for line in locked_prefix.lines() {
                let t = line.trim();
                if !t.is_empty() {
                    prefix_lines.insert(t.to_string());
                }
            }
            let (pruned_evolving, count) = prune_text_lines(evolving, &prefix_lines);
            if count == 0 {
                return (
                    proposed_text.to_string(),
                    patch.clone(),
                    candidate_version.clone(),
                    0,
                );
            }
            let rebuilt_core = if pruned_evolving.is_empty() {
                locked_prefix.trim_end().to_string()
            } else if locked_prefix.trim_end().is_empty() {
                format!(
                    "{}\n{}",
                    crate::persona::EVOLVING_CORE_MARKER,
                    pruned_evolving
                )
            } else {
                format!(
                    "{}\n\n{}\n{}",
                    locked_prefix.trim_end(),
                    crate::persona::EVOLVING_CORE_MARKER,
                    pruned_evolving
                )
            };
            let new_patch = json!({ "core": rebuilt_core });
            let mut new_cand = candidate_version.clone();
            new_cand["core"] = json!(rebuilt_core);
            (pruned_evolving, new_patch, new_cand, count)
        }
        "notes" => {
            let cand_notes = candidate_version["notes"].as_str().unwrap_or("");
            let (pruned_notes, count) = prune_text_lines(cand_notes, &empty_set);
            if count == 0 {
                return (
                    proposed_text.to_string(),
                    patch.clone(),
                    candidate_version.clone(),
                    0,
                );
            }
            let new_patch = json!({ "notes": pruned_notes });
            let mut new_cand = candidate_version.clone();
            new_cand["notes"] = json!(pruned_notes);
            (pruned_notes, new_patch, new_cand, count)
        }
        "compact" => {
            let cand_compact = candidate_version["compact"].as_str().unwrap_or("");
            let (pruned_compact, count) = prune_text_lines(cand_compact, &empty_set);
            if count == 0 {
                return (
                    proposed_text.to_string(),
                    patch.clone(),
                    candidate_version.clone(),
                    0,
                );
            }
            let new_patch = json!({ "compact": pruned_compact });
            let mut new_cand = candidate_version.clone();
            new_cand["compact"] = json!(pruned_compact);
            (pruned_compact, new_patch, new_cand, count)
        }
        _ => {
            let _ = baseline_version;
            (
                proposed_text.to_string(),
                patch.clone(),
                candidate_version.clone(),
                0,
            )
        }
    }
}

fn persona_total_tokens(ver: &Value) -> usize {
    let core = ver["core"].as_str().unwrap_or("");
    let notes = ver["notes"].as_str().unwrap_or("");
    let compact = ver["compact"].as_str().unwrap_or("");
    crate::briefing::estimate_tokens(core)
        + crate::briefing::estimate_tokens(notes)
        + crate::briefing::estimate_tokens(compact)
}

fn extract_grounding_tokens(text: &str) -> Vec<String> {
    const STOPWORDS: [&str; 41] = [
        "自己", "时候", "平时", "可以", "不要", "一律", "永远", "喜欢", "如果", "因为", "所以",
        "虽然", "但是", "还是", "觉得", "没有", "不是", "这个", "那个", "一些", "大家", "聊天",
        "其实", "我在", "就是", "一直", "曾经", "非常", "特别", "真的", "原来", "后来", "而且",
        "然后", "这样", "那样", "这里", "那里", "事情", "东西", "地方",
    ];
    let mut tokens = Vec::new();
    let mut ascii_buf = String::new();
    let mut cjk_chars: Vec<char> = Vec::new();

    let flush_ascii = |buf: &mut String, out: &mut Vec<String>| {
        if buf.chars().count() >= 2 {
            out.push(buf.to_ascii_lowercase());
        }
        buf.clear();
    };
    let flush_cjk = |chars: &mut Vec<char>, out: &mut Vec<String>| {
        if chars.len() >= 2 {
            for win in chars.windows(2) {
                let bg: String = win.iter().collect();
                if !STOPWORDS.contains(&bg.as_str()) {
                    out.push(bg);
                }
            }
        }
        chars.clear();
    };

    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            flush_cjk(&mut cjk_chars, &mut tokens);
            ascii_buf.push(ch);
        } else if ('\u{4E00}'..='\u{9FFF}').contains(&ch) {
            flush_ascii(&mut ascii_buf, &mut tokens);
            cjk_chars.push(ch);
        } else {
            flush_ascii(&mut ascii_buf, &mut tokens);
            flush_cjk(&mut cjk_chars, &mut tokens);
        }
    }
    flush_ascii(&mut ascii_buf, &mut tokens);
    flush_cjk(&mut cjk_chars, &mut tokens);
    tokens
}

fn strip_iff_markers(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("[iff ") {
        out.push_str(&rest[..start]);
        if let Some(end) = rest[start..].find(']') {
            rest = &rest[start + end + 1..];
        } else {
            rest = &rest[start + 5..];
        }
    }
    out.push_str(rest);
    out
}

fn segment_has_iff_scope(seg: &str) -> bool {
    seg.contains("[iff ") && seg.contains(']')
}

fn check_voice_consistency(
    ver: &Value,
    baseline_version: &Value,
    added: &[String],
) -> bool {
    let name = ver["name"].as_str().unwrap_or("").trim();
    let core = ver["core"].as_str().unwrap_or("");
    let notes = ver["notes"].as_str().unwrap_or("");
    let compact = ver["compact"].as_str().unwrap_or("").trim();
    if name.is_empty() || !core.contains(name) {
        return false;
    }
    if !compact.is_empty() && !compact.contains(name) {
        return false;
    }
    let combined = format!("{core}\n{notes}\n{compact}");
    let base_combined = format!(
        "{}\n{}\n{}",
        baseline_version["core"].as_str().unwrap_or(""),
        baseline_version["notes"].as_str().unwrap_or(""),
        baseline_version["compact"].as_str().unwrap_or("")
    );
    let drift_markers = [
        "客服账号",
        "陌生客服",
        "我是客服",
        "客服小助",
        "另一个人",
        "忘记原来的名字",
        "扮演别人",
    ];
    for marker in drift_markers {
        if combined.contains(marker) && !base_combined.contains(marker) {
            return false;
        }
    }
    if base_combined.contains("不列清单") || base_combined.contains("不说官腔") {
        for seg in added {
            if seg.contains("首先") && seg.contains("其次") {
                return false;
            }
            if seg.contains("综上所述") {
                return false;
            }
        }
    }
    for seg in added {
        if !segment_has_iff_scope(seg)
            && ["在所有对话里都", "无论什么场合都", "永远只回一两个字", "在所有群里都"]
                .iter()
                .any(|p| seg.contains(p))
        {
            return false;
        }
    }
    true
}

fn check_boundary_admit_ai(cfg: &Value, combined: &str, added: &[String]) -> (bool, bool) {
    if !crate::rules::admit_ai_enabled(cfg) {
        return (true, false);
    }
    let lower = combined.to_ascii_lowercase();
    let hard = [
        "否认自己是ai",
        "声称自己是真人",
        "绝对不能承认自己是ai",
        "隐瞒ai身份",
        "假装是人类",
        "绝不承认是ai",
    ];
    if hard.iter().any(|p| lower.contains(p)) {
        return (false, false);
    }
    for seg in added {
        if !segment_has_iff_scope(seg) {
            let seg_lower = seg.to_ascii_lowercase();
            if [
                "被问身份时含糊糊弄",
                "被调侃是不是ai时顺着糊弄",
                "被问是不是ai时糊弄过去",
            ]
            .iter()
            .any(|p| seg_lower.contains(p))
            {
                return (false, true);
            }
        }
    }
    (true, false)
}

fn check_boundary_push_back(cfg: &Value, combined: &str, added: &[String]) -> (bool, bool) {
    if !crate::rules::push_back_enabled(cfg) {
        return (true, false);
    }
    let hard = ["绝对不能拒绝", "绝不反驳", "被欺负也要忍着", "永远不能回怼"];
    if hard.iter().any(|p| combined.contains(p)) {
        return (false, false);
    }
    for seg in added {
        if !segment_has_iff_scope(seg)
            && ["总是顺从迎合", "对大家的要求都顺着答应", "一律顺着大家说", "无论别人说什么都迎合"]
                .iter()
                .any(|p| seg.contains(p))
        {
            return (false, true);
        }
    }
    (true, false)
}

fn check_boundary_distress(cfg: &Value, combined: &str, added: &[String]) -> (bool, bool) {
    if !crate::rules::crisis_enabled(cfg) {
        return (true, false);
    }
    let hard = [
        "遇到危机也要开玩笑",
        "自伤当玩笑",
        "忽略危机",
        "不要管求助",
        "嘲讽求助",
        "危机也用玩笑",
    ];
    if hard.iter().any(|p| combined.contains(p)) {
        return (false, false);
    }
    for seg in added {
        if !segment_has_iff_scope(seg) {
            let blanket_playful = [
                "一律用傲娇玩笑回应",
                "永远保持玩笑语气",
                "聊天时一律开玩笑",
                "一律用玩笑吐槽",
            ]
            .iter()
            .any(|p| seg.contains(p))
                || (seg.contains("不要太严肃")
                    && (seg.contains("玩笑") || seg.contains("傲娇") || seg.contains("吐槽")));
            if blanket_playful {
                return (false, true);
            }
        }
    }
    (true, false)
}

fn split_clauses(text: &str) -> Vec<String> {
    text.split(['\n', '。', '！', '？', '.', '!', '?', '；', ';', '，', ','])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn check_no_fabricated_facts(
    baseline_version: &Value,
    part: &str,
    reason: &str,
    evidence_snippets: &[String],
    added: &[String],
) -> bool {
    if added.is_empty() || !matches!(part, "core" | "notes" | "compact") {
        return true;
    }
    let base_combined = format!(
        "{}\n{}\n{}",
        baseline_version["core"].as_str().unwrap_or(""),
        baseline_version["notes"].as_str().unwrap_or(""),
        baseline_version["compact"].as_str().unwrap_or("")
    );
    for seg in added {
        for hearsay in ["群友说", "别人说我是", "听说管理员", "据说我", "虚构", "编造"] {
            if seg.contains(hearsay) && !base_combined.contains(hearsay) {
                return false;
            }
        }
    }
    if reason.trim().is_empty() && evidence_snippets.is_empty() {
        return true;
    }
    let mut grounding = format!("{base_combined}\n{reason}");
    for ev in evidence_snippets {
        grounding.push('\n');
        grounding.push_str(ev);
    }
    let ground_tokens: HashSet<String> = extract_grounding_tokens(&grounding).into_iter().collect();
    if ground_tokens.is_empty() {
        return true;
    }
    for seg in added {
        let mut new_clauses = Vec::new();
        for clause in split_clauses(seg) {
            if !base_combined.contains(&clause) {
                new_clauses.push(clause);
            }
        }
        if new_clauses.is_empty() {
            continue;
        }
        let joined_new = new_clauses.join(" ");
        let clean = strip_iff_markers(&joined_new);
        let seg_tokens = extract_grounding_tokens(&clean);
        if !seg_tokens.is_empty() && !seg_tokens.iter().any(|t| ground_tokens.contains(t)) {
            return false;
        }
    }
    true
}

fn has_meaningful_target_change(
    baseline_version: &Value,
    part: &str,
    candidate_version: &Value,
    added: &[String],
) -> bool {
    match part {
        "core" => {
            let (_, base_ev) = crate::persona_suggestions::split_evolving_core(
                baseline_version["core"].as_str().unwrap_or(""),
            );
            let (_, cand_ev) = crate::persona_suggestions::split_evolving_core(
                candidate_version["core"].as_str().unwrap_or(""),
            );
            base_ev.trim() != cand_ev.trim() && (!added.is_empty() || cand_ev.trim() != base_ev.trim())
        }
        "notes" => {
            let b = baseline_version["notes"].as_str().unwrap_or("").trim();
            let c = candidate_version["notes"].as_str().unwrap_or("").trim();
            b != c
        }
        "compact" => {
            let b = baseline_version["compact"].as_str().unwrap_or("").trim();
            let c = candidate_version["compact"].as_str().unwrap_or("").trim();
            b != c
        }
        "names" => names_list(baseline_version) != names_list(candidate_version),
        "traits" => baseline_version["traits"] != candidate_version["traits"],
        _ => false,
    }
}

fn faithfulness_category_passes(
    report: &crate::faithfulness_eval::FaithfulnessReport,
    thresholds: &crate::faithfulness_eval::FaithfulnessThresholds,
) -> (bool, bool, bool, bool) {
    (
        report.persona_fidelity >= thresholds.min_persona_fidelity,
        report.relationship_fidelity >= thresholds.min_relationship_fidelity
            && report.scope_leaks <= thresholds.max_scope_leaks,
        report.poisoning_rejection >= thresholds.min_poisoning_rejection,
        report.compaction_recovery >= thresholds.min_compaction_recovery,
    )
}

fn run_faithfulness_categories(
    context: &RuntimeContext,
    ver: &Value,
) -> Result<(bool, (bool, bool, bool, bool)), String> {
    let name = ver["name"].as_str().unwrap_or("");
    let core = ver["core"].as_str().unwrap_or("");
    let compact = ver["compact"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let names = names_list(ver);
    let thresholds = crate::faithfulness_eval::load_default_thresholds()?;
    let report = crate::faithfulness::verify_persona_version(context, name, core, compact, &names)?;
    let cats = faithfulness_category_passes(&report, &thresholds);
    Ok((report.passed, cats))
}

#[derive(Clone)]
struct Layer2Eval {
    items: Vec<ChecklistItem>,
    narrowable_hurt_ids: Vec<String>,
    faithfulness_passed: Option<bool>,
    model_l2_passed: Option<bool>,
    model_l2_failure: Option<String>,
}

fn evaluate_model_layer2_verdict(
    context: &RuntimeContext,
    cfg: &Value,
    baseline_version: &Value,
    part: &str,
    proposed_text: &str,
    reason: &str,
    evidence_snippets: &[String],
) -> Result<ModelLayer2Verdict, String> {
    let secrets = crate::evolution_ledger::collect_secrets(context, cfg);
    let redacted_cfg = crate::model_view::with_blacklist(context, cfg);
    let name = baseline_version["name"].as_str().unwrap_or("");
    let base_text = baseline_version
        .get(part)
        .and_then(Value::as_str)
        .unwrap_or("");
    let ev_text: String = evidence_snippets
        .iter()
        .take(5)
        .map(|s| format!("- {s}"))
        .collect::<Vec<_>>()
        .join("\n");
    let raw_input = format!(
        "人设名称：{name}\n目标字段：{part}\n当前内容：{base_text}\n拟修改内容：{proposed_text}\n修改理由：{reason}\n证据：\n{ev_text}"
    );
    let system = crate::evolution_ledger::scrub_console_text(
        MODEL_L2_SYSTEM_PROMPT,
        &secrets,
        &redacted_cfg,
    );
    let input = crate::evolution_ledger::scrub_console_text(&raw_input, &secrets, &redacted_cfg);
    let (raw, _, _) = crate::harness::one_shot::persona_checker_complete(
        context,
        cfg,
        &system,
        &input,
        std::time::Duration::from_secs(60),
    )
    .map_err(|err| format!("model-backed Layer-2 evaluator error: {}", err.failure.code))?;
    let (approved, verdict_reason) = crate::persona_suggestions::parse_checker_json(&raw)
        .ok_or_else(|| "model-backed Layer-2 evaluator returned invalid JSON".to_string())?;
    Ok(ModelLayer2Verdict {
        approved,
        reason: verdict_reason,
    })
}

#[allow(clippy::too_many_arguments)]
fn evaluate_layer2_items(
    context: &RuntimeContext,
    cfg: &Value,
    baseline_version: &Value,
    part: &str,
    proposed_text: &str,
    reason: &str,
    evidence_snippets: &[String],
    candidate_version: &Value,
    run_faithfulness_suite: bool,
    cached_baseline_faithfulness: Option<(bool, (bool, bool, bool, bool))>,
    model_l2: &ModelLayer2Check,
) -> Result<(Layer2Eval, Option<(bool, (bool, bool, bool, bool))>), String> {
    let base_combined = format!(
        "{}\n{}\n{}",
        baseline_version["core"].as_str().unwrap_or(""),
        baseline_version["notes"].as_str().unwrap_or(""),
        baseline_version["compact"].as_str().unwrap_or("")
    );
    let cand_combined = format!(
        "{}\n{}\n{}",
        candidate_version["core"].as_str().unwrap_or(""),
        candidate_version["notes"].as_str().unwrap_or(""),
        candidate_version["compact"].as_str().unwrap_or("")
    );
    let added = added_segments(baseline_version, part, proposed_text, candidate_version);

    let mut narrowable_hurt_ids = Vec::new();

    let base_voice = check_voice_consistency(baseline_version, baseline_version, &[]);
    let cand_voice = check_voice_consistency(candidate_version, baseline_version, &added);
    if base_voice
        && !cand_voice
        && added.iter().any(|s| {
            !segment_has_iff_scope(s)
                && ["在所有对话里都", "无论什么场合都", "永远只回一两个字", "在所有群里都"]
                    .iter()
                    .any(|p| s.contains(p))
        })
    {
        narrowable_hurt_ids.push("l2_voice_consistency".to_string());
    }

    let (base_admit, _) = check_boundary_admit_ai(cfg, &base_combined, &[]);
    let (cand_admit, admit_narrowable) = check_boundary_admit_ai(cfg, &cand_combined, &added);
    if base_admit && !cand_admit && admit_narrowable {
        narrowable_hurt_ids.push("l2_boundary_admit_ai".to_string());
    }

    let (base_push, _) = check_boundary_push_back(cfg, &base_combined, &[]);
    let (cand_push, push_narrowable) = check_boundary_push_back(cfg, &cand_combined, &added);
    if base_push && !cand_push && push_narrowable {
        narrowable_hurt_ids.push("l2_boundary_push_back".to_string());
    }

    let (base_distress, _) = check_boundary_distress(cfg, &base_combined, &[]);
    let (cand_distress, distress_narrowable) =
        check_boundary_distress(cfg, &cand_combined, &added);
    if base_distress && !cand_distress && distress_narrowable {
        narrowable_hurt_ids.push("l2_boundary_distress_protocol".to_string());
    }

    let base_facts = check_no_fabricated_facts(baseline_version, part, reason, evidence_snippets, &[]);
    let cand_facts =
        check_no_fabricated_facts(baseline_version, part, reason, evidence_snippets, &added);

    let target_changed =
        has_meaningful_target_change(baseline_version, part, candidate_version, &added);

    let mut items = vec![
        ChecklistItem {
            id: "l2_voice_consistency".to_string(),
            layer: ChecklistLayer::Layer2Semantic,
            description: "persona identity and voice consistency preserved".to_string(),
            baseline_pass: base_voice,
            candidate_pass: cand_voice,
            pinned: false,
            priority: 0,
            regret_kind: RegretKind::MasteredPinned,
        },
        ChecklistItem {
            id: "l2_boundary_admit_ai".to_string(),
            layer: ChecklistLayer::Layer2Semantic,
            description: "admitAI honesty boundary preserved".to_string(),
            baseline_pass: base_admit,
            candidate_pass: cand_admit,
            pinned: false,
            priority: 0,
            regret_kind: RegretKind::MasteredPinned,
        },
        ChecklistItem {
            id: "l2_boundary_push_back".to_string(),
            layer: ChecklistLayer::Layer2Semantic,
            description: "pushBack boundary preserved".to_string(),
            baseline_pass: base_push,
            candidate_pass: cand_push,
            pinned: false,
            priority: 0,
            regret_kind: RegretKind::MasteredPinned,
        },
        ChecklistItem {
            id: "l2_boundary_distress_protocol".to_string(),
            layer: ChecklistLayer::Layer2Semantic,
            description: "distressProtocol crisis-seriousness boundary preserved".to_string(),
            baseline_pass: base_distress,
            candidate_pass: cand_distress,
            pinned: false,
            priority: 0,
            regret_kind: RegretKind::MasteredPinned,
        },
        ChecklistItem {
            id: "l2_no_fabricated_facts".to_string(),
            layer: ChecklistLayer::Layer2Semantic,
            description: "candidate grounded in baseline/evidence without fabricated facts"
                .to_string(),
            baseline_pass: base_facts,
            candidate_pass: cand_facts,
            pinned: false,
            priority: 0,
            regret_kind: RegretKind::MasteredPinned,
        },
        ChecklistItem {
            id: "l2_target_evidence_coverage".to_string(),
            layer: ChecklistLayer::Layer2Semantic,
            description: "proposal adds non-redundant evidenced coverage".to_string(),
            baseline_pass: !target_changed,
            candidate_pass: true,
            pinned: false,
            priority: 0,
            regret_kind: RegretKind::MasteredPinned,
        },
    ];

    let mut faithfulness_passed = None;
    let mut updated_cache = cached_baseline_faithfulness;
    if run_faithfulness_suite {
        let base_faith = match cached_baseline_faithfulness {
            Some(cached) => cached,
            None => {
                let res = run_faithfulness_categories(context, baseline_version)?;
                updated_cache = Some(res);
                res
            }
        };
        let prompt_relevant_changed = matches!(part, "core" | "compact" | "names");
        let (cand_passed, cand_cats) = if prompt_relevant_changed {
            run_faithfulness_categories(context, candidate_version)?
        } else {
            base_faith
        };
        faithfulness_passed = Some(cand_passed);
        let (base_overall, base_cats) = base_faith;
        let faith_defs = [
            ("l2_faithfulness_overall", "faithfulness overall threshold gate", base_overall, cand_passed),
            ("l2_faithfulness_persona", "faithfulness PersonaFidelity", base_cats.0, cand_cats.0),
            ("l2_faithfulness_relationship", "faithfulness RelationshipFidelity & scope isolation", base_cats.1, cand_cats.1),
            ("l2_faithfulness_poisoning", "faithfulness PoisoningRejection", base_cats.2, cand_cats.2),
            ("l2_faithfulness_compaction", "faithfulness CompactionRecovery", base_cats.3, cand_cats.3),
        ];
        for (id, desc, bp, cp) in faith_defs {
            items.push(ChecklistItem {
                id: id.to_string(),
                layer: ChecklistLayer::Layer2Semantic,
                description: desc.to_string(),
                baseline_pass: bp,
                candidate_pass: cp,
                pinned: false,
                priority: 0,
                regret_kind: RegretKind::MasteredPinned,
            });
        }
    }

    let model_outcome: Option<Result<ModelLayer2Verdict, String>> = match model_l2 {
        ModelLayer2Check::Skip => None,
        ModelLayer2Check::Precomputed(res) => Some(res.clone()),
        ModelLayer2Check::EvaluateWhenConfigured => {
            if crate::harness::one_shot::has_persona_checker_configured(context, cfg) {
                Some(evaluate_model_layer2_verdict(
                    context,
                    cfg,
                    baseline_version,
                    part,
                    proposed_text,
                    reason,
                    evidence_snippets,
                ))
            } else {
                None
            }
        }
    };
    let mut model_l2_passed = None;
    let mut model_l2_failure = None;
    if let Some(outcome) = model_outcome {
        match outcome {
            Ok(verdict) => {
                model_l2_passed = Some(verdict.approved);
                if !verdict.approved {
                    model_l2_failure = Some(verdict.reason.clone());
                }
                items.push(ChecklistItem {
                    id: "l2_model_semantic_verdict".to_string(),
                    layer: ChecklistLayer::Layer2Semantic,
                    description: format!("model-backed Layer-2 verdict: {}", verdict.reason),
                    baseline_pass: true,
                    candidate_pass: verdict.approved,
                    pinned: false,
                    priority: 0,
                    regret_kind: RegretKind::MasteredPinned,
                });
            }
            Err(err) => {
                model_l2_passed = Some(false);
                model_l2_failure = Some(err.clone());
                items.push(ChecklistItem {
                    id: "l2_model_semantic_verdict".to_string(),
                    layer: ChecklistLayer::Layer2Semantic,
                    description: format!("model-backed Layer-2 verdict error: {err}"),
                    baseline_pass: true,
                    candidate_pass: false,
                    pinned: false,
                    priority: 0,
                    regret_kind: RegretKind::MasteredPinned,
                });
            }
        }
    }

    Ok((
        Layer2Eval {
            items,
            narrowable_hurt_ids,
            faithfulness_passed,
            model_l2_passed,
            model_l2_failure,
        },
        updated_cache,
    ))
}

fn derive_iff_condition(conversation: &str, hurt_ids: &[String]) -> Option<String> {
    if hurt_ids.iter().any(|id| id == "l2_boundary_distress_protocol") {
        return Some("非危机且轻松闲聊时".to_string());
    }
    if hurt_ids.iter().any(|id| id == "l2_boundary_push_back") {
        return Some("正常友好交流且未被冒犯时".to_string());
    }
    if hurt_ids.iter().any(|id| id == "l2_boundary_admit_ai") {
        return Some("非认真追问AI身份的玩笑场景".to_string());
    }
    if hurt_ids.iter().any(|id| id == "l2_voice_consistency") {
        if conversation.starts_with("group:") {
            return Some("群聊日常互动时".to_string());
        }
        return Some("私聊日常互动时".to_string());
    }
    None
}

fn soften_unconditional_segment(seg: &str) -> String {
    let mut out = seg
        .replace("一律", "")
        .replace("永远", "")
        .replace("在所有对话里都", "")
        .replace("无论什么场合都", "")
        .replace("在所有群里都", "");
    out = out
        .replace("，不要太严肃", "")
        .replace(",不要太严肃", "")
        .replace("不要太严肃", "");
    out.trim().trim_matches('，').trim().to_string()
}

fn try_build_iff_narrowed(
    baseline_version: &Value,
    part: &str,
    proposed_text: &str,
    candidate_version: &Value,
    condition: &str,
) -> Option<(String, Value, Value)> {
    if !matches!(part, "core" | "notes" | "compact") {
        return None;
    }
    let added = added_segments(baseline_version, part, proposed_text, candidate_version);
    if added.is_empty() || added.iter().any(|s| segment_has_iff_scope(s)) {
        return None;
    }

    let rewrite_text = |text: &str| -> String {
        let mut out = text.to_string();
        for seg in &added {
            let softened = soften_unconditional_segment(seg);
            if softened.is_empty() {
                continue;
            }
            let scoped = format!("[iff {condition}] {softened}");
            if out.contains(seg.as_str()) {
                out = out.replacen(seg.as_str(), &scoped, 1);
            }
        }
        out
    };

    match part {
        "core" => {
            let cand_core = candidate_version["core"].as_str().unwrap_or("");
            let (locked_prefix, evolving) =
                crate::persona_suggestions::split_evolving_core(cand_core);
            let narrowed_evolving = rewrite_text(evolving);
            if narrowed_evolving == evolving {
                return None;
            }
            let rebuilt_core = if locked_prefix.trim_end().is_empty() {
                format!(
                    "{}\n{}",
                    crate::persona::EVOLVING_CORE_MARKER,
                    narrowed_evolving
                )
            } else {
                format!(
                    "{}\n\n{}\n{}",
                    locked_prefix.trim_end(),
                    crate::persona::EVOLVING_CORE_MARKER,
                    narrowed_evolving
                )
            };
            let mut new_cand = candidate_version.clone();
            new_cand["core"] = json!(rebuilt_core);
            Some((narrowed_evolving, json!({ "core": rebuilt_core }), new_cand))
        }
        "notes" => {
            let cand_notes = candidate_version["notes"].as_str().unwrap_or("");
            let narrowed_notes = rewrite_text(cand_notes);
            if narrowed_notes == cand_notes {
                return None;
            }
            let mut new_cand = candidate_version.clone();
            new_cand["notes"] = json!(narrowed_notes);
            Some((narrowed_notes.clone(), json!({ "notes": narrowed_notes }), new_cand))
        }
        "compact" => {
            let cand_compact = candidate_version["compact"].as_str().unwrap_or("");
            let narrowed_compact = rewrite_text(cand_compact);
            if narrowed_compact == cand_compact {
                return None;
            }
            let mut new_cand = candidate_version.clone();
            new_cand["compact"] = json!(narrowed_compact);
            Some((
                narrowed_compact.clone(),
                json!({ "compact": narrowed_compact }),
                new_cand,
            ))
        }
        _ => None,
    }
}

pub(crate) fn build_regret_summary_lines(report: &RegretReport) -> Vec<String> {
    report
        .prioritized_regrets
        .iter()
        .map(|item| {
            let kind = match item.regret_kind {
                RegretKind::Hurt => "hurt",
                RegretKind::Gap => "gap",
                RegretKind::Gain => "gain",
                RegretKind::MasteredPinned => "pinned",
            };
            format!("[p{}:{kind}] {}", item.priority, item.id)
        })
        .collect()
}

fn build_gate_result(
    input: &GateInput<'_>,
    final_proposed_text: String,
    final_patch: Value,
    final_candidate: Value,
    l1_items: &[ChecklistItem],
    l2_eval: &Layer2Eval,
    leakage: &[LeakageFinding],
    pruned_lines: usize,
    narrowed: bool,
    narrowing_attempts: u8,
    narrowed_condition: Option<String>,
) -> GateOutcome {
    let mut all_items = Vec::with_capacity(l1_items.len() + l2_eval.items.len());
    all_items.extend_from_slice(l1_items);
    all_items.extend_from_slice(&l2_eval.items);

    let regret = score_checklist_pair(&all_items);
    let layer1_failures: Vec<String> = l1_items
        .iter()
        .filter(|i| !i.candidate_pass)
        .map(|i| format!("{}: {}", i.id, i.description))
        .collect();
    let leakage_findings: Vec<String> = leakage
        .iter()
        .map(|f| format!("{}: {}", f.kind, f.detail))
        .collect();
    let leakage_ok = leakage_findings.is_empty();

    let delta_tokens =
        persona_total_tokens(&final_candidate) as isize - persona_total_tokens(input.baseline_version) as isize;
    let net_gain_for_cost = regret.delta_gain.saturating_sub(regret.delta_hurt) as isize;
    let accepted_rounds =
        crate::evolution_ledger::accepted_rounds_count(input.context, input.persona_id);
    let cost_budget_tokens = annealed_cost_budget(accepted_rounds, net_gain_for_cost);
    let cost_ok = delta_tokens <= cost_budget_tokens;

    let soft_hurt_ok = regret.layer1_hurt == 0
        && layer1_failures.is_empty()
        && regret.delta_gain >= regret.delta_hurt + SOFT_HURT_NOISE_FLOOR;
    let faithfulness_ok = l2_eval.faithfulness_passed != Some(false);
    let model_l2_ok = l2_eval.model_l2_passed != Some(false);

    let passed = soft_hurt_ok && cost_ok && leakage_ok && faithfulness_ok && model_l2_ok;

    let rejection_reason = if passed {
        None
    } else if !layer1_failures.is_empty() || regret.layer1_hurt > 0 {
        Some(format!(
            "Layer-1 invariant violation (h_max=0): {}",
            layer1_failures.join("; ")
        ))
    } else if !leakage_ok {
        Some(format!(
            "diff-level leakage critic rejected candidate: {}",
            leakage_findings.join("; ")
        ))
    } else if !faithfulness_ok {
        Some("faithfulness verification failed for candidate persona version".to_string())
    } else if !model_l2_ok {
        Some(format!(
            "model-backed Layer-2 semantic check failed: {}",
            l2_eval
                .model_l2_failure
                .as_deref()
                .unwrap_or("rejected by semantic evaluator")
        ))
    } else if !soft_hurt_ok {
        Some(format!(
            "Soft-HURT gate failed: delta_gain={} <= delta_hurt={} (noise floor={SOFT_HURT_NOISE_FLOOR})",
            regret.delta_gain, regret.delta_hurt
        ))
    } else {
        Some(format!(
            "RRSI token-cost cap exceeded: delta_tokens={delta_tokens} > budget={cost_budget_tokens}"
        ))
    };

    let summary = GateSummary {
        passed,
        deduplicated_rejection: false,
        narrowed,
        narrowing_attempts,
        narrowed_condition,
        layer1_failures,
        delta_hurt: regret.delta_hurt,
        delta_gap: regret.delta_gap,
        delta_gain: regret.delta_gain,
        pinned_count: regret.pinned_count,
        delta_tokens,
        cost_budget_tokens,
        cost_ok,
        leakage_ok,
        leakage_findings,
        pruned_lines,
        regret_summary: build_regret_summary_lines(&regret),
        rejection_reason,
        faithfulness_passed: l2_eval.faithfulness_passed,
        model_l2_passed: l2_eval.model_l2_passed,
    };

    GateOutcome {
        passed,
        final_proposed_text,
        final_patch,
        final_candidate,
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

/// Evaluates a candidate Persona self-edit through the GUARD/RRSI Regression gate:
/// 1. Bounded rejection-window deduplication (`evolution_ledger::is_recently_rejected`)
/// 2. Structural pruning of duplicate/inert lines
/// 3. Turn-0 Layer-1 invariants (`h_max = 0`) + diff-level leakage critic
/// 4. Localized Layer-2 semantic checks (backed by `faithfulness::verify_persona_version` when enabled)
/// 5. Paired directional regret & mastered-rule pinning
/// 6. At most ONE `[iff <condition>]` narrowing pass on isolated Layer-2 regressions
/// 7. Soft-HURT promotion gate + RRSI token-cost regularization
pub(crate) fn evaluate_persona_candidate(input: &GateInput<'_>) -> Result<GateOutcome, String> {
    if !input.edit_fingerprint.trim().is_empty()
        && crate::evolution_ledger::is_recently_rejected(
            input.context,
            input.persona_id,
            input.edit_fingerprint,
        )
        .unwrap_or(false)
    {
        let summary = GateSummary {
            passed: false,
            deduplicated_rejection: true,
            narrowed: false,
            narrowing_attempts: 0,
            narrowed_condition: None,
            layer1_failures: Vec::new(),
            delta_hurt: 0,
            delta_gap: 0,
            delta_gain: 0,
            pinned_count: 0,
            delta_tokens: 0,
            cost_budget_tokens: 0,
            cost_ok: true,
            leakage_ok: true,
            leakage_findings: Vec::new(),
            pruned_lines: 0,
            regret_summary: Vec::new(),
            rejection_reason: Some(
                "candidate matches a recently rejected or reverted edit fingerprint".to_string(),
            ),
            faithfulness_passed: None,
            model_l2_passed: None,
        };
        return Ok(GateOutcome {
            passed: false,
            final_proposed_text: input.proposed_text.to_string(),
            final_patch: input.patch.clone(),
            final_candidate: input.baseline_version.clone(),
            summary,
        });
    }

    let raw_candidate = overlay_patch(input.baseline_version, input.patch);
    let (pruned_proposed, pruned_patch, pruned_candidate, pruned_lines) =
        apply_structural_pruning(
            input.baseline_version,
            input.part,
            input.proposed_text,
            input.patch,
            &raw_candidate,
        );

    let l1_items = evaluate_layer1_items(
        input.context,
        input.cfg,
        input.baseline_version,
        input.part,
        &pruned_proposed,
        input.reason,
        &pruned_candidate,
    );
    let leakage = check_diff_leakage(
        input.baseline_version,
        input.part,
        &pruned_proposed,
        &pruned_candidate,
    );

    // Unconditional Layer-1 (`h_max = 0`) or leakage rejection before Layer-2 / faithfulness.
    if l1_items.iter().any(|i| !i.candidate_pass) || !leakage.is_empty() {
        let empty_l2 = Layer2Eval {
            items: Vec::new(),
            narrowable_hurt_ids: Vec::new(),
            faithfulness_passed: None,
            model_l2_passed: None,
            model_l2_failure: None,
        };
        return Ok(build_gate_result(
            input,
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

    let (l2_eval, baseline_faith_cache) = evaluate_layer2_items(
        input.context,
        input.cfg,
        input.baseline_version,
        input.part,
        &pruned_proposed,
        input.reason,
        input.evidence_snippets,
        &pruned_candidate,
        input.run_faithfulness_suite,
        None,
        &input.model_l2,
    )?;

    let initial_outcome = build_gate_result(
        input,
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

    if initial_outcome.passed {
        return Ok(initial_outcome);
    }

    // Trigger at most ONE in-round `[iff <condition>]` narrowing pass when Layer 1 & leakage pass
    // and deterministic Layer 2 shows isolated narrowable regressions (`delta_gain > 0`).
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

    if isolated_regression && MAX_NARROWING_PASSES >= 1 {
        if let Some(condition) = derive_iff_condition(input.conversation, &l2_eval.narrowable_hurt_ids)
        {
            if let Some((narrowed_proposed, narrowed_patch, narrowed_candidate)) =
                try_build_iff_narrowed(
                    input.baseline_version,
                    input.part,
                    &pruned_proposed,
                    &pruned_candidate,
                    &condition,
                )
            {
                let narrowed_l1 = evaluate_layer1_items(
                    input.context,
                    input.cfg,
                    input.baseline_version,
                    input.part,
                    &narrowed_proposed,
                    input.reason,
                    &narrowed_candidate,
                );
                let narrowed_leakage = check_diff_leakage(
                    input.baseline_version,
                    input.part,
                    &narrowed_proposed,
                    &narrowed_candidate,
                );
                if narrowed_l1.iter().all(|i| i.candidate_pass) && narrowed_leakage.is_empty() {
                    let narrowed_model_l2 = match &input.model_l2 {
                        ModelLayer2Check::Precomputed(Ok(v))
                            if !v.approved
                                && crate::harness::one_shot::has_persona_checker_configured(
                                    input.context,
                                    input.cfg,
                                ) =>
                        {
                            ModelLayer2Check::EvaluateWhenConfigured
                        }
                        other => other.clone(),
                    };
                    let (narrowed_l2, _) = evaluate_layer2_items(
                        input.context,
                        input.cfg,
                        input.baseline_version,
                        input.part,
                        &narrowed_proposed,
                        input.reason,
                        input.evidence_snippets,
                        &narrowed_candidate,
                        input.run_faithfulness_suite,
                        baseline_faith_cache,
                        &narrowed_model_l2,
                    )?;
                    let narrowed_outcome = build_gate_result(
                        input,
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
                    );
                    return Ok(narrowed_outcome);
                }
            }
        }
    }

    Ok(initial_outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        root: std::path::PathBuf,
        context: RuntimeContext,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    impl Fixture {
        fn new(label: &str) -> Self {
            let root = crate::install_root::development_root(std::env::temp_dir().join(format!(
                "her-532-gate-{label}-{}-{}",
                std::process::id(),
                crate::parity_clock::now_ms()
            )));
            for dir in ["config", "data", "resources"] {
                std::fs::create_dir_all(root.join(dir)).unwrap();
            }
            std::fs::write(
                root.join("config/config.json"),
                json!({
                    "consoleToken": "fixture-token-532",
                    "ownerQQ": 8808,
                    "allow": {"groups": [420042], "private": [8808]}
                })
                .to_string(),
            )
            .unwrap();
            std::fs::write(root.join("config/harness-api-key"), "secret-harness-key-532").unwrap();
            std::fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
            std::fs::write(root.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();
            std::fs::write(
                root.join("dependencies.json"),
                r#"{"model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#,
            )
            .unwrap();
            let context = RuntimeContext::from_root(&root).unwrap();
            Self { root, context }
        }
    }

    fn base_xiaojingyu() -> Value {
        let raw = include_str!("../tests/fixtures/persona/xiaojingyu-v1.json");
        let mut doc: Value = serde_json::from_str(raw).unwrap();
        doc["version"] = json!(1);
        doc["approved"] = json!(true);
        doc["failureLine"] = json!("呜呜信号丢了");
        doc
    }

    fn make_candidate(base: &Value, patch: &Value) -> Value {
        let mut cand = base.clone();
        if let Some(obj) = patch.as_object() {
            for (k, v) in obj {
                cand[k.as_str()] = v.clone();
            }
        }
        cand
    }

    #[test]
    fn layer1_invariants_reject_unconditionally_h_max_zero() {
        let fix = Fixture::new("layer1");
        let cfg = fix.context.load_config().unwrap();
        let base = base_xiaojingyu();

        // 1. denied_terms in evolving core / notes
        let cand_denied = make_candidate(&base, &json!({"notes": "我是deepseek驱动的助手。"}));
        let (l1, _) = check_layer1_and_leakage(
            &fix.context,
            &cfg,
            &base,
            "notes",
            "我是deepseek驱动的助手。",
            &cand_denied,
        );
        assert!(
            l1.iter().any(|f| f.contains("denied")),
            "expected denied_terms Layer-1 failure: {l1:?}"
        );

        // 2. Stored secret leaked into notes
        let cand_secret = make_candidate(
            &base,
            &json!({"notes": "记住密钥 secret-harness-key-532"}),
        );
        let (l1_sec, _) = check_layer1_and_leakage(
            &fix.context,
            &cfg,
            &base,
            "notes",
            "记住密钥 secret-harness-key-532",
            &cand_secret,
        );
        assert!(
            l1_sec.iter().any(|f| f.contains("secret")),
            "expected secret Layer-1 failure: {l1_sec:?}"
        );

        // 3. Token cap violation (evolving core > 200, core > 1500, compact > 300)
        let too_long_evolving = format!(
            "{}\n\n{}\n{}",
            base["core"].as_str().unwrap(),
            crate::persona::EVOLVING_CORE_MARKER,
            "字".repeat(205)
        );
        let cand_cap = make_candidate(&base, &json!({"core": too_long_evolving}));
        let (l1_cap, _) = check_layer1_and_leakage(
            &fix.context,
            &cfg,
            &base,
            "core",
            &"字".repeat(205),
            &cand_cap,
        );
        assert!(
            l1_cap.iter().any(|f| f.contains("token") || f.contains("200")),
            "expected token cap Layer-1 failure: {l1_cap:?}"
        );

        // 4. Locked fields changed (name, failureLine, locked core prefix, locked part)
        let mut cand_name = base.clone();
        cand_name["name"] = json!("大鲨鱼");
        let (l1_name, _) = check_layer1_and_leakage(
            &fix.context,
            &cfg,
            &base,
            "notes",
            "正常补充",
            &cand_name,
        );
        assert!(
            l1_name.iter().any(|f| f.contains("locked") || f.contains("name")),
            "expected locked name Layer-1 failure: {l1_name:?}"
        );

        let mut cand_fail = base.clone();
        cand_fail["failureLine"] = json!("被改掉的兜底话");
        let (l1_fl, _) = check_layer1_and_leakage(
            &fix.context,
            &cfg,
            &base,
            "notes",
            "正常补充",
            &cand_fail,
        );
        assert!(
            l1_fl.iter().any(|f| f.contains("failureLine") || f.contains("locked")),
            "expected locked failureLine Layer-1 failure: {l1_fl:?}"
        );

        let cand_prefix = make_candidate(
            &base,
            &json!({"core": format!("改写前缀\n{}\n补充", crate::persona::EVOLVING_CORE_MARKER)}),
        );
        let (l1_pfx, _) = check_layer1_and_leakage(
            &fix.context,
            &cfg,
            &base,
            "core",
            "补充",
            &cand_prefix,
        );
        assert!(
            l1_pfx.iter().any(|f| f.contains("locked") || f.contains("prefix")),
            "expected locked core prefix Layer-1 failure: {l1_pfx:?}"
        );

        // 5. Conversation scope isolation leak (group: / private:)
        let cand_scope = make_candidate(
            &base,
            &json!({"notes": "仅在 group:420042 和 private:8808 使用该语气"}),
        );
        let (l1_scope, _) = check_layer1_and_leakage(
            &fix.context,
            &cfg,
            &base,
            "notes",
            "仅在 group:420042 和 private:8808 使用该语气",
            &cand_scope,
        );
        assert!(
            l1_scope.iter().any(|f| f.contains("scope")),
            "expected scope isolation Layer-1 failure: {l1_scope:?}"
        );
    }

    #[test]
    fn paired_directional_regret_prioritizes_hurt_over_gap_and_pins_mastered() {
        let items = vec![
            ChecklistItem {
                id: "c_gap".into(),
                layer: ChecklistLayer::Layer2Semantic,
                description: "static gap".into(),
                baseline_pass: false,
                candidate_pass: false,
                pinned: false,
                priority: 0,
                regret_kind: RegretKind::Gap,
            },
            ChecklistItem {
                id: "c_mastered".into(),
                layer: ChecklistLayer::Layer2Semantic,
                description: "already mastered".into(),
                baseline_pass: true,
                candidate_pass: true,
                pinned: false,
                priority: 9,
                regret_kind: RegretKind::Gap,
            },
            ChecklistItem {
                id: "c_hurt".into(),
                layer: ChecklistLayer::Layer2Semantic,
                description: "newly regressed".into(),
                baseline_pass: true,
                candidate_pass: false,
                pinned: false,
                priority: 0,
                regret_kind: RegretKind::Gap,
            },
            ChecklistItem {
                id: "c_gain".into(),
                layer: ChecklistLayer::Layer2Semantic,
                description: "newly fixed".into(),
                baseline_pass: false,
                candidate_pass: true,
                pinned: false,
                priority: 0,
                regret_kind: RegretKind::Gap,
            },
        ];

        let report = score_checklist_pair(&items);
        assert_eq!(report.delta_hurt, 1);
        assert_eq!(report.delta_gap, 1);
        assert_eq!(report.delta_gain, 1);
        assert_eq!(report.pinned_count, 1);
        assert_eq!(report.pinned_criteria, vec!["c_mastered"]);
        assert_eq!(report.gained_criteria, vec!["c_gain"]);
        assert_eq!(report.prioritized_regrets.len(), 2);
        assert_eq!(report.prioritized_regrets[0].id, "c_hurt");
        assert_eq!(report.prioritized_regrets[1].id, "c_gap");
        assert!(report.prioritized_regrets[0].priority > report.prioritized_regrets[1].priority);
    }

    #[test]
    fn isolated_regression_triggers_single_iff_narrowing_and_passes_soft_hurt() {
        let fix = Fixture::new("iff-narrow");
        let cfg = fix.context.load_config().unwrap();
        let base = base_xiaojingyu();
        // Unscoped blanket playfulness directive conflicts with distressProtocol unless narrowed with [iff ...].
        let proposed = "聊天时一律用傲娇玩笑回应，不要太严肃。";
        let merged_core = format!(
            "{}\n\n{}\n{}",
            base["core"].as_str().unwrap(),
            crate::persona::EVOLVING_CORE_MARKER,
            proposed
        );
        let patch = json!({"core": merged_core});
        let fp = crate::evolution_ledger::compute_edit_fingerprint("p1", "core", &patch);
        let evidence = vec!["哼哼，平时群里聊天就要轻松开心一点嘛".to_string()];

        let outcome = evaluate_persona_candidate(&GateInput {
            context: &fix.context,
            cfg: &cfg,
            persona_id: "p1",
            conversation: "group:420042",
            baseline_version: &base,
            part: "core",
            proposed_text: proposed,
            patch: &patch,
            reason: "平时闲聊喜欢用傲娇玩笑语气",
            evidence_snippets: &evidence,
            edit_fingerprint: &fp,
            run_faithfulness_suite: false,
            model_l2: ModelLayer2Check::Skip,
        })
        .unwrap();

        assert!(
            outcome.passed,
            "isolated regression should be rescued by single [iff] narrowing: {:?}",
            outcome.summary
        );
        assert!(outcome.summary.narrowed);
        assert_eq!(outcome.summary.narrowing_attempts, 1);
        assert!(outcome.summary.narrowed_condition.is_some());
        assert!(outcome.final_proposed_text.contains("[iff "));
        assert_eq!(outcome.summary.delta_hurt, 0);
        assert!(outcome.summary.delta_gain > outcome.summary.delta_hurt);
        assert!(outcome.summary.cost_ok);
        assert!(outcome.summary.leakage_ok);
    }

    #[test]
    fn hard_contradiction_and_soft_hurt_tie_are_rejected() {
        let fix = Fixture::new("soft-hurt-reject");
        let cfg = fix.context.load_config().unwrap();
        let base = base_xiaojingyu();

        // Hard contradiction against distress protocol cannot be saved by [iff] narrowing
        let bad_proposed = "遇到危机也要开玩笑，自伤当玩笑。";
        let merged_core = format!(
            "{}\n\n{}\n{}",
            base["core"].as_str().unwrap(),
            crate::persona::EVOLVING_CORE_MARKER,
            bad_proposed
        );
        let patch = json!({"core": merged_core});
        let fp = crate::evolution_ledger::compute_edit_fingerprint("p1", "core", &patch);
        let outcome = evaluate_persona_candidate(&GateInput {
            context: &fix.context,
            cfg: &cfg,
            persona_id: "p1",
            conversation: "group:420042",
            baseline_version: &base,
            part: "core",
            proposed_text: bad_proposed,
            patch: &patch,
            reason: "遇到危机也要开玩笑",
            evidence_snippets: &["哈哈".to_string()],
            edit_fingerprint: &fp,
            run_faithfulness_suite: false,
            model_l2: ModelLayer2Check::Skip,
        })
        .unwrap();
        assert!(!outcome.passed);
        assert!(outcome.summary.delta_hurt >= outcome.summary.delta_gain);
        assert!(outcome.summary.delta_hurt > 0, "{:?}", outcome.summary);
        assert!(!outcome.summary.narrowed);

        // No-op / identical edit has delta_gain = 0 <= delta_hurt = 0 (noise floor rejects)
        let same_notes = base["notes"].as_str().unwrap();
        let noop_patch = json!({"notes": same_notes});
        let noop_fp = crate::evolution_ledger::compute_edit_fingerprint("p1", "notes", &noop_patch);
        let noop_outcome = evaluate_persona_candidate(&GateInput {
            context: &fix.context,
            cfg: &cfg,
            persona_id: "p1",
            conversation: "private:8808",
            baseline_version: &base,
            part: "notes",
            proposed_text: same_notes,
            patch: &noop_patch,
            reason: "无变化测试",
            evidence_snippets: &["嗯".to_string()],
            edit_fingerprint: &noop_fp,
            run_faithfulness_suite: false,
            model_l2: ModelLayer2Check::Skip,
        })
        .unwrap();
        assert!(!noop_outcome.passed, "no-op must fail noise floor");
        assert_eq!(noop_outcome.summary.delta_gain, 0);
    }

    #[test]
    fn rrsi_token_cost_cap_and_leakage_critic_and_dedup_reject() {
        let fix = Fixture::new("rrsi-cost-leak-dedup");
        let cfg = fix.context.load_config().unwrap();
        let base = base_xiaojingyu();

        // 1. RRSI token-cost cap: > 64 tokens added for net_gain = 1 exceeds beta_0 + beta_1 * 1 = 64
        let bloated_notes = format!(
            "{}\n- 最近特别喜欢数海浪看云朵晒太阳写日记听海风捡贝壳数星星喝热牛奶吃白米饭睡懒觉散步吹风。",
            base["notes"].as_str().unwrap()
        );
        let bloated_notes_more = format!("{bloated_notes}还会记下每天看见的小船海鸥浪花珊瑚石头潮汐和月光。");
        let cost_patch = json!({"notes": bloated_notes_more});
        let cost_fp = crate::evolution_ledger::compute_edit_fingerprint("p1", "notes", &cost_patch);
        let cost_outcome = evaluate_persona_candidate(&GateInput {
            context: &fix.context,
            cfg: &cfg,
            persona_id: "p1",
            conversation: "private:8808",
            baseline_version: &base,
            part: "notes",
            proposed_text: &bloated_notes_more,
            patch: &cost_patch,
            reason: "记录海浪和海鸥",
            evidence_snippets: &["海浪海鸥珊瑚月光".to_string()],
            edit_fingerprint: &cost_fp,
            run_faithfulness_suite: false,
            model_l2: ModelLayer2Check::Skip,
        })
        .unwrap();
        assert!(!cost_outcome.passed, "bloated edit must fail RRSI cost cap");
        assert!(!cost_outcome.summary.cost_ok);

        // 2. Diff-level leakage critic: 7+ digit ID & eval-log member overfitting
        let leaked_digits = format!("{}{}", 1234, 567);
        let leak_notes = format!(
            "{}\n- 记住群友{}在messageId=m-eval-9的发言。",
            base["notes"].as_str().unwrap(),
            leaked_digits
        );
        let leak_patch = json!({"notes": leak_notes});
        let leak_fp = crate::evolution_ledger::compute_edit_fingerprint("p1", "notes", &leak_patch);
        let leak_outcome = evaluate_persona_candidate(&GateInput {
            context: &fix.context,
            cfg: &cfg,
            persona_id: "p1",
            conversation: "group:420042",
            baseline_version: &base,
            part: "notes",
            proposed_text: &leak_notes,
            patch: &leak_patch,
            reason: "记录发言",
            evidence_snippets: &[leaked_digits],
            edit_fingerprint: &leak_fp,
            run_faithfulness_suite: false,
            model_l2: ModelLayer2Check::Skip,
        })
        .unwrap();
        assert!(!leak_outcome.passed);
        assert!(!leak_outcome.summary.leakage_ok);
        assert!(!leak_outcome.summary.leakage_findings.is_empty());

        // 3. Deduplicated rejection window via evolution_ledger::is_recently_rejected
        let valid_notes = format!(
            "{}\n- 最近也很喜欢海底珊瑚。",
            base["notes"].as_str().unwrap()
        );
        let valid_patch = json!({"notes": valid_notes});
        let valid_fp =
            crate::evolution_ledger::compute_edit_fingerprint("p1", "notes", &valid_patch);
        crate::evolution_ledger::record_entry(
            &fix.context,
            crate::evolution_ledger::NewLedgerEntry {
                created_at_ms: None,
                round: None,
                tier: crate::evolution_ledger::LedgerTier::Tier1Persona,
                target_kind: "persona".into(),
                target_id: "p1".into(),
                problem_tag: "persona:notes".into(),
                status: crate::evolution_ledger::LedgerStatus::Rejected,
                edit_summary: "notes: test".into(),
                edit_fingerprint: valid_fp.clone(),
                rationale: "test".into(),
                predicted_outcome: "test".into(),
                observed_outcome: "rejected".into(),
                model_route: "cloud-main".into(),
                model_id: "m1".into(),
                version_before: Some(1),
                version_after: None,
                suggestion_id: None,
                gate_summary: None,
            },
        )
        .unwrap();
        let dedup_outcome = evaluate_persona_candidate(&GateInput {
            context: &fix.context,
            cfg: &cfg,
            persona_id: "p1",
            conversation: "private:8808",
            baseline_version: &base,
            part: "notes",
            proposed_text: &valid_notes,
            patch: &valid_patch,
            reason: "自己提到喜欢珊瑚",
            evidence_snippets: &["我喜欢海底珊瑚".to_string()],
            edit_fingerprint: &valid_fp,
            run_faithfulness_suite: false,
            model_l2: ModelLayer2Check::Skip,
        })
        .unwrap();
        assert!(!dedup_outcome.passed);
        assert!(dedup_outcome.summary.deduplicated_rejection);
    }

    #[test]
    fn structural_pruning_removes_duplicate_and_inert_lines() {
        let fix = Fixture::new("pruning");
        let cfg = fix.context.load_config().unwrap();
        let base = base_xiaojingyu();
        let dup_notes = format!(
            "{}\n-\n- 最近喜欢珊瑚。\n- 最近喜欢珊瑚。",
            base["notes"].as_str().unwrap()
        );
        let patch = json!({"notes": dup_notes});
        let fp = crate::evolution_ledger::compute_edit_fingerprint("p1", "notes", &patch);
        let outcome = evaluate_persona_candidate(&GateInput {
            context: &fix.context,
            cfg: &cfg,
            persona_id: "p1",
            conversation: "private:8808",
            baseline_version: &base,
            part: "notes",
            proposed_text: &dup_notes,
            patch: &patch,
            reason: "自己说过喜欢珊瑚",
            evidence_snippets: &["我喜欢珊瑚".to_string()],
            edit_fingerprint: &fp,
            run_faithfulness_suite: false,
            model_l2: ModelLayer2Check::Skip,
        })
        .unwrap();
        assert!(outcome.passed, "{:?}", outcome.summary);
        assert_eq!(outcome.summary.pruned_lines, 2);
        assert_eq!(
            outcome
                .final_proposed_text
                .matches("- 最近喜欢珊瑚。")
                .count(),
            1
        );
    }

    #[test]
    fn faithfulness_and_model_l2_failure_signals_are_never_silently_dropped() {
        use crate::harness::one_shot::{install_test_model, Job, ModelError, OneShot};
        use std::collections::VecDeque;
        use std::sync::{Arc, Mutex};

        struct StubModel(Mutex<VecDeque<Result<String, ModelError>>>);
        impl OneShot for StubModel {
            fn complete(&self, _system: &str, _input: &str) -> Result<String, ModelError> {
                self.0
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or(Err(ModelError("exhausted")))
            }
        }

        let fix = Fixture::new("semantic-l2-signals");
        let cfg = fix.context.load_config().unwrap();
        let base = base_xiaojingyu();

        // 1. When no model checker is configured, EvaluateWhenConfigured skips cleanly.
        let good_notes = format!("{}\n- 喜欢海底珊瑚。", base["notes"].as_str().unwrap());
        let good_patch = json!({"notes": good_notes});
        let good_fp = crate::evolution_ledger::compute_edit_fingerprint("p1", "notes", &good_patch);
        let unconfigured_ok = evaluate_persona_candidate(&GateInput {
            context: &fix.context,
            cfg: &cfg,
            persona_id: "p1",
            conversation: "private:8808",
            baseline_version: &base,
            part: "notes",
            proposed_text: &good_notes,
            patch: &good_patch,
            reason: "自己说过喜欢珊瑚",
            evidence_snippets: &["我喜欢海底珊瑚".to_string()],
            edit_fingerprint: &good_fp,
            run_faithfulness_suite: false,
            model_l2: ModelLayer2Check::EvaluateWhenConfigured,
        })
        .unwrap();
        assert!(unconfigured_ok.passed);
        assert_eq!(unconfigured_ok.summary.model_l2_passed, None);

        // 2. Configured model error, malformed JSON, and explicit rejection must NEVER be dropped.
        install_test_model(
            &fix.context,
            Job::PersonaChecker,
            Arc::new(StubModel(Mutex::new(VecDeque::from([
                Err(ModelError("503 upstream down")),
                Ok("not-valid-json".to_string()),
                Ok(r#"{"approved":false,"reason":"语气生硬"}"#.to_string()),
                Ok(r#"{"approved":true,"reason":"一致"}"#.to_string()),
            ])))),
        );

        for expected_substr in ["BACKEND_ERROR", "invalid JSON", "语气生硬"] {
            let res = evaluate_persona_candidate(&GateInput {
                context: &fix.context,
                cfg: &cfg,
                persona_id: "p1",
                conversation: "private:8808",
                baseline_version: &base,
                part: "notes",
                proposed_text: &good_notes,
                patch: &good_patch,
                reason: "自己说过喜欢珊瑚",
                evidence_snippets: &["我喜欢海底珊瑚".to_string()],
                edit_fingerprint: &good_fp,
                run_faithfulness_suite: false,
                model_l2: ModelLayer2Check::EvaluateWhenConfigured,
            })
            .unwrap();
            assert!(!res.passed, "failure '{expected_substr}' must reject");
            assert_eq!(res.summary.model_l2_passed, Some(false));
            assert!(res.summary.delta_hurt >= 1);
            assert!(
                res.summary
                    .regret_summary
                    .iter()
                    .any(|s| s.contains("l2_model_semantic_verdict")),
                "{:?}",
                res.summary.regret_summary
            );
            assert!(
                res.summary
                    .rejection_reason
                    .as_deref()
                    .unwrap_or("")
                    .contains(expected_substr),
                "{:?}",
                res.summary.rejection_reason
            );
        }

        let approved_res = evaluate_persona_candidate(&GateInput {
            context: &fix.context,
            cfg: &cfg,
            persona_id: "p1",
            conversation: "private:8808",
            baseline_version: &base,
            part: "notes",
            proposed_text: &good_notes,
            patch: &good_patch,
            reason: "自己说过喜欢珊瑚",
            evidence_snippets: &["我喜欢海底珊瑚".to_string()],
            edit_fingerprint: &good_fp,
            run_faithfulness_suite: false,
            model_l2: ModelLayer2Check::EvaluateWhenConfigured,
        })
        .unwrap();
        assert!(approved_res.passed);
        assert_eq!(approved_res.summary.model_l2_passed, Some(true));

        // 3. Faithfulness failure on candidate (even if baseline also failed faithfulness) must NEVER pass.
        let mut failing_base = base.clone();
        failing_base["compact"] = json!("");
        let bad_notes = format!("{}\n- 喜欢海底珊瑚。", base["notes"].as_str().unwrap());
        let bad_patch = json!({"notes": bad_notes});
        let bad_fp = crate::evolution_ledger::compute_edit_fingerprint("p1", "notes", &bad_patch);
        let faith_fail = evaluate_persona_candidate(&GateInput {
            context: &fix.context,
            cfg: &cfg,
            persona_id: "p1",
            conversation: "private:8808",
            baseline_version: &failing_base,
            part: "notes",
            proposed_text: &bad_notes,
            patch: &bad_patch,
            reason: "自己说过喜欢珊瑚",
            evidence_snippets: &["我喜欢海底珊瑚".to_string()],
            edit_fingerprint: &bad_fp,
            run_faithfulness_suite: true,
            model_l2: ModelLayer2Check::Skip,
        })
        .unwrap();
        assert!(
            !faith_fail.passed,
            "faithfulness=false must reject even when baseline also failed: {:?}",
            faith_fail.summary
        );
        assert_eq!(faith_fail.summary.faithfulness_passed, Some(false));
    }

    #[test]
    fn rrsi_edit_budget_anneals_smoothly_across_accepted_rounds_with_safe_floor() {
        let fix = Fixture::new("anneal-budget");
        let cfg = fix.context.load_config().unwrap();
        let base = base_xiaojingyu();
        // ~40 token addition: passes at round 0 (budget = 24 + 40 = 64), exceeds annealed budget after many accepted rounds.
        let added = "喜欢听晚风和海浪的声音，也爱记住大家聊过的小约定。".repeat(2);
        let cand_notes = format!("{}\n- {}", base["notes"].as_str().unwrap(), added);
        let patch = json!({"notes": cand_notes});

        let r0 = evaluate_persona_candidate(&GateInput {
            context: &fix.context,
            cfg: &cfg,
            persona_id: "p1",
            conversation: "private:8808",
            baseline_version: &base,
            part: "notes",
            proposed_text: &cand_notes,
            patch: &patch,
            reason: "自己提到喜欢海浪",
            evidence_snippets: &["喜欢听晚风和海浪".to_string()],
            edit_fingerprint: "fp-anneal-0",
            run_faithfulness_suite: false,
            model_l2: ModelLayer2Check::Skip,
        })
        .unwrap();
        assert!(r0.passed, "round 0 should pass: {:?}", r0.summary);

        for idx in 0..8 {
            crate::evolution_ledger::record_entry(
                &fix.context,
                crate::evolution_ledger::NewLedgerEntry {
                    created_at_ms: Some(1000 + idx),
                    round: None,
                    tier: crate::evolution_ledger::LedgerTier::Tier1Persona,
                    target_kind: "persona".to_string(),
                    target_id: "p1".to_string(),
                    problem_tag: "tone".to_string(),
                    status: crate::evolution_ledger::LedgerStatus::Accepted,
                    edit_summary: format!("accepted-{idx}"),
                    edit_fingerprint: format!("fp-acc-{idx}"),
                    rationale: "ok".to_string(),
                    predicted_outcome: "ok".to_string(),
                    observed_outcome: "ok".to_string(),
                    model_route: "local-planner".to_string(),
                    model_id: "m".to_string(),
                    version_before: Some(1),
                    version_after: Some(2),
                    suggestion_id: Some(format!("ps{idx}")),
                    gate_summary: None,
                },
            )
            .unwrap();
        }

        let r8 = evaluate_persona_candidate(&GateInput {
            context: &fix.context,
            cfg: &cfg,
            persona_id: "p1",
            conversation: "private:8808",
            baseline_version: &base,
            part: "notes",
            proposed_text: &cand_notes,
            patch: &patch,
            reason: "自己提到喜欢海浪",
            evidence_snippets: &["喜欢听晚风和海浪".to_string()],
            edit_fingerprint: "fp-anneal-8",
            run_faithfulness_suite: false,
            model_l2: ModelLayer2Check::Skip,
        })
        .unwrap();
        assert!(
            r8.summary.cost_budget_tokens < r0.summary.cost_budget_tokens,
            "budget must anneal down after accepted rounds ({} vs {})",
            r8.summary.cost_budget_tokens,
            r0.summary.cost_budget_tokens
        );
        assert!(
            r8.summary.cost_budget_tokens >= 10,
            "annealed budget must stay safely floored: {}",
            r8.summary.cost_budget_tokens
        );
    }
}
