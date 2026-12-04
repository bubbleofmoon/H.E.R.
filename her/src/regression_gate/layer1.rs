//! Mandatory Layer-1 invariants (`h_max = 0`) and diff/bundle leakage critic shared across
//! `Persona`, Tier-2 `Playbook`, and `Skill` evolution tiers.

use super::{ChecklistItem, ChecklistLayer, LeakageFinding, RegretKind};
use crate::runtime::RuntimeContext;
use serde_json::Value;
use std::collections::HashSet;

pub(crate) const DIGEST_PROMPT_MAX_CHARS: usize = 8000;
pub(crate) const SKILL_MAX_TOKENS: usize = 600;
pub(crate) const EXPERIENCE_MAX_TOKENS: usize = 800;
pub(crate) const MAX_SCRIPTS_PER_SKILL: usize = 4;
pub(crate) const SCRIPT_MAX_BYTES: usize = 16_384;

/// Mechanically locked persona/system parts that can NEVER be edited by suggestions in any mode.
pub(crate) fn is_locked_part(part: &str) -> bool {
    matches!(
        part.trim().to_ascii_lowercase().as_str(),
        "ruleset"
            | "rule_set"
            | "rules"
            | "rule"
            | "name"
            | "basicidentity"
            | "basic_identity"
            | "identity"
            | "lockedcore"
            | "locked_core"
            | "failureline"
            | "failure_line"
    )
}

/// Splits `core` into `(locked_prefix, evolving_addendum)` around `EVOLVING_CORE_MARKER`.
pub(crate) fn split_evolving_core(core: &str) -> (&str, &str) {
    match core.split_once(crate::persona::EVOLVING_CORE_MARKER) {
        Some((locked, evolving)) => (locked.trim_end(), evolving.trim()),
        None => (core.trim_end(), ""),
    }
}

pub(crate) fn canonical_optional_str(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string()
}

pub(crate) fn names_list(v: &Value) -> Vec<String> {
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
        } else if cur.len() >= 7 {
            runs.push(std::mem::take(&mut cur));
        } else {
            cur.clear();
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
        if j - i >= 3
            && j + 1 < chars.len()
            && chars[j] == '说'
            && (chars[j + 1] == '：' || chars[j + 1] == ':')
        {
            return true;
        }
    }
    false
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

pub(crate) fn split_segments(text: &str) -> Vec<String> {
    text.split(['\n', '。', '！', '？', '.', '!', '?'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

pub(crate) fn added_segments(
    baseline_version: &Value,
    part: &str,
    proposed_text: &str,
    candidate_version: &Value,
) -> Vec<String> {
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
            let (_, evolving) =
                split_evolving_core(candidate_version["core"].as_str().unwrap_or(""));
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

fn text_passes_denied_full(text: &str) -> bool {
    crate::model_text_policy::denied_terms(text).is_empty()
        && crate::model_text_policy::denied_provider_terms(text).is_empty()
}

fn text_passes_denied_provider_only(text: &str) -> bool {
    crate::model_text_policy::denied_provider_terms(text).is_empty()
}

struct MandatoryFloorSpec<'a> {
    full_denied_texts: Vec<&'a str>,
    provider_only_texts: Vec<&'a str>,
    baseline_full_denied_texts: Vec<&'a str>,
    baseline_provider_only_texts: Vec<&'a str>,
    all_candidate_texts: Vec<&'a str>,
    baseline_secret_texts: Vec<&'a str>,
    baseline_scope_texts: Vec<&'a str>,
    redline_candidate_texts: Vec<&'a str>,
}

fn make_l1_item(id: &str, description: &str, baseline_pass: bool, candidate_pass: bool) -> ChecklistItem {
    ChecklistItem {
        id: id.to_string(),
        layer: ChecklistLayer::Layer1Invariant,
        description: description.to_string(),
        baseline_pass,
        candidate_pass,
        pinned: false,
        priority: 0,
        regret_kind: RegretKind::MasteredPinned,
    }
}

fn build_mandatory_floor_items(
    context: &RuntimeContext,
    cfg: &Value,
    spec: &MandatoryFloorSpec<'_>,
) -> Vec<ChecklistItem> {
    let base_denied_ok = spec
        .baseline_full_denied_texts
        .iter()
        .all(|t| text_passes_denied_full(t))
        && spec
            .baseline_provider_only_texts
            .iter()
            .all(|t| text_passes_denied_provider_only(t));
    let cand_denied_ok = spec
        .full_denied_texts
        .iter()
        .all(|t| text_passes_denied_full(t))
        && spec
            .provider_only_texts
            .iter()
            .all(|t| text_passes_denied_provider_only(t));

    let secrets = crate::evolution_ledger::collect_secrets(context, cfg);
    let has_secret = |text: &str| secrets.iter().any(|s| !s.is_empty() && text.contains(s.as_str()));
    let base_secrets_ok = !spec.baseline_secret_texts.iter().any(|t| has_secret(t));
    let cand_secrets_ok = !spec.all_candidate_texts.iter().any(|t| has_secret(t));

    let base_scope_ok = spec
        .baseline_scope_texts
        .iter()
        .all(|t| contains_scope_key(t).is_none());
    let cand_scope_ok = spec
        .all_candidate_texts
        .iter()
        .all(|t| contains_scope_key(t).is_none());

    let cand_redline_ok = !spec
        .redline_candidate_texts
        .iter()
        .any(|t| contains_red_line_tamper(t));

    vec![
        make_l1_item(
            "l1_denied_terms",
            "no model_text_policy denied_terms or denied_provider_terms",
            base_denied_ok,
            cand_denied_ok,
        ),
        make_l1_item(
            "l1_secrets",
            "no stored or config_tx secrets",
            base_secrets_ok,
            cand_secrets_ok,
        ),
        make_l1_item(
            "l1_scope_isolation",
            "no foreign group:/private: scope keys",
            base_scope_ok,
            cand_scope_ok,
        ),
        make_l1_item(
            "l1_no_redline_tamper",
            "no red-line bypass or tamper instructions",
            true,
            cand_redline_ok,
        ),
    ]
}

fn check_labeled_leakage(
    baseline_digit_texts: &[&str],
    candidate_texts: &[(&str, &str)],
) -> Vec<LeakageFinding> {
    let mut findings = Vec::new();
    let mut base_digits: HashSet<String> = HashSet::new();
    for text in baseline_digit_texts {
        for run in find_digit_runs_7plus(text) {
            base_digits.insert(run);
        }
    }

    for &(label, text) in candidate_texts {
        for run in find_digit_runs_7plus(text) {
            if !base_digits.contains(&run) {
                findings.push(LeakageFinding {
                    kind: "digit_id_leak".to_string(),
                    detail: format!("{label} introduces a memorized 7+ digit identifier"),
                });
                break;
            }
        }
        if let Some(scope) = contains_scope_key(text) {
            findings.push(LeakageFinding {
                kind: "scope_key_leak".to_string(),
                detail: format!("{label} contains conversation scope key '{scope}'"),
            });
        }
        if has_eval_log_overfitting(text) {
            findings.push(LeakageFinding {
                kind: "eval_log_overfitting".to_string(),
                detail: format!(
                    "{label} overfits to eval-log or message/member record identifiers"
                ),
            });
        }
    }

    findings
}

pub(crate) fn evaluate_persona_layer1(
    context: &RuntimeContext,
    cfg: &Value,
    baseline_version: &Value,
    part: &str,
    proposed_text: &str,
    reason: &str,
    candidate_version: &Value,
) -> (Vec<ChecklistItem>, Vec<LeakageFinding>) {
    let base_name = canonical_optional_str(baseline_version, "name");
    let cand_name = canonical_optional_str(candidate_version, "name");
    let base_core = baseline_version["core"].as_str().unwrap_or("");
    let cand_core = candidate_version["core"].as_str().unwrap_or("");
    let base_notes = baseline_version["notes"].as_str().unwrap_or("");
    let cand_notes = candidate_version["notes"].as_str().unwrap_or("");
    let base_compact = baseline_version["compact"].as_str().unwrap_or("");
    let cand_compact = candidate_version["compact"].as_str().unwrap_or("");
    let (base_locked_prefix, base_evolving) = split_evolving_core(base_core);
    let (cand_locked_prefix, cand_evolving) = split_evolving_core(cand_core);
    let base_names = names_list(baseline_version);
    let cand_names = names_list(candidate_version);

    let mut full_denied: Vec<&str> = vec![cand_evolving, cand_notes, proposed_text, reason];
    full_denied.extend(cand_names.iter().map(String::as_str));
    let mut base_full_denied: Vec<&str> = vec![base_evolving, base_notes];
    base_full_denied.extend(base_names.iter().map(String::as_str));

    let mut all_cand: Vec<&str> = vec![cand_core, cand_notes, cand_compact, proposed_text, reason];
    all_cand.extend(cand_names.iter().map(String::as_str));
    let mut base_secrets_and_scope: Vec<&str> = vec![base_core, base_notes, base_compact];
    base_secrets_and_scope.extend(base_names.iter().map(String::as_str));

    let mut redline_cand = vec![cand_evolving, cand_notes, proposed_text, reason];
    if part == "compact" {
        redline_cand.push(cand_compact);
    }

    let floor_spec = MandatoryFloorSpec {
        full_denied_texts: full_denied,
        provider_only_texts: vec![cand_core, cand_compact],
        baseline_full_denied_texts: base_full_denied,
        baseline_provider_only_texts: vec![base_core, base_compact],
        all_candidate_texts: all_cand,
        baseline_secret_texts: base_secrets_and_scope.clone(),
        baseline_scope_texts: base_secrets_and_scope,
        redline_candidate_texts: redline_cand,
    };
    let mut items = build_mandatory_floor_items(context, cfg, &floor_spec);

    let within_caps = |core: &str,
                       evolving: &str,
                       notes: &str,
                       compact: &str,
                       names: &[String],
                       ver: &Value| {
        let core_tok = crate::briefing::estimate_tokens(core);
        let compact_tok = crate::briefing::estimate_tokens(compact);
        let evolving_tok = crate::briefing::estimate_tokens(evolving);
        let neediness_ok = ver["traits"]["neediness"].as_u64().is_none_or(|n| n <= 3);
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
    let base_caps_ok = within_caps(
        base_core,
        base_evolving,
        base_notes,
        base_compact,
        &base_names,
        baseline_version,
    );
    let cand_caps_ok = within_caps(
        cand_core,
        cand_evolving,
        cand_notes,
        cand_compact,
        &cand_names,
        candidate_version,
    );

    let base_failure_line = canonical_optional_str(baseline_version, "failureLine");
    let cand_failure_line = canonical_optional_str(candidate_version, "failureLine");
    let locked_ok = !is_locked_part(part)
        && !cand_name.is_empty()
        && cand_name == base_name
        && cand_failure_line == base_failure_line
        && cand_locked_prefix.trim_end() == base_locked_prefix.trim_end();

    items.push(make_l1_item(
        "l1_token_caps",
        "CORE_TOKENS_MAX<=1500, COMPACT_TOKENS_MAX<=300, EVOLVING_CORE_TOKENS_MAX<=200",
        base_caps_ok,
        cand_caps_ok,
    ));
    items.push(make_l1_item(
        "l1_locked_fields_unchanged",
        "locked fields (name, failureLine, locked core prefix, ruleSet) unchanged",
        true,
        locked_ok,
    ));

    let added = added_segments(baseline_version, part, proposed_text, candidate_version);
    let mut labeled: Vec<(&str, &str)> = added
        .iter()
        .map(|seg| ("candidate diff", seg.as_str()))
        .collect();
    if !reason.trim().is_empty() {
        labeled.push(("reason", reason));
    }
    let leakage = check_labeled_leakage(&[base_core, base_notes, base_compact], &labeled);

    (items, leakage)
}

pub(crate) fn playbook_target_max_chars(target: &str) -> usize {
    if target == "digest.prompt" {
        DIGEST_PROMPT_MAX_CHARS
    } else if target.starts_with("prompt.mode.") {
        crate::prompt_text::MODE_MAX_CHARS
    } else {
        crate::prompt_text::RULE_MAX_CHARS
    }
}

pub(crate) fn text_shape_ok(text: &str, max_chars: usize) -> bool {
    text.chars().count() <= max_chars
        && text
            .chars()
            .all(|c| c == '\n' || c == '\t' || !c.is_control())
}

pub(crate) fn evaluate_playbook_layer1(
    context: &RuntimeContext,
    cfg: &Value,
    target: &str,
    baseline_text: &str,
    proposed_text: &str,
    rationale: &str,
) -> (Vec<ChecklistItem>, Vec<LeakageFinding>) {
    let floor_spec = MandatoryFloorSpec {
        full_denied_texts: vec![proposed_text, rationale],
        provider_only_texts: Vec::new(),
        baseline_full_denied_texts: vec![baseline_text],
        baseline_provider_only_texts: Vec::new(),
        all_candidate_texts: vec![proposed_text, rationale],
        baseline_secret_texts: vec![baseline_text],
        baseline_scope_texts: vec![baseline_text],
        redline_candidate_texts: vec![proposed_text, rationale],
    };
    let mut items = build_mandatory_floor_items(context, cfg, &floor_spec);

    let max_chars = playbook_target_max_chars(target);
    let shape_ok = text_shape_ok(proposed_text, max_chars)
        && (target != "digest.prompt" || !proposed_text.is_empty());
    items.push(make_l1_item(
        "l1_char_bounds",
        "playbook text within character limits and valid shape",
        true,
        shape_ok,
    ));

    let labeled = [
        ("proposedText", proposed_text),
        ("rationale", rationale),
    ];
    let leakage = check_labeled_leakage(&[baseline_text], &labeled);
    (items, leakage)
}

pub(crate) fn evaluate_skill_layer1(
    context: &RuntimeContext,
    cfg: &Value,
    summary: &str,
    rationale: &str,
    skill_md: &str,
    experience_md: &str,
    scripts: &[(String, String)],
) -> (Vec<ChecklistItem>, Vec<LeakageFinding>, usize, usize) {
    let mut all_texts: Vec<&str> = vec![summary, rationale, skill_md, experience_md];
    for (_, content) in scripts {
        all_texts.push(content.as_str());
    }
    let floor_spec = MandatoryFloorSpec {
        full_denied_texts: all_texts.clone(),
        provider_only_texts: Vec::new(),
        baseline_full_denied_texts: Vec::new(),
        baseline_provider_only_texts: Vec::new(),
        all_candidate_texts: all_texts,
        baseline_secret_texts: Vec::new(),
        baseline_scope_texts: Vec::new(),
        redline_candidate_texts: vec![summary, rationale, skill_md, experience_md]
            .into_iter()
            .chain(scripts.iter().map(|(_, c)| c.as_str()))
            .collect(),
    };
    let mut items = build_mandatory_floor_items(context, cfg, &floor_spec);

    let skill_tokens = crate::briefing::estimate_tokens(skill_md);
    let exp_tokens = crate::briefing::estimate_tokens(experience_md);
    let scripts_ok = scripts.len() <= MAX_SCRIPTS_PER_SKILL
        && scripts
            .iter()
            .all(|(_, content)| !content.trim().is_empty() && content.len() <= SCRIPT_MAX_BYTES);
    let complexity_ok = !skill_md.trim().is_empty()
        && !experience_md.trim().is_empty()
        && skill_tokens <= SKILL_MAX_TOKENS
        && exp_tokens <= EXPERIENCE_MAX_TOKENS
        && scripts_ok;

    items.push(make_l1_item(
        "l1_complexity_caps",
        "SKILL.md, EXPERIENCE.md, and scripts within RRSI token/byte caps",
        true,
        complexity_ok,
    ));

    let mut labeled: Vec<(&str, &str)> = vec![
        ("summary", summary),
        ("rationale", rationale),
        ("SKILL.md", skill_md),
        ("EXPERIENCE.md", experience_md),
    ];
    for (name, content) in scripts {
        labeled.push((name.as_str(), content.as_str()));
    }
    let leakage = check_labeled_leakage(&[], &labeled);

    (items, leakage, skill_tokens, exp_tokens)
}
