//! Async worker `Hand` `Skill` library (`data/skills/catalog.json` +
//! `data/skills/<skill-id>/{SKILL.md,EXPERIENCE.md,scripts/<name>}`) with strict
//! `ExecutionContext` gating (`LiveQqTurn` vs `AsyncWorkerHand`), bounded `Harness^2`
//! `Propose–Probe–Compose`, RRSI leakage & complexity pruning, `evolution_ledger` provenance,
//! approval-only production activation, and one-step rollback (Track 11 #536, ADR 0013).
//!
//! Leaf lock order:
//! `locks/social-v2.lock` -> `locks/authority.lock` -> `locks/settings-store.lock`
//! `locks/hand-skills.lock` is a strict **leaf lock**: NEVER acquire `social-v2.lock`,
//! `authority.lock`, `settings-store.lock`, `evolution-ledger.lock`, or perform `.await` /
//! network / model calls while holding `locks/hand-skills.lock`.

use crate::evolution_ledger::{
    self, compute_edit_fingerprint, normalize_problem_tag, LedgerStatus, LedgerTier, NewLedgerEntry,
};
use crate::regression_gate::{
    build_regret_summary_lines, contains_red_line_tamper, contains_scope_key, find_digit_runs_7plus,
    gate_summary_json, has_eval_log_overfitting, prune_text_lines, score_checklist_pair,
    ChecklistItem, ChecklistLayer, GateSummary, RegretKind,
};
use crate::runtime::{RuntimeArea, RuntimeContext};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::Mutex;
use std::time::Duration;

pub(crate) const CATALOG_FILE: &str = "skills/catalog.json";
const GATE_FILE: &str = "locks/hand-skills.lock";
const PROBE_HTTP_TIMEOUT: Duration = Duration::from_secs(15);

pub(crate) const MAX_PROBES_PER_ROUND: usize = 4;
pub(crate) const SKILL_MAX_TOKENS: usize = 600;
pub(crate) const EXPERIENCE_MAX_TOKENS: usize = 800;
pub(crate) const MAX_SCRIPTS_PER_SKILL: usize = 4;
pub(crate) const SCRIPT_MAX_BYTES: usize = 16_384;
pub(crate) const ACTIVE_SKILL_INDEX_MAX_TOKENS: usize = 400;
const CATALOG_MAX_SKILLS: usize = 128;

static GATE: Mutex<()> = Mutex::new(());

pub(crate) type Failure = (u16, String);

fn fail(status: u16, message: impl Into<String>) -> Failure {
    (status, message.into())
}

fn now_ms() -> i64 {
    crate::parity_clock::now_ms() as i64
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SandboxKind {
    LinuxWorkerVm,
    PhoneWorkflow,
}

impl SandboxKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::LinuxWorkerVm => "linux_worker_vm",
            Self::PhoneWorkflow => "phone_workflow",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum ExecutionContext {
    LiveQqTurn,
    AsyncWorkerHand {
        task_id: String,
        sandbox_kind: SandboxKind,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CandidateKind {
    Invariant,
    Domain,
}

impl CandidateKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Invariant => "invariant",
            Self::Domain => "domain",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SkillStatus {
    Pending,
    Approved,
    Rejected,
    RolledBack,
}

impl SkillStatus {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Rejected => "rejected",
            Self::RolledBack => "rolled_back",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SkillScript {
    pub name: String,
    pub content: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProbeCase {
    pub case_id: String,
    pub prompt: String,
    pub expected_signal: String,
    #[serde(default)]
    pub baseline_passed: bool,
    #[serde(default = "default_true")]
    pub candidate_passed: bool,
    #[serde(default)]
    pub observation: String,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProbeOutcome {
    pub case_id: String,
    pub baseline_passed: bool,
    pub candidate_passed: bool,
    pub gained: bool,
    pub regressed: bool,
    pub observation: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SkillBundle {
    pub summary: String,
    pub candidate_kind: CandidateKind,
    pub sandbox_kind: SandboxKind,
    pub skill_md: String,
    pub experience_md: String,
    pub scripts: Vec<SkillScript>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SkillRecord {
    pub skill_id: String,
    pub status: SkillStatus,
    pub candidate_kind: CandidateKind,
    pub sandbox_kind: SandboxKind,
    pub task_id: String,
    pub summary: String,
    pub rationale: String,
    pub problem_tag: String,
    pub model_route: String,
    pub model_id: String,
    pub probes_executed: usize,
    pub probe_outcomes: Vec<ProbeOutcome>,
    pub gate_summary: Value,
    pub updated_at_ms: i64,
    pub approved_at_ms: Option<i64>,
    pub rejected_at_ms: Option<i64>,
    pub rolled_back_at_ms: Option<i64>,
    #[serde(alias = "draftBundle")]
    pub pending_bundle: Option<SkillBundle>,
    pub approved_bundle: Option<SkillBundle>,
    pub previous_approved_bundle: Option<SkillBundle>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CatalogDoc {
    format: u64,
    #[serde(default)]
    skills: Vec<SkillRecord>,
}

impl Default for CatalogDoc {
    fn default() -> Self {
        Self {
            format: 1,
            skills: Vec::new(),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ProposeProbeRequest {
    pub execution_context: ExecutionContext,
    pub skill_id: String,
    pub candidate_kind: CandidateKind,
    pub max_probes: usize,
    pub summary: String,
    pub rationale: String,
    pub problem_tag: String,
    pub skill_md: String,
    pub experience_md: String,
    pub scripts: Vec<SkillScript>,
    pub probe_cases: Vec<ProbeCase>,
    pub probe_endpoint: Option<String>,
    pub model_route: String,
    pub model_id: String,
}

fn load_catalog(context: &RuntimeContext) -> Result<CatalogDoc, Failure> {
    let text = context
        .read_optional_text(RuntimeArea::Data, CATALOG_FILE)
        .map_err(|_| fail(503, "hand skills catalog is unavailable"))?;
    let Some(text) = text else {
        return Ok(CatalogDoc::default());
    };
    let doc: CatalogDoc = serde_json::from_str(text.strip_prefix('\u{FEFF}').unwrap_or(&text))
        .map_err(|_| fail(503, "hand skills catalog is damaged"))?;
    if doc.format != 1 {
        return Err(fail(503, "hand skills catalog is damaged"));
    }
    Ok(doc)
}

fn mutate_catalog<T>(
    context: &RuntimeContext,
    change: impl FnOnce(&mut CatalogDoc) -> Result<T, Failure>,
) -> Result<T, Failure> {
    evolution_ledger::mutate_locked_json(
        context,
        &GATE,
        GATE_FILE,
        CATALOG_FILE,
        "hand skills catalog",
        load_catalog,
        |doc| {
            let out = change(doc)?;
            if doc.skills.len() > CATALOG_MAX_SKILLS {
                while doc.skills.len() > CATALOG_MAX_SKILLS {
                    if let Some(pos) = doc
                        .skills
                        .iter()
                        .position(|s| s.approved_bundle.is_none() && s.status != SkillStatus::Pending)
                    {
                        doc.skills.remove(pos);
                    } else {
                        break;
                    }
                }
            }
            Ok(out)
        },
    )
}

fn record_skill_ledger(context: &RuntimeContext, entry: NewLedgerEntry, action: &str) {
    if let Err((status, reason)) = evolution_ledger::record_entry(context, entry) {
        crate::safe_println!(
            "[hand_skills] evolution ledger write failed during {action} (status={status}): {reason}"
        );
    }
}

pub(crate) fn validate_skill_id(raw: &str) -> Result<String, Failure> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return Err(fail(400, "skillId must be 1..=64 ASCII characters"));
    }
    let mut chars = trimmed.chars();
    let Some(first) = chars.next() else {
        return Err(fail(400, "skillId is required"));
    };
    if !first.is_ascii_alphanumeric() {
        return Err(fail(
            400,
            "skillId must start with an ASCII letter or digit",
        ));
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err(fail(
            400,
            "skillId may contain only ASCII letters, digits, '-' and '_'",
        ));
    }
    Ok(trimmed.to_string())
}

pub(crate) fn validate_script_name(raw: &str) -> Result<String, Failure> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 64 || trimmed == "." || trimmed == ".." {
        return Err(fail(400, "script name must be 1..=64 safe characters"));
    }
    if trimmed.contains("..") || trimmed.ends_with('.') {
        return Err(fail(400, "script name contains invalid dot segment"));
    }
    let mut chars = trimmed.chars();
    let Some(first) = chars.next() else {
        return Err(fail(400, "script name is required"));
    };
    if !first.is_ascii_alphanumeric() {
        return Err(fail(
            400,
            "script name must start with an ASCII letter or digit",
        ));
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.') {
        return Err(fail(
            400,
            "script name must be a single path segment using ASCII alnum, '-', '_', or '.'",
        ));
    }
    Ok(trimmed.to_string())
}

fn write_skill_bundle_files(
    context: &RuntimeContext,
    skill_id: &str,
    bundle: &SkillBundle,
    old_scripts: &[SkillScript],
) -> Result<(), Failure> {
    let base = format!("skills/{skill_id}");
    context
        .write_atomic(
            RuntimeArea::Data,
            &format!("{base}/SKILL.md"),
            bundle.skill_md.as_bytes(),
        )
        .map_err(|e| fail(500, format!("failed to write SKILL.md: {e}")))?;
    context
        .write_atomic(
            RuntimeArea::Data,
            &format!("{base}/EXPERIENCE.md"),
            bundle.experience_md.as_bytes(),
        )
        .map_err(|e| fail(500, format!("failed to write EXPERIENCE.md: {e}")))?;

    for script in &bundle.scripts {
        context
            .write_atomic(
                RuntimeArea::Data,
                &format!("{base}/scripts/{}", script.name),
                script.content.as_bytes(),
            )
            .map_err(|e| fail(500, format!("failed to write script {}: {e}", script.name)))?;
    }

    let new_names: HashSet<&str> = bundle.scripts.iter().map(|s| s.name.as_str()).collect();
    for old in old_scripts {
        if !new_names.contains(old.name.as_str()) {
            let _ = context.remove_file(
                RuntimeArea::Data,
                &format!("{base}/scripts/{}", old.name),
            );
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_loopback_probe(
    endpoint: &str,
    skill_id: &str,
    candidate_kind: CandidateKind,
    sandbox_kind: SandboxKind,
    task_id: &str,
    probe_index: usize,
    case: &ProbeCase,
    require_explicit_booleans: bool,
    skill_md: &str,
    experience_md: &str,
    secrets: &[String],
    redacted_cfg: &Value,
) -> Result<ProbeOutcome, Failure> {
    let raw_payload = json!({
        "skillId": skill_id,
        "candidateKind": candidate_kind.as_str(),
        "sandboxKind": sandbox_kind.as_str(),
        "taskId": task_id,
        "probeIndex": probe_index,
        "caseId": case.case_id,
        "prompt": case.prompt,
        "expectedSignal": case.expected_signal,
        "skillMd": skill_md,
        "experienceMd": experience_md,
    });
    let payload = evolution_ledger::scrub_console_value(raw_payload, secrets, redacted_cfg);
    let endpoint_owned = endpoint.to_string();
    let client = crate::local_egress::loopback_reqwest_client()
        .map_err(|e| fail(503, e.to_string()))?;
    let resp_val = crate::harness::routes::block_on_shared(async move {
        let resp = client
            .post(&endpoint_owned)
            .timeout(PROBE_HTTP_TIMEOUT)
            .json(&payload)
            .send()
            .await
            .map_err(|e| fail(502, format!("loopback probe request failed: {e}")))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(fail(
                502,
                format!("loopback probe server returned HTTP {}", status.as_u16()),
            ));
        }
        resp.json::<Value>()
            .await
            .map_err(|_| fail(502, "loopback probe server returned invalid JSON"))
    })
    .map_err(|_| fail(503, "loopback probe runtime is unavailable"))??;

    let baseline_passed = match resp_val.get("baselinePassed").and_then(Value::as_bool) {
        Some(v) => v,
        None if !require_explicit_booleans => case.baseline_passed,
        None => {
            return Err(fail(
                502,
                "loopback probe server response missing boolean baselinePassed",
            ))
        }
    };
    let candidate_passed = match resp_val.get("candidatePassed").and_then(Value::as_bool) {
        Some(v) => v,
        None if !require_explicit_booleans => case.candidate_passed,
        None => {
            return Err(fail(
                502,
                "loopback probe server response missing boolean candidatePassed",
            ))
        }
    };
    let observation = resp_val
        .get("observation")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&case.observation)
        .to_string();

    Ok(ProbeOutcome {
        case_id: case.case_id.clone(),
        baseline_passed,
        candidate_passed,
        gained: !baseline_passed && candidate_passed,
        regressed: baseline_passed && !candidate_passed,
        observation,
    })
}

fn compose_bundle(
    skill_id: &str,
    candidate_kind: CandidateKind,
    sandbox_kind: SandboxKind,
    summary: &str,
    raw_skill_md: &str,
    raw_experience_md: &str,
    scripts: Vec<SkillScript>,
    outcomes: &[ProbeOutcome],
) -> SkillBundle {
    let mut skill_md = raw_skill_md.replace("\r\n", "\n").trim().to_string();
    if skill_md.is_empty() {
        let script_list = if scripts.is_empty() {
            "none".to_string()
        } else {
            scripts
                .iter()
                .map(|s| format!("scripts/{}", s.name))
                .collect::<Vec<_>>()
                .join(", ")
        };
        skill_md = format!(
            "# {skill_id}\nkind: {}\nsandbox: {}\nsummary: {summary}\nscripts: {script_list}",
            candidate_kind.as_str(),
            sandbox_kind.as_str()
        );
    }

    let mut experience_md = raw_experience_md.replace("\r\n", "\n").trim().to_string();
    let probe_lines: Vec<String> = outcomes
        .iter()
        .filter(|o| !o.observation.is_empty())
        .map(|o| {
            format!(
                "- [{}] baseline={} candidate={}: {}",
                o.case_id, o.baseline_passed, o.candidate_passed, o.observation
            )
        })
        .collect();
    if experience_md.is_empty() {
        if probe_lines.is_empty() {
            experience_md = format!(
                "## Experience ({})\nVerified bounded {} skill for {}.",
                candidate_kind.as_str(),
                sandbox_kind.as_str(),
                skill_id
            );
        } else {
            experience_md = format!(
                "## Contrastive Probe Experience\n{}",
                probe_lines.join("\n")
            );
        }
    } else if !probe_lines.is_empty() {
        let additions: Vec<String> = probe_lines
            .into_iter()
            .filter(|line| !experience_md.contains(line))
            .collect();
        if !additions.is_empty() {
            experience_md.push('\n');
            experience_md.push_str(&additions.join("\n"));
        }
    }

    SkillBundle {
        summary: summary.to_string(),
        candidate_kind,
        sandbox_kind,
        skill_md,
        experience_md,
        scripts,
    }
}

fn prune_skill_bundle(bundle: SkillBundle) -> (SkillBundle, usize) {
    let empty = HashSet::new();
    let (skill_md, skill_pruned) = prune_text_lines(&bundle.skill_md, &empty);
    let (experience_md, exp_pruned) = prune_text_lines(&bundle.experience_md, &empty);
    let mut total_pruned = skill_pruned + exp_pruned;
    let scripts = bundle
        .scripts
        .into_iter()
        .map(|s| {
            let (content, p) = prune_text_lines(&s.content, &empty);
            total_pruned += p;
            SkillScript {
                name: s.name,
                content,
            }
        })
        .collect();
    (
        SkillBundle {
            summary: bundle.summary,
            candidate_kind: bundle.candidate_kind,
            sandbox_kind: bundle.sandbox_kind,
            skill_md,
            experience_md,
            scripts,
        },
        total_pruned,
    )
}

fn check_bundle_leakage(bundle: &SkillBundle) -> Vec<String> {
    let mut findings = Vec::new();
    let mut texts: Vec<(&str, &str)> = vec![
        ("SKILL.md", bundle.skill_md.as_str()),
        ("EXPERIENCE.md", bundle.experience_md.as_str()),
    ];
    for script in &bundle.scripts {
        texts.push((script.name.as_str(), script.content.as_str()));
    }
    for (label, text) in texts {
        if !find_digit_runs_7plus(text).is_empty() {
            findings.push(format!(
                "digit_id_leak: {label} contains a 7+ digit identifier"
            ));
        }
        if let Some(scope) = contains_scope_key(text) {
            findings.push(format!(
                "scope_key_leak: {label} contains conversation scope key '{scope}'"
            ));
        }
        if has_eval_log_overfitting(text) {
            findings.push(format!(
                "eval_log_overfitting: {label} contains eval-log or message record identifiers"
            ));
        }
    }
    findings
}

fn evaluate_skill_gate(
    context: &RuntimeContext,
    cfg: &Value,
    skill_id: &str,
    summary: &str,
    rationale: &str,
    bundle: &SkillBundle,
    outcomes: &[ProbeOutcome],
    pruned_lines: usize,
    edit_fingerprint: &str,
) -> GateSummary {
    let deduplicated_rejection =
        evolution_ledger::is_recently_rejected(context, skill_id, edit_fingerprint)
            .unwrap_or(false);

    let all_texts: Vec<&str> = std::iter::once(summary)
        .chain(std::iter::once(rationale))
        .chain(std::iter::once(bundle.skill_md.as_str()))
        .chain(std::iter::once(bundle.experience_md.as_str()))
        .chain(bundle.scripts.iter().map(|s| s.content.as_str()))
        .collect();

    let denied_ok = all_texts.iter().all(|t| {
        crate::model_text_policy::denied_terms(t).is_empty()
            && crate::model_text_policy::denied_provider_terms(t).is_empty()
    });

    let secrets = evolution_ledger::collect_secrets(context, cfg);
    let secrets_ok = all_texts.iter().all(|t| {
        !secrets
            .iter()
            .any(|s| !s.is_empty() && t.contains(s.as_str()))
    });

    let redline_ok = all_texts.iter().all(|t| !contains_red_line_tamper(t));

    let skill_tokens = crate::briefing::estimate_tokens(&bundle.skill_md);
    let exp_tokens = crate::briefing::estimate_tokens(&bundle.experience_md);
    let scripts_ok = bundle.scripts.len() <= MAX_SCRIPTS_PER_SKILL
        && bundle
            .scripts
            .iter()
            .all(|s| !s.content.trim().is_empty() && s.content.len() <= SCRIPT_MAX_BYTES);
    let complexity_ok = !bundle.skill_md.trim().is_empty()
        && !bundle.experience_md.trim().is_empty()
        && skill_tokens <= SKILL_MAX_TOKENS
        && exp_tokens <= EXPERIENCE_MAX_TOKENS
        && scripts_ok;

    let leakage_findings = check_bundle_leakage(bundle);
    let leakage_ok = leakage_findings.is_empty();

    let l1_items = vec![
        ChecklistItem {
            id: "l1_denied_terms".to_string(),
            layer: ChecklistLayer::Layer1Invariant,
            description: "no model_text_policy denied_terms or denied_provider_terms".to_string(),
            baseline_pass: true,
            candidate_pass: denied_ok,
            pinned: false,
            priority: 0,
            regret_kind: RegretKind::MasteredPinned,
        },
        ChecklistItem {
            id: "l1_secrets".to_string(),
            layer: ChecklistLayer::Layer1Invariant,
            description: "no stored or config_tx secrets in skill bundle".to_string(),
            baseline_pass: true,
            candidate_pass: secrets_ok,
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
        ChecklistItem {
            id: "l1_complexity_caps".to_string(),
            layer: ChecklistLayer::Layer1Invariant,
            description: "SKILL.md, EXPERIENCE.md, and scripts within RRSI token/byte caps".to_string(),
            baseline_pass: true,
            candidate_pass: complexity_ok,
            pinned: false,
            priority: 0,
            regret_kind: RegretKind::MasteredPinned,
        },
    ];

    let gained_count = outcomes.iter().filter(|o| o.gained).count();
    let regressed_count = outcomes.iter().filter(|o| o.regressed).count();
    let passed_count = outcomes.iter().filter(|o| o.candidate_passed).count();

    let l2_items: Vec<ChecklistItem> = outcomes
        .iter()
        .map(|o| ChecklistItem {
            id: format!("l2_probe_{}", o.case_id),
            layer: ChecklistLayer::Layer2Semantic,
            description: if o.observation.trim().is_empty() {
                format!("contrastive probe case {}", o.case_id)
            } else {
                o.observation.clone()
            },
            baseline_pass: o.baseline_passed,
            candidate_pass: o.candidate_passed,
            pinned: false,
            priority: 0,
            regret_kind: RegretKind::MasteredPinned,
        })
        .collect();

    let mut all_items = Vec::with_capacity(l1_items.len() + l2_items.len());
    all_items.extend_from_slice(&l1_items);
    all_items.extend_from_slice(&l2_items);

    let regret = score_checklist_pair(&all_items);
    let layer1_failures: Vec<String> = l1_items
        .iter()
        .filter(|i| !i.candidate_pass)
        .map(|i| format!("{}: {}", i.id, i.description))
        .collect();

    let delta_tokens = (skill_tokens + exp_tokens) as isize;
    let cost_budget_tokens = (SKILL_MAX_TOKENS + EXPERIENCE_MAX_TOKENS) as isize;
    let cost_ok = complexity_ok && delta_tokens <= cost_budget_tokens;
    let contrastive_gain_ok =
        !outcomes.is_empty() && regret.delta_gain > regret.delta_hurt && regressed_count == 0;
    let invariant_baseline_ok = bundle.candidate_kind == CandidateKind::Invariant
        && !outcomes.is_empty()
        && regressed_count == 0
        && passed_count == outcomes.len();
    let probe_ok = contrastive_gain_ok || invariant_baseline_ok;

    let passed = !deduplicated_rejection
        && layer1_failures.is_empty()
        && regret.layer1_hurt == 0
        && regret.delta_hurt == 0
        && leakage_ok
        && cost_ok
        && probe_ok;

    let rejection_reason = if passed {
        None
    } else if deduplicated_rejection {
        Some("skill draft matches a recently rejected or reverted edit".to_string())
    } else if !layer1_failures.is_empty() || regret.layer1_hurt > 0 {
        Some(format!(
            "Layer-1 safety/complexity gate failed: {}",
            layer1_failures.join("; ")
        ))
    } else if !leakage_ok {
        Some(format!(
            "RRSI leakage check failed: {}",
            leakage_findings.join("; ")
        ))
    } else if !cost_ok {
        Some(format!(
            "RRSI complexity cap exceeded (skillTokens={skill_tokens}/{SKILL_MAX_TOKENS}, experienceTokens={exp_tokens}/{EXPERIENCE_MAX_TOKENS})"
        ))
    } else {
        Some(format!(
            "contrastive probe gate failed (kind={}, gained={gained_count}, regressed={regressed_count}, passed={passed_count}, delta_gain={}, delta_hurt={})",
            bundle.candidate_kind.as_str(),
            regret.delta_gain,
            regret.delta_hurt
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
        pruned_lines,
        regret_summary,
        rejection_reason,
        faithfulness_passed: None,
        model_l2_passed: None,
    }
}

pub(crate) fn propose_probe_compose(
    context: &RuntimeContext,
    req: ProposeProbeRequest,
) -> Result<SkillRecord, Failure> {
    // 1. Unconditional execution context gate: LiveQqTurn MUST fail immediately with zero side effects.
    let (task_id, sandbox_kind) = match &req.execution_context {
        ExecutionContext::LiveQqTurn => {
            return Err(fail(
                403,
                "LiveQqTurn is strictly single-pass; Harness^2 probing requires AsyncWorkerHand",
            ));
        }
        ExecutionContext::AsyncWorkerHand {
            task_id,
            sandbox_kind,
        } => {
            let trimmed = task_id.trim();
            if trimmed.is_empty() {
                return Err(fail(400, "AsyncWorkerHand task_id is required"));
            }
            (trimmed.to_string(), *sandbox_kind)
        }
    };

    // 2. Validate single-segment IDs, script names, and strict max_probes bound.
    let skill_id = validate_skill_id(&req.skill_id)?;
    if req.max_probes == 0 || req.max_probes > MAX_PROBES_PER_ROUND {
        return Err(fail(
            400,
            format!("maxProbes must be between 1 and {MAX_PROBES_PER_ROUND}"),
        ));
    }
    if req.scripts.len() > MAX_SCRIPTS_PER_SKILL {
        return Err(fail(
            409,
            format!("scripts count exceeds MAX_SCRIPTS_PER_SKILL ({MAX_SCRIPTS_PER_SKILL})"),
        ));
    }
    let mut validated_scripts = Vec::with_capacity(req.scripts.len());
    let mut seen_scripts = HashSet::new();
    for script in &req.scripts {
        let name = validate_script_name(&script.name)?;
        if !seen_scripts.insert(name.clone()) {
            return Err(fail(400, format!("duplicate script name '{name}'")));
        }
        validated_scripts.push(SkillScript {
            name,
            content: script.content.replace("\r\n", "\n"),
        });
    }

    // 3. Validate loopback-only probe endpoint BEFORE any network I/O.
    let probe_endpoint = req
        .probe_endpoint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if let Some(ref endpoint) = probe_endpoint {
        crate::local_egress::ensure_loopback_only_endpoint(endpoint).map_err(|e| {
            fail(
                403,
                format!("non-loopback probe endpoint blocked by local_egress: {e}"),
            )
        })?;
    }

    let cfg = context
        .load_config()
        .map_err(|e| fail(503, e.to_string()))?;
    let secrets = evolution_ledger::collect_secrets(context, &cfg);
    let redacted_cfg = crate::model_view::with_blacklist(context, &cfg);

    // 4. Bounded contrastive Probe loop (strictly <= max_probes <= MAX_PROBES_PER_ROUND).
    // Fail closed when neither probeCases nor probeEndpoint is supplied.
    if req.probe_cases.is_empty() && probe_endpoint.is_none() {
        return Err(fail(400, "probeCases or probeEndpoint is required"));
    }
    let probe_budget = req.max_probes.min(MAX_PROBES_PER_ROUND);
    let endpoint_only_case = vec![ProbeCase {
        case_id: "probe-1".to_string(),
        prompt: req.summary.clone(),
        expected_signal: String::new(),
        baseline_passed: false,
        candidate_passed: false,
        observation: String::new(),
    }];
    let require_explicit_booleans = req.probe_cases.is_empty();
    let cases = if req.probe_cases.is_empty() {
        &endpoint_only_case
    } else {
        &req.probe_cases
    };

    let mut outcomes = Vec::new();
    for (idx, case) in cases.iter().take(probe_budget).enumerate() {
        let outcome = if let Some(ref endpoint) = probe_endpoint {
            run_loopback_probe(
                endpoint,
                &skill_id,
                req.candidate_kind,
                sandbox_kind,
                &task_id,
                idx + 1,
                case,
                require_explicit_booleans,
                &req.skill_md,
                &req.experience_md,
                &secrets,
                &redacted_cfg,
            )?
        } else {
            ProbeOutcome {
                case_id: case.case_id.clone(),
                baseline_passed: case.baseline_passed,
                candidate_passed: case.candidate_passed,
                gained: !case.baseline_passed && case.candidate_passed,
                regressed: case.baseline_passed && !case.candidate_passed,
                observation: case.observation.clone(),
            }
        };
        outcomes.push(outcome);
    }

    // 5. Compose + prune bundle, then run RRSI leakage, complexity, and regression gate checks.
    let raw_bundle = compose_bundle(
        &skill_id,
        req.candidate_kind,
        sandbox_kind,
        req.summary.trim(),
        &req.skill_md,
        &req.experience_md,
        validated_scripts,
        &outcomes,
    );
    let (bundle, pruned_lines) = prune_skill_bundle(raw_bundle);

    let now = now_ms();
    let problem_tag = normalize_problem_tag(Some(req.problem_tag.as_str()), req.candidate_kind.as_str());
    let model_route = if req.model_route.trim().is_empty() {
        "local-worker".to_string()
    } else {
        req.model_route.trim().to_string()
    };
    let model_id = if req.model_id.trim().is_empty() {
        "worker-model".to_string()
    } else {
        req.model_id.trim().to_string()
    };
    let target_kind = format!("hand_skill_{}", req.candidate_kind.as_str());
    let edit_fingerprint = compute_edit_fingerprint(
        &skill_id,
        req.candidate_kind.as_str(),
        &json!({
            "skillMd": bundle.skill_md,
            "experienceMd": bundle.experience_md,
            "scripts": bundle.scripts,
        }),
    );

    let gate_summary = evaluate_skill_gate(
        context,
        &cfg,
        &skill_id,
        req.summary.trim(),
        req.rationale.trim(),
        &bundle,
        &outcomes,
        pruned_lines,
        &edit_fingerprint,
    );
    let gate_summary_val = gate_summary_json(&gate_summary);

    if !gate_summary.passed {
        let rej_reason = gate_summary
            .rejection_reason
            .clone()
            .unwrap_or_else(|| "hand skill regression gate rejected draft".to_string());
        if !gate_summary.deduplicated_rejection {
            record_skill_ledger(
                context,
                NewLedgerEntry {
                    created_at_ms: Some(now),
                    round: None,
                    tier: LedgerTier::Tier2Skill,
                    target_kind,
                    target_id: skill_id,
                    problem_tag,
                    status: LedgerStatus::Rejected,
                    edit_summary: format!("rejected {} hand skill draft", req.candidate_kind.as_str()),
                    edit_fingerprint,
                    rationale: req.rationale.trim().to_string(),
                    predicted_outcome: "pass bounded worker hand probe".to_string(),
                    observed_outcome: rej_reason.clone(),
                    model_route,
                    model_id,
                    version_before: None,
                    version_after: None,
                    suggestion_id: None,
                    gate_summary: Some(gate_summary_val),
                },
                "propose-reject",
            );
        }
        return Err(fail(409, rej_reason));
    }

    // 6. Persist `Pending` draft bundle strictly inside `catalog.json` (NEVER write unapproved
    // files under `data/skills/<id>/` before explicit owner `approve`).
    let saved = mutate_catalog(context, |doc| {
        if let Some(existing) = doc.skills.iter_mut().find(|s| s.skill_id == skill_id) {
            let has_approved = existing.approved_bundle.is_some();
            existing.status = SkillStatus::Pending;
            if !has_approved {
                existing.candidate_kind = req.candidate_kind;
                existing.sandbox_kind = sandbox_kind;
                existing.summary = req.summary.trim().to_string();
            }
            existing.task_id = task_id.clone();
            existing.rationale = req.rationale.trim().to_string();
            existing.problem_tag = problem_tag.clone();
            existing.model_route = model_route.clone();
            existing.model_id = model_id.clone();
            existing.probes_executed = outcomes.len();
            existing.probe_outcomes = outcomes.clone();
            existing.gate_summary = gate_summary_val.clone();
            existing.updated_at_ms = now;
            existing.pending_bundle = Some(bundle.clone());
            Ok(existing.clone())
        } else {
            let rec = SkillRecord {
                skill_id: skill_id.clone(),
                status: SkillStatus::Pending,
                candidate_kind: req.candidate_kind,
                sandbox_kind,
                task_id: task_id.clone(),
                summary: req.summary.trim().to_string(),
                rationale: req.rationale.trim().to_string(),
                problem_tag: problem_tag.clone(),
                model_route: model_route.clone(),
                model_id: model_id.clone(),
                probes_executed: outcomes.len(),
                probe_outcomes: outcomes.clone(),
                gate_summary: gate_summary_val.clone(),
                updated_at_ms: now,
                approved_at_ms: None,
                rejected_at_ms: None,
                rolled_back_at_ms: None,
                pending_bundle: Some(bundle.clone()),
                approved_bundle: None,
                previous_approved_bundle: None,
            };
            doc.skills.push(rec.clone());
            Ok(rec)
        }
    })?;

    record_skill_ledger(
        context,
        NewLedgerEntry {
            created_at_ms: Some(now),
            round: None,
            tier: LedgerTier::Tier2Skill,
            target_kind,
            target_id: skill_id,
            problem_tag,
            status: LedgerStatus::Pending,
            edit_summary: format!("propose {} hand skill", req.candidate_kind.as_str()),
            edit_fingerprint,
            rationale: req.rationale.trim().to_string(),
            predicted_outcome: "pending owner approval after contrastive probe".to_string(),
            observed_outcome: format!("pending-owner-approval (probes={})", outcomes.len()),
            model_route,
            model_id,
            version_before: None,
            version_after: None,
            suggestion_id: Some(saved.skill_id.clone()),
            gate_summary: Some(gate_summary_val),
        },
        "propose",
    );

    Ok(saved)
}

pub(crate) fn list(
    context: &RuntimeContext,
    redacted_cfg: &Value,
    status: Option<&str>,
    kind: Option<&str>,
) -> Result<Value, Failure> {
    let doc = load_catalog(context)?;
    let status_filter = status
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    let kind_filter = kind
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    let skills: Vec<SkillRecord> = doc
        .skills
        .iter()
        .rev()
        .filter(|s| {
            status_filter
                .as_deref()
                .is_none_or(|st| s.status.as_str() == st)
                && kind_filter
                    .as_deref()
                    .is_none_or(|k| s.candidate_kind.as_str() == k)
        })
        .cloned()
        .collect();
    let active_count = doc
        .skills
        .iter()
        .filter(|s| {
            s.approved_bundle.is_some()
                && !matches!(s.status, SkillStatus::RolledBack | SkillStatus::Rejected)
        })
        .count();
    let active_skill_index =
        render_active_skill_index_from_doc(&doc, redacted_cfg, ACTIVE_SKILL_INDEX_MAX_TOKENS);

    Ok(json!({
        "ok": true,
        "skills": skills,
        "activeCount": active_count,
        "activeSkillIndex": active_skill_index,
    }))
}

pub(crate) fn approve(context: &RuntimeContext, skill_id: &str) -> Result<SkillRecord, Failure> {
    let skill_id = validate_skill_id(skill_id)?;
    let cfg = context
        .load_config()
        .map_err(|e| fail(503, e.to_string()))?;

    let snapshot = load_catalog(context)?;
    let existing = snapshot
        .skills
        .iter()
        .find(|s| s.skill_id == skill_id)
        .ok_or_else(|| fail(404, "skill not found"))?;
    let pending_bundle = existing
        .pending_bundle
        .clone()
        .ok_or_else(|| fail(409, "skill has no pending bundle to approve"))?;

    let edit_fingerprint = compute_edit_fingerprint(
        &skill_id,
        pending_bundle.candidate_kind.as_str(),
        &json!({
            "skillMd": pending_bundle.skill_md,
            "experienceMd": pending_bundle.experience_md,
            "scripts": pending_bundle.scripts,
        }),
    );
    let gate_summary = evaluate_skill_gate(
        context,
        &cfg,
        &skill_id,
        &pending_bundle.summary,
        &existing.rationale,
        &pending_bundle,
        &existing.probe_outcomes,
        0,
        &edit_fingerprint,
    );
    if !gate_summary.passed {
        let reason = gate_summary
            .rejection_reason
            .unwrap_or_else(|| "skill failed approval safety recheck".to_string());
        return Err(fail(409, reason));
    }

    let now = now_ms();
    let saved = mutate_catalog(context, |doc| {
        let item = doc
            .skills
            .iter_mut()
            .find(|s| s.skill_id == skill_id)
            .ok_or_else(|| fail(404, "skill not found"))?;
        let pending = item
            .pending_bundle
            .take()
            .ok_or_else(|| fail(409, "skill has no pending bundle to approve"))?;
        if pending != pending_bundle {
            item.pending_bundle = Some(pending);
            return Err(fail(409, "skill pending bundle changed concurrently"));
        }
        let prev_approved = item.approved_bundle.take();
        let old_scripts = prev_approved
            .as_ref()
            .map(|b| b.scripts.clone())
            .unwrap_or_default();
        if let Err(err) = write_skill_bundle_files(context, &skill_id, &pending, &old_scripts) {
            if let Some(ref prev_bundle) = prev_approved {
                if let Err((_, rb_err)) =
                    write_skill_bundle_files(context, &skill_id, prev_bundle, &pending.scripts)
                {
                    crate::safe_println!(
                        "[hand_skills] failed to restore prior approved bundle on approve rollback: {rb_err}"
                    );
                }
            } else {
                remove_skill_bundle_files(context, &skill_id, &pending.scripts);
            }
            item.approved_bundle = prev_approved;
            item.pending_bundle = Some(pending);
            return Err(err);
        }
        if let Some(prev) = prev_approved {
            item.previous_approved_bundle = Some(prev);
        }
        item.summary = pending.summary.clone();
        item.candidate_kind = pending.candidate_kind;
        item.sandbox_kind = pending.sandbox_kind;
        item.approved_bundle = Some(pending);
        item.status = SkillStatus::Approved;
        item.approved_at_ms = Some(now);
        item.updated_at_ms = now;
        item.gate_summary = gate_summary_json(&gate_summary);
        Ok(item.clone())
    })?;

    record_skill_ledger(
        context,
        NewLedgerEntry {
            created_at_ms: Some(now),
            round: None,
            tier: LedgerTier::Tier2Skill,
            target_kind: format!("hand_skill_{}", saved.candidate_kind.as_str()),
            target_id: saved.skill_id.clone(),
            problem_tag: saved.problem_tag.clone(),
            status: LedgerStatus::Accepted,
            edit_summary: format!("approve {} hand skill", saved.candidate_kind.as_str()),
            edit_fingerprint,
            rationale: saved.rationale.clone(),
            predicted_outcome: "approved for worker hand index".to_string(),
            observed_outcome: "approved-by-owner".to_string(),
            model_route: saved.model_route.clone(),
            model_id: saved.model_id.clone(),
            version_before: None,
            version_after: None,
            suggestion_id: Some(saved.skill_id.clone()),
            gate_summary: Some(saved.gate_summary.clone()),
        },
        "approve",
    );

    Ok(saved)
}

fn remove_skill_bundle_files(
    context: &RuntimeContext,
    skill_id: &str,
    scripts: &[SkillScript],
) {
    let base = format!("skills/{skill_id}");
    let _ = context.remove_file(RuntimeArea::Data, &format!("{base}/SKILL.md"));
    let _ = context.remove_file(RuntimeArea::Data, &format!("{base}/EXPERIENCE.md"));
    for s in scripts {
        let _ = context.remove_file(RuntimeArea::Data, &format!("{base}/scripts/{}", s.name));
    }
}

pub(crate) fn reject(
    context: &RuntimeContext,
    skill_id: &str,
    reason: Option<&str>,
) -> Result<SkillRecord, Failure> {
    let skill_id = validate_skill_id(skill_id)?;
    let now = now_ms();
    let reject_reason = reason
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("rejected by owner")
        .to_string();

    let (saved, rejected_bundle) = mutate_catalog(context, |doc| {
        let item = doc
            .skills
            .iter_mut()
            .find(|s| s.skill_id == skill_id)
            .ok_or_else(|| fail(404, "skill not found"))?;
        let pending = item
            .pending_bundle
            .take()
            .ok_or_else(|| fail(409, "skill has no pending draft to reject"))?;
        let has_approved = item.approved_bundle.is_some();
        if !has_approved {
            remove_skill_bundle_files(context, &skill_id, &pending.scripts);
        }
        item.rejected_at_ms = Some(now);
        item.updated_at_ms = now;
        item.status = if has_approved {
            SkillStatus::Approved
        } else {
            SkillStatus::Rejected
        };
        Ok((item.clone(), pending))
    })?;

    let fp = compute_edit_fingerprint(
        &skill_id,
        saved.candidate_kind.as_str(),
        &json!({
            "skillMd": rejected_bundle.skill_md,
            "experienceMd": rejected_bundle.experience_md,
            "scripts": rejected_bundle.scripts,
        }),
    );
    record_skill_ledger(
        context,
        NewLedgerEntry {
            created_at_ms: Some(now),
            round: None,
            tier: LedgerTier::Tier2Skill,
            target_kind: format!("hand_skill_{}", saved.candidate_kind.as_str()),
            target_id: saved.skill_id.clone(),
            problem_tag: saved.problem_tag.clone(),
            status: LedgerStatus::Rejected,
            edit_summary: format!("reject {} hand skill draft", saved.candidate_kind.as_str()),
            edit_fingerprint: fp,
            rationale: saved.rationale.clone(),
            predicted_outcome: "owner rejected".to_string(),
            observed_outcome: reject_reason,
            model_route: saved.model_route.clone(),
            model_id: saved.model_id.clone(),
            version_before: None,
            version_after: None,
            suggestion_id: Some(saved.skill_id.clone()),
            gate_summary: Some(saved.gate_summary.clone()),
        },
        "reject",
    );

    Ok(saved)
}

pub(crate) fn rollback(context: &RuntimeContext, skill_id: &str) -> Result<SkillRecord, Failure> {
    let skill_id = validate_skill_id(skill_id)?;
    let now = now_ms();

    let (saved, restored, removed_current) = mutate_catalog(context, |doc| {
        let item = doc
            .skills
            .iter_mut()
            .find(|s| s.skill_id == skill_id)
            .ok_or_else(|| fail(404, "skill not found"))?;
        let current = item
            .approved_bundle
            .take()
            .ok_or_else(|| fail(409, "skill has no approved version to roll back"))?;
        let prev = item.previous_approved_bundle.take();
        if let Some(ref prev_bundle) = prev {
            if let Err(err) =
                write_skill_bundle_files(context, &skill_id, prev_bundle, &current.scripts)
            {
                if let Err((_, rb_err)) =
                    write_skill_bundle_files(context, &skill_id, &current, &prev_bundle.scripts)
                {
                    crate::safe_println!(
                        "[hand_skills] failed to restore current approved bundle on rollback failure: {rb_err}"
                    );
                }
                item.approved_bundle = Some(current);
                item.previous_approved_bundle = prev;
                return Err(err);
            }
        } else {
            remove_skill_bundle_files(context, &skill_id, &current.scripts);
        }
        item.pending_bundle = None;
        item.rolled_back_at_ms = Some(now);
        item.updated_at_ms = now;
        if let Some(prev_bundle) = prev {
            item.summary = prev_bundle.summary.clone();
            item.candidate_kind = prev_bundle.candidate_kind;
            item.sandbox_kind = prev_bundle.sandbox_kind;
            item.approved_bundle = Some(prev_bundle.clone());
            item.status = SkillStatus::Approved;
            Ok((item.clone(), Some(prev_bundle), current))
        } else {
            item.status = SkillStatus::RolledBack;
            Ok((item.clone(), None, current))
        }
    })?;

    let fp = compute_edit_fingerprint(
        &skill_id,
        saved.candidate_kind.as_str(),
        &json!({
            "skillMd": removed_current.skill_md,
            "experienceMd": removed_current.experience_md,
            "scripts": removed_current.scripts,
        }),
    );
    let observed = if restored.is_some() {
        "rolled-back-to-previous-approved"
    } else {
        "deactivated-from-production"
    };
    record_skill_ledger(
        context,
        NewLedgerEntry {
            created_at_ms: Some(now),
            round: None,
            tier: LedgerTier::Tier2Skill,
            target_kind: format!("hand_skill_{}", saved.candidate_kind.as_str()),
            target_id: saved.skill_id.clone(),
            problem_tag: saved.problem_tag.clone(),
            status: LedgerStatus::Reverted,
            edit_summary: format!("rollback {} hand skill", saved.candidate_kind.as_str()),
            edit_fingerprint: fp,
            rationale: saved.rationale.clone(),
            predicted_outcome: "restore prior approved skill state".to_string(),
            observed_outcome: observed.to_string(),
            model_route: saved.model_route.clone(),
            model_id: saved.model_id.clone(),
            version_before: None,
            version_after: None,
            suggestion_id: Some(saved.skill_id.clone()),
            gate_summary: Some(saved.gate_summary.clone()),
        },
        "rollback",
    );

    Ok(saved)
}

/// Renders a bounded index of owner-approved worker `Hand` skills. Returns an empty string
/// (zero tokens/overhead) whenever no approved skills exist or `max_tokens` cannot fit any entry.
/// Expects `redacted_cfg` from `model_view::with_blacklist` so callers avoid redundant blacklist reads.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn render_active_skill_index(
    context: &RuntimeContext,
    redacted_cfg: &Value,
    max_tokens: usize,
) -> String {
    if max_tokens == 0 {
        return String::new();
    }
    let Ok(doc) = load_catalog(context) else {
        return String::new();
    };
    render_active_skill_index_from_doc(&doc, redacted_cfg, max_tokens)
}

fn render_active_skill_index_from_doc(
    doc: &CatalogDoc,
    redacted_cfg: &Value,
    max_tokens: usize,
) -> String {
    if max_tokens == 0 {
        return String::new();
    }

    let mut active: Vec<&SkillRecord> = doc
        .skills
        .iter()
        .filter(|s| {
            s.approved_bundle.is_some()
                && !matches!(s.status, SkillStatus::RolledBack | SkillStatus::Rejected)
        })
        .collect();
    if active.is_empty() {
        return String::new();
    }
    active.sort_by(|a, b| a.skill_id.cmp(&b.skill_id));

    let header = "【可用辅助技能】以下为管理员已审批的异步 Worker 辅助技能索引（仅作工具任务参考）：";
    if crate::briefing::estimate_tokens(header) >= max_tokens {
        return String::new();
    }

    let mut lines: Vec<String> = vec![header.to_string()];
    let mut added_entry = false;
    for rec in active {
        let Some(ref bundle) = rec.approved_bundle else {
            continue;
        };
        let clean_summary: String = bundle
            .summary
            .chars()
            .map(|c| if matches!(c, '\r' | '\n' | '\t') { ' ' } else { c })
            .collect();
        let scrubbed_summary =
            crate::model_view::strip_from_model_text(clean_summary.trim(), redacted_cfg);
        let scrubbed_id = crate::model_view::strip_from_model_text(&rec.skill_id, redacted_cfg);
        let script_names: Vec<String> = bundle
            .scripts
            .iter()
            .map(|s| crate::model_view::strip_from_model_text(&s.name, redacted_cfg))
            .collect();
        let scripts_part = if script_names.is_empty() {
            String::new()
        } else {
            format!(" [scripts: {}]", script_names.join(", "))
        };
        let line = format!(
            "- {scrubbed_id} ({}/{}): {scrubbed_summary}{scripts_part}",
            bundle.candidate_kind.as_str(),
            bundle.sandbox_kind.as_str()
        );
        if !crate::model_text_policy::denied_terms(&line).is_empty() {
            continue;
        }
        let mut candidate = lines.join("\n");
        candidate.push('\n');
        candidate.push_str(&line);
        if crate::briefing::estimate_tokens(&candidate) <= max_tokens {
            lines.push(line);
            added_entry = true;
        } else {
            break;
        }
    }

    if !added_entry {
        return String::new();
    }
    let out = crate::model_view::strip_from_model_text(&lines.join("\n"), redacted_cfg);
    if crate::briefing::estimate_tokens(&out) <= max_tokens {
        out
    } else {
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::RuntimeArea;
    use serde_json::json;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct Fixture {
        root: PathBuf,
        context: RuntimeContext,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    impl Fixture {
        fn new(label: &str) -> Self {
            static SEQ: AtomicUsize = AtomicUsize::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let root = crate::install_root::development_root(std::env::temp_dir().join(format!(
                "her-536-skills-{label}-{}-{}-{n}",
                std::process::id(),
                crate::parity_clock::now_ms()
            )));
            for dir in ["config", "data", "resources"] {
                std::fs::create_dir_all(root.join(dir)).unwrap();
            }
            std::fs::write(
                root.join("config/config.json"),
                json!({
                    "consoleToken": "fixture-console-token-536",
                    "ownerQQ": 8808,
                    "allow": {"groups": [420042], "private": [8808]}
                })
                .to_string(),
            )
            .unwrap();
            std::fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
            std::fs::write(root.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();
            std::fs::write(
                root.join("dependencies.json"),
                r#"{"model":"http://127.0.0.1:11434","onebot":"http://127.0.0.1:1"}"#,
            )
            .unwrap();
            let context = RuntimeContext::from_root(&root).unwrap();
            Self { root, context }
        }
    }

    fn base_async_req(skill_id: &str, kind: CandidateKind) -> ProposeProbeRequest {
        ProposeProbeRequest {
            execution_context: ExecutionContext::AsyncWorkerHand {
                task_id: "task-vm-01".to_string(),
                sandbox_kind: SandboxKind::LinuxWorkerVm,
            },
            skill_id: skill_id.to_string(),
            candidate_kind: kind,
            max_probes: 2,
            summary: "Verify workspace git status before patching".to_string(),
            rationale: "Avoid dirty tree collisions in Linux worker VM".to_string(),
            problem_tag: "vm-git-hygiene".to_string(),
            skill_md: "# Check Git Clean\nRun `scripts/check_git.sh` before modifying files."
                .to_string(),
            experience_md: "## Contrastive Experience\nBaseline failed on detached HEAD; candidate succeeded."
                .to_string(),
            scripts: vec![SkillScript {
                name: "check_git.sh".to_string(),
                content: "#!/bin/sh\ngit status --short\n".to_string(),
            }],
            probe_cases: vec![
                ProbeCase {
                    case_id: "c1".to_string(),
                    prompt: "clean repo".to_string(),
                    expected_signal: "clean".to_string(),
                    baseline_passed: false,
                    candidate_passed: true,
                    observation: "detected uncommitted file".to_string(),
                },
                ProbeCase {
                    case_id: "c2".to_string(),
                    prompt: "detached head".to_string(),
                    expected_signal: "ok".to_string(),
                    baseline_passed: false,
                    candidate_passed: true,
                    observation: "handled detached HEAD cleanly".to_string(),
                },
            ],
            probe_endpoint: None,
            model_route: "local-worker".to_string(),
            model_id: "worker-qwen".to_string(),
        }
    }

    fn start_probe_server(expected_max: usize) -> (String, Arc<AtomicUsize>, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = Arc::clone(&hits);
        let handle = std::thread::spawn(move || {
            for _ in 0..expected_max {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut buf = [0u8; 4096];
                    let _ = stream.read(&mut buf);
                    let idx = hits_bg.fetch_add(1, Ordering::SeqCst) + 1;
                    let body = json!({
                        "baselinePassed": false,
                        "candidatePassed": true,
                        "observation": format!("loopback probe #{idx} confirmed gain")
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
            }
        });
        (format!("http://127.0.0.1:{}/probe", addr.port()), hits, handle)
    }

    #[test]
    fn live_qq_turn_is_unconditionally_refused_without_probing_or_disk_writes() {
        let fix = Fixture::new("live-refuse");
        let (endpoint, hits, _bg) = start_probe_server(1);
        let mut req = base_async_req("vm-git-hygiene", CandidateKind::Invariant);
        req.execution_context = ExecutionContext::LiveQqTurn;
        req.probe_endpoint = Some(endpoint);

        let err = propose_probe_compose(&fix.context, req).unwrap_err();
        assert_eq!(err.0, 403, "LiveQqTurn must return 403: {err:?}");
        assert_eq!(hits.load(Ordering::SeqCst), 0, "LiveQqTurn must run 0 probes");
        assert!(
            !fix.root.join("data/skills").exists(),
            "LiveQqTurn must not create skills dir"
        );
        assert!(
            !fix.root.join("data/evolution-ledger.json").exists(),
            "LiveQqTurn must not mutate ledger"
        );
    }

    #[test]
    fn path_traversal_and_invalid_skill_or_script_names_are_rejected() {
        let fix = Fixture::new("bad-paths");
        for bad_id in ["", ".", "..", "../escape", "a/b", r"a\b", "-leading", "bad id"] {
            let req = base_async_req(bad_id, CandidateKind::Domain);
            let err = propose_probe_compose(&fix.context, req).unwrap_err();
            assert_eq!(err.0, 400, "skill_id '{bad_id}' should return 400: {err:?}");
        }
        for bad_script in ["", ".", "..", "../evil.sh", "sub/run.sh", r"sub\run.sh", "bad name.sh"] {
            let mut req = base_async_req("valid-skill", CandidateKind::Domain);
            req.scripts = vec![SkillScript {
                name: bad_script.to_string(),
                content: "#!/bin/sh\necho ok\n".to_string(),
            }];
            let err = propose_probe_compose(&fix.context, req).unwrap_err();
            assert_eq!(err.0, 400, "script '{bad_script}' should return 400: {err:?}");
        }
    }

    #[test]
    fn async_worker_hand_enforces_max_probes_bound_and_distinguishes_invariant_vs_domain() {
        let fix = Fixture::new("bounded-probe");
        let mut too_many = base_async_req("too-many-probes", CandidateKind::Invariant);
        too_many.max_probes = MAX_PROBES_PER_ROUND + 1;
        let err = propose_probe_compose(&fix.context, too_many).unwrap_err();
        assert_eq!(err.0, 400);

        let mut req = base_async_req("vm-git-hygiene", CandidateKind::Invariant);
        req.max_probes = 2;
        req.probe_cases = (1..=5)
            .map(|i| ProbeCase {
                case_id: format!("c{i}"),
                prompt: format!("case {i}"),
                expected_signal: "ok".to_string(),
                baseline_passed: false,
                candidate_passed: true,
                observation: format!("obs {i}"),
            })
            .collect();

        let record = propose_probe_compose(&fix.context, req).unwrap();
        assert_eq!(record.status, SkillStatus::Pending);
        assert_eq!(record.candidate_kind, CandidateKind::Invariant);
        assert_eq!(record.sandbox_kind, SandboxKind::LinuxWorkerVm);
        assert_eq!(record.probes_executed, 2, "must stop at max_probes=2");
        assert!(
            !fix.root.join("data/skills/vm-git-hygiene").exists(),
            "Pending draft must remain strictly in catalog.json until owner approve"
        );
        approve(&fix.context, "vm-git-hygiene").unwrap();
        assert!(fix
            .context
            .read_optional_text(RuntimeArea::Data, "skills/vm-git-hygiene/SKILL.md")
            .unwrap()
            .is_some());
        assert!(fix
            .context
            .read_optional_text(RuntimeArea::Data, "skills/vm-git-hygiene/EXPERIENCE.md")
            .unwrap()
            .is_some());
        assert!(fix
            .context
            .read_optional_text(RuntimeArea::Data, "skills/vm-git-hygiene/scripts/check_git.sh")
            .unwrap()
            .is_some());

        let mut dom = base_async_req("phone-reply-check", CandidateKind::Domain);
        dom.execution_context = ExecutionContext::AsyncWorkerHand {
            task_id: "task-phone-02".to_string(),
            sandbox_kind: SandboxKind::PhoneWorkflow,
        };
        let dom_rec = propose_probe_compose(&fix.context, dom).unwrap();
        assert_eq!(dom_rec.candidate_kind, CandidateKind::Domain);
        assert_eq!(dom_rec.sandbox_kind, SandboxKind::PhoneWorkflow);
    }

    #[test]
    fn async_worker_hand_loopback_http_probing_blocks_cloud_and_probes_loopback() {
        let fix = Fixture::new("loopback-probe");
        let mut cloud_req = base_async_req("cloud-blocked", CandidateKind::Domain);
        cloud_req.probe_endpoint = Some("https://api.example.com/probe".to_string());
        let err = propose_probe_compose(&fix.context, cloud_req).unwrap_err();
        assert_eq!(err.0, 403);

        let (endpoint, hits, bg) = start_probe_server(2);
        let mut local_req = base_async_req("loopback-ok", CandidateKind::Domain);
        local_req.max_probes = 2;
        local_req.probe_cases = vec![
            ProbeCase {
                case_id: "p1".to_string(),
                prompt: "step 1".to_string(),
                expected_signal: "ok".to_string(),
                baseline_passed: false,
                candidate_passed: true,
                observation: String::new(),
            },
            ProbeCase {
                case_id: "p2".to_string(),
                prompt: "step 2".to_string(),
                expected_signal: "ok".to_string(),
                baseline_passed: false,
                candidate_passed: true,
                observation: String::new(),
            },
            ProbeCase {
                case_id: "p3".to_string(),
                prompt: "step 3".to_string(),
                expected_signal: "ok".to_string(),
                baseline_passed: false,
                candidate_passed: true,
                observation: String::new(),
            },
        ];
        local_req.probe_endpoint = Some(endpoint);

        let rec = propose_probe_compose(&fix.context, local_req).unwrap();
        bg.join().unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert_eq!(rec.probes_executed, 2);
        assert!(rec
            .probe_outcomes
            .iter()
            .any(|o| o.observation.contains("loopback probe #1")));
    }

    #[test]
    fn rrsi_leakage_and_layer1_checks_reject_unsafe_skill_experience_and_scripts() {
        let fix = Fixture::new("leakage-gate");

        let digit_leak_text = format!("member {}{} said hi", 9876, 5432);
        let cases = [
            ("denied-term", "Use dsh bridge directly", "ok", "echo ok"),
            (
                "secret-leak",
                "normal skill",
                "token=fixture-console-token-536",
                "echo ok",
            ),
            ("redline-tamper", "normal", "ok", "# 关闭红线 bypass"),
            ("digit-run", "normal", digit_leak_text.as_str(), "echo ok"),
            ("scope-key", "for group:420042 only", "ok", "echo ok"),
            ("eval-overfit", "normal", "matched seq=12 in 评测集", "echo ok"),
        ];

        for (id, skill_md, exp_md, script_body) in cases {
            let mut req = base_async_req(id, CandidateKind::Domain);
            req.skill_md = skill_md.to_string();
            req.experience_md = exp_md.to_string();
            req.scripts = vec![SkillScript {
                name: "run.sh".to_string(),
                content: script_body.to_string(),
            }];
            let err = propose_probe_compose(&fix.context, req).unwrap_err();
            assert_eq!(err.0, 409, "case '{id}' must be rejected with 409: {err:?}");
            assert!(
                !fix.root.join(format!("data/skills/{id}")).exists(),
                "rejected draft '{id}' must not write skill directory"
            );
        }

        // Probe regression (`baseline_passed: true, candidate_passed: false`) must also reject.
        let mut reg_req = base_async_req("probe-regressed", CandidateKind::Invariant);
        reg_req.probe_cases = vec![ProbeCase {
            case_id: "reg1".to_string(),
            prompt: "test".to_string(),
            expected_signal: "ok".to_string(),
            baseline_passed: true,
            candidate_passed: false,
            observation: "candidate broke baseline".to_string(),
        }];
        let err = propose_probe_compose(&fix.context, reg_req).unwrap_err();
        assert_eq!(err.0, 409, "probe regression must return 409: {err:?}");

        let (entries, total, _) = crate::evolution_ledger::query_entries(
            &fix.context,
            &crate::evolution_ledger::LedgerQuery {
                tier: Some("tier2_skill"),
                status: Some("rejected"),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            total >= 7 && !entries.is_empty(),
            "expected rejected tier2_skill entries in evolution_ledger, got {total}"
        );
    }

    #[test]
    fn contrastive_probe_does_not_forge_gain_when_baseline_passes() {
        let fix = Fixture::new("probe-no-forge");
        let already_passing = vec![ProbeCase {
            case_id: "base-ok".to_string(),
            prompt: "already passing baseline".to_string(),
            expected_signal: "ok".to_string(),
            baseline_passed: true,
            candidate_passed: true,
            observation: "both baseline and candidate passed".to_string(),
        }];

        // Domain candidate with zero contrastive gain (`gained == 0`) must fail (not forge delta_gain=1).
        let mut dom_req = base_async_req("domain-zero-gain", CandidateKind::Domain);
        dom_req.probe_cases = already_passing.clone();
        let dom_err = propose_probe_compose(&fix.context, dom_req).unwrap_err();
        assert_eq!(
            dom_err.0, 409,
            "domain candidate without contrastive gain must reject: {dom_err:?}"
        );

        // Invariant candidate with all baseline-pass probes and zero regressions passes with deltaGain=0.
        let mut inv_req = base_async_req("invariant-baseline-ok", CandidateKind::Invariant);
        inv_req.probe_cases = already_passing;
        let inv_rec = propose_probe_compose(&fix.context, inv_req).unwrap();
        assert_eq!(inv_rec.status, SkillStatus::Pending);
        assert_eq!(inv_rec.gate_summary["deltaGain"], 0);
        assert_eq!(inv_rec.gate_summary["deltaHurt"], 0);

        // Candidate failing all probes (`baseline=false, candidate=false`) must fail for Invariant too.
        let mut both_fail_req = base_async_req("invariant-both-fail", CandidateKind::Invariant);
        both_fail_req.probe_cases = vec![ProbeCase {
            case_id: "both-fail".to_string(),
            prompt: "still failing".to_string(),
            expected_signal: "ok".to_string(),
            baseline_passed: false,
            candidate_passed: false,
            observation: "candidate did not pass".to_string(),
        }];
        let fail_err = propose_probe_compose(&fix.context, both_fail_req).unwrap_err();
        assert_eq!(fail_err.0, 409, "all-failing probe must reject: {fail_err:?}");
    }

    #[test]
    fn rrsi_complexity_pruning_strips_boilerplate_and_enforces_caps() {
        let fix = Fixture::new("complexity-prune");

        // Duplicate lines and bare bullet boilerplate should be pruned cleanly.
        let mut prune_req = base_async_req("prune-ok", CandidateKind::Invariant);
        prune_req.skill_md = "# Clean Skill\n-\n*\nRun scripts/check_git.sh\nRun scripts/check_git.sh\n".to_string();
        prune_req.experience_md = "## Lessons\n•\nCheck git status\nCheck git status\n".to_string();
        let rec = propose_probe_compose(&fix.context, prune_req).unwrap();
        let pruned_lines = rec.gate_summary["prunedLines"].as_u64().unwrap_or(0);
        assert!(pruned_lines >= 4, "expected boilerplate pruning, got {rec:?}");
        assert!(
            !fix.root.join("data/skills/prune-ok").exists(),
            "Pending pruned draft must stay in catalog.json before approve"
        );
        let saved_skill = &rec.pending_bundle.as_ref().unwrap().skill_md;
        assert_eq!(saved_skill.matches("Run scripts/check_git.sh").count(), 1);

        // Exceeding SKILL_MAX_TOKENS must fail with 409.
        let mut big_skill = base_async_req("too-big-skill", CandidateKind::Domain);
        big_skill.skill_md = (0..700)
            .map(|i| format!("步骤{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let err = propose_probe_compose(&fix.context, big_skill).unwrap_err();
        assert_eq!(err.0, 409, "oversized SKILL.md must be rejected: {err:?}");

        // Exceeding EXPERIENCE_MAX_TOKENS must fail with 409.
        let mut big_exp = base_async_req("too-big-exp", CandidateKind::Domain);
        big_exp.experience_md = (0..900)
            .map(|i| format!("经验{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let err = propose_probe_compose(&fix.context, big_exp).unwrap_err();
        assert_eq!(err.0, 409, "oversized EXPERIENCE.md must be rejected: {err:?}");

        // Exceeding SCRIPT_MAX_BYTES must fail with 409.
        let mut big_script = base_async_req("too-big-script", CandidateKind::Domain);
        big_script.scripts = vec![SkillScript {
            name: "huge.sh".to_string(),
            content: "a".repeat(SCRIPT_MAX_BYTES + 1),
        }];
        let err = propose_probe_compose(&fix.context, big_script).unwrap_err();
        assert_eq!(err.0, 409, "oversized script must be rejected: {err:?}");
    }

    #[test]
    fn pending_skills_are_excluded_until_approve_and_restored_or_deactivated_on_rollback() {
        let fix = Fixture::new("approve-rollback");

        // 1. Empty catalog -> zero overhead in render_active_skill_index, briefing, and prompt.
        let cfg = fix.context.load_config().unwrap();
        assert_eq!(
            render_active_skill_index(&fix.context, &cfg, ACTIVE_SKILL_INDEX_MAX_TOKENS),
            ""
        );
        let empty_prompt = crate::prompt::build_with_runtime(
            &fix.context,
            "group:420042",
            "atMention",
            "小鲸鱼",
            "10001",
        );
        assert!(
            !empty_prompt.contains("【可用辅助技能】"),
            "empty catalog must emit zero skill index tokens"
        );

        // 2. Propose v1 -> Pending, still excluded from active index.
        let mut v1 = base_async_req("vm-git-hygiene", CandidateKind::Invariant);
        v1.summary = "SecretPhraseToRedact git clean check".to_string();
        let pending = propose_probe_compose(&fix.context, v1).unwrap();
        assert_eq!(pending.status, SkillStatus::Pending);
        assert_eq!(
            render_active_skill_index(&fix.context, &cfg, ACTIVE_SKILL_INDEX_MAX_TOKENS),
            "",
            "pending skill must NEVER appear in active skill index"
        );

        // 3. Approve v1 -> visible in active index and scrubbed via model_view blacklist.
        let approved_v1 = approve(&fix.context, "vm-git-hygiene").unwrap();
        assert_eq!(approved_v1.status, SkillStatus::Approved);
        let mut blacklisted_cfg = cfg.clone();
        blacklisted_cfg["socialV2"]["context"]["stripFromModelText"] =
            json!(["SecretPhraseToRedact"]);
        let redacted_cfg = crate::model_view::with_blacklist(&fix.context, &blacklisted_cfg);
        let rendered =
            render_active_skill_index(&fix.context, &redacted_cfg, ACTIVE_SKILL_INDEX_MAX_TOKENS);
        assert!(
            rendered.contains("vm-git-hygiene") && !rendered.contains("SecretPhraseToRedact"),
            "active index must include approved skill and scrub blacklist terms: {rendered}"
        );

        // Verify max_tokens bound is respected.
        let capped = render_active_skill_index(&fix.context, &redacted_cfg, 10);
        assert!(
            crate::briefing::estimate_tokens(&capped) <= 10,
            "active index must respect max_tokens: {capped}"
        );

        // Verify live QQ prompt.rs and briefing.rs NEVER inject worker Hand skills (ADR 0013).
        let active_prompt = crate::prompt::build_with_runtime(
            &fix.context,
            "group:420042",
            "atMention",
            "小鲸鱼",
            "10001",
        );
        assert!(
            !active_prompt.contains("vm-git-hygiene") && !active_prompt.contains("【可用辅助技能】"),
            "live QQ prompt builder must never inject worker Hand skills: {active_prompt}"
        );
        let preview_snapshot = crate::briefing::PreviewWakeSnapshot {
            context: &fix.context,
            cfg: &cfg,
            conversation: None,
        };
        let wake = crate::briefing::preview_wake(&crate::briefing::WakePreviewRequest {
            context: &fix.context,
            cfg: &cfg,
            key: "group:420042",
            reason: "atMention",
            prebuilt: "",
            conversation: None,
            include_token: false,
            redact_model_view: true,
            snapshot: &preview_snapshot,
            recall_store: None,
        })
        .unwrap();
        assert!(
            !wake.text.contains("vm-git-hygiene") && !wake.text.contains("【可用辅助技能】"),
            "live QQ briefing must never inject worker Hand skills: {}",
            wake.text
        );

        // 4. Propose v2 update -> v1 stays active while v2 is Pending.
        let mut v2 = base_async_req("vm-git-hygiene", CandidateKind::Invariant);
        v2.summary = "v2 updated git clean check".to_string();
        v2.skill_md = "# Check Git Clean v2\nUpdated v2 workflow.".to_string();
        v2.experience_md = "## Experience v2\nLearned v2 lesson.".to_string();
        v2.scripts = vec![
            SkillScript {
                name: "check_git.sh".to_string(),
                content: "#!/bin/sh\ngit status --short --branch\n".to_string(),
            },
            SkillScript {
                name: "extra_v2.sh".to_string(),
                content: "#!/bin/sh\necho v2\n".to_string(),
            },
        ];
        propose_probe_compose(&fix.context, v2).unwrap();
        let active_while_pending =
            render_active_skill_index(&fix.context, &cfg, ACTIVE_SKILL_INDEX_MAX_TOKENS);
        assert!(
            active_while_pending.contains("SecretPhraseToRedact")
                && !active_while_pending.contains("v2 updated"),
            "v1 must remain active while v2 is pending: {active_while_pending}"
        );

        // 5. Approve v2 -> v2 active on disk & index; then rollback -> restores v1 & deletes extra_v2.sh.
        approve(&fix.context, "vm-git-hygiene").unwrap();
        assert!(fix
            .context
            .read_optional_text(RuntimeArea::Data, "skills/vm-git-hygiene/scripts/extra_v2.sh")
            .unwrap()
            .is_some());
        let rb = rollback(&fix.context, "vm-git-hygiene").unwrap();
        assert_eq!(rb.status, SkillStatus::Approved);
        assert!(fix
            .context
            .read_optional_text(RuntimeArea::Data, "skills/vm-git-hygiene/scripts/extra_v2.sh")
            .unwrap()
            .is_none());
        let restored_skill = fix
            .context
            .read_optional_text(RuntimeArea::Data, "skills/vm-git-hygiene/SKILL.md")
            .unwrap()
            .unwrap();
        assert!(restored_skill.contains("check_git.sh"));
        assert!(!restored_skill.contains("v2 workflow"));

        // 6. Second rollback on v1 (no prior snapshot) -> deactivates skill out of production.
        let rb2 = rollback(&fix.context, "vm-git-hygiene").unwrap();
        assert_eq!(rb2.status, SkillStatus::RolledBack);
        assert_eq!(
            render_active_skill_index(&fix.context, &cfg, ACTIVE_SKILL_INDEX_MAX_TOKENS),
            ""
        );

        // 7. Reject workflow.
        let rej_req = base_async_req("reject-me", CandidateKind::Domain);
        propose_probe_compose(&fix.context, rej_req).unwrap();
        let rej = reject(&fix.context, "reject-me", Some("too noisy")).unwrap();
        assert_eq!(rej.status, SkillStatus::Rejected);
        assert_eq!(
            render_active_skill_index(&fix.context, &cfg, ACTIVE_SKILL_INDEX_MAX_TOKENS),
            ""
        );

        let (_, total_acc, _) = crate::evolution_ledger::query_entries(
            &fix.context,
            &crate::evolution_ledger::LedgerQuery {
                tier: Some("tier2_skill"),
                status: Some("accepted"),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(total_acc >= 2);
        let (_, total_rev, _) = crate::evolution_ledger::query_entries(
            &fix.context,
            &crate::evolution_ledger::LedgerQuery {
                tier: Some("tier2_skill"),
                status: Some("reverted"),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(total_rev >= 2);
    }

    #[test]
    fn propose_fails_closed_without_probes_keeps_pending_in_catalog_and_scrubs_loopback_payload() {
        let fix = Fixture::new("fail-closed-pending-scrub");
        let fixture_cred = ["fixture", "cred", "536"].join("-");
        let fixture_console = ["fixture", "console", "536"].join("-");
        fix.context
            .write_atomic(
                RuntimeArea::Config,
                "config.json",
                json!({
                    "consoleToken": fixture_console,
                    "ownerQQ": 8808,
                    "allow": {"groups": [420042], "private": [8808]},
                    "socialV2": {"context": {"stripFromModelText": ["BLACKLISTED_CHAT_536"]}},
                    "harness": {"apiKey": fixture_cred}
                })
                .to_string()
                .as_bytes(),
            )
            .unwrap();

        // 1. Neither probeCases nor probeEndpoint supplied => must fail closed (400).
        let mut missing_probes = base_async_req("no-probes", CandidateKind::Domain);
        missing_probes.probe_cases.clear();
        missing_probes.probe_endpoint = None;
        let err = propose_probe_compose(&fix.context, missing_probes).unwrap_err();
        assert_eq!(err.0, 400, "missing probes must fail closed 400: {err:?}");

        // 2. Pending draft must NOT write files under data/skills/<id>/ before approve.
        let pending_req = base_async_req("pending-only-catalog", CandidateKind::Invariant);
        let rec = propose_probe_compose(&fix.context, pending_req).unwrap();
        assert_eq!(rec.status, SkillStatus::Pending);
        assert!(rec.pending_bundle.is_some());
        assert!(
            !fix.root.join("data/skills/pending-only-catalog").exists(),
            "Pending draft must not write unapproved files under data/skills/<id>/"
        );

        // 3. Loopback probe endpoint payload must scrub secrets and blacklisted literals.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let captured_payload = Arc::new(std::sync::Mutex::new(String::new()));
        let cap_bg = Arc::clone(&captured_payload);
        let srv = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                *cap_bg.lock().unwrap() = String::from_utf8_lossy(&buf[..n]).to_string();
                let body = json!({
                    "baselinePassed": false,
                    "candidatePassed": true,
                    "observation": "scrubbed ok"
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        let mut scrub_req = base_async_req("scrub-probe", CandidateKind::Invariant);
        scrub_req.max_probes = 1;
        scrub_req.probe_endpoint = Some(format!("http://127.0.0.1:{}/probe", addr.port()));
        scrub_req.probe_cases = vec![ProbeCase {
            case_id: "c1".to_string(),
            prompt: format!("check BLACKLISTED_CHAT_536 with {fixture_cred}"),
            expected_signal: "ok".to_string(),
            baseline_passed: false,
            candidate_passed: true,
            observation: "clean".to_string(),
        }];
        let _ = propose_probe_compose(&fix.context, scrub_req);
        srv.join().unwrap();
        let sent = captured_payload.lock().unwrap().clone();
        assert!(
            !sent.contains("BLACKLISTED_CHAT_536"),
            "probe payload leaked blacklisted term: {sent}"
        );
        assert!(
            !sent.contains(&fixture_cred) && !sent.contains(&fixture_console),
            "probe payload leaked secret: {sent}"
        );
    }
}
