//! SenseVoice-Small int8 + optional Silero VAD engine backed by `sherpa-onnx` 2.0.1.

use crate::engine::{EngineError, SttEngine};
use sherpa_onnx::{
    OfflineRecognizer, OfflineRecognizerConfig, OfflineSenseVoiceModelConfig, SileroVadModelConfig,
    VadModelConfig, VoiceActivityDetector,
};
use std::fmt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

const SAMPLE_RATE_HZ: i32 = 16_000;
const VAD_WINDOW_SAMPLES: usize = 512;

#[derive(Debug)]
pub struct SherpaError(String);

impl fmt::Display for SherpaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SherpaError {}

struct SherpaInner {
    recognizer: OfflineRecognizer,
    vad: Option<VoiceActivityDetector>,
}

pub struct SherpaEngine {
    ready: AtomicBool,
    /// Leaf lock: the sole mutex in `SherpaEngine`, never nested with another lock.
    inner: Mutex<SherpaInner>,
}

impl SherpaEngine {
    pub fn load(model_dir: &Path, threads: usize, max_seconds: u64) -> Result<Self, SherpaError> {
        if !model_dir.is_dir() {
            return Err(SherpaError("model directory does not exist".into()));
        }
        let model_path = model_dir.join("model.int8.onnx");
        if !model_path.is_file() {
            return Err(SherpaError(
                "missing model.int8.onnx in model directory".into(),
            ));
        }
        let tokens_path = model_dir.join("tokens.txt");
        if !tokens_path.is_file() {
            return Err(SherpaError("missing tokens.txt in model directory".into()));
        }

        let model_str = model_path
            .to_str()
            .ok_or_else(|| SherpaError("model path is not valid UTF-8".into()))?;
        let tokens_str = tokens_path
            .to_str()
            .ok_or_else(|| SherpaError("tokens path is not valid UTF-8".into()))?;

        let mut config = OfflineRecognizerConfig::default();
        config.feat_config.sample_rate = SAMPLE_RATE_HZ;
        config.feat_config.feature_dim = 80;
        config.model_config.sense_voice = OfflineSenseVoiceModelConfig {
            model: Some(model_str.to_string()),
            language: Some("auto".to_string()),
            use_itn: true,
        };
        config.model_config.tokens = Some(tokens_str.to_string());
        config.model_config.num_threads = threads as i32;
        config.model_config.provider = Some("cpu".to_string());
        config.model_config.debug = false;

        let recognizer = OfflineRecognizer::create(&config)
            .ok_or_else(|| SherpaError("failed to initialize SenseVoice recognizer".into()))?;

        let vad_path = model_dir.join("silero_vad.onnx");
        let vad = if vad_path.is_file() {
            let vad_str = vad_path
                .to_str()
                .ok_or_else(|| SherpaError("VAD model path is not valid UTF-8".into()))?;
            let vad_config = VadModelConfig {
                silero_vad: SileroVadModelConfig {
                    model: Some(vad_str.to_string()),
                    threshold: 0.5,
                    min_silence_duration: 0.5,
                    min_speech_duration: 0.1,
                    window_size: VAD_WINDOW_SAMPLES as i32,
                    max_speech_duration: max_seconds as f32,
                },
                ten_vad: Default::default(),
                sample_rate: SAMPLE_RATE_HZ,
                num_threads: 1,
                provider: Some("cpu".to_string()),
                debug: false,
            };
            let detector = VoiceActivityDetector::create(&vad_config, (max_seconds as f32) + 5.0)
                .ok_or_else(|| SherpaError("failed to initialize Silero VAD".into()))?;
            Some(detector)
        } else {
            None
        };

        Ok(Self {
            ready: AtomicBool::new(true),
            inner: Mutex::new(SherpaInner { recognizer, vad }),
        })
    }

    pub fn has_vad(&self) -> bool {
        self.inner
            .lock()
            .map(|guard| guard.vad.is_some())
            .unwrap_or(false)
    }
}

impl SttEngine for SherpaEngine {
    fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    fn transcribe(&self, pcm_16k: &[f32]) -> Result<String, EngineError> {
        if !self.is_ready() {
            return Err(EngineError::NotReady);
        }
        if pcm_16k.is_empty() {
            return Ok(String::new());
        }

        let guard = self
            .inner
            .lock()
            .map_err(|_| EngineError::Failed("engine_lock_poisoned"))?;

        if let Some(vad) = &guard.vad {
            vad.reset();
            vad.clear();
            for chunk in pcm_16k.chunks(VAD_WINDOW_SAMPLES) {
                vad.accept_waveform(chunk);
            }
            vad.flush();

            let mut segments = Vec::new();
            while let Some(seg) = vad.front() {
                let samples = seg.samples();
                if !samples.is_empty() {
                    let stream = guard.recognizer.create_stream();
                    stream.accept_waveform(SAMPLE_RATE_HZ, samples);
                    guard.recognizer.decode(&stream);
                    if let Some(res) = stream.get_result() {
                        let trimmed = res.text.trim();
                        if !trimmed.is_empty() {
                            segments.push(trimmed.to_string());
                        }
                    }
                }
                vad.pop();
            }
            vad.reset();
            vad.clear();
            return Ok(segments.join(" "));
        }

        let stream = guard.recognizer.create_stream();
        stream.accept_waveform(SAMPLE_RATE_HZ, pcm_16k);
        guard.recognizer.decode(&stream);
        let text = stream.get_result().map(|res| res.text).unwrap_or_default();
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn load_rejects_missing_model_directory_without_panicking() {
        let missing = PathBuf::from("definitely-missing-her-voice-model-dir");
        let err = SherpaEngine::load(&missing, 4, 60)
            .err()
            .expect("missing model dir should fail");
        assert!(err.to_string().contains("model directory"));
    }
}
