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

pub trait SttEngine: Send + Sync {
    fn is_ready(&self) -> bool;
    fn transcribe(&self, pcm_16k: &[f32]) -> Result<String, EngineError>;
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
