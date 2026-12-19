//! A summary can cite only complete message pieces that survived the
//! model view and both transcript cuts. A stored event cursor has no role here.
use super::{Anchor, Reader};
use crate::harness::{store::verbatim, PromptSource, PROMPT_SOURCE_TYPE};
use crate::runtime::RuntimeContext;
use genai::chat::{ChatMessage, ContentPart};
use rusqlite::Transaction;
use serde_json::Value;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct Piece {
    pub anchor: Anchor,
    location: Location,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
enum Location {
    Chat,
    Projection { field: String, index: usize },
    Lookup,
    Detail,
}

/// Called only for new typed bridge messages, inside their admission
/// transaction. Never recover anchors by parsing an old prompt or prose.
pub(crate) fn capture(
    tx: &Transaction<'_>,
    turn: &str,
    message: &ChatMessage,
) -> Result<Vec<Piece>, String> {
    let mut pieces = Vec::new();
    let packet = match message.content.iter().last() {
        Some(ContentPart::Custom(meta)) if meta.typ() == Some(PROMPT_SOURCE_TYPE) => {
            match serde_json::from_value(meta.data["source"].clone())
                .map_err(|_| "invalid prompt source")?
            {
                PromptSource::Chat(prompt) => {
                    if let Some(identity) = prompt.inbound_receipt {
                        if let Some(anchor) =
                            verbatim::anchor_for(tx, turn, None, Some(identity), None)?
                        {
                            pieces.push(Piece {
                                anchor,
                                location: Location::Chat,
                            });
                        }
                    }
                    return Ok(pieces);
                }
                PromptSource::Rendered {
                    snapshot: true,
                    briefing: true,
                    ..
                } => {
                    let Some((_, packet, _)) = message
                        .content
                        .first_text()
                        .and_then(crate::model_view::snapshot_packet)
                    else {
                        return Ok(pieces);
                    };
                    packet
                }
                _ => return Ok(pieces),
            }
        }
        _ => {
            let Some(response) = message.content.iter().find_map(|part| {
                if let ContentPart::ToolResponse(r) = part {
                    Some(r)
                } else {
                    None
                }
            }) else {
                return Ok(pieces);
            };
            let name = response.fn_name.as_deref().unwrap_or_default();
            if !matches!(
                name,
                "history_lookup"
                    | "qq_get_message_detail"
                    | "qq_get_unread_messages"
                    | "qq_get_recent_messages"
                    | "qq_get_my_recent_messages"
                    | "qq_wait_for_messages"
                    | "qq_send_message"
                    | "qq_send_burst"
            ) {
                return Ok(pieces);
            }
            let Some(block) = serde_json::from_str::<Value>(&response.content)
                .ok()
                .filter(|v| v["isError"] != true)
            else {
                return Ok(pieces);
            };
            let binding = &block["_meta"]["herHistory"];
            if name == "history_lookup" {
                if let Some(links) = binding["anchors"].as_array() {
                    for link in links {
                        let anchor = serde_json::from_value(link.clone())
                            .map_err(|_| "invalid history receipt")?;
                        pieces.push(Piece {
                            anchor,
                            location: Location::Lookup,
                        });
                    }
                }
                return Ok(pieces);
            }
            if name == "qq_get_message_detail" {
                if let Some(link) = binding.get("detail") {
                    let anchor = serde_json::from_value(link.clone())
                        .map_err(|_| "invalid detail receipt")?;
                    pieces.push(Piece {
                        anchor,
                        location: Location::Detail,
                    });
                }
                return Ok(pieces);
            }
            let Some(packet) = tool_packet(&block) else {
                return Ok(pieces);
            };
            packet
        }
    };
    for field in ["messages", "recent", "newMessages"] {
        let Some(rows) = packet[field].as_array() else {
            continue;
        };
        for (index, row) in rows.iter().enumerate() {
            let Some(seq) = row["seq"].as_i64().filter(|s| *s > 0) else {
                continue;
            };
            let identity = row["inboundKey"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(verbatim::inbound_receipt);
            let outbound = row["messageId"].as_str().filter(|_| row["isSelf"] == true);
            if identity.is_none() && outbound.is_none() {
                continue;
            }
            if let Some(anchor) = verbatim::anchor_for(tx, turn, Some(seq), identity, outbound)? {
                pieces.push(Piece {
                    anchor,
                    location: Location::Projection {
                        field: field.into(),
                        index,
                    },
                });
            }
        }
    }
    Ok(pieces)
}

/// Keep packet indices stable so subsequent visibility checks still refer to
/// the exact saved item. An uncaptured or foreign projected row contributes
/// neither text nor a new reference.
pub(crate) fn scope_packet(
    packet: &mut Value,
    pieces: &[Piece],
    retained: &std::collections::HashSet<&str>,
) {
    for field in ["messages", "recent", "newMessages"] {
        if let Some(rows) = packet[field].as_array_mut() {
            for (index, row) in rows.iter_mut().enumerate() {
                let owned=pieces.iter().any(|piece| {
                    matches!(&piece.location,Location::Projection{field:name,index:i} if name==field && *i==index)
                        && row["seq"]==piece.anchor.seq
                        && retained.contains(piece.anchor.source.as_str())
                });
                if !owned {
                    *row = Value::Null;
                }
            }
        }
    }
}

fn tool_packet(block: &Value) -> Option<Value> {
    serde_json::from_str(block["content"][0]["text"].as_str()?).ok()
}

pub(crate) fn visible(text: &str) -> bool {
    !text
        .replace(crate::model_view::REDACTION, "")
        .replace("[REDACTED]", "")
        .replace("***", "")
        .trim()
        .is_empty()
}

/// Byte offsets of delivered pieces within the rendered transcript. Match a
/// whole structured item, including its sequence, never a quotation of its text.
pub(crate) fn positions(
    links: &[Piece],
    text: &str,
    tool: bool,
    retained: usize,
    offset: usize,
    positions: &mut Vec<(std::ops::Range<usize>, Anchor)>,
) {
    if links.is_empty() {
        return;
    }
    if let [Piece {
        anchor,
        location: Location::Chat,
    }] = links
    {
        if !tool && visible(text) {
            positions.push((offset..offset + text.len(), anchor.clone()));
        }
        return;
    }
    let packet = if tool {
        serde_json::from_str::<Value>(text)
            .ok()
            .and_then(|block| tool_packet(&block))
    } else {
        crate::model_view::snapshot_packet(text).map(|(_, packet, _)| packet)
    };
    let Some(packet) = packet else {
        return;
    };
    for piece in links {
        let row = match &piece.location {
            Location::Chat => continue,
            Location::Projection { field, index } => &packet[field][*index],
            Location::Detail => &packet["info"],
            Location::Lookup => {
                let Some(row) = packet["messages"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|m| m["seq"] == piece.anchor.seq)
                else {
                    continue;
                };
                row
            }
        };
        if row["seq"] != piece.anchor.seq || !row["text"].as_str().is_some_and(visible) {
            continue;
        }
        let mut encoded = row.to_string();
        if tool {
            let quoted = Value::String(encoded).to_string();
            encoded = quoted[1..quoted.len() - 1].to_owned();
        }
        if let Some(start) = text
            .find(&encoded)
            .filter(|i| *i + encoded.len() <= retained)
        {
            let start = offset + start;
            positions.push((start..start + encoded.len(), piece.anchor.clone()));
        }
    }
}

/// Verify both opaque identity and visible source at use, including after
/// retention or full restore. Sort by sequence to form disjoint runs.
pub(crate) fn available(
    context: &RuntimeContext,
    key: &str,
    cfg: &Value,
    links: &[Anchor],
) -> Result<Vec<Anchor>, String> {
    let view = crate::model_view::with_blacklist_checked(context, cfg)?;
    available_with_view(context, key, &view, links)
}

/// Same check using an already-merged blacklist snapshot from the caller's projection phase.
pub(crate) fn available_with_view(
    context: &RuntimeContext,
    key: &str,
    view: &Value,
    links: &[Anchor],
) -> Result<Vec<Anchor>, String> {
    available_with_view_within(context, key, view, links, None)
}

/// Deadline-bounded anchor availability check against `conversations.db`.
pub(crate) fn available_with_view_within(
    context: &RuntimeContext,
    key: &str,
    view: &Value,
    links: &[Anchor],
    deadline: Option<std::time::Instant>,
) -> Result<Vec<Anchor>, String> {
    if links.is_empty() {
        return Ok(Vec::new());
    }
    let window = Reader::open_within(context, key, view, deadline)?
        .pinned_within(links, deadline)?;
    Ok(visible_links(window))
}

pub(crate) fn visible_links(window: super::Window) -> Vec<Anchor> {
    let mut refs: Vec<_> = window
        .messages
        .iter()
        .filter(|m| visible(&m.text))
        .map(|m| m.anchor())
        .collect();
    refs.sort_by_key(|link| link.seq);
    refs.dedup_by_key(|link| link.seq);
    refs
}

/// A gap always starts a new run. Use source dates, including when system
/// processing happens much later or delivery order differs from source time.
pub(crate) fn header(links: &[Anchor], cfg: &Value, limit: usize) -> String {
    let zone = crate::local_time::configured_zone(cfg);
    let mut runs = Vec::new();
    let mut count = 0;
    for run in links.chunk_by(|a, b| a.seq.checked_add(1) == Some(b.seq)) {
        let first = &run[0];
        let last = &run[run.len() - 1];
        let date = |at_ms| crate::local_time::at(at_ms, &zone).date();
        let mut low = date(first.at_ms);
        let mut high = low;
        for link in run {
            let day = date(link.at_ms);
            low = low.min(day);
            high = high.max(day);
        }
        let dates = if low == high {
            low.to_string()
        } else {
            format!("{low}–{high}")
        };
        let part = format!("〔记录 #{}–#{}｜{dates}〕", first.seq, last.seq);
        count += part.chars().count();
        if count > limit {
            runs.push("〔部分记录已省略〕".to_owned());
            break;
        }
        runs.push(part);
    }
    runs.concat()
}

/// The bridge alone writes the record header. Treat the entire decimal as
/// one candidate before limiting length. Digits in pasted input grant no access.
pub(crate) fn citations(orig_text: &str, links: &[Anchor]) -> String {
    let (atom_ranges, _) = crate::model_view::model_text_exclusions(orig_text);
    let mut text = orig_text;
    let mut clean = String::new();
    while let Some(pos) = text.find(['〔', '#', '＃']) {
        let abs = orig_text.len() - text.len() + pos;
        if let Some(&(_, atom_end)) = atom_ranges.iter().find(|&&(s, e)| abs >= s && abs < e) {
            let rel_end = atom_end - (orig_text.len() - text.len());
            clean.push_str(&text[..rel_end]);
            text = &text[rel_end..];
            continue;
        }
        clean.push_str(&text[..pos]);
        text = &text[pos..];
        if let Some(rest) = text.strip_prefix('〔') {
            if rest.trim_start().starts_with("记录") {
                text = rest
                    .find(['〕', '\n'])
                    .map(|i| rest[i..].trim_start_matches('〕'))
                    .unwrap_or("");
                if !clean.is_empty()
                    && !clean.ends_with(char::is_whitespace)
                    && !text.is_empty()
                    && !text.starts_with(char::is_whitespace)
                {
                    clean.push(' ');
                }
            } else {
                clean.push('〔');
                text = rest;
            }
            continue;
        }
        let hash = if text.starts_with('#') { '#' } else { '＃' };
        text = &text[hash.len_utf8()..];
        let end = text.find(|c: char| !c.is_numeric()).unwrap_or(text.len());
        let number = &text[..end];
        if number.is_empty() {
            clean.push(hash);
        } else if number
            .parse::<i64>()
            .is_ok_and(|n| n.to_string() == number && links.iter().any(|link| link.seq == n))
        {
            clean.push('#');
            clean.push_str(number);
        } else {
            clean.push_str("〔编号不可用〕");
        }
        text = &text[end..];
        // A model can cite two genuine rows on either side of a gap.
        // Only the bridge may turn adjacent citations into a range.
        if !number.is_empty() {
            let rest = text.trim_start();
            if let Some(next) = rest.strip_prefix(['–', '—', '-', '−', '至', '到', '~', '～'])
            {
                let next = next.trim_start();
                if next.starts_with(['#', '＃']) {
                    clean.push('、');
                    text = next;
                } else if next.starts_with(char::is_numeric) {
                    clean.push_str("、〔编号不可用〕");
                    text = next.trim_start_matches(char::is_numeric);
                }
            }
        }
    }
    clean.push_str(text);
    clean.trim().to_owned()
}

pub(crate) fn summary(text: &str, links: &[Anchor], cfg: &Value, missing: bool) -> String {
    let mut caption = header(links, cfg, 320);
    if missing {
        caption.push_str(if links.is_empty() {
            "〔原文不可用〕"
        } else {
            "〔部分原文不可用〕"
        });
    }
    let clean = citations(text, links);
    let clean = clean
        .trim_start_matches("〔部分记录已省略〕")
        .trim_start_matches("〔部分原文不可用〕")
        .trim_start_matches("〔原文不可用〕")
        .trim_start();
    let text = if caption.is_empty() {
        clean.to_owned()
    } else {
        format!("{caption}\n{clean}")
    };
    bounded(&text, crate::harness::handover::SUMMARY_MAX_CHARS)
}

/// Taking a raw prefix could convert #123 into a valid but unrelated #12.
pub(crate) fn bounded(text: &str, limit: usize) -> String {
    let Some((end, next)) = text.char_indices().nth(limit) else {
        return text.to_owned();
    };
    let prefix = &text[..end];
    if next.is_numeric() {
        if let Some(hash) = prefix.rfind(['#', '＃']) {
            if prefix[hash..].chars().skip(1).all(char::is_numeric) {
                return prefix[..hash].trim_end().to_owned();
            }
        }
    }
    prefix.to_owned()
}

/// Apply blacklist + session-token redaction while keeping `#<digits>` / `＃<digits>`
/// citations indivisible: any redaction intersecting a citation invalidates the entire
/// citation as `〔编号不可用〕` instead of leaving a truncated digit prefix (e.g. `#12***`).
pub(crate) fn redact_preserving_citations(
    text: &str,
    view: &Value,
    tokens: &[String],
) -> String {
    let (atom_ranges, open_ranges) = crate::model_view::model_text_exclusions(text);
    let mut citations = Vec::new();
    let mut search = 0;
    while let Some(rel) = text[search..].find(['#', '＃']) {
        let start = search + rel;
        if atom_ranges.iter().any(|&(s, e)| start >= s && start < e) {
            search = start + text[start..].chars().next().map_or(1, char::len_utf8);
            continue;
        }
        let hash = if text[start..].starts_with('#') { '#' } else { '＃' };
        let after_hash = start + hash.len_utf8();
        let digits_len = text[after_hash..]
            .find(|c: char| !c.is_numeric())
            .unwrap_or(text.len() - after_hash);
        if digits_len > 0 {
            let end = after_hash + digits_len;
            citations.push((start, end));
            search = end;
        } else {
            search = after_hash;
        }
    }
    if citations.is_empty() {
        return crate::model_view::redact_tokens_then_blacklist(text, view, tokens);
    }

    let token_ranges = crate::activity::session_token_ranges(text, tokens);
    let mut blacklist_ranges = Vec::new();
    if let Some(items) = view
        .pointer("/socialV2/context/stripFromModelText")
        .and_then(Value::as_array)
    {
        for item in items.iter().filter_map(Value::as_str).filter(|s| !s.is_empty()) {
            for (s, _) in text.match_indices(item) {
                let e = s + item.len();
                let protected_atom = atom_ranges.iter().any(|&(as_, ae)| s < ae && e > as_);
                let protected_open = open_ranges.iter().any(|&(os, oe)| s >= os && e <= oe);
                if !protected_atom && !protected_open {
                    blacklist_ranges.push((s, e));
                }
            }
        }
    }

    let mut cut_spans: Vec<(usize, usize, &'static str)> = Vec::new();
    for &(cs, ce) in &citations {
        let hit = token_ranges.iter().any(|&(ts, te)| ts < ce && te > cs)
            || blacklist_ranges.iter().any(|&(bs, be)| bs < ce && be > cs);
        cut_spans.push((cs, ce, if hit { "〔编号不可用〕" } else { "" }));
    }
    for &(ts, te) in &token_ranges {
        let mut cursor = ts;
        for &(cs, ce) in &citations {
            if ce <= cursor || cs >= te {
                continue;
            }
            if cursor < cs {
                cut_spans.push((cursor, cs, "***"));
            }
            cursor = cursor.max(ce);
        }
        if cursor < te {
            cut_spans.push((cursor, te, "***"));
        }
    }
    for &(bs, be) in &blacklist_ranges {
        if !citations.iter().any(|&(cs, ce)| bs < ce && be > cs) {
            continue;
        }
        let mut excluded: Vec<(usize, usize)> = citations
            .iter()
            .copied()
            .chain(token_ranges.iter().copied())
            .filter(|&(xs, xe)| xs < be && xe > bs)
            .collect();
        excluded.sort_unstable();
        let mut cursor = bs;
        for (xs, xe) in excluded {
            if cursor < xs {
                cut_spans.push((cursor, xs.min(be), crate::model_view::REDACTION));
            }
            cursor = cursor.max(xe);
        }
        if cursor < be {
            cut_spans.push((cursor, be, crate::model_view::REDACTION));
        }
    }
    cut_spans.sort_by_key(|&(s, e, label)| {
        let prio = if label == "〔编号不可用〕" {
            0u8
        } else if label == "***" {
            1
        } else if label.is_empty() {
            2
        } else {
            3
        };
        (s, prio, e)
    });

    let redact_gap =
        |slice: &str| crate::model_view::redact_tokens_then_blacklist(slice, view, tokens);
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    for (s, e, label) in cut_spans {
        if e <= pos {
            continue;
        }
        let s = s.max(pos);
        if s >= e {
            continue;
        }
        if pos < s {
            out.push_str(&redact_gap(&text[pos..s]));
        }
        if label.is_empty() {
            out.push_str(&text[s..e]);
        } else {
            out.push_str(label);
        }
        pos = e;
    }
    if pos < text.len() {
        out.push_str(&redact_gap(&text[pos..]));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::redact_preserving_citations;
    use serde_json::json;

    #[test]
    fn redact_preserving_citations_keeps_expression_atoms_intact() {
        let view = json!({"socialV2":{"context":{"stripFromModelText":["123","secret"]}}});
        let out = redact_preserving_citations("[表情#123] hello #4123 secret#99", &view, &[]);
        assert_eq!(out, "[表情#123] hello 〔编号不可用〕 【已隐藏】#99");
        assert_eq!(super::citations("[表情#123] #99", &[]), "[表情#123] 〔编号不可用〕");
    }

    #[test]
    fn redact_preserving_citations_masks_token_before_blacklist() {
        let tok = "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6";
        assert_eq!(tok.len(), 48);
        let view = json!({"socialV2":{"context":{"stripFromModelText":["c3d4e5f6"]}}});
        let out = redact_preserving_citations(
            &format!("tok={tok} tail=#45"),
            &view,
            &[tok.to_string()],
        );
        assert_eq!(out, "tok=*** tail=#45");
    }

    #[test]
    fn redact_preserving_citations_masks_full_token_when_blacklist_bridges_citation() {
        let tok = "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6";
        assert_eq!(tok.len(), 48);
        let bridge = format!("#45 {}", &tok[..4]);
        let view = json!({"socialV2":{"context":{"stripFromModelText":[bridge]}}});
        let out = redact_preserving_citations(
            &format!("#45 {tok}"),
            &view,
            &[tok.to_string()],
        );
        assert_eq!(out, "〔编号不可用〕【已隐藏】***");
        assert!(!out.contains(&tok[4..]), "token suffix must not leak: {out}");
    }
}
