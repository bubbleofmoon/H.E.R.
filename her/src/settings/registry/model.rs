//! The model and cost group, and the model route chosen per conversation (#162, `ConversationSetting`, the
//! conversation scope).

use crate::harness::budget::{
    CONTEXT_TOKENS_MAX, CONTEXT_TOKENS_MIN, DEFAULT_HISTORY_SHARE, HISTORY_SHARE_MAX,
    HISTORY_SHARE_MIN,
};
use crate::settings::kinds::{
    BoundedNumber, FileRule, Integer, ModelEndpoint, ModelId, OrderedList, RouteId, RouteList,
    RouteTokens, Switch,
};
use crate::settings::{ConversationSetting, Setting};

/// Read via `settings::resolve_model_endpoint_and_key` for harness turns, one-shot jobs and CLI model launches.
pub(crate) const HARNESS_API_BASE_URL: Setting = Setting {
    key: "harness.apiBaseUrl",
    pointer: "/harness/apiBaseUrl",
    kind: &ModelEndpoint,
    applies: "live",
    group: "model and cost",
    label: "Model API base URL",
    hint: "Loopback HTTP or HTTPS OpenAI-compatible base URL for harness and CLI model requests; leave unset or reset to use dependencies.json. Changing this invalidates bound model API keys until re-entered.",
    chat: false,
    secret: false,
};

/// Read by `harness::routes::chain` (the one route of a chain without `harness.routes`, which
/// `harness::one_shot` falls back to); its model id rule also checks each route's model.
pub(crate) const HARNESS_MODEL: Setting = Setting {
    key: "harness.model",
    pointer: "/harness/model",
    kind: &ModelId { default: None },
    applies: "live",
    group: "model and cost",
    label: "Conversation model",
    hint: "The relay model id harness turns use when harness.routes is not set, read when each turn starts. Neither set: harness turns fail as not configured.",
    chat: false,
    secret: false,
};

/// The explicit chain read by `harness::routes::chain` on the loader's document.
pub(crate) const HARNESS_ROUTES: Setting = Setting {
    key: "harness.routes",
    pointer: "/harness/routes",
    kind: &RouteList,
    applies: "live",
    group: "model and cost",
    label: "Model route list",
    hint: "An ordered JSON array of route objects with id and model, and optional reasoningEffort, maxOutputTokens and retry429. Reset to use harness.model alone. See Model routes for the active chain and validation errors.",
    chat: false,
    secret: false,
};

/// Read by `harness::Limits::from_config`.
pub(crate) const HARNESS_MAX_STEPS: Setting = Setting {
    key: "harness.maxSteps",
    pointer: "/harness/maxSteps",
    kind: &Integer { min: 1, max: 64, default: Some(8), file: FileRule::Clamp },
    applies: "live",
    group: "model and cost",
    label: "Model requests per turn",
    hint: "The most model requests one harness turn makes (each tool round is one more); read when each turn starts.",
    chat: false,
    secret: false,
};

/// Read by `harness::Limits::from_config`.
pub(crate) const HARNESS_MAX_TOKENS: Setting = Setting {
    key: "harness.maxTokens",
    pointer: "/harness/maxTokens",
    kind: &Integer { min: 1, max: CONTEXT_TOKENS_MAX as i64, default: Some(512_000), file: FileRule::Clamp },
    applies: "live",
    group: "model and cost",
    label: "Token budget per turn",
    hint: "The total tokens one harness turn may spend across all its model requests (1 to 10 million; effective per-request history also caps at maxTokens / maxSteps so multi-step turns checkpoint before hitting this limit). Read when each turn starts.",
    chat: false,
    secret: false,
};

/// Read by `harness::one_shot`.
pub(crate) const DIGEST_MODEL: Setting = Setting {
    key: "memory.digest.model",
    pointer: "/memory/digest/model",
    kind: &ModelId { default: None },
    applies: "live",
    group: "model and cost",
    label: "Digest model",
    hint: "The relay model id the memory digest uses; not set uses the conversation model. Read at each digest run.",
    chat: false,
    secret: false,
};

/// Read by `harness::one_shot`.
pub(crate) const DIGEST_TIMEOUT_SECS: Setting = Setting {
    key: "memory.digest.timeoutSecs",
    pointer: "/memory/digest/timeoutSecs",
    kind: &Integer { min: 1, max: 600, default: Some(120), file: FileRule::Clamp },
    applies: "live",
    group: "model and cost",
    label: "Digest request timeout",
    hint: "Total seconds allowed for a conversation's digest to walk the model route chain before it times out.",
    chat: false,
    secret: false,
};

/// Read by `aux_search::load_search_config`.
pub(crate) const WEB_SEARCH_MODEL: Setting = Setting {
    key: "webSearch.model",
    pointer: "/webSearch/model",
    kind: &ModelId { default: Some("deepseek-v4-flash") },
    applies: "live",
    group: "model and cost",
    label: "Web search model",
    hint: "The model id the primary web search asks, read at each search.",
    chat: false,
    secret: false,
};

/// Read by `aux_search::load_search_config`.
pub(crate) const WEB_SEARCH_PROVIDER_ORDER: Setting = Setting {
    key: "webSearch.providerOrder",
    pointer: "/webSearch/providerOrder",
    kind: &OrderedList {
        options: &["deepseek", "tavily", "bing"],
        default: &["deepseek", "bing"],
    },
    applies: "live",
    group: "model and cost",
    label: "Web search provider order",
    hint: "Ordered list of search providers tried in sequence (from deepseek, tavily, bing); read at each search.",
    chat: false,
    secret: false,
};

/// Read by `harness::routes::selected` for every conversation without its own route (`CONVERSATION_ROUTE`).
pub(crate) const HARNESS_FIRST_ROUTE: Setting = Setting {
    key: "harness.firstRoute",
    pointer: "/harness/firstRoute",
    kind: &RouteId,
    applies: "live",
    group: "model and cost",
    label: "First model route",
    hint: "The route of harness.routes that every harness conversation without its own model route asks first, then the other routes in configured order; read when each turn starts. Not set, or naming no configured route: the configured order.",
    chat: false,
    secret: false,
};

/// Read by `harness::budget::window`.
pub(crate) const HARNESS_CONTEXT_TOKENS: Setting = Setting {
    key: "harness.contextTokens",
    pointer: "/harness/contextTokens",
    kind: &RouteTokens { min: CONTEXT_TOKENS_MIN as i64, max: CONTEXT_TOKENS_MAX as i64 },
    applies: "live",
    group: "model and cost",
    label: "Route context windows",
    hint: "Estimated context window in tokens per route id (1000 to 10 million); unlisted routes use 64000. Read when each turn starts.",
    chat: false,
    secret: false,
};

/// Read by `harness::budget::share`.
pub(crate) const HARNESS_HISTORY_SHARE: Setting = Setting {
    key: "harness.historyShare",
    pointer: "/harness/historyShare",
    kind: &BoundedNumber {
        min: HISTORY_SHARE_MIN,
        max: HISTORY_SHARE_MAX,
        default: DEFAULT_HISTORY_SHARE,
    },
    applies: "live",
    group: "model and cost",
    label: "History budget share",
    hint: "Fraction of a route's context window one harness request may fill (0.1 to 0.95); read when each turn starts.",
    chat: false,
    secret: false,
};

/// Read by `harness::handover::prepare`.
pub(crate) const HARNESS_SUMMARIES: Setting = Setting {
    key: "harness.summaries",
    pointer: "/harness/summaries",
    kind: &Switch::new(true),
    applies: "live",
    group: "model and cost",
    label: "History handover summaries",
    hint: "Summarise older rounds when a session checkpoint folds history; false drops older rounds without asking a summary model.",
    chat: false,
    secret: false,
};

/// Read by `harness::decision` (#574): optional route id in `harness.routes` for cheap single-attempt decision calls.
pub(crate) const HARNESS_DECISION_ROUTE: Setting = Setting {
    key: "harness.decision.route",
    pointer: "/harness/decision/route",
    kind: &RouteId,
    applies: "live",
    group: "model and cost",
    label: "Decision call route",
    hint: "Optional route id of harness.routes used for single-attempt chatter gating and async affinity scoring; leave unset to preserve baseline heuristics with zero extra traffic.",
    chat: false,
    secret: false,
};

/// Read by `harness::decision` (#574): per-call timeout in milliseconds (`1000..=15000`, default `5000`).
pub(crate) const HARNESS_DECISION_TIMEOUT_MS: Setting = Setting {
    key: "harness.decision.timeoutMs",
    pointer: "/harness/decision/timeoutMs",
    kind: &Integer {
        min: 1_000,
        max: 15_000,
        default: Some(5_000),
        file: FileRule::Clamp,
    },
    applies: "live",
    group: "model and cost",
    label: "Decision call timeout",
    hint: "End-to-end timeout in milliseconds for each single-attempt Decision call (1000 to 15000 ms; default 5000).",
    chat: false,
    secret: false,
};

/// The group's settings, in registry order.
pub(super) const SETTINGS: &[Setting] = &[
    HARNESS_API_BASE_URL,
    HARNESS_MODEL,
    HARNESS_ROUTES,
    HARNESS_MAX_STEPS,
    HARNESS_MAX_TOKENS,
    HARNESS_CONTEXT_TOKENS,
    HARNESS_HISTORY_SHARE,
    HARNESS_SUMMARIES,
    DIGEST_MODEL,
    DIGEST_TIMEOUT_SECS,
    WEB_SEARCH_MODEL,
    WEB_SEARCH_PROVIDER_ORDER,
    HARNESS_FIRST_ROUTE,
    HARNESS_DECISION_ROUTE,
    HARNESS_DECISION_TIMEOUT_MS,
];

/// The route one conversation's harness turns ask first; a conversation without one uses `HARNESS_FIRST_ROUTE`. Read
/// by `harness::routes::selected` when each turn starts.
pub(crate) const CONVERSATION_ROUTE: ConversationSetting = ConversationSetting {
    key: "conversation.route",
    global: &HARNESS_FIRST_ROUTE,
    label: "Model route",
    hint: "The route of harness.routes that this conversation's harness turns ask first, then the other routes in configured order; read when each turn starts. Without one, the first model route applies; a route not in harness.routes is ignored. A reset stores none: the configured order.",
};

/// The conversation scope's settings of this group, in the order the per-conversation page lists them.
pub(super) const CONVERSATION: &[ConversationSetting] = &[CONVERSATION_ROUTE];
