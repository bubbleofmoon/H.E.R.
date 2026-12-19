//! The memory and digest group.

use crate::settings::kinds::{Choice, FileRule, Integer, Switch};
use crate::settings::{ConversationSetting, Setting};

pub(crate) const LEARNING_MODE: Setting = Setting {
    key: "memory.learning.mode",
    pointer: "/memory/learning/mode",
    kind: &Choice { options:&["disabled","scheduled","shared"], default:"scheduled" },
    applies: "live",
    group: "memory and digest",
    label: "Learning from conversations",
    hint: "Allow scheduled Digest only, also allow eligible background summaries to share it, or disable learning. This does not switch automatic recall.",
    chat: false,
    secret: false,
};

pub(crate) const TEMPORARY: Setting = Setting {
    key: "memory.temporary",
    pointer: "/memory/temporary",
    kind: &Switch::new(false),
    applies: "live",
    group: "memory and digest",
    label: "Temporary by default",
    hint: "Keep working continuity without learning from new conversation evidence.",
    chat: false,
    secret: false,
};

pub(super) const CONVERSATION: &[ConversationSetting] = &[ConversationSetting {
    key: "conversation.temporary",
    global: &TEMPORARY,
    label: "Temporary conversation",
    hint: "Exclude new messages from long-term learning, including after this is switched off.",
}];

const RECALL_ENABLED: Setting = Setting {
    key: "memory.enabled",
    pointer: "/memory/enabled",
    kind: &Switch::new(true),
    applies: "next wake",
    group: "memory and digest",
    label: "Automatic recall",
    hint: "Include eligible memories when preparing a companion request. Learning and summaries have separate controls.",
    chat: false,
    secret: false,
};

pub(crate) const RELATED_TOP_K: Setting = Setting {
    key: "memory.inject.relatedTopK",
    pointer: "/memory/inject/relatedTopK",
    kind: &Integer { min: 1, max: 20, default: Some(3), file: FileRule::Round },
    applies: "next wake",
    group: "memory and digest",
    label: "Recalled memories per wake",
    hint: "Requested recall depth for a wake, with a delivery cap of five memories.",
    chat: true,
    secret: false,
};

pub(crate) const AUTO_FLUSH_ENABLED: Setting = Setting {
    key: "memory.autoFlush.enabled",
    pointer: "/memory/autoFlush/enabled",
    kind: &Switch::new(true),
    applies: "live",
    group: "memory and digest",
    label: "Scheduled digest",
    hint: "Enables the daily digest and the backlog check.",
    chat: true,
    secret: false,
};

pub(crate) const AUTO_FLUSH_CONTEXT_PCT: Setting = Setting {
    key: "memory.autoFlush.contextPct",
    pointer: "/memory/autoFlush/contextPct",
    kind: &Integer { min: 1, max: 100, default: Some(70), file: FileRule::JsRound },
    applies: "live",
    group: "memory and digest",
    label: "Digest check threshold",
    hint: "Percent of the recent-message limit needed by the backlog check.",
    chat: true,
    secret: false,
};

pub(crate) const AUTO_FLUSH_MAX_SESSIONS: Setting = Setting {
    key: "memory.autoFlush.maxSessionsPerDay",
    pointer: "/memory/autoFlush/maxSessionsPerDay",
    kind: &Integer { min: 0, max: 100, default: Some(8), file: FileRule::JsTruncate },
    applies: "live",
    group: "memory and digest",
    label: "Conversations digested per run",
    hint: "Maximum number of conversations written by one run. Zero disables writes.",
    chat: true,
    secret: false,
};

pub(crate) const AUTO_FLUSH_MIN_INTERVAL: Setting = Setting {
    key: "memory.autoFlush.minIntervalMinutes",
    pointer: "/memory/autoFlush/minIntervalMinutes",
    kind: &Integer { min: 0, max: 1440, default: Some(60), file: FileRule::JsRound },
    applies: "live",
    group: "memory and digest",
    label: "Minutes between digests",
    hint: "Minimum time between attempts for the same conversation.",
    chat: false,
    secret: false,
};

pub(crate) const DIGEST_MAX_INPUT_CHARS: Setting = Setting {
    key: "memory.digest.maxInputChars",
    pointer: "/memory/digest/maxInputChars",
    kind: &Integer { min: 1000, max: 100000, default: Some(12_000), file: FileRule::Clamp },
    applies: "live",
    group: "memory and digest",
    label: "Digest input characters",
    hint: "Maximum characters included in a digest request.",
    chat: false,
    secret: false,
};

pub(crate) const DIGEST_DAILY_TOKEN_CAP: Setting = Setting {
    key: "memory.digest.dailyTokenCap",
    pointer: "/memory/digest/dailyTokenCap",
    kind: &Integer { min: 0, max: 10_000_000, default: Some(50_000), file: FileRule::Clamp },
    applies: "live",
    group: "memory and digest",
    label: "Daily digest token cap",
    hint: "Maximum prompt plus completion tokens the digest may spend per day. Zero pauses digest calls.",
    chat: false,
    secret: false,
};

pub(crate) const CARDS_PRIVATE_APPROVAL: Setting = Setting {
    key: "memory.cards.privateApproval",
    pointer: "/memory/cards/privateApproval",
    kind: &Choice { options: &["auto", "manual"], default: "auto" },
    applies: "live",
    group: "memory and digest",
    label: "Owner private card approval",
    hint: "Whether owner-private impression card rebuilds take effect automatically or wait for console approval.",
    chat: false,
    secret: false,
};

pub(crate) const CARDS_MAX_TOKENS: Setting = Setting {
    key: "memory.cards.maxTokens",
    pointer: "/memory/cards/maxTokens",
    kind: &Integer { min: 50, max: 4000, default: Some(600), file: FileRule::Clamp },
    applies: "live",
    group: "memory and digest",
    label: "Impression card token cap",
    hint: "Estimated token cap per impression card; excess detail moves into linked notes.",
    chat: false,
    secret: false,
};

pub(crate) const LAYER_IDENTITY: Setting = Setting {
    key: "memory.layers.identityTokens",
    pointer: "/memory/layers/identityTokens",
    kind: &Integer { min: 1, max: 100000, default: Some(1_500), file: FileRule::Default },
    applies: "next wake",
    group: "memory and digest",
    label: "Identity layer budget",
    hint: "Estimated tokens for the Identity layer.",
    chat: false,
    secret: false,
};

pub(crate) const LAYER_RELATIONSHIP: Setting = Setting {
    key: "memory.layers.relationshipTokens",
    pointer: "/memory/layers/relationshipTokens",
    kind: &Integer { min: 1, max: 100000, default: Some(1_500), file: FileRule::Default },
    applies: "next wake",
    group: "memory and digest",
    label: "Relationship layer budget",
    hint: "Estimated tokens for the Relationship layer.",
    chat: false,
    secret: false,
};

pub(crate) const LAYER_CONVERSATION: Setting = Setting {
    key: "memory.layers.conversationTokens",
    pointer: "/memory/layers/conversationTokens",
    kind: &Integer { min: 1, max: 100000, default: Some(800), file: FileRule::Default },
    applies: "next wake",
    group: "memory and digest",
    label: "Conversation layer budget",
    hint: "Estimated tokens for the Conversation layer.",
    chat: false,
    secret: false,
};

pub(crate) const LAYER_MATERIAL: Setting = Setting {
    key: "memory.layers.materialTokens",
    pointer: "/memory/layers/materialTokens",
    kind: &Integer { min: 1, max: 100000, default: Some(1_000), file: FileRule::Default },
    applies: "next wake",
    group: "memory and digest",
    label: "Material layer budget",
    hint: "Estimated tokens for the Material layer.",
    chat: false,
    secret: false,
};

pub(crate) const MATERIAL_ITEMS: Setting = Setting {
    key: "memory.layers.materialItems",
    pointer: "/memory/layers/materialItems",
    kind: &Integer { min: 1, max: 20, default: None, file: FileRule::Default },
    applies: "next wake",
    group: "memory and digest",
    label: "Material layer items",
    hint: "Reset to follow the configured recall depth, with five items when it is unset.",
    chat: false,
    secret: false,
};

/// A configured integer recall depth is the inherited item limit; use five when no valid depth was set.
pub(crate) fn material_item_limit(document: &serde_json::Value) -> usize {
    MATERIAL_ITEMS.read(document).as_i64().or_else(|| {
        RELATED_TOP_K.found_in(document).and_then(|value| RELATED_TOP_K.normalize(value)).and_then(|value| value.as_i64())
    }).unwrap_or(5) as usize
}

pub(super) const SETTINGS: &[Setting] = &[
    LEARNING_MODE,
    TEMPORARY,
    RECALL_ENABLED,
    RELATED_TOP_K,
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
];
