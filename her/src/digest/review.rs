//! One stream at a time. A simulation position, a journal row, a reply event
//! and a Verbatim sequence are different coordinates even if their numbers match.
use super::evidence::{self, EvidenceMessage};
use super::{DigestError, Limits};
use crate::harness::handover::Plan;
use crate::harness::history::anchor::visible;
use crate::harness::store::{
    self,
    extraction::{digest, Binding},
    preparation::Sharing,
    verbatim::read::{Anchor, Message, Reader},
};
use crate::memory::DigestCursor;
use crate::runtime::RuntimeContext;
use her_memory::DigestReceipt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

const PAGE: usize = 2_000;
// Leave room in the durable packet for the binding and verified model result.
const REVIEW_BYTES: usize = 64 * 1024;

#[derive(Serialize, Deserialize)]
pub(super) struct Review {
    pub space: String,
    pub expected: i64,
    pub through: i64,
    pub from: (i64, i64),
    pub replies: (i64, i64),
    pub receipts: Vec<DigestReceipt>,
    pub anchors: Vec<Anchor>,
}

pub(super) struct Reading {
    pub review: Review,
    pub input: String,
    pub joint: bool,
}

struct Row {
    receipt: DigestReceipt,
    message: Option<Message>,
    reply: Option<String>,
}

fn identity(key: &str, binding: &Binding, message: &Message) -> String {
    digest(
        json!([
            key,
            binding.clear,
            message.anchor(),
            message.sender_id,
            message.direction,
            message.text
        ])
        .to_string(),
    )
}

impl Row {
    fn gap(key: &str, binding: &Binding, space: &str, position: i64, reason: &str) -> Self {
        Self {
            receipt: DigestReceipt {
                identity: digest(json!([key, binding.clear, space, position, reason]).to_string()),
                original: None,
                position,
                reply_ms: None,
                gap: Some(reason.into()),
            },
            message: None,
            reply: None,
        }
    }

    fn evidence(
        key: &str,
        binding: &Binding,
        reader: &Reader<'_>,
        space: &str,
        position: i64,
        original: Option<Message>,
        eligible: bool,
    ) -> Result<Self, String> {
        let Some(message) = original else {
            return Ok(Self::gap(
                key,
                binding,
                space,
                position,
                "original-unavailable",
            ));
        };
        if evidence::quoted_context(&message.text) {
            return Ok(Self::gap(key, binding, space, position, "quoted-context"));
        }
        if !eligible || !visible(&message.text) || reader.excluded(message.seq)? {
            return Ok(Self::gap(key, binding, space, position, "ineligible"));
        }
        Ok(Self {
            receipt: DigestReceipt {
                identity: identity(key, binding, &message),
                original: Some(message.seq),
                position,
                reply_ms: None,
                gap: None,
            },
            message: Some(message),
            reply: None,
        })
    }

    fn present(&self, plan: &Plan) -> bool {
        if let Some(original) = &self.message {
            // The typed anchor establishes identity. Also refuse an input
            // where this version's full text could not be represented.
            return plan.anchors.contains(&original.anchor())
                && (plan.text.contains(&original.text)
                    || plan.text.contains(&json!(original.text).to_string()));
        }
        self.reply.as_ref().is_some_and(|reply| {
            visible(reply)
                && plan.replies.contains(&self.receipt.position)
                && plan.text.contains(&format!("〔我〕{reply}"))
        })
    }
}

fn original_line(original: &Message, joint: bool) -> String {
    let sender = original.sender_id.as_deref().unwrap_or(&original.sender);
    if joint {
        format!("\n#{} {}", original.seq, sender)
    } else {
        format!("\n#{} {}：{}", original.seq, sender, original.text)
    }
}

fn social(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    binding: &Binding,
    reader: &Reader<'_>,
    after: i64,
) -> Result<Vec<Row>, String> {
    let state = context.read_social_state()?;
    let rows = state["conversations"][key]["recentMessages"]
        .as_array()
        .into_iter()
        .flatten();
    let mut previous = after;
    let mut output = Vec::new();
    for row in rows {
        let Some(position) = row["seq"].as_i64().filter(|s| *s > after) else {
            continue;
        };
        if position <= previous {
            return Err("unordered simulation messages".into());
        }
        if position > previous + 1 {
            output.push(Row::gap(
                key,
                binding,
                "msg",
                position - 1,
                "projection-unavailable",
            ));
        }
        previous = position;
        if row["isSelf"] == true {
            output.push(Row::gap(key, binding, "msg", position, "own-message"));
            continue;
        }
        let original = match row["inboundKey"].as_str() {
            Some(id) => reader.inbound(id)?.filter(|m| m.seq == position),
            None => None,
        };
        let rendered = crate::voice_stt::render_message_with_cfg(cfg, row);
        let plain = rendered["plain"]
            .as_str()
            .or_else(|| rendered["text"].as_str())
            .unwrap_or("");
        let owner = row["isOwner"] == true
            || crate::config::owner_id(cfg)
                .is_some_and(|id| row["userId"].as_str() == Some(id.as_str()));
        let eligible = !plain.trim().is_empty() && !evidence::is_command(plain, owner);
        output.push(Row::evidence(
            key, binding, reader, "msg", position, original, eligible,
        )?);
    }
    Ok(output)
}

fn journal(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    binding: &Binding,
    reader: &Reader<'_>,
    cursor: DigestCursor,
) -> Result<Vec<Row>, String> {
    let db = crate::inbound::Journal::open(context)?;
    let rows = db.digest_positions(key, cursor.through, PAGE + 1)?;
    let Some(first) = rows.first() else {
        return Ok(Vec::new());
    };
    let owner = crate::config::owner_id(cfg)
        .map(|id| id.as_str().to_string())
        .unwrap_or_default();
    let mut out = Vec::new();
    let mut stop = None;
    let start = if cursor.replies_ms > 0 {
        (cursor.replies_ms, cursor.replies_seq)
    } else {
        (first.3.saturating_sub(1), i64::MAX)
    };
    for (index, (position, event, stage, time, raw)) in rows.into_iter().enumerate() {
        if index == PAGE || matches!(stage.as_str(), "received" | "processing") {
            stop = Some(time);
            break;
        }
        let eligible = matches!(stage.as_str(), "handled" | "backfilled")
            && evidence::journal_rendered(&raw, &owner, position, &Value::Null, None, cfg)
                .is_some();
        let original = reader.inbound(&event)?;
        out.push(Row::evidence(
            key, binding, reader, "inbound", position, original, eligible,
        )?);
    }
    // Replies are context for a completed exchange. They carry no authority
    // for a participant's claims. Their order is (created_ms,event sequence).
    let Some(epoch) = binding.generation.as_deref() else {
        return Ok(out);
    };
    for (at, seq, text) in store::reply_page(context, key, start, Some(epoch), PAGE as i64)? {
        if stop.is_some_and(|limit| at >= limit) {
            break;
        }
        let reply = reader.visible(&text);
        let id = digest(json!([key, binding.clear, "reply", at, seq]).to_string());
        out.push(Row {
            receipt: DigestReceipt {
                identity: id,
                original: None,
                position: seq,
                reply_ms: Some(at),
                gap: None,
            },
            message: None,
            reply: Some(reply),
        });
    }
    Ok(out)
}

impl Review {
    /// Reopen every original and verify the same version before using either a
    /// model result or an unacknowledged receipt after restart.
    pub fn messages(
        &self,
        context: &RuntimeContext,
        cfg: &Value,
        key: &str,
        binding: &Binding,
    ) -> Result<Vec<EvidenceMessage>, DigestError> {
        let view = crate::model_view::with_blacklist_checked(context, cfg)
            .map_err(|_| DigestError::Evidence)?;
        let reader = Reader::open(context, key, &view).map_err(|_| DigestError::Evidence)?;
        let records = reader
            .pinned(&self.anchors)
            .map_err(|_| DigestError::Evidence)?
            .messages;
        if records.len() != self.anchors.len() {
            return Err(DigestError::Output("source-unavailable"));
        }
        let mut messages = Vec::new();
        for item in records {
            let id = identity(key, binding, &item);
            if !self
                .receipts
                .iter()
                .any(|r| r.identity == id && r.original == Some(item.seq))
                || reader
                    .excluded(item.seq)
                    .map_err(|_| DigestError::Evidence)?
            {
                return Err(DigestError::Output("source-unavailable"));
            }
            messages.push(EvidenceMessage {
                seq: item.seq,
                person_id: item.sender_id.unwrap_or_default(),
                speaker: item.sender,
                raw_text: item.text,
                time_ms: Some(item.at_ms),
                message_id: item.message_id,
            });
        }
        Ok(messages)
    }
}

pub(super) fn read(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    binding: &Binding,
    plan: Option<&Plan>,
    limits: &Limits,
    scheduled: bool,
) -> Result<(Option<Reading>, Sharing), DigestError> {
    let space = evidence::space(context).map_err(|_| DigestError::Evidence)?;
    // Each store phase ends before switching to another database.
    let memory = || crate::memory::open_store(context, cfg).map_err(|_| DigestError::Storage);
    let cursor = memory()?
        .for_reader(key)
        .digest_cursor(space)
        .map_err(|_| DigestError::Storage)?
        .unwrap_or_default();
    let last = cursor.digested_at.max(cursor.failed_at);
    if last > 0 && crate::social_state::now_ms() - last < limits.min_interval_ms {
        return Ok((None, Sharing::Separate));
    }
    let view = crate::model_view::with_blacklist_checked(context, cfg)
        .map_err(|_| DigestError::Evidence)?;
    let reader = Reader::open(context, key, &view).map_err(|_| DigestError::Evidence)?;
    let mut rows = if space == "msg" {
        social(context, cfg, key, binding, &reader, cursor.through)
    } else {
        journal(context, cfg, key, binding, &reader, cursor)
    }
    .map_err(|_| DigestError::Evidence)?;
    if rows.is_empty() {
        return Ok((None, Sharing::NoOverlap));
    }
    let credentials = reader.into_credentials();
    let filter = |text: &str| {
        crate::model_view::strip_from_model_text(&credentials.mask_for_view(text, &view), &view)
    };
    for row in &mut rows {
        if row.message.as_ref().is_some_and(|original| {
            let line = original_line(original, false);
            filter(&line) != line
        }) {
            // This row fails in isolation. A different batch cannot expose its
            // standard rendering, so it can advance only as an ineligible gap.
            *row = Row::gap(key, binding, space, row.receipt.position, "ineligible");
        }
    }
    let ids: Vec<_> = rows.iter().map(|r| r.receipt.identity.clone()).collect();
    let seen = memory()?
        .for_reader(key)
        .digest_seen(&ids)
        .map_err(|_| DigestError::Storage)?;
    let count = rows
        .iter()
        .zip(&seen)
        .filter(|(row, seen)| !**seen && row.message.is_some())
        .count();
    if count > 0 && count < limits.min_messages {
        return Ok((None, Sharing::Separate));
    }
    let max = crate::settings::DIGEST_MAX_INPUT_CHARS.integer(cfg) as usize;
    let (joint, mut reason) = match plan.filter(|p| p.scoped) {
        None => (None, Sharing::Separate),
        Some(p) if p.text.chars().count() >= max => (None, Sharing::DigestBudget),
        Some(p)
            if rows
                .iter()
                .zip(&seen)
                .any(|(r, seen)| !seen && r.message.is_some() && r.present(p)) =>
        {
            (Some(p), Sharing::Shared)
        }
        Some(_) => (None, Sharing::NoOverlap),
    };
    let from = (cursor.replies_ms, cursor.replies_seq);
    let select = |input, plan: Option<&Plan>| {
        assemble(
            Reading {
                review: Review {
                    space: space.into(),
                    expected: cursor.through,
                    through: cursor.through,
                    from,
                    replies: from,
                    receipts: Vec::new(),
                    anchors: Vec::new(),
                },
                input,
                joint: plan.is_some(),
            },
            rows.iter().zip(seen.iter().copied()),
            plan,
            max,
            filter,
        )
    };
    if let Some(plan) = joint {
        let input = format!("{}\n【仅整理这些原话】", plan.text);
        if filter(&input) == input {
            let (batch, _) = select(input, Some(plan))?;
            if !batch.review.anchors.is_empty() {
                return Ok((Some(batch), reason));
            }
        }
        reason = Sharing::DigestBudget;
    }
    if !scheduled {
        return Ok((None, reason));
    }
    let mut title = filter("【待整理的原话】");
    if let Some(original) = rows
        .iter()
        .zip(&seen)
        .find_map(|(row, seen)| (!seen).then_some(row.message.as_ref()).flatten())
    {
        let first = format!("{title}{}", original_line(original, false));
        if filter(&first) != first {
            // The title supplies no evidence and cannot block an otherwise visible original.
            title.clear();
        }
    }
    let (mut batch, review_full) = select(title, None)?;
    let review = &mut batch.review;
    if review.anchors.is_empty() {
        if count > 0 && !review_full {
            return Ok((None, Sharing::DigestBudget));
        }
        review.replies = review.from;
        review.receipts.retain(|r| r.reply_ms.is_none());
        if review.through == review.expected {
            return Ok((None, Sharing::NoOverlap));
        }
    }
    Ok((Some(batch), reason))
}

fn assemble<'a>(
    mut batch: Reading,
    rows: impl Iterator<Item = (&'a Row, bool)>,
    joint: Option<&Plan>,
    max: usize,
    filter: impl Fn(&str) -> String,
) -> Result<(Reading, bool), DigestError> {
    let Reading { review, input, .. } = &mut batch;
    let token_limit = handover_limit(joint);
    // Reserve the enclosing fields and the eventual widths of the cursor numbers.
    let mut bytes = 256;
    let mut review_full = false;
    let mut open = true;
    let mut replies_open = true;
    for (row, seen) in rows {
        let mut handled = seen;
        let reply = row.receipt.reply_ms;
        if !seen
            && row.reply.as_deref().is_none_or(visible)
            && (row.receipt.gap.is_some() || joint.is_none_or(|p| row.present(p)))
        {
            let at = input.len();
            if let Some(original) = &row.message {
                input.push_str(&original_line(original, joint.is_some()));
            } else if let Some(text) = &row.reply {
                if joint.is_none() {
                    input.push_str(&format!("\n我：{text}"));
                }
            }
            // Keep the accepted prefix and its evidence intact. A newly
            // composed match can span the label, this row or an earlier row.
            if input.len() != at && filter(input) != *input {
                input.truncate(at);
            } else if input.len() != at
                && (input.chars().count() > max
                    || crate::harness::budget::text_tokens(input) > token_limit)
            {
                input.truncate(at);
                if review.anchors.is_empty() && row.message.is_some() && joint.is_none() {
                    return Err(DigestError::Output("oversized-original"));
                }
                if joint.is_none() && row.message.is_some() {
                    break;
                }
            } else {
                let anchor = row.message.as_ref().map(Message::anchor);
                let record_bytes = serde_json::to_vec(&(&row.receipt, &anchor))
                    .map_err(|_| DigestError::Storage)?
                    .len();
                if bytes + record_bytes > REVIEW_BYTES {
                    input.truncate(at);
                    if review.receipts.is_empty() {
                        return Err(DigestError::Output("oversized-original"));
                    }
                    review_full = true;
                    break;
                }
                bytes += record_bytes;
                handled = true;
                review.anchors.extend(anchor);
                review.receipts.push(row.receipt.clone());
            }
        }
        if let Some(at) = reply {
            replies_open &= handled;
            if replies_open {
                review.replies = (at, row.receipt.position);
            }
        } else {
            open &= handled;
            if open {
                review.through = row.receipt.position;
            }
        }
    }
    Ok((batch, review_full))
}

fn handover_limit(joint: Option<&Plan>) -> u64 {
    if joint.is_some() {
        crate::harness::handover::SUMMARY_INPUT_TOKENS
    } else {
        u64::MAX
    }
}
