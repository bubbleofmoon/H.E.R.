//! The model and cost group, and the model route chosen per conversation (#162, `ConversationSetting`, the
//! conversation scope).

use crate::harness::budget::{
    CONTEXT_TOKENS_MAX, CONTEXT_TOKENS_MIN, DEFAULT_HISTORY_SHARE, HISTORY_SHARE_MAX,
    HISTORY_SHARE_MIN,
};
use crate::settings::kinds::{
    BoundedNumber, Choice, FileRule, Integer, ModelEndpoint, ModelId, OrderedList, RouteId, RouteList,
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
    hint: "An ordered JSON array of route objects with id and model, and optional protocol (chat_completions or responses), search (native, managed or off), reasoningEffort, maxInputTokens, maxOutputTokens and retry429. Native requires Responses. Reset to use harness.model alone.",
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
    hint: "The primary Managed search model. Selecting the Responses provider requires an explicit model at the bound model endpoint.",
    chat: false,
    secret: false,
};

pub(crate) const WEB_SEARCH_PROVIDER: Setting = Setting {
    key: "webSearch.provider",
    pointer: "/webSearch/provider",
    kind: &Choice { options: &["auto", "deepseek", "tavily", "bing", "responses"], default: "auto" },
    applies: "live",
    group: "model and cost",
    label: "Managed search provider",
    hint: "Auto follows the provider order. An explicit provider receives only the checked query. Responses uses webSearch.model with the model endpoint binding.",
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

pub(crate) const WEB_SEARCH_MODE: Setting = Setting {
    key: "webSearch.mode",
    pointer: "/webSearch/mode",
    kind: &Choice { options: &["route", "managed", "off"], default: "route" },
    applies: "live",
    group: "model and cost",
    label: "Search permission",
    hint: "Use the selected route's permission, require a locally checked query, or disable search. Conversation restrictions still apply.",
    chat: false,
    secret: false,
};

pub(crate) const WEB_SEARCH_AUTOMATION: Setting = Setting {
    key: "webSearch.automation",
    pointer: "/webSearch/automation",
    kind: &Choice { options: &["route", "managed", "off"], default: "off" },
    applies: "live",
    group: "model and cost",
    label: "Automated search",
    hint: "Extra restriction on reminders, scheduled tasks and wakes without a clear user origin. The conversation and route must also permit search.",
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

/// Read by the background checkpoint worker.
pub(crate) const HARNESS_SUMMARIES: Setting = Setting {
    key: "harness.summaries",
    pointer: "/harness/summaries",
    kind: &Switch::new(true),
    applies: "live",
    group: "model and cost",
    label: "History handover summaries",
    hint: "Prepare a summary of older completed rounds in the background. When off, keep the previous checkpoint and fit each request to its route.",
    chat: false,
    secret: false,
};

pub(crate) const PREPARATION_ENABLED: Setting = Setting {
    key: "harness.preparation.enabled",
    pointer: "/harness/preparation/enabled",
    kind: &Switch::new(true),
    applies: "live",
    group: "model and cost",
    label: "Background checkpoint preparation",
    hint: "Allow a tool-free request before cache expiry or under history pressure. Turning this off leaves accepted checkpoints and scheduled Digest intact.",
    chat: false,
    secret: false,
};

pub(crate) const PREPARATION_EXCLUSIVE: Setting = Setting {
    key: "harness.preparation.exclusive",
    pointer: "/harness/preparation/exclusive",
    kind: &Switch::new(false),
    applies: "live",
    group: "model and cost",
    label: "Exclusive model capacity",
    hint: "Turn on for a model that serializes background work and replies. HER skips speculative requests on that destination.",
    chat: false,
    secret: false,
};

pub(crate) const PREPARATION_DAILY_TOKEN_CAP: Setting = Setting {
    key: "harness.preparation.dailyTokenCap",
    pointer: "/harness/preparation/dailyTokenCap",
    kind: &Integer { min: 0, max: 10_000_000, default: Some(100_000), file: FileRule::Clamp },
    applies: "live",
    group: "model and cost",
    label: "Daily preparation token cap",
    hint: "Reserve estimated input and permitted output for summaries, including shared Digest requests. Zero pauses preparation. Unknown usage keeps its reservation for the day.",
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
    HARNESS_CONTEXT_TOKENS,
    HARNESS_HISTORY_SHARE,
    HARNESS_SUMMARIES,
    PREPARATION_ENABLED,
    PREPARATION_EXCLUSIVE,
    PREPARATION_DAILY_TOKEN_CAP,
    DIGEST_MODEL,
    DIGEST_TIMEOUT_SECS,
    WEB_SEARCH_MODEL,
    WEB_SEARCH_PROVIDER,
    WEB_SEARCH_PROVIDER_ORDER,
    WEB_SEARCH_MODE,
    WEB_SEARCH_AUTOMATION,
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
pub(super) const CONVERSATION: &[ConversationSetting] = &[CONVERSATION_ROUTE, CONVERSATION_SEARCH, AUTOMATIC_VISUAL_INPUT];

pub(crate) const AUTOMATIC_VISUAL_INPUT: ConversationSetting = ConversationSetting {
    key: "conversation.automaticVisualInput",
    global: &Setting {
        key: "conversation.automaticVisualInput",
        pointer: "/conversation/automaticVisualInput",
        kind: &Switch::new(true),
        applies: "live",
        group: "model and cost",
        label: "Automatic visual input",
        hint: "Include eligible originals with the current message.",
        chat: false,
        secret: false,
    },
    label: "Automatic visual input",
    hint: "Include eligible originals with the current message. Complete files may contain sound, location and other metadata.",
};

pub(crate) const CONVERSATION_SEARCH: ConversationSetting = ConversationSetting {
    key: "conversation.search",
    global: &WEB_SEARCH_MODE,
    label: "Search permission",
    hint: "A conversation can require a locally checked query or disable search. It cannot expand global or route permissions.",
};
