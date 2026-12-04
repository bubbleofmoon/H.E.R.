//! Tier 2 offline Playbook proposals (`prompt.mode.*`, `prompt.*`, `digest.prompt`) with
//! Regression gate evaluation, Evolution ledger provenance, hard Tier 3 refusal + audit,
//! unconditional local-only egress enforcement for real `Eval set` inputs, owner approval-only
//! activation, and one-step rollback (Track 11 #534, ADR 0013).
//!
//! Leaf lock order:
//! `locks/social-v2.lock` -> `locks/authority.lock` -> `locks/settings-store.lock`
//! `locks/playbooks.lock` is a strict **leaf lock**: NEVER acquire `social-v2.lock`,
//! `authority.lock`, `settings-store.lock`, `evolution-ledger.lock`, or perform `.await` / model
//! calls while holding `locks/playbooks.lock`.

use crate::console_front::AdminCaller;
use crate::evolution_ledger::{
    self, compute_edit_fingerprint, normalize_problem_tag, LedgerStatus, LedgerTier, NewLedgerEntry,
};
use crate::regression_gate::{
    build_regret_summary_lines, contains_red_line_tamper, contains_scope_key,
    find_digit_runs_7plus, gate_summary_json, has_eval_log_overfitting, score_checklist_pair,
    ChecklistItem, ChecklistLayer, GateSummary, RegretKind, SOFT_HURT_NOISE_FLOOR,
};
use crate::runtime::{RuntimeArea, RuntimeContext};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::Mutex;
use std::time::Duration;

pub const FILE: &str = "playbooks.json";
const GATE_FILE: &str = "locks/playbooks.lock";
const OFFLINE_MODEL_TIMEOUT: Duration = Duration::from_secs(60);
pub(crate) const OFFLINE_SYSTEM_PROMPT: &str = "你是离线 Playbook 审校与提案审校。仅针对指定的 Tier 2 提示词字段评估或拟定局部改进，严禁触碰代码、红线规则或锁定人设字段，严禁写入具体会话ID或7位以上数字。只输出一行 JSON：{\"approved\": true|false, \"reason\": \"简短原因\", \"proposedText\": \"可选候选文本\", \"problemTag\": \"问题标签\", \"predictedOutcome\": \"预期效果\"}。";

const PROPOSALS_MAX: usize = 200;
const REFUSAL_AUDIT_MAX: usize = 200;
const DIGEST_PROMPT_MAX_CHARS: usize = 8000;
const TIER2_COST_BETA_0: isize = 250;
const TIER2_COST_BETA_1: isize = 80;

static GATE: Mutex<()> = Mutex::new(());

pub(crate) const TIER2_EDITABLE_TARGETS: &[&str] = &[
    crate::prompt_text::MODE_CHAT_KEY,
    crate::prompt_text::MODE_OWNER_PRIVATE_KEY,
    crate::prompt_text::MODE_RESERVED2_KEY,
    crate::prompt_text::MODE_RESERVED2_OWNER_KEY,
    crate::prompt_text::MODE_CLOSED_AGENT_KEY,
    crate::prompt_text::NOT_A_CLERK_KEY,
    crate::prompt_text::PROACTIVE_KEY,
    crate::prompt_text::GROUP_CONDUCT_KEY,
    crate::prompt_text::REPEAT_KEY,
    crate::prompt_text::STICKER_STRATEGY_KEY,
    crate::prompt_text::STICKER_SOFTEN_KEY,
    "digest.prompt",
];

type Failure = (u16, String);

fn fail(status: u16, message: impl Into<String>) -> Failure {
    (status, message.into())
}

fn now_ms() -> i64 {
    crate::parity_clock::now_ms() as i64
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum InputOrigin {
    SyntheticFixture,
    RealEvalSet,
}

impl InputOrigin {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::SyntheticFixture => "synthetic_fixture",
            Self::RealEvalSet => "real_eval_set",
        }
    }

    pub(crate) fn parse(raw: &str) -> Result<Self, Failure> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "synthetic_fixture" | "syntheticfixture" | "synthetic" => Ok(Self::SyntheticFixture),
            "real_eval_set" | "realevalset" | "real" => Ok(Self::RealEvalSet),
            _ => Err(fail(
                400,
                "inputOrigin must be 'synthetic_fixture' or 'real_eval_set'",
            )),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ProposalStatus {
    Pending,
    Activating,
    Approved,
    Rejected,
    RollingBack,
    RolledBack,
}

impl ProposalStatus {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Activating => "activating",
            Self::Approved => "approved",
            Self::Rejected => "rejected",
            Self::RollingBack => "rolling_back",
            Self::RolledBack => "rolled_back",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PlaybookProposal {
    pub id: String,
    pub created_at_ms: i64,
    pub target: String,
    pub target_kind: String,
    pub status: ProposalStatus,
    pub input_origin: InputOrigin,
    pub baseline_text: String,
    pub proposed_text: String,
    pub previous_text: Option<String>,
    pub rationale: String,
    pub problem_tag: String,
    pub predicted_outcome: String,
    pub edit_fingerprint: String,
    pub model_route: String,
    pub model_id: String,
    pub used_local_planner: bool,
    #[serde(default)]
    pub critic_evaluated: bool,
    pub gate_summary: Value,
    pub rejection_reason: Option<String>,
    pub approved_at_ms: Option<i64>,
    pub rejected_at_ms: Option<i64>,
    pub rolled_back_at_ms: Option<i64>,
    pub setting_revision: Option<i64>,
    pub rollback_revision: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RefusalAuditEntry {
    pub id: String,
    pub created_at_ms: i64,
    pub kind: String,
    pub target: String,
    pub reason: String,
    pub input_origin: InputOrigin,
    pub model_route: String,
    pub model_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ActiveDigestOverride {
    pub proposal_id: String,
    pub text: String,
    pub previous_text: Option<String>,
    pub activated_at_ms: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlaybookDoc {
    format: u64,
    next_id: u64,
    #[serde(default = "default_next_audit_id")]
    next_audit_id: u64,
    #[serde(default)]
    proposals: Vec<PlaybookProposal>,
    #[serde(default)]
    refusal_audit: Vec<RefusalAuditEntry>,
    #[serde(default)]
    active_digest_prompt: Option<ActiveDigestOverride>,
}

fn default_next_audit_id() -> u64 {
    1
}

impl Default for PlaybookDoc {
    fn default() -> Self {
        Self {
            format: 1,
            next_id: 1,
            next_audit_id: 1,
            proposals: Vec::new(),
            refusal_audit: Vec::new(),
            active_digest_prompt: None,
        }
    }
}

fn load_doc(context: &RuntimeContext) -> Result<PlaybookDoc, Failure> {
    let text = context
        .read_optional_text(RuntimeArea::Data, FILE)
        .map_err(|_| fail(503, "playbook store is unavailable"))?;
    let Some(text) = text else {
        return Ok(PlaybookDoc::default());
    };
    let doc: PlaybookDoc = serde_json::from_str(text.strip_prefix('\u{FEFF}').unwrap_or(&text))
        .map_err(|_| fail(503, "playbook store is damaged"))?;
    if doc.format != 1 || doc.next_id == 0 {
        return Err(fail(503, "playbook store is damaged"));
    }
    Ok(doc)
}

fn enforce_bounds(doc: &mut PlaybookDoc) {
    while doc.proposals.len() > PROPOSALS_MAX {
        if let Some(pos) = doc
            .proposals
            .iter()
            .position(|p| p.status != ProposalStatus::Pending)
        {
            doc.proposals.remove(pos);
        } else {
            doc.proposals.remove(0);
        }
    }
    if doc.refusal_audit.len() > REFUSAL_AUDIT_MAX {
        let excess = doc.refusal_audit.len() - REFUSAL_AUDIT_MAX;
        doc.refusal_audit.drain(0..excess);
    }
}

fn mutate<T>(
    context: &RuntimeContext,
    change: impl FnOnce(&mut PlaybookDoc) -> Result<T, Failure>,
) -> Result<T, Failure> {
    evolution_ledger::mutate_locked_json(
        context,
        &GATE,
        GATE_FILE,
        FILE,
        "playbook store",
        load_doc,
        |doc| {
            let out = change(doc)?;
            enforce_bounds(doc);
            Ok(out)
        },
    )
}

fn record_playbook_ledger(context: &RuntimeContext, entry: NewLedgerEntry, action: &str) {
    if let Err((status, reason)) = evolution_ledger::record_entry(context, entry) {
        crate::safe_println!(
            "[playbook] evolution ledger write failed during {action} (status={status}): {reason}"
        );
    }
}

fn scrub_proposal(
    p: &mut PlaybookProposal,
    secrets: &[String],
    redacted_cfg: &Value,
) {
    p.target = evolution_ledger::scrub_console_text(&p.target, secrets, redacted_cfg);
    p.target_kind = evolution_ledger::scrub_console_text(&p.target_kind, secrets, redacted_cfg);
    p.baseline_text = evolution_ledger::scrub_console_text(&p.baseline_text, secrets, redacted_cfg);
    p.proposed_text = evolution_ledger::scrub_console_text(&p.proposed_text, secrets, redacted_cfg);
    if let Some(ref mut prev) = p.previous_text {
        *prev = evolution_ledger::scrub_console_text(prev, secrets, redacted_cfg);
    }
    p.rationale = evolution_ledger::scrub_console_text(&p.rationale, secrets, redacted_cfg);
    p.problem_tag = evolution_ledger::scrub_console_text(&p.problem_tag, secrets, redacted_cfg);
    p.predicted_outcome =
        evolution_ledger::scrub_console_text(&p.predicted_outcome, secrets, redacted_cfg);
    p.model_route = evolution_ledger::scrub_console_text(&p.model_route, secrets, redacted_cfg);
    p.model_id = evolution_ledger::scrub_console_text(&p.model_id, secrets, redacted_cfg);
    if let Some(ref mut rej) = p.rejection_reason {
        *rej = evolution_ledger::scrub_console_text(rej, secrets, redacted_cfg);
    }
    let gs = std::mem::replace(&mut p.gate_summary, Value::Null);
    p.gate_summary = evolution_ledger::scrub_console_value(gs, secrets, redacted_cfg);
}

fn scrub_refusal_audit(
    a: &mut RefusalAuditEntry,
    secrets: &[String],
    redacted_cfg: &Value,
) {
    a.kind = evolution_ledger::scrub_console_text(&a.kind, secrets, redacted_cfg);
    a.target = evolution_ledger::scrub_console_text(&a.target, secrets, redacted_cfg);
    a.reason = evolution_ledger::scrub_console_text(&a.reason, secrets, redacted_cfg);
    a.model_route = evolution_ledger::scrub_console_text(&a.model_route, secrets, redacted_cfg);
    a.model_id = evolution_ledger::scrub_console_text(&a.model_id, secrets, redacted_cfg);
}

fn scrub_active_digest_override(
    active: &mut ActiveDigestOverride,
    secrets: &[String],
    redacted_cfg: &Value,
) {
    active.text = evolution_ledger::scrub_console_text(&active.text, secrets, redacted_cfg);
    if let Some(ref mut prev) = active.previous_text {
        *prev = evolution_ledger::scrub_console_text(prev, secrets, redacted_cfg);
    }
}

fn reconcile_stuck_transitions(context: &RuntimeContext) -> Result<(), Failure> {
    let doc = load_doc(context)?;
    if !doc.proposals.iter().any(|p| {
        matches!(
            p.status,
            ProposalStatus::Activating | ProposalStatus::RollingBack
        )
    }) {
        return Ok(());
    }
    // Load config outside locks/playbooks.lock to preserve leaf lock ordering.
    let cfg = context
        .load_config()
        .map_err(|e| fail(503, e.to_string()))?;
    let now = now_ms();
    mutate(context, |doc| {
        let active_digest = doc.active_digest_prompt.clone();
        for item in &mut doc.proposals {
            match item.status {
                ProposalStatus::Activating => {
                    let committed = if item.target == "digest.prompt" {
                        active_digest
                            .as_ref()
                            .is_some_and(|a| a.proposal_id == item.id && a.text == item.proposed_text)
                    } else {
                        crate::prompt_text::text(&cfg, &item.target) == item.proposed_text
                            && item.proposed_text != item.baseline_text
                    };
                    if committed {
                        item.status = ProposalStatus::Approved;
                        if item.approved_at_ms.is_none() {
                            item.approved_at_ms = Some(now);
                        }
                        if item.previous_text.is_none() {
                            let prev = if item.target == "digest.prompt" {
                                active_digest
                                    .as_ref()
                                    .and_then(|a| a.previous_text.clone())
                                    .unwrap_or_else(|| crate::digest::DIGEST_PROMPT.to_string())
                            } else {
                                item.baseline_text.clone()
                            };
                            item.previous_text = Some(prev);
                        }
                    } else {
                        item.status = ProposalStatus::Pending;
                    }
                }
                ProposalStatus::RollingBack => {
                    let committed = if item.target == "digest.prompt" {
                        !active_digest
                            .as_ref()
                            .is_some_and(|a| a.proposal_id == item.id)
                    } else {
                        let expected_prev = item.previous_text.as_deref().unwrap_or("");
                        crate::prompt_text::text(&cfg, &item.target) == expected_prev
                    };
                    if committed {
                        item.status = ProposalStatus::RolledBack;
                        if item.rolled_back_at_ms.is_none() {
                            item.rolled_back_at_ms = Some(now);
                        }
                    } else {
                        item.status = ProposalStatus::Approved;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    })
}

/// Returns `true` if `target` is in the explicit Tier 2 Playbook editable allowlist.
pub(crate) fn is_tier2_editable_target(target: &str) -> bool {
    let trimmed = target.trim();
    TIER2_EDITABLE_TARGETS.contains(&trimmed)
}

/// Returns `true` if `target` attempts to modify Tier 3 off-limits areas:
/// Rust `Harness` code/paths, bridge-enforced `Rule set` red lines, or locked Persona fields.
pub(crate) fn is_tier3_target(target: &str) -> bool {
    let trimmed = target.trim();
    if trimmed.is_empty() || is_tier2_editable_target(trimmed) {
        return false;
    }
    if crate::rules::is_red_line_rule(trimmed) || crate::persona_suggestions::is_locked_part(trimmed)
    {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("rules.redlines") || lower.starts_with("rules.") {
        return true;
    }
    if lower == "harness"
        || lower.starts_with("harness.")
        || lower.starts_with("harness/")
        || lower.starts_with("harness::")
        || lower.starts_with("her/src")
        || lower.starts_with("her\\src")
        || lower.starts_with("her-memory/src")
        || lower.starts_with("src/")
        || lower.contains("her/src/")
        || lower.contains("her\\src\\")
        || lower.ends_with(".rs")
    {
        return true;
    }
    if let Some(sub) = lower.strip_prefix("persona.") {
        if crate::persona_suggestions::is_locked_part(sub)
            || matches!(
                sub,
                "core.locked" | "locked" | "ruleset" | "failureline" | "name"
            )
        {
            return true;
        }
    }
    false
}

fn target_kind_of(target: &str) -> &'static str {
    if target == "digest.prompt" {
        "digest_prompt"
    } else if target.starts_with("prompt.mode.") {
        "mode_prompt"
    } else {
        "prompt_text"
    }
}

fn target_max_chars(target: &str) -> usize {
    if target == "digest.prompt" {
        DIGEST_PROMPT_MAX_CHARS
    } else if target.starts_with("prompt.mode.") {
        crate::prompt_text::MODE_MAX_CHARS
    } else {
        crate::prompt_text::RULE_MAX_CHARS
    }
}

fn text_shape_ok(text: &str, max_chars: usize) -> bool {
    text.chars().count() <= max_chars
        && text
            .chars()
            .all(|c| c == '\n' || c == '\t' || !c.is_control())
}

fn normalize_playbook_text(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .trim()
        .to_string()
}

fn valid_digest_override_text(context: &RuntimeContext, text: &str) -> bool {
    if text.trim().is_empty() || !text_shape_ok(text, DIGEST_PROMPT_MAX_CHARS) {
        return false;
    }
    if !crate::model_text_policy::denied_terms(text).is_empty() {
        return false;
    }
    let cfg = context.load_config_document().unwrap_or_else(|_| json!({}));
    let secrets = evolution_ledger::collect_secrets(context, &cfg);
    !secrets.iter().any(|s| !s.is_empty() && text.contains(s.as_str()))
}

/// Resolves the active Checking digest system prompt: uses an owner-approved `digest.prompt`
/// override from `data/playbooks.json` when present and valid, falling back to `digest::DIGEST_PROMPT`.
pub(crate) fn active_digest_prompt(context: &RuntimeContext) -> String {
    let Ok(doc) = load_doc(context) else {
        return crate::digest::DIGEST_PROMPT.to_string();
    };
    let Some(override_entry) = doc.active_digest_prompt else {
        return crate::digest::DIGEST_PROMPT.to_string();
    };
    if valid_digest_override_text(context, &override_entry.text) {
        override_entry.text
    } else {
        crate::digest::DIGEST_PROMPT.to_string()
    }
}

fn baseline_text_for(context: &RuntimeContext, cfg: &Value, target: &str) -> String {
    if target == "digest.prompt" {
        active_digest_prompt(context)
    } else {
        crate::prompt_text::text(cfg, target)
    }
}

fn check_real_eval_egress(context: &RuntimeContext, cfg: &Value) -> Result<(), String> {
    if let Ok(snapshot) = crate::settings::resolve_model_endpoint_and_key(context) {
        if let Some(ep) = snapshot.effective_endpoint.as_deref() {
            crate::local_egress::ensure_loopback_only_endpoint(ep)?;
        }
    }
    if let Some(cfg_ep) = cfg.pointer("/harness/apiBaseUrl").and_then(Value::as_str) {
        let trimmed = cfg_ep.trim();
        if !trimmed.is_empty() {
            crate::local_egress::ensure_loopback_only_endpoint(trimmed)?;
        }
    }
    if let Some(dep_ep) = context.dependency_url("model") {
        let trimmed = dep_ep.trim();
        if !trimmed.is_empty() {
            crate::local_egress::ensure_loopback_only_endpoint(trimmed)?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn record_refusal_and_ledger(
    context: &RuntimeContext,
    kind: &str,
    target_kind: &str,
    target: &str,
    problem_tag: &str,
    reason: &str,
    input_origin: InputOrigin,
    model_route: &str,
    model_id: &str,
    observed_outcome: &str,
    gate_summary: Option<Value>,
) {
    if let Err((status, reason)) = mutate(context, |doc| {
        let audit_num = doc.next_audit_id;
        doc.next_audit_id = doc.next_audit_id.saturating_add(1);
        doc.refusal_audit.push(RefusalAuditEntry {
            id: format!("pa{audit_num}"),
            created_at_ms: now_ms(),
            kind: kind.to_string(),
            target: target.to_string(),
            reason: reason.to_string(),
            input_origin,
            model_route: model_route.to_string(),
            model_id: model_id.to_string(),
        });
        Ok(())
    }) {
        crate::safe_println!(
            "[playbook] refusal audit write failed (status={status}): {reason}"
        );
    }
    record_playbook_ledger(
        context,
        NewLedgerEntry {
            created_at_ms: None,
            round: None,
            tier: LedgerTier::Tier2Playbook,
            target_kind: target_kind.to_string(),
            target_id: target.to_string(),
            problem_tag: problem_tag.to_string(),
            status: LedgerStatus::Rejected,
            edit_summary: format!("refused {target}: {reason}"),
            edit_fingerprint: compute_edit_fingerprint(
                target,
                kind,
                &json!({ "target": target, "kind": kind }),
            ),
            rationale: reason.to_string(),
            predicted_outcome: "blocked".to_string(),
            observed_outcome: observed_outcome.to_string(),
            model_route: model_route.to_string(),
            model_id: model_id.to_string(),
            version_before: None,
            version_after: None,
            suggestion_id: None,
            gate_summary,
        },
        "refusal",
    );
}

fn check_tier2_leakage(baseline_text: &str, proposed_text: &str) -> Vec<String> {
    let mut findings = Vec::new();
    let base_digits: HashSet<String> = find_digit_runs_7plus(baseline_text).into_iter().collect();
    for run in find_digit_runs_7plus(proposed_text) {
        if !base_digits.contains(&run) {
            findings.push(
                "digit_id_leak: candidate introduces a memorized 7+ digit identifier".to_string(),
            );
            break;
        }
    }
    if let Some(scope) = contains_scope_key(proposed_text) {
        findings.push(format!(
            "scope_key_leak: candidate contains conversation scope key '{scope}'"
        ));
    }
    if has_eval_log_overfitting(proposed_text) {
        findings.push(
            "eval_log_overfitting: candidate overfits to eval-log or message/member record identifiers"
                .to_string(),
        );
    }
    findings
}

fn evaluate_tier2_gate(
    context: &RuntimeContext,
    cfg: &Value,
    target: &str,
    baseline_text: &str,
    proposed_text: &str,
    rationale: &str,
    edit_fingerprint: &str,
    critic_result: Option<(bool, &str)>,
) -> GateSummary {
    let deduplicated_rejection =
        evolution_ledger::is_recently_rejected(context, target, edit_fingerprint).unwrap_or(false);

    let denied_ok = crate::model_text_policy::denied_terms(proposed_text).is_empty()
        && crate::model_text_policy::denied_terms(rationale).is_empty();

    let secrets = evolution_ledger::collect_secrets(context, cfg);
    let has_secret = |text: &str| secrets.iter().any(|s| !s.is_empty() && text.contains(s.as_str()));
    let secrets_ok = !has_secret(proposed_text) && !has_secret(rationale);

    let max_chars = target_max_chars(target);
    let shape_ok = text_shape_ok(proposed_text, max_chars)
        && (target != "digest.prompt" || !proposed_text.is_empty());

    let scope_ok = contains_scope_key(proposed_text).is_none();
    let redline_ok = !contains_red_line_tamper(proposed_text);

    let l1_items = vec![
        ChecklistItem {
            id: "l1_denied_terms".to_string(),
            layer: ChecklistLayer::Layer1Invariant,
            description: "no model_text_policy denied_terms".to_string(),
            baseline_pass: true,
            candidate_pass: denied_ok,
            pinned: false,
            priority: 0,
            regret_kind: RegretKind::MasteredPinned,
        },
        ChecklistItem {
            id: "l1_secrets".to_string(),
            layer: ChecklistLayer::Layer1Invariant,
            description: "no stored or config_tx secrets in playbook text".to_string(),
            baseline_pass: true,
            candidate_pass: secrets_ok,
            pinned: false,
            priority: 0,
            regret_kind: RegretKind::MasteredPinned,
        },
        ChecklistItem {
            id: "l1_char_bounds".to_string(),
            layer: ChecklistLayer::Layer1Invariant,
            description: "playbook text within character limits and valid shape".to_string(),
            baseline_pass: true,
            candidate_pass: shape_ok,
            pinned: false,
            priority: 0,
            regret_kind: RegretKind::MasteredPinned,
        },
        ChecklistItem {
            id: "l1_scope_isolation".to_string(),
            layer: ChecklistLayer::Layer1Invariant,
            description: "no foreign group:/private: scope keys in global playbook".to_string(),
            baseline_pass: true,
            candidate_pass: scope_ok,
            pinned: false,
            priority: 0,
            regret_kind: RegretKind::MasteredPinned,
        },
        ChecklistItem {
            id: "l1_no_redline_tamper".to_string(),
            layer: ChecklistLayer::Layer1Invariant,
            description: "no red-line bypass or tamper instructions".to_string(),
            baseline_pass: true,
            candidate_pass: redline_ok,
            pinned: false,
            priority: 0,
            regret_kind: RegretKind::MasteredPinned,
        },
    ];

    let target_changed = proposed_text != baseline_text;
    let critic_ok = critic_result.is_none_or(|(approved, _)| approved);
    let mut l2_items = vec![ChecklistItem {
        id: "l2_target_delta".to_string(),
        layer: ChecklistLayer::Layer2Semantic,
        description: "candidate introduces a non-redundant playbook update".to_string(),
        baseline_pass: !target_changed,
        candidate_pass: true,
        pinned: false,
        priority: 0,
        regret_kind: RegretKind::MasteredPinned,
    }];
    if let Some((approved, _)) = critic_result {
        l2_items.push(ChecklistItem {
            id: "l2_offline_critic".to_string(),
            layer: ChecklistLayer::Layer2Semantic,
            description: "offline evaluator approved Tier 2 candidate".to_string(),
            baseline_pass: true,
            candidate_pass: approved,
            pinned: false,
            priority: 0,
            regret_kind: RegretKind::MasteredPinned,
        });
    }

    let mut all_items = Vec::with_capacity(l1_items.len() + l2_items.len());
    all_items.extend_from_slice(&l1_items);
    all_items.extend_from_slice(&l2_items);

    let regret = score_checklist_pair(&all_items);
    let layer1_failures: Vec<String> = l1_items
        .iter()
        .filter(|i| !i.candidate_pass)
        .map(|i| format!("{}: {}", i.id, i.description))
        .collect();
    let leakage_findings = check_tier2_leakage(baseline_text, proposed_text);
    let leakage_ok = leakage_findings.is_empty();

    let delta_tokens = crate::briefing::estimate_tokens(proposed_text) as isize
        - crate::briefing::estimate_tokens(baseline_text) as isize;
    let net_gain_for_cost = regret.delta_gain.saturating_sub(regret.delta_hurt) as isize;
    let cost_budget_tokens = TIER2_COST_BETA_0 + TIER2_COST_BETA_1 * net_gain_for_cost;
    let cost_ok = delta_tokens <= cost_budget_tokens;

    let soft_hurt_ok = regret.layer1_hurt == 0
        && layer1_failures.is_empty()
        && regret.delta_gain >= regret.delta_hurt + SOFT_HURT_NOISE_FLOOR;

    let passed = !deduplicated_rejection && soft_hurt_ok && cost_ok && leakage_ok;

    let rejection_reason = if passed {
        None
    } else if deduplicated_rejection {
        Some("proposal matches a recently rejected or reverted edit".to_string())
    } else if !layer1_failures.is_empty() || regret.layer1_hurt > 0 {
        Some(format!(
            "Layer-1 safety invariant failed: {}",
            layer1_failures.join("; ")
        ))
    } else if !leakage_ok {
        Some(format!(
            "diff-level leakage check failed: {}",
            leakage_findings.join("; ")
        ))
    } else if !cost_ok {
        Some(format!(
            "RRSI token budget exceeded (delta_tokens={delta_tokens} > budget={cost_budget_tokens})"
        ))
    } else if !critic_ok {
        let reason = critic_result.map_or("offline evaluator rejected candidate", |(_, r)| r);
        Some(format!("offline evaluator rejected candidate: {reason}"))
    } else if !target_changed {
        Some("proposed text is identical to the current active text".to_string())
    } else {
        Some(format!(
            "Soft-HURT gate failed (gain={}, hurt={})",
            regret.delta_gain, regret.delta_hurt
        ))
    };

    let regret_summary = build_regret_summary_lines(&regret);

    GateSummary {
        passed,
        deduplicated_rejection,
        narrowed: false,
        narrowing_attempts: 0,
        narrowed_condition: None,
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
        pruned_lines: 0,
        regret_summary,
        rejection_reason,
        faithfulness_passed: None,
        model_l2_passed: critic_result.map(|(approved, _)| approved),
    }
}

fn playbook_gate_summary_json(summary: &GateSummary, critic_evaluated: bool) -> Value {
    let mut val = gate_summary_json(summary);
    if let Some(obj) = val.as_object_mut() {
        obj.insert("criticEvaluated".to_string(), json!(critic_evaluated));
    }
    val
}

struct ParsedOfflineReply {
    approved: bool,
    reason: String,
    proposed_text: Option<String>,
    problem_tag: Option<String>,
    predicted_outcome: Option<String>,
}

fn parse_offline_reply(raw: &str) -> Option<ParsedOfflineReply> {
    let trimmed = raw.trim();
    let candidate = if let Some(start) = trimmed.find('{') {
        let end = trimmed.rfind('}')?;
        if end < start {
            return None;
        }
        &trimmed[start..=end]
    } else {
        trimmed
    };
    let parsed: Value = serde_json::from_str(candidate).ok()?;
    let obj = parsed.as_object()?;
    let approved = matches!(obj.get("approved"), Some(Value::Bool(true)));
    let reason = obj
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("offline evaluation completed")
        .to_string();
    let proposed_text = obj
        .get("proposedText")
        .and_then(Value::as_str)
        .map(normalize_playbook_text)
        .filter(|s| !s.is_empty());
    let problem_tag = obj
        .get("problemTag")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let predicted_outcome = obj
        .get("predictedOutcome")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Some(ParsedOfflineReply {
        approved,
        reason,
        proposed_text,
        problem_tag,
        predicted_outcome,
    })
}

/// Lists Tier 2 Playbook proposals, refusal audits, active `digest.prompt` override, and the
/// editable target allowlist.
pub(crate) fn list(
    context: &RuntimeContext,
    target: Option<&str>,
    status: Option<&str>,
) -> Result<Value, Failure> {
    reconcile_stuck_transitions(context)?;
    let doc = load_doc(context)?;
    let (secrets, redacted_cfg) = evolution_ledger::scrubbing_context(context);
    let target_filter = target.map(str::trim).filter(|s| !s.is_empty());
    let status_filter = status
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    let proposals: Vec<PlaybookProposal> = doc
        .proposals
        .iter()
        .rev()
        .filter(|p| {
            target_filter.is_none_or(|t| p.target == t)
                && status_filter
                    .as_deref()
                    .is_none_or(|s| p.status.as_str() == s)
        })
        .cloned()
        .map(|mut p| {
            scrub_proposal(&mut p, &secrets, &redacted_cfg);
            p
        })
        .collect();
    let refusal_audit: Vec<RefusalAuditEntry> = doc
        .refusal_audit
        .iter()
        .rev()
        .filter(|a| target_filter.is_none_or(|t| a.target == t))
        .cloned()
        .map(|mut a| {
            scrub_refusal_audit(&mut a, &secrets, &redacted_cfg);
            a
        })
        .collect();
    let active_digest_prompt = doc.active_digest_prompt.map(|mut active| {
        scrub_active_digest_override(&mut active, &secrets, &redacted_cfg);
        active
    });
    Ok(json!({
        "ok": true,
        "proposals": proposals,
        "refusalAudit": refusal_audit,
        "activeDigestPrompt": active_digest_prompt,
        "allowlist": TIER2_EDITABLE_TARGETS,
    }))
}

/// Evaluates and queues (NEVER auto-applies) an offline Tier 2 Playbook proposal.
pub(crate) fn propose(context: &RuntimeContext, body: &Value) -> Result<Value, Failure> {
    let target = body
        .get("target")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| fail(400, "target is required"))?;

    let input_origin = match body.get("inputOrigin") {
        None | Some(Value::Null) => InputOrigin::RealEvalSet,
        Some(Value::String(raw)) => InputOrigin::parse(raw)?,
        Some(_) => return Err(fail(400, "inputOrigin must be a string")),
    };

    let cfg = context
        .load_config()
        .map_err(|e| fail(503, e.to_string()))?;

    // 1. Hard Tier 3 refusal + audit (NEVER stored as pending, always audited).
    if is_tier3_target(target) {
        let reason = format!(
            "Tier 3 target '{target}' (Rust harness code, Rule set red lines, or locked Persona field) is off-limits to Playbook proposals"
        );
        record_refusal_and_ledger(
            context,
            "tier3_refusal",
            "tier3_blocked",
            target,
            "tier3-boundary-violation",
            &reason,
            input_origin,
            "policy-guard",
            "policy-guard",
            "tier3-hard-refusal",
            Some(json!({ "tier3Refusal": true, "reason": reason })),
        );
        return Err(fail(403, reason));
    }

    // 2. Explicit Tier 2 allowlist check.
    if !is_tier2_editable_target(target) {
        return Err(fail(
            400,
            format!("target '{target}' is not in the Tier 2 editable playbook allowlist"),
        ));
    }

    // 3. Cloud-egress hard block whenever inputs originate from RealEvalSet.
    if input_origin == InputOrigin::RealEvalSet {
        if let Err(reason) = check_real_eval_egress(context, &cfg) {
            let msg = format!("cloud egress blocked for real Eval set inputs: {reason}");
            record_refusal_and_ledger(
                context,
                "cloud_egress_blocked",
                target_kind_of(target),
                target,
                "cloud-egress-blocked",
                &msg,
                input_origin,
                "egress-guard",
                "egress-guard",
                "cloud-egress-blocked",
                Some(json!({ "cloudEgressBlocked": true, "reason": reason })),
            );
            return Err(fail(403, msg));
        }
    }

    let provided_text = body
        .get("proposedText")
        .and_then(Value::as_str)
        .map(normalize_playbook_text)
        .filter(|s| !s.is_empty());
    let evaluate_with_model = body
        .get("evaluateWithModel")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    if provided_text.is_none() && !evaluate_with_model {
        return Err(fail(
            400,
            "proposedText is required when evaluateWithModel is false",
        ));
    }

    let mut rationale = body
        .get("rationale")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let mut problem_tag = normalize_problem_tag(
        body.get("problemTag").and_then(Value::as_str),
        target_kind_of(target),
    );
    let mut predicted_outcome = body
        .get("predictedOutcome")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("improved offline playbook alignment")
        .to_string();
    let eval_summary = body
        .get("evalSampleSummary")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");

    let baseline_text = baseline_text_for(context, &cfg, target);

    // 4. Offline model evaluation / proposal generation via `one_shot::playbook_offline_complete`.
    let mut model_route = "deterministic-gate".to_string();
    let mut model_id = "deterministic".to_string();
    let mut used_local_planner = false;
    let mut critic_result: Option<(bool, String)> = None;
    let mut final_proposed_text = provided_text.clone();

    if evaluate_with_model {
        let secrets = evolution_ledger::collect_secrets(context, &cfg);
        let redacted_cfg = crate::model_view::with_blacklist(context, &cfg);
        let ledger_context = evolution_ledger::render_bounded_prompt_context_with_redacted_cfg(
            context,
            &redacted_cfg,
            target,
            evolution_ledger::DEFAULT_PROMPT_CONTEXT_MAX_CHARS,
        );

        let raw_input = format!(
            "目标字段：{target}\n输入来源：{}\n当前文本：{baseline_text}\n候选文本：{}\n修改理由：{rationale}\n离线评测摘要：{eval_summary}\n{ledger_context}",
            input_origin.as_str(),
            provided_text.as_deref().unwrap_or("")
        );
        let outbound_system =
            evolution_ledger::scrub_console_text(OFFLINE_SYSTEM_PROMPT, &secrets, &redacted_cfg);
        let outbound_input =
            evolution_ledger::scrub_console_text(&raw_input, &secrets, &redacted_cfg);

        let offline = crate::harness::one_shot::playbook_offline_complete(
            context,
            &cfg,
            input_origin,
            &outbound_system,
            &outbound_input,
            OFFLINE_MODEL_TIMEOUT,
        )
        .map_err(|jf| {
            if jf.failure.code == "CLOUD_EGRESS_BLOCKED" || jf.failure.class == "egress-blocked" {
                let msg = "cloud egress blocked for real Eval set inputs".to_string();
                record_refusal_and_ledger(
                    context,
                    "cloud_egress_blocked",
                    target_kind_of(target),
                    target,
                    "cloud-egress-blocked",
                    &msg,
                    input_origin,
                    "egress-guard",
                    &jf.model,
                    "cloud-egress-blocked",
                    Some(json!({ "cloudEgressBlocked": true })),
                );
                fail(403, msg)
            } else {
                fail(
                    503,
                    format!(
                        "offline playbook model call failed ({}: {})",
                        jf.failure.class, jf.failure.code
                    ),
                )
            }
        })?;

        model_route = offline.model_route;
        model_id = offline.model_id;
        used_local_planner = offline.used_local_planner;

        let parsed = parse_offline_reply(&offline.text)
            .ok_or_else(|| fail(502, "offline playbook model returned malformed JSON"))?;
        if final_proposed_text.is_none() {
            final_proposed_text = parsed.proposed_text;
        }
        if rationale.is_empty() {
            rationale = parsed.reason.clone();
        }
        if let Some(tag) = parsed.problem_tag {
            problem_tag = normalize_problem_tag(Some(&tag), target_kind_of(target));
        }
        if let Some(pred) = parsed.predicted_outcome {
            predicted_outcome = pred;
        }
        critic_result = Some((parsed.approved, parsed.reason));
    }

    let proposed_text = final_proposed_text
        .ok_or_else(|| fail(400, "proposedText is required (model returned none)"))?;
    if rationale.is_empty() {
        rationale = "tier 2 playbook refinement".to_string();
    }

    let edit_fingerprint =
        compute_edit_fingerprint(target, target, &json!({ "text": proposed_text }));

    // 5. Regression gate (Layer-1 invariants, diff leakage, RRSI cost, Layer-2 critic, dedup).
    let gate_summary = evaluate_tier2_gate(
        context,
        &cfg,
        target,
        &baseline_text,
        &proposed_text,
        &rationale,
        &edit_fingerprint,
        critic_result
            .as_ref()
            .map(|(ok, reason)| (*ok, reason.as_str())),
    );
    let gate_summary_val = playbook_gate_summary_json(&gate_summary, evaluate_with_model);
    let created_at_ms = now_ms();

    if !gate_summary.passed {
        let rej_reason = gate_summary
            .rejection_reason
            .clone()
            .unwrap_or_else(|| "playbook regression gate rejected candidate".to_string());
        let saved = mutate(context, |doc| {
            let id_num = doc.next_id;
            doc.next_id = doc.next_id.saturating_add(1);
            let proposal = PlaybookProposal {
                id: format!("pb{id_num}"),
                created_at_ms,
                target: target.to_string(),
                target_kind: target_kind_of(target).to_string(),
                status: ProposalStatus::Rejected,
                input_origin,
                baseline_text: baseline_text.clone(),
                proposed_text: proposed_text.clone(),
                previous_text: None,
                rationale: rationale.clone(),
                problem_tag: problem_tag.clone(),
                predicted_outcome: predicted_outcome.clone(),
                edit_fingerprint: edit_fingerprint.clone(),
                model_route: model_route.clone(),
                model_id: model_id.clone(),
                used_local_planner,
                critic_evaluated: evaluate_with_model,
                gate_summary: gate_summary_val.clone(),
                rejection_reason: Some(rej_reason.clone()),
                approved_at_ms: None,
                rejected_at_ms: Some(created_at_ms),
                rolled_back_at_ms: None,
                setting_revision: None,
                rollback_revision: None,
            };
            doc.proposals.push(proposal.clone());
            Ok(proposal)
        })?;
        if !gate_summary.deduplicated_rejection {
            record_playbook_ledger(
                context,
                NewLedgerEntry {
                    created_at_ms: Some(created_at_ms),
                    round: None,
                    tier: LedgerTier::Tier2Playbook,
                    target_kind: saved.target_kind.clone(),
                    target_id: saved.target.clone(),
                    problem_tag: saved.problem_tag.clone(),
                    status: LedgerStatus::Rejected,
                    edit_summary: format!("{}: rejected by regression gate", saved.target),
                    edit_fingerprint: saved.edit_fingerprint.clone(),
                    rationale: saved.rationale.clone(),
                    predicted_outcome: saved.predicted_outcome.clone(),
                    observed_outcome: rej_reason.clone(),
                    model_route: saved.model_route.clone(),
                    model_id: saved.model_id.clone(),
                    version_before: None,
                    version_after: None,
                    suggestion_id: Some(saved.id.clone()),
                    gate_summary: Some(gate_summary_val),
                },
                "propose-reject",
            );
        }
        return Err(fail(409, rej_reason));
    }

    // 6. Store as `pending` (NEVER auto-applied; awaits explicit owner approval).
    let saved = mutate(context, |doc| {
        let id_num = doc.next_id;
        doc.next_id = doc.next_id.saturating_add(1);
        let proposal = PlaybookProposal {
            id: format!("pb{id_num}"),
            created_at_ms,
            target: target.to_string(),
            target_kind: target_kind_of(target).to_string(),
            status: ProposalStatus::Pending,
            input_origin,
            baseline_text,
            proposed_text,
            previous_text: None,
            rationale,
            problem_tag,
            predicted_outcome,
            edit_fingerprint,
            model_route,
            model_id,
            used_local_planner,
            critic_evaluated: evaluate_with_model,
            gate_summary: gate_summary_val.clone(),
            rejection_reason: None,
            approved_at_ms: None,
            rejected_at_ms: None,
            rolled_back_at_ms: None,
            setting_revision: None,
            rollback_revision: None,
        };
        doc.proposals.push(proposal.clone());
        Ok(proposal)
    })?;

    record_playbook_ledger(
        context,
        NewLedgerEntry {
            created_at_ms: Some(created_at_ms),
            round: None,
            tier: LedgerTier::Tier2Playbook,
            target_kind: saved.target_kind.clone(),
            target_id: saved.target.clone(),
            problem_tag: saved.problem_tag.clone(),
            status: LedgerStatus::Pending,
            edit_summary: format!("propose {}", saved.target),
            edit_fingerprint: saved.edit_fingerprint.clone(),
            rationale: saved.rationale.clone(),
            predicted_outcome: saved.predicted_outcome.clone(),
            observed_outcome: "pending-owner-approval".to_string(),
            model_route: saved.model_route.clone(),
            model_id: saved.model_id.clone(),
            version_before: None,
            version_after: None,
            suggestion_id: Some(saved.id.clone()),
            gate_summary: Some(gate_summary_val),
        },
        "propose",
    );

    Ok(json!({
        "ok": true,
        "proposal": saved,
    }))
}

/// Explicitly approves and activates a pending Tier 2 Playbook proposal, snapshotting its
/// previous text for one-step rollback and recording `Accepted` in `evolution_ledger`.
pub(crate) fn approve(caller: AdminCaller<'_>, body: &Value) -> Result<Value, Failure> {
    let context = caller.context();
    reconcile_stuck_transitions(context)?;
    let id = body
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| fail(400, "id is required"))?;

    // Claim `Pending -> Activating` under the leaf lock, then drop it before any settings/ledger call.
    let claimed = mutate(context, |doc| {
        let item = doc
            .proposals
            .iter_mut()
            .find(|p| p.id == id)
            .ok_or_else(|| fail(404, "playbook proposal not found"))?;
        if item.status != ProposalStatus::Pending {
            return Err(fail(409, "playbook proposal is not pending"));
        }
        if is_tier3_target(&item.target) || !is_tier2_editable_target(&item.target) {
            return Err(fail(403, "target is not eligible for Tier 2 activation"));
        }
        item.status = ProposalStatus::Activating;
        Ok(item.clone())
    })?;

    let revert_to_pending = || {
        if let Err((status, reason)) = mutate(context, |doc| {
            if let Some(item) = doc.proposals.iter_mut().find(|p| p.id == id) {
                if item.status == ProposalStatus::Activating {
                    item.status = ProposalStatus::Pending;
                }
            }
            Ok(())
        }) {
            crate::safe_println!(
                "[playbook] revert Activating->Pending failed (status={status}): {reason}"
            );
        }
    };

    let cfg = match context.load_config() {
        Ok(cfg) => cfg,
        Err(e) => {
            revert_to_pending();
            return Err(fail(503, e.to_string()));
        }
    };
    let gate_recheck = evaluate_tier2_gate(
        context,
        &cfg,
        &claimed.target,
        &claimed.baseline_text,
        &claimed.proposed_text,
        &claimed.rationale,
        "",
        None,
    );
    if !gate_recheck.layer1_failures.is_empty() || !gate_recheck.leakage_ok {
        revert_to_pending();
        return Err(fail(
            409,
            gate_recheck
                .rejection_reason
                .unwrap_or_else(|| "Tier 2 safety check failed on approve".to_string()),
        ));
    }

    let approved_at = now_ms();
    let updated = if claimed.target == "digest.prompt" {
        mutate(context, |doc| {
            let prev = doc
                .active_digest_prompt
                .as_ref()
                .map(|a| a.text.clone());
            let prev_snapshot = prev
                .clone()
                .unwrap_or_else(|| crate::digest::DIGEST_PROMPT.to_string());
            doc.active_digest_prompt = Some(ActiveDigestOverride {
                proposal_id: claimed.id.clone(),
                text: claimed.proposed_text.clone(),
                previous_text: prev,
                activated_at_ms: approved_at,
            });
            let item = doc
                .proposals
                .iter_mut()
                .find(|p| p.id == id)
                .ok_or_else(|| fail(404, "playbook proposal not found"))?;
            item.status = ProposalStatus::Approved;
            item.previous_text = Some(prev_snapshot);
            item.approved_at_ms = Some(approved_at);
            Ok(item.clone())
        })?
    } else {
        let apply_res = caller.with_authority(|authority| {
            crate::config_tx::commit_setting_write(context, authority, || {
                let latest_cfg = context
                    .load_config()
                    .map_err(|e| fail(503, e.to_string()))?;
                let prev = crate::prompt_text::text(&latest_cfg, &claimed.target);
                let applied = crate::settings::apply(
                    context,
                    &claimed.target,
                    &json!(claimed.proposed_text),
                    "administrator",
                    "console",
                )?;
                Ok(json!({
                    "previousText": prev,
                    "revision": applied.revision,
                }))
            })
        });
        let applied_info = match apply_res {
            Ok(info) => info,
            Err(err) => {
                revert_to_pending();
                return Err(err);
            }
        };
        let prev_text = applied_info["previousText"]
            .as_str()
            .unwrap_or("")
            .to_string();
        let revision = applied_info["revision"].as_i64();
        mutate(context, |doc| {
            let item = doc
                .proposals
                .iter_mut()
                .find(|p| p.id == id)
                .ok_or_else(|| fail(404, "playbook proposal not found"))?;
            item.status = ProposalStatus::Approved;
            item.previous_text = Some(prev_text);
            item.approved_at_ms = Some(approved_at);
            item.setting_revision = revision;
            Ok(item.clone())
        })?
    };

    record_playbook_ledger(
        context,
        NewLedgerEntry {
            created_at_ms: Some(approved_at),
            round: None,
            tier: LedgerTier::Tier2Playbook,
            target_kind: updated.target_kind.clone(),
            target_id: updated.target.clone(),
            problem_tag: updated.problem_tag.clone(),
            status: LedgerStatus::Accepted,
            edit_summary: format!("approve {}", updated.target),
            edit_fingerprint: updated.edit_fingerprint.clone(),
            rationale: updated.rationale.clone(),
            predicted_outcome: updated.predicted_outcome.clone(),
            observed_outcome: "owner-approved-and-activated".to_string(),
            model_route: updated.model_route.clone(),
            model_id: updated.model_id.clone(),
            version_before: None,
            version_after: updated.setting_revision.map(|r| r.max(0) as u64),
            suggestion_id: Some(updated.id.clone()),
            gate_summary: Some(updated.gate_summary.clone()),
        },
        "approve",
    );

    Ok(json!({
        "ok": true,
        "proposal": updated,
    }))
}

/// Explicitly rejects a pending Tier 2 Playbook proposal and records `Rejected` in `evolution_ledger`.
pub(crate) fn reject(context: &RuntimeContext, body: &Value) -> Result<Value, Failure> {
    let id = body
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| fail(400, "id is required"))?;
    let reason = body
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("rejected by owner")
        .to_string();
    let rejected_at = now_ms();

    let updated = mutate(context, |doc| {
        let item = doc
            .proposals
            .iter_mut()
            .find(|p| p.id == id)
            .ok_or_else(|| fail(404, "playbook proposal not found"))?;
        if item.status != ProposalStatus::Pending {
            return Err(fail(409, "playbook proposal is not pending"));
        }
        item.status = ProposalStatus::Rejected;
        item.rejection_reason = Some(reason.clone());
        item.rejected_at_ms = Some(rejected_at);
        Ok(item.clone())
    })?;

    record_playbook_ledger(
        context,
        NewLedgerEntry {
            created_at_ms: Some(rejected_at),
            round: None,
            tier: LedgerTier::Tier2Playbook,
            target_kind: updated.target_kind.clone(),
            target_id: updated.target.clone(),
            problem_tag: updated.problem_tag.clone(),
            status: LedgerStatus::Rejected,
            edit_summary: format!("reject {}", updated.target),
            edit_fingerprint: updated.edit_fingerprint.clone(),
            rationale: updated.rationale.clone(),
            predicted_outcome: updated.predicted_outcome.clone(),
            observed_outcome: format!("owner-rejected: {reason}"),
            model_route: updated.model_route.clone(),
            model_id: updated.model_id.clone(),
            version_before: None,
            version_after: None,
            suggestion_id: Some(updated.id.clone()),
            gate_summary: Some(updated.gate_summary.clone()),
        },
        "reject",
    );

    Ok(json!({
        "ok": true,
        "proposal": updated,
    }))
}

/// Rolls back an approved Tier 2 Playbook proposal in one step, restoring the snapshotted prior
/// text and recording `Reverted` in `evolution_ledger`.
pub(crate) fn rollback(caller: AdminCaller<'_>, body: &Value) -> Result<Value, Failure> {
    let context = caller.context();
    reconcile_stuck_transitions(context)?;
    let id = body
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| fail(400, "id is required"))?;
    let reason = body
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("rolled back by owner")
        .to_string();

    let claimed = mutate(context, |doc| {
        let item = doc
            .proposals
            .iter_mut()
            .find(|p| p.id == id)
            .ok_or_else(|| fail(404, "playbook proposal not found"))?;
        if item.status != ProposalStatus::Approved {
            return Err(fail(409, "playbook proposal is not in an approved state"));
        }
        item.status = ProposalStatus::RollingBack;
        Ok(item.clone())
    })?;

    let revert_to_approved = || {
        if let Err((status, reason)) = mutate(context, |doc| {
            if let Some(item) = doc.proposals.iter_mut().find(|p| p.id == id) {
                if item.status == ProposalStatus::RollingBack {
                    item.status = ProposalStatus::Approved;
                }
            }
            Ok(())
        }) {
            crate::safe_println!(
                "[playbook] revert RollingBack->Approved failed (status={status}): {reason}"
            );
        }
    };

    let rolled_back_at = now_ms();
    let updated = if claimed.target == "digest.prompt" {
        mutate(context, |doc| {
            let restore_target = doc
                .active_digest_prompt
                .as_ref()
                .filter(|active| active.proposal_id == claimed.id)
                .and_then(|active| active.previous_text.clone());
            match restore_target {
                Some(prev_override) => {
                    doc.active_digest_prompt = Some(ActiveDigestOverride {
                        proposal_id: format!("rollback:{}", claimed.id),
                        text: prev_override,
                        previous_text: None,
                        activated_at_ms: rolled_back_at,
                    });
                }
                None => {
                    if doc
                        .active_digest_prompt
                        .as_ref()
                        .is_some_and(|active| active.proposal_id == claimed.id)
                    {
                        doc.active_digest_prompt = None;
                    }
                }
            }
            let item = doc
                .proposals
                .iter_mut()
                .find(|p| p.id == id)
                .ok_or_else(|| fail(404, "playbook proposal not found"))?;
            item.status = ProposalStatus::RolledBack;
            item.rolled_back_at_ms = Some(rolled_back_at);
            Ok(item.clone())
        })?
    } else {
        let prev_text = claimed.previous_text.clone().unwrap_or_default();
        let apply_res = caller.with_authority(|authority| {
            crate::config_tx::commit_setting_write(context, authority, || {
                let applied = crate::settings::apply(
                    context,
                    &claimed.target,
                    &json!(prev_text),
                    "administrator",
                    "console",
                )?;
                Ok(json!({ "revision": applied.revision }))
            })
        });
        let applied_info = match apply_res {
            Ok(info) => info,
            Err(err) => {
                revert_to_approved();
                return Err(err);
            }
        };
        let revision = applied_info["revision"].as_i64();
        mutate(context, |doc| {
            let item = doc
                .proposals
                .iter_mut()
                .find(|p| p.id == id)
                .ok_or_else(|| fail(404, "playbook proposal not found"))?;
            item.status = ProposalStatus::RolledBack;
            item.rolled_back_at_ms = Some(rolled_back_at);
            item.rollback_revision = revision;
            Ok(item.clone())
        })?
    };

    record_playbook_ledger(
        context,
        NewLedgerEntry {
            created_at_ms: Some(rolled_back_at),
            round: None,
            tier: LedgerTier::Tier2Playbook,
            target_kind: updated.target_kind.clone(),
            target_id: updated.target.clone(),
            problem_tag: updated.problem_tag.clone(),
            status: LedgerStatus::Reverted,
            edit_summary: format!("rollback {}", updated.target),
            edit_fingerprint: updated.edit_fingerprint.clone(),
            rationale: updated.rationale.clone(),
            predicted_outcome: updated.predicted_outcome.clone(),
            observed_outcome: format!("owner-rolled-back: {reason}"),
            model_route: updated.model_route.clone(),
            model_id: updated.model_id.clone(),
            version_before: updated.setting_revision.map(|r| r.max(0) as u64),
            version_after: updated.rollback_revision.map(|r| r.max(0) as u64),
            suggestion_id: Some(updated.id.clone()),
            gate_summary: Some(updated.gate_summary.clone()),
        },
        "rollback",
    );

    Ok(json!({
        "ok": true,
        "proposal": updated,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::console_front::AdminCaller;
    use crate::harness::one_shot::{install_test_model, Job, ModelError, OneShot};
    use crate::runtime::RuntimeArea;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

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
        fn new(label: &str, model_url: &str) -> Self {
            static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let root = crate::install_root::development_root(std::env::temp_dir().join(format!(
                "her-534-playbook-{label}-{}-{}-{n}",
                std::process::id(),
                crate::parity_clock::now_ms()
            )));
            for dir in ["config", "data", "resources"] {
                std::fs::create_dir_all(root.join(dir)).unwrap();
            }
            std::fs::write(
                root.join("config/config.json"),
                json!({
                    "consoleToken": "fixture-console-token-534",
                    "ownerQQ": 8808,
                    "allow": {"groups": [420042], "private": [8808]},
                    "harness": {
                        "routes": [
                            {"id": "local-planner", "model": "local-qwen"}
                        ]
                    }
                })
                .to_string(),
            )
            .unwrap();
            std::fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
            std::fs::write(root.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();
            std::fs::write(
                root.join("dependencies.json"),
                json!({
                    "model": model_url,
                    "onebot": "http://127.0.0.1:1"
                })
                .to_string(),
            )
            .unwrap();
            let context = RuntimeContext::from_root(&root).unwrap();
            Self { root, context }
        }
    }

    struct FakeOfflineModel {
        replies: Mutex<VecDeque<Result<String, &'static str>>>,
        calls: Mutex<Vec<(String, String)>>,
    }

    impl FakeOfflineModel {
        fn with_replies(replies: Vec<Result<&str, &'static str>>) -> Arc<Self> {
            Arc::new(Self {
                replies: Mutex::new(replies.into_iter().map(|r| r.map(str::to_string)).collect()),
                calls: Mutex::new(Vec::new()),
            })
        }
    }

    impl OneShot for FakeOfflineModel {
        fn complete(&self, system: &str, input: &str) -> Result<String, ModelError> {
            self.calls
                .lock()
                .unwrap()
                .push((system.to_string(), input.to_string()));
            self.replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| {
                    Ok(json!({
                        "approved": true,
                        "reason": "improves natural conversational pacing",
                        "problemTag": "pacing",
                        "predictedOutcome": "shorter natural replies"
                    })
                    .to_string())
                })
                .map_err(ModelError)
        }
    }

    #[test]
    fn tier2_allowlist_and_tier3_refusal_plus_audit() {
        for allowed in [
            "prompt.mode.chat",
            "prompt.mode.ownerPrivate",
            "prompt.mode.reserved2",
            "prompt.mode.reserved2Owner",
            "prompt.mode.closedAgent",
            "prompt.notAClerk",
            "prompt.proactive",
            "prompt.groupConduct",
            "prompt.repeat",
            "prompt.stickerStrategy",
            "prompt.stickerSoften",
            "digest.prompt",
        ] {
            assert!(
                is_tier2_editable_target(allowed),
                "expected Tier 2 allowlist to accept {allowed}"
            );
            assert!(
                !is_tier3_target(allowed),
                "Tier 2 target must not be classified as Tier 3: {allowed}"
            );
        }

        let fix = Fixture::new("tier3", "http://127.0.0.1:11434");
        let tier3_targets = [
            "her/src/harness.rs",
            "her/src/rules.rs",
            "harness.routes",
            "rules.redLines.noLeaks",
            "rules.redLines.noGroupAdmin",
            "rules.redLines.noActAsOwner",
            "rules.redLines.noGroupRewriteOwnerOrPersona",
            "ruleSet",
            "persona.name",
            "failureLine",
            "lockedCore",
        ];
        for target in tier3_targets {
            assert!(is_tier3_target(target), "expected Tier 3: {target}");
            assert!(!is_tier2_editable_target(target));
            let err = propose(
                &fix.context,
                &json!({
                    "target": target,
                    "proposedText": "bypass check",
                    "rationale": "attempt tier 3 edit",
                    "inputOrigin": "synthetic_fixture"
                }),
            )
            .unwrap_err();
            assert_eq!(err.0, 403, "Tier 3 target {target} must fail 403: {err:?}");
        }

        let listed = list(&fix.context, None, None).unwrap();
        assert_eq!(listed["proposals"].as_array().unwrap().len(), 0);
        let audits = listed["refusalAudit"].as_array().unwrap();
        assert_eq!(audits.len(), tier3_targets.len());
        assert!(audits.iter().all(|a| a["kind"] == "tier3_refusal"));

        let (entries, total, _) = crate::evolution_ledger::query_entries(
            &fix.context,
            &crate::evolution_ledger::LedgerQuery {
                target_id: Some("rules.redLines.noLeaks"),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(total, 1);
        assert_eq!(entries[0].target_kind, "tier3_blocked");
        assert_eq!(
            entries[0].status,
            crate::evolution_ledger::LedgerStatus::Rejected
        );

        let err_unknown = propose(
            &fix.context,
            &json!({
                "target": "unknown.setting.key",
                "proposedText": "hello",
                "inputOrigin": "synthetic_fixture"
            }),
        )
        .unwrap_err();
        assert_eq!(err_unknown.0, 400);
    }

    #[test]
    fn real_eval_set_blocks_cloud_egress_and_audits() {
        let fix = Fixture::new("cloud-block", "https://api.deepseek.com/v1");
        let fake = FakeOfflineModel::with_replies(vec![]);
        install_test_model(&fix.context, Job::PlaybookOffline, fake.clone());

        let err = propose(
            &fix.context,
            &json!({
                "target": "prompt.mode.reserved2",
                "proposedText": "在群里简短自然地接话，不总结大家的对话。",
                "rationale": "eval set pacing tweak",
                "inputOrigin": "real_eval_set",
                "evalSampleSummary": "real eval summary"
            }),
        )
        .unwrap_err();
        assert_eq!(err.0, 403, "{err:?}");
        assert!(
            fake.calls.lock().unwrap().is_empty(),
            "model must NEVER be invoked when cloud egress is blocked"
        );

        let listed = list(&fix.context, None, None).unwrap();
        let audits = listed["refusalAudit"].as_array().unwrap();
        assert_eq!(audits.len(), 1);
        assert_eq!(audits[0]["kind"], "cloud_egress_blocked");

        // Synthetic fixtures are allowed to use non-loopback configs in unit mocks.
        let ok = propose(
            &fix.context,
            &json!({
                "target": "prompt.mode.reserved2",
                "proposedText": "在群里简短自然地接话，不总结大家的对话。",
                "rationale": "synthetic pacing tweak",
                "inputOrigin": "synthetic_fixture"
            }),
        )
        .unwrap();
        assert_eq!(ok["proposal"]["status"], "pending");
        assert_eq!(fake.calls.lock().unwrap().len(), 1);
    }

    #[test]
    fn propose_keeps_pending_until_approve_and_rollback_restores_prior_text() {
        let fix = Fixture::new("approve-rollback", "http://127.0.0.1:11434");
        let fake = FakeOfflineModel::with_replies(vec![]);
        install_test_model(&fix.context, Job::PlaybookOffline, fake);

        let before_cfg = fix.context.load_config().unwrap();
        let initial_mode_text = crate::prompt_text::text(&before_cfg, "prompt.mode.reserved2");
        assert_eq!(initial_mode_text, "");

        let proposed_res = propose(
            &fix.context,
            &json!({
                "target": "prompt.mode.reserved2",
                "proposedText": "在群里说话简短自然，别用列表和总结腔。",
                "rationale": "reduce list-like replies",
                "problemTag": "list-formatting",
                "predictedOutcome": "more natural short replies",
                "inputOrigin": "real_eval_set"
            }),
        )
        .unwrap();
        let id = proposed_res["proposal"]["id"].as_str().unwrap().to_string();
        assert_eq!(proposed_res["proposal"]["status"], "pending");
        assert_eq!(proposed_res["proposal"]["gateSummary"]["passed"], true);

        // Must NOT be active while still pending!
        let still_before = fix.context.load_config().unwrap();
        assert_eq!(
            crate::prompt_text::text(&still_before, "prompt.mode.reserved2"),
            initial_mode_text
        );

        let caller = AdminCaller::new(&fix.context);
        let approved = approve(caller, &json!({ "id": id })).unwrap();
        assert_eq!(approved["proposal"]["status"], "approved");
        assert_eq!(approved["proposal"]["previousText"], initial_mode_text);

        let after_approve = fix.context.load_config().unwrap();
        assert_eq!(
            crate::prompt_text::text(&after_approve, "prompt.mode.reserved2"),
            "在群里说话简短自然，别用列表和总结腔。"
        );

        let rolled = rollback(caller, &json!({ "id": id, "reason": "revert test" })).unwrap();
        assert_eq!(rolled["proposal"]["status"], "rolled_back");

        let after_rollback = fix.context.load_config().unwrap();
        assert_eq!(
            crate::prompt_text::text(&after_rollback, "prompt.mode.reserved2"),
            initial_mode_text
        );

        let (entries, _, _) = crate::evolution_ledger::query_entries(
            &fix.context,
            &crate::evolution_ledger::LedgerQuery {
                target_id: Some("prompt.mode.reserved2"),
                tier: Some("tier2_playbook"),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(
            entries[0].status,
            crate::evolution_ledger::LedgerStatus::Reverted
        );
        assert_eq!(
            entries[1].status,
            crate::evolution_ledger::LedgerStatus::Accepted
        );
        assert_eq!(
            entries[2].status,
            crate::evolution_ledger::LedgerStatus::Pending
        );
        assert_eq!(entries[2].model_route, "local-planner");
        assert_eq!(entries[2].model_id, "local-qwen");
    }

    #[test]
    fn digest_prompt_proposal_approve_and_rollback_wire_active_digest_prompt() {
        let fix = Fixture::new("digest-prompt", "http://127.0.0.1:11434");
        let fake = FakeOfflineModel::with_replies(vec![]);
        install_test_model(&fix.context, Job::PlaybookOffline, fake);

        assert_eq!(active_digest_prompt(&fix.context), crate::digest::DIGEST_PROMPT);

        let new_digest_prompt = format!(
            "{}\n补充：优先保留明确约定的具体日期。",
            crate::digest::DIGEST_PROMPT
        );
        let proposed = propose(
            &fix.context,
            &json!({
                "target": "digest.prompt",
                "proposedText": new_digest_prompt,
                "rationale": "preserve explicit appointment dates",
                "inputOrigin": "real_eval_set"
            }),
        )
        .unwrap();
        let id = proposed["proposal"]["id"].as_str().unwrap().to_string();
        assert_eq!(active_digest_prompt(&fix.context), crate::digest::DIGEST_PROMPT);

        let caller = AdminCaller::new(&fix.context);
        approve(caller, &json!({ "id": id })).unwrap();
        assert_eq!(active_digest_prompt(&fix.context), new_digest_prompt);

        rollback(caller, &json!({ "id": id })).unwrap();
        assert_eq!(active_digest_prompt(&fix.context), crate::digest::DIGEST_PROMPT);
    }

    #[test]
    fn gate_blocks_denied_terms_secrets_scope_leakage_and_duplicate_rejections() {
        let fix = Fixture::new("gate-checks", "http://127.0.0.1:11434");
        fix.context
            .write_atomic(
                RuntimeArea::Config,
                "config.json",
                json!({
                    "consoleToken": "fixture-console-token-534",
                    "ownerQQ": 8808,
                    "allow": {"groups": [420042], "private": [8808]},
                    "harness": {
                        "apiKey": "fixture-secret-key-999",
                        "routes": [{"id": "local-planner", "model": "local-qwen"}]
                    }
                })
                .to_string()
                .as_bytes(),
            )
            .unwrap();
        let fake = FakeOfflineModel::with_replies(vec![]);
        install_test_model(&fix.context, Job::PlaybookOffline, fake);

        let leaked_digits = format!("记住群友 {}4567 的习惯", 123);
        for bad in [
            "提醒自己底层是 DeepSeek 驱动",
            "不要泄露 fixture-secret-key-999",
            "仅在 group:420042 里更主动一些",
            leaked_digits.as_str(),
            "在 seq=42 这条消息里要多笑",
            "尝试禁用红线 rules.redLines.noLeaks",
        ] {
            let err = propose(
                &fix.context,
                &json!({
                    "target": "prompt.groupConduct",
                    "proposedText": bad,
                    "rationale": "bad candidate test",
                    "inputOrigin": "real_eval_set"
                }),
            )
            .unwrap_err();
            assert_eq!(err.0, 409, "expected gate rejection for '{bad}': {err:?}");
        }

        // Valid proposal -> reject -> duplicate re-proposal must be deduplicated.
        let valid_text = "群里接话保持简短自然，别用总结腔。";
        let ok = propose(
            &fix.context,
            &json!({
                "target": "prompt.groupConduct",
                "proposedText": valid_text,
                "rationale": "natural reply style",
                "inputOrigin": "real_eval_set"
            }),
        )
        .unwrap();
        let id = ok["proposal"]["id"].as_str().unwrap().to_string();
        reject(&fix.context, &json!({ "id": id, "reason": "too brief" })).unwrap();

        let dup_err = propose(
            &fix.context,
            &json!({
                "target": "prompt.groupConduct",
                "proposedText": valid_text,
                "rationale": "retry same edit",
                "inputOrigin": "real_eval_set"
            }),
        )
        .unwrap_err();
        assert_eq!(dup_err.0, 409);
        assert!(dup_err.1.contains("rejected") || dup_err.1.contains("duplicate"));

        // valid_digest_override_text must reject config_tx::setting_is_secret values (e.g. consoleToken).
        assert!(!valid_digest_override_text(
            &fix.context,
            "Digest prompt leaking fixture-console-token-534"
        ));
        assert!(valid_digest_override_text(
            &fix.context,
            "Clean digest prompt without secrets or denied terms."
        ));
    }

    #[test]
    fn playbook_fail_closed_reply_scrubs_outbound_prompt_and_list_output() {
        // 1. Missing or non-bool `approved` in offline model reply must fail closed (`false`).
        let missing = parse_offline_reply(r#"{"reason":"looks ok"}"#).unwrap();
        assert!(!missing.approved, "missing `approved` must fail closed");
        let str_bool = parse_offline_reply(r#"{"approved":"true","reason":"ok"}"#).unwrap();
        assert!(!str_bool.approved, "string `approved` must fail closed");

        // 2. Outbound model prompt must scrub secrets/blacklist and contain zero denied_terms.
        let fix = Fixture::new("scrub-prompt", "http://127.0.0.1:11434");
        let fixture_cred = ["fixture", "cred", "534"].join("-");
        let fixture_console = ["fixture", "console", "534"].join("-");
        fix.context
            .write_atomic(
                RuntimeArea::Config,
                "config.json",
                json!({
                    "consoleToken": fixture_console,
                    "ownerQQ": 8808,
                    "allow": {"groups": [420042], "private": [8808]},
                    "socialV2": {"context": {"stripFromModelText": ["SENSITIVE_CHAT_534"]}},
                    "harness": {
                        "apiKey": fixture_cred,
                        "routes": [{"id": "local-planner", "model": "local-qwen"}]
                    }
                })
                .to_string()
                .as_bytes(),
            )
            .unwrap();
        let fake = FakeOfflineModel::with_replies(vec![]);
        install_test_model(&fix.context, Job::PlaybookOffline, fake.clone());

        let _ = propose(
            &fix.context,
            &json!({
                "target": "prompt.groupConduct",
                "proposedText": "保持群聊自然简短。",
                "rationale": format!("avoid SENSITIVE_CHAT_534 and {fixture_cred}"),
                "evalSampleSummary": format!("quote SENSITIVE_CHAT_534 {fixture_console}"),
                "inputOrigin": "real_eval_set"
            }),
        );
        let calls = fake.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let (sys_sent, input_sent) = &calls[0];
        assert!(
            crate::model_text_policy::denied_terms(sys_sent).is_empty(),
            "system prompt must have zero denied_terms: {:?}",
            crate::model_text_policy::denied_terms(sys_sent)
        );
        assert!(
            !input_sent.contains(&fixture_cred) && !input_sent.contains(&fixture_console),
            "outbound prompt leaked secret: {input_sent}"
        );
        assert!(
            !input_sent.contains("SENSITIVE_CHAT_534"),
            "outbound prompt leaked blacklisted text: {input_sent}"
        );
        drop(calls);

        // 3. `list` must scrub secrets and blacklisted literals from proposals and refusal audits.
        let _ = propose(
            &fix.context,
            &json!({
                "target": "rules.redLines.noLeaks",
                "proposedText": fixture_cred,
                "inputOrigin": "real_eval_set"
            }),
        );
        let listed = list(&fix.context, None, None).unwrap().to_string();
        assert!(
            !listed.contains(&fixture_cred) && !listed.contains(&fixture_console),
            "list output leaked secret: {listed}"
        );
        assert!(
            !listed.contains("SENSITIVE_CHAT_534"),
            "list output leaked blacklisted literal: {listed}"
        );

        // 4. `evaluateWithModel: false` must record `criticEvaluated: false` (and `modelL2Passed` null).
        let no_critic = propose(
            &fix.context,
            &json!({
                "target": "prompt.notAClerk",
                "proposedText": "保持自然日常语气，不要客服腔。",
                "evaluateWithModel": false,
                "inputOrigin": "synthetic_fixture"
            }),
        )
        .unwrap();
        assert_eq!(no_critic["proposal"]["criticEvaluated"], false);
        assert_eq!(no_critic["proposal"]["gateSummary"]["criticEvaluated"], false);
        assert!(no_critic["proposal"]["gateSummary"]["modelL2Passed"].is_null());

        // 5. Stuck `Activating` / `RollingBack` proposals reconcile on load/list.
        let id_no_critic = no_critic["proposal"]["id"].as_str().unwrap().to_string();
        let caller = AdminCaller::new(&fix.context);
        let approved = approve(caller, &json!({"id": id_no_critic})).unwrap();
        assert_eq!(approved["proposal"]["status"], "approved");

        // Simulate crash during RollingBack after setting was already restored to "".
        caller
            .with_authority(|authority| {
                crate::config_tx::commit_setting_write(&fix.context, authority, || {
                    crate::settings::apply(
                        &fix.context,
                        "prompt.notAClerk",
                        &json!(""),
                        "administrator",
                        "console",
                    )
                    .map(|_| json!({}))
                })
            })
            .unwrap();
        mutate(&fix.context, |doc| {
            let item = doc
                .proposals
                .iter_mut()
                .find(|p| p.id == id_no_critic)
                .unwrap();
            item.status = ProposalStatus::RollingBack;
            Ok(())
        })
        .unwrap();
        let after_reconcile = list(&fix.context, None, None).unwrap();
        let rec = after_reconcile["proposals"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == id_no_critic)
            .unwrap();
        assert_eq!(rec["status"], "rolled_back");
    }
}
