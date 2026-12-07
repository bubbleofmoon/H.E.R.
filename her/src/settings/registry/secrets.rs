use crate::settings::{
    kinds::{AdministratorPasswordPhc, ApiKey, ApiKeyPool},
    Setting,
};

pub(crate) const WEB_SEARCH_API_KEY: Setting = Setting {
    key: "webSearch.apiKey",
    pointer: "/webSearch/apiKey",
    kind: &ApiKey,
    applies: "live",
    group: "endpoint credentials",
    label: "Primary web search API key",
    hint:
        "Used for the current primary search endpoint. Set it again after changing that endpoint.",
    chat: false,
    secret: true,
};

pub(crate) const WEB_SEARCH_API_KEYS_DEEPSEEK: Setting = Setting {
    key: "webSearch.apiKeys.deepseek",
    pointer: "/webSearch/apiKeys/deepseek",
    kind: &ApiKeyPool,
    applies: "live",
    group: "endpoint credentials",
    label: "DeepSeek web search API key pool",
    hint:
        "Ordered pool of API keys rotated for the current DeepSeek search endpoint. Set again after changing webSearch.baseURL.",
    chat: false,
    secret: true,
};

pub(crate) const WEB_SEARCH_API_KEYS_TAVILY: Setting = Setting {
    key: "webSearch.apiKeys.tavily",
    pointer: "/webSearch/apiKeys/tavily",
    kind: &ApiKeyPool,
    applies: "live",
    group: "endpoint credentials",
    label: "Tavily web search API key pool",
    hint: "Ordered pool of API keys rotated for the Tavily search endpoint.",
    chat: false,
    secret: true,
};

pub(crate) const HARNESS_API_KEY: Setting = Setting {
    key: "harness.apiKey",
    pointer: "/harness/apiKey",
    kind: &ApiKey,
    applies: "live",
    group: "endpoint credentials",
    label: "Harness model API key",
    hint: "Used for the current model endpoint. Set it again after changing that endpoint; when using the default dependencies.json endpoint without a stored key, config/harness-api-key applies.",
    chat: false,
    secret: true,
};

pub(crate) const ADMINISTRATOR_PASSWORD: Setting = Setting {
    key: "console.administratorPassword",
    pointer: "/console/administratorPassword",
    kind: &AdministratorPasswordPhc,
    applies: "live",
    group: "console authentication",
    label: "Console administrator password",
    hint: "Managed by console authentication.",
    chat: false,
    secret: true,
};

pub(super) const SETTINGS: &[Setting] = &[
    WEB_SEARCH_API_KEY,
    WEB_SEARCH_API_KEYS_DEEPSEEK,
    WEB_SEARCH_API_KEYS_TAVILY,
    HARNESS_API_KEY,
    ADMINISTRATOR_PASSWORD,
];
