//! A harness turn's history before its first request (#6): the idle rotation of a session whose provider cache ran out
//! (`docs/agents/prompts-modes.md` "Harness idle rotation") and the budget checkpoint of a session whose history no longer
//! fits its route (`budget`). Both write a checkpoint (`Store::checkpoint`): a summary of the older rounds, asked of the
//! digest's model port, and the newest whole rounds kept verbatim (within `HANDOVER_TOKENS` for a rotation, within
//! `budget::turn_recent` for a budget checkpoint). Later admissions replay the newest checkpoint's summary and only the rounds
//! after it; canonical facts are never rewritten. The system instruction is never summarised and the current turn is
//! never covered. A summary is made only of the model-view copy of the facts and is refused when it names a #142
//! denied term the chat it summarises does not name.
use super::store::{History, Round, verbatim::read::Anchor};
use super::history::anchor;
use super::{budget, check_bound, filter_model_messages_in_view, preview_tool_results, rotation, store, Failure, PromptSource, TurnRequest, PROMPT_SOURCE_TYPE};
use crate::run_record::{Component, Outcome, Trigger};
use crate::runtime::RuntimeContext;
use genai::chat::{ChatMessage, ChatRole, ContentPart};
use serde_json::{json, Value};
use std::ops::Range;
use std::time::Duration;
use tokio::sync::watch;

/// The handover of an idle rotation keeps the newest whole rounds within this many estimated tokens.
pub(crate) const HANDOVER_TOKENS: u64 = 4_000;
/// The most estimated tokens of chat one summary request carries; older covered rounds are left out of it.
pub(crate) const SUMMARY_INPUT_TOKENS: u64 = 24_000;
/// The longest summary kept, in characters.
pub(crate) const SUMMARY_MAX_CHARS: usize = 4_000;
/// The longest tool result a summary request quotes, in characters.
const TRANSCRIPT_TOOL_CHARS: usize = 2_000;
/// The time of the turn's deadline a summary may not use: a summary still running at the deadline less this fails as
/// `timeout`, so the turn's checkpoint and first request still fit before the deadline.
pub(crate) const SUMMARY_RESERVE: Duration = Duration::from_secs(5);

/// What the summariser is asked (model-visible: `model_text_guard_tests`).
pub(crate) const SUMMARY_PROMPT: &str = "下面是一段较早的聊天记录，可能还附有之前写好的摘要。请把它们整理成一份新的摘要，给自己以后接着聊天时参考：用第一人称，写清楚谁说过哪些要紧的事、做过的约定和答应的事、还没办完的事、各人的称呼和喜好。保留具体的名字、时间、数字和消息编号。只写记录里有的内容，不要编造，不要评论。只输出摘要正文，不超过八百字；如有带明确日期的重要共同经历事件，可在正文后另起一行输出 EVENTS_JSON:[{\"occurredAt\":\"YYYY-MM-DD\",\"participants\":[\"参与者\"],\"summary\":\"事件摘要\",\"quote\":\"原话片段\"}]。";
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

/// The turn's messages and the index ranges of its history rounds, after the session's idle rotation and budget
/// checkpoint. First the idle check: the session's last turn ended at `history.idle_from`, and once
/// `rotation::due_at` for its last answered request (`store::last_call`) has passed, the session rotates. Then the
/// budget check on the turn's start route: when the replayed history and the turn's first request are estimated over
/// `budget::turn_limit`, a budget checkpoint keeps `budget::turn_recent` verbatim. With `harness.summaries` false, or after the
/// rotation's summary failed in this turn, a budget checkpoint keeps the earlier summary and leaves out the older
/// rounds without a new one; a rotation without summaries does the same.
#[allow(clippy::too_many_arguments)]
pub(super) async fn prepare(
    context: &RuntimeContext,
    store: &store::Store,
    request: &TurnRequest,
    mut history: History,
    user: ChatMessage,
    instruction: String,
    memory_store: &super::TurnMemoryStore,
    cancelled: &mut watch::Receiver<bool>,
    deadline: tokio::time::Instant,
) -> Result<(Vec<ChatMessage>, Vec<Range<usize>>, Vec<Option<ReplayRoundMaterial>>, bool), Failure> {
    let first_round = history.rounds.first().map(|round| round.through);
    let cfg = context.load_config()?;
    if let Some(previous)=&history.summary {
        let links=anchor::available(context,&request.conversation,&cfg,&history.anchors)?;
        history.summary=Some(anchor::summary(previous,&links,&cfg,links.len()!=history.anchors.len()));
    }
    let route = request.route.routes[request.route.start].spec.id.clone();
    let summaries = crate::settings::HARNESS_SUMMARIES.switch(&cfg);
    let current = current(user, &instruction);
    let mut summarise = summaries;
    if let Some(idle_from) = history.idle_from {
        let due = super::store::last_call(context, &request.conversation, &request.generation)?
            .and_then(|last| rotation::due_at(&cfg, &last, idle_from));
        if due.is_some_and(|due| crate::parity_clock::now_ms() >= due) {
            let summarised = checkpoint(
                context,
                store,
                request,
                &cfg,
                &mut history,
                Purpose::Rotation,
                HANDOVER_TOKENS,
                summaries,
                memory_store,
                cancelled,
                deadline,
            )
            .await?;
            summarise &= summarised;
        }
    }
    if size(&history, &current, request) > budget::turn_limit(&cfg, &route, request.limits) {
        checkpoint(
            context,
            store,
            request,
            &cfg,
            &mut history,
            Purpose::Budget,
            budget::turn_recent(&cfg, &route, request.limits),
            summarise,
            memory_store,
            cancelled,
            deadline,
        )
        .await?;
    }
    let clipped = first_round != history.rounds.first().map(|round| round.through);
    let (messages, rounds, replay_rounds) = assemble_with_replay(history, current);
    Ok((messages, rounds, replay_rounds, clipped))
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
) -> (Vec<ChatMessage>, Vec<Range<usize>>, Vec<Option<ReplayRoundMaterial>>) {
    let user = current.pop();
    let mut messages = current;
    let mut rounds = Vec::new();
    let mut replay_rounds = Vec::new();
    if let Some(summary) = &history.summary {
        rounds.push(messages.len()..messages.len() + 1);
        replay_rounds.push(None);
        let mut message=summary_message(summary);
        if !history.anchors.is_empty() {
            message.content.push(ContentPart::from_custom(json!({"type":SUMMARY_RECEIPTS,"anchors":history.anchors}),None));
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
pub(super) fn assemble(history: History, current: Vec<ChatMessage>) -> (Vec<ChatMessage>, Vec<Range<usize>>) {
    let (messages, rounds, _) = assemble_with_replay(history, current);
    (messages, rounds)
}

/// The estimated tokens of the turn's first request with `history` replayed.
fn size(history: &History, current: &[ChatMessage], request: &TurnRequest) -> u64 {
    let mut messages = history.messages();
    messages.extend(current.iter().cloned());
    budget::estimate(
        &preview_tool_results(messages, request.limits.tool_result_chars),
        request.limits.image_input,
    )
}

/// Where the rounds kept verbatim begin: the newest whole rounds whose estimate together is within `keep`.
fn kept_from(rounds: &[Round], keep: u64, request: &TurnRequest) -> usize {
    let mut used = 0u64;
    let mut split = rounds.len();
    while split > 0 {
        let cost = budget::estimate(
            &preview_tool_results(rounds[split - 1].messages.clone(), request.limits.tool_result_chars),
            request.limits.image_input,
        );
        if used + cost > keep {
            break;
        }
        used += cost;
        split -= 1;
    }
    split
}

/// Writes one checkpoint of the session that keeps the newest rounds within `keep` and covers the older ones, with a new
/// summary when `summarise` is true. Nothing is written when every round is kept. A failed summary is recorded
/// (`checkpoint_failed`): a rotation then does not happen, and a budget checkpoint still covers the older rounds with
/// the earlier summary. Returns false when a summary was asked for and failed.
#[allow(clippy::too_many_arguments)]
async fn checkpoint(
    context: &RuntimeContext,
    store: &store::Store,
    request: &TurnRequest,
    cfg: &Value,
    history: &mut History,
    purpose: Purpose,
    keep: u64,
    summarise: bool,
    memory_store: &super::TurnMemoryStore,
    cancelled: &mut watch::Receiver<bool>,
    deadline: tokio::time::Instant,
) -> Result<bool, Failure> {
    let split = kept_from(&history.rounds, keep, request);
    if split == 0 {
        return Ok(true);
    }
    let through = history.rounds[split - 1].through;
    let mut summary = history.summary.clone();
    let mut compaction_events: Vec<CompactionEvent> = Vec::new();
    let mut failed = None;
    if summarise {
        check_bound(request, cancelled, deadline)?;
        let transcript = transcript(
            context,
            request,
            history.summary.as_deref(),
            &history.rounds[..split],
        )?;
        match summarise_with_events_for(
            context,
            cfg,
            &request.conversation,
            crate::harness::usage::SUMMARY,
            &transcript.text,
            cancelled,
            deadline,
        )
        .await?
        {
            Ok((text, mut events)) => {
                let links =
                    anchor::available(context, &request.conversation, cfg, &transcript.anchors)?;
                let clean = anchor::citations(&text, &links);
                match accept(&transcript.text, &clean) {
                    Ok(prose) => {
                        summary = Some(anchor::summary(
                            &prose,
                            &links,
                            cfg,
                            links.len() != transcript.anchors.len(),
                        ));
                        for event in &mut events {
                            event
                                .source_seqs
                                .retain(|seq| links.iter().any(|link| link.seq == *seq));
                            event.source_seqs.sort_unstable();
                            event.source_seqs.dedup();
                            event.summary = anchor::citations(&event.summary, &links);
                            event.quote = event
                                .quote
                                .as_deref()
                                .map(|quote| anchor::citations(quote, &links));
                            if let Some(link) = links
                                .iter()
                                .find(|link| event.source_seqs.contains(&link.seq))
                            {
                                if event.occurred_at.is_empty() {
                                    event.occurred_at = crate::local_time::at(
                                        link.at_ms,
                                        &crate::local_time::configured_zone(cfg),
                                    )
                                    .date()
                                    .to_string();
                                }
                            }
                        }
                        events.retain(|event| accept(&transcript.text, &event.summary).is_ok());
                        compaction_events = events;
                        history.anchors = links;
                    }
                    Err(class) => failed = Some(class),
                }
            }
            Err(class) => failed = Some(class),
        }
    }
    check_bound(request, cancelled, deadline)?;
    if let Some(class) = failed {
        let failure = json!({"purpose": purpose.name(), "class": class});
        if purpose == Purpose::Rotation {
            store.checkpoint(&request.id, Some(failure), None)?;
            record(
                context,
                request,
                "summary-failed",
                Outcome::Failed,
                format!("rotation summary failed ({class}); the session does not rotate"),
            );
            return Ok(false);
        }
        let plain = checkpoint_payload(
            purpose,
            through,
            summary.as_deref(),
            &history.anchors,
            false,
        );
        store.checkpoint(&request.id, Some(failure), Some(plain))?;
        record(
            context,
            request,
            "summary-failed",
            Outcome::Failed,
            format!("budget summary failed ({class}); {split} rounds leave without one"),
        );
        history.rounds.drain(..split);
        return Ok(false);
    }
    let made = summarise && summary.is_some();
    let checkpoint =
        checkpoint_payload(purpose, through, summary.as_deref(), &history.anchors, made);
    store.checkpoint(&request.id, None, Some(checkpoint))?;
    if !compaction_events.is_empty() {
        record_compaction_events(
            context,
            cfg,
            memory_store,
            &request.conversation,
            &compaction_events,
        );
    }
    record(
        context,
        request,
        "history-checkpoint",
        Outcome::Ok,
        format!(
            "{} checkpoint covers {split} rounds and keeps {} verbatim; new summary: {made}",
            purpose.name(),
            history.rounds.len() - split
        ),
    );
    history.summary = summary;
    history.rounds.drain(..split);
    Ok(true)
}

/// One run-record entry of the handover (component `model-chain`); `detail` carries no chat text.
fn checkpoint_payload(
    purpose: Purpose,
    through: i64,
    summary: Option<&str>,
    anchors: &[Anchor],
    fresh: bool,
) -> Value {
    let mut packet = json!({"purpose":purpose.name(),"through":through,"summary":summary});
    if !anchors.is_empty() {
        packet["anchors"] = json!(anchors);
        packet["newSummary"] = json!(fresh);
    }
    packet
}

fn record(context: &RuntimeContext, request: &TurnRequest, event: &str, outcome: Outcome, detail: String) {
    let reason = format!("{}: {detail}", request.conversation);
    crate::recovery_log::record(context, Trigger::Turn, Component::ModelChain, event, outcome, &reason);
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

const PROTECTED_BRIEFING_SECTIONS: [&str; 13] = [
    "history",
    "identity",
    "operator",
    "impressions",
    "shared_history",
    "behaviour",
    "rules",
    "stickers",
    "sending",
    "reply",
    "sleep",
    "retrieval",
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
        if let Some(name) = briefing_section_marker(line) {
            if PROTECTED_BRIEFING_SECTIONS.contains(&name) {
                skipping_briefing = true;
                i += 1;
                continue;
            }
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

/// Remove bridge-owned fields while their boundaries still refer to the
/// stored text. Blacklisting can change headings and byte offsets.
fn prepare_round_for_transcript(
    mut messages: Vec<ChatMessage>,
) -> Result<Vec<ChatMessage>, String> {
    for message in &mut messages {
        if message.role != ChatRole::User {
            continue;
        }
        super::project_relationships(message, None, false)?;
        super::replace_material_in_message(message, "");
        let mut parts: Vec<_> = std::mem::take(&mut message.content).into_iter().collect();
        prepare_transcript_parts(&mut parts)?;
        message.content = parts.into();
    }
    Ok(messages)
}

fn prepare_transcript_parts(parts: &mut [ContentPart]) -> Result<(), String> {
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
            return Ok(());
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
                (true, true, Some((_, packet, _))) => {
                    // Only the packet carries chat evidence. Both the prefix and
                    // trailing guidance are generated by the bridge.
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
    Ok(())
}

/// The summary input and exactly the identities that survived the cuts.
/// Source positions are byte offsets into the same rendered lines that the
/// summariser receives. Previous summaries do not introduce new evidence.
struct Transcript {
    text: String,
    anchors: Vec<Anchor>,
}

fn transcript(
    context: &RuntimeContext,
    request: &TurnRequest,
    previous: Option<&str>,
    covered: &[Round],
) -> Result<Transcript, String> {
    let view = super::MessageView::load(context)?;
    let mut parts = Vec::new();
    let mut used = 0;
    for round in covered.iter().rev() {
        let prepared = prepare_round_for_transcript(round.messages.clone())?;
        let (filtered, _) = filter_model_messages_in_view(
            context,
            &request.conversation,
            request.limits.tool_result_chars,
            None,
            prepared,
            &view,
        )?;
        let (text, pieces) = render(&filtered, &round.pieces);
        if text.is_empty() {
            continue;
        }
        let cost = budget::text_tokens(&text);
        if used + cost > SUMMARY_INPUT_TOKENS {
            if parts.is_empty() {
                let end = tail(&text, SUMMARY_INPUT_TOKENS as usize);
                let start = text.len() - end.len();
                parts.push((end, pieces, start));
            }
            break;
        }
        used += cost;
        parts.push((text, pieces, 0));
    }
    let mut joined = match previous {
        Some(previous) => {
            let previous = anchor::redact_preserving_citations(previous, &view.cfg, &view.tokens);
            format!("{PREVIOUS_LABEL}\n{previous}\n\n{CHAT_LABEL}")
        }
        None => CHAT_LABEL.to_owned(),
    };
    let mut positions = Vec::new();
    for (part, pieces, cut) in parts.into_iter().rev() {
        joined.push('\n');
        let offset = joined.len();
        for (range, link) in pieces {
            if range.start >= cut {
                positions.push((offset + (range.start - cut)..offset + (range.end - cut), link));
            }
        }
        joined.push_str(&part);
    }
    // Labels and separators can complete a literal. Only a source whose
    // entire span survived the final join may supply an anchor.
    let filter = |s: &str| anchor::redact_preserving_citations(s, &view.cfg, &view.tokens);
    let text = filter(&joined);
    let unchanged = text == joined;
    let mut anchors = Vec::new();
    for (range, link) in positions {
        if unchanged || super::piecewise_transformed_bounds(
            &joined, &text, range.start, range.end, &filter,
        ).is_some_and(|(start, end)| text[start..end] == joined[range]) {
            anchors.push(link);
        }
    }
    Ok(Transcript {
        text,
        anchors: anchor::available_with_view(context, &request.conversation, &view.cfg, &anchors)?,
    })
}

/// The last chars of text (each counts at most one estimated token).
fn tail(text: &str, chars: usize) -> String {
    let skip = text.chars().count().saturating_sub(chars);
    text.chars().skip(skip).collect()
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
#[derive(Debug, Clone)]
struct CompactionEvent {
    occurred_at: String,
    participants: Vec<String>,
    summary: String,
    source_seqs: Vec<i64>,
    quote: Option<String>,
}

#[allow(clippy::too_many_arguments)]
async fn summarise_with_events_for(
    context: &RuntimeContext,
    cfg: &Value,
    usage_key: &str,
    usage_job: &'static str,
    transcript: &str,
    cancelled: &mut watch::Receiver<bool>,
    deadline: tokio::time::Instant,
) -> Result<Result<(String, Vec<CompactionEvent>), &'static str>, Failure> {
    if *cancelled.borrow() {
        return Err(Failure::Cancelled);
    }
    let bound = deadline
        .checked_sub(SUMMARY_RESERVE)
        .unwrap_or_else(tokio::time::Instant::now);
    if tokio::time::Instant::now() >= bound {
        if let Err(error) = crate::harness::one_shot::digest_model(context, cfg) {
            return Ok(Err(error.0));
        }
        return Ok(Err("timeout"));
    }
    let within = bound.saturating_duration_since(tokio::time::Instant::now());
    let mut cancel = super::routes::Cancellation::from_watch(cancelled.clone());
    let result = tokio::select! { biased;
        result = tokio::time::timeout_at(
            bound,
            crate::harness::one_shot::digest_summarise_async(
                context,
                cfg,
                usage_key,
                usage_job,
                SUMMARY_PROMPT,
                transcript,
                within,
                &mut cancel,
            ),
        ) => result,
        _ = cancelled.changed() => return Err(Failure::Cancelled),
    };
    if *cancelled.borrow() {
        return Err(Failure::Cancelled);
    }
    match result {
        Err(_elapsed) => Ok(Err("timeout")),
        Ok(Err(crate::harness::one_shot::ModelError("cancelled"))) => Err(Failure::Cancelled),
        Ok(Err(error)) => Ok(Err(error.0)),
        Ok(Ok(text)) => Ok(parse_summary_and_events(transcript, &text)),
    }
}

fn parse_compaction_events_array(values: &[Value], transcript: &str) -> Vec<CompactionEvent> {
    let known = crate::model_text_policy::denied_terms(transcript);
    values
        .iter()
        .filter_map(|value| {
            let summary = anchor::bounded(value.get("summary")?.as_str()?.trim(),200);
            if summary.is_empty() {
                return None;
            }
            if crate::model_text_policy::denied_terms(&summary)
                .iter()
                .any(|term| !known.contains(term))
            {
                return None;
            }
            let occurred_at: String = value
                .get("occurredAt")
                .or_else(|| value.get("occurred_at"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("")
                .chars()
                .take(64)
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
                    let s: String = s.chars().take(64).collect();
                    if !s.is_empty() && !participants.contains(&s) {
                        participants.push(s);
                        if participants.len() >= 20 {
                            break;
                        }
                    }
                }
            }
            let source_seqs = value
                .get("sourceSeqs")
                .or_else(|| value.get("source_seqs"))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_i64)
                .filter(|seq| *seq > 0)
                .collect();
            let quote = value
                .get("quote")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| anchor::bounded(s,240));
            Some(CompactionEvent {
                occurred_at,
                participants,
                summary,
                source_seqs,
                quote,
            })
        })
        .take(8)
        .collect()
}

fn extract_explicit_iso_date(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    for i in 0..bytes.len().saturating_sub(9) {
        let slice = &bytes[i..i + 10];
        if slice[0..4].iter().all(u8::is_ascii_digit)
            && (slice[4] == b'-' || slice[4] == b'/')
            && slice[5..7].iter().all(u8::is_ascii_digit)
            && slice[7] == slice[4]
            && slice[8..10].iter().all(u8::is_ascii_digit)
        {
            let year: i32 = std::str::from_utf8(&slice[0..4]).ok()?.parse().ok()?;
            let month: u32 = std::str::from_utf8(&slice[5..7]).ok()?.parse().ok()?;
            let day: u32 = std::str::from_utf8(&slice[8..10]).ok()?.parse().ok()?;
            if (1900..=2100).contains(&year) && (1..=12).contains(&month) && (1..=31).contains(&day) {
                return Some(format!("{year:04}-{month:02}-{day:02}"));
            }
        }
    }
    None
}

fn parse_summary_and_events(
    transcript: &str,
    raw: &str,
) -> Result<(String, Vec<CompactionEvent>), &'static str> {
    let trimmed = raw.trim();
    if trimmed.starts_with('{') && trimmed.ends_with('}') {
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) {
            if let Some(summary_raw) = map.get("summary").and_then(Value::as_str) {
                let prose = accept(transcript, summary_raw)?;
                let events = map
                    .get("events")
                    .and_then(Value::as_array)
                    .map(|arr| parse_compaction_events_array(arr, transcript))
                    .unwrap_or_default();
                return Ok((prose, events));
            }
        }
    }
    if let Some(marker) = trimmed.find("EVENTS_JSON:") {
        let before = trimmed[..marker].trim();
        let after = trimmed[marker + "EVENTS_JSON:".len()..].trim();
        if let (Some(start), Some(end)) = (after.find('['), after.rfind(']')) {
            if end > start {
                if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(&after[start..=end]) {
                    let prose = accept(transcript, before)?;
                    let events = parse_compaction_events_array(&arr, transcript);
                    return Ok((prose, events));
                }
            }
        }
    }
    let prose = accept(transcript, trimmed)?;
    let events = extract_explicit_iso_date(&prose)
        .map(|occurred_at| {
            vec![CompactionEvent {
                occurred_at,
                participants: Vec::new(),
                summary: prose.chars().take(200).collect(),
                source_seqs: Vec::new(),
                quote: None,
            }]
        })
        .unwrap_or_default();
    Ok((prose, events))
}

fn record_compaction_events(
    context: &RuntimeContext,
    cfg: &Value,
    memory_store: &super::TurnMemoryStore,
    conversation: &str,
    events: &[CompactionEvent],
) {
    let now = crate::social_state::now_ms();
    let default_date = crate::local_time::at(now, &crate::local_time::configured_zone(cfg))
        .date()
        .to_string();
    let default_participants: Vec<String> = conversation
        .strip_prefix("private:")
        .map(|qq| vec![qq.to_string()])
        .unwrap_or_default();
    if let Err(err) = memory_store.with_store(context, cfg, |store| {
        let reader = store.for_reader(conversation);
        for ev in events {
            let occurred_at = if ev.occurred_at.is_empty() {
                default_date.as_str()
            } else {
                ev.occurred_at.as_str()
            };
            let participants = if ev.participants.is_empty() {
                &default_participants
            } else {
                &ev.participants
            };
            let mut sources: Vec<crate::memory::EventSourceLink> = ev
                .source_seqs
                .iter()
                .map(|&seq| crate::memory::EventSourceLink {
                    conversation: conversation.to_string(),
                    message_seq: Some(seq),
                    message_id: None,
                    quote: ev.quote.clone(),
                })
                .collect();
            if sources.is_empty() {
                sources.push(crate::memory::EventSourceLink {
                    conversation: conversation.to_string(),
                    message_seq: None,
                    message_id: None,
                    quote: ev.quote.clone(),
                });
            }
            if let Err(e) = reader.write_dated_event(&crate::memory::NewDatedEvent {
                occurred_at,
                saved_at: Some(now),
                participants,
                summary: &ev.summary,
                sources: &sources,
                provenance: "inference",
                source_kind: "compaction",
            }) {
                eprintln!("compaction dated event write failed: {e}");
            }
        }
    }) {
        eprintln!("compaction memory store open failed: {err}");
    }
}

#[cfg(test)]
pub(crate) async fn summarise_text_for(
    context: &RuntimeContext,
    cfg: &Value,
    usage_key: &str,
    usage_job: &'static str,
    transcript: &str,
    cancelled: &mut watch::Receiver<bool>,
    deadline: tokio::time::Instant,
) -> Result<Result<String, &'static str>, Failure> {
    if *cancelled.borrow() {
        return Err(Failure::Cancelled);
    }
    let bound = deadline
        .checked_sub(SUMMARY_RESERVE)
        .unwrap_or_else(tokio::time::Instant::now);
    if tokio::time::Instant::now() >= bound {
        // Still check configuration before returning timeout so unconfigured runtimes report
        // `unconfigured`.
        if let Err(error) = crate::harness::one_shot::digest_model(context, cfg) {
            return Ok(Err(error.0));
        }
        return Ok(Err("timeout"));
    }
    let within = bound.saturating_duration_since(tokio::time::Instant::now());
    let mut cancel = super::routes::Cancellation::from_watch(cancelled.clone());
    let result = tokio::select! { biased;
        result = tokio::time::timeout_at(
            bound,
            crate::harness::one_shot::digest_summarise_async(
                context,
                cfg,
                usage_key,
                usage_job,
                SUMMARY_PROMPT,
                transcript,
                within,
                &mut cancel,
            ),
        ) => result,
        _ = cancelled.changed() => return Err(Failure::Cancelled),
    };
    if *cancelled.borrow() {
        return Err(Failure::Cancelled);
    }
    match result {
        Err(_elapsed) => Ok(Err("timeout")),
        Ok(Err(crate::harness::one_shot::ModelError("cancelled"))) => Err(Failure::Cancelled),
        Ok(Err(error)) => Ok(Err(error.0)),
        Ok(Ok(text)) => Ok(accept(transcript, &text)),
    }
}

/// One summary of `transcript` from the digest's model port (defaulting attribution to
/// `internal:digest` / `digest` for direct tests without a conversation key).
#[cfg(test)]
pub(crate) async fn summarise_text(
    context: &RuntimeContext,
    cfg: &Value,
    transcript: &str,
    cancelled: &mut watch::Receiver<bool>,
    deadline: tokio::time::Instant,
) -> Result<Result<String, &'static str>, Failure> {
    summarise_text_for(
        context,
        cfg,
        crate::harness::usage::DIGEST_KEY,
        crate::harness::usage::DIGEST,
        transcript,
        cancelled,
        deadline,
    )
    .await
}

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
    Ok(anchor::bounded(summary,SUMMARY_MAX_CHARS))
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
    shot.content.push(ContentPart::Binary(genai::chat::Binary::from_base64("image/png", "iVBORw0KGgo=", None)));
    let messages = vec![
        ChatMessage::user("周六去爬山".to_string()),
        ChatMessage::assistant(vec![ContentPart::Text("好".into()), ContentPart::ToolCall(call.clone())]),
        shot,
    ];
    let replayed = summary_message("摘要").content.first_text().unwrap_or_default().to_string();
    [
        SUMMARY_PROMPT.to_string(),
        replayed,
        PREVIOUS_LABEL.to_string(),
        CHAT_LABEL.to_string(),
        render(&messages,&[]).0,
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
        assert_eq!(accept("〔对方〕周六爬山", "  周六爬山。 "), Ok("周六爬山。".to_string()));
        assert_eq!(accept("〔对方〕周六爬山", "作为AI，我记得周六爬山"), Err("wording"), "new AI wording");
        assert_eq!(accept("〔对方〕周六", "这个模型记得周六"), Err("wording"), "a new model word");
        assert_eq!(accept("〔对方〕周六", "harness 记得周六"), Err("wording"), "a harness name");
        assert_eq!(
            accept("〔对方〕你是AI吗", "对方问我是不是AI"),
            Ok("对方问我是不是AI".to_string()),
            "a term the chat itself named"
        );
        assert_eq!(accept("x", " \n "), Err("empty-response"));
        let long = "长".repeat(SUMMARY_MAX_CHARS + 1);
        assert_eq!(accept("x", &long).map(|kept| kept.chars().count()), Ok(SUMMARY_MAX_CHARS));
    }

    #[test]
    fn harness_summary_refuses_full_width_and_zero_width_names_the_chat_never_used() {
        let chat = "〔对方〕周六爬山";
        assert_eq!(accept(chat, "作为ＡＩ，我记得周六爬山"), Err("wording"), "full-width AI");
        assert_eq!(accept(chat, "作为A\u{200B}I，我记得周六爬山"), Err("wording"), "AI split by a zero-width space");
        assert_eq!(accept(chat, "Ｈａｒｎｅｓｓ记得周六爬山"), Err("wording"), "full-width harness");
        assert_eq!(accept(chat, "ha\u{200B}rness 记得周六爬山"), Err("wording"), "harness split by a zero-width space");
        assert_eq!(
            accept("〔对方〕你是ＡＩ吗", "对方问我是不是AI"),
            Ok("对方问我是不是AI".to_string()),
            "a full-width term the chat itself named"
        );
    }

    #[test]
    fn harness_summary_labels_name_no_harness_model_or_ai() {
        let sample = label_sample();
        assert!(denied_terms(&sample).is_empty(), "{:?}\n{sample}", denied_terms(&sample));
        assert!(sample.contains("〔我用了 web_search〕") && sample.contains("〔图片〕"), "{sample}");
    }

    #[test]
    fn transcript_removes_owned_rules_before_filtering_older_briefings_without_a_packet() {
        let rule = crate::rules::ADMIT_AI_INSTRUCTION;
        let raw = format!("【简报节 identity】\nPRIVATE_ROLE\n【提醒】\n{rule}\n普通正文");
        let pos = raw.find(rule).unwrap();
        let prepared = prepare_round_for_transcript(vec![crate::harness::bridge_user_message(
            ChatMessage::user(raw),
            &PromptSource::Rendered {
                snapshot: false,
                briefing: true,
                history_slot: None,
                material_span: None,
                material_tracked: true,
                instruction_spans: vec![(pos, pos + rule.len())],
            },
        )])
        .unwrap();
        let shown = prepared[0].content.first_text().unwrap();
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

        let prepared_tracked =
            prepare_round_for_transcript(vec![crate::harness::bridge_user_message(
                ChatMessage::user(rendered_with_mat.clone()),
                &PromptSource::Rendered {
                    snapshot: false,
                    briefing: true,
                    history_slot: None,
                    material_span: Some(mat_span),
                    material_tracked: true,
                    instruction_spans: vec![],
                },
            )])
            .unwrap();
        let tracked_text =
            strip_protected_from_transcript_text(prepared_tracked[0].content.first_text().unwrap());
        assert!(
            !tracked_text.contains("机密记忆片段") && tracked_text.contains("用户正文第一句"),
            "tracked rendered transcript must strip Material while keeping ordinary text: {tracked_text}"
        );

        // Known-empty rendered message quoting RECALL_HEADER survives transcript preparation untouched.
        let quoted_empty = format!(
            "【本次消息快照】\n用户引用：{}\n普通正文保留",
            crate::prompt::RECALL_HEADER
        );
        let prepared_empty =
            prepare_round_for_transcript(vec![crate::harness::bridge_user_message(
                ChatMessage::user(quoted_empty.clone()),
                &PromptSource::Rendered {
                    snapshot: true,
                    briefing: true,
                    history_slot: None,
                    material_span: None,
                    material_tracked: true,
                    instruction_spans: vec![],
                },
            )])
            .unwrap();
        let empty_text =
            strip_protected_from_transcript_text(prepared_empty[0].content.first_text().unwrap());
        assert!(
            empty_text.contains("普通正文保留") && empty_text.contains(crate::prompt::RECALL_HEADER),
            "known-empty quoted text must survive handover transcript: {empty_text}"
        );

        // Legacy untracked rendered message containing RECALL_HEADER fails closed with gap (no guessed cut).
        let prepared_legacy =
            prepare_round_for_transcript(vec![crate::harness::bridge_user_message(
                ChatMessage::user(rendered_with_mat),
                &PromptSource::Rendered {
                    snapshot: false,
                    briefing: true,
                    history_slot: None,
                    material_span: None,
                    material_tracked: false,
                    instruction_spans: vec![],
                },
            )])
            .unwrap();
        let legacy_text = prepared_legacy[0].content.first_text().unwrap();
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
        let prepared = prepare_round_for_transcript(vec![chat_msg]).unwrap();
        let raw_custom = serde_json::to_string(&prepared[0]).unwrap();
        assert!(!raw_custom.contains("会话记忆片段"), "ChatPrompt.material must be cleared before transcript: {raw_custom}");
    }
}
