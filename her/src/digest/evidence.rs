//! Stored conversation evidence per conversation type. Reserved2 reads social-state `recentMessages`
//! (space `msg`, both sides). Other modes read handled/backfilled inbound-journal messages (space
//! `inbound`) merged with HER's completed harness replies. HER's commands and her own frames never enter.
//! The whole input, header and newlines included, stays within `maxInputChars`, and HER's own lines
//! never take the room of the next message that moves the cursor.
use crate::memory::DigestCursor;
use crate::runtime::RuntimeContext;
use serde_json::Value;

/// Inbound rows one read consumes, and one backlog page counts, at most.
const ROWS: usize = 2000;

pub(super) struct EvidenceMessage {
    pub seq: i64,
    pub person_id: String,
    pub speaker: String,
    pub raw_text: String,
    pub time_ms: Option<i64>,
    pub message_id: Option<String>,
}

pub(super) enum MessageLookup {
    Found(String),
    Missing,
    Unknown,
}

pub(super) struct Batch {
    /// The user message for the model.
    pub input: String,
    /// First and last consumed sequence (skipped commands included).
    pub first: i64,
    pub through: i64,
    /// Incoming messages that reached `input`.
    pub messages: usize,
    /// Incoming messages waiting after the cursor, counted past the input cap and past one journal page
    /// until the eligibility threshold or the end of the evidence: the backlog.
    pub pending: usize,
    /// Position (creation ms, event sequence) of the last HER reply consumed (journal space); the stored value otherwise.
    pub replies: (i64, i64),
    /// The reply position this read started from; a skip that consumes no model call keeps it.
    pub from: (i64, i64),
    /// Verbatim incoming messages included in `input` (for card evidence linking).
    pub evidence_messages: Vec<EvidenceMessage>,
}

pub(super) fn space(context: &RuntimeContext) -> Result<&'static str, String> {
    match crate::social_state::mode_checked(context) {
        Ok(crate::config::Mode::Reserved2) => Ok("msg"),
        Ok(_) => Ok("inbound"),
        Err(error) => Err(error.into_http().1),
    }
}

pub(super) fn conversations(context: &RuntimeContext) -> Result<Vec<String>, String> {
    let state = context.read_social_state()?;
    let mut keys: Vec<String> = state["conversations"].as_object().map(|c| c.keys().cloned().collect()).unwrap_or_default();
    for key in crate::inbound::Journal::open(context)?.event_conversations()? {
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    keys.retain(|k| k.starts_with("group:") || k.starts_with("private:"));
    keys.sort();
    Ok(keys)
}

pub(super) fn read(context: &RuntimeContext, cfg: &Value, key: &str, space: &str, cursor: DigestCursor, max_chars: usize, need: usize)
    -> Result<Option<Batch>, String> {
    let view = crate::model_view::with_blacklist(context, cfg);
    if space == "msg" { social(context, cfg, key, cursor, max_chars, &view) } else { journal(context, cfg, key, cursor, max_chars, need, &view) }
}

/// HER's commands, decided on the plain text without a quoted reply, as the bridge decides them:
/// any slash text, and the owner's exact recovery commands.
fn is_command(plain: &str, owner: bool) -> bool {
    let plain = plain.trim();
    plain.starts_with('/') || (owner && crate::turn_recovery::is_recovery_command(plain))
}

fn line(view: &Value, seq: Option<i64>, speaker: &str, text: &str) -> String {
    let (speaker, text) = (crate::model_view::strip_from_model_text(speaker, view), crate::model_view::strip_from_model_text(text, view));
    match seq { Some(seq) => format!("#{seq} {speaker}：{text}"), None => format!("{speaker}：{text}") }
}

fn in_flight(stage: &str) -> bool {
    stage == "received" || stage == "processing"
}

/// The model input, capped as a whole: header, lines and the newlines between them. Until the first item
/// that moves the cursor is taken, room for its line is kept: HER's own lines may use only the rest and
/// never close the input.
struct Lines { text: String, chars: usize, max: usize, count: usize, closed: bool, lead: Option<usize>, lead_closed: bool }

impl Lines {
    fn new(key: &str, max: usize) -> Self {
        let text = format!("会话：{}", if key.starts_with("private:") { "私聊" } else { "群聊" });
        Self { chars: text.chars().count(), text, max, count: 0, closed: false, lead: None, lead_closed: false }
    }

    fn full(&self) -> bool { self.closed }

    fn append(&mut self, line: &str, chars: usize) {
        self.text.push('\n');
        self.text.push_str(line);
        self.chars += chars + 1;
        self.count += 1;
    }

    /// Keep room for the first cursor-moving item's `line` (`None`: it renders no line) until `release`.
    fn hold_for(&mut self, line: Option<&str>) {
        self.lead = Some(line.map_or(0, |l| l.chars().count() + 1));
    }

    /// The first cursor-moving item is taken: later lines share the cap normally.
    fn release(&mut self) {
        self.lead = None;
        self.lead_closed = false;
    }

    /// Append `line` when it fits. A first line that alone exceeds the cap is cut to fit (by characters)
    /// and closes the input; the first later line that does not fit closes it too.
    fn push(&mut self, line: &str) -> bool {
        if self.closed { return false; }
        let chars = line.chars().count();
        if self.chars + chars < self.max {
            self.append(line, chars);
            return true;
        }
        self.closed = true;
        if self.count > 0 { return false; }
        let room = self.max.saturating_sub(self.chars + 1);
        let cut: String = line.chars().take(room).collect();
        self.append(&cut, room);
        true
    }

    /// Append one of HER's own lines. While room is kept for the first cursor-moving item it may use only
    /// the rest: the first one that does not fit ends HER's leading lines for this input without closing it
    /// (a first such line is cut to the room left).
    fn push_context(&mut self, line: &str) -> bool {
        let Some(kept) = self.lead else { return self.push(line) };
        if self.lead_closed { return false; }
        let room = self.max.saturating_sub(self.chars + kept);
        let chars = line.chars().count();
        if chars < room {
            self.append(line, chars);
            return true;
        }
        self.lead_closed = true;
        if self.count > 0 || room < 2 { return false; }
        let cut: String = line.chars().take(room - 1).collect();
        self.append(&cut, room - 1);
        true
    }
}

fn scalar_id(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

pub(super) fn short_term_impressions(context: &RuntimeContext, key: &str) -> Vec<(String, Vec<String>)> {
    let Ok(state) = context.read_social_state() else {
        return Vec::new();
    };
    let Some(map) = state["conversations"][key]["memberImpressions"].as_object() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (name, entry) in map {
        let traits: Vec<String> = entry["traits"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        if !traits.is_empty() {
            out.push((name.clone(), traits));
        }
    }
    out
}

pub(super) fn lookup_message_text(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    seq: i64,
) -> Result<MessageLookup, String> {
    if seq <= 0 {
        return Ok(MessageLookup::Missing);
    }
    let state = context.read_social_state()?;
    let messages = state["conversations"][key]["recentMessages"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if let Some(found) = messages
        .iter()
        .find(|m| m["seq"].as_i64() == Some(seq) && m["isSelf"] != true)
    {
        let text = crate::voice_stt::render_message_text(cfg, found)
            .trim()
            .to_string();
        return Ok(MessageLookup::Found(text));
    }

    // Check inbound.db as authoritative journal if present.
    let journal = crate::inbound::Journal::open(context)?;
    let owner = crate::config::owner_id(cfg)
        .map(|id| id.as_str().to_string())
        .unwrap_or_default();
    if let Some((row_seq, stage, _, raw, voice)) = journal
        .conversation_events_with_voice(key, seq - 1, 1)?
        .into_iter()
        .next()
    {
        if row_seq == seq && (stage == "handled" || stage == "backfilled") {
            if let Some((_person, _speaker, text, _rendered)) =
                journal_rendered(raw.as_str(), &owner, seq, &Value::Null, voice.as_ref(), cfg)
            {
                return Ok(MessageLookup::Found(text));
            }
            return Ok(MessageLookup::Missing);
        }
    }

    let limit = crate::config::social_v2(cfg).context.recent_limit;
    let min_recent_seq = messages
        .iter()
        .filter_map(|m| m["seq"].as_i64())
        .min()
        .unwrap_or(i64::MAX);
    if !messages.is_empty() && messages.len() >= limit && seq < min_recent_seq {
        Ok(MessageLookup::Unknown)
    } else {
        Ok(MessageLookup::Missing)
    }
}

fn social(context: &RuntimeContext, cfg: &Value, key: &str, cursor: DigestCursor, max_chars: usize, view: &Value) -> Result<Option<Batch>, String> {
    let state = context.read_social_state()?;
    let messages = state["conversations"][key]["recentMessages"].as_array().cloned().unwrap_or_default();
    let max_seq = messages.iter().filter_map(|m| m["seq"].as_i64()).max().unwrap_or(0);
    // A recreated conversation restarts its sequence below the cursor: read it from the start.
    let after = if max_seq < cursor.through { 0 } else { cursor.through };
    let start = messages.iter().rposition(|m| m["seq"].as_i64().is_some_and(|s| s <= after)).map_or(0, |i| i + 1);
    // (own, seq, rendered, evidence) after the cursor; an incoming message without a sequence is not evidence.
    let entries: Vec<(bool, Option<i64>, Option<String>, Option<EvidenceMessage>)> = messages[start..].iter().filter_map(|m| {
        let own = m["isSelf"] == true;
        let seq = m["seq"].as_i64();
        if !own && seq.is_none() { return None; }
        let owner = m["isOwner"] == true;
        let text = crate::voice_stt::render_message_text(cfg, m).trim().to_string();
        // The bridge decides commands on the plain text, which leaves out a quoted reply.
        let plain_rendered = crate::voice_stt::render_message_with_cfg(cfg, m);
        let plain = plain_rendered["plain"].as_str().unwrap_or(text.as_str());
        let speaker = if own { "我" } else if owner { "管理员" } else {
            m["sender"].as_str().filter(|s| !s.is_empty() && *s != "私聊").or_else(|| m["userId"].as_str()).unwrap_or("对方")
        };
        let rendered = (!text.is_empty() && (own || !is_command(plain, owner))).then(|| line(view, seq.filter(|_| !own), speaker, &text));
        let ev = if let (false, Some(seq), true) = (own, seq, rendered.is_some()) {
            let person_id = scalar_id(&m["userId"]).unwrap_or_else(|| speaker.to_string());
            let time_ms = m["time"].as_i64();
            let message_id = m["messageId"].as_str().map(str::to_string);
            Some(EvidenceMessage {
                seq,
                person_id,
                speaker: speaker.to_string(),
                raw_text: text,
                time_ms,
                message_id,
            })
        } else {
            None
        };
        Some((own, seq, rendered, ev))
    }).collect();
    // Only a sequenced message moves the cursor; HER's own lines before it never take its room.
    let Some((_, _, lead, _)) = entries.iter().find(|(_, seq, _, _)| seq.is_some()) else { return Ok(None) };
    let mut out = Lines::new(key, max_chars);
    out.hold_for(lead.as_deref());
    let (mut first, mut through, mut count, mut pending) = (0, 0, 0usize, 0usize);
    let mut evidence_messages = Vec::new();
    for (own, seq, rendered, ev) in entries {
        let incoming = usize::from(rendered.is_some() && !own);
        pending += incoming;
        let Some(seq) = seq else {
            if let Some(rendered) = rendered { out.push_context(&rendered); }
            continue;
        };
        if out.full() { continue; }
        if let Some(rendered) = &rendered {
            if !out.push(rendered) { continue; }
        }
        if let Some(ev) = ev {
            evidence_messages.push(ev);
        }
        count += incoming;
        if first == 0 { first = seq; }
        through = seq;
        out.release();
    }
    if through == 0 { return Ok(None); }
    Ok(Some(Batch { input: out.text, first, through, messages: count, pending, replies: (cursor.replies_ms, cursor.replies_seq), from: (cursor.replies_ms, cursor.replies_seq), evidence_messages }))
}

fn journal_rendered(
    raw: &str,
    owner: &str,
    seq: i64,
    view: &Value,
    voice: Option<&crate::inbound::StoredVoiceTranscript>,
    cfg: &Value,
) -> Option<(String, String, String, String)> {
    let event: Value = serde_json::from_str(raw).ok()?;
    if event["post_type"] != "message" {
        return None; // includes `message_sent` echoes of HER's own notices
    }
    // Malformed OneBot data (missing/invalid/<=0 `user_id`): drop like the bridge's deserializer.
    let user = crate::protocol_integer(&event["user_id"]).filter(|id| *id > 0)?;
    let self_id = crate::protocol_integer(&event["self_id"]).unwrap_or(0);
    let sender_id = crate::protocol_integer(&event["sender"]["user_id"]);
    if self_id > 0 && (user == self_id || sender_id == Some(self_id)) {
        return None; // HER's own account
    }
    let user = user.to_string();
    let rendered = crate::inbound_text::render_inbound(&event["message"], self_id, &mut crate::inbound_text::NoLookups);
    let (mut text, mut plain) = (rendered.text.trim().to_string(), rendered.plain.trim().to_string());
    if let Some(stored) = voice {
        let label = crate::voice_stt::format_stored_transcript(cfg, stored);
        text = crate::voice_stt::apply(&text, &label);
        plain = crate::voice_stt::apply(&plain, &label);
    }
    let is_owner = !owner.is_empty() && user == owner;
    // Commands are decided on the plain rendering without the quoted reply, as the bridge decides them.
    if text.is_empty() || is_command(&plain, is_owner) {
        return None;
    }
    let speaker = if is_owner { "管理员".to_string() } else {
        event["sender"]["card"].as_str().filter(|s| !s.is_empty())
            .or_else(|| event["sender"]["nickname"].as_str().filter(|s| !s.is_empty()))
            .map(str::to_string).unwrap_or_else(|| user.clone())
    };
    let formatted = line(view, Some(seq), &speaker, &text);
    Some((user, speaker, text, formatted))
}

fn journal(context: &RuntimeContext, cfg: &Value, key: &str, cursor: DigestCursor, max_chars: usize, need: usize, view: &Value)
    -> Result<Option<Batch>, String> {
    let journal = crate::inbound::Journal::open(context)?;
    // A recreated journal restarts its sequence below the cursor: read it from the start.
    let after = if journal.last_seq(key)? < cursor.through { 0 } else { cursor.through };
    let owner = crate::config::owner_id(cfg).map(|id| id.as_str().to_string()).unwrap_or_default();
    let entry_of = |seq: i64, stage: &str, raw: &str, voice: Option<&crate::inbound::StoredVoiceTranscript>| {
        if stage == "handled" || stage == "backfilled" { journal_rendered(raw, &owner, seq, view, voice, cfg) } else { None }
    };
    // One row more than a read consumes shows whether the read reached the end.
    let rows = journal.conversation_events_with_voice(key, after, ROWS + 1)?;
    // Nothing new, or the oldest new row is still in flight: the next run reads it, and HER's replies wait with it.
    let Some((lead_seq, lead_stage, first_at, lead_raw, lead_voice)) = rows.first() else { return Ok(None) };
    if in_flight(lead_stage.as_str()) { return Ok(None); }
    // HER's replies after their own position (creation ms, then event sequence); a conversation's first
    // digest starts at its first row.
    let start = if cursor.replies_ms > 0 { (cursor.replies_ms, cursor.replies_seq) } else { (*first_at - 1, i64::MAX) };
    let mut replies = crate::harness::store::assistant_texts(context, key, start)?.into_iter().peekable();
    let mut lead = entry_of(*lead_seq, lead_stage.as_str(), lead_raw.as_str(), lead_voice.as_ref());
    let mut out = Lines::new(key, max_chars);
    out.hold_for(lead.as_ref().map(|(_, _, _, f)| f.as_str()));
    let (mut first, mut through, mut messages, mut pending, mut progress) = (0, 0, 0usize, 0usize, start);
    let mut evidence_messages = Vec::new();
    // A reply that does not fit ends HER's replies for this input, so their progress has no gap.
    let (mut replies_open, mut stopped, mut paged) = (true, false, false);
    for (i, (seq, stage, received_ms, raw, voice)) in rows.iter().enumerate() {
        let (seq, received_ms, stage) = (*seq, *received_ms, stage.as_str());
        if i == ROWS || in_flight(stage) {
            stopped = true; // beyond this read, or still in flight: the next run reads it
            paged = i == ROWS;
            break;
        }
        let rendered = if i == 0 { lead.take() } else { entry_of(seq, stage, raw.as_str(), voice.as_ref()) };
        // HER's replies that came before this row.
        while replies_open && !out.full() && replies.peek().is_some_and(|(at, _, _)| *at < received_ms) {
            let (at, id, text) = replies.next().expect("peeked reply");
            if out.push_context(&line(view, None, "我", &text)) { progress = (at, id); } else { replies_open = false; }
        }
        if out.full() {
            pending += usize::from(rendered.is_some());
            continue;
        }
        if let Some((person_id, speaker, raw_text, formatted)) = rendered {
            pending += 1;
            if !out.push(&formatted) { continue; }
            messages += 1;
            evidence_messages.push(EvidenceMessage {
                seq,
                person_id,
                speaker,
                raw_text,
                time_ms: Some(received_ms),
                message_id: None,
            });
        }
        if first == 0 { first = seq; }
        through = seq;
        out.release();
    }
    if !stopped && replies_open {
        // HER's replies after the last row; only completed turns are stored as replies.
        for (at, id, text) in replies {
            if !out.push(&line(view, None, "我", &text)) { break; }
            progress = (at, id);
        }
    }
    // The backlog counts past this page until it reaches `need` or the evidence ends.
    if paged {
        let mut last = rows[ROWS - 1].0;
        'pages: while pending < need {
            let page = journal.conversation_events_with_voice(key, last, ROWS)?;
            for (seq, stage, _, raw, voice) in &page {
                if in_flight(stage.as_str()) { break 'pages; }
                pending += usize::from(entry_of(*seq, stage.as_str(), raw.as_str(), voice.as_ref()).is_some());
                if pending >= need { break 'pages; }
                last = *seq;
            }
            if page.len() < ROWS { break; }
        }
    }
    if through == 0 { return Ok(None); } // defensive: the first row always has its room
    Ok(Some(Batch { input: out.text, first, through, messages, pending, replies: progress, from: start, evidence_messages }))
}
