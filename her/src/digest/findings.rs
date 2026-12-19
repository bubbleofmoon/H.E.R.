//! Strict shared response contract. Parse the entire envelope before accepting
//! either section. Only the newly supplied participant messages can be cited.
use super::conversation::ParsedOutput;
use super::evidence::EvidenceMessage;
use super::hygiene::{ParsedCard, ParsedCardEvidence, ParsedEvent, ParsedMemory};
use super::DigestError;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;

pub(super) const JOINT:&str="下面是一段较早的聊天记录。请写第一人称连续摘要，保留约定、重要事实、时间、原始编号、未完成任务和最新更正。区分临时要求和长期偏好。只输出一个完整的 JSON 对象，summary 为摘要正文，不超过八百字。";
pub(super) const MEMORY: &str = r#"只从末尾标记的待整理原话中提取长期线索。不要引用旧摘要、说明、自己说的话或转述。不把一次性任务当作长期偏好。仅抄录可核对的独立原句，不扩写，不遗漏否定或条件。每类最多八项。只输出完整 JSON 对象，包含 memory 字段。memory 的格式为 {"complete":true,"sources":[序号],"memories":[{"seq":序号,"quote":"原句","content":"同一原句"}],"cards":[{"personId":"发言人编号","summary":"原句","evidence":[{"seq":序号,"quote":"原句"}]}],"events":[{"occurredAt":"YYYY-MM-DD","participants":["发言人编号"],"summary":"事件原文","sourceSeqs":[序号],"quote":"含日期和事件的原句"}]}。sources 必须按原顺序列出已读的全部原话序号，每个只列一次。只有全部读完后才能写 complete 为 true。没有发现也须返回三个空数组。"#;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Envelope {
    #[serde(default)]
    pub summary: Value,
    #[serde(default)]
    pub memory: Option<MemorySection>,
}

/// Deserializing the typed section before falling back to IgnoredAny also
/// rejects duplicate keys. Its failure cannot invalidate the continuation.
#[derive(Deserialize)]
#[serde(untagged)]
pub(super) enum MemorySection {
    Complete(Findings),
    Invalid(serde::de::IgnoredAny),
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Findings {
    complete: bool,
    sources: Vec<i64>,
    memories: Vec<Note>,
    cards: Vec<Card>,
    events: Vec<Event>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Note {
    seq: i64,
    quote: String,
    content: String,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Quote {
    seq: i64,
    quote: String,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Card {
    person_id: String,
    summary: String,
    evidence: Vec<Quote>,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Event {
    occurred_at: String,
    participants: Vec<String>,
    summary: String,
    source_seqs: Vec<i64>,
    quote: String,
}

fn invalid() -> DigestError {
    DigestError::Output("unsupported-claim")
}

fn original<'a>(
    messages: &'a [EvidenceMessage],
    seq: i64,
    quote: &str,
) -> Result<&'a EvidenceMessage, DigestError> {
    let message = messages.iter().find(|m| m.seq == seq).ok_or_else(invalid)?;
    if quote.is_empty()
        || quote.chars().count() > 200
        || !message.raw_text.contains(quote)
        || !crate::harness::history::anchor::visible(quote)
    {
        return Err(invalid());
    }
    Ok(message)
}

// A quote may omit a leading first-person pronoun. It cannot drop a
// qualification, a time boundary, negation or a correction in the same clause.
fn lasting(message: &EvidenceMessage, quote: &str, claim: &str) -> bool {
    quote == claim
        && message
            .raw_text
            .split(['。', '！', '？', '\n', ';', '；', '.', '!', '?'])
            .map(str::trim)
            .any(|part| part == claim || part.strip_prefix('我') == Some(claim))
        && ![
            "这次",
            "这回",
            "本次",
            "暂时",
            "仅限",
            "就这一次",
            "this time",
            "for now",
            "only today",
        ]
        .iter()
        .any(|term| claim.to_lowercase().contains(term))
}

impl Findings {
    pub fn has_cards(&self) -> bool {
        !self.cards.is_empty()
    }
    pub fn empty() -> Self {
        Self {
            complete: true,
            sources: vec![],
            memories: vec![],
            cards: vec![],
            events: vec![],
        }
    }

    pub fn verify(&self, messages: &[EvidenceMessage]) -> Result<ParsedOutput, DigestError> {
        if !self.complete
            || !self
                .sources
                .iter()
                .copied()
                .eq(messages.iter().map(|m| m.seq))
            || self
                .memories
                .len()
                .max(self.cards.len())
                .max(self.events.len())
                > 8
        {
            return Err(DigestError::Output("incomplete-memory"));
        }
        let mut parsed = ParsedOutput {
            memories: vec![],
            cards: vec![],
            events: vec![],
        };
        let mut notes = HashSet::new();
        for note in &self.memories {
            let source = original(messages, note.seq, &note.quote)?;
            if !lasting(source, &note.quote, &note.content)
                || !notes.insert((note.seq, &note.quote))
            {
                return Err(invalid());
            }
            parsed.memories.push(ParsedMemory {
                subject: Some(source.person_id.clone()),
                content: note.content.clone(),
                source_seqs: vec![note.seq],
                quote: Some(note.quote.clone()),
                scope: None,
                supersedes: vec![],
            });
        }
        let mut people = HashSet::new();
        for card in &self.cards {
            let mut evidence = Vec::new();
            if !people.insert(&card.person_id)
                || card.person_id.is_empty()
                || card.evidence.is_empty()
                || card.evidence.len() > 8
                || !card
                    .summary
                    .lines()
                    .eq(card.evidence.iter().map(|ev| ev.quote.as_str()))
            {
                return Err(invalid());
            }
            for item in &card.evidence {
                let source = original(messages, item.seq, &item.quote)?;
                if card.person_id != source.person_id || !lasting(source, &item.quote, &item.quote)
                {
                    return Err(invalid());
                }
                evidence.push(ParsedCardEvidence {
                    seq: item.seq,
                    quote: item.quote.clone(),
                    scope: None,
                    conversation: None,
                });
            }
            parsed.cards.push(ParsedCard {
                person_id: card.person_id.clone(),
                summary: card.summary.clone(),
                evidence,
                scope: None,
                supersedes: vec![],
                notes: vec![],
            });
        }
        let mut events = HashSet::new();
        for event in &self.events {
            if event.summary.is_empty()
                || event.summary.chars().count() > 200
                || !event.quote.contains(&event.occurred_at)
                || !(event.summary == event.quote
                    || event
                        .quote
                        .strip_prefix(&event.occurred_at)
                        .is_some_and(|rest| {
                            rest.trim_start_matches([' ', '：', ':']) == event.summary
                        }))
                || event
                    .occurred_at
                    .parse::<jiff::civil::Date>()
                    .map(|d| d.to_string())
                    .ok()
                    .as_ref()
                    != Some(&event.occurred_at)
                || event.source_seqs.is_empty()
                || event.source_seqs.len() > 8
                || !events.insert((&event.source_seqs, &event.quote))
            {
                return Err(invalid());
            }
            let mut participants = HashSet::new();
            for &seq in &event.source_seqs {
                let source = original(messages, seq, &event.quote)?;
                if !source
                    .raw_text
                    .split(['。', '！', '？', '\n', ';', '；', '.', '!', '?'])
                    .any(|line| line.trim() == event.quote)
                {
                    return Err(invalid());
                }
                participants.insert(&source.person_id);
            }
            if event
                .participants
                .iter()
                .any(|id| !participants.contains(id))
            {
                return Err(invalid());
            }
            parsed.events.push(ParsedEvent {
                occurred_at: event.occurred_at.clone(),
                participants: event.participants.clone(),
                summary: event.summary.clone(),
                source_seqs: event.source_seqs.clone(),
                quote: Some(event.quote.clone()),
                scope: None,
            });
        }
        Ok(parsed)
    }
}
