//! Evolution ledger store (`data/evolution-ledger.json`) and bounded cross-route provenance
//! read-back (`docs/agents/prompts-modes.md`, Track 11 #531).
//!
//! Leaf lock order:
//! `locks/social-v2.lock` -> `locks/personas.lock` -> `locks/persona-suggestions.lock` -> `locks/evolution-ledger.lock`
//!
//! NEVER acquire `social-v2.lock`, `personas.lock`, or `persona-suggestions.lock` while holding
//! `locks/evolution-ledger.lock`, and NEVER hold `locks/evolution-ledger.lock` across `.await`
//! or I/O to another store.

use crate::runtime::{RuntimeArea, RuntimeContext};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Mutex;
use std::time::Duration;

pub const FILE: &str = "evolution-ledger.json";
const GATE_FILE: &str = "locks/evolution-ledger.lock";
const GATE_WAIT: Duration = Duration::from_secs(5);
const REDACTION: &str = "【已隐藏】";

pub(crate) const LEDGER_MAX_ENTRIES: usize = 400;
pub(crate) const PER_PROBLEM_MAX: usize = 20;
pub(crate) const REJECTION_WINDOW_MAX: usize = 32;
pub(crate) const DEFAULT_PROMPT_CONTEXT_MAX_CHARS: usize = 1200;

static GATE: Mutex<()> = Mutex::new(());

type Failure = (u16, String);

fn fail(status: u16, message: &str) -> Failure {
    (status, message.to_string())
}

fn now_ms() -> i64 {
    crate::parity_clock::now_ms() as i64
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LedgerTier {
    Tier1Persona,
    Tier2Playbook,
    Tier2Skill,
}

impl LedgerTier {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Tier1Persona => "tier1_persona",
            Self::Tier2Playbook => "tier2_playbook",
            Self::Tier2Skill => "tier2_skill",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LedgerStatus {
    Accepted,
    Reverted,
    Rejected,
    Pending,
}

impl LedgerStatus {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Reverted => "reverted",
            Self::Rejected => "rejected",
            Self::Pending => "pending",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct LedgerEntry {
    pub id: String,
    pub created_at_ms: i64,
    pub round: u64,
    pub tier: LedgerTier,
    pub target_kind: String,
    pub target_id: String,
    pub problem_tag: String,
    pub status: LedgerStatus,
    pub edit_summary: String,
    pub edit_fingerprint: String,
    pub rationale: String,
    pub predicted_outcome: String,
    pub observed_outcome: String,
    pub model_route: String,
    pub model_id: String,
    pub version_before: Option<u64>,
    pub version_after: Option<u64>,
    pub suggestion_id: Option<String>,
    pub gate_summary: Option<Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct NewLedgerEntry {
    pub created_at_ms: Option<i64>,
    pub round: Option<u64>,
    pub tier: LedgerTier,
    pub target_kind: String,
    pub target_id: String,
    pub problem_tag: String,
    pub status: LedgerStatus,
    pub edit_summary: String,
    pub edit_fingerprint: String,
    pub rationale: String,
    pub predicted_outcome: String,
    pub observed_outcome: String,
    pub model_route: String,
    pub model_id: String,
    pub version_before: Option<u64>,
    pub version_after: Option<u64>,
    pub suggestion_id: Option<String>,
    pub gate_summary: Option<Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct RejectionWindowEntry {
    pub target_id: String,
    pub edit_fingerprint: String,
    pub problem_tag: String,
    pub status: LedgerStatus,
    pub created_at_ms: i64,
    pub entry_id: String,
    pub model_route: String,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct LedgerQuery<'a> {
    pub target_id: Option<&'a str>,
    pub problem_tag: Option<&'a str>,
    pub status: Option<&'a str>,
    pub model_route: Option<&'a str>,
    pub tier: Option<&'a str>,
    pub limit: Option<usize>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct LedgerDoc {
    format: u64,
    #[serde(rename = "nextId")]
    next_id: u64,
    entries: Vec<LedgerEntry>,
    #[serde(default)]
    problems: BTreeMap<String, Vec<String>>,
    #[serde(rename = "recentRejections", default)]
    recent_rejections: Vec<RejectionWindowEntry>,
}

impl Default for LedgerDoc {
    fn default() -> Self {
        Self {
            format: 1,
            next_id: 1,
            entries: Vec::new(),
            problems: BTreeMap::new(),
            recent_rejections: Vec::new(),
        }
    }
}

fn load_doc(context: &RuntimeContext) -> Result<LedgerDoc, Failure> {
    let text = context
        .read_optional_text(RuntimeArea::Data, FILE)
        .map_err(|_| fail(503, "evolution ledger store is unavailable"))?;
    let Some(text) = text else {
        return Ok(LedgerDoc::default());
    };
    let doc: LedgerDoc = serde_json::from_str(text.strip_prefix('\u{FEFF}').unwrap_or(&text))
        .map_err(|_| fail(503, "evolution ledger store is damaged"))?;
    if doc.format != 1 || doc.next_id == 0 {
        return Err(fail(503, "evolution ledger store is damaged"));
    }
    Ok(doc)
}

pub(crate) enum LeafLockOutcome {
    Acquired(std::fs::File),
    Busy,
    Unavailable(u16, String),
}

pub(crate) fn mutate_locked_json_with<D, T>(
    process_gate: &Mutex<()>,
    wait: Duration,
    store_label: &str,
    mut try_open_lock: impl FnMut() -> LeafLockOutcome,
    read_doc: impl FnOnce() -> Result<D, Failure>,
    write_bytes: impl FnOnce(&[u8]) -> Result<(), Failure>,
    change: impl FnOnce(&mut D) -> Result<T, Failure>,
) -> Result<T, Failure>
where
    D: Serialize,
{
    let _process = process_gate.lock().unwrap_or_else(|p| p.into_inner());
    let deadline = std::time::Instant::now() + wait;
    let _file = loop {
        match try_open_lock() {
            LeafLockOutcome::Acquired(file) => break file,
            LeafLockOutcome::Busy => {
                if std::time::Instant::now() >= deadline {
                    return Err(fail(503, &format!("{store_label} is busy")));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            LeafLockOutcome::Unavailable(status, msg) => return Err((status, msg)),
        }
    };
    let mut doc = read_doc()?;
    let out = change(&mut doc)?;
    let bytes = serde_json::to_vec_pretty(&doc)
        .map_err(|_| fail(500, &format!("{store_label} could not be encoded")))?;
    write_bytes(&bytes)?;
    Ok(out)
}

pub(crate) fn mutate_locked_json<D, T>(
    context: &RuntimeContext,
    process_gate: &Mutex<()>,
    gate_file: &str,
    store_file: &str,
    store_label: &str,
    read_doc: impl FnOnce(&RuntimeContext) -> Result<D, Failure>,
    change: impl FnOnce(&mut D) -> Result<T, Failure>,
) -> Result<T, Failure>
where
    D: Serialize,
{
    mutate_locked_json_with(
        process_gate,
        GATE_WAIT,
        store_label,
        || match context.open_locked_file(RuntimeArea::Data, gate_file) {
            Ok(file) => LeafLockOutcome::Acquired(file),
            Err(error) if error == "runtime file is already locked" => LeafLockOutcome::Busy,
            Err(_) => LeafLockOutcome::Unavailable(503, format!("{store_label} is unavailable")),
        },
        || read_doc(context),
        |bytes| {
            context
                .write_atomic(RuntimeArea::Data, store_file, bytes)
                .map_err(|_| fail(500, &format!("{store_label} could not be written")))
        },
        change,
    )
}

fn mutate<T>(
    context: &RuntimeContext,
    change: impl FnOnce(&mut LedgerDoc) -> Result<T, Failure>,
) -> Result<T, Failure> {
    mutate_locked_json(
        context,
        &GATE,
        GATE_FILE,
        FILE,
        "evolution ledger store",
        load_doc,
        |doc| {
            let out = change(doc)?;
            enforce_bounds(doc);
            Ok(out)
        },
    )
}

fn enforce_bounds(doc: &mut LedgerDoc) {
    if doc.entries.len() > LEDGER_MAX_ENTRIES {
        let excess = doc.entries.len() - LEDGER_MAX_ENTRIES;
        doc.entries.drain(0..excess);
    }

    let mut problems: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for entry in &doc.entries {
        let bucket = problems.entry(entry.problem_tag.clone()).or_default();
        bucket.push(entry.id.clone());
        if bucket.len() > PER_PROBLEM_MAX {
            let excess = bucket.len() - PER_PROBLEM_MAX;
            bucket.drain(0..excess);
        }
    }
    doc.problems = problems;

    if doc.recent_rejections.len() > REJECTION_WINDOW_MAX {
        let excess = doc.recent_rejections.len() - REJECTION_WINDOW_MAX;
        doc.recent_rejections.drain(0..excess);
    }
}

pub(crate) fn normalize_problem_tag(raw: Option<&str>, fallback_part: &str) -> String {
    let candidate = raw.unwrap_or("").trim();
    let source = if candidate.is_empty() {
        let part = fallback_part.trim().to_ascii_lowercase();
        if part.is_empty() {
            "general".to_string()
        } else {
            format!("persona:{part}")
        }
    } else {
        candidate.to_string()
    };
    let mut out = String::new();
    let mut last_dash = false;
    for ch in source.chars() {
        if out.chars().count() >= 64 {
            break;
        }
        if ch.is_whitespace() {
            if !last_dash && !out.is_empty() {
                out.push('-');
                last_dash = true;
            }
        } else if !ch.is_control() {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            last_dash = false;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "general".to_string()
    } else {
        out
    }
}

fn canonicalize_value(val: &Value) -> Option<Value> {
    match val {
        Value::Null => None,
        Value::Bool(b) => Some(Value::Bool(*b)),
        Value::Number(n) => Some(Value::Number(n.clone())),
        Value::String(s) => {
            let normalized = crate::initial_prompts::normalize_text(s);
            if normalized.is_empty() {
                None
            } else {
                Some(Value::String(normalized))
            }
        }
        Value::Array(items) => {
            let mut out = Vec::new();
            for item in items {
                if let Some(c) = canonicalize_value(item) {
                    out.push(c);
                }
            }
            if out.is_empty() {
                None
            } else {
                Some(Value::Array(out))
            }
        }
        Value::Object(map) => {
            let mut sorted: BTreeMap<String, Value> = BTreeMap::new();
            for (k, v) in map {
                if let Some(c) = canonicalize_value(v) {
                    sorted.insert(k.clone(), c);
                }
            }
            if sorted.is_empty() {
                None
            } else {
                let mut out = Map::new();
                for (k, v) in sorted {
                    out.insert(k, v);
                }
                Some(Value::Object(out))
            }
        }
    }
}

pub(crate) fn compute_edit_fingerprint(target_id: &str, part: &str, patch: &Value) -> String {
    let target_norm = target_id.trim();
    let part_norm = part.trim().to_ascii_lowercase();
    let canonical_patch = canonicalize_value(patch).unwrap_or(Value::Null);
    let patch_json = serde_json::to_string(&canonical_patch).unwrap_or_else(|_| "null".to_string());
    let payload = format!("v1\n{target_norm}\n{part_norm}\n{patch_json}");
    let digest = Sha256::digest(payload.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

pub(crate) fn record_entry(
    context: &RuntimeContext,
    input: NewLedgerEntry,
) -> Result<LedgerEntry, Failure> {
    let target_id = input.target_id.trim().to_string();
    if target_id.is_empty() {
        return Err(fail(400, "target_id is required"));
    }
    let problem_tag = normalize_problem_tag(Some(&input.problem_tag), &input.target_kind);
    let created_at_ms = input.created_at_ms.unwrap_or_else(now_ms);
    let target_kind = if input.target_kind.trim().is_empty() {
        "persona".to_string()
    } else {
        input.target_kind.trim().to_string()
    };
    let model_route = if input.model_route.trim().is_empty() {
        "unspecified".to_string()
    } else {
        input.model_route.trim().to_string()
    };
    let model_id = if input.model_id.trim().is_empty() {
        "unspecified".to_string()
    } else {
        input.model_id.trim().to_string()
    };

    mutate(context, |doc| {
        let id_num = doc.next_id;
        doc.next_id = doc.next_id.saturating_add(1);
        let id = format!("el{id_num}");
        let round = match input.round {
            Some(r) if r > 0 => r,
            _ => doc
                .entries
                .iter()
                .rev()
                .find(|e| e.target_id == target_id && e.problem_tag == problem_tag)
                .map_or(1, |e| e.round.saturating_add(1)),
        };

        let entry = LedgerEntry {
            id: id.clone(),
            created_at_ms,
            round,
            tier: input.tier,
            target_kind,
            target_id: target_id.clone(),
            problem_tag: problem_tag.clone(),
            status: input.status,
            edit_summary: input.edit_summary,
            edit_fingerprint: input.edit_fingerprint.clone(),
            rationale: input.rationale,
            predicted_outcome: input.predicted_outcome,
            observed_outcome: input.observed_outcome,
            model_route: model_route.clone(),
            model_id,
            version_before: input.version_before,
            version_after: input.version_after,
            suggestion_id: input.suggestion_id,
            gate_summary: input.gate_summary,
        };

        if matches!(entry.status, LedgerStatus::Rejected | LedgerStatus::Reverted)
            && !entry.edit_fingerprint.is_empty()
        {
            doc.recent_rejections.retain(|r| {
                !(r.target_id == entry.target_id && r.edit_fingerprint == entry.edit_fingerprint)
            });
            doc.recent_rejections.push(RejectionWindowEntry {
                target_id: entry.target_id.clone(),
                edit_fingerprint: entry.edit_fingerprint.clone(),
                problem_tag: entry.problem_tag.clone(),
                status: entry.status,
                created_at_ms: entry.created_at_ms,
                entry_id: entry.id.clone(),
                model_route: entry.model_route.clone(),
            });
        } else if entry.status == LedgerStatus::Accepted && !entry.edit_fingerprint.is_empty() {
            doc.recent_rejections.retain(|r| {
                !(r.target_id == entry.target_id && r.edit_fingerprint == entry.edit_fingerprint)
            });
        }

        doc.entries.push(entry.clone());
        Ok(entry)
    })
}

pub(crate) fn is_recently_rejected(
    context: &RuntimeContext,
    target_id: &str,
    edit_fingerprint: &str,
) -> Result<bool, Failure> {
    let target_id = target_id.trim();
    let edit_fingerprint = edit_fingerprint.trim();
    if target_id.is_empty() || edit_fingerprint.is_empty() {
        return Ok(false);
    }
    let doc = load_doc(context)?;
    Ok(doc
        .recent_rejections
        .iter()
        .any(|r| r.target_id == target_id && r.edit_fingerprint == edit_fingerprint))
}

pub(crate) fn accepted_rounds_count(context: &RuntimeContext, target_id: &str) -> usize {
    let target_id = target_id.trim();
    if target_id.is_empty() {
        return 0;
    }
    let Ok(doc) = load_doc(context) else {
        return 0;
    };
    doc.entries
        .iter()
        .filter(|e| e.target_id == target_id && e.status == LedgerStatus::Accepted)
        .count()
}

fn group_doc_by_problem(
    doc: &LedgerDoc,
    target_id: Option<&str>,
) -> BTreeMap<String, Vec<LedgerEntry>> {
    let target_filter = target_id.map(str::trim).filter(|s| !s.is_empty());
    let by_id: HashMap<&str, &LedgerEntry> =
        doc.entries.iter().map(|e| (e.id.as_str(), e)).collect();

    let mut grouped: BTreeMap<String, Vec<LedgerEntry>> = BTreeMap::new();
    if target_filter.is_none() && !doc.problems.is_empty() {
        for (tag, ids) in &doc.problems {
            let mut items = Vec::new();
            for id in ids {
                if let Some(entry) = by_id.get(id.as_str()) {
                    items.push((*entry).clone());
                }
            }
            if items.len() > PER_PROBLEM_MAX {
                let excess = items.len() - PER_PROBLEM_MAX;
                items.drain(0..excess);
            }
            if !items.is_empty() {
                grouped.insert(tag.clone(), items);
            }
        }
        return grouped;
    }

    for entry in &doc.entries {
        if target_filter.is_some_and(|tid| entry.target_id != tid) {
            continue;
        }
        let bucket = grouped.entry(entry.problem_tag.clone()).or_default();
        bucket.push(entry.clone());
        if bucket.len() > PER_PROBLEM_MAX {
            let excess = bucket.len() - PER_PROBLEM_MAX;
            bucket.drain(0..excess);
        }
    }
    grouped
}

#[cfg(test)]
pub(crate) fn grouped_by_problem(
    context: &RuntimeContext,
    target_id: Option<&str>,
) -> Result<BTreeMap<String, Vec<LedgerEntry>>, Failure> {
    let doc = load_doc(context)?;
    Ok(group_doc_by_problem(&doc, target_id))
}

pub(crate) fn query_entries(
    context: &RuntimeContext,
    filter: &LedgerQuery<'_>,
) -> Result<(Vec<LedgerEntry>, usize, Vec<RejectionWindowEntry>), Failure> {
    let doc = load_doc(context)?;
    fn norm(opt: Option<&str>) -> Option<&str> {
        opt.map(str::trim).filter(|s| !s.is_empty())
    }
    let target_id = norm(filter.target_id);
    let problem_tag = norm(filter.problem_tag);
    let status = norm(filter.status);
    let model_route = norm(filter.model_route);
    let tier = norm(filter.tier);
    let limit = filter.limit.unwrap_or(50).min(LEDGER_MAX_ENTRIES);

    let mut matched: Vec<LedgerEntry> = doc
        .entries
        .iter()
        .rev()
        .filter(|e| {
            target_id.is_none_or(|t| e.target_id == t)
                && problem_tag.is_none_or(|p| e.problem_tag == p)
                && status.is_none_or(|s| e.status.as_str() == s)
                && model_route.is_none_or(|r| e.model_route == r)
                && tier.is_none_or(|tr| e.tier.as_str() == tr)
        })
        .cloned()
        .collect();
    let total = matched.len();
    matched.truncate(limit);

    let (secrets, redacted_cfg) = scrubbing_context(context);
    for entry in &mut matched {
        scrub_ledger_entry(entry, &secrets, &redacted_cfg);
    }

    let mut rejections: Vec<RejectionWindowEntry> = doc
        .recent_rejections
        .iter()
        .rev()
        .filter(|r| {
            target_id.is_none_or(|t| r.target_id == t)
                && problem_tag.is_none_or(|p| r.problem_tag == p)
                && status.is_none_or(|s| r.status.as_str() == s)
                && model_route.is_none_or(|mr| r.model_route == mr)
        })
        .cloned()
        .collect();
    for rej in &mut rejections {
        scrub_rejection_entry(rej, &secrets, &redacted_cfg);
    }

    Ok((matched, total, rejections))
}

pub(crate) fn summarize(context: &RuntimeContext) -> Result<Value, Failure> {
    let doc = load_doc(context)?;
    let (secrets, redacted_cfg) = scrubbing_context(context);
    let mut by_status: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut by_tier: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut by_route: BTreeMap<String, usize> = BTreeMap::new();

    for entry in &doc.entries {
        *by_status.entry(entry.status.as_str()).or_insert(0) += 1;
        *by_tier.entry(entry.tier.as_str()).or_insert(0) += 1;
        let scrubbed_route = scrub_console_text(&entry.model_route, &secrets, &redacted_cfg);
        *by_route.entry(scrubbed_route).or_insert(0) += 1;
    }

    struct ProblemBucket {
        entries: Vec<LedgerEntry>,
    }
    let grouped = group_doc_by_problem(&doc, None);
    let mut merged: BTreeMap<String, ProblemBucket> = BTreeMap::new();
    for (raw_tag, list) in grouped {
        let scrubbed_tag = scrub_console_text(&raw_tag, &secrets, &redacted_cfg);
        merged
            .entry(scrubbed_tag)
            .or_insert_with(|| ProblemBucket { entries: Vec::new() })
            .entries
            .extend(list);
    }

    let mut problems = Map::new();
    for (tag, mut bucket) in merged {
        bucket
            .entries
            .sort_by_key(|e| (e.created_at_ms, e.round));
        let mut accepted = 0usize;
        let mut reverted = 0usize;
        let mut rejected = 0usize;
        let mut pending = 0usize;
        let mut routes_seen: Vec<String> = Vec::new();
        let mut route_set: HashSet<String> = HashSet::new();
        for item in &bucket.entries {
            match item.status {
                LedgerStatus::Accepted => accepted += 1,
                LedgerStatus::Reverted => reverted += 1,
                LedgerStatus::Rejected => rejected += 1,
                LedgerStatus::Pending => pending += 1,
            }
            let scrubbed_route = scrub_console_text(&item.model_route, &secrets, &redacted_cfg);
            if route_set.insert(scrubbed_route.clone()) {
                routes_seen.push(scrubbed_route);
            }
        }
        let latest = bucket.entries.last();
        let mut recent_entries: Vec<LedgerEntry> =
            bucket.entries.iter().rev().take(5).cloned().collect();
        for entry in &mut recent_entries {
            scrub_ledger_entry(entry, &secrets, &redacted_cfg);
        }
        problems.insert(
            tag,
            json!({
                "count": bucket.entries.len(),
                "accepted": accepted,
                "reverted": reverted,
                "rejected": rejected,
                "pending": pending,
                "latestAtMs": latest.map(|e| e.created_at_ms),
                "latestStatus": latest.map(|e| e.status.as_str()),
                "modelRoutes": routes_seen,
                "recentEntries": recent_entries,
            }),
        );
    }

    Ok(json!({
        "ok": true,
        "totalEntries": doc.entries.len(),
        "recentRejectionsCount": doc.recent_rejections.len(),
        "byStatus": by_status,
        "byTier": by_tier,
        "byModelRoute": by_route,
        "problems": Value::Object(problems),
    }))
}

fn collect_config_secrets_walk(path: &str, value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                let next = if path.is_empty() {
                    k.clone()
                } else {
                    format!("{path}.{k}")
                };
                collect_config_secrets_walk(&next, v, out);
            }
        }
        Value::Array(arr) => {
            for (idx, v) in arr.iter().enumerate() {
                let next = if path.is_empty() {
                    idx.to_string()
                } else {
                    format!("{path}.{idx}")
                };
                collect_config_secrets_walk(&next, v, out);
            }
        }
        Value::String(s) => {
            let trimmed = s.trim();
            if !path.is_empty()
                && crate::config_tx::setting_is_secret(path)
                && trimmed.len() >= 4
                && !matches!(trimmed, "(已隐藏)" | "(hidden)" | "[redacted]")
            {
                out.push(trimmed.to_string());
            }
        }
        _ => {}
    }
}

pub(crate) fn collect_secrets(context: &RuntimeContext, cfg: &Value) -> Vec<String> {
    let mut secrets = crate::settings::stored_secrets(context).unwrap_or_default();
    secrets.extend(crate::settings::harness_credential(context));
    collect_config_secrets_walk("", cfg, &mut secrets);
    secrets.retain(|s| !s.is_empty());
    secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
    secrets.dedup();
    secrets
}

pub(crate) fn scrub_secrets(text: &str, secrets: &[String]) -> String {
    let mut current = text.to_string();
    for secret in secrets {
        if !secret.is_empty() && current.contains(secret.as_str()) {
            current = current.replace(secret.as_str(), REDACTION);
        }
    }
    current
}

pub(crate) fn scrubbing_context(context: &RuntimeContext) -> (Vec<String>, Value) {
    let raw_cfg = context.load_config_document().unwrap_or_else(|_| json!({}));
    let secrets = collect_secrets(context, &raw_cfg);
    let redacted_cfg = crate::model_view::with_blacklist(context, &raw_cfg);
    (secrets, redacted_cfg)
}

/// Fallback scrubbing context for read-only CLI tools operating on a directory root that may
/// lack a full `RuntimeContext` layout (e.g., offline gauntlet fixtures).
pub(crate) fn scrubbing_context_from_root(root: &std::path::Path) -> (Vec<String>, Value) {
    if let Ok(ctx) = RuntimeContext::from_root(root) {
        return scrubbing_context(&ctx);
    }
    let raw_cfg = std::fs::read_to_string(root.join("config/config.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(s.strip_prefix('\u{FEFF}').unwrap_or(&s)).ok())
        .unwrap_or_else(|| json!({}));
    let mut secrets = Vec::new();
    collect_config_secrets_walk("", &raw_cfg, &mut secrets);
    if let Ok(key) = std::fs::read_to_string(root.join("config/harness-api-key")) {
        let trimmed = key.trim();
        if trimmed.len() >= 4 {
            secrets.push(trimmed.to_string());
        }
    }
    secrets.retain(|s| !s.is_empty());
    secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
    secrets.dedup();

    let file_items: Vec<Value> = std::fs::read_to_string(root.join("config/model-text-blacklist.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(s.strip_prefix('\u{FEFF}').unwrap_or(&s)).ok())
        .and_then(|v| v.get("strip").and_then(Value::as_array).cloned())
        .unwrap_or_default();
    let configured = raw_cfg
        .pointer("/socialV2/context/stripFromModelText")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut seen = HashSet::new();
    let items: Vec<Value> = configured
        .into_iter()
        .chain(file_items)
        .filter(|item| item.as_str().is_none_or(|s| seen.insert(s.to_string())))
        .collect();
    let mut redacted_cfg = raw_cfg;
    if !redacted_cfg.is_object() {
        redacted_cfg = json!({});
    }
    if !redacted_cfg["socialV2"].is_object() {
        redacted_cfg["socialV2"] = json!({});
    }
    if !redacted_cfg["socialV2"]["context"].is_object() {
        redacted_cfg["socialV2"]["context"] = json!({});
    }
    redacted_cfg["socialV2"]["context"]["stripFromModelText"] = Value::Array(items);
    (secrets, redacted_cfg)
}

pub(crate) fn scrub_console_text(text: &str, secrets: &[String], redacted_cfg: &Value) -> String {
    let without_secrets = scrub_secrets(text, secrets);
    crate::model_view::strip_from_model_text(&without_secrets, redacted_cfg)
}

pub(crate) fn scrub_console_value(value: Value, secrets: &[String], redacted_cfg: &Value) -> Value {
    match value {
        Value::String(s) => Value::String(scrub_console_text(&s, secrets, redacted_cfg)),
        Value::Array(arr) => Value::Array(
            arr.into_iter()
                .map(|v| scrub_console_value(v, secrets, redacted_cfg))
                .collect(),
        ),
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                out.insert(
                    scrub_console_text(&k, secrets, redacted_cfg),
                    scrub_console_value(v, secrets, redacted_cfg),
                );
            }
            Value::Object(out)
        }
        other => other,
    }
}

fn scrub_ledger_entry(entry: &mut LedgerEntry, secrets: &[String], redacted_cfg: &Value) {
    entry.target_kind = scrub_console_text(&entry.target_kind, secrets, redacted_cfg);
    entry.target_id = scrub_console_text(&entry.target_id, secrets, redacted_cfg);
    entry.problem_tag = scrub_console_text(&entry.problem_tag, secrets, redacted_cfg);
    entry.edit_summary = scrub_console_text(&entry.edit_summary, secrets, redacted_cfg);
    entry.rationale = scrub_console_text(&entry.rationale, secrets, redacted_cfg);
    entry.predicted_outcome = scrub_console_text(&entry.predicted_outcome, secrets, redacted_cfg);
    entry.observed_outcome = scrub_console_text(&entry.observed_outcome, secrets, redacted_cfg);
    entry.model_route = scrub_console_text(&entry.model_route, secrets, redacted_cfg);
    entry.model_id = scrub_console_text(&entry.model_id, secrets, redacted_cfg);
    if let Some(ref mut sid) = entry.suggestion_id {
        *sid = scrub_console_text(sid, secrets, redacted_cfg);
    }
    if let Some(gate) = entry.gate_summary.take() {
        entry.gate_summary = Some(scrub_console_value(gate, secrets, redacted_cfg));
    }
}

fn scrub_rejection_entry(
    rej: &mut RejectionWindowEntry,
    secrets: &[String],
    redacted_cfg: &Value,
) {
    rej.target_id = scrub_console_text(&rej.target_id, secrets, redacted_cfg);
    rej.problem_tag = scrub_console_text(&rej.problem_tag, secrets, redacted_cfg);
    rej.model_route = scrub_console_text(&rej.model_route, secrets, redacted_cfg);
}

fn scrub_route_label(label: &str, secrets: &[String], redacted_cfg: &Value) -> String {
    let scrubbed = crate::model_view::strip_from_model_text(
        &scrub_secrets(label, secrets),
        redacted_cfg,
    );
    if !crate::model_text_policy::denied_terms(&scrubbed).is_empty() {
        let digest = Sha256::digest(label.as_bytes());
        format!("route-{:02x}{:02x}{:02x}", digest[0], digest[1], digest[2])
    } else {
        scrubbed
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    if max_chars == 1 {
        return "…".to_string();
    }
    let budget = max_chars - 1;
    let redaction_chars = REDACTION.chars().count();
    let mut out = String::new();
    let mut used = 0usize;
    let mut rest = text;
    while !rest.is_empty() && used < budget {
        if rest.starts_with(REDACTION) {
            if used + redaction_chars <= budget {
                out.push_str(REDACTION);
                used += redaction_chars;
                rest = &rest[REDACTION.len()..];
            } else {
                break;
            }
        } else if let Some(ch) = rest.chars().next() {
            out.push(ch);
            used += 1;
            rest = &rest[ch.len_utf8()..];
        } else {
            break;
        }
    }
    out.push('…');
    out
}

fn scrub_field(text: &str, secrets: &[String], redacted_cfg: &Value, max_chars: usize) -> String {
    let single_line: String = text
        .chars()
        .map(|c| if matches!(c, '\r' | '\n' | '\t') { ' ' } else { c })
        .collect();
    let without_secrets = scrub_secrets(single_line.trim(), secrets);
    let model_safe = crate::model_view::strip_from_model_text(&without_secrets, redacted_cfg);
    let truncated = truncate_chars(&model_safe, max_chars);
    if crate::model_text_policy::denied_terms(&truncated).is_empty() {
        truncated
    } else {
        REDACTION.to_string()
    }
}

pub(crate) fn render_bounded_prompt_context_with_redacted_cfg(
    context: &RuntimeContext,
    redacted_cfg: &Value,
    target_id: &str,
    max_chars: usize,
) -> String {
    const MAX_PROMPT_ITEMS: usize = 12;
    const MAX_REJECTION_ITEMS: usize = 6;
    const FIELD_CAP_CHARS: usize = 72;

    if max_chars == 0 {
        return String::new();
    }
    let Ok(doc) = load_doc(context) else {
        return String::new();
    };
    let target_id = target_id.trim();
    let secrets = collect_secrets(context, redacted_cfg);

    let recent_entries: Vec<&LedgerEntry> = doc
        .entries
        .iter()
        .rev()
        .filter(|e| target_id.is_empty() || e.target_id == target_id)
        .take(MAX_PROMPT_ITEMS)
        .collect();
    let recent_rejects: Vec<&RejectionWindowEntry> = doc
        .recent_rejections
        .iter()
        .rev()
        .filter(|r| target_id.is_empty() || r.target_id == target_id)
        .take(MAX_REJECTION_ITEMS)
        .collect();

    if recent_entries.is_empty() && recent_rejects.is_empty() {
        return String::new();
    }

    let mut lines: Vec<String> = vec!["【历史演化记录（仅作跨路线参考）】".to_string()];
    for entry in recent_entries {
        let tag = scrub_field(&entry.problem_tag, &secrets, redacted_cfg, 32);
        let route = scrub_route_label(&entry.model_route, &secrets, redacted_cfg);
        let summary = scrub_field(&entry.edit_summary, &secrets, redacted_cfg, FIELD_CAP_CHARS);
        let rationale = scrub_field(&entry.rationale, &secrets, redacted_cfg, FIELD_CAP_CHARS);
        let observed = scrub_field(
            &entry.observed_outcome,
            &secrets,
            redacted_cfg,
            FIELD_CAP_CHARS,
        );
        lines.push(format!(
            "- r{} [{}] tag={} route={} | {} | 依据={} | 结果={}",
            entry.round,
            entry.status.as_str(),
            tag,
            route,
            summary,
            rationale,
            observed
        ));
    }
    if !recent_rejects.is_empty() {
        lines.push("【近期已拒/回滚指纹】".to_string());
        for rej in recent_rejects {
            let tag = scrub_field(&rej.problem_tag, &secrets, redacted_cfg, 32);
            let route = scrub_route_label(&rej.model_route, &secrets, redacted_cfg);
            let fp_short: String = rej.edit_fingerprint.chars().take(12).collect();
            lines.push(format!(
                "- [{}] tag={} route={} fp={}",
                rej.status.as_str(),
                tag,
                route,
                fp_short
            ));
        }
    }

    let mut out = String::new();
    for line in lines {
        let candidate_len = if out.is_empty() {
            line.chars().count()
        } else {
            out.chars().count() + 1 + line.chars().count()
        };
        if candidate_len > max_chars {
            if out.is_empty() {
                out = truncate_chars(&line, max_chars);
            }
            break;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&line);
    }

    // Re-verify final delivered copy against secrets and model_view blacklist.
    let scrubbed = crate::model_view::strip_from_model_text(
        &scrub_secrets(&out, &secrets),
        redacted_cfg,
    );
    truncate_chars(&scrubbed, max_chars)
}

#[allow(dead_code)]
pub(crate) fn render_bounded_prompt_context(
    context: &RuntimeContext,
    target_id: &str,
    max_chars: usize,
) -> String {
    let cfg = context.load_config().unwrap_or_else(|_| json!({}));
    let redacted_cfg = crate::model_view::with_blacklist(context, &cfg);
    render_bounded_prompt_context_with_redacted_cfg(context, &redacted_cfg, target_id, max_chars)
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
                "her-531-ledger-{label}-{}-{}",
                std::process::id(),
                crate::parity_clock::now_ms()
            )));
            for dir in ["config", "data", "resources"] {
                std::fs::create_dir_all(root.join(dir)).unwrap();
            }
            std::fs::write(
                root.join("config/config.json"),
                json!({
                    "consoleToken": "fixture-console-secret-531",
                    "ownerQQ": 8808,
                    "allow": {"groups": [420042], "private": [8808]},
                    "socialV2": {"context": {"stripFromModelText": ["PRIVATE_CHAT_SECRET"]}}
                })
                .to_string(),
            )
            .unwrap();
            std::fs::write(root.join("config/harness-api-key"), "fixture-harness-api-secret-531")
                .unwrap();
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

    fn make_entry(
        target_id: &str,
        problem_tag: &str,
        status: LedgerStatus,
        route: &str,
        patch_text: &str,
    ) -> NewLedgerEntry {
        let patch = json!({"notes": patch_text});
        let fp = compute_edit_fingerprint(target_id, "notes", &patch);
        NewLedgerEntry {
            created_at_ms: None,
            round: None,
            tier: LedgerTier::Tier1Persona,
            target_kind: "persona".to_string(),
            target_id: target_id.to_string(),
            problem_tag: problem_tag.to_string(),
            status,
            edit_summary: format!("notes: {patch_text}"),
            edit_fingerprint: fp,
            rationale: format!("rationale for {patch_text}"),
            predicted_outcome: "expected improvement".to_string(),
            observed_outcome: format!("observed {}", status.as_str()),
            model_route: route.to_string(),
            model_id: format!("model-{route}"),
            version_before: Some(1),
            version_after: (status == LedgerStatus::Accepted).then_some(2),
            suggestion_id: Some("ps1".to_string()),
            gate_summary: Some(json!({"passed": status == LedgerStatus::Accepted})),
        }
    }

    #[test]
    fn groups_by_problem_tag_and_bounds_per_problem_and_total_entries() {
        let fix = Fixture::new("group-bounds");
        for i in 0..25 {
            record_entry(
                &fix.context,
                make_entry(
                    "p1",
                    "tone-drift",
                    LedgerStatus::Accepted,
                    "local-planner",
                    &format!("tone-{i}"),
                ),
            )
            .unwrap();
        }
        for i in 0..420 {
            let tag = format!("problem-{}", i % 30);
            record_entry(
                &fix.context,
                make_entry(
                    "p1",
                    &tag,
                    LedgerStatus::Accepted,
                    "cloud-main",
                    &format!("bulk-{i}"),
                ),
            )
            .unwrap();
        }

        let grouped = grouped_by_problem(&fix.context, Some("p1")).unwrap();
        assert!(!grouped.is_empty());
        for (tag, list) in &grouped {
            assert!(
                list.len() <= PER_PROBLEM_MAX,
                "problem_tag {tag} exceeded PER_PROBLEM_MAX: {}",
                list.len()
            );
        }

        let (all, total, _) = query_entries(
            &fix.context,
            &LedgerQuery {
                limit: Some(500),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(total, LEDGER_MAX_ENTRIES);
        assert_eq!(all.len(), LEDGER_MAX_ENTRIES);
        assert!(fix.root.join("data/evolution-ledger.json").exists());

        let summary = summarize(&fix.context).unwrap();
        assert_eq!(summary["totalEntries"], LEDGER_MAX_ENTRIES);
    }

    #[test]
    fn rejection_window_is_deduplicated_and_bounded() {
        let fix = Fixture::new("rejection-window");
        let fp_dup = compute_edit_fingerprint("p1", "notes", &json!({"notes": "dup-patch"}));
        let fp_dup_crlf =
            compute_edit_fingerprint("p1", "notes", &json!({"notes": "dup-patch\r\n"}));
        assert_ne!(fp_dup, "");
        assert_eq!(fp_dup, fp_dup_crlf);
        assert_eq!(
            compute_edit_fingerprint("p1", "notes", &json!({"a": 1, "b": "x\r\ny"})),
            compute_edit_fingerprint("p1", "notes", &json!({"b": "x\ny", "a": 1}))
        );

        record_entry(
            &fix.context,
            make_entry("p1", "safety", LedgerStatus::Rejected, "cloud-main", "dup-patch"),
        )
        .unwrap();
        assert!(is_recently_rejected(&fix.context, "p1", &fp_dup).unwrap());

        // Repeat rejection of the same fingerprint must deduplicate.
        record_entry(
            &fix.context,
            make_entry("p1", "safety", LedgerStatus::Rejected, "local-planner", "dup-patch"),
        )
        .unwrap();
        let (_, _, rejections_after_dup) =
            query_entries(&fix.context, &LedgerQuery::default()).unwrap();
        assert_eq!(
            rejections_after_dup
                .iter()
                .filter(|r| r.edit_fingerprint == fp_dup)
                .count(),
            1
        );

        // Push REJECTION_WINDOW_MAX distinct rejections to evict the oldest (fp_dup).
        for i in 0..REJECTION_WINDOW_MAX {
            record_entry(
                &fix.context,
                make_entry(
                    "p1",
                    "safety",
                    LedgerStatus::Rejected,
                    "cloud-main",
                    &format!("unique-reject-{i}"),
                ),
            )
            .unwrap();
        }
        let (_, _, rejections) = query_entries(&fix.context, &LedgerQuery::default()).unwrap();
        assert_eq!(rejections.len(), REJECTION_WINDOW_MAX);
        assert!(!is_recently_rejected(&fix.context, "p1", &fp_dup).unwrap());

        // Accepting a previously rejected fingerprint clears it from recent rejections.
        let newest_fp = compute_edit_fingerprint(
            "p1",
            "notes",
            &json!({"notes": format!("unique-reject-{}", REJECTION_WINDOW_MAX - 1)}),
        );
        assert!(is_recently_rejected(&fix.context, "p1", &newest_fp).unwrap());
        record_entry(
            &fix.context,
            make_entry(
                "p1",
                "safety",
                LedgerStatus::Accepted,
                "local-planner",
                &format!("unique-reject-{}", REJECTION_WINDOW_MAX - 1),
            ),
        )
        .unwrap();
        assert!(!is_recently_rejected(&fix.context, "p1", &newest_fp).unwrap());
    }

    #[test]
    fn prompt_context_stays_o1_bounded_over_500_entries_and_scrubs_secrets() {
        let fix = Fixture::new("prompt-bounded-scrub");
        for i in 0..520 {
            let mut entry = make_entry(
                "p1",
                &format!("tag-{}", i % 15),
                if i % 3 == 0 {
                    LedgerStatus::Reverted
                } else {
                    LedgerStatus::Accepted
                },
                if i % 2 == 0 {
                    "local-planner"
                } else {
                    "cloud-main"
                },
                &format!("patch-{i} PRIVATE_CHAT_SECRET fixture-harness-api-secret-531"),
            );
            entry.rationale = format!(
                "reason-{i} fixture-console-secret-531 PRIVATE_CHAT_SECRET {}",
                "细节".repeat(40)
            );
            record_entry(&fix.context, entry).unwrap();
        }

        let max_chars = 600;
        let rendered = render_bounded_prompt_context(&fix.context, "p1", max_chars);
        assert!(!rendered.is_empty(), "rendered context must not be empty");
        assert!(
            rendered.chars().count() <= max_chars,
            "rendered prompt context exceeded max_chars={max_chars}: {}",
            rendered.chars().count()
        );
        assert!(
            !rendered.contains("PRIVATE_CHAT_SECRET"),
            "model_view blacklist term leaked: {rendered}"
        );
        assert!(
            !rendered.contains("fixture-harness-api-secret-531")
                && !rendered.contains("fixture-console-secret-531"),
            "stored secret leaked into prompt context: {rendered}"
        );
        assert!(
            crate::model_text_policy::denied_terms(&rendered).is_empty(),
            "denied terms found in rendered context: {:?}",
            crate::model_text_policy::denied_terms(&rendered)
        );
    }

    #[test]
    fn query_entries_and_summarize_scrub_secrets_and_chat_blacklist() {
        let fix = Fixture::new("query-summarize-scrub");
        let mut entry = make_entry(
            "p1",
            "tag-PRIVATE_CHAT_SECRET",
            LedgerStatus::Rejected,
            "route-fixture-console-secret-531",
            "quote PRIVATE_CHAT_SECRET with fixture-harness-api-secret-531",
        );
        entry.predicted_outcome = "avoid PRIVATE_CHAT_SECRET".to_string();
        entry.observed_outcome = "blocked fixture-console-secret-531".to_string();
        entry.gate_summary = Some(json!({
            "passed": false,
            "rejectionReason": "leaked PRIVATE_CHAT_SECRET and fixture-harness-api-secret-531"
        }));
        record_entry(&fix.context, entry).unwrap();

        let (entries, total, rejections) =
            query_entries(&fix.context, &LedgerQuery::default()).unwrap();
        assert_eq!(total, 1);
        let entries_json = serde_json::to_string(&entries).unwrap();
        let rejections_json = serde_json::to_string(&rejections).unwrap();
        let summary_json = summarize(&fix.context).unwrap().to_string();

        for (label, text) in [
            ("query_entries", entries_json.as_str()),
            ("recent_rejections", rejections_json.as_str()),
            ("summarize", summary_json.as_str()),
        ] {
            assert!(
                !text.contains("PRIVATE_CHAT_SECRET"),
                "{label} leaked blacklisted chat literal: {text}"
            );
            assert!(
                !text.contains("fixture-console-secret-531")
                    && !text.contains("fixture-harness-api-secret-531"),
                "{label} leaked stored secret: {text}"
            );
            assert!(
                text.contains(REDACTION),
                "{label} expected redaction marker: {text}"
            );
        }
    }

    #[test]
    fn prompt_context_truncation_never_slices_inside_redaction_marker() {
        let fix = Fixture::new("truncate-redaction");
        let mut entry = make_entry(
            "p1",
            "tone",
            LedgerStatus::Accepted,
            "local-planner",
            "prefix PRIVATE_CHAT_SECRET suffix",
        );
        entry.rationale = "alpha PRIVATE_CHAT_SECRET omega".to_string();
        record_entry(&fix.context, entry).unwrap();

        let cfg = fix.context.load_config().unwrap();
        let redacted_cfg = crate::model_view::with_blacklist(&fix.context, &cfg);
        let full = render_bounded_prompt_context_with_redacted_cfg(
            &fix.context,
            &redacted_cfg,
            "p1",
            600,
        );
        assert!(full.contains(REDACTION), "expected marker in full: {full}");

        // Sweep max_chars across every position in the rendered output, including inside 【已隐藏】.
        let total_chars = full.chars().count();
        for cap in 1..=total_chars {
            let cut = render_bounded_prompt_context_with_redacted_cfg(
                &fix.context,
                &redacted_cfg,
                "p1",
                cap,
            );
            assert!(
                cut.chars().count() <= cap,
                "cap={cap} exceeded: {cut}"
            );
            let stripped = cut.replace(REDACTION, "");
            assert!(
                !stripped.contains("【已") && !stripped.contains("隐藏】"),
                "cap={cap} sliced inside redaction marker: {cut}"
            );
        }

        // Also test scrub_field directly when truncation lands inside 【已隐藏】.
        let scrubbed_cut = scrub_field("abc PRIVATE_CHAT_SECRET xyz", &[], &redacted_cfg, 7);
        let scrubbed_stripped = scrubbed_cut.replace(REDACTION, "");
        assert!(
            !scrubbed_stripped.contains("【已") && !scrubbed_stripped.contains("隐藏】"),
            "scrub_field sliced inside redaction marker: {scrubbed_cut}"
        );
    }
}
