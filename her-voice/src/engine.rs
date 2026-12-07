//! Speech-to-text engine abstraction and test double.

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineError {
    NotReady,
    Failed(&'static str),
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotReady => f.write_str("engine_not_ready"),
            Self::Failed(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for EngineError {}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TranscribeResult {
    pub text: String,
    pub emotion: Option<String>,
    pub events: Vec<String>,
}

const MAX_EVENTS: usize = 8;

fn canonical_emotion(tag: &str) -> Option<&'static str> {
    if tag.eq_ignore_ascii_case("HAPPY") {
        Some("HAPPY")
    } else if tag.eq_ignore_ascii_case("SAD") {
        Some("SAD")
    } else if tag.eq_ignore_ascii_case("ANGRY") {
        Some("ANGRY")
    } else if tag.eq_ignore_ascii_case("NEUTRAL") {
        Some("NEUTRAL")
    } else if tag.eq_ignore_ascii_case("FEARFUL") {
        Some("FEARFUL")
    } else if tag.eq_ignore_ascii_case("DISGUSTED") {
        Some("DISGUSTED")
    } else if tag.eq_ignore_ascii_case("SURPRISED") {
        Some("SURPRISED")
    } else {
        None
    }
}

fn canonical_event(tag: &str) -> Option<&'static str> {
    if tag.eq_ignore_ascii_case("LAUGHTER") {
        Some("Laughter")
    } else if tag.eq_ignore_ascii_case("APPLAUSE") {
        Some("Applause")
    } else if tag.eq_ignore_ascii_case("CRY") || tag.eq_ignore_ascii_case("CRYING") {
        Some("Cry")
    } else if tag.eq_ignore_ascii_case("BGM") {
        Some("BGM")
    } else if tag.eq_ignore_ascii_case("COUGH") {
        Some("Cough")
    } else if tag.eq_ignore_ascii_case("SNEEZE") {
        Some("Sneeze")
    } else if tag.eq_ignore_ascii_case("BREATH") {
        Some("Breath")
    } else {
        None
    }
}

pub fn parse_sensevoice_output(raw: &str) -> TranscribeResult {
    let mut cleaned = String::with_capacity(raw.len());
    let mut emotion: Option<&'static str> = None;
    let mut events: Vec<String> = Vec::new();
    let mut rest = raw;

    while let Some(start) = rest.find("<|") {
        cleaned.push_str(&rest[..start]);
        let after_open = &rest[start + 2..];
        let Some(end) = after_open.find("|>") else {
            cleaned.push_str(&rest[start..]);
            rest = "";
            break;
        };
        let tag = after_open[..end].trim();
        if let Some(emo) = canonical_emotion(tag) {
            if emotion.is_none() || (emotion == Some("NEUTRAL") && emo != "NEUTRAL") {
                emotion = Some(emo);
            }
        } else if let Some(ev) = canonical_event(tag) {
            if events.len() < MAX_EVENTS && !events.iter().any(|existing| existing == ev) {
                events.push(ev.to_string());
            }
        }
        rest = &after_open[end + 2..];
    }
    cleaned.push_str(rest);

    let normalized_text = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    TranscribeResult {
        text: normalized_text,
        emotion: emotion.map(str::to_string),
        events,
    }
}

pub trait SttEngine: Send + Sync {
    fn is_ready(&self) -> bool;
    fn transcribe(&self, pcm_16k: &[f32]) -> Result<String, EngineError>;
    fn transcribe_structured(&self, pcm_16k: &[f32]) -> Result<TranscribeResult, EngineError> {
        self.transcribe(pcm_16k)
            .map(|raw| parse_sensevoice_output(&raw))
    }
}

/// Deterministic in-memory engine for unit and integration tests.
pub struct FakeEngine {
    ready: AtomicBool,
    reply: Mutex<Result<String, EngineError>>,
    sample_counts: Mutex<Vec<usize>>,
}

impl FakeEngine {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            ready: AtomicBool::new(true),
            reply: Mutex::new(Ok(text.into())),
            sample_counts: Mutex::new(Vec::new()),
        }
    }

    pub fn failing(err: EngineError) -> Self {
        let ready = !matches!(err, EngineError::NotReady);
        Self {
            ready: AtomicBool::new(ready),
            reply: Mutex::new(Err(err)),
            sample_counts: Mutex::new(Vec::new()),
        }
    }

    pub fn set_ready(&self, ready: bool) {
        self.ready.store(ready, Ordering::Release);
    }

    pub fn set_reply(&self, reply: Result<String, EngineError>) {
        *self.reply.lock().unwrap_or_else(|p| p.into_inner()) = reply;
    }

    pub fn sample_counts(&self) -> Vec<usize> {
        self.sample_counts
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
}

impl SttEngine for FakeEngine {
    fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    fn transcribe(&self, pcm_16k: &[f32]) -> Result<String, EngineError> {
        if !self.is_ready() {
            return Err(EngineError::NotReady);
        }
        self.sample_counts
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(pcm_16k.len());
        self.reply.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}
