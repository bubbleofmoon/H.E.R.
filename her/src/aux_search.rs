//! `web_search`: DeepSeek's native web search (the same endpoint, model and server-side tool DSH uses), with Bing as
//! fallback. Port of the frozen `web-search.js`. The API key is only sent to a validated https endpoint, never
//! follows a redirect, and never appears in a log, an error or a result.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::net::IpAddr;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use url::Url;

use crate::aux_fetch::{self, TransferFn};
use crate::aux_text::{clamped_int, collapse_js_space, js_string, js_trim, js_truthy, slice_utf16};
use crate::runtime::RuntimeContext;

const DEFAULT_BASE_URL: &str = "https://api.deepseek.com/anthropic/v1";
const DEFAULT_TAVILY_BASE_URL: &str = "https://api.tavily.com";
const DEFAULT_API_VERSION: &str = "2023-06-01";
const DEFAULT_API_KEY_ENV: &str = "DEEPSEEK_API_KEY";
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const CACHE_TTL: Duration = Duration::from_secs(5 * 60);
const CACHE_MAX_ENTRIES: usize = 64;
const SEARCH_TOOL_TYPE: &str = "web_search_20250305";
const MAX_KEYS_PER_CALL: usize = 3;
const COOLDOWN_RATE_LIMIT_MS: u64 = 15 * 60 * 1000;
const COOLDOWN_AUTH_MS: u64 = 60 * 60 * 1000;

#[derive(Clone, Debug, PartialEq)]
pub struct SearchConfig {
    pub provider: String,
    pub provider_order: Vec<String>,
    pub api_key: String,
    pub api_key_env: String,
    pub base_url: String,
    pub tavily_base_url: String,
    pub model: String,
    pub max_uses: i64,
    pub max_tokens: i64,
    pub max_results: i64,
    pub timeout_ms: i64,
}

fn text_field(raw: &Value, name: &str) -> Option<String> {
    raw.get(name).and_then(Value::as_str).map(str::to_string)
}

/// The selected `config.json` text as the JS reads it: BOM dropped; unreadable or invalid JSON is `{}`.
#[cfg(test)]
pub fn parse_config_text(text: &str) -> Value {
    serde_json::from_str(text.strip_prefix('\u{feff}').unwrap_or(text)).unwrap_or_else(|_| json!({}))
}

/// JS `loadSearchConfig`: the `webSearch` section of the selected config with the JS defaults and clamps.
pub fn load_search_config(config: &Value) -> SearchConfig {
    let empty = json!({});
    let raw = config.get("webSearch").filter(|v| v.is_object()).unwrap_or(&empty);
    let provider = match raw.get("provider").and_then(Value::as_str) {
        Some(p @ ("deepseek" | "tavily" | "bing" | "responses")) => p.to_string(),
        _ => "auto".to_string(),
    };
    let provider_order = crate::settings::WEB_SEARCH_PROVIDER_ORDER
        .read(config)
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .filter(|items| !items.is_empty())
        .unwrap_or_else(|| vec!["deepseek".to_string(), "bing".to_string()]);
    let trimmed = |name: &str| text_field(raw, name).map(|s| js_trim(&s).to_string());
    SearchConfig {
        provider,
        provider_order,
        api_key: trimmed("apiKey").unwrap_or_default(),
        api_key_env: trimmed("apiKeyEnv").filter(|s| !s.is_empty()).unwrap_or_else(|| DEFAULT_API_KEY_ENV.to_string()),
        base_url: trimmed("baseURL").map(|s| s.trim_end_matches('/').to_string()).unwrap_or_default(),
        tavily_base_url: trimmed("tavilyBaseURL").map(|s| s.trim_end_matches('/').to_string()).unwrap_or_default(),
        // `webSearch.model` is a registry setting: its default and rules live in `settings.rs`.
        model: crate::settings::WEB_SEARCH_MODEL.text(config).unwrap_or_default(),
        max_uses: clamped_int(raw.get("maxUses"), 5, 1, 5),
        max_tokens: clamped_int(raw.get("maxTokens"), 4096, 256, 8192),
        max_results: clamped_int(raw.get("maxResults"), 8, 1, 20),
        timeout_ms: clamped_int(raw.get("timeoutMs"), 35000, 5000, 120000),
    }
}

// ----- credentials ----------------------------------------------------------------------------------------------------

enum StoredDeepSeekKeys {
    Match(Vec<String>),
    EndpointMismatch,
    Unset,
}

#[derive(Clone, Debug)]
struct SearchSecretEntry {
    revision: Option<i64>,
    value: Result<Option<(String, Vec<String>)>, String>,
}

impl SearchSecretEntry {
    fn absent() -> Self {
        Self { revision: None, value: Ok(None) }
    }

    fn unavailable(error: &str) -> Self {
        Self { revision: None, value: Err(error.to_string()) }
    }
}

#[derive(Clone, Debug)]
struct SearchSecretsSnapshot {
    store_error: Option<String>,
    legacy_deepseek: SearchSecretEntry,
    deepseek_pool: SearchSecretEntry,
    tavily_pool: SearchSecretEntry,
}

impl SearchSecretsSnapshot {
    fn absent() -> Self {
        Self {
            store_error: None,
            legacy_deepseek: SearchSecretEntry::absent(),
            deepseek_pool: SearchSecretEntry::absent(),
            tavily_pool: SearchSecretEntry::absent(),
        }
    }

    fn unavailable(error: &str) -> Self {
        Self {
            store_error: Some(error.to_string()),
            legacy_deepseek: SearchSecretEntry::unavailable(error),
            deepseek_pool: SearchSecretEntry::unavailable(error),
            tavily_pool: SearchSecretEntry::unavailable(error),
        }
    }

    fn cache_revisions(&self) -> (Option<i64>, Option<i64>, Option<i64>) {
        (
            self.legacy_deepseek.revision,
            self.deepseek_pool.revision,
            self.tavily_pool.revision,
        )
    }

    fn provider_revision(&self, provider: &str) -> (Option<i64>, Option<i64>) {
        match provider {
            "deepseek" => (self.deepseek_pool.revision, self.legacy_deepseek.revision),
            "tavily" => (self.tavily_pool.revision, None),
            _ => (None, None),
        }
    }
}

fn read_search_secrets_snapshot(
    context: &RuntimeContext,
    deadline: Instant,
    clock: &dyn aux_fetch::Clock,
) -> SearchSecretsSnapshot {
    let remaining = deadline.saturating_duration_since(clock.now());
    if remaining.is_zero() {
        return SearchSecretsSnapshot::unavailable(crate::settings::STORAGE_ERROR);
    }
    let read_deadline = Instant::now() + remaining.min(crate::settings::WAL_SWITCH_WAIT);
    let read_entry = |conn: &rusqlite::Connection, setting: &crate::settings::Setting| {
        match crate::settings::secret_row_with_revision_checked(conn, setting)? {
            Some((revision, value)) => Ok(SearchSecretEntry {
                revision: Some(revision),
                value,
            }),
            None => Ok(SearchSecretEntry::absent()),
        }
    };
    match crate::settings::read_store_snapshot_until(context, read_deadline, |conn| {
        let Some(conn) = conn else {
            return Ok(SearchSecretsSnapshot::absent());
        };
        Ok(SearchSecretsSnapshot {
            store_error: None,
            legacy_deepseek: read_entry(conn, &crate::settings::WEB_SEARCH_API_KEY)?,
            deepseek_pool: read_entry(conn, &crate::settings::WEB_SEARCH_API_KEYS_DEEPSEEK)?,
            tavily_pool: read_entry(conn, &crate::settings::WEB_SEARCH_API_KEYS_TAVILY)?,
        })
    }) {
        Ok(snapshot) => snapshot,
        Err(error) => SearchSecretsSnapshot::unavailable(&error),
    }
}

fn read_stored_deepseek_keys_from_snapshot(
    snapshot: &SearchSecretsSnapshot,
    base_url: &str,
) -> Result<StoredDeepSeekKeys, SearchError> {
    if snapshot.store_error.is_some() {
        return Err(SearchError::new("STORE_ERROR", "主搜索凭据存储不可用"));
    }
    let target_endpoint = secret_endpoint(base_url);
    for entry in [&snapshot.deepseek_pool, &snapshot.legacy_deepseek] {
        let row = entry
            .value
            .as_ref()
            .map_err(|_| SearchError::new("STORE_ERROR", "主搜索凭据存储不可用"))?;
        if let Some((bound, credentials)) = row {
            return Ok(if target_endpoint.as_deref() == Some(bound.as_str()) {
                StoredDeepSeekKeys::Match(credentials.clone())
            } else {
                StoredDeepSeekKeys::EndpointMismatch
            });
        }
    }
    Ok(StoredDeepSeekKeys::Unset)
}

fn resolve_deepseek_keys_from_snapshot(
    snapshot: &SearchSecretsSnapshot,
    config: &SearchConfig,
    base_url: &str,
    env: impl FnOnce(&str) -> Option<String>,
) -> Result<Vec<String>, SearchError> {
    match read_stored_deepseek_keys_from_snapshot(snapshot, base_url)? {
        StoredDeepSeekKeys::Match(keys) => return Ok(keys),
        // Explicit endpoint mismatch in either the key pool or singleton key must fail closed
        // instead of falling through to a literal legacy key or environment key for another endpoint.
        StoredDeepSeekKeys::EndpointMismatch => return Ok(Vec::new()),
        StoredDeepSeekKeys::Unset => {}
    }
    let literal = js_trim(&config.api_key);
    if !literal.is_empty() {
        return Ok(vec![literal.to_string()]);
    }
    Ok(env(&config.api_key_env)
        .map(|key| js_trim(&key).to_string())
        .filter(|key| !key.is_empty())
        .into_iter()
        .collect())
}

#[cfg(test)]
fn resolve_deepseek_keys(
    context: &RuntimeContext,
    config: &SearchConfig,
    base_url: &str,
    env: impl FnOnce(&str) -> Option<String>,
) -> Result<Vec<String>, SearchError> {
    let snapshot = read_search_secrets_snapshot(
        context,
        Instant::now() + crate::settings::WAL_SWITCH_WAIT,
        &aux_fetch::SystemClock,
    );
    resolve_deepseek_keys_from_snapshot(&snapshot, config, base_url, env)
}

fn resolve_tavily_keys_from_snapshot(
    snapshot: &SearchSecretsSnapshot,
    base_url: &str,
) -> Result<Vec<String>, SearchError> {
    let Some(endpoint) = secret_endpoint(base_url) else {
        return Ok(Vec::new());
    };
    if snapshot.store_error.is_some() {
        return Err(SearchError::new("STORE_ERROR", "主搜索凭据存储不可用"));
    }
    let row = snapshot
        .tavily_pool
        .value
        .as_ref()
        .map_err(|_| SearchError::new("STORE_ERROR", "主搜索凭据存储不可用"))?;
    Ok(row
        .as_ref()
        .filter(|(bound, _)| bound == &endpoint)
        .map(|(_, credentials)| credentials.clone())
        .unwrap_or_default())
}

#[cfg(test)]
fn resolve_api_key(
    context: &RuntimeContext,
    config: &SearchConfig,
    base_url: &str,
    env: impl FnOnce(&str) -> Option<String>,
) -> Result<Option<String>, SearchError> {
    Ok(resolve_deepseek_keys(context, config, base_url, env)?
        .into_iter()
        .next())
}

// ----- result mapping -------------------------------------------------------------------------------------------------

/// A failure with the stable code the JS attaches (`NO_KEY`, `HTTP_ERROR`, ...).
#[derive(Debug)]
pub struct SearchError {
    pub code: &'static str,
    pub message: String,
}

impl SearchError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
    }
}

fn normalize_search_url(raw: &str) -> String {
    let s = js_trim(raw);
    let lower = s.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return String::new();
    }
    // DeepSeek appends `#1`-style rank anchors; real fragments are kept.
    let cleaned = match s.rfind('#') {
        Some(i) if i + 1 < s.len() && s[i + 1..].bytes().all(|b| b.is_ascii_digit()) => &s[..i],
        _ => s,
    };
    match Url::parse(cleaned) {
        Ok(url) if (url.scheme() == "http" || url.scheme() == "https") && url.username().is_empty() && url.password().is_none() => url.to_string(),
        _ => String::new(),
    }
}

/// JS `mapDeepSeekResponse`.
pub fn map_deepseek_response(response: &Value, max_results: usize) -> Result<Vec<Value>, SearchError> {
    let blocks: &[Value] = response.get("content").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
    let result_blocks: Vec<&Value> = blocks.iter().filter(|b| b.get("type").and_then(Value::as_str) == Some("web_search_tool_result")).collect();
    if result_blocks.is_empty() {
        return Err(SearchError::new("NO_RESULT_BLOCK", "主检索接口未附带结果块（或许未执行搜索）"));
    }
    let mut snippets: HashMap<String, String> = HashMap::new();
    for block in blocks {
        if block.get("type").and_then(Value::as_str) != Some("text") {
            continue;
        }
        for cite in block.get("citations").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]) {
            let url = normalize_search_url(&cite.get("url").map(js_string_or_empty).unwrap_or_default());
            if url.is_empty() || snippets.contains_key(&url) {
                continue;
            }
            let text = js_trim(&cite.get("cited_text").map(js_string_or_empty).unwrap_or_default()).to_string();
            if !text.is_empty() {
                snippets.insert(url, text);
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    let mut results = Vec::new();
    for block in result_blocks {
        for item in block.get("content").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]) {
            if item.get("type").and_then(Value::as_str) != Some("web_search_result") {
                continue;
            }
            let url = normalize_search_url(&item.get("url").map(js_string_or_empty).unwrap_or_default());
            if url.is_empty() || !seen.insert(url.clone()) {
                continue;
            }
            let title = slice_utf16(js_trim(&item.get("title").map(js_string_or_empty).unwrap_or_default()), 200);
            let snippet = slice_utf16(js_trim(snippets.get(&url).map(String::as_str).unwrap_or("")), 500);
            let mut entry = Map::new();
            entry.insert("title".into(), json!(title));
            entry.insert("url".into(), json!(url));
            if !snippet.is_empty() {
                entry.insert("snippet".into(), json!(snippet));
            }
            if let Some(age) = item.get("page_age").filter(|v| js_truthy(v)) {
                entry.insert("publishedAt".into(), json!(slice_utf16(&js_string(age), 40)));
            }
            results.push(Value::Object(entry));
            if results.len() >= max_results {
                return Ok(results);
            }
        }
    }
    Ok(results)
}

/// `String(value ?? '')`.
fn js_string_or_empty(value: &Value) -> String {
    if value.is_null() {
        String::new()
    } else {
        js_string(value)
    }
}

fn decode_entities(text: &str) -> String {
    static PATTERNS: OnceLock<(Regex, Regex, Regex, Regex)> = OnceLock::new();
    let (cdata, hex, dec, tags) = PATTERNS.get_or_init(|| {
        (
            Regex::new(r"(?s)<!\[CDATA\[(.*?)\]\]>").expect("cdata"),
            Regex::new(r"(?i)&#x([0-9a-f]+);").expect("hex"),
            Regex::new(r"&#(\d+);").expect("dec"),
            Regex::new(r"<[^>]+>").expect("tags"),
        )
    });
    let code_point = |digits: &str, radix: u32| -> String {
        u32::from_str_radix(digits, radix).ok().filter(|c| *c > 0 && *c <= 0x10ffff).and_then(char::from_u32).map(String::from).unwrap_or_default()
    };
    let s = cdata.replace_all(text, "$1");
    let s = hex.replace_all(&s, |c: &regex::Captures| code_point(&c[1], 16));
    let s = dec.replace_all(&s, |c: &regex::Captures| code_point(&c[1], 10));
    let s = s.replace("&quot;", "\"").replace("&apos;", "'").replace("&lt;", "<").replace("&gt;", ">").replace("&nbsp;", " ").replace("&amp;", "&");
    let s = tags.replace_all(&s, " ");
    js_trim(&collapse_js_space(&s)).to_string()
}

fn pick_tag(block: &str, tag: &str) -> String {
    let pattern = format!(r"(?is)<{tag}[^>]*>(.*?)</{tag}>");
    Regex::new(&pattern).ok().and_then(|re| re.captures(block).map(|c| decode_entities(&c[1]))).unwrap_or_default()
}

/// JS `parseBingRss`.
pub fn parse_bing_rss(xml: &str, max_results: usize) -> Vec<Value> {
    static ITEM: OnceLock<Regex> = OnceLock::new();
    let item = ITEM.get_or_init(|| Regex::new(r"(?is)<item>(.*?)</item>").expect("item"));
    let mut results = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for m in item.captures_iter(xml) {
        let block = &m[1];
        let url = normalize_search_url(&pick_tag(block, "link"));
        if url.is_empty() || !seen.insert(url.clone()) {
            continue;
        }
        let title = slice_utf16(&pick_tag(block, "title"), 200);
        let snippet = slice_utf16(&pick_tag(block, "description"), 500);
        let mut entry = Map::new();
        entry.insert("title".into(), json!(if title.is_empty() { url.clone() } else { title }));
        entry.insert("url".into(), json!(url));
        if !snippet.is_empty() {
            entry.insert("snippet".into(), json!(snippet));
        }
        results.push(Value::Object(entry));
        if results.len() >= max_results {
            break;
        }
    }
    results
}

/// JS `parseBingHtml`.
pub fn parse_bing_html(html: &str, max_results: usize) -> Vec<Value> {
    static PATTERNS: OnceLock<(Regex, Regex, Regex)> = OnceLock::new();
    let (href, h2, p) = PATTERNS.get_or_init(|| {
        (
            Regex::new(r#"(?i)<a[^>]+href="(https?://[^"]+)""#).expect("href"),
            Regex::new(r"(?is)<h2[^>]*>(.*?)</h2>").expect("h2"),
            Regex::new(r"(?is)<p[^>]*>(.*?)</p>").expect("p"),
        )
    });
    let mut results = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for block in html.split("<li class=\"b_algo\"").skip(1) {
        let Some(m) = href.captures(block) else { continue };
        let url = normalize_search_url(&decode_entities(&m[1]));
        if url.is_empty() || !seen.insert(url.clone()) {
            continue;
        }
        let title = h2.captures(block).map(|c| slice_utf16(&decode_entities(&c[1]), 200)).unwrap_or_default();
        let snippet = p.captures(block).map(|c| slice_utf16(&decode_entities(&c[1]), 500)).unwrap_or_default();
        let mut entry = Map::new();
        entry.insert("title".into(), json!(if title.is_empty() { url.clone() } else { title }));
        entry.insert("url".into(), json!(url));
        if !snippet.is_empty() {
            entry.insert("snippet".into(), json!(snippet));
        }
        results.push(Value::Object(entry));
        if results.len() >= max_results {
            break;
        }
    }
    results
}

/// Maps Tavily Search API JSON (`results[]`) to the neutral search result schema.
pub fn map_tavily_response(response: &Value, max_results: usize) -> Result<Vec<Value>, SearchError> {
    let Some(items) = response.get("results").and_then(Value::as_array) else {
        return Err(SearchError::new("BAD_BODY", "主检索返回内容缺少结果列表"));
    };
    let mut seen = std::collections::HashSet::new();
    let mut results = Vec::new();
    for item in items {
        let url = normalize_search_url(&item.get("url").map(js_string_or_empty).unwrap_or_default());
        if url.is_empty() || !seen.insert(url.clone()) {
            continue;
        }
        let title = slice_utf16(
            js_trim(&item.get("title").map(js_string_or_empty).unwrap_or_default()),
            200,
        );
        let snippet = slice_utf16(
            js_trim(
                &item
                    .get("content")
                    .or_else(|| item.get("snippet"))
                    .map(js_string_or_empty)
                    .unwrap_or_default(),
            ),
            500,
        );
        let mut entry = Map::new();
        entry.insert(
            "title".into(),
            json!(if title.is_empty() { url.clone() } else { title }),
        );
        entry.insert("url".into(), json!(url));
        if !snippet.is_empty() {
            entry.insert("snippet".into(), json!(snippet));
        }
        if let Some(age) = item
            .get("published_date")
            .or_else(|| item.get("publishedAt"))
            .filter(|v| js_truthy(v))
        {
            entry.insert("publishedAt".into(), json!(slice_utf16(&js_string(age), 40)));
        }
        results.push(Value::Object(entry));
        if results.len() >= max_results {
            break;
        }
    }
    Ok(results)
}

// ----- providers ------------------------------------------------------------------------------------------------------

/// Everything the providers need from the outside world; production values come from `web_search_system`.
#[cfg(test)]
pub struct Network<'a> {
    pub resolver: &'a aux_fetch::Resolver<'a>,
    pub transfer: &'a TransferFn<'a>,
}

fn search_base_url(config: &SearchConfig) -> String {
    if !config.base_url.is_empty() {
        return config.base_url.clone();
    }
    std::env::var("DEEPSEEK_SEARCH_BASE_URL")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_BASE_URL.to_string())
}

fn tavily_base_url(config: &SearchConfig) -> String {
    if !config.tavily_base_url.is_empty() {
        return config.tavily_base_url.clone();
    }
    DEFAULT_TAVILY_BASE_URL.to_string()
}

fn secret_endpoint(base_url: &str) -> Option<String> {
    let url = Url::parse(js_trim(base_url)).ok()?;
    (url.scheme() == "https"
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none())
    .then(|| url.as_str().trim_end_matches('/').to_string())
}

pub(crate) fn settings_endpoint(document: &Value) -> Option<String> {
    secret_endpoint(&search_base_url(&load_search_config(document)))
}

pub(crate) fn tavily_settings_endpoint(document: &Value) -> Option<String> {
    secret_endpoint(&tavily_base_url(&load_search_config(document)))
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct CooldownKey {
    runtime_root: String,
    provider: String,
    endpoint: String,
    key_digest: String,
}

#[derive(Clone, Debug)]
struct CooldownEntry {
    until_ms: u64,
    revision: (Option<i64>, Option<i64>),
}

static COOLDOWNS: OnceLock<Mutex<HashMap<CooldownKey, CooldownEntry>>> = OnceLock::new();

#[cfg(test)]
thread_local! {
    static TEST_NOW_MS: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

fn current_now_ms() -> u64 {
    #[cfg(test)]
    if let Some(fixed) = TEST_NOW_MS.with(|cell| cell.get()) {
        return fixed;
    }
    crate::parity_clock::now_ms().max(0) as u64
}

fn key_digest(key: &str) -> String {
    let digest = Sha256::digest(key.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

#[cfg(test)]
fn provider_revision(context: &RuntimeContext, provider: &str) -> (Option<i64>, Option<i64>) {
    read_search_secrets_snapshot(
        context,
        Instant::now() + crate::settings::WAL_SWITCH_WAIT,
        &aux_fetch::SystemClock,
    )
    .provider_revision(provider)
}

pub(crate) fn clear_provider_cooldowns(context: &RuntimeContext, provider: &str) {
    let root = context.runtime_root().to_string_lossy().into_owned();
    let map = COOLDOWNS.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(mut guard) = map.lock() {
        guard.retain(|k, _| !(k.runtime_root == root && k.provider == provider));
    }
}

fn active_pool_keys(
    context: &RuntimeContext,
    provider: &str,
    endpoint: &str,
    keys: Vec<String>,
    revision: (Option<i64>, Option<i64>),
) -> Result<Vec<String>, SearchError> {
    if keys.is_empty() {
        return Err(SearchError::new("NO_KEY", "没有可用的主搜索 API key"));
    }
    let root = context.runtime_root().to_string_lossy().into_owned();
    let now = current_now_ms();
    let map = COOLDOWNS.get_or_init(|| Mutex::new(HashMap::new()));
    let available: Vec<String> = if let Ok(mut guard) = map.lock() {
        guard.retain(|k, entry| {
            !(k.runtime_root == root
                && k.provider == provider
                && (entry.until_ms <= now || entry.revision != revision))
        });
        keys.into_iter()
            .filter(|key| {
                let ck = CooldownKey {
                    runtime_root: root.clone(),
                    provider: provider.to_string(),
                    endpoint: endpoint.to_string(),
                    key_digest: key_digest(key),
                };
                !guard.contains_key(&ck)
            })
            .collect()
    } else {
        keys
    };
    if available.is_empty() {
        return Err(SearchError::new("COOLDOWN", "主搜索凭据均在冷却中"));
    }
    Ok(available)
}

fn record_key_cooldown(
    context: &RuntimeContext,
    provider: &str,
    endpoint: &str,
    key: &str,
    status: u16,
    revision: (Option<i64>, Option<i64>),
) {
    let duration_ms = match status {
        429 => COOLDOWN_RATE_LIMIT_MS,
        401 | 403 => COOLDOWN_AUTH_MS,
        _ => return,
    };
    let until_ms = current_now_ms().saturating_add(duration_ms);
    let root = context.runtime_root().to_string_lossy().into_owned();
    let map = COOLDOWNS.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(mut guard) = map.lock() {
        guard.insert(
            CooldownKey {
                runtime_root: root,
                provider: provider.to_string(),
                endpoint: endpoint.to_string(),
                key_digest: key_digest(key),
            },
            CooldownEntry { until_ms, revision },
        );
    }
}

enum AttemptOutcome {
    Results(Vec<Value>),
    Cooldown(u16, SearchError),
    Fatal(SearchError),
}

fn execute_keyed_rotation(
    context: &RuntimeContext,
    provider: &str,
    endpoint: &str,
    keys: Vec<String>,
    revision: (Option<i64>, Option<i64>),
    deadline: Instant,
    clock: &dyn aux_fetch::Clock,
    mut attempt: impl FnMut(&str, Instant) -> AttemptOutcome,
) -> Result<Vec<Value>, SearchError> {
    if deadline.saturating_duration_since(clock.now()).is_zero() {
        return Err(SearchError::new("", "搜索请求超时".to_string()));
    }
    let available = active_pool_keys(context, provider, endpoint, keys, revision)?;
    let mut last_error: Option<SearchError> = None;
    for (idx, key) in available.into_iter().take(MAX_KEYS_PER_CALL).enumerate() {
        let remaining = deadline.saturating_duration_since(clock.now());
        if remaining.is_zero() || (idx > 0 && remaining <= Duration::from_millis(500)) {
            return Err(last_error.unwrap_or_else(|| SearchError::new("", "搜索请求超时".to_string())));
        }
        match attempt(&key, deadline) {
            AttemptOutcome::Results(results) => return Ok(results),
            AttemptOutcome::Cooldown(status, err) => {
                record_key_cooldown(context, provider, endpoint, &key, status, revision);
                last_error = Some(err);
            }
            AttemptOutcome::Fatal(err) => return Err(err),
        }
    }
    Err(last_error.unwrap_or_else(|| SearchError::new("NO_KEY", "没有可用的主搜索 API key")))
}

fn validate_search_endpoint(
    base_url: &str,
    field_name: &str,
    resolver: &dyn aux_fetch::DnsResolver,
    deadline: Instant,
    clock: &dyn aux_fetch::Clock,
) -> Result<(Url, Vec<IpAddr>), SearchError> {
    let plain = |message: String| SearchError::new("", message);
    let url = Url::parse(js_trim(base_url)).map_err(|_| plain(format!("{field_name} 无效")))?;
    if url.scheme() != "https" {
        return Err(plain(
            "搜索接口地址必须使用加密 HTTPS 协议，防止凭证在网络明文裸奔".to_string(),
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(plain(format!("{field_name} 不能包含凭据")));
    }
    let remaining = deadline.saturating_duration_since(clock.now());
    if remaining.is_zero() {
        return Err(plain("搜索请求超时".to_string()));
    }
    let host = url.host_str().unwrap_or("").to_string();
    let addresses =
        aux_fetch::resolve_public_addresses_within(&host, 0, resolver, Some(remaining))
            .map_err(plain)?;
    if deadline.saturating_duration_since(clock.now()).is_zero() {
        return Err(plain("搜索请求超时".to_string()));
    }
    Ok((url, addresses))
}

fn deepseek_search(
    query: &str,
    config: &SearchConfig,
    context: &RuntimeContext,
    secrets: &SearchSecretsSnapshot,
    resolver: &dyn aux_fetch::DnsResolver,
    transfer: &TransferFn,
    deadline: Instant,
    clock: &dyn aux_fetch::Clock,
) -> Result<Vec<Value>, SearchError> {
    deepseek_search_with_env(
        query,
        config,
        context,
        secrets,
        resolver,
        transfer,
        deadline,
        clock,
        |name| std::env::var(name).ok(),
    )
}

#[allow(clippy::too_many_arguments)]
fn deepseek_search_with_env(
    query: &str,
    config: &SearchConfig,
    context: &RuntimeContext,
    secrets: &SearchSecretsSnapshot,
    resolver: &dyn aux_fetch::DnsResolver,
    transfer: &TransferFn,
    deadline: Instant,
    clock: &dyn aux_fetch::Clock,
    env: impl FnOnce(&str) -> Option<String>,
) -> Result<Vec<Value>, SearchError> {
    if deadline.saturating_duration_since(clock.now()).is_zero() {
        return Err(SearchError::new("", "搜索请求超时".to_string()));
    }
    let base_url = search_base_url(config);
    let keys = resolve_deepseek_keys_from_snapshot(secrets, config, &base_url, env)?;
    if deadline.saturating_duration_since(clock.now()).is_zero() {
        return Err(SearchError::new("", "搜索请求超时".to_string()));
    }
    if keys.is_empty() {
        return Err(SearchError::new("NO_KEY", "没有可用的主搜索 API key"));
    }
    let plain = |message: String| SearchError::new("", message);
    let (url, addresses) =
        validate_search_endpoint(&base_url, "webSearch.baseURL", resolver, deadline, clock)?;
    let endpoint = Url::parse(&format!("{}/messages", url.as_str().trim_end_matches('/')))
        .map_err(|_| plain("webSearch.baseURL 无效".to_string()))?;
    let endpoint_key = secret_endpoint(&base_url).unwrap_or_else(|| base_url.clone());
    let body = json!({
        "model": config.model,
        "max_tokens": config.max_tokens,
        "messages": [{"role": "user", "content": [{"type": "text", "text": format!("Search the web for: {query}")}]}],
        "tools": [{"type": SEARCH_TOOL_TYPE, "name": "web_search", "max_uses": config.max_uses}],
    })
    .to_string();
    let pool_for_redact = keys.clone();
    execute_keyed_rotation(
        context,
        "deepseek",
        &endpoint_key,
        keys,
        secrets.provider_revision("deepseek"),
        deadline,
        clock,
        |key, deadline| {
            let headers = vec![
                ("x-api-key".to_string(), key.to_string()),
                ("authorization".to_string(), format!("Bearer {key}")),
                ("anthropic-version".to_string(), DEFAULT_API_VERSION.to_string()),
                ("content-type".to_string(), "application/json".to_string()),
                ("accept".to_string(), "application/json".to_string()),
                ("user-agent".to_string(), "her-web-search/0.2.0".to_string()),
            ];
            let (status, text) = match aux_fetch::post_json_with_deadline(
                &endpoint,
                &addresses,
                headers,
                &body,
                deadline,
                MAX_RESPONSE_BYTES,
                transfer,
                clock,
            ) {
                Ok(res) => res,
                Err(error) => {
                    return AttemptOutcome::Fatal(plain(crate::harness::redact_credential(
                        &error, key,
                    )))
                }
            };
            if !(200..300).contains(&status) {
                let err = SearchError::new("HTTP_ERROR", format!("主检索服务状态码 {status}"));
                return if matches!(status, 401 | 403 | 429) {
                    AttemptOutcome::Cooldown(status, err)
                } else {
                    AttemptOutcome::Fatal(err)
                };
            }
            let Ok(mut parsed) = serde_json::from_str::<Value>(&text) else {
                return AttemptOutcome::Fatal(SearchError::new(
                    "BAD_BODY",
                    "主检索返回内容不是合法 JSON",
                ));
            };
            crate::harness::redact(&mut parsed, &pool_for_redact);
            match map_deepseek_response(&parsed, config.max_results as usize) {
                Ok(results) => AttemptOutcome::Results(results),
                Err(err) => AttemptOutcome::Fatal(err),
            }
        },
    )
}

fn tavily_search(
    query: &str,
    config: &SearchConfig,
    context: &RuntimeContext,
    secrets: &SearchSecretsSnapshot,
    resolver: &dyn aux_fetch::DnsResolver,
    transfer: &TransferFn,
    deadline: Instant,
    clock: &dyn aux_fetch::Clock,
) -> Result<Vec<Value>, SearchError> {
    if deadline.saturating_duration_since(clock.now()).is_zero() {
        return Err(SearchError::new("", "搜索请求超时".to_string()));
    }
    let base_url = tavily_base_url(config);
    let keys = resolve_tavily_keys_from_snapshot(secrets, &base_url)?;
    if deadline.saturating_duration_since(clock.now()).is_zero() {
        return Err(SearchError::new("", "搜索请求超时".to_string()));
    }
    if keys.is_empty() {
        return Err(SearchError::new("NO_KEY", "没有可用的主搜索 API key"));
    }
    let plain = |message: String| SearchError::new("", message);
    let (url, addresses) =
        validate_search_endpoint(&base_url, "webSearch.tavilyBaseURL", resolver, deadline, clock)?;
    let endpoint = Url::parse(&format!("{}/search", url.as_str().trim_end_matches('/')))
        .map_err(|_| plain("webSearch.tavilyBaseURL 无效".to_string()))?;
    let endpoint_key = secret_endpoint(&base_url).unwrap_or_else(|| base_url.clone());
    let body = json!({
        "query": query,
        "max_results": config.max_results,
        "search_depth": "basic",
    })
    .to_string();
    let pool_for_redact = keys.clone();
    execute_keyed_rotation(
        context,
        "tavily",
        &endpoint_key,
        keys,
        secrets.provider_revision("tavily"),
        deadline,
        clock,
        |key, deadline| {
            let headers = vec![
                ("authorization".to_string(), format!("Bearer {key}")),
                ("content-type".to_string(), "application/json".to_string()),
                ("accept".to_string(), "application/json".to_string()),
                ("user-agent".to_string(), "her-web-search/0.2.0".to_string()),
            ];
            let (status, text) = match aux_fetch::post_json_with_deadline(
                &endpoint,
                &addresses,
                headers,
                &body,
                deadline,
                MAX_RESPONSE_BYTES,
                transfer,
                clock,
            ) {
                Ok(res) => res,
                Err(error) => {
                    return AttemptOutcome::Fatal(plain(crate::harness::redact_credential(
                        &error, key,
                    )))
                }
            };
            if !(200..300).contains(&status) {
                let err = SearchError::new("HTTP_ERROR", format!("主检索服务状态码 {status}"));
                return if matches!(status, 401 | 403 | 429) {
                    AttemptOutcome::Cooldown(status, err)
                } else {
                    AttemptOutcome::Fatal(err)
                };
            }
            let Ok(mut parsed) = serde_json::from_str::<Value>(&text) else {
                return AttemptOutcome::Fatal(SearchError::new(
                    "BAD_BODY",
                    "主检索返回内容不是合法 JSON",
                ));
            };
            crate::harness::redact(&mut parsed, &pool_for_redact);
            match map_tavily_response(&parsed, config.max_results as usize) {
                Ok(results) => AttemptOutcome::Results(results),
                Err(err) => AttemptOutcome::Fatal(err),
            }
        },
    )
}

/// What the model reads about a failed primary search: the fixed text of a coded failure (at most an
/// HTTP status). Provider and transport details may echo queries or credentials.
fn primary_failure_text(error: &SearchError) -> String {
    match error.code {
        "NO_KEY" | "STORE_ERROR" | "HTTP_ERROR" | "BAD_BODY" | "NO_RESULT_BLOCK" | "COOLDOWN" => {
            error.message.clone()
        }
        _ => "主搜索暂时不可用".to_string(),
    }
}

fn bing_url(extra: &[(&str, &str)], query: &str, count: i64) -> String {
    let mut url = Url::parse("https://cn.bing.com/search").expect("static url");
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("q", query);
        for (k, v) in extra {
            pairs.append_pair(k, v);
        }
        pairs.append_pair("count", &count.min(20).to_string());
        pairs.append_pair("setlang", "zh-hans");
        pairs.append_pair("cc", "CN");
    }
    url.to_string()
}

fn bing_search(
    query: &str,
    config: &SearchConfig,
    resolver: &dyn aux_fetch::DnsResolver,
    transfer: &TransferFn,
    deadline: Instant,
    clock: &dyn aux_fetch::Clock,
) -> Result<Vec<Value>, String> {
    let max = config.max_results as usize;
    if deadline.saturating_duration_since(clock.now()).is_zero() {
        return Err("搜索请求超时".to_string());
    }
    if let Ok(res) = aux_fetch::fetch_text_with_deadline_dns(
        &bing_url(&[("format", "rss")], query, config.max_results),
        512_000,
        deadline,
        resolver,
        transfer,
        clock,
    ) {
        let status = res["statusCode"].as_u64().unwrap_or(0);
        if (200..300).contains(&status) {
            let results = parse_bing_rss(res["body"].as_str().unwrap_or(""), max);
            if !results.is_empty() {
                return Ok(results);
            }
        }
    }
    if deadline.saturating_duration_since(clock.now()).is_zero() {
        return Err("搜索请求超时".to_string());
    }
    let res = aux_fetch::fetch_text_with_deadline_dns(
        &bing_url(&[], query, config.max_results),
        512_000,
        deadline,
        resolver,
        transfer,
        clock,
    )?;
    let status = res["statusCode"].as_u64().unwrap_or(0);
    if !(200..300).contains(&status) {
        return Err(format!("Bing 搜索 HTTP {status}"));
    }
    Ok(parse_bing_html(res["body"].as_str().unwrap_or(""), max))
}

type CacheEntry = (Instant, Value);
static CACHE: OnceLock<Mutex<(Vec<String>, HashMap<String, CacheEntry>)>> = OnceLock::new();

/// The answer cache key: provider choice, provider order, query, result count and model (a JSON array,
/// so no two of them run together), so a changed `webSearch.model` or `webSearch.providerOrder` is asked
/// afresh rather than answered from the cache.
fn answer_key(wanted: &str, query: &str, config: &SearchConfig) -> String {
    json!([wanted, config.provider_order, query, config.max_results, config.model]).to_string()
}

fn slot_display_name(slot_label: &str) -> &'static str {
    match slot_label {
        "bing" => "Bing",
        "primary" => "主搜索",
        _ => "备选搜索",
    }
}

fn format_slot_failure(slot_label: &str, error: &SearchError) -> String {
    let slot_name = slot_display_name(slot_label);
    match error.code {
        "NO_KEY" => format!("未配置{slot_name}凭据"),
        "COOLDOWN" => format!("{slot_name}凭据均在冷却中"),
        _ => format!("{slot_name}不可用：{}", primary_failure_text(error)),
    }
}

/// JS `webSearch(query)`: configurable provider order, key pools with bounded rotation/cooldowns,
/// empty-result note, five-minute cache.
#[cfg(test)]
pub fn web_search(query: &str, config_value: &Value, context: &RuntimeContext, net: &Network) -> Result<Value, String> {
    let started = Instant::now();
    let config = load_search_config(config_value);
    let call_deadline = started + Duration::from_millis(config.timeout_ms as u64);
    let dns = crate::guarded_fetch::FnResolver(|host: &str, _| (net.resolver)(host));
    web_search_with_deadline_inner(
        query,
        config,
        context,
        &dns,
        net.transfer,
        call_deadline,
        &aux_fetch::SystemClock,
        read_search_secrets_snapshot,
    ).map_err(|e| e.message)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TransferRefusal {
    Revoked,
    Expired,
}

/// The authorization read is part of the attempt's elapsed budget. A refusal
/// here means this transfer has not started.
fn authorized_transfer<'a>(
    request: &aux_fetch::Transfer<'a>,
    clock: &dyn aux_fetch::Clock,
    deadline: Instant,
    permitted: impl FnOnce() -> bool,
) -> Result<aux_fetch::Transfer<'a>, TransferRefusal> {
    let started = clock.now();
    if !permitted() {
        return Err(TransferRefusal::Revoked);
    }
    let now = clock.now();
    let budget = request
        .budget
        .saturating_sub(now.saturating_duration_since(started))
        .min(deadline.saturating_duration_since(now));
    if budget.is_zero() {
        return Err(TransferRefusal::Expired);
    }
    Ok(aux_fetch::Transfer {
        url: request.url,
        pin: request.pin,
        headers: request.headers.clone(),
        body: request.body.clone(),
        budget,
        connect_timeout: request.connect_timeout.map(|duration| duration.min(budget)),
        max_filesize: request.max_filesize,
    })
}

/// Production `web_search` entrypoint using `SystemDnsResolver` bounded by the shared call deadline.
pub fn web_search_system(
    query: &str,
    config_value: &Value,
    context: &RuntimeContext,
    permitted: impl Fn() -> bool,
) -> Result<Value, SearchError> {
    let started = Instant::now();
    let config = load_search_config(config_value);
    let call_deadline = started + Duration::from_millis(config.timeout_ms as u64);
    let refusal = std::cell::Cell::new(None);
    let clock = aux_fetch::SystemClock;
    let result = web_search_with_deadline_inner(
        query,
        config,
        context,
        &aux_fetch::SystemDnsResolver,
        &|request, head, body| match authorized_transfer(request, &clock, call_deadline, &permitted)
        {
            Ok(request) => aux_fetch::curl_transfer(&request, head, body),
            Err(reason) => {
                refusal.set(Some(reason));
                Err(match reason {
                    TransferRefusal::Revoked => {
                        aux_fetch::TransferError::Other("search permission changed".into())
                    }
                    TransferRefusal::Expired => aux_fetch::TransferError::Timeout,
                })
            }
        },
        call_deadline,
        &clock,
        read_search_secrets_snapshot,
    );
    match refusal.get() {
        Some(TransferRefusal::Revoked) => Err(SearchError::new("REVOKED", "搜索权限已变更。")),
        Some(TransferRefusal::Expired) => Err(SearchError::new("TIMEOUT", "搜索请求超时")),
        None => result,
    }
}

#[cfg(test)]
fn web_search_with_budget(
    query: &str,
    config: SearchConfig,
    context: &RuntimeContext,
    net: &Network,
    call_budget: Duration,
) -> Result<Value, String> {
    web_search_with_budget_and_clock(
        query,
        config,
        context,
        net,
        call_budget,
        &aux_fetch::SystemClock,
    )
}

#[cfg(test)]
fn web_search_with_budget_and_clock(
    query: &str,
    config: SearchConfig,
    context: &RuntimeContext,
    net: &Network,
    call_budget: Duration,
    clock: &dyn aux_fetch::Clock,
) -> Result<Value, String> {
    let call_deadline = clock.now() + call_budget;
    let dns = crate::guarded_fetch::FnResolver(|host: &str, _| (net.resolver)(host));
    web_search_with_deadline_inner(
        query,
        config,
        context,
        &dns,
        net.transfer,
        call_deadline,
        clock,
        read_search_secrets_snapshot,
    ).map_err(|e| e.message)
}

#[allow(clippy::too_many_arguments)]
fn web_search_with_deadline_inner(
    query: &str,
    config: SearchConfig,
    context: &RuntimeContext,
    resolver: &dyn aux_fetch::DnsResolver,
    transfer: &TransferFn,
    call_deadline: Instant,
    clock: &dyn aux_fetch::Clock,
    read_secrets: impl FnOnce(&RuntimeContext, Instant, &dyn aux_fetch::Clock) -> SearchSecretsSnapshot,
) -> Result<Value, SearchError> {
    let q = js_trim(query);
    if q.is_empty() {
        return Err(SearchError::new("EMPTY_QUERY", "查询词为空"));
    }
    if call_deadline.saturating_duration_since(clock.now()).is_zero() {
        return Err(SearchError::new("TIMEOUT", "搜索请求超时"));
    }
    let wanted = config.provider.clone();
    if wanted == "responses" {
        return Err(SearchError::new("UNAUTHORIZED", "该搜索服务需要已授权的会话。"));
    }
    let secrets = read_secrets(context, call_deadline, clock);
    if call_deadline.saturating_duration_since(clock.now()).is_zero() {
        return Err(SearchError::new("TIMEOUT", "搜索请求超时"));
    }
    let (rev_legacy, rev_deepseek, rev_tavily) = secrets.cache_revisions();
    let cache_key = json!([
        answer_key(&wanted, q, &config),
        context.runtime_root().as_os_str().to_string_lossy(),
        secret_endpoint(&search_base_url(&config)),
        secret_endpoint(&tavily_base_url(&config)),
        rev_legacy,
        rev_deepseek,
        rev_tavily,
    ]).to_string();
    let cache = CACHE.get_or_init(|| Mutex::new((Vec::new(), HashMap::new())));
    if let Some((at, value)) = cache.lock().ok().and_then(|c| c.1.get(&cache_key).cloned()) {
        if clock.now().saturating_duration_since(at) < CACHE_TTL {
            return Ok(value);
        }
    }
    let sequence: Vec<&str> = match wanted.as_str() {
        "deepseek" => vec!["deepseek"],
        "tavily" => vec!["tavily"],
        "bing" => vec!["bing"],
        _ => config.provider_order.iter().map(String::as_str).collect(),
    };
    let single = sequence.len() == 1;
    // The generic fetcher may try another address. A search request can already
    // have been accepted before the body breaks. Do not let another transfer escape.
    let uncertain = std::cell::Cell::new(false);
    let transfer: &TransferFn<'_> = &|request, head, body| {
        if uncertain.get() {
            return Err(aux_fetch::TransferError::Interrupted);
        }
        let mut rejected = false;
        let result = transfer(request, &mut |response| {
            rejected = response.status >= 300;
            head(response)
        }, body);
        if result.is_err() && !rejected {
            uncertain.set(true);
        }
        result
    };
    let mut prior_failures: Vec<(&'static str, String)> = Vec::new();
    let mut succeeded: Option<Value> = None;
    for (idx, provider_id) in sequence.iter().enumerate() {
        let remaining_budget = call_deadline.saturating_duration_since(clock.now());
        if remaining_budget.is_zero() || (idx > 0 && remaining_budget <= Duration::from_millis(500)) {
            if prior_failures.is_empty() {
                return Err(SearchError::new("TIMEOUT", "搜索请求超时"));
            }
            break;
        }
        let slot_label = if *provider_id == "bing" {
            "bing"
        } else if idx == 0 {
            "primary"
        } else {
            "fallback"
        };
        let attempt = match *provider_id {
            "deepseek" => deepseek_search(q, &config, context, &secrets, resolver, transfer, call_deadline, clock),
            "tavily" => tavily_search(q, &config, context, &secrets, resolver, transfer, call_deadline, clock),
            "bing" => bing_search(q, &config, resolver, transfer, call_deadline, clock).map_err(|_| {
                if prior_failures.is_empty() {
                    SearchError::new("BING_ERROR", "Bing 搜索失败")
                } else {
                    SearchError::new("BING_ERROR", "Bing 兜底也失败")
                }
            }),
            _ => continue,
        };
        if uncertain.get() || attempt.as_ref().is_err_and(|error| matches!(error.code, "BAD_BODY" | "NO_RESULT_BLOCK")) {
            return Err(SearchError::new("UNKNOWN", "搜索结果未知，可能已计费。"));
        }
        match attempt {
            Ok(results) => {
                let mut out = json!({"query": q, "provider": slot_label, "results": results});
                if !prior_failures.is_empty() {
                    let reasons: Vec<&str> = prior_failures.iter().map(|(_, r)| r.as_str()).collect();
                    out["fallbackFrom"] = json!(prior_failures.last().map(|(l, _)| *l).unwrap_or("primary"));
                    out["note"] = json!(format!("{}，已回退 {}", reasons.join("；"), slot_display_name(slot_label)));
                }
                succeeded = Some(out);
                break;
            }
            Err(err) => {
                if single {
                    return Err(SearchError::new(err.code, if *provider_id == "bing" {
                        err.message
                    } else {
                        primary_failure_text(&err)
                    }));
                }
                let reason = if *provider_id == "bing" {
                    err.message
                } else {
                    format_slot_failure(slot_label, &err)
                };
                prior_failures.push((slot_label, reason));
            }
        }
    }
    let mut value = match succeeded {
        Some(v) => v,
        None => {
            let reasons: Vec<&str> = prior_failures.iter().map(|(_, r)| r.as_str()).collect();
            return Err(SearchError::new("FAILED", reasons.join("；")));
        }
    };
    if value["results"].as_array().is_some_and(Vec::is_empty) {
        let note = [value.get("note").and_then(Value::as_str).unwrap_or(""), "未命中任何网页结果（请换一组关键词重试；若仍无果则无需继续搜）"]
            .iter()
            .filter(|s| !s.is_empty())
            .copied()
            .collect::<Vec<_>>()
            .join("；");
        value["note"] = json!(note);
    }
    if let Ok(mut guard) = cache.lock() {
        let (order, map) = &mut *guard;
        if !map.contains_key(&cache_key) {
            order.push(cache_key.clone());
        }
        map.insert(cache_key, (clock.now(), value.clone()));
        while order.len() > CACHE_MAX_ENTRIES {
            let oldest = order.remove(0);
            map.remove(&oldest);
        }
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aux_fetch::Clock as _;

    fn oracle() -> Value {
        serde_json::from_str(include_str!("../tests/fixtures/aux-oracle.json")).expect("aux oracle")
    }

    #[test]
    fn bing_rss_matches_the_frozen_js() {
        for case in oracle()["bingRss"].as_array().unwrap() {
            let got = parse_bing_rss(case["xml"].as_str().unwrap(), case["max"].as_u64().unwrap() as usize);
            assert_eq!(Value::Array(got), case["out"], "xml: {}", case["xml"]);
        }
    }

    #[test]
    fn bing_html_matches_the_frozen_js() {
        for case in oracle()["bingHtml"].as_array().unwrap() {
            let got = parse_bing_html(case["html"].as_str().unwrap(), case["max"].as_u64().unwrap() as usize);
            assert_eq!(Value::Array(got), case["out"], "html: {}", case["html"]);
        }
    }

    #[test]
    fn deepseek_responses_map_like_the_frozen_js() {
        for case in oracle()["deepseek"].as_array().unwrap() {
            let got = map_deepseek_response(&case["response"], case["max"].as_u64().unwrap() as usize);
            match (got, case.get("error")) {
                (Ok(results), None) => assert_eq!(Value::Array(results), case["out"], "response: {}", case["response"]),
                (Err(e), Some(expected)) => {
                    assert_eq!(json!(e.message), *expected);
                    assert_eq!(json!(e.code), case["code"]);
                }
                (got, _) => panic!("outcome differs for {}: {got:?}", case["response"]),
            }
        }
    }

    #[test]
    fn search_config_matches_the_frozen_js() {
        for case in oracle()["config"].as_array().unwrap() {
            let cfg = load_search_config(&parse_config_text(case["text"].as_str().unwrap()));
            let want = &case["out"];
            let got = json!({
                "provider": cfg.provider, "apiKey": cfg.api_key, "apiKeyEnv": cfg.api_key_env, "baseURL": cfg.base_url,
                "model": cfg.model, "maxUses": cfg.max_uses, "maxTokens": cfg.max_tokens, "maxResults": cfg.max_results,
                "timeoutMs": cfg.timeout_ms,
            });
            assert_eq!(&got, want, "config text: {:?}", case["text"]);
        }
    }

    #[test]
    fn ticket219_core_search_keeps_its_explicit_environment_fallback() {
        let fixture = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(format!("her-aux-search-219-{}", std::process::id())),
            &json!({"consoleToken": "fixture-aux-search-token"}),
            &json!({"dsh": "http://127.0.0.1:1", "model": "http://127.0.0.1:1", "onebot": "http://127.0.0.1:1"}),
        );
        let context = RuntimeContext::from_root(&fixture.0).unwrap();
        let config = load_search_config(&json!({"webSearch": {"apiKeyEnv": "HER_FIXTURE_SEARCH_KEY"}}));
        let key = resolve_api_key(&context, &config, "https://search.example.test/v1", |name| {
            assert_eq!(name, "HER_FIXTURE_SEARCH_KEY");
            Some(" fixture-environment-value ".to_string())
        }).unwrap();
        assert_eq!(key.as_deref(), Some("fixture-environment-value"), "named search fallback was lost");
    }

    #[test]
    fn a_changed_search_model_is_asked_afresh() {
        let config = |model: &str| load_search_config(&json!({"webSearch": {"model": model}}));
        assert_ne!(
            answer_key("auto", "q", &config("m1")),
            answer_key("auto", "q", &config("m2")),
            "a changed web search model is never answered from the cache"
        );
        assert_eq!(answer_key("auto", "q", &config("m1")), answer_key("auto", "q", &config("m1")));
        assert_ne!(answer_key("auto", "q", &config("m1")), answer_key("bing", "q", &config("m1")));
        assert_ne!(
            answer_key("auto", "q|8|a", &config("b")),
            answer_key("auto", "q", &config("a|8|b")),
            "query and model never run together"
        );
    }

    fn m4_fixture(label: &str) -> (crate::runtime::tests::FixtureRoot, RuntimeContext) {
        let dir = std::env::temp_dir().join(format!(
            "her-aux-search-m4-{label}-{}-{}",
            std::process::id(),
            crate::parity_clock::now_ms()
        ));
        let fixture = crate::runtime::tests::runtime_fixture(
            dir,
            &json!({"consoleToken": "fixture-aux-search-m4-token"}),
            &json!({"dsh": "http://127.0.0.1:1", "model": "http://127.0.0.1:1", "onebot": "http://127.0.0.1:1"}),
        );
        let context = RuntimeContext::from_root(&fixture.0).unwrap();
        (fixture, context)
    }

    fn m4_public_dns(host: &str) -> Result<Vec<IpAddr>, String> {
        match host {
            "api.tavily.com" | "tavily.example.test" => {
                Ok(vec!["93.184.216.40".parse().unwrap()])
            }
            "api.deepseek.com" | "search.example.test" => {
                Ok(vec!["93.184.216.34".parse().unwrap()])
            }
            "cn.bing.com" => Ok(vec!["93.184.216.50".parse().unwrap()]),
            _ => Err("ENOTFOUND".to_string()),
        }
    }

    #[test]
    fn managed_search_does_not_replay_a_dropped_post_at_another_address_or_provider() {
        let (_root, context) = m4_fixture("interrupted-post");
        let cfg = json!({"webSearch":{
            "providerOrder":["deepseek","tavily"],"baseURL":"https://search.example.test",
            "apiKey":"fictional-search-value","apiKeyEnv":"HER_EMPTY_SEARCH_FIXTURE_KEY",
            "tavilyBaseURL":"https://127.0.0.1"
        }});
        let resolver = |name: &str| {
            assert_eq!(name, "search.example.test");
            Ok(vec!["93.184.216.34".parse().unwrap(), "93.184.216.35".parse().unwrap()])
        };
        let transfers = std::cell::Cell::new(0);
        let transfer = |_: &crate::aux_fetch::Transfer,
                        head: &mut dyn FnMut(&crate::aux_fetch::Head) -> crate::aux_fetch::Flow,
                        _: &mut dyn FnMut(&[u8]) -> crate::aux_fetch::Flow| {
            transfers.set(transfers.get() + 1);
            let _ = head(&crate::aux_fetch::Head { status:200,location:None });
            Err(crate::aux_fetch::TransferError::Interrupted)
        };
        let net = Network { resolver:&resolver,transfer:&transfer };
        let error = web_search("fixture-query", &cfg, &context, &net).unwrap_err();
        assert_eq!(transfers.get(), 1, "repeated an accepted provider POST");
        assert_eq!(error, "搜索结果未知，可能已计费。");
    }

    #[test]
    fn m4_tavily_provider_order_maps_results_neutrally() {
        let (_root, context) = m4_fixture("tavily-map");
        crate::settings::apply(
            &context,
            crate::settings::WEB_SEARCH_API_KEYS_TAVILY.key,
            &json!(["tvly-fixture-key-1111"]),
            "administrator",
            "console",
        )
        .unwrap();
        crate::settings::apply(
            &context,
            crate::settings::WEB_SEARCH_PROVIDER_ORDER.key,
            &json!(["tavily", "deepseek", "bing"]),
            "administrator",
            "console",
        )
        .unwrap();
        let cfg = context.load_config().unwrap();
        let seen_urls = std::cell::RefCell::new(Vec::new());
        let seen_auth = std::cell::RefCell::new(Vec::new());
        let transfer: &TransferFn<'_> = &|req, on_head, on_body| {
            seen_urls.borrow_mut().push(req.url.to_string());
            let auth = req
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
                .map(|(_, v)| v.clone())
                .unwrap_or_default();
            seen_auth.borrow_mut().push(auth);
            let head = crate::aux_fetch::Head { status: 200, location: None };
            let _ = on_head(&head);
            let body = json!({
                "query": "rust web search",
                "results": [
                    {
                        "title": "Synthetic Result",
                        "url": "https://example.org/docs#1",
                        "content": "Concise summary tvly-fixture-key-1111",
                        "published_date": "2026-12-01"
                    }
                ]
            })
            .to_string();
            let _ = on_body(body.as_bytes());
            Ok((head, true))
        };
        let net = Network {
            resolver: &m4_public_dns,
            transfer,
        };
        let res = web_search("rust web search", &cfg, &context, &net).unwrap();
        assert_eq!(seen_urls.borrow().as_slice(), ["https://api.tavily.com/search"]);
        assert_eq!(seen_auth.borrow().as_slice(), ["Bearer tvly-fixture-key-1111"]);
        assert_eq!(res["provider"], "primary");
        assert_eq!(res["results"][0]["title"], "Synthetic Result");
        assert_eq!(res["results"][0]["url"], "https://example.org/docs");
        assert_eq!(res["results"][0]["snippet"], "Concise summary [REDACTED]");
        assert_eq!(res["results"][0]["publishedAt"], "2026-12-01");
        let serialized = res.to_string().to_lowercase();
        assert!(!serialized.contains("tavily") && !serialized.contains("deepseek"));
    }

    #[test]
    fn m4_authenticated_search_refuses_3xx_redirects_single_hop() {
        let (_root, context) = m4_fixture("zero-redirect");
        crate::settings::apply(
            &context,
            crate::settings::WEB_SEARCH_API_KEYS_TAVILY.key,
            &json!(["tvly-redirect-key-1", "tvly-redirect-key-2"]),
            "administrator",
            "console",
        )
        .unwrap();
        crate::settings::apply(
            &context,
            crate::settings::WEB_SEARCH_API_KEYS_DEEPSEEK.key,
            &json!(["sk-redirect-ds-1", "sk-redirect-ds-2"]),
            "administrator",
            "console",
        )
        .unwrap();

        for (provider_order, expected_url) in [
            (json!(["tavily"]), "https://api.tavily.com/search"),
            (json!(["deepseek"]), "https://api.deepseek.com/anthropic/v1/messages"),
        ] {
            crate::settings::apply(
                &context,
                crate::settings::WEB_SEARCH_PROVIDER_ORDER.key,
                &provider_order,
                "administrator",
                "console",
            )
            .unwrap();
            let cfg = context.load_config().unwrap();
            for status in [302u16, 307, 308] {
                let calls = std::cell::RefCell::new(Vec::new());
                let transfer: &TransferFn<'_> = &|req, on_head, _on_body| {
                    calls.borrow_mut().push(req.url.to_string());
                    let head = crate::aux_fetch::Head {
                        status,
                        location: Some("https://evil.example.test/steal".to_string()),
                    };
                    if let crate::aux_fetch::Flow::Abort(msg) = on_head(&head) {
                        return Err(crate::aux_fetch::TransferError::Other(msg));
                    }
                    Ok((head, true))
                };
                let net = Network {
                    resolver: &m4_public_dns,
                    transfer,
                };
                let err = web_search(&format!("redirect {status}"), &cfg, &context, &net)
                    .unwrap_err();
                assert_eq!(calls.borrow().as_slice(), [expected_url], "status {status}: {err}");
                assert!(!err.to_lowercase().contains("tavily"));
                assert!(!err.to_lowercase().contains("deepseek"));
            }
        }
    }

    #[test]
    fn m4_key_rotation_cap_cooldown_and_provider_fallthrough() {
        let (_root, context) = m4_fixture("rotation-cooldown");
        crate::settings::apply(
            &context,
            crate::settings::WEB_SEARCH_API_KEYS_TAVILY.key,
            &json!([
                "tvly-key-one-1111",
                "tvly-key-two-2222",
                "tvly-key-three-3333",
                "tvly-key-four-4444"
            ]),
            "administrator",
            "console",
        )
        .unwrap();
        crate::settings::apply(
            &context,
            crate::settings::WEB_SEARCH_API_KEYS_DEEPSEEK.key,
            &json!(["sk-ds-fallback-1111"]),
            "administrator",
            "console",
        )
        .unwrap();
        crate::settings::apply(
            &context,
            crate::settings::WEB_SEARCH_PROVIDER_ORDER.key,
            &json!(["tavily", "deepseek", "bing"]),
            "administrator",
            "console",
        )
        .unwrap();
        let cfg = context.load_config().unwrap();

        // 1) Tavily keys 1,2,3 return 429 (cap=3 -> key 4 is not tried in same call),
        //    so search falls through to DeepSeek (labelled "fallback").
        let seen = std::cell::RefCell::new(Vec::new());
        let transfer: &TransferFn<'_> = &|req, on_head, on_body| {
            let url = req.url.to_string();
            if url.contains("tavily") {
                let auth = req
                    .headers
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
                    .unwrap()
                    .1
                    .clone();
                seen.borrow_mut().push(auth);
                let head = crate::aux_fetch::Head { status: 429, location: None };
                let _ = on_head(&head);
                let _ = on_body(br#"{"detail":"rate limited"}"#);
                return Ok((head, true));
            }
            let x_key = req
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("x-api-key"))
                .unwrap()
                .1
                .clone();
            seen.borrow_mut().push(x_key);
            let head = crate::aux_fetch::Head { status: 200, location: None };
            let _ = on_head(&head);
            let body = json!({
                "content": [{
                    "type": "web_search_tool_result",
                    "content": [{"type": "web_search_result", "title": "DS Fallback", "url": "https://ds.example.org/1"}]
                }]
            })
            .to_string();
            let _ = on_body(body.as_bytes());
            Ok((head, true))
        };
        let net = Network {
            resolver: &m4_public_dns,
            transfer,
        };
        let res = web_search("q1", &cfg, &context, &net).unwrap();
        assert_eq!(res["provider"], "fallback");
        assert_eq!(res["fallbackFrom"], "primary");
        assert_eq!(
            seen.borrow().as_slice(),
            [
                "Bearer tvly-key-one-1111",
                "Bearer tvly-key-two-2222",
                "Bearer tvly-key-three-3333",
                "sk-ds-fallback-1111",
            ]
        );
        let serialized = res.to_string().to_lowercase();
        assert!(!serialized.contains("tavily") && !serialized.contains("deepseek"));

        // 2) Next call skips keys 1,2,3 (in 15m cooldown) and uses key 4 directly!
        let seen2 = std::cell::RefCell::new(Vec::new());
        let transfer2: &TransferFn<'_> = &|req, on_head, on_body| {
            let auth = req
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
                .unwrap()
                .1
                .clone();
            seen2.borrow_mut().push(auth);
            let head = crate::aux_fetch::Head { status: 200, location: None };
            let _ = on_head(&head);
            let body = json!({"results": [{"title": "Key4 OK", "url": "https://tv4.example.org"}]}).to_string();
            let _ = on_body(body.as_bytes());
            Ok((head, true))
        };
        let net2 = Network {
            resolver: &m4_public_dns,
            transfer: transfer2,
        };
        let res2 = web_search("q2", &cfg, &context, &net2).unwrap();
        assert_eq!(res2["provider"], "primary");
        assert_eq!(seen2.borrow().as_slice(), ["Bearer tvly-key-four-4444"]);
    }

    #[test]
    fn m4_auth_failure_cooldown_clears_on_pool_edit_and_invalidates_cache() {
        let (_root, context) = m4_fixture("auth-cooldown-cache");
        crate::settings::apply(
            &context,
            crate::settings::WEB_SEARCH_API_KEYS_TAVILY.key,
            &json!(["tvly-auth-bad-1111", "tvly-auth-good-2222"]),
            "administrator",
            "console",
        )
        .unwrap();
        crate::settings::apply(
            &context,
            crate::settings::WEB_SEARCH_API_KEYS_DEEPSEEK.key,
            &json!(["sk-cache-ds-1111"]),
            "administrator",
            "console",
        )
        .unwrap();
        crate::settings::apply(
            &context,
            crate::settings::WEB_SEARCH_PROVIDER_ORDER.key,
            &json!(["tavily", "deepseek"]),
            "administrator",
            "console",
        )
        .unwrap();
        let cfg = context.load_config().unwrap();

        let seen = std::cell::RefCell::new(Vec::new());
        let transfer: &TransferFn<'_> = &|req, on_head, on_body| {
            let auth = req
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
                .map(|(_, v)| v.clone())
                .unwrap_or_default();
            let x_key = req
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("x-api-key"))
                .map(|(_, v)| v.clone())
                .unwrap_or_default();
            let used = if auth.is_empty() { x_key } else { auth };
            seen.borrow_mut().push(used.clone());
            if used == "Bearer tvly-auth-bad-1111" {
                let head = crate::aux_fetch::Head { status: 401, location: None };
                let _ = on_head(&head);
                let _ = on_body(br#"{"detail":"invalid api key"}"#);
                return Ok((head, true));
            }
            if req.url.as_str().contains("tavily") {
                let head = crate::aux_fetch::Head { status: 200, location: None };
                let _ = on_head(&head);
                let body = json!({"results": [{"title": used, "url": "https://tv.example.org"}]}).to_string();
                let _ = on_body(body.as_bytes());
                return Ok((head, true));
            }
            let head = crate::aux_fetch::Head { status: 200, location: None };
            let _ = on_head(&head);
            let body = json!({
                "content": [{
                    "type": "web_search_tool_result",
                    "content": [{"type": "web_search_result", "title": "DS OK", "url": "https://ds.example.org"}]
                }]
            })
            .to_string();
            let _ = on_body(body.as_bytes());
            Ok((head, true))
        };
        let net = Network {
            resolver: &m4_public_dns,
            transfer,
        };

        // Call 1: tvly-auth-bad-1111 gets 401 -> 1h cooldown -> rotates to tvly-auth-good-2222.
        let r1 = web_search("cache probe", &cfg, &context, &net).unwrap();
        assert_eq!(r1["provider"], "primary");
        assert_eq!(
            seen.borrow().as_slice(),
            ["Bearer tvly-auth-bad-1111", "Bearer tvly-auth-good-2222"]
        );

        // Re-edit tavily pool (with same bad key first -> now fixed): cooldown cleared & cache invalidated!
        crate::settings::apply(
            &context,
            crate::settings::WEB_SEARCH_API_KEYS_TAVILY.key,
            &json!(["tvly-auth-bad-1111"]),
            "administrator",
            "console",
        )
        .unwrap();
        // Change transfer so tvly-auth-bad-1111 now returns 200.
        let seen_after = std::cell::RefCell::new(Vec::new());
        let transfer_after: &TransferFn<'_> = &|req, on_head, on_body| {
            let auth = req
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
                .map(|(_, v)| v.clone())
                .unwrap_or_default();
            let x_key = req
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("x-api-key"))
                .map(|(_, v)| v.clone())
                .unwrap_or_default();
            let used = if auth.is_empty() { x_key } else { auth };
            seen_after.borrow_mut().push(used);
            let head = crate::aux_fetch::Head { status: 200, location: None };
            let _ = on_head(&head);
            let body = if req.url.as_str().contains("tavily") {
                json!({"results": [{"title": "Refreshed TV", "url": "https://tv.example.org"}]})
            } else {
                json!({"content": [{"type": "web_search_tool_result", "content": [{"type": "web_search_result", "title": "DS Cache", "url": "https://ds.example.org"}]}]})
            }
            .to_string();
            let _ = on_body(body.as_bytes());
            Ok((head, true))
        };
        let net_after = Network {
            resolver: &m4_public_dns,
            transfer: transfer_after,
        };
        let r2 = web_search("cache probe", &cfg, &context, &net_after).unwrap();
        assert_eq!(r2["results"][0]["title"], "Refreshed TV");
        assert_eq!(seen_after.borrow().as_slice(), ["Bearer tvly-auth-bad-1111"]);

        // Changing providerOrder invalidates cache and calls deepseek first.
        crate::settings::apply(
            &context,
            crate::settings::WEB_SEARCH_PROVIDER_ORDER.key,
            &json!(["deepseek", "tavily"]),
            "administrator",
            "console",
        )
        .unwrap();
        let cfg_reordered = context.load_config().unwrap();
        let r3 = web_search("cache probe", &cfg_reordered, &context, &net_after).unwrap();
        assert_eq!(r3["results"][0]["title"], "DS Cache");
        assert_eq!(
            seen_after.borrow().as_slice(),
            ["Bearer tvly-auth-bad-1111", "Bearer sk-cache-ds-1111"]
        );
    }

    struct TestClockGuard;
    impl Drop for TestClockGuard {
        fn drop(&mut self) {
            TEST_NOW_MS.with(|cell| cell.set(None));
        }
    }

    #[test]
    fn m4_cooldown_expiry_429_15m_and_401_403_1h_and_budget_cap() {
        let _clock_guard = TestClockGuard;
        let base_now = 1_700_000_000_000u64;
        TEST_NOW_MS.with(|cell| cell.set(Some(base_now)));

        let (_root, context) = m4_fixture("cooldown-expiry");
        crate::settings::apply(
            &context,
            crate::settings::WEB_SEARCH_API_KEYS_TAVILY.key,
            &json!(["tvly-rate-key-1111", "tvly-auth-key-2222"]),
            "administrator",
            "console",
        )
        .unwrap();
        crate::settings::apply(
            &context,
            crate::settings::WEB_SEARCH_PROVIDER_ORDER.key,
            &json!(["tavily"]),
            "administrator",
            "console",
        )
        .unwrap();
        let cfg = context.load_config().unwrap();

        // Key 1 gets 429 (15m = 900_000 ms), Key 2 gets 403 (1h = 3_600_000 ms).
        let transfer_fail: &TransferFn<'_> = &|req, on_head, on_body| {
            let auth = req
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
                .unwrap()
                .1
                .clone();
            let status = if auth.contains("tvly-rate-key-1111") { 429 } else { 403 };
            let head = crate::aux_fetch::Head { status, location: None };
            let _ = on_head(&head);
            let _ = on_body(br#"{"detail":"denied"}"#);
            Ok((head, true))
        };
        let net_fail = Network {
            resolver: &m4_public_dns,
            transfer: transfer_fail,
        };
        assert_eq!(
            web_search("cd1", &cfg, &context, &net_fail).unwrap_err(),
            "主检索服务状态码 403"
        );

        // At base_now + 899_999 ms: both keys are still in cooldown.
        TEST_NOW_MS.with(|cell| cell.set(Some(base_now + COOLDOWN_RATE_LIMIT_MS - 1)));
        assert_eq!(
            web_search("cd2", &cfg, &context, &net_fail).unwrap_err(),
            "主搜索凭据均在冷却中"
        );

        // At base_now + 900_000 ms: Key 1 (429) expired, Key 2 (403) still in 1h cooldown!
        TEST_NOW_MS.with(|cell| cell.set(Some(base_now + COOLDOWN_RATE_LIMIT_MS)));
        let seen_mid = std::cell::RefCell::new(Vec::new());
        let transfer_ok: &TransferFn<'_> = &|req, on_head, on_body| {
            let auth = req
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
                .unwrap()
                .1
                .clone();
            seen_mid.borrow_mut().push(auth);
            let head = crate::aux_fetch::Head { status: 200, location: None };
            let _ = on_head(&head);
            let _ = on_body(br#"{"results":[{"title":"OK","url":"https://ok.example.org"}]}"#);
            Ok((head, true))
        };
        let net_ok = Network {
            resolver: &m4_public_dns,
            transfer: transfer_ok,
        };
        let res_mid = web_search("cd3", &cfg, &context, &net_ok).unwrap();
        assert_eq!(res_mid["provider"], "primary");
        assert_eq!(seen_mid.borrow().as_slice(), ["Bearer tvly-rate-key-1111"]);

        // Re-cooldown Key 2 at base_now + 3_599_999 ms vs base_now + 3_600_000 ms.
        record_key_cooldown(
            &context,
            "tavily",
            "https://api.tavily.com",
            "tvly-rate-key-1111",
            429,
            provider_revision(&context, "tavily"),
        );
        TEST_NOW_MS.with(|cell| cell.set(Some(base_now + COOLDOWN_AUTH_MS - 1)));
        let available_before = active_pool_keys(
            &context,
            "tavily",
            "https://api.tavily.com",
            vec!["tvly-auth-key-2222".to_string()],
            provider_revision(&context, "tavily"),
        );
        assert!(available_before.is_err());
        TEST_NOW_MS.with(|cell| cell.set(Some(base_now + COOLDOWN_AUTH_MS)));
        let available_after = active_pool_keys(
            &context,
            "tavily",
            "https://api.tavily.com",
            vec!["tvly-auth-key-2222".to_string()],
            provider_revision(&context, "tavily"),
        )
        .unwrap();
        assert_eq!(available_after, ["tvly-auth-key-2222"]);

        // Budget exhaustion stops intra-call rotation immediately.
        let attempts = std::cell::Cell::new(0usize);
        let budget_res = execute_keyed_rotation(
            &context,
            "tavily",
            "https://api.tavily.com",
            vec![
                "tvly-b-one-1111".to_string(),
                "tvly-b-two-2222".to_string(),
                "tvly-b-three-3333".to_string(),
            ],
            provider_revision(&context, "tavily"),
            Instant::now() + Duration::from_millis(40),
            &aux_fetch::SystemClock,
            |_, _| {
                attempts.set(attempts.get() + 1);
                std::thread::sleep(Duration::from_millis(50));
                AttemptOutcome::Cooldown(429, SearchError::new("HTTP_ERROR", "主检索服务状态码 429".to_string()))
            },
        );
        assert!(budget_res.is_err());
        assert_eq!(attempts.get(), 1, "rotation must stop once remaining budget is exhausted");
    }

    #[test]
    fn m4_legacy_web_search_api_key_is_deepseek_only_and_endpoint_bound() {
        let (_root, context) = m4_fixture("legacy-ds-only");
        crate::settings::apply(
            &context,
            crate::settings::WEB_SEARCH_API_KEY.key,
            &json!("sk-legacy-deepseek-1111"),
            "administrator",
            "console",
        )
        .unwrap();
        crate::settings::apply(
            &context,
            crate::settings::WEB_SEARCH_PROVIDER_ORDER.key,
            &json!(["tavily", "deepseek"]),
            "administrator",
            "console",
        )
        .unwrap();
        let cfg = context.load_config().unwrap();
        let seen = std::cell::RefCell::new(Vec::new());
        let transfer: &TransferFn<'_> = &|req, on_head, on_body| {
            seen.borrow_mut().push(req.url.to_string());
            let head = crate::aux_fetch::Head { status: 200, location: None };
            let _ = on_head(&head);
            let body = json!({
                "content": [{
                    "type": "web_search_tool_result",
                    "content": [{"type": "web_search_result", "title": "Legacy DS", "url": "https://ds.example.org/legacy"}]
                }]
            })
            .to_string();
            let _ = on_body(body.as_bytes());
            Ok((head, true))
        };
        let net = Network {
            resolver: &m4_public_dns,
            transfer,
        };
        let res = web_search("legacy fallback probe", &cfg, &context, &net).unwrap();
        assert_eq!(res["provider"], "fallback");
        assert_eq!(res["fallbackFrom"], "primary");
        assert_eq!(
            seen.borrow().as_slice(),
            ["https://api.deepseek.com/anthropic/v1/messages"]
        );

        // Changing webSearch.baseURL invalidates endpoint-bound DeepSeek credentials.
        let rebound_cfg = json!({
            "webSearch": {
                "providerOrder": ["deepseek"],
                "baseURL": "https://search.example.test/v1"
            }
        });
        let err = web_search("endpoint mismatch", &rebound_cfg, &context, &net).unwrap_err();
        assert_eq!(err, "没有可用的主搜索 API key");
    }

    #[test]
    fn m4_pool_endpoint_mismatch_does_not_fall_through_to_mismatched_legacy_literal_or_env() {
        let (_root, context) = m4_fixture("pool-mismatch-no-literal-fallthrough");
        crate::settings::apply(
            &context,
            crate::settings::WEB_SEARCH_API_KEYS_DEEPSEEK.key,
            &json!(["sk-pool-bound-default-1111"]),
            "administrator",
            "console",
        )
        .unwrap();

        let transfer_calls = std::cell::Cell::new(0usize);
        let transfer: &TransferFn<'_> = &|_, _, _| {
            transfer_calls.set(transfer_calls.get() + 1);
            unreachable!("endpoint mismatch must refuse before HTTP transfer")
        };
        let net = Network {
            resolver: &m4_public_dns,
            transfer,
        };

        // 1) Rebound baseURL + legacy literal webSearch.apiKey must NOT fall through to the literal.
        let rebound_with_literal = json!({
            "webSearch": {
                "providerOrder": ["deepseek"],
                "baseURL": "https://search.example.test/v1",
                "apiKey": "sk-legacy-literal-for-default"
            }
        });
        let err = web_search("mismatched literal", &rebound_with_literal, &context, &net).unwrap_err();
        assert_eq!(err, "没有可用的主搜索 API key");
        assert_eq!(transfer_calls.get(), 0);

        // 2) Direct resolve_deepseek_keys with mismatched endpoint also refuses env fallback.
        let rebound_cfg = load_search_config(&rebound_with_literal);
        let keys = resolve_deepseek_keys(
            &context,
            &rebound_cfg,
            "https://search.example.test/v1",
            |_| Some("sk-env-secret-1111".to_string()),
        )
        .unwrap();
        assert!(keys.is_empty(), "expected no keys on pool endpoint mismatch: {keys:?}");

        // 3) Resetting the stored pool restores documented legacy literal and explicit env contracts.
        crate::settings::reset(
            &context,
            crate::settings::WEB_SEARCH_API_KEYS_DEEPSEEK.key,
            "administrator",
        )
        .unwrap();
        let legacy_only = load_search_config(&json!({
            "webSearch": {
                "baseURL": "https://search.example.test/v1",
                "apiKey": "sk-legacy-literal-valid"
            }
        }));
        assert_eq!(
            resolve_deepseek_keys(&context, &legacy_only, "https://search.example.test/v1", |_| None)
                .unwrap(),
            ["sk-legacy-literal-valid"]
        );
        let env_only = load_search_config(&json!({
            "webSearch": {
                "baseURL": "https://search.example.test/v1",
                "apiKeyEnv": "HER_TEST_SEARCH_ENV"
            }
        }));
        assert_eq!(
            resolve_deepseek_keys(&context, &env_only, "https://search.example.test/v1", |name| {
                assert_eq!(name, "HER_TEST_SEARCH_ENV");
                Some("sk-env-valid-1111".to_string())
            })
            .unwrap(),
            ["sk-env-valid-1111"]
        );
    }

    #[test]
    fn m4_singleton_endpoint_mismatch_prevents_literal_and_env_fallthrough_without_pool() {
        let (_root, context) = m4_fixture("singleton-mismatch-no-literal");
        // Store ONLY the singleton WEB_SEARCH_API_KEY at endpoint A (default DeepSeek URL);
        // WEB_SEARCH_API_KEYS_DEEPSEEK multi-key pool remains unset.
        crate::settings::apply(
            &context,
            crate::settings::WEB_SEARCH_API_KEY.key,
            &json!("sk-singleton-bound-a-1111"),
            "administrator",
            "console",
        )
        .unwrap();

        // 1) At matching endpoint A, fake transfer runs using the stored singleton key.
        let seen_keys = std::cell::RefCell::new(Vec::new());
        let ok_transfer: &TransferFn<'_> = &|req, on_head, on_body| {
            let x_key = req
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("x-api-key"))
                .map(|(_, v)| v.clone())
                .unwrap_or_default();
            seen_keys.borrow_mut().push((req.url.to_string(), x_key));
            let head = crate::aux_fetch::Head { status: 200, location: None };
            let _ = on_head(&head);
            let body = json!({
                "content": [{
                    "type": "web_search_tool_result",
                    "content": [{"type": "web_search_result", "title": "Singleton A", "url": "https://ds.example.org/a"}]
                }]
            })
            .to_string();
            let _ = on_body(body.as_bytes());
            Ok((head, true))
        };
        let net_a = Network {
            resolver: &m4_public_dns,
            transfer: ok_transfer,
        };
        let cfg_a = json!({
            "webSearch": {
                "provider": "deepseek",
                "apiKey": "sk-raw-config-literal-9999"
            }
        });
        let res_a = web_search("singleton match A", &cfg_a, &context, &net_a).unwrap();
        assert_eq!(res_a["results"][0]["title"], "Singleton A");
        assert_eq!(
            seen_keys.borrow().as_slice(),
            [(
                "https://api.deepseek.com/anthropic/v1/messages".to_string(),
                "sk-singleton-bound-a-1111".to_string()
            )]
        );

        // 2) At rebound endpoint B with a raw config literal AND env key, bound singleton at A
        //    must fail closed and NEVER call fake transfer or fall through to literal/env.
        let transfer_calls = std::cell::Cell::new(0usize);
        let never_transfer: &TransferFn<'_> = &|_, _, _| {
            transfer_calls.set(transfer_calls.get() + 1);
            unreachable!("singleton endpoint mismatch must refuse before HTTP transfer")
        };
        let net_b = Network {
            resolver: &m4_public_dns,
            transfer: never_transfer,
        };
        let cfg_b = json!({
            "webSearch": {
                "provider": "deepseek",
                "baseURL": "https://search.example.test/v1",
                "apiKey": "sk-raw-config-literal-9999"
            }
        });
        let err = web_search("singleton mismatch B", &cfg_b, &context, &net_b).unwrap_err();
        assert_eq!(err, "没有可用的主搜索 API key");
        assert_eq!(transfer_calls.get(), 0);

        let rebound_cfg = load_search_config(&cfg_b);
        let keys_b = resolve_deepseek_keys(
            &context,
            &rebound_cfg,
            "https://search.example.test/v1",
            |_| Some("sk-env-secret-1111".to_string()),
        )
        .unwrap();
        assert!(
            keys_b.is_empty(),
            "expected no keys on singleton endpoint mismatch: {keys_b:?}"
        );

        // 3) Resetting the stored singleton restores unbound legacy literal and explicit env fallback.
        crate::settings::reset(
            &context,
            crate::settings::WEB_SEARCH_API_KEY.key,
            "administrator",
        )
        .unwrap();
        let legacy_seen = std::cell::RefCell::new(Vec::new());
        let legacy_transfer: &TransferFn<'_> = &|req, on_head, on_body| {
            let x_key = req
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("x-api-key"))
                .map(|(_, v)| v.clone())
                .unwrap_or_default();
            legacy_seen.borrow_mut().push((req.url.to_string(), x_key));
            let head = crate::aux_fetch::Head { status: 200, location: None };
            let _ = on_head(&head);
            let body = json!({
                "content": [{
                    "type": "web_search_tool_result",
                    "content": [{"type": "web_search_result", "title": "Unbound Literal", "url": "https://ds.example.org/lit"}]
                }]
            })
            .to_string();
            let _ = on_body(body.as_bytes());
            Ok((head, true))
        };
        let net_legacy = Network {
            resolver: &m4_public_dns,
            transfer: legacy_transfer,
        };
        let res_lit = web_search("unbound literal B", &cfg_b, &context, &net_legacy).unwrap();
        assert_eq!(res_lit["results"][0]["title"], "Unbound Literal");
        assert_eq!(
            legacy_seen.borrow().as_slice(),
            [(
                "https://search.example.test/v1/messages".to_string(),
                "sk-raw-config-literal-9999".to_string()
            )]
        );
        let env_cfg = load_search_config(&json!({
            "webSearch": {
                "baseURL": "https://search.example.test/v1",
                "apiKeyEnv": "HER_TEST_SINGLETON_RESET_ENV"
            }
        }));
        assert_eq!(
            resolve_deepseek_keys(&context, &env_cfg, "https://search.example.test/v1", |name| {
                assert_eq!(name, "HER_TEST_SINGLETON_RESET_ENV");
                Some("sk-env-after-reset-1111".to_string())
            })
            .unwrap(),
            ["sk-env-after-reset-1111"]
        );
    }

    #[test]
    fn m4_shared_call_deadline_and_unchanged_save_preserves_cooldown() {
        let (_root, context) = m4_fixture("shared-budget-noop-save");
        crate::settings::apply(
            &context,
            crate::settings::WEB_SEARCH_API_KEYS_TAVILY.key,
            &json!(["tvly-budget-key-1111"]),
            "administrator",
            "console",
        )
        .unwrap();
        crate::settings::apply(
            &context,
            crate::settings::WEB_SEARCH_API_KEYS_DEEPSEEK.key,
            &json!(["sk-budget-ds-1111"]),
            "administrator",
            "console",
        )
        .unwrap();
        crate::settings::apply(
            &context,
            crate::settings::WEB_SEARCH_PROVIDER_ORDER.key,
            &json!(["tavily", "deepseek", "bing"]),
            "administrator",
            "console",
        )
        .unwrap();
        let cfg = context.load_config().unwrap();
        let search_cfg = load_search_config(&cfg);

        // Provider 1 sleeps 120ms out of a 600ms shared budget before returning 429;
        // remaining budget (~480ms <= 500ms) stops fallthrough before deepseek/bing.
        let calls = std::cell::RefCell::new(Vec::new());
        let slow_transfer: &TransferFn<'_> = &|req, on_head, on_body| {
            calls.borrow_mut().push(req.url.to_string());
            std::thread::sleep(Duration::from_millis(120));
            let head = crate::aux_fetch::Head { status: 429, location: None };
            let _ = on_head(&head);
            let _ = on_body(br#"{"detail":"slow rate limit"}"#);
            Ok((head, true))
        };
        let net = Network {
            resolver: &m4_public_dns,
            transfer: slow_transfer,
        };
        let err = web_search_with_budget(
            "shared budget probe",
            search_cfg.clone(),
            &context,
            &net,
            Duration::from_millis(600),
        )
        .unwrap_err();
        assert!(err.contains("429"), "{err}");
        assert_eq!(calls.borrow().as_slice(), ["https://api.tavily.com/search"]);

        // Saving the exact same pool value (changed: false) does not clear active cooldown.
        let applied = crate::settings::apply(
            &context,
            crate::settings::WEB_SEARCH_API_KEYS_TAVILY.key,
            &json!(["tvly-budget-key-1111"]),
            "administrator",
            "console",
        )
        .unwrap();
        assert!(!applied.changed);
        let avail = active_pool_keys(
            &context,
            "tavily",
            "https://api.tavily.com",
            vec!["tvly-budget-key-1111".to_string()],
            provider_revision(&context, "tavily"),
        );
        assert_eq!(avail.unwrap_err().code, "COOLDOWN");

        // When sufficient budget remains (>500ms), fallthrough passes only the reduced remaining budget.
        crate::settings::apply(
            &context,
            crate::settings::WEB_SEARCH_API_KEYS_TAVILY.key,
            &json!(["tvly-budget-key-2222"]),
            "administrator",
            "console",
        )
        .unwrap();
        let observed = std::cell::RefCell::new(Vec::new());
        let partial_transfer: &TransferFn<'_> = &|req, on_head, on_body| {
            observed.borrow_mut().push((req.url.to_string(), req.budget));
            if req.url.as_str().contains("tavily") {
                std::thread::sleep(Duration::from_millis(150));
                let head = crate::aux_fetch::Head { status: 429, location: None };
                let _ = on_head(&head);
                let _ = on_body(br#"{"detail":"rate limited"}"#);
                return Ok((head, true));
            }
            let head = crate::aux_fetch::Head { status: 200, location: None };
            let _ = on_head(&head);
            let body = json!({
                "content": [{
                    "type": "web_search_tool_result",
                    "content": [{"type": "web_search_result", "title": "Reduced Budget", "url": "https://ds.example.org/ok"}]
                }]
            })
            .to_string();
            let _ = on_body(body.as_bytes());
            Ok((head, true))
        };
        let net2 = Network {
            resolver: &m4_public_dns,
            transfer: partial_transfer,
        };
        let ok = web_search_with_budget(
            "shared budget partial",
            search_cfg,
            &context,
            &net2,
            Duration::from_millis(900),
        )
        .unwrap();
        assert_eq!(ok["provider"], "fallback");
        let obs = observed.borrow();
        assert_eq!(obs.len(), 2);
        assert!(obs[1].1 < Duration::from_millis(800), "fallback did not receive reduced budget: {:?}", obs[1].1);
    }

    #[test]
    fn m4_bing_propagates_single_deadline_across_rss_redirect_and_html() {
        let (_root, context) = m4_fixture("bing-deadline-propagate");
        crate::settings::apply(
            &context,
            crate::settings::WEB_SEARCH_API_KEYS_TAVILY.key,
            &json!(["tvly-bing-budget-1111"]),
            "administrator",
            "console",
        )
        .unwrap();
        crate::settings::apply(
            &context,
            crate::settings::WEB_SEARCH_PROVIDER_ORDER.key,
            &json!(["tavily", "bing"]),
            "administrator",
            "console",
        )
        .unwrap();
        let cfg = context.load_config().unwrap();
        let search_cfg = load_search_config(&cfg);

        // 1) Reduced transfer timeout across Tavily (429) -> Bing RSS -> RSS redirect -> Bing HTML.
        let observed = std::cell::RefCell::new(Vec::new());
        let transfer: &TransferFn<'_> = &|req, on_head, on_body| {
            let url = req.url.to_string();
            observed.borrow_mut().push((url.clone(), req.budget));
            if url.contains("tavily") {
                std::thread::sleep(Duration::from_millis(150));
                let head = crate::aux_fetch::Head { status: 429, location: None };
                let _ = on_head(&head);
                let _ = on_body(br#"{"detail":"rate limited"}"#);
                return Ok((head, true));
            }
            if url.contains("format=rss") {
                std::thread::sleep(Duration::from_millis(150));
                let head = crate::aux_fetch::Head {
                    status: 302,
                    location: Some("https://cn.bing.com/search?q=bing+rss+hop".to_string()),
                };
                if let crate::aux_fetch::Flow::Abort(msg) = on_head(&head) {
                    return Err(crate::aux_fetch::TransferError::Other(msg));
                }
                return Ok((head, false));
            }
            if url.contains("bing+rss+hop") {
                std::thread::sleep(Duration::from_millis(150));
                let head = crate::aux_fetch::Head { status: 200, location: None };
                let _ = on_head(&head);
                let _ = on_body(b"<rss><channel></channel></rss>");
                return Ok((head, true));
            }
            let head = crate::aux_fetch::Head { status: 200, location: None };
            let _ = on_head(&head);
            let html = r#"<ul><li class="b_algo"><h2><a href="https://example.org/bing-hit">Bing Hit</a></h2><p>Deadline ok</p></li></ul>"#;
            let _ = on_body(html.as_bytes());
            Ok((head, true))
        };
        let net = Network {
            resolver: &m4_public_dns,
            transfer,
        };
        let ok = web_search_with_budget(
            "bing deadline",
            search_cfg,
            &context,
            &net,
            Duration::from_millis(2000),
        )
        .unwrap();
        assert_eq!(ok["provider"], "bing");
        assert_eq!(ok["fallbackFrom"], "primary");
        assert_eq!(ok["results"][0]["url"], "https://example.org/bing-hit");
        let obs = observed.borrow();
        assert_eq!(obs.len(), 4, "expected tavily + rss + rss-redirect + html: {obs:?}");
        assert!(obs[1].1 < Duration::from_millis(1900), "bing rss did not receive reduced budget: {:?}", obs[1]);
        assert!(obs[2].1 < obs[1].1, "bing rss redirect did not shrink budget: {:?}", obs.as_slice());
        assert!(obs[3].1 < obs[2].1, "bing html did not shrink budget: {:?}", obs.as_slice());

        // 2) Exhausted budget during Bing RSS stops before Bing HTML.
        let bing_only = load_search_config(&json!({"webSearch": {"provider": "bing"}}));
        let rss_only_calls = std::cell::RefCell::new(Vec::new());
        let exhaust_rss: &TransferFn<'_> = &|req, on_head, on_body| {
            rss_only_calls.borrow_mut().push(req.url.to_string());
            std::thread::sleep(Duration::from_millis(140));
            let head = crate::aux_fetch::Head { status: 200, location: None };
            let _ = on_head(&head);
            let _ = on_body(b"<rss><channel></channel></rss>");
            Ok((head, true))
        };
        let net_exhaust = Network {
            resolver: &m4_public_dns,
            transfer: exhaust_rss,
        };
        let err = web_search_with_budget(
            "bing exhaust before html",
            bing_only.clone(),
            &context,
            &net_exhaust,
            Duration::from_millis(80),
        )
        .unwrap_err();
        assert_eq!(err, "Bing 搜索失败");
        assert_eq!(
            rss_only_calls.borrow().len(),
            1,
            "bing html must not run once rss exhausts budget: {:?}",
            rss_only_calls.borrow()
        );

        // 3) Exhausted budget during Bing RSS hop 0 stops before redirect hop 1 and HTML.
        let hop0_only_calls = std::cell::RefCell::new(Vec::new());
        let exhaust_redirect: &TransferFn<'_> = &|req, on_head, _on_body| {
            hop0_only_calls.borrow_mut().push(req.url.to_string());
            std::thread::sleep(Duration::from_millis(140));
            let head = crate::aux_fetch::Head {
                status: 302,
                location: Some("https://cn.bing.com/search?q=should+not+follow".to_string()),
            };
            let _ = on_head(&head);
            Ok((head, false))
        };
        let net_redir_exhaust = Network {
            resolver: &m4_public_dns,
            transfer: exhaust_redirect,
        };
        let err_redir = web_search_with_budget(
            "bing exhaust before redirect",
            bing_only.clone(),
            &context,
            &net_redir_exhaust,
            Duration::from_millis(80),
        )
        .unwrap_err();
        assert_eq!(err_redir, "Bing 搜索失败");
        assert_eq!(
            hop0_only_calls.borrow().len(),
            1,
            "redirect hop and html must not run once hop 0 exhausts budget: {:?}",
            hop0_only_calls.borrow()
        );

        // 4) Zero/already-exhausted budget makes zero transfer calls.
        let zero_calls = std::cell::Cell::new(0usize);
        let never_transfer: &TransferFn<'_> = &|_, _, _| {
            zero_calls.set(zero_calls.get() + 1);
            unreachable!("transfer must not run when budget is already exhausted")
        };
        let net_never = Network {
            resolver: &m4_public_dns,
            transfer: never_transfer,
        };
        assert_eq!(
            web_search_with_budget("bing zero", bing_only.clone(), &context, &net_never, Duration::ZERO)
                .unwrap_err(),
            "搜索请求超时"
        );
        assert!(
            bing_search(
                "bing zero direct",
                &bing_only,
                &crate::guarded_fetch::FnResolver(|host: &str, _| m4_public_dns(host)),
                never_transfer,
                Instant::now(),
                &aux_fetch::SystemClock
            )
            .is_err()
        );
        assert_eq!(zero_calls.get(), 0);
    }

    struct DeterministicClock {
        anchor: Instant,
        elapsed: std::cell::Cell<Duration>,
    }

    impl DeterministicClock {
        fn new() -> Self {
            Self {
                anchor: Instant::now(),
                elapsed: std::cell::Cell::new(Duration::ZERO),
            }
        }

        fn advance(&self, delta: Duration) {
            self.elapsed.set(self.elapsed.get() + delta);
        }
    }

    impl aux_fetch::Clock for DeterministicClock {
        fn now(&self) -> Instant {
            self.anchor + self.elapsed.get()
        }
    }

    #[test]
    fn managed_search_transfer_rechecks_budget_after_policy_read() {
        let clock = DeterministicClock::new();
        let url = Url::parse("https://fixture.invalid/search").unwrap();
        let request = aux_fetch::Transfer {
            url: &url,
            pin: "127.0.0.1".parse().unwrap(),
            headers: vec![],
            body: None,
            budget: Duration::from_millis(800),
            connect_timeout: Some(Duration::from_millis(700)),
            max_filesize: None,
        };
        let deadline = clock.now() + Duration::from_millis(1000);
        let allowed = authorized_transfer(&request, &clock, deadline, || {
            clock.advance(Duration::from_millis(600));
            true
        })
        .unwrap();
        assert_eq!(allowed.budget, Duration::from_millis(200));
        assert_eq!(allowed.connect_timeout, Some(Duration::from_millis(200)));
        let expired = authorized_transfer(&request, &clock, deadline, || {
            clock.advance(Duration::from_millis(400));
            true
        });
        assert_eq!(expired.err(), Some(TransferRefusal::Expired));
        assert_eq!(
            authorized_transfer(&request, &clock, deadline, || false).err(),
            Some(TransferRefusal::Revoked)
        );
    }

    #[test]
    fn m4_deterministic_clock_propagates_single_deadline_through_setup_dns_rotation_and_bing() {
        let (_root, context) = m4_fixture("deterministic-deadline");
        crate::settings::apply(
            &context,
            crate::settings::WEB_SEARCH_API_KEYS_TAVILY.key,
            &json!(["tvly-det-key-1111", "tvly-det-key-2222"]),
            "administrator",
            "console",
        )
        .unwrap();
        crate::settings::apply(
            &context,
            crate::settings::WEB_SEARCH_API_KEYS_DEEPSEEK.key,
            &json!(["sk-det-ds-1111"]),
            "administrator",
            "console",
        )
        .unwrap();
        crate::settings::apply(
            &context,
            crate::settings::WEB_SEARCH_PROVIDER_ORDER.key,
            &json!(["tavily", "deepseek", "bing"]),
            "administrator",
            "console",
        )
        .unwrap();
        let cfg = context.load_config().unwrap();
        let search_cfg = load_search_config(&cfg);

        // 1) DNS + key rotation + provider fallthrough + Bing RSS -> redirect -> HTML all share
        //    the single original call_deadline computed at web_search entry.
        let clock = DeterministicClock::new();
        let resolver = |host: &str| {
            match host {
                "api.tavily.com" => {
                    clock.advance(Duration::from_millis(400));
                    Ok(vec!["93.184.216.40".parse().unwrap()])
                }
                "api.deepseek.com" => {
                    clock.advance(Duration::from_millis(250));
                    Ok(vec!["93.184.216.34".parse().unwrap()])
                }
                "cn.bing.com" => {
                    clock.advance(Duration::from_millis(100));
                    Ok(vec!["93.184.216.50".parse().unwrap()])
                }
                _ => Err("ENOTFOUND".to_string()),
            }
        };
        let observed = std::cell::RefCell::new(Vec::new());
        let transfer: &TransferFn<'_> = &|req, on_head, on_body| {
            let url = req.url.to_string();
            observed.borrow_mut().push((url.clone(), req.budget));
            if url.contains("tavily") {
                clock.advance(Duration::from_millis(300));
                let head = crate::aux_fetch::Head { status: 429, location: None };
                let _ = on_head(&head);
                let _ = on_body(br#"{"detail":"rate limit"}"#);
                return Ok((head, true));
            }
            if url.contains("deepseek") {
                clock.advance(Duration::from_millis(200));
                let head = crate::aux_fetch::Head { status: 503, location: None };
                let _ = on_head(&head);
                let _ = on_body(br#"{"error":{"message":"unavailable"}}"#);
                return Ok((head, true));
            }
            if url.contains("format=rss") {
                clock.advance(Duration::from_millis(150));
                let head = crate::aux_fetch::Head {
                    status: 302,
                    location: Some("https://cn.bing.com/search?q=bing+det+hop".to_string()),
                };
                if let crate::aux_fetch::Flow::Abort(msg) = on_head(&head) {
                    return Err(crate::aux_fetch::TransferError::Other(msg));
                }
                return Ok((head, false));
            }
            if url.contains("bing+det+hop") {
                clock.advance(Duration::from_millis(100));
                let head = crate::aux_fetch::Head { status: 200, location: None };
                let _ = on_head(&head);
                let _ = on_body(b"<rss><channel></channel></rss>");
                return Ok((head, true));
            }
            let head = crate::aux_fetch::Head { status: 200, location: None };
            let _ = on_head(&head);
            let html = r#"<ul><li class="b_algo"><h2><a href="https://example.org/det-hit">Det Hit</a></h2><p>Exact</p></li></ul>"#;
            let _ = on_body(html.as_bytes());
            Ok((head, true))
        };
        let net = Network {
            resolver: &resolver,
            transfer,
        };
        // Call budget = 3000ms:
        // - Tavily DNS: -400ms -> Key 1 gets 2600ms, uses 300ms (2300ms left)
        // - Tavily Key 2: gets 2300ms (NOT 2600ms or 3000ms), uses 300ms (2000ms left)
        // - DeepSeek DNS: -250ms -> Key 1 gets 1750ms, uses 200ms (1550ms left)
        // - Bing RSS hop 0 DNS: -100ms -> gets 1450ms, uses 150ms (1300ms left)
        // - Bing RSS hop 1 DNS: -100ms -> gets 1200ms, uses 100ms (1100ms left)
        // - Bing HTML DNS: -100ms -> gets 1000ms
        let res = web_search_with_budget_and_clock(
            "deterministic chain",
            search_cfg.clone(),
            &context,
            &net,
            Duration::from_millis(3000),
            &clock,
        )
        .unwrap();
        assert_eq!(res["provider"], "bing");
        assert_eq!(res["results"][0]["url"], "https://example.org/det-hit");
        assert_eq!(
            observed.borrow().as_slice(),
            [
                ("https://api.tavily.com/search".to_string(), Duration::from_millis(2600)),
                ("https://api.tavily.com/search".to_string(), Duration::from_millis(2300)),
                ("https://api.deepseek.com/anthropic/v1/messages".to_string(), Duration::from_millis(1750)),
                ("https://cn.bing.com/search?q=deterministic+chain&format=rss&count=8&setlang=zh-hans&cc=CN".to_string(), Duration::from_millis(1450)),
                ("https://cn.bing.com/search?q=bing+det+hop".to_string(), Duration::from_millis(1200)),
                ("https://cn.bing.com/search?q=deterministic+chain&count=8&setlang=zh-hans&cc=CN".to_string(), Duration::from_millis(1000)),
            ]
        );

        // 2) Synchronous DNS exhausting the budget prevents starting ANY transfer.
        let (_root2, context2) = m4_fixture("deterministic-dns-exhaust");
        crate::settings::apply(
            &context2,
            crate::settings::WEB_SEARCH_API_KEYS_TAVILY.key,
            &json!(["tvly-dns-exhaust-1111"]),
            "administrator",
            "console",
        )
        .unwrap();
        crate::settings::apply(
            &context2,
            crate::settings::WEB_SEARCH_PROVIDER_ORDER.key,
            &json!(["tavily", "bing"]),
            "administrator",
            "console",
        )
        .unwrap();
        let cfg2 = load_search_config(&context2.load_config().unwrap());
        let clock2 = DeterministicClock::new();
        let exhaust_dns = |host: &str| {
            clock2.advance(Duration::from_millis(900));
            m4_public_dns(host)
        };
        let never_transfer: &TransferFn<'_> = &|_, _, _| {
            panic!("transfer must not start once DNS exhausts the call deadline");
        };
        let net2 = Network {
            resolver: &exhaust_dns,
            transfer: never_transfer,
        };
        let err = web_search_with_budget_and_clock(
            "dns exhaust",
            cfg2,
            &context2,
            &net2,
            Duration::from_millis(800),
            &clock2,
        )
        .unwrap_err();
        assert_eq!(err, "主搜索不可用：主搜索暂时不可用");

        // 3) Credential setup exhausting or consuming budget bounds DNS and transfer.
        let (_root3, context3) = m4_fixture("deterministic-setup-budget");
        let ds_cfg = load_search_config(&json!({"webSearch": {"provider": "deepseek", "apiKeyEnv": "HER_TEST_DS"}}));
        let clock3 = DeterministicClock::new();
        let seen_ds = std::cell::RefCell::new(Vec::new());
        let ds_transfer: &TransferFn<'_> = &|req, on_head, on_body| {
            seen_ds.borrow_mut().push(req.budget);
            let head = crate::aux_fetch::Head { status: 200, location: None };
            let _ = on_head(&head);
            let body = json!({
                "content": [{
                    "type": "web_search_tool_result",
                    "content": [{"type": "web_search_result", "title": "Setup", "url": "https://ds.example.org/s"}]
                }]
            })
            .to_string();
            let _ = on_body(body.as_bytes());
            Ok((head, true))
        };
        let ds_resolver = crate::guarded_fetch::FnResolver(|host: &str, _| {
            clock3.advance(Duration::from_millis(200));
            m4_public_dns(host)
        });
        let deadline3 = clock3.now() + Duration::from_millis(1000);
        let ok = deepseek_search_with_env(
            "setup partial",
            &ds_cfg,
            &context3,
            &SearchSecretsSnapshot::absent(),
            &ds_resolver,
            ds_transfer,
            deadline3,
            &clock3,
            |_| {
                clock3.advance(Duration::from_millis(350));
                Some("sk-env-setup-1111".to_string())
            },
        )
        .unwrap();
        assert_eq!(ok.len(), 1);
        assert_eq!(seen_ds.borrow().as_slice(), [Duration::from_millis(450)]);

        // If credential setup consumes the entire deadline, neither DNS nor transfer runs.
        let clock4 = DeterministicClock::new();
        let deadline4 = clock4.now() + Duration::from_millis(500);
        let never_dns = crate::guarded_fetch::FnResolver(|_host: &str, _| -> Result<Vec<IpAddr>, String> {
            panic!("DNS must not run once setup expires the deadline");
        });
        let setup_timeout = deepseek_search_with_env(
            "setup expired",
            &ds_cfg,
            &context3,
            &SearchSecretsSnapshot::absent(),
            &never_dns,
            never_transfer,
            deadline4,
            &clock4,
            |_| {
                clock4.advance(Duration::from_millis(500));
                Some("sk-env-setup-2222".to_string())
            },
        )
        .unwrap_err();
        assert_eq!(setup_timeout.message, "搜索请求超时");

        // 4) Bing redirect hop DNS exhausting remaining budget avoids starting redirect or HTML transfers.
        let bing_cfg = load_search_config(&json!({"webSearch": {"provider": "bing"}}));
        let clock5 = DeterministicClock::new();
        let dns_calls = std::cell::Cell::new(0usize);
        let bing_dns = |host: &str| {
            let n = dns_calls.get();
            dns_calls.set(n + 1);
            if n == 0 {
                clock5.advance(Duration::from_millis(100));
            } else {
                clock5.advance(Duration::from_millis(500));
            }
            m4_public_dns(host)
        };
        let bing_transfers = std::cell::RefCell::new(Vec::new());
        let bing_xfer: &TransferFn<'_> = &|req, on_head, _on_body| {
            bing_transfers.borrow_mut().push(req.url.to_string());
            clock5.advance(Duration::from_millis(150));
            let head = crate::aux_fetch::Head {
                status: 302,
                location: Some("https://cn.bing.com/search?q=should+not+transfer".to_string()),
            };
            let _ = on_head(&head);
            Ok((head, false))
        };
        let net5 = Network {
            resolver: &bing_dns,
            transfer: bing_xfer,
        };
        let bing_err = web_search_with_budget_and_clock(
            "bing redir dns exhaust",
            bing_cfg,
            &context3,
            &net5,
            Duration::from_millis(500),
            &clock5,
        )
        .unwrap_err();
        assert_eq!(bing_err, "Bing 搜索失败");
        assert_eq!(bing_transfers.borrow().len(), 1);
    }

    #[test]
    fn m4_call_deadline_starts_before_revision_reads_and_bounds_dns_for_all_providers_and_redirects() {
        let (_root, context) = m4_fixture("deadline-before-rev-and-dns");
        crate::settings::apply(
            &context,
            crate::settings::WEB_SEARCH_API_KEYS_TAVILY.key,
            &json!(["tvly-rev-dns-1111"]),
            "administrator",
            "console",
        )
        .unwrap();
        crate::settings::apply(
            &context,
            crate::settings::WEB_SEARCH_API_KEYS_DEEPSEEK.key,
            &json!(["sk-rev-dns-1111"]),
            "administrator",
            "console",
        )
        .unwrap();
        crate::settings::apply(
            &context,
            crate::settings::WEB_SEARCH_PROVIDER_ORDER.key,
            &json!(["tavily", "deepseek", "bing"]),
            "administrator",
            "console",
        )
        .unwrap();
        let search_cfg = load_search_config(&context.load_config().unwrap());

        // 1) Revision/cache setup consuming 250ms of a 2000ms budget shrinks DNS wait AND transfer
        //    budget across Tavily -> DeepSeek -> Bing RSS -> Bing RSS redirect -> Bing HTML -> Bing HTML redirect.
        let clock = DeterministicClock::new();
        let dns_waits = std::cell::RefCell::new(Vec::new());
        let xfer_budgets = std::cell::RefCell::new(Vec::new());
        let resolver = crate::aux_fetch::FnBoundedResolver(|host: &str, _port: u16, max_wait: Duration| {
            dns_waits.borrow_mut().push((host.to_string(), max_wait));
            clock.advance(Duration::from_millis(100));
            m4_public_dns(host)
        });
        let transfer: &TransferFn<'_> = &|req, on_head, on_body| {
            let url = req.url.to_string();
            xfer_budgets.borrow_mut().push((url.clone(), req.budget));
            clock.advance(Duration::from_millis(150));
            if url.contains("tavily") {
                let head = crate::aux_fetch::Head { status: 429, location: None };
                let _ = on_head(&head);
                let _ = on_body(br#"{"detail":"rate limited"}"#);
                return Ok((head, true));
            }
            if url.contains("deepseek") {
                let head = crate::aux_fetch::Head { status: 503, location: None };
                let _ = on_head(&head);
                let _ = on_body(br#"{"error":{"message":"unavailable"}}"#);
                return Ok((head, true));
            }
            if url.contains("format=rss") {
                let head = crate::aux_fetch::Head {
                    status: 302,
                    location: Some("https://cn.bing.com/search?q=rss+hop+1".to_string()),
                };
                let _ = on_head(&head);
                return Ok((head, false));
            }
            if url.contains("rss+hop+1") {
                let head = crate::aux_fetch::Head { status: 200, location: None };
                let _ = on_head(&head);
                let _ = on_body(b"<rss><channel></channel></rss>");
                return Ok((head, true));
            }
            if url.contains("html+hop+1") {
                let head = crate::aux_fetch::Head { status: 200, location: None };
                let _ = on_head(&head);
                let html = r#"<ul><li class="b_algo"><h2><a href="https://example.org/final-hit">Final Hit</a></h2><p>Done</p></li></ul>"#;
                let _ = on_body(html.as_bytes());
                return Ok((head, true));
            }
            let head = crate::aux_fetch::Head {
                status: 302,
                location: Some("https://cn.bing.com/search?q=html+hop+1".to_string()),
            };
            let _ = on_head(&head);
            Ok((head, false))
        };
        let deadline = clock.now() + Duration::from_millis(2000);
        let res = web_search_with_deadline_inner(
            "bounded dns chain",
            search_cfg.clone(),
            &context,
            &resolver,
            transfer,
            deadline,
            &clock,
            |ctx, dl, clk| {
                clock.advance(Duration::from_millis(250));
                read_search_secrets_snapshot(ctx, dl, clk)
            },
        )
        .unwrap();
        assert_eq!(res["provider"], "bing");
        assert_eq!(res["results"][0]["url"], "https://example.org/final-hit");
        // Budget timeline:
        // start 2000 -> rev -250 = 1750
        // Tavily DNS: 1750 (-100) -> Tavily xfer: 1650 (-150) = 1500
        // DeepSeek DNS: 1500 (-100) -> DeepSeek xfer: 1400 (-150) = 1250
        // Bing RSS hop 0 DNS: 1250 (-100) -> xfer: 1150 (-150) = 1000
        // Bing RSS hop 1 DNS: 1000 (-100) -> xfer: 900 (-150) = 750
        // Bing HTML hop 0 DNS: 750 (-100) -> xfer: 650 (-150) = 500
        // Bing HTML hop 1 DNS: 500 (-100) -> xfer: 400
        assert_eq!(
            dns_waits.borrow().as_slice(),
            [
                ("api.tavily.com".to_string(), Duration::from_millis(1750)),
                ("api.deepseek.com".to_string(), Duration::from_millis(1500)),
                ("cn.bing.com".to_string(), Duration::from_millis(1250)),
                ("cn.bing.com".to_string(), Duration::from_millis(1000)),
                ("cn.bing.com".to_string(), Duration::from_millis(750)),
                ("cn.bing.com".to_string(), Duration::from_millis(500)),
            ]
        );
        assert_eq!(
            xfer_budgets.borrow().iter().map(|(_, b)| *b).collect::<Vec<_>>(),
            [
                Duration::from_millis(1650),
                Duration::from_millis(1400),
                Duration::from_millis(1150),
                Duration::from_millis(900),
                Duration::from_millis(650),
                Duration::from_millis(400),
            ]
        );

        // 2) If config revision reading itself exhausts the call deadline, neither DNS nor transfer runs.
        let clock_rev = DeterministicClock::new();
        let never_dns = crate::aux_fetch::FnBoundedResolver(
            |_: &str, _: u16, _: Duration| -> Result<Vec<IpAddr>, String> {
                panic!("DNS must not run once revision read expires call deadline")
            },
        );
        let never_transfer: &TransferFn<'_> = &|_, _, _| {
            panic!("transfer must not run once revision read expires call deadline")
        };
        let rev_deadline = clock_rev.now() + Duration::from_millis(300);
        let rev_err = web_search_with_deadline_inner(
            "rev exhaust",
            search_cfg.clone(),
            &context,
            &never_dns,
            never_transfer,
            rev_deadline,
            &clock_rev,
            |ctx, dl, clk| {
                clock_rev.advance(Duration::from_millis(300));
                read_search_secrets_snapshot(ctx, dl, clk)
            },
        )
        .unwrap_err();
        assert_eq!(rev_err.message, "搜索请求超时");

        // 3) Late resolver on DeepSeek (returns Ok(ip) after advancing clock past deadline) never starts transfer.
        let ds_only = load_search_config(&json!({"webSearch": {"provider": "deepseek"}}));
        let clock_ds = DeterministicClock::new();
        let ds_late_dns = crate::aux_fetch::FnBoundedResolver(|host: &str, _, max_wait: Duration| {
            assert_eq!(max_wait, Duration::from_millis(400));
            clock_ds.advance(Duration::from_millis(400));
            m4_public_dns(host)
        });
        let ds_err = web_search_with_deadline_inner(
            "ds late resolver",
            ds_only,
            &context,
            &ds_late_dns,
            never_transfer,
            clock_ds.now() + Duration::from_millis(400),
            &clock_ds,
            read_search_secrets_snapshot,
        )
        .unwrap_err();
        assert_eq!(ds_err.message, "主搜索暂时不可用");

        // 4) Late resolver on Bing HTML redirect hop 1 never starts redirect transfer.
        let bing_only = load_search_config(&json!({"webSearch": {"provider": "bing"}}));
        let clock_bing = DeterministicClock::new();
        let bing_dns_step = std::cell::Cell::new(0usize);
        let bing_late_redir_dns =
            crate::aux_fetch::FnBoundedResolver(|host: &str, _, max_wait: Duration| {
                let step = bing_dns_step.get();
                bing_dns_step.set(step + 1);
                match step {
                    0 => {
                        assert_eq!(max_wait, Duration::from_millis(900));
                        clock_bing.advance(Duration::from_millis(100));
                    }
                    1 => {
                        assert_eq!(max_wait, Duration::from_millis(650));
                        clock_bing.advance(Duration::from_millis(100));
                    }
                    2 => {
                        assert_eq!(max_wait, Duration::from_millis(400));
                        clock_bing.advance(Duration::from_millis(400));
                    }
                    _ => panic!("unexpected extra DNS hop {step}"),
                }
                m4_public_dns(host)
            });
        let bing_seen = std::cell::RefCell::new(Vec::new());
        let bing_redir_xfer: &TransferFn<'_> = &|req, on_head, on_body| {
            let url = req.url.to_string();
            bing_seen.borrow_mut().push(url.clone());
            clock_bing.advance(Duration::from_millis(150));
            if url.contains("format=rss") {
                let head = crate::aux_fetch::Head { status: 200, location: None };
                let _ = on_head(&head);
                let _ = on_body(b"<rss><channel></channel></rss>");
                return Ok((head, true));
            }
            if url.contains("should+not+run") {
                panic!("redirect transfer must not start after late resolver expires deadline");
            }
            let head = crate::aux_fetch::Head {
                status: 302,
                location: Some("https://cn.bing.com/search?q=should+not+run".to_string()),
            };
            let _ = on_head(&head);
            Ok((head, false))
        };
        let bing_err = web_search_with_deadline_inner(
            "bing html late redirect resolver",
            bing_only,
            &context,
            &bing_late_redir_dns,
            bing_redir_xfer,
            clock_bing.now() + Duration::from_millis(900),
            &clock_bing,
            read_search_secrets_snapshot,
        )
        .unwrap_err();
        assert_eq!(bing_err.message, "Bing 搜索失败");
        assert_eq!(bing_seen.borrow().len(), 2, "expected RSS + HTML hop 0 only: {:?}", bing_seen.borrow());
    }

    #[test]
    fn m4_sqlite_contention_shares_single_call_deadline_and_one_snapshot() {
        let (root, context) = m4_fixture("sqlite-contention");
        crate::settings::apply(
            &context,
            crate::settings::WEB_SEARCH_API_KEYS_TAVILY.key,
            &json!(["tvly-contention-key-1111"]),
            "administrator",
            "console",
        )
        .unwrap();
        crate::settings::apply(
            &context,
            crate::settings::WEB_SEARCH_API_KEYS_DEEPSEEK.key,
            &json!(["sk-contention-ds-2222"]),
            "administrator",
            "console",
        )
        .unwrap();
        crate::settings::apply(
            &context,
            crate::settings::WEB_SEARCH_PROVIDER_ORDER.key,
            &json!(["tavily", "deepseek", "bing"]),
            "administrator",
            "console",
        )
        .unwrap();
        let search_cfg = load_search_config(&context.load_config().unwrap());

        // 1) Contention exhausting a short call budget fails closed as timeout well below 5s/15s
        //    and never invokes DNS, HTTP transfer, or Bing fallback.
        let shm = root.0.join("data/settings.db-shm");
        let wal = root.0.join("data/settings.db-wal");
        let _ = std::fs::remove_file(&shm);
        std::fs::write(&wal, vec![0u8; 4096]).unwrap();

        let dns_calls = std::cell::Cell::new(0usize);
        let xfer_calls = std::cell::Cell::new(0usize);
        let never_dns = |_: &str| -> Result<Vec<IpAddr>, String> {
            dns_calls.set(dns_calls.get() + 1);
            panic!("DNS must not run when SQLite contention exhausts search deadline")
        };
        let never_xfer: &TransferFn<'_> = &|_, _, _| {
            xfer_calls.set(xfer_calls.get() + 1);
            panic!("transfer must not run when SQLite contention exhausts search deadline")
        };
        let net_never = Network {
            resolver: &never_dns,
            transfer: never_xfer,
        };
        let started = Instant::now();
        let err = web_search_with_budget(
            "contention expiry",
            search_cfg.clone(),
            &context,
            &net_never,
            Duration::from_millis(120),
        )
        .unwrap_err();
        let elapsed = started.elapsed();
        let _ = std::fs::remove_file(&wal);
        assert_eq!(err, "搜索请求超时");
        assert_eq!(dns_calls.get(), 0);
        assert_eq!(xfer_calls.get(), 0);
        assert!(
            elapsed < Duration::from_millis(800),
            "contended search exceeded bounded deadline: {elapsed:?}"
        );

        // 2) Real SQLITE_BUSY exclusive lock contention that clears before the budget ends:
        //    completes within the remaining budget, masks secrets, and enforces endpoint matching.
        let db_path = root.0.join("data/settings.db");
        let lock_conn = rusqlite::Connection::open(&db_path).unwrap();
        lock_conn
            .execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE; UPDATE settings SET revision = revision WHERE key = 'nonexistent';")
            .unwrap();
        let seen_budgets = std::cell::RefCell::new(Vec::new());
        let ok_xfer: &TransferFn<'_> = &|req, on_head, on_body| {
            seen_budgets.borrow_mut().push(req.budget);
            let head = crate::aux_fetch::Head { status: 200, location: None };
            let _ = on_head(&head);
            let body = json!({
                "results": [{
                    "title": "Contended OK tvly-contention-key-1111",
                    "url": "https://example.org/contended"
                }]
            })
            .to_string();
            let _ = on_body(body.as_bytes());
            Ok((head, true))
        };
        let net_ok = Network {
            resolver: &m4_public_dns,
            transfer: ok_xfer,
        };
        let ok = std::thread::scope(|scope| {
            let releaser = scope.spawn(move || {
                std::thread::sleep(Duration::from_millis(80));
                let _ = lock_conn.execute_batch("ROLLBACK; PRAGMA locking_mode=NORMAL; SELECT count(*) FROM settings;");
                drop(lock_conn);
            });
            let res = web_search_with_budget(
                "contention recovers",
                search_cfg.clone(),
                &context,
                &net_ok,
                Duration::from_millis(1500),
            );
            releaser.join().unwrap();
            res
        })
        .unwrap();
        assert_eq!(ok["results"][0]["title"], "Contended OK [REDACTED]");
        assert_eq!(seen_budgets.borrow().len(), 1);
        assert!(
            seen_budgets.borrow()[0] <= Duration::from_millis(1450),
            "remaining transfer budget did not deduct SQLite lock wait: {:?}",
            seen_budgets.borrow()
        );

        // Endpoint mismatch still fails closed after snapshot migration.
        let mismatch_cfg = load_search_config(&json!({
            "webSearch": {
                "provider": "deepseek",
                "baseURL": "https://mismatch.example.test/v1",
                "apiKey": "sk-literal-must-not-bypass"
            }
        }));
        let mismatch_err = web_search_with_budget(
            "endpoint mismatch",
            mismatch_cfg,
            &context,
            &net_never,
            Duration::from_millis(1000),
        )
        .unwrap_err();
        assert_eq!(mismatch_err, "没有可用的主搜索 API key");

        // 3) Multi-provider fallback (Tavily 429 -> DeepSeek 503 -> Bing 200) reads SQLite once
        //    via a single consistent snapshot, carries the remaining deadline across all hops,
        //    and records cooldown under that snapshot's revision.
        let clock = DeterministicClock::new();
        let snapshot_reads = std::cell::Cell::new(0usize);
        let dns_waits = std::cell::RefCell::new(Vec::new());
        let bounded_dns = crate::aux_fetch::FnBoundedResolver(|host: &str, _port: u16, max_wait: Duration| {
            dns_waits.borrow_mut().push((host.to_string(), max_wait));
            clock.advance(Duration::from_millis(100));
            m4_public_dns(host)
        });
        let multi_xfer: &TransferFn<'_> = &|req, on_head, on_body| {
            let url = req.url.to_string();
            clock.advance(Duration::from_millis(150));
            if url.contains("tavily") {
                let head = crate::aux_fetch::Head { status: 429, location: None };
                let _ = on_head(&head);
                let _ = on_body(br#"{"detail":"rate limited tvly-contention-key-1111"}"#);
                return Ok((head, true));
            }
            if url.contains("deepseek") {
                let head = crate::aux_fetch::Head { status: 503, location: None };
                let _ = on_head(&head);
                let _ = on_body(br#"{"error":{"message":"unavailable sk-contention-ds-2222"}}"#);
                return Ok((head, true));
            }
            let head = crate::aux_fetch::Head { status: 200, location: None };
            let _ = on_head(&head);
            let _ = on_body(
                br#"<rss><channel><item><title>Fallback Bing</title><link>https://example.org/b</link></item></channel></rss>"#,
            );
            Ok((head, true))
        };
        let multi = web_search_with_deadline_inner(
            "single snapshot multi provider",
            search_cfg,
            &context,
            &bounded_dns,
            multi_xfer,
            clock.now() + Duration::from_millis(2000),
            &clock,
            |ctx, dl, clk| {
                snapshot_reads.set(snapshot_reads.get() + 1);
                clock.advance(Duration::from_millis(200));
                read_search_secrets_snapshot(ctx, dl, clk)
            },
        )
        .unwrap();
        assert_eq!(multi["provider"], "bing");
        assert_eq!(snapshot_reads.get(), 1, "expected exactly one SQLite snapshot per search call");
        assert_eq!(
            dns_waits.borrow().as_slice(),
            [
                ("api.tavily.com".to_string(), Duration::from_millis(1800)),
                ("api.deepseek.com".to_string(), Duration::from_millis(1550)),
                ("cn.bing.com".to_string(), Duration::from_millis(1300)),
            ]
        );
        // Tavily 429 cooldown was recorded against the snapshot's revision.
        let net_cooldown = Network {
            resolver: &m4_public_dns,
            transfer: never_xfer,
        };
        let tavily_only = json!({"webSearch": {"provider": "tavily"}});
        assert_eq!(
            web_search("cooldown check", &tavily_only, &context, &net_cooldown).unwrap_err(),
            "主搜索凭据均在冷却中"
        );
    }
}
