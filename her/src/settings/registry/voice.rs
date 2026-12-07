//! Live settings for voice admission, processing limits, readback, inbound transcription and local TTS.

use crate::settings::{
    kinds::{Choice, EmotionRefsMap, FileRule, Integer, LoopbackOrigin, PlainString, SettingKind, Switch, VoiceNumber},
    ConversationSetting, Setting,
};

const fn voice(key: &'static str, pointer: &'static str, kind: &'static dyn SettingKind, label: &'static str, hint: &'static str) -> Setting {
    Setting { key, pointer, kind, applies: "live", group: "voice", label, hint, chat: false, secret: false }
}

pub(crate) const VOICE_ENABLED: Setting = voice(
    "socialV2.voice.enabled", "/socialV2/voice/enabled", &Switch::new(false),
    "AI voice", "Allows voice tools. Operator sends are separately authorized.",
);
pub(crate) const VOICE_MAX_SECONDS: Setting = voice(
    "socialV2.voice.maxSeconds", "/socialV2/voice/maxSeconds",
    &VoiceNumber { max: crate::voice::QQ_MAX_SECONDS, default: crate::voice::QQ_MAX_SECONDS, duration: true },
    "Voice duration", "Positive seconds, up to QQ's fixed 60-second ceiling.",
);
pub(crate) const VOICE_MAX_BYTES: Setting = voice(
    "socialV2.voice.maxBytes", "/socialV2/voice/maxBytes",
    &Integer { min: 1, max: 100 * 1024 * 1024, default: Some(crate::voice::DEFAULT_MAX_BYTES as i64), file: FileRule::VoiceBytes },
    "Voice size", "Maximum source file size in bytes.",
);
pub(crate) const VOICE_MAX_MINUTE: Setting = voice(
    "socialV2.voice.maxPerMinute", "/socialV2/voice/maxPerMinute",
    &VoiceNumber { max: 60.0, default: 2.0, duration: false },
    "Voice sends per minute", "The minute budget for confirmed voice sends. Zero disables this budget.",
);
pub(crate) const VOICE_MAX_HOUR: Setting = voice(
    "socialV2.voice.maxPerHour", "/socialV2/voice/maxPerHour",
    &VoiceNumber { max: 600.0, default: 10.0, duration: false },
    "Voice sends per hour", "The hour budget for confirmed voice sends. Zero disables this budget.",
);
pub(crate) const VOICE_AUTO_READBACK: Setting = voice(
    "socialV2.voice.autoReadback", "/socialV2/voice/autoReadback", &Switch::new(true),
    "Voice readback", "Reads the delivered recording back for confirmation.",
);
pub(crate) const VOICE_STT_ENABLED: Setting = voice(
    "voiceTranscription.enabled", "/voiceTranscription/enabled", &Switch::new(false),
    "Voice transcription", "Transcribes inbound QQ voice messages locally by default across conversations.",
);
pub(crate) const VOICE_STT_EMOTION_ENABLED: Setting = voice(
    "voiceTranscription.emotionEnabled", "/voiceTranscription/emotionEnabled", &Switch::new(true),
    "Voice transcription emotion cues", "Includes detected speaker emotion and acoustic event hints when inbound voice transcription is enabled.",
);
pub(crate) const VOICE_STT_HELPER: Setting = voice(
    "voiceTranscription.helper", "/voiceTranscription/helper", &LoopbackOrigin,
    "Voice transcription helper", "Loopback HTTP origin (http://<loopback IP>:<port>) for the local transcription helper; leave unset to use dependencies.json.",
);
pub(crate) const VOICE_STT_MAX_BYTES: Setting = voice(
    "voiceTranscription.maxBytes", "/voiceTranscription/maxBytes",
    &Integer { min: 65_536, max: 4_194_304, default: Some(1_048_576), file: FileRule::Clamp },
    "Voice transcription max bytes", "Maximum inbound voice download size in bytes (64 KiB to 4 MiB).",
);
pub(crate) const VOICE_STT_MAX_SECONDS: Setting = voice(
    "voiceTranscription.maxSeconds", "/voiceTranscription/maxSeconds",
    &Integer { min: 1, max: 60, default: Some(60), file: FileRule::Clamp },
    "Voice transcription max seconds", "Maximum inbound SILK voice duration in seconds (1 to 60).",
);
pub(crate) const VOICE_STT_TIMEOUT_MS: Setting = voice(
    "voiceTranscription.timeoutMs", "/voiceTranscription/timeoutMs",
    &Integer { min: 1_000, max: 20_000, default: Some(8_000), file: FileRule::Clamp },
    "Voice transcription timeout", "Total milliseconds allowed for downloading and transcribing one voice message (1000 to 20000).",
);
pub(crate) const VOICE_TTS_ENABLED: Setting = voice(
    "socialV2.voice.tts.enabled", "/socialV2/voice/tts/enabled", &Switch::new(false),
    "Voice synthesis (TTS)", "Allows local text-to-speech synthesis via the voice tool by default across conversations.",
);
pub(crate) const VOICE_TTS_ENDPOINT: Setting = voice(
    "socialV2.voice.tts.endpoint", "/socialV2/voice/tts/endpoint", &LoopbackOrigin,
    "TTS engine endpoint", "Loopback HTTP origin (http://<loopback IP>:<port>) for the local GPT-SoVITS service.",
);
pub(crate) const VOICE_TTS_MAX_CHARS: Setting = voice(
    "socialV2.voice.tts.maxChars", "/socialV2/voice/tts/maxChars",
    &Integer { min: 10, max: 500, default: Some(200), file: FileRule::Clamp },
    "TTS max characters", "Maximum characters allowed per synthesized voice message (10 to 500).",
);
pub(crate) const VOICE_TTS_TIMEOUT_MS: Setting = voice(
    "socialV2.voice.tts.timeoutMs", "/socialV2/voice/tts/timeoutMs",
    &Integer { min: 2_000, max: 60_000, default: Some(30_000), file: FileRule::Clamp },
    "TTS timeout", "Total milliseconds allowed for local speech synthesis (2000 to 60000).",
);
pub(crate) const VOICE_TTS_REF_AUDIO: Setting = voice(
    "socialV2.voice.tts.refAudioPath", "/socialV2/voice/tts/refAudioPath",
    &PlainString { max_chars: 512, single_line: true, default: "" },
    "TTS reference audio", "Reference audio clip path inside the runtime voice library or resources directory.",
);
pub(crate) const VOICE_TTS_PROMPT_TEXT: Setting = voice(
    "socialV2.voice.tts.promptText", "/socialV2/voice/tts/promptText",
    &PlainString { max_chars: 1_000, single_line: false, default: "" },
    "TTS prompt text", "Transcript of the reference audio clip passed to GPT-SoVITS.",
);
pub(crate) const VOICE_TTS_PROMPT_LANG: Setting = voice(
    "socialV2.voice.tts.promptLang", "/socialV2/voice/tts/promptLang",
    &Choice { options: &["zh", "en", "ja", "yue", "ko"], default: "zh" },
    "TTS prompt language", "Language code of the reference audio transcript.",
);
pub(crate) const VOICE_TTS_TEXT_LANG: Setting = voice(
    "socialV2.voice.tts.textLang", "/socialV2/voice/tts/textLang",
    &Choice { options: &["auto", "zh", "en", "ja", "yue", "ko"], default: "auto" },
    "TTS text language", "Target language code for synthesized speech.",
);
pub(crate) const VOICE_TTS_EMOTION_REFS: Setting = voice(
    "socialV2.voice.tts.emotionRefs", "/socialV2/voice/tts/emotionRefs",
    &EmotionRefsMap,
    "TTS emotion references", "Maps emotions (neutral, happy, sad, angry, gentle, playful) to reference audio { refAudioPath, promptText, promptLang? }.",
);

pub(super) const SETTINGS: &[Setting] = &[
    VOICE_ENABLED, VOICE_MAX_SECONDS, VOICE_MAX_BYTES, VOICE_MAX_MINUTE, VOICE_MAX_HOUR, VOICE_AUTO_READBACK,
    VOICE_STT_ENABLED, VOICE_STT_EMOTION_ENABLED, VOICE_STT_HELPER, VOICE_STT_MAX_BYTES, VOICE_STT_MAX_SECONDS, VOICE_STT_TIMEOUT_MS,
    VOICE_TTS_ENABLED, VOICE_TTS_ENDPOINT, VOICE_TTS_MAX_CHARS, VOICE_TTS_TIMEOUT_MS,
    VOICE_TTS_REF_AUDIO, VOICE_TTS_PROMPT_TEXT, VOICE_TTS_PROMPT_LANG, VOICE_TTS_TEXT_LANG, VOICE_TTS_EMOTION_REFS,
];

/// Whether inbound QQ voice messages are transcribed locally for one conversation; without a stored override the
/// conversation inherits `VOICE_STT_ENABLED` (or legacy `voiceTranscription.conversations`).
pub(crate) const CONVERSATION_VOICE_TRANSCRIPTION: ConversationSetting = ConversationSetting {
    key: "conversation.voiceTranscription",
    global: &VOICE_STT_ENABLED,
    label: "Voice transcription",
    hint: "Transcribe inbound QQ voice messages locally for this conversation (default off).",
};

/// Whether the AI may synthesize voice messages locally for one conversation; without a stored override the
/// conversation inherits `VOICE_TTS_ENABLED`.
pub(crate) const CONVERSATION_VOICE_TTS: ConversationSetting = ConversationSetting {
    key: "conversation.voiceTts",
    global: &VOICE_TTS_ENABLED,
    label: "Voice synthesis (TTS)",
    hint: "Allow the AI to synthesize voice messages locally for this conversation (default off).",
};

pub(super) const CONVERSATION: &[ConversationSetting] = &[CONVERSATION_VOICE_TRANSCRIPTION, CONVERSATION_VOICE_TTS];
