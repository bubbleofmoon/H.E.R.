//! Live settings for voice admission, processing limits, readback and inbound transcription.

use crate::settings::{
    kinds::{FileRule, Integer, LoopbackOrigin, SettingKind, Switch, VoiceNumber},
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

pub(super) const SETTINGS: &[Setting] = &[
    VOICE_ENABLED, VOICE_MAX_SECONDS, VOICE_MAX_BYTES, VOICE_MAX_MINUTE, VOICE_MAX_HOUR, VOICE_AUTO_READBACK,
    VOICE_STT_ENABLED, VOICE_STT_HELPER, VOICE_STT_MAX_BYTES, VOICE_STT_MAX_SECONDS, VOICE_STT_TIMEOUT_MS,
];

/// Whether inbound QQ voice messages are transcribed locally for one conversation; without a stored override the
/// conversation inherits `VOICE_STT_ENABLED` (or legacy `voiceTranscription.conversations`).
pub(crate) const CONVERSATION_VOICE_TRANSCRIPTION: ConversationSetting = ConversationSetting {
    key: "conversation.voiceTranscription",
    global: &VOICE_STT_ENABLED,
    label: "Voice transcription",
    hint: "Transcribe inbound QQ voice messages locally for this conversation (default off).",
};

pub(super) const CONVERSATION: &[ConversationSetting] = &[CONVERSATION_VOICE_TRANSCRIPTION];
