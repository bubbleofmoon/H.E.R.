//! Background extraction reads completed rounds. A reply can only consume a
//! verified candidate in its admission transaction. Its retry and deadline
//! budgets never pay for a summary.
use super::history::anchor;
use super::store::extraction::{Binding, Candidate};
use super::store::{verbatim::read::Anchor, History, Round};
use super::{
    budget, filter_model_messages_in_view, preview_tool_results, rotation, store, Limits,
    PromptSource, PROMPT_SOURCE_TYPE,
};
use crate::run_record::{Component, Outcome, Trigger};
use crate::runtime::RuntimeContext;
use genai::chat::{ChatMessage, ChatRole, ContentPart};
use serde_json::{json, Value};
use std::ops::Range;

/// The handover of an idle rotation keeps the newest whole rounds within this many estimated tokens.
pub(crate) const HANDOVER_TOKENS: u64 = 4_000;
/// The input limit includes the prior summary, labels and complete rounds.
pub(crate) const SUMMARY_INPUT_TOKENS: u64 = 24_000;
/// The longest summary kept, in characters.
pub(crate) const SUMMARY_MAX_CHARS: usize = 4_000;
/// The longest tool result a summary request quotes, in characters.
const TRANSCRIPT_TOOL_CHARS: usize = 2_000;

pub(crate) const SUMMARY_PROMPT: &str = "下面是一段较早的聊天记录，可能附有之前的摘要。请用第一人称写一份连续摘要，保留人物、承诺、原始消息编号、重要事实、时间和未完成的任务。保留最新更正，区分临时要求和长期偏好。不得编造。仅输出摘要正文，不超过八百字。";
/// The first line of a replayed summary (model-visible).
pub(crate) const SUMMARY_LABEL: &str = "【之前聊天的摘要】";
/// The heading of the earlier summary in a summary request (model-visible).
pub(crate) const PREVIOUS_LABEL: &str = "【之前的摘要】";
/// The heading of the chat in a summary request (model-visible).
pub(crate) const CHAT_LABEL: &str = "【要并入的聊天记录】";

/// The replayed form of a checkpoint's summary: a user message, so model-view filtering applies to it like any chat.
pub(crate) fn summary_message(summary: &str) -> ChatMessage {
    ChatMessage::user(format!("{SUMMARY_LABEL}\n{summary}"))
}

pub(super) const SUMMARY_RECEIPTS: &str = "her_summary_receipts";

/// The marker travels only on a prepared turn. It is consumed before budget
/// fitting, including a later retry on another route.
pub(super) fn refresh_summary_with_view(
    context: &RuntimeContext,
    key: &str,
    view: &Value,
    message: &mut ChatMessage,
) -> Result<(), String> {
    let Some(ContentPart::Custom(meta)) = message.content.iter().last() else {
        return Ok(());
    };
    if meta.typ() != Some(SUMMARY_RECEIPTS) {
        return Ok(());
    }
    let invalid = "invalid summary receipt";
    let anchors: Vec<Anchor> =
        serde_json::from_value(meta.data["anchors"].clone()).map_err(|_| invalid)?;
    let text = message
        .content
        .first_text()
        .and_then(|s| s.strip_prefix(SUMMARY_LABEL))
        .ok_or(invalid)?;
    let links = anchor::available_with_view(context, key, view, &anchors)?;
    *message = summary_message(&anchor::summary(
        text,
        &links,
        view,
        links.len() != anchors.len(),
    ));
    Ok(())
}

/// Why a checkpoint is written.
#[derive(Clone, Copy, PartialEq)]
enum Purpose {
    Rotation,
    Budget,
}

impl Purpose {
    fn name(self) -> &'static str {
        match self {
            Self::Rotation => "rotation",
            Self::Budget => "budget",
        }
    }
}

/// Per-round Material tracking state aligned with `assemble_with_replay` / `prepare`.
#[derive(Clone, Debug, Default)]
pub(super) struct ReplayRoundMaterial {
    pub confirmed: bool,
    pub tracked_material: bool,
    pub confirmed_recalled: Vec<i64>,
    pub confirmed_incarnation: Option<String>,
}

/// Admission has already checked the binding and installed any ready result.
pub(super) fn prepare(
    context: &RuntimeContext,
    key: &str,
    mut history: History,
    user: ChatMessage,
    instruction: String,
) -> Result<
    (
        Vec<ChatMessage>,
        Vec<Range<usize>>,
        Vec<Option<ReplayRoundMaterial>>,
        bool,
    ),
    String,
> {
    if let Some(previous) = &history.summary {
        let cfg = context.load_config()?;
        let links = anchor::available(context, key, &cfg, &history.anchors)?;
        history.summary = Some(anchor::summary(
            previous,
            &links,
            &cfg,
            links.len() != history.anchors.len(),
        ));
    }
    let adopted = history.adopted;
    if adopted {
        record(
            context,
            key,
            "history-checkpoint",
            Outcome::Ok,
            format!("adopted through {}", history.through),
        );
    }
    let clipped = adopted || history.gap;
    let (messages, rounds, replay) = assemble_with_replay(history, current(user, &instruction));
    Ok((messages, rounds, replay, clipped))
}

/// What the turn's first request holds besides its history: the system instruction (when the turn has one), then the
/// turn's user message.
fn current(user: ChatMessage, instruction: &str) -> Vec<ChatMessage> {
    let mut messages = Vec::new();
    if !instruction.is_empty() {
        messages.push(ChatMessage::system(instruction.to_string()));
    }
    messages.push(user);
    messages
}

/// The turn's messages, `current`'s system instruction first and its user message last with the history between,
/// the index ranges of the history rounds, and parallel replay Material state for mid-turn revalidation.
pub(super) fn assemble_with_replay(
    history: History,
    mut current: Vec<ChatMessage>,
) -> (
    Vec<ChatMessage>,
    Vec<Range<usize>>,
    Vec<Option<ReplayRoundMaterial>>,
) {
    let user = current.pop();
    let mut messages = current;
    let mut rounds = Vec::new();
    let mut replay_rounds = Vec::new();
    if let Some(summary) = &history.summary {
        rounds.push(messages.len()..messages.len() + 1);
        replay_rounds.push(None);
        let mut message = summary_message(summary);
        if !history.anchors.is_empty() {
            message.content.push(ContentPart::from_custom(
                json!({"type":SUMMARY_RECEIPTS,"anchors":history.anchors}),
                None,
            ));
        }
        messages.push(message);
    }
    for round in history.rounds {
        let start = messages.len();
        replay_rounds.push(Some(ReplayRoundMaterial {
            confirmed: round.confirmed,
            tracked_material: round.tracked_material,
            confirmed_recalled: round.confirmed_recalled,
            confirmed_incarnation: round.confirmed_incarnation,
        }));
        messages.extend(round.messages);
        rounds.push(start..messages.len());
    }
    messages.extend(user);
    (messages, rounds, replay_rounds)
}

/// The turn's messages, `current`'s system instruction first and its user message last with the history between, and
/// the index ranges of the history rounds: the summary alone, then each round.
#[cfg(test)]
pub(super) fn assemble(
    history: History,
    current: Vec<ChatMessage>,
) -> (Vec<ChatMessage>, Vec<Range<usize>>) {
    let (messages, rounds, _) = assemble_with_replay(history, current);
    (messages, rounds)
}

/// Where the rounds kept verbatim begin: the newest whole rounds whose estimate together is within `keep`.
fn kept_from(rounds: &[Round], keep: u64, limits: Limits) -> usize {
    let mut used = 0u64;
    let mut split = rounds.len();
    while split > 0 {
        let cost = budget::estimate(
            &preview_tool_results(rounds[split - 1].messages.clone(), limits.tool_result_chars),
            limits.image_input,
        );
        if used + cost > keep {
            break;
        }
        used += cost;
        split -= 1;
    }
    split
}

/// An unbroken prefix and its fresh source receipts. A previous summary can
/// inform continuity but never supplies a new Digest source.
pub(crate) struct Plan {
    session: String,
    pub last_turn: String,
    prior: i64,
    through: i64,
    purpose: Purpose,
    pub text: String,
    pub anchors: Vec<Anchor>,
    pub replies: Vec<i64>,
    pub scoped: bool,
    learning_revision: Option<i64>,
    links: Vec<Anchor>,
    revision: String,
}

impl Plan {
    pub fn capture(
        context: &RuntimeContext,
        cfg: &Value,
        key: &str,
        binding: &Binding,
        share: bool,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<Self>, String> {
        if !crate::settings::HARNESS_SUMMARIES.switch(cfg) {
            return Ok(None);
        }
        let Some(generation) = &binding.generation else {
            return Ok(None);
        };
        let Some(history) = store::Store::history_for_extraction(context, key, generation)? else {
            return Ok(None);
        };
        if history.rounds.is_empty() {
            if history.gap {
                record(
                    context,
                    key,
                    "summary-failed",
                    Outcome::Failed,
                    "oversized first round".into(),
                );
            }
            return Ok(None);
        }
        let limits = Limits::from_config(cfg);
        let route = super::ModelRoute::for_conversation(context, cfg, key)?;
        let active = &route.routes[route.start].spec.id;
        let Some((last_turn, idle_from)) = history.activity.as_ref() else {
            return Ok(None);
        };
        let due = store::last_call(context, key, generation)?
            .and_then(|last| rotation::due_at(cfg, &last, (*idle_from)?))
            .is_some_and(|due| crate::parity_clock::now_ms() >= due);
        let (purpose, keep) = if due {
            (Purpose::Rotation, HANDOVER_TOKENS)
        } else {
            (Purpose::Budget, budget::recent(cfg, active))
        };
        let estimate = |messages| {
            budget::estimate(
                &preview_tool_results(messages, limits.tool_result_chars),
                limits.image_input,
            )
        };
        let prefix_cost = estimate(history.messages());
        let threshold = budget::limit(cfg, active);
        // Only the first page can supply evidence. Later pages are measured
        // and dropped as soon as pressure and enough retained history are proven.
        let needed = if due {
            keep
        } else {
            keep.max((threshold + 1).saturating_sub(prefix_cost))
        };
        let mut later = 0;
        if history.gap {
            let mut after = history.rounds.last().map_or(0, |r| r.through);
            while later < needed && !cancelled() {
                let page = store::Store::later_rounds(context, &history.session, after)?;
                let Some(last) = page.rounds.last() else {
                    break;
                };
                after = last.through;
                later += estimate(page.rounds.into_iter().flat_map(|r| r.messages).collect());
                if !page.gap {
                    break;
                }
            }
        }
        if !due && prefix_cost + later <= threshold {
            return Ok(None);
        }
        let split = kept_from(&history.rounds, keep.saturating_sub(later), limits);
        if split == 0 {
            return Ok(None);
        }
        let view = super::MessageView::load(context)?;
        let prior_anchors = anchor::available_with_view(context, key, &view.cfg, &history.anchors)?;
        let previous = history.summary.as_ref().map(|text| {
            anchor::summary(
                text,
                &prior_anchors,
                &view.cfg,
                prior_anchors.len() != history.anchors.len(),
            )
        });
        let transcript = transcript(
            context,
            key,
            limits,
            &view,
            previous.as_deref(),
            &history.rounds[..split],
            share.then(|| crate::settings::DIGEST_MAX_INPUT_CHARS.integer(cfg) as usize),
        )?;
        let Some(last) = transcript.rounds.checked_sub(1) else {
            record(
                context,
                key,
                "summary-failed",
                Outcome::Failed,
                "unavailable or oversized first round".into(),
            );
            return Ok(None);
        };
        let mut links = prior_anchors;
        links.extend_from_slice(&transcript.anchors);
        links.sort_unstable_by_key(|a| a.seq);
        links.dedup();
        // The packet stores the prior and fresh anchor sets. Allow for JSON
        // escapes in a full summary and for the bounded identifiers and hashes
        // before paying for a result we cannot persist.
        let anchor_bytes = serde_json::to_vec(&(&links, &transcript.anchors))
            .map_err(|_| "checkpoint anchors unavailable")?
            .len();
        if anchor_bytes + 6 * SUMMARY_MAX_CHARS + 4096 > store::extraction::MAX_PACKET_BYTES {
            record(context, key, "summary-failed", Outcome::Failed, "checkpoint anchor capacity".into());
            return Ok(None);
        }
        let revision = store::extraction::revision(context, key, &links)?;
        let reader = store::verbatim::read::Reader::open(context, key, cfg)?;
        let replies: Vec<_> = history.rounds[..=last]
            .iter()
            .flat_map(|round| round.messages.iter().zip(&round.positions))
            .filter_map(|(message, position)| {
                (message.role == ChatRole::Assistant
                    && message.content.iter().any(|part| {
                        matches!(part, ContentPart::Text(text) if anchor::visible(text))
                    }))
                .then_some(*position)
            })
            .collect();
        let learning_revision = (|| -> Result<Option<i64>, String> {
            if binding.temporary {
                return Ok(None);
            }
            let Some(grant) = crate::social_state::learning_revision_within(
                context,
                cfg,
                key,
                std::time::Instant::now() + crate::conversation_state::SOCIAL_STATE_GATE_WAIT,
            )? else {
                return Ok(None);
            };
            // The shared transcript includes the inherited summary and the fresh replies.
            let prior_current = match &history.summary {
                Some(prior) => reader.checkpoint_learning_current(
                    &history.session,
                    history.through,
                    prior,
                    &binding.restore,
                    grant,
                )?,
                None => true,
            };
            if !prior_current {
                return Ok(None);
            }
            if reader.has_denied_replies(&replies, grant)? {
                return Ok(None);
            }
            for link in &links {
                if reader.excluded(link.seq)? {
                    return Ok(None);
                }
            }
            Ok(Some(grant))
        })()?;
        Ok(Some(Self {
            session: history.session,
            last_turn: last_turn.clone(),
            prior: history.through,
            through: history.rounds[last].through,
            purpose,
            text: transcript.text,
            anchors: transcript.anchors,
            links,
            revision,
            scoped: learning_revision.is_some(),
            learning_revision,
            replies,
        }))
    }

    pub fn candidate(
        &self,
        context: &RuntimeContext,
        cfg: &Value,
        binding: &Binding,
        id: &str,
        summary: &str,
    ) -> Result<Candidate, &'static str> {
        let summary = summary.trim();
        if summary.starts_with(['{', '['])
            || summary.starts_with('`')
            || summary.contains("EVENTS_JSON:")
            || summary.chars().count() > SUMMARY_MAX_CHARS
        {
            return Err("malformed-summary");
        }
        let credentials = store::verbatim::Credentials::load(context).map_err(|_| "credentials")?;
        if credentials.mask(summary) != summary {
            return Err("credentials");
        }
        let links = &self.links;
        let clean = anchor::citations(summary, links);
        let text = accept(&self.text, &clean)?;
        let displayed = anchor::summary(&text, links, cfg, false);
        let learning_basis = self.learning_revision.map(|revision| {
            json!({"replyEpoch":binding.restore,"revision":revision})
        });
        Ok(Candidate {
            session: self.session.clone(),
            prior: self.prior,
            revision: self.revision.clone(),
            binding: binding.clone(),
            expires: 0,
            checksum: String::new(),
            checkpoint: json!({"purpose":self.purpose.name(),"through":self.through,"summary":displayed,
                "anchors":links,"freshAnchors":self.anchors,"newSummary":self.scoped,
                "extractionId":id,"learningBasis":learning_basis}),
        })
    }
}

pub(crate) fn record(
    context: &RuntimeContext,
    key: &str,
    event: &str,
    outcome: Outcome,
    detail: String,
) {
    let reason = format!("{key}: {detail}");
    crate::recovery_log::record(
        context,
        Trigger::Turn,
        Component::ModelChain,
        event,
        outcome,
        &reason,
    );
}

const ALL_BRIEFING_SECTIONS: [&str; 16] = [
    "history",
    "behaviour",
    "identity",
    "impressions",
    "memory",
    "operator",
    "participation",
    "reply",
    "retrieval",
    "rules",
    "sending",
    "shared_history",
    "slang",
    "sleep",
    "stickers",
    "wakeWords",
];

fn briefing_section_marker(line: &str) -> Option<&str> {
    let rest = line
        .strip_prefix("【简报节 ")
        .or_else(|| line.strip_prefix("【替换简报节 "))
        .or_else(|| line.strip_prefix("【删除简报节 "))?;
    let (name, _) = rest.split_once('】')?;
    ALL_BRIEFING_SECTIONS.contains(&name).then_some(name)
}

fn is_briefing_boundary(line: &str) -> bool {
    briefing_section_marker(line).is_some()
        || line.starts_with("【本轮发送】")
        || line.starts_with("【此刻状态】")
        || line.starts_with("【本次消息快照】")
        || line.starts_with("【唤醒】")
        || line.starts_with("【引导唤醒】")
        || line.starts_with("【回复检查】")
        || line.starts_with("【主动机会】")
        || line.starts_with("【提醒】")
}

/// Strip system instructions and protected Identity/Relationship briefing sections from user text
/// before it is handed to the summarizer model. Never modifies canonical stored facts.
pub(crate) fn strip_protected_from_transcript_text(text: &str) -> String {
    let mut kept: Vec<&str> = Vec::new();
    let mut skipping_briefing = false;
    let mut skipping_persona = false;
    let lines: Vec<&str> = text.split('\n').collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if skipping_briefing {
            if is_briefing_boundary(line) {
                skipping_briefing = false;
                continue;
            }
            i += 1;
            continue;
        }
        if skipping_persona {
            if line.starts_with('【') {
                skipping_persona = false;
                continue;
            }
            i += 1;
            continue;
        }
        if briefing_section_marker(line).is_some() {
            skipping_briefing = true;
            i += 1;
            continue;
        }
        if line.starts_with("【简报 revision=")
            || line.starts_with("以下各节是本代会话的当前完整简报。")
            || line.starts_with("【唤醒增量】")
            || line.starts_with("【本轮发送】")
        {
            i += 1;
            continue;
        }
        if line.starts_with("【人设】")
            || line.starts_with("【你的身份】")
            || line.starts_with("【当前角色】")
        {
            skipping_persona = true;
            i += 1;
            continue;
        }
        kept.push(line);
        i += 1;
    }
    kept.join("\n").trim().to_string()
}

/// Remove bridge text before filtering changes byte offsets. A typed wake's
/// packet is its only chat evidence. Never reuse generated headings as proof.
fn prepare_round_for_transcript(
    round: &Round,
    retained: &std::collections::HashSet<&str>,
) -> Result<Vec<ChatMessage>, String> {
    let mut messages = round.messages.clone();
    for (message, pieces) in messages.iter_mut().zip(&round.pieces) {
        let missing = pieces
            .iter()
            .any(|piece| !retained.contains(piece.anchor.source.as_str()));
        if message.role != ChatRole::User {
            if missing {
                for part in message.content.iter_mut() {
                    if let ContentPart::ToolResponse(result) = part {
                        result.content = super::tools::error("原文不可用").to_string();
                    }
                }
            }
            continue;
        }
        super::project_relationships(message, None, false)?;
        super::replace_material_in_message(message, "");
        let mut parts: Vec<_> = std::mem::take(&mut message.content).into_iter().collect();
        if prepare_transcript_parts(&mut parts, pieces, retained, missing)? {
            message.content = parts.into();
        } else {
            *message = ChatMessage::user("〔原文不可用〕");
        }
    }
    Ok(messages)
}

fn prepare_transcript_parts(
    parts: &mut [ContentPart],
    pieces: &[anchor::Piece],
    retained: &std::collections::HashSet<&str>,
    missing: bool,
) -> Result<bool, String> {
    let (meta, body) = match parts.split_last_mut() {
        Some((ContentPart::Custom(meta), body)) if meta.typ() == Some(PROMPT_SOURCE_TYPE) => {
            (meta, body)
        }
        _ => {
            for part in parts {
                if let ContentPart::Text(text) = part {
                    *text = strip_protected_from_transcript_text(text);
                }
            }
            return Ok(!missing);
        }
    };
    let invalid = "invalid transcript prompt source";
    let Some(ContentPart::Text(text)) = body.first_mut() else {
        return Err(invalid.into());
    };
    let mut source: PromptSource =
        serde_json::from_value(meta.data["source"].clone()).map_err(|_| invalid)?;
    match &mut source {
        PromptSource::Chat(chat) => {
            // Ordinary chat can quote generated headings verbatim.
            chat.clear_prefix();
            chat.material.clear();
            if missing {
                return Ok(false);
            }
        }
        PromptSource::Rendered {
            briefing,
            snapshot,
            history_slot,
            instruction_spans,
            ..
        } => {
            let directory = history_slot.take();
            match (
                *briefing,
                *snapshot,
                crate::model_view::snapshot_packet(text),
            ) {
                (true, true, Some((_, mut packet, _))) => {
                    // Only the packet carries chat evidence. Both the prefix and
                    // trailing guidance are generated by the bridge.
                    anchor::scope_packet(&mut packet, pieces, retained);
                    *text = format!("【本次消息快照】\n{packet}");
                }
                _ if directory.is_some() => {
                    // A typed Wake without a packet contains only generated context.
                    text.clear();
                }
                _ => {
                    let mut bound = text.len();
                    for &(start, end) in instruction_spans.iter().rev() {
                        if start >= end || end > bound || text.get(start..end).is_none() {
                            return Err(invalid.into());
                        }
                        text.replace_range(start..end, "");
                        bound = start;
                    }
                    *text = strip_protected_from_transcript_text(text);
                }
            }
            instruction_spans.clear();
        }
    }
    meta.data["source"] = serde_json::to_value(source).map_err(|_| invalid)?;
    Ok(true)
}

/// The summary input and exactly the identities that survived the cuts.
/// Source positions are byte offsets into the same rendered lines that the
/// summariser receives. Previous summaries do not introduce new evidence.
struct Transcript {
    rounds: usize,
    text: String,
    anchors: Vec<Anchor>,
}

fn transcript(
    context: &RuntimeContext,
    key: &str,
    limits: Limits,
    view: &super::MessageView,
    previous: Option<&str>,
    covered: &[Round],
    shared_chars: Option<usize>,
) -> Result<Transcript, String> {
    let references: Vec<_> = covered
        .iter()
        .flat_map(|round| round.pieces.iter().flatten())
        .map(|piece| piece.anchor.clone())
        .collect();
    let originals =
        store::verbatim::read::Reader::open(context, key, &view.cfg)?.pinned(&references)?;
    if originals.messages.len() != references.len() {
        record(
            context,
            key,
            "history-gap",
            Outcome::Failed,
            "originals no longer retained".into(),
        );
    }
    let retained = originals
        .messages
        .iter()
        .map(|m| m.source.as_str())
        .collect();
    let mut prepared = Vec::new();
    for round in covered {
        prepared.extend(prepare_round_for_transcript(round, &retained)?);
    }

    let (filtered, _) = filter_model_messages_in_view(
        context,
        key,
        limits.tool_result_chars,
        None,
        prepared,
        view,
    )?;
    if filtered.len()
        != covered
            .iter()
            .map(|round| round.messages.len())
            .sum::<usize>()
    {
        return Err("checkpoint transcript message count changed".into());
    }
    let mut offset = 0;
    let mut text = match previous {
        Some(previous) => {
            let previous = anchor::redact_preserving_citations(previous, &view.cfg, &view.tokens);
            format!("{PREVIOUS_LABEL}\n{previous}\n\n{CHAT_LABEL}")
        }
        None => CHAT_LABEL.to_owned(),
    };
    let filter = |text: &str| anchor::redact_preserving_citations(text, &view.cfg, &view.tokens);
    let mut positions = Vec::new();
    let mut rounds = 0;
    let mut shared_prefix = false;
    for round in covered {
        let end = offset + round.messages.len();
        let (line, pieces) = render(&filtered[offset..end], &round.pieces);
        offset = end;
        if line.is_empty() {
            break;
        }
        let previous_len = text.len();
        text.push('\n');
        text.push_str(&line);
        // A compatible prefix can stop at the smaller job limit. If even the
        // first row cannot be shared, the summary still has its own budget.
        let filtered_text = filter(&text);
        let exceeds_digest = shared_chars.is_some_and(|max| filtered_text.chars().count() > max);
        if (shared_prefix && exceeds_digest)
            || budget::text_tokens(&filtered_text) > SUMMARY_INPUT_TOKENS
            || super::one_shot::extraction_tokens(&view.cfg, SUMMARY_PROMPT, &filtered_text)
                .is_err()
        {
            text.truncate(previous_len);
            break;
        }
        shared_prefix |= !exceeds_digest && !pieces.is_empty();
        rounds += 1;
        positions.extend(pieces.into_iter().map(|(range, link)| {
            (
                previous_len + 1 + range.start..previous_len + 1 + range.end,
                link,
            )
        }));
    }
    let filtered_text = filter(&text);
    let unchanged = text == filtered_text;
    let anchors: Vec<_> = positions
        .into_iter()
        .filter_map(|(range, link)| {
            (unchanged
                || super::piecewise_transformed_bounds(
                    &text,
                    &filtered_text,
                    range.start,
                    range.end,
                    &filter,
                )
                .is_some_and(|(start, end)| filtered_text[start..end] == text[range]))
            .then_some(link)
        })
        .collect();
    Ok(Transcript {
        rounds,
        text: filtered_text,
        anchors: anchor::available_with_view(context, key, &view.cfg, &anchors)?,
    })
}

fn clip(text: &str, chars: usize) -> String {
    text.chars().take(chars).collect()
}

/// Facts as labelled lines. System instructions, protected briefing sections,
/// reasoning and signatures are never evidence or part of the transcript.
fn render(
    messages: &[ChatMessage],
    pieces: &[Vec<anchor::Piece>],
) -> (String, Vec<(std::ops::Range<usize>, Anchor)>) {
    let mut text = String::new();
    let mut positions = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        if message.role == ChatRole::System {
            continue;
        }
        let links = pieces.get(index).map(Vec::as_slice).unwrap_or_default();
        for (part_index, part) in message.content.iter().enumerate() {
            let start = text.len() + usize::from(!text.is_empty());
            let line = match (&message.role, part) {
                (ChatRole::User, ContentPart::Text(clean)) => {
                    if clean.is_empty() {
                        continue;
                    }
                    if part_index == 0 {
                        anchor::positions(
                            links,
                            clean,
                            false,
                            clean.len(),
                            start + "〔对方〕".len(),
                            &mut positions,
                        );
                    }
                    format!("〔对方〕{clean}")
                }
                (ChatRole::Assistant, ContentPart::Text(raw)) => format!("〔我〕{raw}"),
                (_, ContentPart::ToolCall(call)) => budget::call_text(call),
                (_, ContentPart::ToolResponse(response)) => {
                    let shown = clip(&response.content, TRANSCRIPT_TOOL_CHARS);
                    let line =
                        budget::result_text(response.fn_name.as_deref().unwrap_or("工具"), &shown);
                    anchor::positions(
                        links,
                        &response.content,
                        true,
                        shown.len(),
                        start + line.len() - shown.len(),
                        &mut positions,
                    );
                    line
                }
                (_, ContentPart::Binary(_)) => "〔图片〕".to_string(),
                _ => continue,
            };
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&line);
        }
    }
    (text, positions)
}

/// One summary of `transcript` from `harness::one_shot::digest_summarise_async` (a route walk
/// over `memory.digest.model` alone, else over the harness chain), attributed to `usage_key` and
/// `usage_job`, bounded by `memory.digest.timeoutSecs` and by the turn's `deadline` less
/// `SUMMARY_RESERVE`; the walk stops at once on cancellation. The outer error ends the turn
/// (cancellation); the inner one is the summary's content-free failure class, `timeout` when the
/// deadline bound passes.
/// A summary the history may carry: trimmed and not empty (`empty-response`), naming no #142 denied term
/// (`model_text_policy::denied_terms`, which folds full-width and splits zero-width characters) that `transcript` does
/// not name (`wording`), cut to `SUMMARY_MAX_CHARS`.
pub(crate) fn accept(transcript: &str, summary: &str) -> Result<String, &'static str> {
    let summary = summary.trim();
    if summary.is_empty() {
        return Err("empty-response");
    }
    let known = crate::model_text_policy::denied_terms(transcript);
    if crate::model_text_policy::denied_terms(summary)
        .iter()
        .any(|term| !known.contains(term))
    {
        return Err("wording");
    }
    Ok(anchor::bounded(summary, SUMMARY_MAX_CHARS))
}

/// Every model-visible text of the handover, for the #142 guard (`model_text_guard_tests`).
#[cfg(test)]
pub(crate) fn label_sample() -> String {
    let call = genai::chat::ToolCall {
        call_id: "sample-call".into(),
        fn_name: "web_search".into(),
        fn_arguments: json!({"query": "周六天气"}),
        thought_signatures: None,
    };
    let mut shot = super::tool_message(&call, &json!({"content":[{"type":"text","text":"晴"}]}));
    shot.content
        .push(ContentPart::Binary(genai::chat::Binary::from_base64(
            "image/png",
            "iVBORw0KGgo=",
            None,
        )));
    let messages = vec![
        ChatMessage::user("周六去爬山".to_string()),
        ChatMessage::assistant(vec![
            ContentPart::Text("好".into()),
            ContentPart::ToolCall(call.clone()),
        ]),
        shot,
    ];
    let replayed = summary_message("摘要")
        .content
        .first_text()
        .unwrap_or_default()
        .to_string();
    [
        SUMMARY_PROMPT.to_string(),
        replayed,
        PREVIOUS_LABEL.to_string(),
        CHAT_LABEL.to_string(),
        render(&messages, &[]).0,
        budget::call_text(&call),
        budget::result_text("web_search", "晴"),
    ]
    .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model_text_policy::denied_terms;

    #[test]
    fn harness_summary_accepts_only_wording_its_chat_already_had() {
        assert_eq!(
            accept("〔对方〕周六爬山", "  周六爬山。 "),
            Ok("周六爬山。".to_string())
        );
        assert_eq!(
            accept("〔对方〕周六爬山", "作为AI，我记得周六爬山"),
            Err("wording"),
            "new AI wording"
        );
        assert_eq!(
            accept("〔对方〕周六", "这个模型记得周六"),
            Err("wording"),
            "a new model word"
        );
        assert_eq!(
            accept("〔对方〕周六", "harness 记得周六"),
            Err("wording"),
            "a harness name"
        );
        assert_eq!(
            accept("〔对方〕你是AI吗", "对方问我是不是AI"),
            Ok("对方问我是不是AI".to_string()),
            "a term the chat itself named"
        );
        assert_eq!(accept("x", " \n "), Err("empty-response"));
        let long = "长".repeat(SUMMARY_MAX_CHARS + 1);
        assert_eq!(
            accept("x", &long).map(|kept| kept.chars().count()),
            Ok(SUMMARY_MAX_CHARS)
        );
    }

    #[test]
    fn harness_summary_refuses_full_width_and_zero_width_names_the_chat_never_used() {
        let chat = "〔对方〕周六爬山";
        assert_eq!(
            accept(chat, "作为ＡＩ，我记得周六爬山"),
            Err("wording"),
            "full-width AI"
        );
        assert_eq!(
            accept(chat, "作为A\u{200B}I，我记得周六爬山"),
            Err("wording"),
            "AI split by a zero-width space"
        );
        assert_eq!(
            accept(chat, "Ｈａｒｎｅｓｓ记得周六爬山"),
            Err("wording"),
            "full-width harness"
        );
        assert_eq!(
            accept(chat, "ha\u{200B}rness 记得周六爬山"),
            Err("wording"),
            "harness split by a zero-width space"
        );
        assert_eq!(
            accept("〔对方〕你是ＡＩ吗", "对方问我是不是AI"),
            Ok("对方问我是不是AI".to_string()),
            "a full-width term the chat itself named"
        );
    }

    #[test]
    fn harness_summary_labels_name_no_harness_model_or_ai() {
        let sample = label_sample();
        assert!(
            denied_terms(&sample).is_empty(),
            "{:?}\n{sample}",
            denied_terms(&sample)
        );
        assert!(
            sample.contains("〔我用了 web_search〕") && sample.contains("〔图片〕"),
            "{sample}"
        );
    }

    fn prepare_message_for_transcript(message: ChatMessage) -> ChatMessage {
        let mut message = message;
        super::super::project_relationships(&mut message, None, false).unwrap();
        super::super::replace_material_in_message(&mut message, "");
        let mut parts: Vec<_> = std::mem::take(&mut message.content).into_iter().collect();
        assert!(prepare_transcript_parts(&mut parts, &[], &Default::default(), false).unwrap());
        message.content = parts.into();
        message
    }

    #[test]
    fn transcript_removes_owned_rules_before_filtering_older_briefings_without_a_packet() {
        let rule = crate::rules::ADMIT_AI_INSTRUCTION;
        let raw = format!("【简报节 identity】\nPRIVATE_ROLE\n【提醒】\n{rule}\n普通正文");
        let pos = raw.find(rule).unwrap();
        let prepared = prepare_message_for_transcript(crate::harness::bridge_user_message(
            ChatMessage::user(raw),
            &PromptSource::Rendered {
                snapshot: false,
                briefing: true,
                history_slot: None,
                material_span: None,
                material_tracked: true,
                instruction_spans: vec![(pos, pos + rule.len())],
            },
        ));
        let shown = prepared.content.first_text().unwrap();
        assert!(!shown.contains(rule) && !shown.contains("PRIVATE_ROLE"));
        assert!(shown.contains("普通正文"));
    }

    #[test]
    fn w2_handover_strips_material_from_rendered_and_chat_transcripts() {
        let block = format!(
            "{}\n- [手动·fact·秘密] 机密记忆片段\n{}\n\n",
            crate::prompt::RECALL_HEADER,
            crate::prompt::RECALL_FOOTER_SPARSE_ONLY
        );
        let prefix = "前缀\n\n";
        let body = "用户正文第一句";
        let rendered_with_mat = format!("{prefix}{block}{body}");
        let mat_span = (prefix.len(), prefix.len() + block.len());

        let prepared_tracked = prepare_message_for_transcript(crate::harness::bridge_user_message(
            ChatMessage::user(rendered_with_mat.clone()),
            &PromptSource::Rendered {
                snapshot: false,
                briefing: true,
                history_slot: None,
                material_span: Some(mat_span),
                material_tracked: true,
                instruction_spans: vec![],
            },
        ));
        let tracked_text =
            strip_protected_from_transcript_text(prepared_tracked.content.first_text().unwrap());
        assert!(
            !tracked_text.contains("机密记忆片段") && tracked_text.contains("用户正文第一句"),
            "tracked rendered transcript must strip Material while keeping ordinary text: {tracked_text}"
        );

        // Known-empty rendered message quoting RECALL_HEADER survives transcript preparation untouched.
        let quoted_empty = format!(
            "【本次消息快照】\n用户引用：{}\n普通正文保留",
            crate::prompt::RECALL_HEADER
        );
        let prepared_empty = prepare_message_for_transcript(crate::harness::bridge_user_message(
            ChatMessage::user(quoted_empty.clone()),
            &PromptSource::Rendered {
                snapshot: true,
                briefing: true,
                history_slot: None,
                material_span: None,
                material_tracked: true,
                instruction_spans: vec![],
            },
        ));
        let empty_text =
            strip_protected_from_transcript_text(prepared_empty.content.first_text().unwrap());
        assert!(
            empty_text.contains("普通正文保留")
                && empty_text.contains(crate::prompt::RECALL_HEADER),
            "known-empty quoted text must survive handover transcript: {empty_text}"
        );

        // Legacy untracked rendered message containing RECALL_HEADER fails closed with gap (no guessed cut).
        let prepared_legacy = prepare_message_for_transcript(crate::harness::bridge_user_message(
            ChatMessage::user(rendered_with_mat),
            &PromptSource::Rendered {
                snapshot: false,
                briefing: true,
                history_slot: None,
                material_span: None,
                material_tracked: false,
                instruction_spans: vec![],
            },
        ));
        let legacy_text = prepared_legacy.content.first_text().unwrap();
        assert!(
            !legacy_text.contains("机密记忆片段")
                && !legacy_text.contains(crate::prompt::RECALL_HEADER)
                && legacy_text.contains(crate::harness::LEGACY_MATERIAL_GAP),
            "legacy untracked rendered message must emit gap without retaining Material: {legacy_text}"
        );

        let chat_prompt: crate::chat::Prompt = serde_json::from_value(serde_json::json!({
            "prefix": "",
            "material": format!(
                "{}\n- [手动·fact·秘密] 会话记忆片段\n{}\n",
                crate::prompt::RECALL_HEADER,
                crate::prompt::RECALL_FOOTER_SPARSE_ONLY
            ),
            "sender": null,
            "text": "用户正文第二句",
            "suffix": "",
            "prefix_instruction_spans": []
        }))
        .unwrap();
        let chat_msg = crate::harness::bridge_user_message(
            ChatMessage::user("placeholder"),
            &PromptSource::Chat(chat_prompt),
        );
        let prepared = prepare_message_for_transcript(chat_msg);
        let raw_custom = serde_json::to_string(&prepared).unwrap();
        assert!(
            !raw_custom.contains("会话记忆片段"),
            "ChatPrompt.material must be cleared before transcript: {raw_custom}"
        );
    }
}
