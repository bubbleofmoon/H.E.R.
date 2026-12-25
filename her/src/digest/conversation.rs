//! One digest run over one conversation's new evidence.
use super::evidence;
use super::hygiene::{
    self, conv_scope_kind, ParsedCard, ParsedCardEvidence, ParsedCardNote, ParsedEvent,
    ParsedMemory,
};
use crate::conversation_state::{Gate, PolicyRead};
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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DigestError {
    Evidence,
    Model(&'static str),
    Output(&'static str),
    Storage,
    PolicyRead,
    Cancelled,
    CancelledAt(&'static str),
}

impl DigestError {
    pub(crate) fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled | Self::CancelledAt(_))
    }
    pub(crate) fn step(&self) -> &'static str {
        match self {
            Self::Evidence => "evidence",
            Self::Model(_) => "model",
            Self::Output(_) => "digest-result",
            Self::Storage => "memory-write",
            Self::PolicyRead => "policy",
            Self::Cancelled | Self::CancelledAt(_) => "cancel",
        }
    }
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Self::Evidence | Self::Storage => "storage",
            Self::Model(kind) | Self::Output(kind) => kind,
            Self::PolicyRead => "policy-read",
            Self::Cancelled => "cancelled",
            Self::CancelledAt(reason) => reason,
        }
    }
}

pub(crate) struct Limits {
    pub min_messages: usize,
    pub min_interval_ms: i64,
}

/// What holds a digest. It is checked right before the model call and right before every write.
pub(crate) trait Hold {
    fn held(&self) -> bool;
    /// No external reads inside a memory transaction.
    fn cancelled(&self) -> bool {
        self.held()
    }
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
    #[cfg(test)]
    fixture_store: Option<&'a MemoryStore>,
}

impl<'a> Digest<'a> {
    pub(super) fn runtime(
        context: &'a RuntimeContext,
        cfg: &'a Value,
        model: &'a dyn OneShot,
    ) -> Self {
        Self {
            context,
            cfg,
            model,
            #[cfg(test)]
            fixture_store: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn new(
        context: &'a RuntimeContext,
        cfg: &'a Value,
        model: &'a dyn OneShot,
        store: &'a MemoryStore,
    ) -> Self {
        Self { fixture_store: Some(store), ..Self::runtime(context, cfg, model) }
    }

    // Keep the restore gate only across local memory database work.
    fn with_store<T>(
        &self,
        use_store: impl FnOnce(&MemoryStore) -> Result<T, DigestError>,
    ) -> Result<T, DigestError> {
        #[cfg(test)]
        if let Some(store) = self.fixture_store {
            return use_store(store);
        }
        let store = crate::memory::open_store(self.context, self.cfg).map_err(|_| DigestError::Storage)?;
        use_store(&store)
    }

    fn with_store_incarnation<T>(
        &self,
        expected: &str,
        use_store: impl FnOnce(&MemoryStore) -> Result<T, DigestError>,
    ) -> Result<T, DigestError> {
        self.with_store(|store| {
            if store.incarnation().map_err(|_| DigestError::Storage)? != expected {
                return Err(DigestError::Cancelled);
            }
            use_store(store)
        })
    }

    /// Conversations in digest order: never digested first, then the longest since its last digest; ties by key.
    pub(crate) fn conversations(&self) -> Result<Vec<String>, DigestError> {
        let keys = evidence::conversations(self.context).map_err(|_| DigestError::Evidence)?;
        let space = evidence::space(self.context).map_err(|_| DigestError::Evidence)?;
        self.with_store(|store| {
            let mut ordered = Vec::with_capacity(keys.len());
            for key in keys {
                let cursor = store.for_reader(&key).digest_cursor(space)
                    .map_err(|_| DigestError::Storage)?;
                ordered.push((cursor.map_or(0, |c| c.digested_at), key));
            }
            ordered.sort();
            Ok(ordered.into_iter().map(|(_, key)| key).collect())
        })
    }

    /// Digest `key`'s evidence after its cursor. `hold` is checked right before the model call and right
    /// before every write; a held run returns `Cancelled` and writes nothing more. A failed model call or
    /// answer writes no memory, keeps the cursor and records the failure time (backoff `min_interval_ms`).
    pub(crate) fn run_conversation(&self, key: &str, limits: &Limits, hold: &dyn Hold) -> Result<Outcome, DigestError> {
        if hold.held() { return Err(DigestError::Cancelled); }
        let mode = crate::social_state::mode_stamp_now(self.context).map_err(|_| DigestError::Evidence)?;
        if !super::scope_admitted(self.context, self.cfg, mode.mode, key)
            .map_err(|_| DigestError::Evidence)?
        {
            return Ok(Outcome::Quiet);
        }
        let view = crate::model_view::with_blacklist_checked(self.context, self.cfg)
            .map_err(|_| DigestError::Evidence)?;
        let generation = crate::social_state::token(self.context, key).map_err(|_| DigestError::Evidence)?;
        let space = if mode.mode == crate::config::Mode::Mimic { "msg" } else { "inbound" };
        let system_prompt = crate::playbook::active_digest_prompt(self.context);
        let permission = crate::settings::temporary(self.context, self.cfg, key)
            .map_err(|_| DigestError::Evidence)?;
        let eligible = |cfg: &Value| {
            !hold.held()
                && crate::settings::AUTO_FLUSH_ENABLED.switch(cfg)
                && crate::settings::LEARNING_MODE.read(cfg) != "disabled"
                && crate::settings::temporary(self.context, cfg, key)
                    .is_ok_and(|current| !current.0 && current == permission)
                && crate::social_state::mode_stamp_now(self.context).is_ok_and(|current| current == mode)
                && super::scope_admitted(self.context, cfg, mode.mode, key).unwrap_or(false)
                && crate::social_state::token(self.context, key).is_ok_and(|current| current == generation)
                && crate::playbook::active_digest_prompt(self.context) == system_prompt
                && crate::model_view::with_blacklist_checked(self.context, cfg)
                    .is_ok_and(|current| current == view)
        };
        let preflight = || {
            let (policy, cfg) = PolicyRead::begin(
                self.context,
                std::time::Instant::now() + std::time::Duration::from_millis(50),
                || self.context.load_config().map_err(|error| (503, error.to_owned())),
            ).map_err(|_| DigestError::Cancelled)?;
            eligible(&cfg).then_some(policy).ok_or(DigestError::Cancelled)
        };
        let approve = |policy: PolicyRead| -> Option<Gate> {
            let gate = policy.try_finish(self.context).ok()??;
            (!hold.cancelled()).then_some(gate)
        };
        let (incarnation, mut cursor) = self.with_store(|store| {
            let incarnation = store.incarnation().map_err(|_| DigestError::Storage)?;
            let cursor: DigestCursor = store.for_reader(key).digest_cursor(space)
                .map_err(|_| DigestError::Storage)?.unwrap_or_default();
            Ok((incarnation, cursor))
        })?;
        let now = crate::social_state::now_ms();
        let last = cursor.digested_at.max(cursor.failed_at);
        if limits.min_interval_ms > 0 && last > 0 && now - last < limits.min_interval_ms {
            return Ok(Outcome::Quiet);
        }
        let max_chars = max_input_chars(self.cfg);
        let mut skips = 0;
        let batch = loop {
            let Some(batch) = evidence::read(self.context, &view, key, space, cursor, max_chars, limits.min_messages.max(1))
                .map_err(|_| DigestError::Evidence)? else { return Ok(Outcome::Quiet) };
            if batch.messages > 0 { break batch; }
            // Rows that render no message (commands, HER's frames, blanked raw text): move past them without the model.
            if batch.through == cursor.through || skips == MAX_SKIPS {
                return Ok(Outcome::Quiet);
            }
            let policy = preflight()?;
            // HER's replies wait for a batch that reaches the model; the rows move, and the replies keep the position this read started from.
            let kept = batch.from;
            let advanced = self.with_store_incarnation(&incarnation, |store| {
                let _no_wait = NoWait::new(store)?;
                let _approval = approve(policy).ok_or(DigestError::Cancelled)?;
                store.for_reader(key).write_digest(space, cursor.through, batch.through, kept, &[])
                    .map_err(|_| DigestError::Storage)
            })?;
            if advanced.is_none() {
                return Ok(Outcome::Quiet);
            }
            cursor.through = batch.through;
            (cursor.replies_ms, cursor.replies_seq) = kept;
            skips += 1;
        };
        if batch.pending < limits.min_messages.max(1) { return Ok(Outcome::Quiet); }
        let day = civil_day(self.cfg, now);
        let token_cap = crate::settings::DIGEST_DAILY_TOKEN_CAP.integer(self.cfg);
        let visible = self.with_store_incarnation(&incarnation, |store| {
            if store.digest_token_usage(&day).map_err(|_| DigestError::Storage)? >= token_cap {
                return Ok(None);
            }
            store.for_reader(key).visible_cards().map(Some).map_err(|_| DigestError::Storage)
        })?;
        let Some(visible) = visible else {
            return Ok(Outcome::TokenCapReached);
        };
        let verified_cards = Self::check_cards(self.context, self.cfg, key, visible, false)?;
        let input = self.append_card_context(&batch.input, &verified_cards, max_chars, &view);
        if crate::model_view::strip_from_model_text(&input, &view) != input {
            return Err(DigestError::Evidence);
        }
        let held = || !self.context.load_config().is_ok_and(|cfg| eligible(&cfg));
        if held() { return Err(DigestError::Cancelled); }
        let answer = self.model.complete_guarded(
            &system_prompt,
            &input,
            crate::harness::one_shot::digest_timeout(self.cfg),
            &held,
        ).map_err(|error| {
            if error.0 == "cancelled" { DigestError::Cancelled } else { DigestError::Model(error.0) }
        });
        let (parsed, spent) = match answer {
            Ok((text, spent)) => (parse_output(&text), spent),
            Err(DigestError::Cancelled) => return Err(DigestError::Cancelled),
            Err(error) => (Err(error), 0),
        };
        // The provider can finish between authority samples. Start a new marker
        // before the final reads and require it through the memory write.
        let policy = preflight().and_then(|policy| {
            if parsed.is_ok() {
                // Reprove the consumed originals in their own stream. Later
                // appends do not invalidate the accepted prefix.
                let current = evidence::read(self.context, &view, key, space, cursor, max_chars, 1)
                    .map_err(|_| DigestError::Evidence)?;
                let intact = current.is_some_and(|current| {
                    current.through >= batch.through
                        && current.evidence_messages.iter().take_while(|message| message.seq <= batch.through)
                            .eq(&batch.evidence_messages)
                });
                if !intact {
                    return Err(DigestError::Output("source-unavailable"));
                }
            }
            Ok(policy)
        });
        self.with_store_incarnation(&incarnation, |store| {
            if spent > 0 {
                store.add_digest_token_usage(&day, spent as i64)
                    .map_err(|_| DigestError::Storage)?;
            }
            let policy = policy?;
            let _no_wait = NoWait::new(store)?;
            let parsed = match parsed {
                Ok(parsed) => parsed,
                Err(error) => {
                    let _approval = approve(policy).ok_or(DigestError::Cancelled)?;
                    store.for_reader(key).digest_failed(space)
                        .map_err(|_| DigestError::Storage)?;
                    return Err(error);
                }
            };
            if !parsed.memories.is_empty()
                && parsed.cards.is_empty()
                && parsed.events.is_empty()
                && parsed.memories.iter().all(|m| {
                    !m.source_seqs
                        .iter()
                        .any(|seq| batch.evidence_messages.iter().any(|msg| msg.seq == *seq))
                })
            {
                return Err(DigestError::Output("missing-source"));
            }
            Commit {
                space,
                expected: cursor.through,
                through: batch.through,
                replies: batch.replies,
                messages: &batch.evidence_messages,
                source: format!("digest:{key}:{space}:{}-{}", batch.first, batch.through),
                coverage: None,
                cards: verified_cards,
                cfg: self.cfg,
            }
            .apply(store, key, parsed, || approve(policy).ok_or(DigestError::Cancelled))
        })
    }
}

// An open memory handle pins restore. After the policy check it must not
// wait for SQLite while holding the social gate. Restore the caller's timeout.
struct NoWait<'a>(&'a rusqlite::Connection, std::time::Duration);

impl<'a> NoWait<'a> {
    fn new(store: &'a MemoryStore) -> Result<Self, DigestError> {
        let db = store.conn();
        let millis: u32 = db.pragma_query_value(None, "busy_timeout", |row| row.get(0))
            .map_err(|_| DigestError::Storage)?;
        db.busy_timeout(std::time::Duration::ZERO).map_err(|_| DigestError::Storage)?;
        Ok(Self(db, std::time::Duration::from_millis(u64::from(millis))))
    }
}

impl Drop for NoWait<'_> {
    fn drop(&mut self) {
        if self.0.busy_timeout(self.1).is_err() {
            crate::safe_eprintln!("[digest] could not restore memory connection timeout");
        }
    }
}

impl Commit<'_> {
    pub(super) fn apply<G>(
        self,
        store: &MemoryStore,
        key: &str,
        parsed: ParsedOutput,
        authorize: impl FnOnce() -> Result<G, DigestError>,
    ) -> Result<Outcome, DigestError> {
        let reader = store.for_reader(key);
        let now = crate::social_state::now_ms();
        let messages = self.messages;
        let existing_memories = reader
            .active_memories_for_hygiene()
            .map_err(|_| DigestError::Storage)?;
        let verified_memories = hygiene::verify_memories(
            key,
            messages,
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
            messages,
            &self.cards,
            &parsed.cards,
            &existing_memories,
            &mut owned_notes,
            &mut superseded_memories,
        )?;
        let event_plans = self.build_event_plans(key, messages, &parsed.events, now);
        let conv_scope = conv_scope_kind(key);
        let Commit {
            space,
            expected,
            through,
            replies,
            source,
            coverage,
            ..
        } = self;
        let sources: Vec<String> = (0..owned_notes.len())
            .map(|index| {
                if coverage.is_some() {
                    format!("{source}:{index}")
                } else {
                    source.clone()
                }
            })
            .collect();
        let memories: Vec<NewMemory<'_>> = owned_notes
            .iter()
            .zip(&sources)
            .map(|((subject, content, kind), origin)| NewMemory {
                owner_type: "session",
                scope: Some(conv_scope),
                kind: kind.unwrap_or("inference"),
                subject: subject.as_deref(),
                content,
                tags: kind.map(|_| "card-detail"),
                source: origin,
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
        let _approval = authorize()?;
        let outcome = match reader
            .write_covered_digest(
                space,
                expected,
                through,
                replies,
                &memories,
                &card_writes,
                &event_writes,
                &superseded_memories,
                coverage.as_ref(),
            )
            .map_err(|_| DigestError::Storage)?
        {
            Some(written) => Outcome::Written {
                through,
                memories: written.len(),
            },
            None => return Ok(Outcome::Quiet),
        };
        Ok(outcome)
    }
}

pub(super) fn civil_day(cfg: &Value, now_ms: i64) -> String {
    crate::local_time::at(now_ms, &crate::local_time::configured_zone(cfg))
        .date()
        .to_string()
}

pub(super) struct VerifiedCardState {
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

pub(super) struct ParsedOutput {
    pub memories: Vec<ParsedMemory>,
    pub cards: Vec<ParsedCard>,
    pub events: Vec<ParsedEvent>,
}

pub(super) struct Commit<'a> {
    pub cfg: &'a Value,
    pub cards: Vec<VerifiedCardState>,
    pub space: &'a str,
    pub expected: i64,
    pub through: i64,
    pub replies: (i64, i64),
    pub messages: &'a [evidence::EvidenceMessage],
    pub source: String,
    pub coverage: Option<her_memory::DigestCoverage<'a>>,
}

impl Digest<'_> {
    /// New cards use the scoped Verbatim coordinate only. The visible snapshot
    /// has already been released by the worker before it opens an original.
    pub(super) fn check_cards(
        context: &RuntimeContext,
        cfg: &Value,
        key: &str,
        visible: Vec<VisibleCard>,
        canonical: bool,
    ) -> Result<Vec<VerifiedCardState>, DigestError> {
        let view = canonical.then(|| crate::model_view::with_blacklist(context, cfg));
        let originals = view
            .as_ref()
            .map(|view| crate::harness::store::verbatim::read::Reader::open(context, key, view))
            .transpose()
            .map_err(|_| DigestError::Evidence)?;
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
                let supported = match (ev.message_seq, &originals) {
                    (None, _) => false,
                    (Some(seq), Some(reader)) => {
                        let record = reader.sequence(seq).map_err(|_| DigestError::Evidence)?;
                        ev.conversation == key
                            && !ev.quote.trim().is_empty()
                            && matches!(record,crate::harness::store::verbatim::read::Detail::Found(message)
                                if message.text.contains(ev.quote.trim()))
                    }
                    (Some(seq),None) => match evidence::lookup_message_text(context,cfg,&ev.conversation,seq) {
                        Ok(evidence::MessageLookup::Found(text)) => {
                            let q = ev.quote.trim();
                            !q.is_empty() && text.contains(q)
                        }
                        Ok(evidence::MessageLookup::Missing) => false,
                        Ok(evidence::MessageLookup::Unknown) => true,
                        Err(_) => return Err(DigestError::Evidence),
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
        verified_cards: &[VerifiedCardState],
        max_chars: usize,
        view: &Value,
    ) -> String {
        if verified_cards.is_empty() {
            return base_input.to_string();
        }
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
                .map(|l| crate::model_view::strip_from_model_text(l, view))
                .collect();
            for fact in &vc.owner_facts {
                let q = crate::model_view::strip_from_model_text(fact.quote.trim(), view);
                if !q.is_empty() && !kept_lines.iter().any(|l| l == &q) {
                    kept_lines.insert(0, q);
                }
            }
            if !kept_lines.is_empty() {
                let person = crate::model_view::strip_from_model_text(&vc.card.card.person_id, view);
                lines.push(format!("- {person}: {}", kept_lines.join(" / ")));
            }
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
        if crate::model_view::strip_from_model_text(&out, view) != out {
            return base_input.to_owned();
        }
        let first = out.len();
        for line in lines {
            let next_len = out.chars().count() + 1 + line.chars().count();
            if next_len > max_chars {
                break;
            }
            let at = out.len();
            out.push('\n');
            out.push_str(&line);
            if crate::model_view::strip_from_model_text(&out, view) != out {
                out.truncate(at);
            }
        }
        if out.len() == first {
            out.truncate(base_input.len());
        }
        out
    }

}

impl Commit<'_> {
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
                key,
                conv_scope,
                batch_messages,
                existing_owner_facts,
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
                hygiene::verify_event_sources(key, batch_messages, ev)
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
    let bad = || DigestError::Output("unparseable");
    let value: Value = serde_json::from_str(text).map_err(|_| bad())?;
    let (notes, cards, events) = match &value {
        Value::Array(notes) => (notes.as_slice(), &[][..], &[][..]),
        Value::Object(fields) => {
            let notes = fields
                .get("memories")
                .and_then(Value::as_array)
                .ok_or_else(bad)?;
            let list = |name: &str| match fields.get(name) {
                None => Ok(&[][..]),
                Some(Value::Array(values)) => Ok(values.as_slice()),
                _ => Err(bad()),
            };
            (notes.as_slice(), list("cards")?, list("events")?)
        }
        _ => return Err(bad()),
    };
    let output = ParsedOutput {
        memories: parse_memory_items(notes),
        cards: parse_card_items(cards),
        events: parse_event_items(events),
    };
    if (!notes.is_empty() && output.memories.is_empty())
        || (!cards.is_empty() && output.cards.is_empty())
        || (!events.is_empty() && output.events.is_empty())
    {
        return Err(bad());
    }
    Ok(output)
}
