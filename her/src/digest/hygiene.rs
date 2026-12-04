//! Four-criterion write-path hygiene verification for `Checking digest`.
//!
//! 1. Verbatim history grounding (`batch_messages` or `evidence::lookup_message_text`).
//! 2. `Fact` / `owner_fact` provenance fidelity (digest outputs are strictly `Inference`).
//! 3. Explicit conversation and `[iff ...]` scope boundaries.
//! 4. Clean supersession of stale, contradicted, or unsupported `Inference` assertions.

use super::evidence::{self, EvidenceMessage, MessageLookup};
use crate::memory::{
    ActiveMemoryRecord, CardEvidenceInput, DigestMemorySupersession, EventSourceLink,
    ImpressionCardEvidence,
};
use crate::runtime::RuntimeContext;
use serde_json::Value;
use std::collections::HashSet;

#[derive(Debug, Clone)]
pub(super) struct ParsedMemory {
    pub subject: Option<String>,
    pub content: String,
    pub source_seqs: Vec<i64>,
    pub quote: Option<String>,
    pub scope: Option<String>,
    pub supersedes: Vec<String>,
}

#[derive(Debug, Clone)]
pub(super) struct ParsedCardEvidence {
    pub seq: i64,
    pub quote: String,
    pub scope: Option<String>,
    pub conversation: Option<String>,
}

#[derive(Debug, Clone)]
pub(super) struct ParsedCardNote {
    pub subject: Option<String>,
    pub content: String,
    pub source_seqs: Vec<i64>,
    pub quote: Option<String>,
    pub scope: Option<String>,
    pub supersedes: Vec<String>,
}

#[derive(Debug, Clone)]
pub(super) struct ParsedCard {
    pub person_id: String,
    pub summary: String,
    pub evidence: Vec<ParsedCardEvidence>,
    pub notes: Vec<ParsedCardNote>,
    pub supersedes: Vec<String>,
    pub scope: Option<String>,
}

#[derive(Debug, Clone)]
pub(super) struct ParsedEvent {
    pub occurred_at: String,
    pub participants: Vec<String>,
    pub summary: String,
    pub source_seqs: Vec<i64>,
    pub quote: Option<String>,
    pub scope: Option<String>,
}

#[derive(Debug, Clone)]
pub(super) struct VerifiedMemory {
    pub subject: Option<String>,
    pub content: String,
    pub kind: Option<&'static str>,
}

#[derive(Debug, Clone)]
pub(super) struct GroundedQuote {
    pub seq: i64,
    pub quote: String,
    pub time_ms: Option<i64>,
    pub message_id: Option<String>,
    pub person_id: Option<String>,
}

#[derive(Debug, Clone)]
pub(super) struct VerifiedMemoryBatch {
    pub memories: Vec<VerifiedMemory>,
    pub superseded: Vec<DigestMemorySupersession>,
}

#[derive(Debug, Clone)]
pub(super) struct VerifiedCardEvidenceBatch {
    pub evidence: Vec<CardEvidenceInput>,
    pub new_inference_count: usize,
}

const NEGATION_TOKENS: [&str; 13] = [
    "不再",
    "已经不",
    "现在不",
    "其实不",
    "从不",
    "不",
    "已经没",
    "现在没",
    "没有",
    "没",
    "戒掉",
    "戒了",
    "放弃",
];

const REPLACEMENT_MARKERS: [(&str, &str); 9] = [
    ("改喝", "喝"),
    ("改用", "用"),
    ("改吃", "吃"),
    ("搬到", "住"),
    ("搬去", "住"),
    ("改为", ""),
    ("改成", ""),
    ("换成", ""),
    ("跳槽到", "工作"),
];

pub(super) fn conv_scope_kind(key: &str) -> &'static str {
    if key.starts_with("private:") {
        "private"
    } else {
        "group"
    }
}

/// Criterion 1: verify `(seq, quote)` against `batch_messages`, optional existing card evidence
/// in the same conversation, or `evidence::lookup_message_text` (`Found` only).
pub(super) fn verify_quote_in_history(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    batch_messages: &[EvidenceMessage],
    existing_verified_inference: &[ImpressionCardEvidence],
    seq: i64,
    quote: &str,
) -> Option<GroundedQuote> {
    let q_trimmed = quote.trim();
    if seq <= 0 || q_trimmed.is_empty() {
        return None;
    }
    if let Some(msg) = batch_messages.iter().find(|m| m.seq == seq) {
        if msg.raw_text.contains(q_trimmed) {
            return Some(GroundedQuote {
                seq,
                quote: q_trimmed.to_string(),
                time_ms: msg.time_ms,
                message_id: msg.message_id.clone(),
                person_id: Some(msg.person_id.clone()),
            });
        }
        return None;
    }
    if let Some(ev) = existing_verified_inference
        .iter()
        .find(|e| e.conversation == key && e.message_seq == Some(seq))
    {
        if ev.quote.contains(q_trimmed) {
            return Some(GroundedQuote {
                seq,
                quote: q_trimmed.to_string(),
                time_ms: None,
                message_id: None,
                person_id: None,
            });
        }
    }
    if let Ok(MessageLookup::Found(text)) = evidence::lookup_message_text(context, cfg, key, seq) {
        if text.contains(q_trimmed) {
            return Some(GroundedQuote {
                seq,
                quote: q_trimmed.to_string(),
                time_ms: None,
                message_id: None,
                person_id: None,
            });
        }
    }
    None
}

fn verify_any_seq_quote(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    batch_messages: &[EvidenceMessage],
    seqs: &[i64],
    quote: Option<&str>,
) -> Option<GroundedQuote> {
    let q = quote?.trim();
    if q.is_empty() || seqs.is_empty() {
        return None;
    }
    for &seq in seqs {
        if let Some(grounded) =
            verify_quote_in_history(context, cfg, key, batch_messages, &[], seq, q)
        {
            return Some(grounded);
        }
    }
    None
}

/// Criterion 3: validate explicit scope / conversation / `[iff ...]` boundaries against `conv_key`
/// and `conv_scope`, rejecting cross-conversation leaks and preserving valid `[iff ...]` markers.
pub(super) fn validate_scope_and_apply_iff(
    conv_key: &str,
    conv_scope: &str,
    declared_scope: Option<&str>,
    text: &str,
) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() || contains_foreign_iff_tag(conv_key, conv_scope, trimmed) {
        return None;
    }
    let Some(raw_scope) = declared_scope.map(str::trim).filter(|s| !s.is_empty()) else {
        return Some(trimmed.to_string());
    };
    if is_foreign_scope_token(conv_key, conv_scope, raw_scope) {
        return None;
    }
    if let Some(cond) = parse_iff_condition(raw_scope) {
        if is_foreign_scope_token(conv_key, conv_scope, cond)
            || contains_foreign_iff_tag(conv_key, conv_scope, cond)
        {
            return None;
        }
        let tag = format!("[iff {cond}]");
        if extract_iff_scope(trimmed).0.is_some() {
            return Some(trimmed.to_string());
        }
        return Some(format!("{tag} {trimmed}"));
    }
    if raw_scope == conv_key || raw_scope == conv_scope {
        return Some(trimmed.to_string());
    }
    if raw_scope.starts_with("group:") || raw_scope.starts_with("private:") {
        return None;
    }
    Some(trimmed.to_string())
}

pub(super) fn validate_scope_marker(
    conv_key: &str,
    conv_scope: &str,
    declared_scope: Option<&str>,
    declared_conv: Option<&str>,
) -> bool {
    for candidate in [declared_scope, declared_conv].into_iter().flatten() {
        let s = candidate.trim();
        if s.is_empty() {
            continue;
        }
        if is_foreign_scope_token(conv_key, conv_scope, s) {
            return false;
        }
        if let Some(cond) = parse_iff_condition(s) {
            if is_foreign_scope_token(conv_key, conv_scope, cond) {
                return false;
            }
        } else if (s.starts_with("group:") || s.starts_with("private:")) && s != conv_key {
            return false;
        }
    }
    true
}

fn parse_iff_condition(raw: &str) -> Option<&str> {
    let s = raw.trim();
    if let Some(inner) = s.strip_prefix("[iff ").and_then(|r| r.strip_suffix(']')) {
        let cond = inner.trim();
        return (!cond.is_empty()).then_some(cond);
    }
    if let Some(inner) = s.strip_prefix("iff:") {
        let cond = inner.trim();
        return (!cond.is_empty()).then_some(cond);
    }
    None
}

fn extract_iff_scope(line: &str) -> (Option<&str>, &str) {
    let trimmed = line.trim();
    if let Some(after) = trimmed.strip_prefix("[iff ") {
        if let Some(end) = after.find(']') {
            let cond = after[..end].trim();
            let rest = after[end + 1..].trim();
            return ((!cond.is_empty()).then_some(cond), rest);
        }
    }
    (None, trimmed)
}

fn is_foreign_scope_token(conv_key: &str, conv_scope: &str, token: &str) -> bool {
    let t = token.trim();
    if t.is_empty() {
        return false;
    }
    if (t.starts_with("group:") || t.starts_with("private:")) && t != conv_key {
        return true;
    }
    match conv_scope {
        "group" => matches!(t, "private" | "私聊" | "私信"),
        "private" => matches!(t, "group" | "群聊" | "群"),
        _ => false,
    }
}

fn contains_foreign_iff_tag(conv_key: &str, conv_scope: &str, text: &str) -> bool {
    let mut rest = text;
    while let Some(start) = rest.find("[iff ") {
        let after = &rest[start + 5..];
        let Some(end) = after.find(']') else {
            break;
        };
        let cond = after[..end].trim();
        for part in cond.split(|c: char| c.is_whitespace() || matches!(c, ',' | '，' | ';' | '；'))
        {
            if is_foreign_scope_token(conv_key, conv_scope, part) {
                return true;
            }
        }
        rest = &after[end + 1..];
    }
    false
}

/// Strip `[iff ...]` and trailing/inline punctuation for semantic comparison.
fn normalize_assertion_core(line: &str) -> String {
    let (_, body) = extract_iff_scope(line);
    body.chars()
        .filter(|c| {
            !c.is_whitespace()
                && !matches!(
                    c,
                    '。' | '，' | '；' | '！' | '？' | '.' | ',' | ';' | '!' | '?' | '：' | ':'
                )
        })
        .collect()
}

fn iff_scopes_compatible(a: &str, b: &str) -> bool {
    match (extract_iff_scope(a).0, extract_iff_scope(b).0) {
        (Some(sa), Some(sb)) => sa == sb,
        _ => true,
    }
}

pub(super) fn matches_supersedes_target(line: &str, target: &str) -> bool {
    let line_t = line.trim();
    let target_t = target.trim();
    if line_t.is_empty() || target_t.is_empty() {
        return false;
    }
    let (_, line_body) = extract_iff_scope(line_t);
    let (_, target_body) = extract_iff_scope(target_t);
    if line_t == target_t || line_body == target_body {
        return true;
    }
    let line_chars = line_body.chars().count();
    let target_chars = target_body.chars().count();
    (target_chars >= 2 && line_body.contains(target_body))
        || (line_chars >= 2 && target_body.contains(line_body))
}

fn contains_negation_token(s: &str) -> bool {
    NEGATION_TOKENS.iter().any(|neg| s.contains(neg))
}

fn has_negation_before(haystack: &str, needle: &str) -> bool {
    let Some(pos) = haystack.find(needle) else {
        return false;
    };
    let prefix = &haystack[..pos];
    NEGATION_TOKENS.iter().any(|neg| prefix.ends_with(neg) || prefix.contains(neg))
}

fn count_shared_bigrams(a: &str, b: &str) -> usize {
    let chars_a: Vec<char> = a.chars().collect();
    if chars_a.len() < 2 || b.chars().count() < 2 {
        return 0;
    }
    let mut seen = HashSet::new();
    let mut matches = 0usize;
    for win in chars_a.windows(2) {
        let bigram: String = win.iter().collect();
        if seen.insert(bigram.clone()) && b.contains(&bigram) {
            matches += 1;
        }
    }
    matches
}

fn check_negated_polarity_pair(positive_or_other: &str, maybe_negated: &str) -> bool {
    for neg in NEGATION_TOKENS {
        let Some(pos) = maybe_negated.find(neg) else {
            continue;
        };
        let before = &maybe_negated[..pos];
        let after = maybe_negated[pos + neg.len()..].trim_end_matches('了');
        let after_len = after.chars().count();
        if after_len >= 2
            && positive_or_other.contains(after)
            && !has_negation_before(positive_or_other, after)
            && (after_len >= 3 || before.is_empty() || count_shared_bigrams(positive_or_other, before) > 0)
        {
            return true;
        }
        if !before.is_empty()
            && after_len >= 2
            && !contains_negation_token(positive_or_other)
            && count_shared_bigrams(positive_or_other, before) > 0
            && count_shared_bigrams(positive_or_other, after) >= 2
        {
            return true;
        }
    }
    false
}

fn check_replacement_transition(old_core: &str, new_core: &str) -> bool {
    for (marker, paired_verb) in REPLACEMENT_MARKERS {
        if !new_core.contains(marker) {
            continue;
        }
        if old_core.contains(marker) && new_core.contains(old_core) {
            continue;
        }
        if !paired_verb.is_empty() && old_core.contains(paired_verb) {
            return true;
        }
        if count_shared_bigrams(old_core, new_core) >= 2 {
            return true;
        }
    }
    false
}

/// Criterion 4: detect whether `new` contradicts or supersedes `old` within compatible `[iff ...]`
/// scope boundaries (never treating identical lines as a contradiction).
pub(super) fn lines_contradict_or_supersede(old: &str, new: &str) -> bool {
    if !iff_scopes_compatible(old, new) {
        return false;
    }
    let old_core = normalize_assertion_core(old);
    let new_core = normalize_assertion_core(new);
    if old_core.is_empty() || new_core.is_empty() || old_core == new_core {
        return false;
    }
    check_negated_polarity_pair(&old_core, &new_core)
        || check_negated_polarity_pair(&new_core, &old_core)
        || check_replacement_transition(&old_core, &new_core)
}

/// Verify and filter parsed general memories through all 4 hygiene criteria, returning the
/// surviving `Inference` memories and non-`Fact` memory IDs to supersede atomically.
pub(super) fn verify_memories(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    batch_messages: &[EvidenceMessage],
    existing_memories: &[ActiveMemoryRecord],
    parsed_memories: &[ParsedMemory],
) -> VerifiedMemoryBatch {
    let conv_scope = conv_scope_kind(key);
    let mut accepted: Vec<(VerifiedMemory, Vec<String>)> = Vec::new();

    for mem in parsed_memories {
        // Criterion 1: require verified source seq + verbatim quote.
        if verify_any_seq_quote(
            context,
            cfg,
            key,
            batch_messages,
            &mem.source_seqs,
            mem.quote.as_deref(),
        )
        .is_none()
        {
            continue;
        }
        // Criterion 3: reject cross-conversation scope leaks and preserve `[iff ...]`.
        let Some(scoped_content) =
            validate_scope_and_apply_iff(key, conv_scope, mem.scope.as_deref(), &mem.content)
        else {
            continue;
        };

        // Criterion 2: never supersede or contradict an existing verified `Fact`.
        let conflicts_with_fact = existing_memories.iter().filter(|m| m.is_fact).any(|fact| {
            mem.supersedes.iter().any(|target| {
                target.trim().parse::<i64>().ok() == Some(fact.id)
                    || matches_supersedes_target(&fact.content, target)
            }) || lines_contradict_or_supersede(&fact.content, &scoped_content)
        });
        if conflicts_with_fact {
            continue;
        }

        // Criterion 4 (in-batch): if this item supersedes/contradicts an earlier item in the same
        // batch, drop the stale earlier item before appending the replacement.
        accepted.retain(|(prev, _)| {
            let explicit = mem
                .supersedes
                .iter()
                .any(|t| matches_supersedes_target(&prev.content, t));
            !explicit && !lines_contradict_or_supersede(&prev.content, &scoped_content)
        });

        accepted.push((
            VerifiedMemory {
                subject: mem.subject.clone(),
                content: scoped_content,
                // Criterion 2: digest-derived assertions are strictly `Inference` (`None` -> `"inference"`).
                kind: None,
            },
            mem.supersedes.clone(),
        ));
    }

    let mut superseded: Vec<DigestMemorySupersession> = Vec::new();
    let mut seen_old_ids: HashSet<i64> = HashSet::new();
    for (idx, (new_mem, targets)) in accepted.iter().enumerate() {
        for old in existing_memories.iter().filter(|m| !m.is_fact) {
            let explicit = targets.iter().any(|t| {
                t.trim().parse::<i64>().ok() == Some(old.id)
                    || matches_supersedes_target(&old.content, t)
            });
            let implicit = lines_contradict_or_supersede(&old.content, &new_mem.content);
            if (explicit || implicit) && seen_old_ids.insert(old.id) {
                superseded.push(DigestMemorySupersession {
                    old_memory_id: old.id,
                    replacement_memory_index: Some(idx),
                });
            }
        }
    }

    VerifiedMemoryBatch {
        memories: accepted.into_iter().map(|(m, _)| m).collect(),
        superseded,
    }
}

/// Verify parsed card evidence against Criterion 1 (verbatim quote) and Criterion 3 (scope),
/// preserving Criterion 2 (`owner_fact == true` unconditionally kept, new digest evidence strictly
/// `owner_fact = false`).
pub(super) fn verify_card_evidence(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    conv_scope: &str,
    batch_messages: &[EvidenceMessage],
    existing_owner_facts: &[ImpressionCardEvidence],
    existing_verified_inference: &[ImpressionCardEvidence],
    parsed_evidence: &[ParsedCardEvidence],
) -> VerifiedCardEvidenceBatch {
    let mut evidence_out = Vec::new();
    let mut seen_quotes = HashSet::new();
    let mut new_inference_count = 0usize;

    for fact in existing_owner_facts {
        let q = fact.quote.trim().to_string();
        if !q.is_empty() && seen_quotes.insert((None, q.clone(), true)) {
            evidence_out.push(CardEvidenceInput {
                conversation: fact.conversation.clone(),
                scope: fact.scope.clone(),
                message_seq: fact.message_seq,
                quote: q,
                owner_fact: true,
            });
        }
    }

    for ev in parsed_evidence {
        if !validate_scope_marker(
            key,
            conv_scope,
            ev.scope.as_deref(),
            ev.conversation.as_deref(),
        ) {
            continue;
        }
        let Some(grounded) = verify_quote_in_history(
            context,
            cfg,
            key,
            batch_messages,
            existing_verified_inference,
            ev.seq,
            &ev.quote,
        ) else {
            continue;
        };
        if seen_quotes.insert((Some(grounded.seq), grounded.quote.clone(), false)) {
            new_inference_count += 1;
            evidence_out.push(CardEvidenceInput {
                conversation: key.to_string(),
                scope: conv_scope.to_string(),
                message_seq: Some(grounded.seq),
                quote: grounded.quote,
                owner_fact: false,
            });
        }
    }

    VerifiedCardEvidenceBatch {
        evidence: evidence_out,
        new_inference_count,
    }
}

/// Filter card summary inference lines through Criteria 2, 3, and 4:
/// - Drop lines duplicating or contradicting `owner_fact` lines.
/// - Reject cross-conversation `[iff ...]` scope leaks while preserving valid `[iff ...]` lines.
/// - Remove `unsupported_quotes`, explicit `supersedes` targets, and stale lines contradicted by
///   later lines in the same update.
pub(super) fn filter_card_inference_lines(
    key: &str,
    conv_scope: &str,
    card_scope: Option<&str>,
    raw_summary: &str,
    owner_fact_lines: &[String],
    unsupported_quotes: &[String],
    supersedes: &[String],
) -> Vec<String> {
    let mut kept: Vec<String> = Vec::new();
    for raw_line in raw_summary.lines() {
        let Some(line) = validate_scope_and_apply_iff(key, conv_scope, card_scope, raw_line) else {
            continue;
        };
        if owner_fact_lines
            .iter()
            .any(|f| f == &line || lines_contradict_or_supersede(f, &line))
        {
            continue;
        }
        if unsupported_quotes
            .iter()
            .any(|uq| !uq.trim().is_empty() && line.contains(uq.trim()))
        {
            continue;
        }
        if supersedes
            .iter()
            .any(|t| matches_supersedes_target(&line, t))
        {
            continue;
        }
        kept.retain(|prev| {
            prev != &line && !lines_contradict_or_supersede(prev, &line)
        });
        kept.push(line);
    }
    kept
}

/// Collect `impression_card_evidence` IDs to mark `superseded_by` on card update.
pub(super) fn collect_superseded_card_evidence_ids(
    unsupported_ids: &[i64],
    existing_verified_inference: &[ImpressionCardEvidence],
    kept_inference_lines: &[String],
    new_evidence: &[CardEvidenceInput],
    supersedes: &[String],
    pending: bool,
) -> Vec<i64> {
    let mut ids: Vec<i64> = unsupported_ids.to_vec();
    if pending {
        return ids;
    }
    for ev in existing_verified_inference {
        if ev.owner_fact || ids.contains(&ev.id) {
            continue;
        }
        let still_cited = new_evidence.iter().any(|ne| {
            !ne.owner_fact && ne.message_seq == ev.message_seq && ne.quote == ev.quote
        });
        let explicitly_superseded = supersedes
            .iter()
            .any(|t| matches_supersedes_target(&ev.quote, t));
        let contradicted = kept_inference_lines
            .iter()
            .any(|line| lines_contradict_or_supersede(&ev.quote, line));
        if explicitly_superseded || contradicted || !still_cited {
            ids.push(ev.id);
        }
    }
    ids
}

/// Verify a card note against all 4 hygiene criteria (always enforcing verbatim `seq`/`quote`
/// grounding, `Fact`/`owner_fact` non-contradiction, scope boundaries, and returning
/// `supersedes` targets for stale `Inference` cleanup).
pub(super) fn verify_card_note(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    conv_scope: &str,
    batch_messages: &[EvidenceMessage],
    existing_memories: &[ActiveMemoryRecord],
    owner_fact_lines: &[String],
    note: &ParsedCardNote,
) -> Option<(VerifiedMemory, Vec<String>)> {
    // Criterion 1: ALWAYS require verified source seq + verbatim quote for card.notes.
    verify_any_seq_quote(
        context,
        cfg,
        key,
        batch_messages,
        &note.source_seqs,
        note.quote.as_deref(),
    )?;
    // Criterion 3: validate scope / `[iff ...]` boundaries.
    let content =
        validate_scope_and_apply_iff(key, conv_scope, note.scope.as_deref(), &note.content)?;
    // Criterion 2: never contradict or supersede an existing verified `Fact` or card `owner_fact`.
    if conflicts_with_fact_or_owner_fact(existing_memories, owner_fact_lines, &content, &note.supersedes) {
        return None;
    }
    Some((
        VerifiedMemory {
            subject: note.subject.clone(),
            content,
            kind: Some("impression"),
        },
        note.supersedes.clone(),
    ))
}

pub(super) fn conflicts_with_fact_or_owner_fact(
    existing_memories: &[ActiveMemoryRecord],
    owner_fact_lines: &[String],
    content: &str,
    supersedes: &[String],
) -> bool {
    let conflicts_with_fact = existing_memories.iter().filter(|m| m.is_fact).any(|fact| {
        supersedes.iter().any(|target| {
            target.trim().parse::<i64>().ok() == Some(fact.id)
                || matches_supersedes_target(&fact.content, target)
        }) || lines_contradict_or_supersede(&fact.content, content)
    });
    if conflicts_with_fact {
        return true;
    }
    owner_fact_lines
        .iter()
        .any(|f| f == content || lines_contradict_or_supersede(f, content))
}

/// Criterion 1 & 3 for dated events: require verified `source_seqs` + verbatim `quote` and valid
/// scope; never emit unquoted `EventSourceLink { quote: None }`.
pub(super) fn verify_event_sources(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    batch_messages: &[EvidenceMessage],
    ev: &ParsedEvent,
) -> Option<(Vec<EventSourceLink>, Vec<i64>, Vec<String>, String)> {
    let conv_scope = conv_scope_kind(key);
    let scoped_summary =
        validate_scope_and_apply_iff(key, conv_scope, ev.scope.as_deref(), &ev.summary)?;
    let quote_trimmed = ev.quote.as_deref().map(str::trim).filter(|q| !q.is_empty())?;
    if ev.source_seqs.is_empty() {
        return None;
    }

    let mut sources = Vec::new();
    let mut seen_seqs = HashSet::new();
    let mut matched_times = Vec::new();
    let mut matched_people = Vec::new();

    for &seq in &ev.source_seqs {
        if !seen_seqs.insert(seq) {
            continue;
        }
        let Some(grounded) = verify_quote_in_history(
            context,
            cfg,
            key,
            batch_messages,
            &[],
            seq,
            quote_trimmed,
        ) else {
            continue;
        };
        if let Some(t) = grounded.time_ms {
            matched_times.push(t);
        }
        if let Some(person) = grounded.person_id {
            if !matched_people.contains(&person) {
                matched_people.push(person);
            }
        }
        sources.push(EventSourceLink {
            conversation: key.to_string(),
            message_seq: Some(grounded.seq),
            message_id: grounded.message_id,
            quote: Some(grounded.quote),
        });
    }

    if sources.is_empty() {
        return None;
    }
    Some((sources, matched_times, matched_people, scoped_summary))
}
