//! One digest run over one conversation's new evidence.
use super::evidence;
use crate::harness::one_shot::OneShot;
use crate::memory::{
    CardEvidenceInput, DigestCardWrite, DigestCursor, EventSourceLink, MemoryStore, NewDatedEvent,
    NewMemory, PersonCardDetail,
};
use crate::runtime::RuntimeContext;
use serde_json::Value;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};

/// The one digest prompt (system message); the conversation evidence follows as the user message.
pub(crate) const PROMPT: &str = "你在整理自己对这个会话里的人和事的记忆。下面是这个会话自上次整理以来的新消息（#序号 发言人：内容；“我”是你自己说过的话），后面可能附有当前人物印象参考。用你自己的判断，挑出以后和他们相处还会用得上的东西：这个人是谁、他在意什么、约定和承诺、发生过的事。你写下的都是你的推断，不是原话。输出 JSON：如果只需记录一般记忆，输出数组 [{\"subject\":\"人名或话题名\",\"content\":\"一句话，200 字以内\"}]（最多 8 项，没有就输出 []）；如果要更新人物印象卡或记录带日期的重要共同经历事件，输出对象 {\"memories\":[...],\"cards\":[{\"personId\":\"对方ID或称呼\",\"summary\":\"简短分条总结\",\"evidence\":[{\"seq\":消息序号,\"quote\":\"引用的消息原话片段\"}],\"notes\":[{\"subject\":\"细节主题\",\"content\":\"补充细节\"}]}],\"events\":[{\"occurredAt\":\"YYYY-MM-DD\",\"participants\":[\"参与者\"],\"summary\":\"事件摘要\",\"sourceSeqs\":[消息序号],\"quote\":\"原话片段\"}]}。每条印象卡结论都必须引用真实消息序号与原话片段，不要编造；没有值得记的就输出 []。不要输出其他内容。";

const MAX_ITEMS: usize = 8;
const MAX_CONTENT_CHARS: usize = 200;
const MAX_SUBJECT_CHARS: usize = 40;
const MAX_PERSON_ID_CHARS: usize = 64;
/// Batches without an incoming message one call moves past (each read consumes at most 2000 rows).
const MAX_SKIPS: usize = 64;

#[derive(Debug, PartialEq)]
pub(crate) enum Outcome {
    /// Nothing new (or not enough, or digested too recently, or another run was first).
    Quiet,
    /// Daily token cap was reached before calling the model; remaining conversations keep their cursors.
    TokenCapReached,
    Written { through: i64, memories: usize },
}

/// Fixed vocabulary only; never model or storage text.
#[derive(Debug, PartialEq)]
pub(crate) enum DigestError {
    Evidence,
    Model(&'static str),
    Output(&'static str),
    Storage,
    Cancelled,
}

impl DigestError {
    pub(crate) fn step(&self) -> &'static str {
        match self { Self::Evidence => "evidence", Self::Model(_) => "model", Self::Output(_) => "digest-result",
            Self::Storage => "memory-write", Self::Cancelled => "cancel" }
    }
    pub(crate) fn kind(&self) -> &'static str {
        match self { Self::Evidence | Self::Storage => "storage", Self::Model(kind) | Self::Output(kind) => kind, Self::Cancelled => "cancelled" }
    }
}

pub(crate) struct Limits {
    pub min_messages: usize,
    pub min_interval_ms: i64,
}

/// What holds a digest. It is checked right before the model call and right before every write.
pub(crate) trait Hold {
    fn held(&self) -> bool;
}

/// Idle rotation and tests: the cancel flag alone.
impl Hold for AtomicBool {
    fn held(&self) -> bool {
        self.load(Ordering::SeqCst)
    }
}

pub(crate) struct Digest<'a> {
    context: &'a RuntimeContext,
    cfg: &'a Value,
    model: &'a dyn OneShot,
    store: &'a MemoryStore,
}

impl<'a> Digest<'a> {
    pub(crate) fn new(
        context: &'a RuntimeContext,
        cfg: &'a Value,
        model: &'a dyn OneShot,
        store: &'a MemoryStore,
    ) -> Self {
        Self {
            context,
            cfg,
            model,
            store,
        }
    }

    /// Conversations in digest order: never digested first, then the longest since its last digest; ties by key.
    pub(crate) fn conversations(&self) -> Result<Vec<String>, DigestError> {
        let keys = evidence::conversations(self.context).map_err(|_| DigestError::Evidence)?;
        let space = evidence::space(self.context);
        let mut ordered = Vec::with_capacity(keys.len());
        for key in keys {
            let cursor = self
                .store
                .for_reader(&key)
                .digest_cursor(space)
                .map_err(|_| DigestError::Storage)?;
            ordered.push((cursor.map_or(0, |c| c.digested_at), key));
        }
        ordered.sort();
        Ok(ordered.into_iter().map(|(_, key)| key).collect())
    }

    /// Digest `key`'s evidence after its cursor. `hold` is checked right before the model call and right
    /// before every write; a held run returns `Cancelled` and writes nothing more. A failed model call or
    /// answer writes no memory, keeps the cursor and records the failure time (backoff `min_interval_ms`).
    pub(crate) fn run_conversation(&self, key: &str, limits: &Limits, hold: &dyn Hold) -> Result<Outcome, DigestError> {
        if hold.held() { return Err(DigestError::Cancelled); }
        let reader = self.store.for_reader(key);
        let space = evidence::space(self.context);
        let mut cursor: DigestCursor = reader.digest_cursor(space).map_err(|_| DigestError::Storage)?.unwrap_or_default();
        let now = crate::social_state::now_ms();
        let last = cursor.digested_at.max(cursor.failed_at);
        if limits.min_interval_ms > 0 && last > 0 && now - last < limits.min_interval_ms {
            return Ok(Outcome::Quiet);
        }
        let max_chars = max_input_chars(self.cfg);
        let mut skips = 0;
        let batch = loop {
            let Some(batch) = evidence::read(self.context, self.cfg, key, space, cursor, max_chars, limits.min_messages.max(1))
                .map_err(|_| DigestError::Evidence)? else { return Ok(Outcome::Quiet) };
            if batch.messages > 0 { break batch; }
            // Rows that render no message (commands, HER's frames, blanked raw text): move past them without the model.
            if batch.through == cursor.through || skips == MAX_SKIPS {
                return Ok(Outcome::Quiet);
            }
            if hold.held() { return Err(DigestError::Cancelled); }
            // HER's replies wait for a batch that reaches the model; the rows move, and the replies keep the position this read started from.
            let kept = batch.from;
            if reader.write_digest(space, cursor.through, batch.through, kept, &[]).map_err(|_| DigestError::Storage)?.is_none() {
                return Ok(Outcome::Quiet);
            }
            cursor.through = batch.through;
            (cursor.replies_ms, cursor.replies_seq) = kept;
            skips += 1;
        };
        if batch.pending < limits.min_messages.max(1) { return Ok(Outcome::Quiet); }
        let day = civil_day(self.cfg, now);
        let token_cap = crate::settings::DIGEST_DAILY_TOKEN_CAP.integer(self.cfg);
        let used_tokens = self.store.digest_token_usage(&day).map_err(|_| DigestError::Storage)?;
        if used_tokens >= token_cap {
            return Ok(Outcome::TokenCapReached);
        }
        let verified_cards = self.verify_existing_cards(key)?;
        let input = self.append_card_context(&batch.input, key, &verified_cards, max_chars);
        if hold.held() { return Err(DigestError::Cancelled); }
        let answer = self.model.complete_with_usage(PROMPT, &input).map_err(|error| DigestError::Model(error.0));
        let parsed = match answer {
            Ok((text, spent_tokens)) => {
                if spent_tokens > 0 {
                    let _ = self.store.add_digest_token_usage(&day, spent_tokens as i64);
                }
                parse_output(&text)
            }
            Err(error) => Err(error),
        };
        let parsed = match parsed {
            Ok(parsed) => parsed,
            Err(error) => {
                // Best effort: an unrecorded failure only loses the backoff.
                let _ = reader.digest_failed(space);
                return Err(error);
            }
        };
        let source = format!("digest:{key}:{space}:{}-{}", batch.first, batch.through);
        let mut owned_notes: Vec<(Option<String>, String, Option<&'static str>)> = parsed
            .memories
            .into_iter()
            .map(|(subject, content)| (subject, content, None))
            .collect();
        let card_plans = self.build_card_plans(key, &batch.evidence_messages, &verified_cards, &parsed.cards, &mut owned_notes)?;
        let event_plans = self.build_event_plans(key, &batch.evidence_messages, &parsed.events, now);
        let memories: Vec<NewMemory<'_>> = owned_notes
            .iter()
            .map(|(subject, content, kind)| NewMemory {
                owner_type: "session",
                scope: None,
                kind: kind.unwrap_or("inference"),
                subject: subject.as_deref(),
                content,
                tags: kind.map(|_| "card-detail"),
                source: &source,
                importance: 0.5,
            })
            .collect();
        let card_writes: Vec<DigestCardWrite<'_>> = card_plans
            .iter()
            .map(|plan| DigestCardWrite {
                person_id: &plan.person_id,
                scope: key,
                summary: &plan.summary,
                provenance: &plan.provenance,
                pending: plan.pending,
                source_run: Some(&source),
                evidence: &plan.evidence,
                superseded_evidence_ids: &plan.superseded_ids,
                clear_active: plan.clear_active,
            })
            .collect();
        let event_writes: Vec<NewDatedEvent<'_>> = event_plans
            .iter()
            .map(|ev| NewDatedEvent {
                occurred_at: &ev.occurred_at,
                saved_at: Some(now),
                participants: &ev.participants,
                summary: &ev.summary,
                sources: &ev.sources,
                provenance: "inference",
                source_kind: "digest",
            })
            .collect();
        if hold.held() { return Err(DigestError::Cancelled); }
        match reader
            .write_digest_with_cards_and_events(
                space,
                cursor.through,
                batch.through,
                batch.replies,
                &memories,
                &card_writes,
                &event_writes,
            )
            .map_err(|_| DigestError::Storage)?
        {
            Some(written) => Ok(Outcome::Written { through: batch.through, memories: written.len() }),
            None => Ok(Outcome::Quiet),
        }
    }
}

fn civil_day(cfg: &Value, now_ms: i64) -> String {
    crate::local_time::at(now_ms, &crate::local_time::configured_zone(cfg))
        .date()
        .to_string()
}

struct VerifiedCardState {
    detail: PersonCardDetail,
    owner_facts: Vec<crate::memory::ImpressionCardEvidence>,
    verified_inference: Vec<crate::memory::ImpressionCardEvidence>,
    unsupported_ids: Vec<i64>,
    unsupported_quotes: Vec<String>,
}

struct CardWritePlan {
    person_id: String,
    summary: String,
    provenance: String,
    pending: bool,
    evidence: Vec<CardEvidenceInput>,
    superseded_ids: Vec<i64>,
    clear_active: bool,
}

struct ParsedCard {
    person_id: String,
    summary: String,
    evidence: Vec<(i64, String)>,
    notes: Vec<(Option<String>, String)>,
}

struct ParsedEvent {
    occurred_at: String,
    participants: Vec<String>,
    summary: String,
    source_seqs: Vec<i64>,
    quote: Option<String>,
}

struct EventWritePlan {
    occurred_at: String,
    participants: Vec<String>,
    summary: String,
    sources: Vec<EventSourceLink>,
}

struct ParsedOutput {
    memories: Vec<(Option<String>, String)>,
    cards: Vec<ParsedCard>,
    events: Vec<ParsedEvent>,
}

impl Digest<'_> {
    fn verify_existing_cards(&self, key: &str) -> Result<Vec<VerifiedCardState>, DigestError> {
        let details = self.store.cards_in_scope(key).map_err(|_| DigestError::Storage)?;
        let mut out = Vec::with_capacity(details.len());
        for detail in details {
            let mut owner_facts = Vec::new();
            let mut verified_inference = Vec::new();
            let mut unsupported_ids = Vec::new();
            let mut unsupported_quotes = Vec::new();
            if let Some(active) = &detail.active {
                for ev in &active.evidence {
                    if ev.superseded_by.is_some() {
                        continue;
                    }
                    if ev.owner_fact {
                        owner_facts.push(ev.clone());
                        continue;
                    }
                    let supported = match ev.message_seq {
                        None => false,
                        Some(seq) => match evidence::lookup_message_text(self.context, self.cfg, &ev.conversation, seq) {
                            Ok(evidence::MessageLookup::Found(text)) => {
                                let q = ev.quote.trim();
                                !q.is_empty() && text.contains(q)
                            }
                            Ok(evidence::MessageLookup::Missing) => false,
                            Ok(evidence::MessageLookup::Unknown) => true,
                            Err(_) => true,
                        },
                    };
                    if supported {
                        verified_inference.push(ev.clone());
                    } else {
                        unsupported_ids.push(ev.id);
                        unsupported_quotes.push(ev.quote.clone());
                    }
                }
            }
            out.push(VerifiedCardState {
                detail,
                owner_facts,
                verified_inference,
                unsupported_ids,
                unsupported_quotes,
            });
        }
        Ok(out)
    }

    fn append_card_context(
        &self,
        base_input: &str,
        key: &str,
        verified_cards: &[VerifiedCardState],
        max_chars: usize,
    ) -> String {
        let short_term = evidence::short_term_impressions(self.context, key);
        if verified_cards.is_empty() && short_term.is_empty() {
            return base_input.to_string();
        }
        let view = crate::model_view::with_blacklist(self.context, self.cfg);
        let mut lines = Vec::new();
        for vc in verified_cards {
            let mut kept_lines: Vec<String> = vc
                .detail
                .active
                .as_ref()
                .map(|a| {
                    a.version
                        .summary
                        .lines()
                        .map(str::trim)
                        .filter(|l| !l.is_empty())
                        .filter(|l| !vc.unsupported_quotes.iter().any(|uq| l == uq || (!uq.trim().is_empty() && l.contains(uq.trim()))))
                        .map(|l| crate::model_view::strip_from_model_text(l, &view))
                        .collect()
                })
                .unwrap_or_default();
            for fact in &vc.owner_facts {
                let q = crate::model_view::strip_from_model_text(fact.quote.trim(), &view);
                if !q.is_empty() && !kept_lines.iter().any(|l| l == &q) {
                    kept_lines.insert(0, q);
                }
            }
            if !kept_lines.is_empty() {
                lines.push(format!("- {}: {}", vc.detail.card.person_id, kept_lines.join(" / ")));
            }
        }
        for (name, traits) in short_term {
            let clean_name = crate::model_view::strip_from_model_text(&name, &view);
            let clean_traits: Vec<String> = traits
                .into_iter()
                .map(|t| crate::model_view::strip_from_model_text(&t, &view))
                .collect();
            lines.push(format!("- 近期印象 {clean_name}: {}", clean_traits.join("、")));
        }
        if lines.is_empty() {
            return base_input.to_string();
        }
        let mut out = base_input.to_string();
        let header = "\n\n【当前人物印象参考】";
        if out.chars().count() + header.chars().count() >= max_chars {
            return out;
        }
        out.push_str(header);
        for line in lines {
            let next_len = out.chars().count() + 1 + line.chars().count();
            if next_len > max_chars {
                break;
            }
            out.push('\n');
            out.push_str(&line);
        }
        out
    }

    fn build_card_plans(
        &self,
        key: &str,
        batch_messages: &[evidence::EvidenceMessage],
        verified_cards: &[VerifiedCardState],
        parsed_cards: &[ParsedCard],
        notes_out: &mut Vec<(Option<String>, String, Option<&'static str>)>,
    ) -> Result<Vec<CardWritePlan>, DigestError> {
        let conv_scope = if key.starts_with("private:") { "private" } else { "group" };
        let is_owner_private = crate::config::owner_id(self.cfg)
            .is_some_and(|id| id.matches_conversation(key));
        let manual_private = is_owner_private
            && crate::settings::CARDS_PRIVATE_APPROVAL.read(self.cfg) == "manual";
        let max_card_tokens = crate::settings::CARDS_MAX_TOKENS.integer(self.cfg).max(1) as usize;

        let mut plans = Vec::new();
        let mut touched_people = HashSet::new();

        for card in parsed_cards {
            let person_id = batch_messages
                .iter()
                .find(|m| m.speaker == card.person_id || m.person_id == card.person_id)
                .map(|m| m.person_id.clone())
                .unwrap_or_else(|| card.person_id.clone());
            if !touched_people.insert(person_id.clone()) {
                continue;
            }
            let existing = verified_cards.iter().find(|vc| vc.detail.card.person_id == person_id);
            let mut evidence_out: Vec<CardEvidenceInput> = Vec::new();
            let mut seen_quotes = HashSet::new();

            if let Some(vc) = existing {
                for fact in &vc.owner_facts {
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
            }

            for (seq, quote) in &card.evidence {
                let q_trimmed = quote.trim();
                if q_trimmed.is_empty() {
                    continue;
                }
                let matched_raw = batch_messages
                    .iter()
                    .find(|m| m.seq == *seq)
                    .map(|m| m.raw_text.clone())
                    .or_else(|| {
                        existing.and_then(|vc| {
                            vc.verified_inference
                                .iter()
                                .find(|e| e.message_seq == Some(*seq))
                                .map(|e| e.quote.clone())
                        })
                    })
                    .or_else(|| match evidence::lookup_message_text(self.context, self.cfg, key, *seq) {
                        Ok(evidence::MessageLookup::Found(t)) => Some(t),
                        _ => None,
                    });
                let Some(raw) = matched_raw else {
                    continue;
                };
                if !raw.contains(q_trimmed) {
                    continue;
                }
                if seen_quotes.insert((Some(*seq), q_trimmed.to_string(), false)) {
                    evidence_out.push(CardEvidenceInput {
                        conversation: key.to_string(),
                        scope: conv_scope.to_string(),
                        message_seq: Some(*seq),
                        quote: q_trimmed.to_string(),
                        owner_fact: false,
                    });
                }
            }

            if evidence_out.is_empty() {
                continue;
            }

            let owner_fact_lines: Vec<String> = existing
                .map(|vc| {
                    vc.owner_facts
                        .iter()
                        .map(|f| f.quote.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            let unsupported_quotes: Vec<String> = existing
                .map(|vc| vc.unsupported_quotes.clone())
                .unwrap_or_default();

            let inference_lines: Vec<String> = card
                .summary
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .filter(|l| !owner_fact_lines.iter().any(|f| f == l))
                .filter(|l| !unsupported_quotes.iter().any(|uq| !uq.trim().is_empty() && l.contains(uq.trim())))
                .map(str::to_string)
                .collect();

            let (summary, overflow_lines) = cap_card_summary(&owner_fact_lines, &inference_lines, max_card_tokens);
            for line in overflow_lines {
                notes_out.push((Some(person_id.clone()), line, Some("impression")));
            }
            for (subj, content) in &card.notes {
                notes_out.push((subj.clone().or_else(|| Some(person_id.clone())), content.clone(), Some("impression")));
            }

            let superseded_ids = existing.map(|vc| vc.unsupported_ids.clone()).unwrap_or_default();
            let provenance = if evidence_out.iter().all(|e| e.owner_fact) {
                "owner_fact"
            } else {
                "inference"
            };
            plans.push(CardWritePlan {
                person_id,
                summary,
                provenance: provenance.to_string(),
                pending: manual_private,
                evidence: evidence_out,
                superseded_ids,
                clear_active: false,
            });
        }

        // Also supersede unsupported inference lines on untouched existing cards in this scope.
        for vc in verified_cards {
            if vc.unsupported_ids.is_empty() || touched_people.contains(&vc.detail.card.person_id) {
                continue;
            }
            let remaining_ev: Vec<CardEvidenceInput> = vc
                .owner_facts
                .iter()
                .chain(vc.verified_inference.iter())
                .map(|e| CardEvidenceInput {
                    conversation: e.conversation.clone(),
                    scope: e.scope.clone(),
                    message_seq: e.message_seq,
                    quote: e.quote.clone(),
                    owner_fact: e.owner_fact,
                })
                .collect();
            if remaining_ev.is_empty() {
                plans.push(CardWritePlan {
                    person_id: vc.detail.card.person_id.clone(),
                    summary: String::new(),
                    provenance: "inference".to_string(),
                    pending: false,
                    evidence: Vec::new(),
                    superseded_ids: vc.unsupported_ids.clone(),
                    clear_active: true,
                });
            } else {
                let owner_fact_lines: Vec<String> = vc
                    .owner_facts
                    .iter()
                    .map(|f| f.quote.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                let mut kept_lines: Vec<String> = vc
                    .detail
                    .active
                    .as_ref()
                    .map(|a| {
                        a.version
                            .summary
                            .lines()
                            .map(str::trim)
                            .filter(|l| !l.is_empty())
                            .filter(|l| !vc.unsupported_quotes.iter().any(|uq| !uq.trim().is_empty() && l.contains(uq.trim())))
                            .filter(|l| !owner_fact_lines.iter().any(|f| f == l))
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                if kept_lines.is_empty() && !vc.verified_inference.is_empty() {
                    kept_lines = vc.verified_inference.iter().map(|e| e.quote.clone()).collect();
                }
                let (summary, _) = cap_card_summary(&owner_fact_lines, &kept_lines, max_card_tokens);
                let provenance = if remaining_ev.iter().all(|e| e.owner_fact) {
                    "owner_fact"
                } else {
                    "inference"
                };
                plans.push(CardWritePlan {
                    person_id: vc.detail.card.person_id.clone(),
                    summary,
                    provenance: provenance.to_string(),
                    pending: false,
                    evidence: remaining_ev,
                    superseded_ids: vc.unsupported_ids.clone(),
                    clear_active: false,
                });
            }
        }

        Ok(plans)
    }

    fn build_event_plans(
        &self,
        key: &str,
        batch_messages: &[evidence::EvidenceMessage],
        parsed_events: &[ParsedEvent],
        now_ms: i64,
    ) -> Vec<EventWritePlan> {
        let mut plans = Vec::new();
        for ev in parsed_events {
            let mut sources: Vec<EventSourceLink> = Vec::new();
            let mut seen_seqs = HashSet::new();
            let mut matched_times = Vec::new();
            let mut matched_people = Vec::new();
            let quote_trimmed = ev.quote.as_deref().map(str::trim).filter(|q| !q.is_empty());

            for &seq in &ev.source_seqs {
                if !seen_seqs.insert(seq) {
                    continue;
                }
                if let Some(msg) = batch_messages.iter().find(|m| m.seq == seq) {
                    if let Some(t) = msg.time_ms {
                        matched_times.push(t);
                    }
                    if !matched_people.contains(&msg.person_id) {
                        matched_people.push(msg.person_id.clone());
                    }
                    let verified_quote = quote_trimmed
                        .filter(|q| msg.raw_text.contains(q))
                        .map(str::to_string);
                    sources.push(EventSourceLink {
                        conversation: key.to_string(),
                        message_seq: Some(seq),
                        message_id: msg.message_id.clone(),
                        quote: verified_quote,
                    });
                } else if let Ok(evidence::MessageLookup::Found(text)) =
                    evidence::lookup_message_text(self.context, self.cfg, key, seq)
                {
                    let verified_quote = quote_trimmed
                        .filter(|q| text.contains(q))
                        .map(str::to_string);
                    sources.push(EventSourceLink {
                        conversation: key.to_string(),
                        message_seq: Some(seq),
                        message_id: None,
                        quote: verified_quote,
                    });
                }
            }

            if sources.is_empty() {
                if let Some(q) = quote_trimmed {
                    if let Some(msg) = batch_messages.iter().find(|m| m.raw_text.contains(q)) {
                        if let Some(t) = msg.time_ms {
                            matched_times.push(t);
                        }
                        if !matched_people.contains(&msg.person_id) {
                            matched_people.push(msg.person_id.clone());
                        }
                        sources.push(EventSourceLink {
                            conversation: key.to_string(),
                            message_seq: Some(msg.seq),
                            message_id: msg.message_id.clone(),
                            quote: Some(q.to_string()),
                        });
                    }
                }
            }

            if sources.is_empty() {
                sources.push(EventSourceLink {
                    conversation: key.to_string(),
                    message_seq: batch_messages.first().map(|m| m.seq),
                    message_id: None,
                    quote: None,
                });
            }

            let occurred_at = if ev.occurred_at.is_empty() {
                let fallback_ms = matched_times
                    .first()
                    .copied()
                    .or_else(|| batch_messages.iter().find_map(|m| m.time_ms))
                    .unwrap_or(now_ms);
                civil_day(self.cfg, fallback_ms)
            } else {
                ev.occurred_at.clone()
            };

            let participants = if ev.participants.is_empty() {
                matched_people
            } else {
                ev.participants.clone()
            };

            plans.push(EventWritePlan {
                occurred_at,
                participants,
                summary: ev.summary.clone(),
                sources,
            });
        }
        plans
    }
}

fn cap_card_summary(
    owner_facts: &[String],
    inference_lines: &[String],
    max_tokens: usize,
) -> (String, Vec<String>) {
    let mut kept: Vec<String> = owner_facts.to_vec();
    let mut overflow = Vec::new();
    for line in inference_lines {
        let mut candidate = kept.clone();
        candidate.push(line.clone());
        let joined = candidate.join("\n");
        if crate::briefing::estimate_tokens(&joined) <= max_tokens {
            kept.push(line.clone());
        } else {
            overflow.push(line.clone());
        }
    }
    (kept.join("\n"), overflow)
}

fn max_input_chars(cfg: &Value) -> usize {
    crate::settings::DIGEST_MAX_INPUT_CHARS.integer(cfg) as usize
}

fn parse_memory_items(values: &[Value]) -> Vec<(Option<String>, String)> {
    values
        .iter()
        .filter_map(|value| {
            let content: String = value
                .get("content")?
                .as_str()?
                .trim()
                .chars()
                .take(MAX_CONTENT_CHARS)
                .collect();
            if content.is_empty() {
                return None;
            }
            let subject = value
                .get("subject")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.chars().take(MAX_SUBJECT_CHARS).collect());
            Some((subject, content))
        })
        .take(MAX_ITEMS)
        .collect()
}

fn parse_card_items(values: &[Value]) -> Vec<ParsedCard> {
    values
        .iter()
        .filter_map(|value| {
            let person_id: String = value
                .get("personId")
                .or_else(|| value.get("person_id"))
                .and_then(|v| {
                    v.as_str()
                        .map(str::trim)
                        .map(str::to_string)
                        .or_else(|| v.as_i64().map(|n| n.to_string()))
                })
                .filter(|s| !s.is_empty())?
                .chars()
                .take(MAX_PERSON_ID_CHARS)
                .collect();
            let summary = value
                .get("summary")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("")
                .to_string();
            let evidence = value
                .get("evidence")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|ev| {
                    let seq = ev.get("seq").and_then(Value::as_i64)?;
                    let quote = ev.get("quote").and_then(Value::as_str)?.trim().to_string();
                    (!quote.is_empty()).then_some((seq, quote))
                })
                .collect();
            let notes = value
                .get("notes")
                .and_then(Value::as_array)
                .map(|arr| parse_memory_items(arr))
                .unwrap_or_default();
            Some(ParsedCard {
                person_id,
                summary,
                evidence,
                notes,
            })
        })
        .take(MAX_ITEMS)
        .collect()
}

fn parse_event_items(values: &[Value]) -> Vec<ParsedEvent> {
    values
        .iter()
        .filter_map(|value| {
            let summary: String = value
                .get("summary")?
                .as_str()?
                .trim()
                .chars()
                .take(MAX_CONTENT_CHARS)
                .collect();
            if summary.is_empty() {
                return None;
            }
            let occurred_at: String = value
                .get("occurredAt")
                .or_else(|| value.get("occurred_at"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("")
                .chars()
                .take(MAX_PERSON_ID_CHARS)
                .collect();
            let mut participants: Vec<String> = Vec::new();
            if let Some(arr) = value.get("participants").and_then(Value::as_array) {
                for item in arr {
                    let s = item
                        .as_str()
                        .map(str::trim)
                        .map(str::to_string)
                        .or_else(|| item.as_i64().map(|n| n.to_string()))
                        .unwrap_or_default();
                    let s: String = s.chars().take(MAX_PERSON_ID_CHARS).collect();
                    if !s.is_empty() && !participants.contains(&s) {
                        participants.push(s);
                        if participants.len() >= 20 {
                            break;
                        }
                    }
                }
            }
            let mut source_seqs: Vec<i64> = value
                .get("sourceSeqs")
                .or_else(|| value.get("source_seqs"))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_i64)
                .filter(|seq| *seq > 0)
                .collect();
            if let Some(seq) = value.get("seq").and_then(Value::as_i64).filter(|s| *s > 0) {
                if !source_seqs.contains(&seq) {
                    source_seqs.push(seq);
                }
            }
            let quote = value
                .get("quote")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            Some(ParsedEvent {
                occurred_at,
                participants,
                summary,
                source_seqs,
                quote,
            })
        })
        .take(MAX_ITEMS)
        .collect()
}

/// The model's items; its `source`, `kind` or any other field is ignored.
fn parse_output(answer: &str) -> Result<ParsedOutput, DigestError> {
    let text = answer.trim();
    if text.is_empty() { return Err(DigestError::Output("empty")); }
    if crate::model_failure::Failure::is_refusal(text) || crate::backend::plain_output_failure(text).is_some()
        || text.to_ascii_lowercase().starts_with("model/backend ") {
        return Err(DigestError::Output("refusal-or-error"));
    }
    if let (Some(obj_start), Some(obj_end)) = (text.find('{'), text.rfind('}')) {
        let arr_start = text.find('[').unwrap_or(usize::MAX);
        if obj_start < arr_start && obj_end > obj_start {
            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&text[obj_start..=obj_end]) {
                let memories = map
                    .get("memories")
                    .and_then(Value::as_array)
                    .map(|arr| parse_memory_items(arr))
                    .unwrap_or_default();
                let cards = map
                    .get("cards")
                    .and_then(Value::as_array)
                    .map(|arr| parse_card_items(arr))
                    .unwrap_or_default();
                let events = map
                    .get("events")
                    .and_then(Value::as_array)
                    .map(|arr| parse_event_items(arr))
                    .unwrap_or_default();
                return Ok(ParsedOutput { memories, cards, events });
            }
        }
    }
    let (Some(start), Some(end)) = (text.find('['), text.rfind(']')) else { return Err(DigestError::Output("unparseable")) };
    if end < start { return Err(DigestError::Output("unparseable")); }
    let Ok(Value::Array(values)) = serde_json::from_str::<Value>(&text[start..=end]) else { return Err(DigestError::Output("unparseable")) };
    Ok(ParsedOutput {
        memories: parse_memory_items(&values),
        cards: Vec::new(),
        events: Vec::new(),
    })
}
