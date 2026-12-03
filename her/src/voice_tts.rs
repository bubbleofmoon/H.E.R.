//! Local text-to-speech synthesis (#193): loopback-only GPT-SoVITS HTTP client, RAII temp WAV staging, and
//! per-conversation opt-in.

use crate::run_record::{Component, Outcome, Trigger};
use crate::runtime::{PathIntent, RuntimeArea, RuntimeContext};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PATH: &str = "/tts";
const TMP_DIR: &str = "voice/tts-tmp";
const STALE_MS: u64 = 600_000;
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Why synthesis or voice preparation failed. Symbolic names and fixed log reasons never carry audio bytes,
/// paths, URLs, tokens, or chat text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TtsFailure {
    NotConfigured,
    RefAudioMissing,
    RefAudioInvalid,
    TextTooLong,
    Unreachable,
    TimedOut,
    Refused,
    InvalidReply,
    TooLarge,
    InvalidAudio,
    TooLong,
    TempIo,
    SendFailed,
}

impl TtsFailure {
    pub(crate) fn symbol(self) -> &'static str {
        match self {
            Self::NotConfigured => "not_configured",
            Self::RefAudioMissing => "ref_audio_missing",
            Self::RefAudioInvalid => "ref_audio_invalid",
            Self::TextTooLong => "text_too_long",
            Self::Unreachable => "unreachable",
            Self::TimedOut => "timed_out",
            Self::Refused => "refused",
            Self::InvalidReply => "invalid_reply",
            Self::TooLarge => "too_large",
            Self::InvalidAudio => "invalid_audio",
            Self::TooLong => "too_long",
            Self::TempIo => "temp_io",
            Self::SendFailed => "send_failed",
        }
    }

    pub(crate) fn log_reason(self) -> &'static str {
        match self {
            Self::NotConfigured => "socialV2.voice.tts.endpoint is missing or not a loopback http origin",
            Self::RefAudioMissing => "socialV2.voice.tts.refAudioPath is missing or not found",
            Self::RefAudioInvalid => "socialV2.voice.tts.refAudioPath escapes the runtime voice library",
            Self::TextTooLong => "synthesized text exceeded socialV2.voice.tts.maxChars",
            Self::Unreachable => "the tts service did not take the request",
            Self::TimedOut => "the tts service did not answer in time",
            Self::Refused => "the tts service refused the request",
            Self::InvalidReply => "the tts service did not return a valid RIFF/WAVE clip",
            Self::TooLarge => "the synthesized wav exceeded socialV2.voice.maxBytes",
            Self::InvalidAudio => "the synthesized wav failed audio inspection",
            Self::TooLong => "the synthesized wav exceeded socialV2.voice.maxSeconds",
            Self::TempIo => "the synthesized wav could not be staged in tts-tmp",
            Self::SendFailed => "the voice message could not be delivered",
        }
    }

    pub(crate) fn outcome(self) -> Outcome {
        match self {
            Self::TextTooLong => Outcome::Skipped,
            _ => Outcome::Failed,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SynthesizeRequest {
    pub text: String,
    pub text_lang: String,
    pub ref_audio_path: String,
    pub prompt_text: String,
    pub prompt_lang: String,
}

/// Engine seam for local TTS synthesis before `deadline`.
pub(crate) trait Synthesizer {
    fn synthesize(&self, req: &SynthesizeRequest, deadline: Instant) -> Result<Vec<u8>, TtsFailure>;
}

/// Whether TTS is effectively opted in for `key`: per-conversation store override (`conversation.voiceTts`)
/// first, then global `socialV2.voice.tts.enabled` (default `false`).
pub(crate) fn is_opted_in(context: &RuntimeContext, cfg: &Value, key: &str) -> bool {
    if let Some(Value::Bool(v)) = crate::settings::conversation_value(
        context,
        key,
        crate::settings::CONVERSATION_VOICE_TTS.key,
    ) {
        return v;
    }
    crate::settings::VOICE_TTS_ENABLED.switch(cfg)
}

/// Local GPT-SoVITS HTTP/1.1 client (`POST /tts`), restricted to literal loopback IP origins.
pub(crate) struct GptSoVitsClient {
    url: String,
    max_bytes: usize,
}

impl GptSoVitsClient {
    /// Requires `http://<loopback IP literal>:<port>` with no hostname, path, query, fragment, or credentials.
    pub(crate) fn new(origin: &str, max_bytes: usize) -> Option<Self> {
        if !crate::runtime::is_loopback_http_endpoint(origin) {
            return None;
        }
        let authority = origin.strip_prefix("http://")?;
        let _: std::net::SocketAddr = authority.parse().ok()?;
        Some(Self {
            url: format!("{origin}{PATH}"),
            max_bytes,
        })
    }
}

impl Synthesizer for GptSoVitsClient {
    fn synthesize(&self, req: &SynthesizeRequest, deadline: Instant) -> Result<Vec<u8>, TtsFailure> {
        let left = remaining(deadline).ok_or(TtsFailure::TimedOut)?;
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .http1_only()
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .no_zstd()
            .connect_timeout(left)
            .timeout(left)
            .build()
            .map_err(|_| TtsFailure::Unreachable)?;
        let payload = json!({
            "text": req.text,
            "text_lang": req.text_lang,
            "ref_audio_path": req.ref_audio_path,
            "prompt_text": req.prompt_text,
            "prompt_lang": req.prompt_lang,
            "media_type": "wav",
            "streaming_mode": false,
        });
        let mut resp = client
            .post(&self.url)
            .json(&payload)
            .timeout(left)
            .send()
            .map_err(reqwest_failure)?;
        if resp.status() != reqwest::StatusCode::OK {
            return Err(TtsFailure::Refused);
        }
        let expected_len = match resp.headers().get(reqwest::header::CONTENT_LENGTH) {
            Some(header) => {
                let len = header
                    .to_str()
                    .ok()
                    .and_then(|s| s.trim().parse::<usize>().ok())
                    .ok_or(TtsFailure::InvalidReply)?;
                if len > self.max_bytes {
                    return Err(TtsFailure::TooLarge);
                }
                Some(len)
            }
            None => None,
        };
        let mut body = Vec::with_capacity(expected_len.unwrap_or(0).min(64 * 1024));
        let mut chunk = [0u8; 8192];
        loop {
            if remaining(deadline).is_none() {
                return Err(TtsFailure::TimedOut);
            }
            match resp.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if body.len().saturating_add(n) > self.max_bytes {
                        return Err(TtsFailure::TooLarge);
                    }
                    body.extend_from_slice(&chunk[..n]);
                    if expected_len.is_some_and(|len| body.len() >= len) {
                        break;
                    }
                }
                Err(error) => return Err(read_failure(error)),
            }
        }
        if expected_len.is_some_and(|len| body.len() != len) {
            return Err(TtsFailure::InvalidReply);
        }
        if body.len() < 12 || &body[0..4] != b"RIFF" || &body[8..12] != b"WAVE" {
            return Err(TtsFailure::InvalidReply);
        }
        Ok(body)
    }
}

fn remaining(deadline: Instant) -> Option<Duration> {
    deadline.checked_duration_since(Instant::now()).filter(|left| !left.is_zero())
}

fn reqwest_failure(error: reqwest::Error) -> TtsFailure {
    if error.is_timeout() {
        TtsFailure::TimedOut
    } else if error.is_redirect() {
        TtsFailure::Refused
    } else if error.is_decode() {
        TtsFailure::InvalidReply
    } else {
        TtsFailure::Unreachable
    }
}

fn read_failure(error: std::io::Error) -> TtsFailure {
    if matches!(error.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)
        || error
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<reqwest::Error>())
            .is_some_and(reqwest::Error::is_timeout)
    {
        TtsFailure::TimedOut
    } else {
        TtsFailure::InvalidReply
    }
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn parse_temp_name(name: &str) -> Option<(u32, u64)> {
    let stem = name.strip_prefix("tts-")?.strip_suffix(".wav")?;
    let mut parts = stem.splitn(3, '-');
    let pid: u32 = parts.next()?.parse().ok()?;
    let ms: u64 = parts.next()?.parse().ok()?;
    let _seq: u64 = parts.next()?.parse().ok()?;
    Some((pid, ms))
}

/// RAII temporary WAV file under `<data>/voice/tts-tmp/tts-<pid>-<ms>-<seq>.wav`.
pub(crate) struct TempWav {
    path: PathBuf,
}

impl TempWav {
    pub(crate) fn create(context: &RuntimeContext, bytes: &[u8]) -> Result<Self, TtsFailure> {
        let _ = context
            .resolve_path(RuntimeArea::Data, TMP_DIR, PathIntent::CreateDirectory)
            .map_err(|_| TtsFailure::TempIo)?;
        let _ = Self::sweep_stale(context);
        let pid = std::process::id();
        let ms = now_epoch_ms();
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let rel = format!("{TMP_DIR}/tts-{pid}-{ms}-{seq}.wav");
        let path = context
            .resolve_path(RuntimeArea::Data, &rel, PathIntent::WriteFile)
            .map_err(|_| TtsFailure::TempIo)?;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|_| TtsFailure::TempIo)?;
        if file.write_all(bytes).and_then(|()| file.flush()).is_err() {
            drop(file);
            let _ = std::fs::remove_file(&path);
            return Err(TtsFailure::TempIo);
        }
        Ok(Self { path })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn sweep_stale(context: &RuntimeContext) -> usize {
        let Ok(dir) = context.resolve_path(RuntimeArea::Data, TMP_DIR, PathIntent::ReadDirectory) else {
            return 0;
        };
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return 0;
        };
        let now = now_epoch_ms();
        let self_pid = std::process::id();
        let mut removed = 0usize;
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else { continue };
            let Some((pid, ms)) = parse_temp_name(name) else { continue };
            if pid == 0 {
                continue;
            }
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
            if !meta.is_file() || crate::guarded_file::is_link(&meta) {
                continue;
            }
            let stale_by_age = now.saturating_sub(ms) > STALE_MS;
            let dead_owner = pid != self_pid
                && matches!(crate::process_identity::identity_of(pid), Ok(None));
            if (dead_owner || (pid != self_pid && stale_by_age)) && std::fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
        removed
    }
}

impl Drop for TempWav {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

pub(crate) fn record_event(context: &RuntimeContext, outcome: Outcome, reason: &str) {
    crate::recovery_log::record(context, Trigger::Turn, Component::Tts, "voice-tts", outcome, reason);
}

#[cfg(test)]
#[path = "voice_tts_tests.rs"]
pub(crate) mod tests;
