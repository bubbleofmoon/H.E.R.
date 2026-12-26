//! The registry: one table of settings per settings group (`registry/`), joined by `registry()`. The settings kept per
//! conversation (#218) are a scope of their own (`conversation_registry()`), never in `registry()`.

mod access;
mod alerts;
mod media;
mod memory;
mod model;
mod prompt;
pub(crate) mod reply;
mod rules;
pub(crate) mod send;
pub(crate) mod wake;
mod schedule;
mod secrets;
mod stickers;
mod tools;
mod voice;

pub(crate) use schedule::{check_schedule, checks_schedule, daily, BACKUP_CLOCK, BACKUP_TIME, DIGEST_CHECK_MINUTE, DIGEST_CHECK_PHASE, DIGEST_CLOCK, DIGEST_TIME, TIME_ZONE};
pub(crate) use schedule::{REMINDER_CONVERSATION_CAP, REMINDER_HORIZON, REMINDER_REPEAT_FLOOR, REMINDER_TOTAL_CAP};
pub(crate) use secrets::{
    ADMINISTRATOR_PASSWORD, HARNESS_API_KEY, WEB_SEARCH_API_KEY, WEB_SEARCH_API_KEYS_DEEPSEEK,
    WEB_SEARCH_API_KEYS_TAVILY,
};

pub(crate) use media::{MEDIA_BYTES, MEDIA_COUNT, MEDIA_PIXELS};
pub(crate) use stickers::{warn_legacy_sticker_enabled, COLLECT_BYTES, COLLECT_ENABLED, COLLECT_HOUR, COLLECT_MINUTE, COLLECT_REMARK,
    STICKERS_ENABLED, STICKERS_IN_PROMPT, STICKERS_LIST, STICKERS_PROMPT_COUNT, STICKERS_TTL};
pub(crate) use tools::{tool_enabled, tool_switches};
pub(crate) use wake::{
    QUOTA_BACKOFF_BASE_MS, QUOTA_BACKOFF_DAILY_TOKENS_CAP, QUOTA_BACKOFF_MAX_MS,
    QUOTA_BACKOFF_SLEEP_MULTIPLIER,
};
pub(crate) use voice::{
    CONVERSATION_VOICE_TRANSCRIPTION, CONVERSATION_VOICE_TTS, VOICE_AUTO_READBACK, VOICE_ENABLED,
    VOICE_MAX_BYTES, VOICE_MAX_HOUR, VOICE_MAX_MINUTE, VOICE_MAX_SECONDS, VOICE_STT_ENABLED,
    VOICE_STT_EMOTION_ENABLED, VOICE_STT_HELPER, VOICE_STT_MAX_BYTES, VOICE_STT_MAX_SECONDS,
    VOICE_STT_TIMEOUT_MS,
    VOICE_TTS_ENABLED, VOICE_TTS_EMOTION_REFS, VOICE_TTS_ENDPOINT, VOICE_TTS_MAX_CHARS, VOICE_TTS_PROMPT_LANG,
    VOICE_TTS_PROMPT_TEXT, VOICE_TTS_REF_AUDIO, VOICE_TTS_TEXT_LANG, VOICE_TTS_TIMEOUT_MS,
};

pub(crate) use send::CONVERSATION_FORWARD_LONG_REPLIES;
pub(crate) use alerts::{ALERT_HOURLY_CAP, ALERT_KEY_WINDOW, GATEWAY_KIND, GATEWAY_SILENCE_WARN};
pub(crate) use access::{INTERCEPT_NOTIFY, OUTBOUND_GUARD, OWNER, REQUIRE_PASSWORD_LOCALLY, SECURITY_GROUP};
pub(crate) use rules::{
    ADMIT_AI as RULE_ADMIT_AI,
    CRISIS as RULE_CRISIS,
    CRISIS_ALERT as RULE_CRISIS_ALERT,
    ENCOURAGE_OTHER_RELATIONSHIPS as RULE_ENCOURAGE_OTHER_RELATIONSHIPS,
    NO_ACT_AS_OWNER as RULE_NO_ACT_AS_OWNER,
    NO_GROUP_ADMIN as RULE_NO_GROUP_ADMIN,
    NO_GROUP_REWRITE_OWNER_OR_PERSONA as RULE_NO_GROUP_REWRITE_OWNER_OR_PERSONA,
    NO_LEAKS as RULE_NO_LEAKS,
    PUSH_BACK as RULE_PUSH_BACK,
};
pub(super) use access::{ALLOW_GROUPS, ALLOW_PRIVATE, ROLLOUT_GROUPS};
pub(crate) use memory::{material_item_limit,
    RELATED_TOP_K,
    LEARNING_MODE,
    TEMPORARY,
    AUTO_FLUSH_ENABLED,
    AUTO_FLUSH_CONTEXT_PCT,
    AUTO_FLUSH_MAX_SESSIONS,
    AUTO_FLUSH_MIN_INTERVAL,
    DIGEST_MAX_INPUT_CHARS,
    DIGEST_DAILY_TOKEN_CAP,
    CARDS_PRIVATE_APPROVAL,
    CARDS_MAX_TOKENS,
    LAYER_IDENTITY,
    LAYER_RELATIONSHIP,
    LAYER_CONVERSATION,
    LAYER_MATERIAL,
    MATERIAL_ITEMS,
};
pub(crate) use model::{
    AUTOMATIC_VISUAL_INPUT, CONVERSATION_ROUTE, CONVERSATION_SEARCH, DIGEST_MODEL, DIGEST_TIMEOUT_SECS, HARNESS_API_BASE_URL,
    HARNESS_CONTEXT_TOKENS, HARNESS_DECISION_ROUTE, HARNESS_DECISION_TIMEOUT_MS,
    HARNESS_FIRST_ROUTE, HARNESS_HISTORY_SHARE,
    PREPARATION_ENABLED, PREPARATION_EXCLUSIVE, PREPARATION_DAILY_TOKEN_CAP,
    HARNESS_MODEL, HARNESS_ROUTES, HARNESS_SUMMARIES, WEB_SEARCH_MODEL, WEB_SEARCH_PROVIDER_ORDER,
    WEB_SEARCH_AUTOMATION, WEB_SEARCH_MODE, WEB_SEARCH_PROVIDER,
};

use super::{ConversationSetting, Setting};

/// The group tables in registry order, which is the order the store seeds them and the settings page lists them. A
/// group a later change adds is one more table here; the registry test checks that keys and pointers stay unique.
const GROUPS: &[&[Setting]] = &[
    reply::SETTINGS,
    wake::SETTINGS,
    send::SETTINGS,
    model::SETTINGS,
    prompt::SETTINGS,
    access::SETTINGS,
    rules::SETTINGS,
    memory::SETTINGS,
    schedule::SETTINGS,
    secrets::SETTINGS,
];

/// Global settings whose defaults and file normalization are applied by the runtime loader.
pub(super) const RESOLVED_GROUPS: &[&[Setting]] = &[memory::SETTINGS, schedule::SETTINGS];

/// Settings whose effective values are also materialized on the runtime configuration document.
pub(super) fn live_batch() -> impl Iterator<Item = &'static Setting> {
    [tools::SETTINGS, voice::SETTINGS, stickers::SETTINGS, media::SETTINGS, alerts::SETTINGS]
        .into_iter()
        .flatten()
}

/// Every setting kept per conversation, in the order the per-conversation page lists them. Each falls back to its
/// global setting or its conversation-only default (`ConversationSetting::global`).
pub(crate) fn conversation_registry() -> impl Iterator<Item = &'static ConversationSetting> {
    model::CONVERSATION
        .iter()
        .chain(voice::CONVERSATION.iter())
        .chain(send::CONVERSATION.iter())
        .chain(memory::CONVERSATION.iter())
}

/// The conversation-scoped setting with key `key`.
pub(crate) fn find_conversation(key: &str) -> Option<&'static ConversationSetting> {
    conversation_registry().find(|setting| setting.key == key)
}

/// Every setting the store accepts, in registry order. A key that is not here is refused by `apply` and ignored by
/// `overlay`. The prompt text settings (#140) are read by `prompt_text::text` and are never chat-writable, so the model
/// cannot rewrite its own prompt; neither are the security settings (#154), so it cannot widen its own access.
pub(crate) fn registry() -> impl Iterator<Item = &'static Setting> {
    GROUPS.iter().flat_map(|group| group.iter()).chain(live_batch())
}

/// The registry setting with key `key`.
pub(crate) fn find(key: &str) -> Option<&'static Setting> {
    registry().find(|setting| setting.key == key)
}

/// The registry setting the owner's chat names `name` (`Setting::chat_name`), when the chat may use it.
pub(crate) fn chat_setting(name: &str) -> Option<&'static Setting> {
    chat_registry().find(|setting| setting.chat_name() == name)
}

pub(crate) fn chat_registry() -> impl Iterator<Item = &'static Setting> {
    registry().filter(|setting| setting.chat && !setting.secret)
}
