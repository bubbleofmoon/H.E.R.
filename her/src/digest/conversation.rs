//! One digest run over one conversation's new evidence.
use super::evidence;
use super::hygiene::{
    self, conv_scope_kind, ParsedCard, ParsedCardEvidence, ParsedCardNote, ParsedEvent,
    ParsedMemory,
};
use crate::conversation_state::ConversationState;
use crate::harness::one_shot::OneShot;
use crate::memory::{
    ActiveMemoryRecord, CardEvidenceInput, DigestCardWrite, DigestCursor, DigestMemorySupersession,
    EventSourceLink, MemoryStore, NewDatedEvent, NewMemory, VisibleCard,
};
use crate::runtime::RuntimeContext;
use serde_json::Value;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};

/// The one digest prompt (system message); the conversation evidence follows as the user message.
pub(crate) const PROMPT: &str = "你在整理自己对这个会话里的人和事的记忆。下面是这个会话自上次整理以来的新消息（#序号 发言人：内容；“我”是你自己说过的话），后面可能附有当前人物印象参考。用你自己的判断，挑出以后和他们相处还会用得上的东西：这个人是谁、他在意什么、约定和承诺、发生过的事。你写下的都是你的推断，不是原话，也不能覆盖或修改管理员事实。输出 JSON：如果只需记录一般记忆，输出数组 [{\"subject\":\"人名或话题名\",\"content\":\"一句话，200 字以内\",\"seq\":消息序号,\"quote\":\"引用的消息原话片段\",\"scope\":\"可选适用范围或[iff 条件]\",\"supersedes\":\"可选被替代的旧推断\"}]（最多 8 项，没有就输出 []）；如果要更新人物印象卡或记录带日期的重要共同经历事件，输出对象 {\"memories\":[...],\"cards\":[{\"personId\":\"对方ID或称呼\",\"summary\":\"简短分条总结\",\"evidence\":[{\"seq\":消息序号,\"quote\":\"引用的消息原话片段\"}],\"supersedes\":[\"可选被替代的旧推断行\"],\"notes\":[{\"subject\":\"细节主题\",\"content\":\"补充细节\",\"seq\":消息序号,\"quote\":\"引用的消息原话片段\"}]}],\"events\":[{\"occurredAt\":\"YYYY-MM-DD\",\"participants\":[\"参与者\"],\"summary\":\"事件摘要\",\"sourceSeqs\":[消息序号],\"quote\":\"原话片段\"}]}。每条记忆、印象卡结论、补充细节和事件都必须引用真实消息序号与原话片段，不要编造，不要混入其他会话的内容；如新消息替代了旧推断，请填写 supersedes 并只保留更新后的结论，不要把相互矛盾的旧推断和新推断并列写出；没有值得记的就输出 []。不要输出其他内容。";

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
        let space = evidence::space(self.context).map_err(|_| DigestError::Evidence)?;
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
        let space = evidence::space(self.context).map_err(|_| DigestError::Evidence)?;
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
        let system_prompt = crate::playbook::active_digest_prompt(self.context);
        let answer = self.model.complete_with_usage(&system_prompt, &input).map_err(|error| DigestError::Model(error.0));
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
        let existing_memories = reader
            .active_memories_for_hygiene()
            .map_err(|_| DigestError::Storage)?;
        let verified_memories = hygiene::verify_memories(
            self.context,
            self.cfg,
            key,
            &batch.evidence_messages,
            &existing_memories,
            &parsed.memories,
        );
        let mut owned_notes: Vec<(Option<String>, String, Option<&'static str>)> = verified_memories
            .memories
            .into_iter()
            .map(|m| (m.subject, m.content, m.kind))
            .collect();
        let mut superseded_memories = verified_memories.superseded;
        let card_plans = self.build_card_plans(
            key,
            &batch.evidence_messages,
            &verified_cards,
            &parsed.cards,
            &existing_memories,
            &mut owned_notes,
            &mut superseded_memories,
        )?;
        let event_plans = self.build_event_plans(key, &batch.evidence_messages, &parsed.events, now);
        let conv_scope = conv_scope_kind(key);
        let memories: Vec<NewMemory<'_>> = owned_notes
            .iter()
            .map(|(subject, content, kind)| NewMemory {
                owner_type: "session",
                scope: Some(conv_scope),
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
        let outcome = match reader
            .write_digest_with_hygiene(
                space,
                cursor.through,
                batch.through,
                batch.replies,
                &memories,
                &card_writes,
                &event_writes,
                &superseded_memories,
            )
            .map_err(|_| DigestError::Storage)?
        {
            Some(written) => Outcome::Written { through: batch.through, memories: written.len() },
            None => return Ok(Outcome::Quiet),
        };
        // CRITICAL LOCK ORDER: memory.db write tx is committed and dropped before acquiring
        // locks/social-v2.lock to consolidate promoted memberImpressions.
        self.consolidate_member_impressions(key, &reader, &batch.evidence_messages)?;
        Ok(outcome)
    }
}

fn civil_day(cfg: &Value, now_ms: i64) -> String {
    crate::local_time::at(now_ms, &crate::local_time::configured_zone(cfg))
        .date()
        .to_string()
}

struct VerifiedCardState {
    card: VisibleCard,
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

struct EventWritePlan {
    occurred_at: String,
    participants: Vec<String>,
    summary: String,
    sources: Vec<EventSourceLink>,
}

struct ParsedOutput {
    memories: Vec<ParsedMemory>,
    cards: Vec<ParsedCard>,
    events: Vec<ParsedEvent>,
}

impl Digest<'_> {
    fn verify_existing_cards(&self, key: &str) -> Result<Vec<VerifiedCardState>, DigestError> {
        let visible = self
            .store
            .for_reader(key)
            .visible_cards()
            .map_err(|_| DigestError::Storage)?;
        let scoped: Vec<VisibleCard> = visible
            .into_iter()
            .filter(|vc| vc.card.scope == key)
            .collect();
        let mut out = Vec::with_capacity(scoped.len());
        for card in scoped {
            let mut owner_facts = Vec::new();
            let mut verified_inference = Vec::new();
            let mut unsupported_ids = Vec::new();
            let mut unsupported_quotes = Vec::new();
            for ev in &card.evidence {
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
            out.push(VerifiedCardState {
                card,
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
                .card
                .version
                .summary
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .filter(|l| !vc.unsupported_quotes.iter().any(|uq| l == uq || (!uq.trim().is_empty() && l.contains(uq.trim()))))
                .map(|l| crate::model_view::strip_from_model_text(l, &view))
                .collect();
            for fact in &vc.owner_facts {
                let q = crate::model_view::strip_from_model_text(fact.quote.trim(), &view);
                if !q.is_empty() && !kept_lines.iter().any(|l| l == &q) {
                    kept_lines.insert(0, q);
                }
            }
            if !kept_lines.is_empty() {
                lines.push(format!("- {}: {}", vc.card.card.person_id, kept_lines.join(" / ")));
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
        existing_memories: &[ActiveMemoryRecord],
        notes_out: &mut Vec<(Option<String>, String, Option<&'static str>)>,
        superseded_out: &mut Vec<DigestMemorySupersession>,
    ) -> Result<Vec<CardWritePlan>, DigestError> {
        let conv_scope = conv_scope_kind(key);
        let is_owner_private = crate::config::owner_id(self.cfg)
            .is_some_and(|id| id.matches_conversation(key));
        let manual_private = is_owner_private
            && crate::settings::CARDS_PRIVATE_APPROVAL.read(self.cfg) == "manual";
        let max_card_tokens = crate::settings::CARDS_MAX_TOKENS.integer(self.cfg).max(1) as usize;

        let mut plans = Vec::new();
        let mut touched_people = HashSet::new();

        for card in parsed_cards {
            if !hygiene::validate_scope_marker(key, conv_scope, card.scope.as_deref(), None) {
                continue;
            }
            let person_id = batch_messages
                .iter()
                .find(|m| m.speaker == card.person_id || m.person_id == card.person_id)
                .map(|m| m.person_id.clone())
                .unwrap_or_else(|| card.person_id.clone());
            if touched_people.contains(&person_id) {
                continue;
            }
            let existing = verified_cards.iter().find(|vc| vc.card.card.person_id == person_id);
            let existing_owner_facts = existing.map(|vc| vc.owner_facts.as_slice()).unwrap_or(&[]);
            let existing_verified_inf = existing
                .map(|vc| vc.verified_inference.as_slice())
                .unwrap_or(&[]);

            let verified_ev = hygiene::verify_card_evidence(
                self.context,
                self.cfg,
                key,
                conv_scope,
                batch_messages,
                existing_owner_facts,
                existing_verified_inf,
                &card.evidence,
            );

            // Criterion 1: do not let carried owner_facts disguise an ungrounded card update.
            if verified_ev.new_inference_count == 0 {
                continue;
            }
            touched_people.insert(person_id.clone());

            let owner_fact_lines: Vec<String> = existing_owner_facts
                .iter()
                .map(|f| f.quote.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            let unsupported_quotes: Vec<String> = existing
                .map(|vc| vc.unsupported_quotes.clone())
                .unwrap_or_default();

            let inference_lines = hygiene::filter_card_inference_lines(
                key,
                conv_scope,
                card.scope.as_deref(),
                &card.summary,
                &owner_fact_lines,
                &unsupported_quotes,
                &card.supersedes,
            );

            let (summary, overflow_lines) = cap_card_summary(&owner_fact_lines, &inference_lines, max_card_tokens);
            for line in overflow_lines {
                if !hygiene::conflicts_with_fact_or_owner_fact(
                    existing_memories,
                    &owner_fact_lines,
                    &line,
                    &card.supersedes,
                ) {
                    push_note_with_hygiene(
                        notes_out,
                        superseded_out,
                        existing_memories,
                        Some(person_id.clone()),
                        line,
                        Some("impression"),
                        &card.supersedes,
                    );
                }
            }
            for note in &card.notes {
                if let Some((verified_note, note_supersedes)) = hygiene::verify_card_note(
                    self.context,
                    self.cfg,
                    key,
                    conv_scope,
                    batch_messages,
                    existing_memories,
                    &owner_fact_lines,
                    note,
                ) {
                    push_note_with_hygiene(
                        notes_out,
                        superseded_out,
                        existing_memories,
                        verified_note.subject.or_else(|| Some(person_id.clone())),
                        verified_note.content,
                        verified_note.kind,
                        &note_supersedes,
                    );
                }
            }

            let unsupported_ids = existing.map(|vc| vc.unsupported_ids.as_slice()).unwrap_or(&[]);
            let superseded_ids = hygiene::collect_superseded_card_evidence_ids(
                unsupported_ids,
                existing_verified_inf,
                &inference_lines,
                &verified_ev.evidence,
                &card.supersedes,
                manual_private,
            );
            let provenance = if verified_ev.evidence.iter().all(|e| e.owner_fact) {
                "owner_fact"
            } else {
                "inference"
            };
            plans.push(CardWritePlan {
                person_id,
                summary,
                provenance: provenance.to_string(),
                pending: manual_private,
                evidence: verified_ev.evidence,
                superseded_ids,
                clear_active: false,
            });
        }

        // Also supersede unsupported inference lines on untouched existing cards in this scope.
        for vc in verified_cards {
            if vc.unsupported_ids.is_empty() || touched_people.contains(&vc.card.card.person_id) {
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
                    person_id: vc.card.card.person_id.clone(),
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
                    .card
                    .version
                    .summary
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .filter(|l| !vc.unsupported_quotes.iter().any(|uq| !uq.trim().is_empty() && l.contains(uq.trim())))
                    .filter(|l| !owner_fact_lines.iter().any(|f| f == l))
                    .map(str::to_string)
                    .collect();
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
                    person_id: vc.card.card.person_id.clone(),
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
            let Some((sources, matched_times, matched_people, summary)) =
                hygiene::verify_event_sources(self.context, self.cfg, key, batch_messages, ev)
            else {
                continue;
            };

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
                summary,
                sources,
            });
        }
        plans
    }

    /// Fold/prune short-term `memberImpressions` in `social-v2.json` for members that now have an
    /// active versioned `impression_card` in `memory.db`, preserving `activeTopics` and
    /// `pendingThoughts` intact. Must only run after `memory.db` write tx has committed & dropped.
    fn consolidate_member_impressions(
        &self,
        key: &str,
        reader: &her_memory::Reader<'_>,
        batch_messages: &[evidence::EvidenceMessage],
    ) -> Result<(), DigestError> {
        let visible = reader.visible_cards().map_err(|_| DigestError::Storage)?;
        let promoted_ids: HashSet<String> = visible
            .into_iter()
            .filter(|vc| vc.card.scope == key && vc.version.status == "active")
            .map(|vc| vc.card.person_id)
            .collect();
        if promoted_ids.is_empty() {
            return Ok(());
        }
        let state = ConversationState::for_runtime(self.context);
        let Ok(Some(preview)) = state.read(key) else {
            return Ok(());
        };
        if preview.impressions().is_empty() {
            return Ok(());
        }
        let mut batch_aliases: HashSet<String> = HashSet::new();
        for m in batch_messages {
            if promoted_ids.contains(&m.person_id) {
                batch_aliases.insert(m.speaker.clone());
            }
        }
        let _ = state
            .update_existing(key, |conv| {
                if conv.impressions().is_empty() {
                    return Ok(());
                }
                let mut aliases = batch_aliases.clone();
                if let Some(recent) = conv.field("recentMessages").and_then(Value::as_array) {
                    for msg in recent {
                        let uid = msg
                            .get("userId")
                            .and_then(|v| {
                                v.as_str()
                                    .map(str::trim)
                                    .map(str::to_string)
                                    .or_else(|| v.as_i64().map(|n| n.to_string()))
                            })
                            .unwrap_or_default();
                        if !uid.is_empty() && promoted_ids.contains(&uid) {
                            if let Some(sender) = msg
                                .get("sender")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                aliases.insert(sender.to_string());
                            }
                        }
                    }
                }
                for msg in conv.unread() {
                    if let Some(uid) = msg.user_id_scalar() {
                        if promoted_ids.contains(&uid) {
                            if let Some(sender) = msg.sender().map(str::trim).filter(|s| !s.is_empty()) {
                                aliases.insert(sender.to_string());
                            }
                        }
                    }
                }
                let to_remove: Vec<String> = conv
                    .impressions()
                    .keys()
                    .filter(|k| promoted_ids.contains(*k) || aliases.contains(*k))
                    .cloned()
                    .collect();
                if !to_remove.is_empty() {
                    let impressions = conv.impressions_mut();
                    for k in to_remove {
                        impressions.shift_remove(&k);
                    }
                }
                Ok(())
            })
            .map_err(|_| DigestError::Storage)?;
        Ok(())
    }
}

fn push_note_with_hygiene(
    notes_out: &mut Vec<(Option<String>, String, Option<&'static str>)>,
    superseded_out: &mut Vec<DigestMemorySupersession>,
    existing_memories: &[ActiveMemoryRecord],
    subject: Option<String>,
    content: String,
    kind: Option<&'static str>,
    supersedes: &[String],
) {
    // Drop earlier in-batch inferences superseded or contradicted by this note, remapping any
    // replacement indices in `superseded_out`.
    let mut idx = 0usize;
    while idx < notes_out.len() {
        let prev_content = &notes_out[idx].1;
        let explicit = supersedes
            .iter()
            .any(|t| hygiene::matches_supersedes_target(prev_content, t));
        if explicit || hygiene::lines_contradict_or_supersede(prev_content, &content) {
            notes_out.remove(idx);
            let new_target_idx = notes_out.len();
            for sup in superseded_out.iter_mut() {
                if let Some(rep) = sup.replacement_memory_index {
                    if rep == idx {
                        sup.replacement_memory_index = Some(new_target_idx);
                    } else if rep > idx {
                        sup.replacement_memory_index = Some(rep - 1);
                    }
                }
            }
        } else {
            idx += 1;
        }
    }

    let note_idx = notes_out.len();
    notes_out.push((subject, content.clone(), kind));

    for old in existing_memories.iter().filter(|m| !m.is_fact) {
        let explicit = supersedes.iter().any(|t| {
            t.trim().parse::<i64>().ok() == Some(old.id)
                || hygiene::matches_supersedes_target(&old.content, t)
        });
        let implicit = hygiene::lines_contradict_or_supersede(&old.content, &content);
        if (explicit || implicit) && !superseded_out.iter().any(|s| s.old_memory_id == old.id) {
            superseded_out.push(DigestMemorySupersession {
                old_memory_id: old.id,
                replacement_memory_index: Some(note_idx),
            });
        }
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

fn parse_string_list(value: Option<&Value>) -> Vec<String> {
    let Some(value) = value else {
        return Vec::new();
    };
    match value {
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Vec::new()
            } else {
                vec![trimmed.to_string()]
            }
        }
        Value::Number(n) => vec![n.to_string()],
        Value::Array(items) => items
            .iter()
            .filter_map(|item| {
                item.as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| item.as_i64().map(|n| n.to_string()))
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn parse_seq_list(value: &Value) -> Vec<i64> {
    let mut seqs: Vec<i64> = value
        .get("sourceSeqs")
        .or_else(|| value.get("source_seqs"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_i64)
        .filter(|seq| *seq > 0)
        .collect();
    for field in ["seq", "sourceSeq", "source_seq"] {
        if let Some(seq) = value.get(field).and_then(Value::as_i64).filter(|s| *s > 0) {
            if !seqs.contains(&seq) {
                seqs.push(seq);
            }
        }
    }
    if let Some(arr) = value.get("evidence").and_then(Value::as_array) {
        for ev in arr {
            if let Some(seq) = ev.get("seq").and_then(Value::as_i64).filter(|s| *s > 0) {
                if !seqs.contains(&seq) {
                    seqs.push(seq);
                }
            }
        }
    }
    seqs
}

fn parse_optional_str(value: &Value, keys: &[&str]) -> Option<String> {
    for k in keys {
        if let Some(s) = value
            .get(*k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(s.to_string());
        }
    }
    None
}

fn parse_memory_items(values: &[Value]) -> Vec<ParsedMemory> {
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
            let source_seqs = parse_seq_list(value);
            let quote = parse_optional_str(value, &["quote"]).or_else(|| {
                value
                    .get("evidence")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(|ev| parse_optional_str(ev, &["quote"]))
            });
            let scope = parse_optional_str(value, &["scope", "conversation"]);
            let supersedes = parse_string_list(value.get("supersedes").or_else(|| value.get("replaces")));
            Some(ParsedMemory {
                subject,
                content,
                source_seqs,
                quote,
                scope,
                supersedes,
            })
        })
        .take(MAX_ITEMS)
        .collect()
}

fn parse_card_notes(values: &[Value]) -> Vec<ParsedCardNote> {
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
            let quote = parse_optional_str(value, &["quote"]).or_else(|| {
                value
                    .get("evidence")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(|ev| parse_optional_str(ev, &["quote"]))
            });
            let supersedes =
                parse_string_list(value.get("supersedes").or_else(|| value.get("replaces")));
            Some(ParsedCardNote {
                subject,
                content,
                source_seqs: parse_seq_list(value),
                quote,
                scope: parse_optional_str(value, &["scope", "conversation"]),
                supersedes,
            })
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
                    (!quote.is_empty()).then(|| ParsedCardEvidence {
                        seq,
                        quote,
                        scope: parse_optional_str(ev, &["scope"]),
                        conversation: parse_optional_str(ev, &["conversation"]),
                    })
                })
                .collect();
            let notes = value
                .get("notes")
                .and_then(Value::as_array)
                .map(|arr| parse_card_notes(arr))
                .unwrap_or_default();
            let supersedes = parse_string_list(value.get("supersedes").or_else(|| value.get("replaces")));
            let scope = parse_optional_str(value, &["scope", "conversation"]);
            Some(ParsedCard {
                person_id,
                summary,
                evidence,
                notes,
                supersedes,
                scope,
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
            let source_seqs = parse_seq_list(value);
            let quote = parse_optional_str(value, &["quote"]);
            let scope = parse_optional_str(value, &["scope", "conversation"]);
            Some(ParsedEvent {
                occurred_at,
                participants,
                summary,
                source_seqs,
                quote,
                scope,
            })
        })
        .take(MAX_ITEMS)
        .collect()
}

/// The model's items; its `source`, `kind` or any other field is ignored.
fn parse_output(answer: &str) -> Result<ParsedOutput, DigestError> {
    let text = answer.trim();
    if text.is_empty() { return Err(DigestError::Output("empty")); }
    if crate::model_failure::Failure::is_refusal(text) || crate::model_failure::plain_output_failure(text).is_some()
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
