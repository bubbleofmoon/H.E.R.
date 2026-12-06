//! Inbound voice transcription (#170, #252, #554): a member's QQ voice record becomes text the model reads, on this
//! host only.
//!
//! A conversation opts in through `conversation.voiceTranscription` in the settings store (`true` / `false`),
//! inheriting global `voiceTranscription.enabled` (default `false`) or legacy `voiceTranscription.conversations` in
//! `config.json`. For such a conversation, a message whose segment array holds exactly one `record` segment with an
//! http(s) `data.url` is downloaded through `safe_fetch::fetch_voice` (public pinned addresses, at most two revalidated
//! redirects, the `maxBytes` cap, SILK v3 magic; the body and header files go to `<data>/voice/transfer` and are removed
//! after each hop; all hops together end within the download's share of the attempt, `HELPER_RESERVE` before the
//! deadline), checked as whole SILK v3 framing (every packet holds at least one 20 ms frame, so a packet count above 50
//! a second proves a record longer than `maxSeconds` and refuses it) and posted as it is to the local transcription
//! helper at `voiceTranscription.helper` (falling back to `dependencies.json` `"voice"`), which must be a loopback IP
//! origin (`HttpTranscriber::new`). The helper's text is cleaned (`clean`) and shown as `[语音转文字] <text>` in place
//! of the message's `[语音]` label (`apply`), so it is stored and filtered by `model_view` like typed text; the activity
//! log keeps `[语音]`. Anything else (not opted in, no helper, a failure, the deadline, the pause after a helper
//! failure, another transcription running) leaves `[语音]` and the message goes on.
//!
//! Each transcript is kept in `inbound.db`'s bounded `voice_transcript_cache` table (7 days / 1,000 rows, capped on
//! write and pruned inside `inbound::prune` independently of `RAW_RETAIN_MS`) and mirrored to `inbound_events.transcript` while raw frames are
//! retained, so handling the same event again (a replay after a restart) never transcribes it twice. Audio bytes are
//! never logged, stored or written outside the transfer folder; each failure records a fixed reason in the run record
//! (component `stt`). The helper's absence or failure is told to the owner once per outage
//! (`OutageNotifier` / `admin_alert::notify_notice`, key `voice-stt-down`; an outage notice the limiter refused is tried
//! again on the next failure), and its recovery once (key `voice-stt-up`). QQ's own transcription (`fetch_ptt_text`) is
//! never used for inbound voice.

use crate::inbound::SharedJournal;
use crate::run_record::{Component, Outcome, Trigger};
use crate::runtime::{PathIntent, RuntimeArea, RuntimeContext};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The label a transcript is shown with, in place of `VOICE_LABEL`.
pub(crate) const LABEL: &str = "[语音转文字]";
const LABEL_PREFIX: &str = "[语音转文字";
/// How an inbound voice record renders without a transcript (`chat::segments_to_text`).
const VOICE_LABEL: &str = "[语音]";
/// The helper's transcription route.
const PATH: &str = "/v1/transcribe";
/// Most characters of a transcript the model reads; a longer one is cut and ends with `…`.
pub(crate) const MAX_TRANSCRIPT_CHARS: usize = 600;
/// Most bytes of the helper's JSON answer.
const REPLY_MAX_BYTES: usize = 16 * 1024;
/// After a helper failure or a missed deadline, no transcription starts for this long.
const COOL: Duration = Duration::from_secs(60);
/// How much longer than `timeoutMs` the caller waits for a transcription that overran its own deadline.
const GRACE: Duration = Duration::from_millis(500);
/// Margin above `timeoutMs + GRACE` before `VoiceTranscriber::drain_settled` aborts an overrunning background
/// handle, so `for_message`'s internal timeout settles (`Component::Stt` / cooldown / owner notice) first.
const HOLD_MARGIN: Duration = Duration::from_millis(500);
/// Where the download's body and header files are written (`safe_fetch::fetch_voice`).
const TRANSFER_DIR: &str = "voice/transfer";
/// The owner notice keys (each one per minute, on the notice budget): an outage and its recovery have their own, so a
/// recovery never uses up the window of the next outage's notice.
const DOWN_KEY: &str = "voice-stt-down";
const UP_KEY: &str = "voice-stt-up";
/// The share of one attempt's time kept for the helper: the download ends this long before the deadline (at most half
/// of the attempt, so a short `timeoutMs` still leaves the download a share).
const HELPER_RESERVE: Duration = Duration::from_secs(3);
/// The helper is asked only when at least this much time is left; with less, a silent helper proves nothing and the
/// attempt ends as `Failure::Deadline`.
const HELPER_FLOOR: Duration = Duration::from_millis(250);

/// The size and length limits of one record.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Limits {
    /// `maxBytes`: default 1 MiB, clamped to 64 KiB–4 MiB.
    pub(crate) max_bytes: usize,
    /// `maxSeconds`: default 60, clamped to 1–60.
    pub(crate) max_seconds: u64,
}

/// What `voiceTranscription` in `config.json` / settings store configures. Every member is optional; without opt-in
/// nothing is transcribed.
pub(crate) struct Settings {
    /// Legacy `conversations`: the conversation keys (`group:<id>`, `private:<id>`) whose voice is transcribed.
    conversations: Vec<String>,
    pub(crate) limits: Limits,
    /// `timeoutMs`: default 8000, clamped to 1000–20000. The whole attempt (download and helper) ends within it.
    pub(crate) timeout: Duration,
}

impl Settings {
    pub(crate) fn from_config(cfg: &Value) -> Self {
        let conversations = cfg
            .pointer("/voiceTranscription/conversations")
            .and_then(Value::as_array)
            .map(|keys| keys.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default();
        Self {
            conversations,
            limits: Limits {
                max_bytes: crate::settings::VOICE_STT_MAX_BYTES.integer(cfg) as usize,
                max_seconds: crate::settings::VOICE_STT_MAX_SECONDS.integer(cfg) as u64,
            },
            timeout: Duration::from_millis(crate::settings::VOICE_STT_TIMEOUT_MS.integer(cfg) as u64),
        }
    }

    pub(crate) fn applies_to(&self, key: &str) -> bool {
        let Some(target) = crate::settings::canonical_conversation(key) else {
            return false;
        };
        self.conversations
            .iter()
            .filter_map(|k| crate::settings::canonical_conversation(k))
            .any(|k| k == target)
    }
}

/// Whether inbound voice transcription is enabled for `key`: checks per-conversation store override first
/// (`conversation.voiceTranscription`), then global `voiceTranscription.enabled`, then legacy
/// `voiceTranscription.conversations` (canonicalized via `canonical_conversation`).
pub(crate) fn is_opted_in(context: &RuntimeContext, cfg: &Value, key: &str) -> bool {
    if let Some(Value::Bool(v)) = crate::settings::conversation_value(
        context,
        key,
        crate::settings::CONVERSATION_VOICE_TRANSCRIPTION.key,
    ) {
        return v;
    }
    if crate::settings::VOICE_STT_ENABLED.switch(cfg) {
        return true;
    }
    Settings::from_config(cfg).applies_to(key)
}

/// Helper origin: overlaid `voiceTranscription.helper` (if non-empty), else `dependencies.json` `"voice"`.
fn resolved_helper(context: &RuntimeContext, cfg: &Value) -> Option<String> {
    crate::settings::VOICE_STT_HELPER
        .text(cfg)
        .filter(|origin| !origin.is_empty())
        .or_else(|| context.dependency_url("voice").map(str::to_string))
}

/// Why a record has no transcript.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Failure {
    /// `helper` is missing or not a loopback IP origin.
    NotConfigured,
    /// The helper did not take the connection or the request.
    Unreachable,
    /// The helper did not answer before the deadline.
    TimedOut,
    /// The helper answered with a status other than 200.
    Refused,
    /// The helper's answer was not a bounded `Content-Length` JSON object with a string `text`.
    InvalidReply,
    /// The record could not be downloaded (address, transfer, size cap or magic).
    Download,
    /// The record is not whole SILK v3 framing.
    Unsupported,
    /// The record's packets prove it longer than `maxSeconds`.
    TooLong,
    /// Nothing was left of the helper's text.
    Empty,
    /// Another transcription of this runtime was running.
    Busy,
    /// Transcription is paused after a helper failure or a missed deadline.
    Cooling,
    /// The attempt's time ran out (`timeoutMs` plus `GRACE`, or too little left to ask the helper): not the helper's
    /// fault.
    Deadline,
    /// The transcription task ended without a result.
    Internal,
}

impl Failure {
    /// The helper is missing or failed: the owner hears of it and transcription pauses (`COOL`).
    pub(crate) fn helper_down(self) -> bool {
        matches!(self, Self::NotConfigured | Self::Unreachable | Self::TimedOut | Self::Refused | Self::InvalidReply)
    }

    /// Nothing went wrong: the message was not one to transcribe now.
    fn skipped(self) -> bool {
        matches!(self, Self::Unsupported | Self::TooLong | Self::Empty | Self::Busy | Self::Cooling)
    }

    /// The run-record reason: fixed text, never an address, a path or audio.
    pub(crate) fn reason(self) -> &'static str {
        match self {
            Self::NotConfigured => "voiceTranscription.helper is missing or not a loopback http origin",
            Self::Unreachable => "the transcription helper did not take the request",
            Self::TimedOut => "the transcription helper did not answer in time",
            Self::Refused => "the transcription helper refused the request",
            Self::InvalidReply => "the transcription helper's answer was not valid",
            Self::Download => "the voice record could not be downloaded",
            Self::Unsupported => "the voice record is not SILK v3",
            Self::TooLong => "the voice record is longer than voiceTranscription.maxSeconds",
            Self::Empty => "the transcript was empty",
            Self::Busy => "another transcription was running",
            Self::Cooling => "transcription is paused for a minute after a helper failure",
            Self::Deadline => "the transcription did not finish before its deadline",
            Self::Internal => "the transcription task ended without a result",
        }
    }

    /// What the owner notice says about a helper failure (`helper_down`).
    fn owner_reason(self) -> &'static str {
        match self {
            Self::NotConfigured => "尚未配置本地语音识别服务地址（请在配置中填入本机回环服务地址）",
            Self::Unreachable => "本机转写引擎连接不上",
            Self::TimedOut => "本机转写引擎没有按时回复",
            Self::Refused => "本机转写引擎拒绝了请求",
            Self::InvalidReply => "本机转写引擎的回复无效",
            _ => "转写失败",
        }
    }
}

/// Inbound voice record download seam.
pub(crate) trait AudioFetcher: Send + Sync {
    fn fetch(&self, context: &RuntimeContext, url: &str, max_bytes: usize, budget: Duration) -> Result<Vec<u8>, Failure>;
}

/// Production fetcher: cleans `<data>/voice/transfer` leftovers and downloads via `safe_fetch::fetch_voice`.
struct SafeAudioFetcher;

impl AudioFetcher for SafeAudioFetcher {
    fn fetch(&self, context: &RuntimeContext, url: &str, max_bytes: usize, budget: Duration) -> Result<Vec<u8>, Failure> {
        let _ = transfer_folder(context)?;
        crate::safe_fetch::fetch_voice(url, max_bytes, budget).map(|fetched| fetched.bytes).map_err(|_| Failure::Download)
    }
}

/// The engine seam: the transcript of `audio` (SILK v3 bytes) before `deadline`.
pub(crate) trait Transcriber: Send + Sync {
    fn transcribe(&self, audio: &[u8], deadline: Instant) -> Result<String, Failure>;

    fn transcribe_structured(&self, audio: &[u8], deadline: Instant) -> Result<TranscriptRecord, Failure> {
        self.transcribe(audio, deadline).map(|text| TranscriptRecord {
            text,
            cues: TranscriptCues::default(),
        })
    }
}

/// Owner outage/recovery notice seam.
pub(crate) trait OutageNotifier: Send + Sync {
    fn notify(&self, context: &RuntimeContext, cfg: &Value, text: &str, key: &str) -> bool;
}

/// Production notifier routed through `admin_alert::notify_notice`.
struct AdminOutageNotifier;

impl OutageNotifier for AdminOutageNotifier {
    fn notify(&self, context: &RuntimeContext, cfg: &Value, text: &str, key: &str) -> bool {
        crate::admin_alert::notify_notice(context, cfg, text, key)
    }
}

/// The local helper over HTTP/1.1: `POST /v1/transcribe` with the record as `application/octet-stream`; it answers
/// `200` with a `Content-Length` JSON object (at most `REPLY_MAX_BYTES`) whose string `text` is the transcript. Other
/// members are ignored.
pub(crate) struct HttpTranscriber {
    endpoint: crate::loopback_http::LoopbackEndpoint,
    transport: Arc<dyn crate::loopback_http::Transport>,
}

impl HttpTranscriber {
    /// The helper at `origin`, which must be `http://<loopback IP literal>:<port>` with nothing after it
    /// (`loopback_http::LoopbackEndpoint::parse`): member audio goes to this host only, and no name is resolved.
    #[cfg(test)]
    pub(crate) fn new(origin: &str) -> Option<Self> {
        Self::with_transport(origin, Arc::new(crate::loopback_http::TcpTransport))
    }

    pub(crate) fn with_transport(
        origin: &str,
        transport: Arc<dyn crate::loopback_http::Transport>,
    ) -> Option<Self> {
        let endpoint = crate::loopback_http::LoopbackEndpoint::parse(origin).ok()?;
        Some(Self { endpoint, transport })
    }
}

impl Transcriber for HttpTranscriber {
    fn transcribe(&self, audio: &[u8], deadline: Instant) -> Result<String, Failure> {
        self.transcribe_structured(audio, deadline).map(|record| record.text)
    }

    fn transcribe_structured(&self, audio: &[u8], deadline: Instant) -> Result<TranscriptRecord, Failure> {
        let left = crate::loopback_http::remaining_timeout(deadline).ok_or(Failure::TimedOut)?;
        let req = crate::loopback_http::HttpRequest {
            method: "POST",
            path: PATH,
            headers: &[("Content-Type", "application/octet-stream")],
            body: Some(audio),
        };
        let limits = crate::loopback_http::ResponseLimits::new(REPLY_MAX_BYTES);
        let head = crate::loopback_http::transmit(
            &*self.transport,
            &self.endpoint,
            &req,
            crate::loopback_http::Deadlines::within(left, left),
        )
        .and_then(|pending| pending.read_head(limits.max_head_bytes))
        .map_err(http_failure)?;
        if head.status != 200 {
            return Err(Failure::Refused);
        }
        if head.header("transfer-encoding").is_some() {
            return Err(Failure::InvalidReply);
        }
        let length = head
            .header("content-length")
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|len| *len <= REPLY_MAX_BYTES)
            .ok_or(Failure::InvalidReply)?;
        let resp = head.read_body(limits).map_err(http_failure)?;
        if resp.body.len() != length {
            return Err(Failure::InvalidReply);
        }
        let value: Value = serde_json::from_slice(&resp.body).map_err(|_| Failure::InvalidReply)?;
        let text = value
            .get("text")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or(Failure::InvalidReply)?;
        let emotion = crate::inbound::sanitize_voice_emotion(
            value.get("emotion").and_then(Value::as_str),
        );
        let raw_events: Vec<String> = value
            .get("events")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let events = crate::inbound::sanitize_voice_events(&raw_events);
        Ok(TranscriptRecord {
            text,
            cues: TranscriptCues { emotion, events },
        })
    }
}

fn http_failure(error: crate::loopback_http::HttpError) -> Failure {
    if error.timed_out {
        return Failure::TimedOut;
    }
    match error.kind {
        crate::loopback_http::HttpErrorKind::Connect(_)
        | crate::loopback_http::HttpErrorKind::Write
        | crate::loopback_http::HttpErrorKind::InvalidRequest => Failure::Unreachable,
        crate::loopback_http::HttpErrorKind::Read
        | crate::loopback_http::HttpErrorKind::InvalidResponse
        | crate::loopback_http::HttpErrorKind::BodyTooLarge
        | crate::loopback_http::HttpErrorKind::Other => Failure::InvalidReply,
    }
}

/// The time left before `deadline`, `None` once it has passed.
fn remaining(deadline: Instant) -> Option<Duration> {
    crate::loopback_http::remaining_timeout(deadline)
}

/// The `data.url` of the message's voice record, when the message is a segment array holding exactly one `record`
/// segment and its URL is http(s).
pub(crate) fn record_url(message: &Value) -> Option<String> {
    let records: Vec<&Value> =
        message.as_array()?.iter().filter(|segment| segment.get("type").and_then(Value::as_str) == Some("record")).collect();
    let [record] = records.as_slice() else { return None };
    let url = record.pointer("/data/url").and_then(Value::as_str)?.trim();
    crate::safe_fetch::parse_url(url).map(|_| url.to_string())
}

/// The packet count of whole SILK v3 framing (an optional leading 0x02, `#!SILK_V3`, little-endian length-prefixed
/// packets, an optional final -1), or `None` when the bytes are not that or hold no packet. A zero-length (DTX) packet
/// counts.
pub(crate) fn silk_packets(bytes: &[u8]) -> Option<u64> {
    let body = if bytes.first() == Some(&0x02) { &bytes[1..] } else { bytes };
    let mut rest = body.strip_prefix(b"#!SILK_V3")?;
    let mut packets = 0u64;
    while !rest.is_empty() {
        if rest.len() < 2 {
            return None;
        }
        let length = i16::from_le_bytes([rest[0], rest[1]]);
        rest = &rest[2..];
        if length == -1 && rest.is_empty() {
            break;
        }
        if length < 0 || rest.len() < length as usize {
            return None;
        }
        rest = &rest[length as usize..];
        packets += 1;
    }
    (packets > 0).then_some(packets)
}

/// The transcript the model may read: the helper's tags (`<|zh|>`, `<|NEUTRAL|>`, ...) removed, control characters
/// (line breaks included) as spaces, square brackets full-width and lenticular brackets tortoise-shell (so it never
/// forms a `[CQ:...]`, `[语音]`-style or `【会话令牌】` atom of `model_view`), runs of spaces as one, trimmed, and cut to
/// `MAX_TRANSCRIPT_CHARS` characters followed by `…`. `None` when nothing is left.
pub(crate) fn clean(text: &str) -> Option<String> {
    static TAGS: OnceLock<regex::Regex> = OnceLock::new();
    let tags = TAGS.get_or_init(|| regex::Regex::new(r"<\|[^|>]{0,64}\|>").unwrap());
    let mapped: String = tags
        .replace_all(text, " ")
        .chars()
        .map(|c| match c {
            '[' => '［',
            ']' => '］',
            '【' => '〔',
            '】' => '〕',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    let joined = mapped.split_whitespace().collect::<Vec<_>>().join(" ");
    if joined.is_empty() {
        return None;
    }
    if joined.chars().count() <= MAX_TRANSCRIPT_CHARS {
        return Some(joined);
    }
    Some(format!("{}…", joined.chars().take(MAX_TRANSCRIPT_CHARS).collect::<String>()))
}

fn emotion_zh(emotion: &str) -> Option<&'static str> {
    match crate::inbound::sanitize_voice_emotion(Some(emotion)).as_deref() {
        Some("HAPPY") => Some("开心"),
        Some("SAD") => Some("难过"),
        Some("ANGRY") => Some("生气"),
        Some("FEARFUL") => Some("害怕"),
        Some("DISGUSTED") => Some("厌恶"),
        Some("SURPRISED") => Some("惊讶"),
        Some("NEUTRAL") | None => None,
        _ => None,
    }
}

fn event_zh(event: &str) -> Option<&'static str> {
    match crate::inbound::sanitize_voice_event(event) {
        Some("Laughter") => Some("笑声"),
        Some("Applause") => Some("掌声"),
        Some("Cry") => Some("哭声"),
        Some("BGM") => Some("背景音"),
        Some("Cough") => Some("咳嗽"),
        Some("Sneeze") => Some("喷嚏"),
        Some("Breath") => Some("喘息"),
        _ => None,
    }
}

pub(crate) fn format_cues_hint(cues: &TranscriptCues) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(emo) = cues.emotion.as_deref().and_then(emotion_zh) {
        parts.push(format!("语气：{emo}"));
    }
    let events: Vec<&'static str> = crate::inbound::sanitize_voice_events(&cues.events)
        .iter()
        .filter_map(|ev| event_zh(ev))
        .collect();
    if !events.is_empty() {
        parts.push(format!("含{}", events.join("、")));
    }
    (!parts.is_empty()).then(|| format!("（{}）", parts.join("，")))
}

/// Format a stored plain transcript and optional emotion/event cues at consumption time,
/// gated by live `voiceTranscription.emotionEnabled`.
pub(crate) fn format_transcript(cfg: &Value, record: &TranscriptRecord) -> String {
    if record.text.starts_with(LABEL) {
        return record.text.clone();
    }
    if crate::settings::VOICE_STT_EMOTION_ENABLED.switch(cfg) {
        if let Some(hint) = format_cues_hint(&record.cues) {
            return format!("{LABEL_PREFIX}{hint}] {}", record.text);
        }
    }
    label(&record.text)
}

pub(crate) fn format_stored_transcript(
    cfg: &Value,
    stored: &crate::inbound::StoredVoiceTranscript,
) -> String {
    format_transcript(
        cfg,
        &TranscriptRecord {
            text: stored.transcript.clone(),
            cues: TranscriptCues {
                emotion: stored.emotion.clone(),
                events: stored.events.clone(),
            },
        },
    )
}

pub(crate) fn transcript_record_to_json(record: &TranscriptRecord) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("text".to_string(), Value::String(record.text.clone()));
    if let Some(emo) = crate::inbound::sanitize_voice_emotion(record.cues.emotion.as_deref()) {
        obj.insert("emotion".to_string(), Value::String(emo));
    }
    let events = crate::inbound::sanitize_voice_events(&record.cues.events);
    if !events.is_empty() {
        obj.insert("events".to_string(), Value::Array(events.into_iter().map(Value::String).collect()));
    }
    Value::Object(obj)
}

pub(crate) fn transcript_record_from_json(value: &Value) -> Option<TranscriptRecord> {
    let text = value.get("text").and_then(Value::as_str)?.to_string();
    let emotion = crate::inbound::sanitize_voice_emotion(
        value.get("emotion").and_then(Value::as_str),
    );
    let raw_events: Vec<String> = value
        .get("events")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    let events = crate::inbound::sanitize_voice_events(&raw_events);
    Some(TranscriptRecord {
        text,
        cues: TranscriptCues { emotion, events },
    })
}

fn re_render_voice_label(rendered: &str, record: &TranscriptRecord, new_label: &str) -> String {
    if rendered.contains(VOICE_LABEL) {
        return apply(rendered, new_label);
    }
    if record.text.is_empty() || record.text.starts_with(LABEL) {
        return rendered.to_string();
    }
    let Some(label_start) = rendered.rfind(LABEL_PREFIX) else {
        return rendered.to_string();
    };
    let rebuild_truncated = || {
        let units = (rendered.encode_utf16().count() as i64).max(1);
        crate::social_mem::truncate_text(
            &format!("{}{new_label}", &rendered[..label_start]),
            units,
        )
    };
    let after_open = &rendered[label_start + LABEL_PREFIX.len()..];
    let truncated_hint = after_open.starts_with('（')
        && !after_open.contains("）] ")
        && !after_open
            .strip_suffix("）]")
            .unwrap_or(after_open)
            .contains(['[', ']', '\n', '\r']);
    if after_open.is_empty() || after_open == "]" || truncated_hint {
        return rebuild_truncated();
    }
    let Some(prefix_rel_end) = (if after_open.starts_with("] ") {
        Some(2)
    } else if after_open.starts_with('（') {
        after_open.find("）] ").and_then(|close| {
            let inner = &after_open[..close];
            (!inner.contains(['[', ']', '\n', '\r'])).then_some(close + "）] ".len())
        })
    } else {
        None
    }) else {
        return rendered.to_string();
    };
    let body_start = label_start + LABEL_PREFIX.len() + prefix_rel_end;
    let body = &rendered[body_start..];
    if body.starts_with(&record.text) {
        return format!(
            "{}{}{}",
            &rendered[..label_start],
            new_label,
            &rendered[body_start + record.text.len()..]
        );
    }
    let body_prefix = body.strip_suffix('…').unwrap_or(body);
    if !body_prefix.is_empty() && record.text.starts_with(body_prefix) {
        return rebuild_truncated();
    }
    rendered.to_string()
}

/// Returns the rendered message text for `message` using live `voiceTranscription.emotionEnabled`
/// when `voiceTranscript` structured metadata is attached, falling back to `fullText` / `text`.
pub(crate) fn render_message_text(cfg: &Value, message: &Value) -> String {
    let raw = message
        .get("fullText")
        .and_then(Value::as_str)
        .or_else(|| message.get("text").and_then(Value::as_str))
        .unwrap_or("")
        .to_string();
    let Some(record) = message.get("voiceTranscript").and_then(transcript_record_from_json) else {
        return raw;
    };
    let live_label = format_transcript(cfg, &record);
    re_render_voice_label(&raw, &record, &live_label)
}

/// Returns a copy of `message` whose `text`/`plain`/`tail`/`fullText` reflect live
/// `voiceTranscription.emotionEnabled` when `voiceTranscript` metadata is present.
pub(crate) fn render_message_with_cfg<'a>(cfg: &Value, message: &'a Value) -> std::borrow::Cow<'a, Value> {
    let Some(record) = message.get("voiceTranscript").and_then(transcript_record_from_json) else {
        return std::borrow::Cow::Borrowed(message);
    };
    let Some(obj) = message.as_object() else {
        return std::borrow::Cow::Borrowed(message);
    };
    let live_label = format_transcript(cfg, &record);
    let mut updated = obj.clone();
    if let Some(full) = obj.get("fullText").and_then(Value::as_str) {
        let live_full = re_render_voice_label(full, &record, &live_label);
        let live_preview = crate::social_mem::truncate_text(&live_full, crate::inbound_text::PREVIEW_UNITS);
        if obj.get("text").is_some_and(Value::is_string) {
            updated.insert("text".to_string(), Value::String(live_preview));
        }
        if obj.get("textChars").is_some_and(Value::is_u64) {
            updated.insert(
                "textChars".to_string(),
                Value::from(live_full.encode_utf16().count()),
            );
        }
        updated.insert("fullText".to_string(), Value::String(live_full));
        for field in ["plain", "tail"] {
            if let Some(s) = obj.get(field).and_then(Value::as_str) {
                updated.insert(
                    field.to_string(),
                    Value::String(re_render_voice_label(s, &record, &live_label)),
                );
            }
        }
    } else {
        for field in ["text", "plain", "tail"] {
            if let Some(s) = obj.get(field).and_then(Value::as_str) {
                updated.insert(
                    field.to_string(),
                    Value::String(re_render_voice_label(s, &record, &live_label)),
                );
            }
        }
    }
    std::borrow::Cow::Owned(Value::Object(updated))
}

/// How a transcript is shown.
pub(crate) fn label(transcript: &str) -> String {
    format!("{LABEL} {transcript}")
}

/// `rendered` with its last `[语音]` (the message's own record; a quote renders before it) replaced by `label`.
pub(crate) fn apply(rendered: &str, label: &str) -> String {
    match rendered.rfind(VOICE_LABEL) {
        Some(at) => format!("{}{label}{}", &rendered[..at], &rendered[at + VOICE_LABEL.len()..]),
        None => rendered.to_string(),
    }
}

/// `<data>/voice/transfer`, created when missing through the runtime's path rules; leftovers of an earlier transfer
/// (`her-fetch-*`, from a crash mid-download) are removed first.
pub(crate) fn transfer_folder(context: &RuntimeContext) -> Result<PathBuf, Failure> {
    let folder =
        context.resolve_path(RuntimeArea::Data, TRANSFER_DIR, PathIntent::CreateDirectory).map_err(|_| Failure::Download)?;
    for entry in std::fs::read_dir(&folder).map_err(|_| Failure::Download)?.flatten() {
        if entry.file_name().to_string_lossy().starts_with("her-fetch-") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    Ok(folder)
}

/// The part of an attempt of `total` the helper keeps for itself (`HELPER_RESERVE`, at most half).
fn helper_share(total: Duration) -> Duration {
    HELPER_RESERVE.min(total / 2)
}

/// Whether the helper may still be asked at `now`: at least `HELPER_FLOOR` before `deadline`.
fn helper_has_time(deadline: Instant, now: Instant) -> bool {
    deadline.checked_duration_since(now).is_some_and(|left| left >= HELPER_FLOOR)
}

/// Download, check and transcribe one record before `deadline` (blocking). The download ends `helper_share` before
/// the deadline, so a slow host cannot leave the helper no time; when the download still overruns and leaves the helper
/// less than `HELPER_FLOOR`, the attempt ends as `Failure::Deadline`, which is no helper outage. The transcript is
/// `clean`ed.
#[cfg(test)]
pub(crate) fn transcribe_record(
    context: &RuntimeContext,
    fetcher: &dyn AudioFetcher,
    url: &str,
    limits: Limits,
    engine: &dyn Transcriber,
    deadline: Instant,
) -> Result<String, Failure> {
    transcribe_record_structured(context, fetcher, url, limits, engine, deadline)
        .map(|record| record.text)
}

pub(crate) fn transcribe_record_structured(
    context: &RuntimeContext,
    fetcher: &dyn AudioFetcher,
    url: &str,
    limits: Limits,
    engine: &dyn Transcriber,
    deadline: Instant,
) -> Result<TranscriptRecord, Failure> {
    let total = remaining(deadline).ok_or(Failure::Deadline)?;
    let download_deadline = deadline.checked_sub(helper_share(total)).unwrap_or(deadline);
    let budget = remaining(download_deadline).ok_or(Failure::Deadline)?;
    let audio = fetcher.fetch(context, url, limits.max_bytes, budget)?;
    let packets = silk_packets(&audio).ok_or(Failure::Unsupported)?;
    // Every packet holds at least one 20 ms frame: more than 50 a second prove the record too long.
    if packets > limits.max_seconds.saturating_mul(50) {
        return Err(Failure::TooLong);
    }
    if !helper_has_time(deadline, Instant::now()) {
        return Err(Failure::Deadline);
    }
    let raw = engine.transcribe_structured(&audio, deadline)?;
    let text = clean(&raw.text).ok_or(Failure::Empty)?;
    Ok(TranscriptRecord {
        text,
        cues: TranscriptCues {
            emotion: crate::inbound::sanitize_voice_emotion(raw.cues.emotion.as_deref()),
            events: crate::inbound::sanitize_voice_events(&raw.cues.events),
        },
    })
}

/// The helper's state for one runtime.
#[derive(Clone, Copy, Default)]
struct Health {
    /// The helper failed last (`Failure::helper_down`); an answer clears it.
    down: bool,
    /// The owner heard of this outage: its notice was admitted (`OutageNotifier::notify`). A refused notice is tried
    /// again on the next helper failure.
    told: bool,
    /// Monotonic outage episode id, incremented each time `down` transitions from `false` to `true`.
    episode: u64,
    /// Episode for which an outage notice (`DOWN_KEY`) is currently in flight in `OutageNotifier::notify`.
    notifying_episode: Option<u64>,
    /// No transcription starts before this.
    cool_until: Option<Instant>,
}

/// Whether a pause that ends at `until` still holds at `now`.
pub(crate) fn cooling(until: Option<Instant>, now: Instant) -> bool {
    until.is_some_and(|until| now < until)
}

/// Guard for the single active transcription slot of a `VoiceTranscriber`.
pub(crate) struct RunningGuard(Arc<AtomicBool>);

impl RunningGuard {
    fn claim(slot: &Arc<AtomicBool>) -> Option<Self> {
        slot.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
            .then(|| Self(Arc::clone(slot)))
    }
}

impl Drop for RunningGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[derive(Clone)]
enum TranscriberBackend {
    Http(Arc<dyn crate::loopback_http::Transport>),
    #[cfg(test)]
    Fixed(Arc<dyn Transcriber>),
}

impl TranscriberBackend {
    fn resolve(&self, context: &RuntimeContext, cfg: &Value) -> Option<Arc<dyn Transcriber>> {
        match self {
            Self::Http(transport) => resolved_helper(context, cfg)
                .as_deref()
                .and_then(|origin| HttpTranscriber::with_transport(origin, Arc::clone(transport)))
                .map(|engine| Arc::new(engine) as Arc<dyn Transcriber>),
            #[cfg(test)]
            Self::Fixed(engine) => Some(Arc::clone(engine)),
        }
    }
}

/// Result of synchronous/cache preflight before deciding whether to offload transcription off the hub.
#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Preflight {
    NotApplicable,
    Cached(String),
    Pending,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PreflightDetailed {
    NotApplicable,
    Cached(TranscriptRecord),
    Pending,
}

/// Result of one settled background transcription job.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SettledJob {
    pub(crate) id: u64,
    pub(crate) key: String,
    pub(crate) token: String,
    pub(crate) label: Option<String>,
}

struct SettledInternal {
    job: SettledJob,
    record: Option<TranscriptRecord>,
}

struct ActiveHandle {
    key: String,
    token: String,
    deadline: Instant,
    task: tokio::task::JoinHandle<()>,
}

struct VoiceCore {
    context: RuntimeContext,
    journal: SharedJournal,
    fetcher: Arc<dyn AudioFetcher>,
    backend: TranscriberBackend,
    notifier: Arc<dyn OutageNotifier>,
    /// Leaf lock protecting only this runtime's in-memory `Health` (`down`, `told`, `cool_until`).
    /// Acquired strictly for brief state reads/updates; never held across `.await`, channel sends,
    /// `OutageNotifier` calls, `SharedJournal` calls, or any other lock.
    health: Mutex<Health>,
    running: Arc<AtomicBool>,
}

fn stored_to_transcript(stored: crate::inbound::StoredVoiceTranscript) -> TranscriptRecord {
    TranscriptRecord {
        text: stored.transcript,
        cues: TranscriptCues {
            emotion: stored.emotion,
            events: stored.events,
        },
    }
}

fn transcript_to_stored(record: &TranscriptRecord) -> crate::inbound::StoredVoiceTranscript {
    crate::inbound::StoredVoiceTranscript {
        transcript: record.text.clone(),
        emotion: record.cues.emotion.clone(),
        events: record.cues.events.clone(),
    }
}

impl VoiceCore {
    fn record_store_failure(&self, reason: &str) {
        crate::recovery_log::record(
            &self.context,
            Trigger::Turn,
            Component::Stt,
            "voice-transcript-store",
            Outcome::Failed,
            reason,
        );
    }

    async fn cached_record(&self, inbound_key: &str) -> Option<TranscriptRecord> {
        let key = inbound_key.to_string();
        let now = crate::parity_clock::now_ms();
        let deadline = Instant::now() + crate::inbound::TOTAL_RETRY_BUDGET;
        let cache_lookup = self
            .journal
            .cached_voice_transcript_record_with_budget(
                key.clone(),
                now,
                deadline.saturating_duration_since(Instant::now()),
            )
            .await;

        match cache_lookup {
            Ok(Some(stored)) => {
                if !stored.transcript.starts_with(LABEL) {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if self
                        .journal
                        .set_voice_transcript_record_with_budget(key, stored.clone(), remaining)
                        .await
                        .is_err()
                    {
                        self.record_store_failure(
                            "the cached transcript could not be mirrored to the inbound event; a cache eviction before replay transcribes it again",
                        );
                    }
                }
                Some(stored_to_transcript(stored))
            }
            Ok(None) | Err(_) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                self.journal
                    .voice_transcript_record_with_budget(key, remaining)
                    .await
                    .ok()
                    .flatten()
                    .map(stored_to_transcript)
            }
        }
    }

    /// Record a transcription's outcome: a run-record line for each failure; the helper's state; and the owner notices.
    /// The outage notice goes out on a helper failure until one is admitted (`Health::told`), so a refused one is tried
    /// again on the next failure; the recovery notice goes out only for an outage the owner heard of.
    fn settle(&self, cfg: &Value, outcome: Result<(), Failure>) {
        let (was_down, was_told, episode, notify_down) = {
            let mut state = self.health.lock().unwrap_or_else(|p| p.into_inner());
            let (was_down, was_told) = (state.down, state.told);
            let mut notify_down = false;
            match outcome {
                Ok(()) | Err(Failure::Empty) => {
                    state.down = false;
                    state.told = false;
                    state.cool_until = None;
                    // Keep `episode` monotonic and `notifying_episode` intact so an in-flight outage notice
                    // for this episode detects the recovery when it completes and emits the recovery notice.
                }
                Err(failure) if failure.helper_down() => {
                    if !state.down {
                        state.down = true;
                        state.told = false;
                        state.episode = state.episode.wrapping_add(1);
                    }
                    state.cool_until = Some(Instant::now() + COOL);
                    if !state.told && state.notifying_episode != Some(state.episode) {
                        state.notifying_episode = Some(state.episode);
                        notify_down = true;
                    }
                }
                Err(Failure::Deadline) => state.cool_until = Some(Instant::now() + COOL),
                Err(_) => {}
            }
            (was_down, was_told, state.episode, notify_down)
        };
        if let Err(failure) = outcome {
            let kind = if failure.skipped() { Outcome::Skipped } else { Outcome::Failed };
            crate::recovery_log::record(&self.context, Trigger::Turn, Component::Stt, "voice-transcription", kind, failure.reason());
            if failure.helper_down() && !was_down {
                crate::recovery_log::record(
                    &self.context,
                    Trigger::Turn,
                    Component::Stt,
                    "voice-transcription-unavailable",
                    Outcome::Failed,
                    failure.reason(),
                );
            }
            if notify_down {
                let admitted = self.notifier.notify(
                    &self.context,
                    cfg,
                    &format!("语音转文字暂不可用：{}。语音消息先以「[语音]」交给对话，恢复后自动继续。", failure.owner_reason()),
                    DOWN_KEY,
                );
                let send_recovery = {
                    let mut state = self.health.lock().unwrap_or_else(|p| p.into_inner());
                    if state.notifying_episode == Some(episode) {
                        state.notifying_episode = None;
                    }
                    if admitted {
                        if state.down {
                            if state.episode == episode {
                                state.told = true;
                            }
                            // Even if a stale Episode 1 notice returned after recovery + Episode 2
                            // started, `state.down` is currently true so we must not mark Episode 2
                            // told or emit a recovery notice while Episode 2 is down.
                            false
                        } else {
                            // An `Ok`/`Empty` settlement cleared `down` before `told` became true,
                            // so that settlement saw `was_told == false` and skipped the recovery notice.
                            // Even if a newer episode also started and recovered before this notify
                            // returned (e.g. its `DOWN_KEY` was rate-limited), emitting `UP_KEY` while
                            // `!state.down` ensures recovery is not dropped.
                            true
                        }
                    } else {
                        false
                    }
                };
                if send_recovery {
                    self.notifier.notify(&self.context, cfg, "语音转文字已恢复。", UP_KEY);
                }
            }
        }
        if matches!(outcome, Ok(()) | Err(Failure::Empty)) && was_down {
            crate::recovery_log::record(
                &self.context,
                Trigger::Turn,
                Component::Stt,
                "voice-transcription-recovered",
                Outcome::Ok,
                "the transcription helper answered again",
            );
            if was_told {
                self.notifier.notify(&self.context, cfg, "语音转文字已恢复。", UP_KEY);
            }
        }
    }

    #[cfg(test)]
    async fn for_message(
        &self,
        cfg: &Value,
        key: &str,
        inbound_key: &str,
        message: &Value,
    ) -> Option<String> {
        self.for_message_detailed(cfg, key, inbound_key, message)
            .await
            .map(|record| format_transcript(cfg, &record))
    }

    async fn for_message_detailed(
        &self,
        cfg: &Value,
        key: &str,
        inbound_key: &str,
        message: &Value,
    ) -> Option<TranscriptRecord> {
        let settings = Settings::from_config(cfg);
        if !is_opted_in(&self.context, cfg, key) {
            return None;
        }
        let url = record_url(message)?;
        if let Some(cached) = self.cached_record(inbound_key).await {
            return Some(cached);
        }
        let cool_until = self.health.lock().unwrap_or_else(|p| p.into_inner()).cool_until;
        if cooling(cool_until, Instant::now()) {
            self.settle(cfg, Err(Failure::Cooling));
            return None;
        }
        let Some(permit) = RunningGuard::claim(&self.running) else {
            self.settle(cfg, Err(Failure::Busy));
            return None;
        };
        let Some(engine) = self.backend.resolve(&self.context, cfg) else {
            self.settle(cfg, Err(Failure::NotConfigured));
            return None;
        };
        let deadline = Instant::now() + settings.timeout;
        let overall_deadline = deadline + GRACE;
        let task_context = self.context.clone();
        let fetcher = Arc::clone(&self.fetcher);
        let limits = settings.limits;
        let task = tokio::task::spawn_blocking(
            move || -> (Result<TranscriptRecord, Failure>, RunningGuard) {
                let result = transcribe_record_structured(
                    &task_context,
                    &*fetcher,
                    &url,
                    limits,
                    &*engine,
                    deadline,
                );
                (result, permit)
            },
        );
        let (outcome, _permit) = match tokio::time::timeout_at(
            tokio::time::Instant::from_std(overall_deadline),
            task,
        )
        .await
        {
            Ok(Ok((result, permit))) => (result, Some(permit)),
            Ok(Err(_)) => (Err(Failure::Internal), None),
            Err(_) => (Err(Failure::Deadline), None),
        };
        if let Ok(ref record) = outcome {
            let cache_budget = overall_deadline.saturating_duration_since(Instant::now());
            let cache_stored = if cache_budget.is_zero() {
                false
            } else {
                let key = inbound_key.to_string();
                let stored = transcript_to_stored(record);
                let now = crate::parity_clock::now_ms();
                let cache_res = self
                    .journal
                    .cache_voice_transcript_record_with_budget(
                        key.clone(),
                        stored.clone(),
                        now,
                        cache_budget,
                    )
                    .await;
                let remaining = overall_deadline.saturating_duration_since(Instant::now());
                let event_res = self
                    .journal
                    .set_voice_transcript_record_with_budget(key, stored, remaining)
                    .await;
                cache_res.is_ok() && event_res.is_ok()
            };
            if !cache_stored {
                self.record_store_failure(
                    "the transcript could not be kept; a replay of this message transcribes it again",
                );
            }
        }
        self.settle(cfg, outcome.as_ref().map(|_| ()).map_err(|failure| *failure));
        outcome.ok()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TranscriptCues {
    pub(crate) emotion: Option<String>,
    pub(crate) events: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TranscriptRecord {
    pub(crate) text: String,
    pub(crate) cues: TranscriptCues,
}

/// Per-runtime inbound voice transcription coordinator owning its `AudioFetcher`, `Transcriber`,
/// `OutageNotifier`, cooldown/health state, single-slot concurrency guard, and settled background handles.
pub(crate) struct VoiceTranscriber {
    core: Arc<VoiceCore>,
    tx: tokio::sync::mpsc::UnboundedSender<SettledInternal>,
    rx: tokio::sync::mpsc::UnboundedReceiver<SettledInternal>,
    notify: Arc<tokio::sync::Notify>,
    seq: u64,
    handles: HashMap<u64, ActiveHandle>,
}

impl Drop for VoiceTranscriber {
    fn drop(&mut self) {
        self.cancel_all();
    }
}

impl VoiceTranscriber {
    pub(crate) fn new(context: RuntimeContext, journal: SharedJournal) -> Self {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        Self {
            core: Arc::new(VoiceCore {
                context,
                journal,
                fetcher: Arc::new(SafeAudioFetcher),
                backend: TranscriberBackend::Http(Arc::new(crate::loopback_http::TcpTransport)),
                notifier: Arc::new(AdminOutageNotifier),
                health: Mutex::new(Health::default()),
                running: Arc::new(AtomicBool::new(false)),
            }),
            tx,
            rx,
            notify: Arc::new(tokio::sync::Notify::new()),
            seq: 0,
            handles: HashMap::new(),
        }
    }

    #[cfg(test)]
    fn update_core(&mut self, f: impl FnOnce(&mut VoiceCore)) {
        if let Some(core) = Arc::get_mut(&mut self.core) {
            f(core);
            return;
        }
        let mut cloned = VoiceCore {
            context: self.core.context.clone(),
            journal: self.core.journal.clone(),
            fetcher: Arc::clone(&self.core.fetcher),
            backend: self.core.backend.clone(),
            notifier: Arc::clone(&self.core.notifier),
            health: Mutex::new(*self.core.health.lock().unwrap_or_else(|p| p.into_inner())),
            running: Arc::clone(&self.core.running),
        };
        f(&mut cloned);
        self.core = Arc::new(cloned);
    }

    #[cfg(test)]
    pub(crate) fn with_fetcher(mut self, fetcher: Arc<dyn AudioFetcher>) -> Self {
        self.update_core(|core| core.fetcher = fetcher);
        self
    }

    #[cfg(test)]
    pub(crate) fn with_transcriber(mut self, transcriber: Arc<dyn Transcriber>) -> Self {
        self.update_core(|core| core.backend = TranscriberBackend::Fixed(transcriber));
        self
    }

    #[cfg(test)]
    pub(crate) fn with_transport(mut self, transport: Arc<dyn crate::loopback_http::Transport>) -> Self {
        self.update_core(|core| core.backend = TranscriberBackend::Http(transport));
        self
    }

    #[cfg(test)]
    pub(crate) fn with_notifier(mut self, notifier: Arc<dyn OutageNotifier>) -> Self {
        self.update_core(|core| core.notifier = notifier);
        self
    }

    /// Preflight before deciding whether to offload transcription off the hub:
    /// `NotApplicable` for non-opted-in conversations or non-voice messages, `Cached(label)` for a
    /// valid cached or journaled transcript, and `Pending` when the record needs background transcription.
    #[cfg(test)]
    pub(crate) async fn preflight(
        &self,
        cfg: &Value,
        key: &str,
        inbound_key: &str,
        message: &Value,
    ) -> Preflight {
        match self.preflight_detailed(cfg, key, inbound_key, message).await {
            PreflightDetailed::NotApplicable => Preflight::NotApplicable,
            PreflightDetailed::Cached(record) => Preflight::Cached(format_transcript(cfg, &record)),
            PreflightDetailed::Pending => Preflight::Pending,
        }
    }

    pub(crate) async fn preflight_detailed(
        &self,
        cfg: &Value,
        key: &str,
        inbound_key: &str,
        message: &Value,
    ) -> PreflightDetailed {
        if !is_opted_in(&self.core.context, cfg, key) || record_url(message).is_none() {
            return PreflightDetailed::NotApplicable;
        }
        if let Some(cached) = self.core.cached_record(inbound_key).await {
            return PreflightDetailed::Cached(cached);
        }
        PreflightDetailed::Pending
    }

    /// `[语音转文字] <transcript>` for `message`'s voice record, or `None` to keep `[语音]`.
    #[cfg(test)]
    pub(crate) async fn for_message(
        &self,
        cfg: &Value,
        key: &str,
        inbound_key: &str,
        message: &Value,
    ) -> Option<String> {
        self.core.for_message(cfg, key, inbound_key, message).await
    }

    pub(crate) async fn for_message_detailed(
        &self,
        cfg: &Value,
        key: &str,
        inbound_key: &str,
        message: &Value,
    ) -> Option<TranscriptRecord> {
        self.core
            .for_message_detailed(cfg, key, inbound_key, message)
            .await
    }

    /// Spawn a settled background transcription job bounded by `timeoutMs + GRACE + HOLD_MARGIN`.
    pub(crate) fn submit(
        &mut self,
        cfg: &Value,
        key: &str,
        inbound_key: &str,
        message: &Value,
        token: &str,
    ) -> u64 {
        self.seq = self.seq.wrapping_add(1);
        let id = self.seq;
        let timeout = Settings::from_config(cfg).timeout;
        let deadline = Instant::now() + timeout + GRACE + HOLD_MARGIN;
        let core = Arc::clone(&self.core);
        let tx = self.tx.clone();
        let notify = Arc::clone(&self.notify);
        let stt_cfg = cfg.clone();
        let stt_key = key.to_string();
        let stt_inbound = inbound_key.to_string();
        let stt_msg = message.clone();
        let stt_token = token.to_string();
        let task = tokio::spawn(async move {
            let record = core
                .for_message_detailed(&stt_cfg, &stt_key, &stt_inbound, &stt_msg)
                .await;
            let label = record.as_ref().map(|r| format_transcript(&stt_cfg, r));
            let _ = tx.send(SettledInternal {
                job: SettledJob {
                    id,
                    key: stt_key,
                    token: stt_token,
                    label,
                },
                record,
            });
            notify.notify_one();
        });
        self.handles.insert(
            id,
            ActiveHandle {
                key: key.to_string(),
                token: token.to_string(),
                deadline,
                task,
            },
        );
        id
    }

    #[cfg(test)]
    pub(crate) fn has_pending(&self) -> bool {
        !self.handles.is_empty()
    }

    pub(crate) async fn notified(&self) {
        if let Some(earliest) = self.handles.values().map(|h| h.deadline).min() {
            tokio::select! {
                _ = self.notify.notified() => {}
                _ = tokio::time::sleep_until(tokio::time::Instant::from_std(earliest)) => {}
            }
        } else {
            self.notify.notified().await;
        }
    }

    #[cfg(test)]
    pub(crate) fn drain_settled(&mut self) -> Vec<SettledJob> {
        self.drain_settled_at(Instant::now())
    }

    pub(crate) fn drain_settled_detailed(&mut self) -> Vec<(SettledJob, Option<TranscriptRecord>)> {
        self.drain_settled_internal_at(Instant::now())
            .into_iter()
            .map(|item| (item.job, item.record))
            .collect()
    }

    #[cfg(test)]
    fn drain_settled_at(&mut self, now: Instant) -> Vec<SettledJob> {
        self.drain_settled_internal_at(now)
            .into_iter()
            .map(|item| item.job)
            .collect()
    }

    fn drain_settled_internal_at(&mut self, now: Instant) -> Vec<SettledInternal> {
        let mut settled = Vec::new();
        while let Ok(done) = self.rx.try_recv() {
            if self.handles.remove(&done.job.id).is_some() {
                settled.push(done);
            }
        }
        let expired: Vec<u64> = self
            .handles
            .iter()
            .filter(|(_, handle)| now >= handle.deadline)
            .map(|(id, _)| *id)
            .collect();
        for id in expired {
            if let Some(handle) = self.handles.remove(&id) {
                handle.task.abort();
                settled.push(SettledInternal {
                    job: SettledJob {
                        id,
                        key: handle.key,
                        token: handle.token,
                        label: None,
                    },
                    record: None,
                });
            }
        }
        settled
    }

    pub(crate) fn cancel_conversation(&mut self, key: &str) {
        let ids: Vec<u64> = self
            .handles
            .iter()
            .filter(|(_, handle)| handle.key == key)
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            if let Some(handle) = self.handles.remove(&id) {
                handle.task.abort();
            }
        }
    }

    pub(crate) fn cancel_all(&mut self) {
        for (_, handle) in self.handles.drain() {
            handle.task.abort();
        }
    }

    #[cfg(test)]
    pub(crate) fn pending_deadline(&self, id: u64) -> Option<Instant> {
        self.handles.get(&id).map(|h| h.deadline)
    }

    #[cfg(test)]
    pub(crate) fn claim_running(&self) -> Option<RunningGuard> {
        RunningGuard::claim(&self.core.running)
    }

    #[cfg(test)]
    pub(crate) fn expire_cooldown(&self) {
        self.core.health.lock().unwrap_or_else(|p| p.into_inner()).cool_until =
            Instant::now().checked_sub(Duration::from_millis(1));
    }

    #[cfg(test)]
    pub(crate) fn health_snapshot(&self) -> (bool, bool, Option<Instant>) {
        let state = self.core.health.lock().unwrap_or_else(|p| p.into_inner());
        (state.down, state.told, state.cool_until)
    }

    #[cfg(test)]
    pub(crate) fn settle_outcome(&self, cfg: &Value, outcome: Result<(), Failure>) {
        self.core.settle(cfg, outcome);
    }

    #[cfg(test)]
    pub(crate) fn notify_with(&self, cfg: &Value, text: &str, key: &str) -> bool {
        self.core.notifier.notify(&self.core.context, cfg, text, key)
    }
}

#[cfg(test)]
#[path = "voice_stt_tests.rs"]
pub(crate) mod tests;
