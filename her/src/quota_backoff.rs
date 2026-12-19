//! Persisted per-pool `Quota backoff` and daily token-cap gating (#15).
//!
//! State lives in `data/quota-backoff.json` serialized under the leaf file gate
//! `locks/quota-backoff.lock` (never held across `.await`) so `live` and `console` share one
//! authoritative backoff view across restarts without leaking credentials.

use crate::harness::routes::{self, ModelRoute, RouteSpec};
use crate::run_record::{Component, Outcome, Trigger};
use crate::runtime::{RuntimeArea, RuntimeContext};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

pub(crate) const FILE: &str = "quota-backoff.json";
/// Leaf file gate serializing reads and writes of `data/quota-backoff.json`. Never held across
/// `.await`, `recovery_log` writes, or any other store lock.
const GATE: &str = "locks/quota-backoff.lock";
const GATE_WAIT: Duration = Duration::from_secs(2);
const MAX_STATE_BYTES: u64 = 64 * 1024;
const STATE_VERSION: u8 = 1;

/// Tracks the last surfaced persistence error per runtime root so 500 ms ticks do not spam
/// `run-record.jsonl`. Lock order: leaf mutex, never acquired while `locks/quota-backoff.lock` is
/// held and always dropped before `recovery_log::record`.
static LAST_STATE_ERROR: OnceLock<Mutex<HashMap<PathBuf, String>>> = OnceLock::new();

#[cfg(test)]
pub(crate) fn retains_runtime_for_test(context: &crate::runtime::RuntimeContext) -> bool {
    LAST_STATE_ERROR
        .get()
        .is_some_and(|map| map.lock().unwrap().contains_key(context.runtime_root()))
}

fn note_state_error(context: &RuntimeContext, err: &str) {
    let root = context.runtime_root().to_path_buf();
    let should_record = context.with_cache(&LAST_STATE_ERROR, |local| &local.quota, |map| {
        if map.get(&root).is_some_and(|prev| prev == err) {
            false
        } else {
            map.insert(root, err.to_string());
            true
        }
    }).unwrap_or(false);
    if should_record {
        crate::recovery_log::record(
            context,
            Trigger::Timer,
            Component::ModelChain,
            "quota-backoff-state",
            Outcome::Failed,
            err,
        );
    }
}

fn clear_state_error(context: &RuntimeContext) {
    context.with_cache(
        &LAST_STATE_ERROR,
        |local| &local.quota,
        |map| {
            map.remove(context.runtime_root());
        },
    );
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PoolState {
    until_ms: i64,
    hits: u32,
    reason: String,
    updated_at: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct PersistedState {
    v: u8,
    pools: BTreeMap<String, PoolState>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct QuotaSignal {
    pub reason: &'static str,
    pub retry_after_ms: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BackoffWindow {
    pub pool_key: String,
    pub until_ms: i64,
    pub remaining_ms: i64,
    pub hits: u32,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DailyCapStatus {
    pub exceeded: bool,
    pub tokens_today: u64,
    pub cap: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PoolBackoffView {
    pub pool_key: String,
    pub until_ms: i64,
    pub remaining_secs: u64,
    pub hits: u32,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct QuotaBackoffStatus {
    pub active: bool,
    pub daily_cap_exceeded: bool,
    pub until_ms: Option<i64>,
    pub remaining_secs: u64,
    pub pools: Vec<PoolBackoffView>,
    pub daily_tokens_today: u64,
    pub daily_tokens_cap: u64,
    pub sleep_multiplier: f64,
    pub error: Option<String>,
}

fn canonical_pool_endpoint(endpoint: &str) -> String {
    let trimmed = crate::runtime::canonical_model_endpoint(endpoint.trim());
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(parsed) = url::Url::parse(&trimmed) {
        let path = parsed.path().trim_end_matches('/');
        let host = parsed.host_str().unwrap_or("");
        let mut out = format!("{}://{host}", parsed.scheme().to_ascii_lowercase());
        if let Some(port) = parsed.port() {
            out.push_str(&format!(":{port}"));
        }
        if !path.is_empty() && path != "/" {
            out.push_str(path);
        }
        out
    } else {
        trimmed.to_ascii_lowercase()
    }
}

pub(crate) fn resolve_pool_key(endpoint: &str, model_or_provider: &str) -> String {
    let ep = canonical_pool_endpoint(endpoint);
    let raw = model_or_provider.trim();
    let token = match raw.split_once('/') {
        Some((prefix, _)) if !prefix.trim().is_empty() => prefix.trim(),
        _ => raw,
    }
    .to_ascii_lowercase();
    if ep.is_empty() {
        token
    } else if token.is_empty() {
        ep
    } else {
        format!("{ep}#{token}")
    }
}

pub(crate) fn route_pool_key(endpoint: &str, spec: &RouteSpec) -> String {
    let token = spec
        .pool
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(spec.model.as_str());
    resolve_pool_key(endpoint, token)
}

fn read_state(context: &RuntimeContext) -> Result<Option<PersistedState>, String> {
    let len = context
        .optional_file_len(RuntimeArea::Data, FILE)
        .map_err(|err| format!("quota backoff state is unreadable: {err}"))?;
    if len > MAX_STATE_BYTES {
        return Err(format!(
            "quota backoff state exceeds {MAX_STATE_BYTES} bytes"
        ));
    }
    let Some(text) = context
        .read_optional_text(RuntimeArea::Data, FILE)
        .map_err(|err| format!("quota backoff state is unreadable: {err}"))?
    else {
        return Ok(None);
    };
    if text.len() as u64 > MAX_STATE_BYTES {
        return Err(format!(
            "quota backoff state exceeds {MAX_STATE_BYTES} bytes"
        ));
    }
    let state = serde_json::from_str::<PersistedState>(&text)
        .map_err(|_| "quota backoff state is malformed".to_string())?;
    if state.v != STATE_VERSION {
        return Err(format!(
            "quota backoff state has unsupported version {}",
            state.v
        ));
    }
    Ok(Some(state))
}

fn gate(context: &RuntimeContext) -> Result<std::fs::File, String> {
    let deadline = Instant::now() + GATE_WAIT;
    loop {
        match context.open_locked_file(RuntimeArea::Data, GATE) {
            Ok(file) => return Ok(file),
            Err(error)
                if error == "runtime file is already locked" && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(error) => return Err(error),
        }
    }
}

fn with_state_inner<T>(
    context: &RuntimeContext,
    change: impl FnOnce(&mut PersistedState) -> T,
) -> Result<T, String> {
    let _gate = gate(context)?;
    let before = read_state(context)?;
    let mut state = before.clone().unwrap_or_else(|| PersistedState {
        v: STATE_VERSION,
        pools: BTreeMap::new(),
    });
    let out = change(&mut state);
    let changed = match &before {
        Some(existing) => *existing != state,
        None => !state.pools.is_empty(),
    };
    if changed {
        let mut bytes = serde_json::to_vec(&state)
            .map_err(|_| "quota backoff state could not be serialized".to_string())?;
        bytes.push(b'\n');
        if bytes.len() as u64 > MAX_STATE_BYTES {
            return Err(format!(
                "quota backoff state exceeds {MAX_STATE_BYTES} bytes"
            ));
        }
        context.write_atomic(RuntimeArea::Data, FILE, &bytes)?;
    }
    Ok(out)
}

fn with_state<T>(
    context: &RuntimeContext,
    change: impl FnOnce(&mut PersistedState) -> T,
) -> Result<T, String> {
    let result = with_state_inner(context, change);
    match &result {
        Ok(_) => clear_state_error(context),
        Err(err) => note_state_error(context, err),
    }
    result
}

fn read_state_locked(context: &RuntimeContext) -> Result<Option<PersistedState>, String> {
    let result = {
        let _gate = gate(context)?;
        read_state(context)
    };
    match &result {
        Ok(_) => clear_state_error(context),
        Err(err) => note_state_error(context, err),
    }
    result
}

pub(crate) fn record_quota_signal(
    context: &RuntimeContext,
    cfg: &Value,
    pool_key: &str,
    signal: QuotaSignal,
    now_ms: i64,
) -> Result<BackoffWindow, String> {
    if pool_key.trim().is_empty() {
        return Err("quota pool key is empty".to_string());
    }
    let base_ms = crate::settings::QUOTA_BACKOFF_BASE_MS
        .integer(cfg)
        .max(1_000);
    let max_ms = crate::settings::QUOTA_BACKOFF_MAX_MS
        .integer(cfg)
        .max(1_000);
    let effective_max_ms = max_ms.max(base_ms);
    let pool = pool_key.to_string();
    with_state(context, |state| {
        let entry = state.pools.entry(pool.clone()).or_default();
        let hits = entry.hits.saturating_add(1).max(1);
        let shift = hits.saturating_sub(1).min(30);
        let factor = 1_i64.checked_shl(shift).unwrap_or(i64::MAX);
        let exp_delay = base_ms
            .saturating_mul(factor)
            .clamp(base_ms, effective_max_ms);
        let retry_after = signal.retry_after_ms.filter(|ms| *ms > 0).unwrap_or(0);
        let delay = exp_delay.max(retry_after).clamp(base_ms, effective_max_ms);
        let candidate_until = now_ms.saturating_add(delay);
        let until_ms = entry.until_ms.max(candidate_until);
        entry.hits = hits;
        entry.until_ms = until_ms;
        entry.reason = signal.reason.to_string();
        entry.updated_at = now_ms;
        BackoffWindow {
            pool_key: pool,
            until_ms,
            remaining_ms: until_ms.saturating_sub(now_ms).max(0),
            hits,
            reason: entry.reason.clone(),
        }
    })
}

/// Checked M2 admission seam distinguishing absence (`Ok(None)`) from persistence errors (`Err`).
#[allow(dead_code)]
pub(crate) fn check_backed_off(
    context: &RuntimeContext,
    _cfg: &Value,
    pool_key: &str,
    now_ms: i64,
) -> Result<Option<BackoffWindow>, String> {
    let Some(state) = read_state_locked(context)? else {
        return Ok(None);
    };
    let Some(entry) = state.pools.get(pool_key) else {
        return Ok(None);
    };
    if entry.until_ms <= now_ms {
        return Ok(None);
    }
    Ok(Some(BackoffWindow {
        pool_key: pool_key.to_string(),
        until_ms: entry.until_ms,
        remaining_ms: entry.until_ms.saturating_sub(now_ms),
        hits: entry.hits,
        reason: entry.reason.clone(),
    }))
}

// Shared M2 admission seam for Wave 2 `harness::decision` (#574).
// Fails closed with a synthetic `state-error` window when persisted state cannot be read.
#[allow(dead_code)]
pub(crate) fn is_backed_off(
    context: &RuntimeContext,
    cfg: &Value,
    pool_key: &str,
    now_ms: i64,
) -> Option<BackoffWindow> {
    match check_backed_off(context, cfg, pool_key, now_ms) {
        Ok(window) => window,
        Err(_) => Some(BackoffWindow {
            pool_key: pool_key.to_string(),
            until_ms: now_ms.saturating_add(1),
            remaining_ms: 1,
            hits: 0,
            reason: "state-error".to_string(),
        }),
    }
}

#[allow(dead_code)]
pub(crate) fn try_record_healthy_completion(
    context: &RuntimeContext,
    pool_key: &str,
) -> Result<(), String> {
    if pool_key.trim().is_empty() {
        return Ok(());
    }
    with_state(context, |state| {
        state.pools.remove(pool_key);
    })
}

pub(crate) fn record_healthy_completion(context: &RuntimeContext, pool_key: &str) {
    let _ = try_record_healthy_completion(context, pool_key);
}

pub(crate) fn is_daily_cap_exceeded(
    context: &RuntimeContext,
    cfg: &Value,
    now_ms: i64,
) -> DailyCapStatus {
    let cap = crate::settings::QUOTA_BACKOFF_DAILY_TOKENS_CAP
        .integer(cfg)
        .max(0) as u64;
    match crate::harness::usage::daily_tokens_for_day_checked(context, cfg, now_ms) {
        Ok(tokens_today) => DailyCapStatus {
            exceeded: cap > 0 && tokens_today >= cap,
            tokens_today,
            cap,
        },
        Err(_) => DailyCapStatus {
            exceeded: cap > 0,
            tokens_today: 0,
            cap,
        },
    }
}

fn conversation_pool_keys(
    context: &RuntimeContext,
    cfg: &Value,
    conversation: &str,
) -> Vec<String> {
    if let Ok(route) = ModelRoute::for_conversation(context, cfg, conversation) {
        return route
            .routes
            .iter()
            .map(|r| route_pool_key(&route.endpoint, &r.spec))
            .collect();
    }
    let Ok(specs) = routes::chain(cfg) else {
        return Vec::new();
    };
    let Ok(snapshot) = crate::settings::resolve_model_endpoint_and_key(context) else {
        return Vec::new();
    };
    let Some(origin) = snapshot.effective_endpoint.as_deref() else {
        return Vec::new();
    };
    let endpoint = crate::runtime::model_openai_endpoint(origin);
    specs
        .iter()
        .map(|spec| route_pool_key(&endpoint, spec))
        .collect()
}

pub(crate) struct ThrottleChecker {
    state: Result<Option<PersistedState>, String>,
    daily_cap_exceeded: bool,
}

impl ThrottleChecker {
    pub(crate) fn load(context: &RuntimeContext, cfg: &Value, now_ms: i64) -> Self {
        Self {
            state: read_state_locked(context),
            daily_cap_exceeded: is_daily_cap_exceeded(context, cfg, now_ms).exceeded,
        }
    }

    #[allow(dead_code)]
    pub(crate) fn try_load(
        context: &RuntimeContext,
        cfg: &Value,
        now_ms: i64,
    ) -> Result<Self, String> {
        let state = read_state_locked(context)?;
        Ok(Self {
            state: Ok(state),
            daily_cap_exceeded: is_daily_cap_exceeded(context, cfg, now_ms).exceeded,
        })
    }

    #[allow(dead_code)]
    pub(crate) fn state_error(&self) -> Option<&str> {
        self.state.as_ref().err().map(String::as_str)
    }

    pub(crate) fn check_throttled(
        &self,
        context: &RuntimeContext,
        cfg: &Value,
        conversation: &str,
        now_ms: i64,
    ) -> Result<bool, String> {
        if crate::config::owner_id(cfg).is_some_and(|id| id.matches_conversation(conversation)) {
            return Ok(false);
        }
        if self.daily_cap_exceeded {
            return Ok(true);
        }
        let Some(state) = (match &self.state {
            Ok(opt) => opt.as_ref(),
            Err(err) => return Err(err.clone()),
        }) else {
            return Ok(false);
        };
        if !state.pools.values().any(|entry| entry.until_ms > now_ms) {
            return Ok(false);
        }
        let pools = conversation_pool_keys(context, cfg, conversation);
        if pools.is_empty() {
            return Ok(false);
        }
        Ok(pools.iter().all(|pk| {
            state
                .pools
                .get(pk)
                .is_some_and(|entry| entry.until_ms > now_ms)
        }))
    }

    pub(crate) fn is_throttled(
        &self,
        context: &RuntimeContext,
        cfg: &Value,
        conversation: &str,
        now_ms: i64,
    ) -> bool {
        // Fail closed for non-owner opportunistic traffic when state cannot be read; owner
        // private chat already short-circuits to `Ok(false)` inside `check_throttled`.
        self.check_throttled(context, cfg, conversation, now_ms)
            .unwrap_or(true)
    }
}

#[allow(dead_code)]
pub(crate) fn check_conversation_throttled(
    context: &RuntimeContext,
    cfg: &Value,
    conversation: &str,
    now_ms: i64,
) -> Result<bool, String> {
    ThrottleChecker::load(context, cfg, now_ms).check_throttled(context, cfg, conversation, now_ms)
}

pub(crate) fn is_conversation_throttled(
    context: &RuntimeContext,
    cfg: &Value,
    conversation: &str,
    now_ms: i64,
) -> bool {
    ThrottleChecker::load(context, cfg, now_ms).is_throttled(context, cfg, conversation, now_ms)
}

pub(crate) fn status_snapshot(
    context: &RuntimeContext,
    cfg: &Value,
    now_ms: i64,
) -> QuotaBackoffStatus {
    let state_res = read_state_locked(context);
    let cap_status = is_daily_cap_exceeded(context, cfg, now_ms);
    let sleep_multiplier = crate::settings::QUOTA_BACKOFF_SLEEP_MULTIPLIER.probability(cfg);
    let (pools, error) = match state_res {
        Ok(Some(state)) => {
            let pools = state
                .pools
                .into_iter()
                .filter(|(_, entry)| entry.until_ms > now_ms)
                .map(|(pool_key, entry)| {
                    let rem_ms = entry.until_ms.saturating_sub(now_ms).max(0) as u64;
                    PoolBackoffView {
                        pool_key,
                        until_ms: entry.until_ms,
                        remaining_secs: rem_ms.div_ceil(1_000),
                        hits: entry.hits,
                        reason: entry.reason,
                    }
                })
                .collect();
            (pools, None)
        }
        Ok(None) => (Vec::new(), None),
        Err(err) => (Vec::new(), Some(err)),
    };
    let until_ms = pools.iter().map(|p| p.until_ms).max();
    let remaining_secs = pools.iter().map(|p| p.remaining_secs).max().unwrap_or(0);
    let active = !pools.is_empty() || cap_status.exceeded;
    QuotaBackoffStatus {
        active,
        daily_cap_exceeded: cap_status.exceeded,
        until_ms,
        remaining_secs,
        pools,
        daily_tokens_today: cap_status.tokens_today,
        daily_tokens_cap: cap_status.cap,
        sleep_multiplier,
        error,
    }
}

pub(crate) fn status_json(context: &RuntimeContext, cfg: &Value, now_ms: i64) -> Value {
    let status = status_snapshot(context, cfg, now_ms);
    let mut out = json!({
        "active": status.active,
        "dailyCapExceeded": status.daily_cap_exceeded,
        "untilMs": status.until_ms,
        "remainingSecs": status.remaining_secs,
        "pools": status.pools,
        "dailyTokensToday": status.daily_tokens_today,
        "dailyTokensCap": status.daily_tokens_cap,
        "sleepMultiplier": status.sleep_multiplier,
    });
    if let Some(error) = status.error {
        out["error"] = json!(error);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::usage;
    use serde_json::json;

    struct Fixture {
        root: std::path::PathBuf,
        context: RuntimeContext,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    impl Fixture {
        fn new(name: &str, mut cfg: Value) -> Self {
            let root = crate::install_root::development_root(
                std::env::temp_dir()
                    .join(format!("her-15-{name}-{}", crate::turn_ledger::mint_id(""))),
            );
            for dir in ["config", "data", "resources", "logs"] {
                std::fs::create_dir_all(root.join(dir)).unwrap();
            }
            if cfg.get("consoleToken").is_none() {
                cfg["consoleToken"] = json!("synthetic-console-token-m2");
            }
            std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
            std::fs::write(root.join("data/social-v2.json"), "{}").unwrap();
            std::fs::write(
                root.join("dependencies.json"),
                r#"{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:18080","onebot":"http://127.0.0.1:1"}"#,
            )
            .unwrap();
            std::fs::write(root.join("config/harness-api-key"), "synthetic-test-key-m2").unwrap();
            let context = RuntimeContext::from_root(&root).unwrap();
            Self { root, context }
        }
    }

    #[test]
    fn resolve_pool_key_isolates_distinct_pools_and_shares_matching_provider_or_explicit_pool() {
        let ep_a = resolve_pool_key("https://API.Example.COM/v1/", "openai/gpt-4o");
        let ep_a_reasoning = resolve_pool_key("https://api.example.com/v1", "openai/o3-mini");
        assert_eq!(
            ep_a, ep_a_reasoning,
            "same endpoint + provider prefix share pool_key"
        );
        assert_eq!(ep_a, "https://api.example.com/v1#openai");

        let ep_b = resolve_pool_key("https://api.example.com/v1/", "anthropic/claude-sonnet");
        assert_ne!(
            ep_a, ep_b,
            "different provider prefixes get distinct pool_keys"
        );

        let bare_one = resolve_pool_key("http://127.0.0.1:8317/v1/", "DeepSeek-V4");
        let bare_two = resolve_pool_key("http://127.0.0.1:8317/v1", "deepseek-v4");
        let bare_other = resolve_pool_key("http://127.0.0.1:8317/v1", "qwen-max");
        assert_eq!(bare_one, bare_two);
        assert_ne!(bare_one, bare_other);

        let r1 = RouteSpec {
            protocol: Default::default(),
            search: None,
            id: "r1".into(),
            model: "fast-model".into(),
            effort: None,
            max_input_tokens: None,
            max_output_tokens: 1024,
            retry_429: true,
            pool: Some("shared-upstream".into()),
        };
        let r2 = RouteSpec {
            protocol: Default::default(),
            search: None,
            id: "r2".into(),
            model: "reasoning-model".into(),
            effort: Some("high".into()),
            max_input_tokens: None,
            max_output_tokens: 4096,
            retry_429: true,
            pool: Some("SHARED-UPSTREAM".into()),
        };
        assert_eq!(
            route_pool_key("https://api.example.com/v1/", &r1),
            route_pool_key("https://api.example.com/v1", &r2),
        );
    }

    #[test]
    fn pool_isolation_exponential_backoff_retry_after_extension_and_persistence() {
        let cfg = json!({
            "socialV2": {
                "quotaBackoff": {
                    "baseMs": 10_000,
                    "maxMs": 35_000,
                    "sleepMultiplier": 3.0
                }
            }
        });
        let fixture = Fixture::new("qb-pool-isolation", cfg.clone());
        let pool_a = resolve_pool_key("http://127.0.0.1:18080/v1/", "openai/gpt-4o");
        let pool_b = resolve_pool_key("http://127.0.0.1:18080/v1/", "anthropic/claude-3");

        let t0 = 1_790_000_000_000i64;
        // Hit 1: baseMs (10_000)
        let w1 = record_quota_signal(
            &fixture.context,
            &cfg,
            &pool_a,
            QuotaSignal {
                reason: "429",
                retry_after_ms: None,
            },
            t0,
        )
        .unwrap();
        assert_eq!(w1.hits, 1);
        assert_eq!(w1.until_ms, t0 + 10_000);
        assert!(is_backed_off(&fixture.context, &cfg, &pool_a, t0 + 5_000).is_some());
        assert!(is_backed_off(&fixture.context, &cfg, &pool_b, t0 + 5_000).is_none());

        // Pool B healthy completion must NEVER reset Pool A's streak or cooldown.
        record_healthy_completion(&fixture.context, &pool_b);
        assert!(is_backed_off(&fixture.context, &cfg, &pool_a, t0 + 5_000).is_some());

        // Hit 2: 20_000 ms exponential doubling; simultaneous shorter signal must not shorten it.
        let w2 = record_quota_signal(
            &fixture.context,
            &cfg,
            &pool_a,
            QuotaSignal {
                reason: "429",
                retry_after_ms: None,
            },
            t0 + 1_000,
        )
        .unwrap();
        assert_eq!(w2.hits, 2);
        assert_eq!(w2.until_ms, t0 + 21_000);

        // Longer Retry-After honored up to effectiveMaxMs (35_000), clamped if larger.
        let w3 = record_quota_signal(
            &fixture.context,
            &cfg,
            &pool_a,
            QuotaSignal {
                reason: "retry-after",
                retry_after_ms: Some(90_000),
            },
            t0 + 2_000,
        )
        .unwrap();
        assert_eq!(w3.hits, 3);
        assert_eq!(w3.until_ms, t0 + 37_000);

        // Simultaneous signal with smaller delay must keep existing later until_ms (max).
        let w4 = record_quota_signal(
            &fixture.context,
            &cfg,
            &pool_a,
            QuotaSignal {
                reason: "429",
                retry_after_ms: Some(5_000),
            },
            t0 + 2_000,
        )
        .unwrap();
        assert!(w4.until_ms >= w3.until_ms);

        // Persisted across fresh RuntimeContext instance (process restart).
        let reopened = RuntimeContext::from_root(&fixture.root).unwrap();
        let persisted = is_backed_off(&reopened, &cfg, &pool_a, t0 + 10_000)
            .expect("backoff must persist across restarts");
        assert_eq!(persisted.until_ms, w4.until_ms);

        // Healthy completion on Pool A clears only Pool A and resets its streak.
        record_healthy_completion(&reopened, &pool_a);
        assert!(is_backed_off(&reopened, &cfg, &pool_a, t0 + 10_000).is_none());
        let reset = record_quota_signal(
            &reopened,
            &cfg,
            &pool_a,
            QuotaSignal {
                reason: "429",
                retry_after_ms: None,
            },
            t0 + 11_000,
        )
        .unwrap();
        assert_eq!(reset.hits, 1);
    }

    #[test]
    fn shared_pool_routes_propagate_backoff_and_daily_cap_stays_independent() {
        let cfg = json!({
            "ownerQQ": 999999,
            "time": { "zone": "Asia/Shanghai" },
            "harness": {
                "routes": [
                    { "id": "r1", "model": "openai/gpt-4o-mini" },
                    { "id": "r2", "model": "openai/o3-mini" }
                ]
            },
            "socialV2": {
                "quotaBackoff": {
                    "baseMs": 60_000,
                    "maxMs": 120_000,
                    "dailyTokensCap": 100
                }
            }
        });
        let fixture = Fixture::new("qb-shared-and-cap", cfg.clone());
        let r1 = RouteSpec {
            protocol: Default::default(),
            search: None,
            id: "r1".into(),
            model: "openai/gpt-4o-mini".into(),
            effort: None,
            max_input_tokens: None,
            max_output_tokens: 4096,
            retry_429: true,
            pool: None,
        };
        let r2 = RouteSpec {
            protocol: Default::default(),
            search: None,
            id: "r2".into(),
            model: "openai/o3-mini".into(),
            effort: None,
            max_input_tokens: None,
            max_output_tokens: 4096,
            retry_429: true,
            pool: None,
        };
        let endpoint = "http://127.0.0.1:18080/v1/";
        let k1 = route_pool_key(endpoint, &r1);
        let k2 = route_pool_key(endpoint, &r2);
        assert_eq!(k1, k2);

        let now_ms = "2026-12-06T02:00:00Z"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .as_millisecond();
        // r1 hits 429 -> r2 immediately backed off too, throttling group:100 while owner private stays untouched.
        record_quota_signal(
            &fixture.context,
            &cfg,
            &k1,
            QuotaSignal {
                reason: "429",
                retry_after_ms: None,
            },
            now_ms,
        )
        .unwrap();
        assert!(is_backed_off(&fixture.context, &cfg, &k2, now_ms + 1_000).is_some());
        assert!(is_conversation_throttled(
            &fixture.context,
            &cfg,
            "group:100",
            now_ms + 1_000
        ));
        assert!(!is_conversation_throttled(
            &fixture.context,
            &cfg,
            "private:999999",
            now_ms + 1_000
        ));

        // r2 completes after cooldown -> clears shared pool.
        record_healthy_completion(&fixture.context, &k2);
        assert!(!is_conversation_throttled(
            &fixture.context,
            &cfg,
            "group:100",
            now_ms + 70_000
        ));

        // Exceed dailyTokensCap without touching per-pool 429 streak.
        let rec = usage::row(
            &usage::Place {
                key: "group:100".into(),
                turn: 1,
                step: 0,
                retry: 0,
            },
            "r1",
            "openai/gpt-4o-mini",
            usage::DECISION,
            Some(&genai::chat::Usage {
                prompt_tokens: Some(80),
                completion_tokens: Some(30),
                ..Default::default()
            }),
            now_ms + 71_000,
        );
        crate::ledger::append_record_for_runtime(&fixture.context, &rec).unwrap();

        let cap_status = is_daily_cap_exceeded(&fixture.context, &cfg, now_ms + 72_000);
        assert!(cap_status.exceeded);
        assert_eq!(cap_status.tokens_today, 110);
        assert_eq!(cap_status.cap, 100);
        assert!(is_conversation_throttled(
            &fixture.context,
            &cfg,
            "group:100",
            now_ms + 72_000
        ));
        assert!(!is_conversation_throttled(
            &fixture.context,
            &cfg,
            "private:999999",
            now_ms + 72_000
        ));
        assert!(is_backed_off(&fixture.context, &cfg, &k1, now_ms + 72_000).is_none());

        let json_view = status_json(&fixture.context, &cfg, now_ms + 72_000);
        assert_eq!(json_view["active"], json!(true));
        assert_eq!(json_view["dailyCapExceeded"], json!(true));
        assert_eq!(json_view["dailyTokensToday"], json!(110));
        assert_eq!(json_view["dailyTokensCap"], json!(100));
        assert!(!json_view.to_string().contains("synthetic-test-key-m2"));
    }

    #[test]
    fn unreadable_usage_ledger_fails_closed_under_daily_cap_and_blocks_decision_route() {
        let uncapped_cfg = json!({
            "harness": {
                "routes": [{ "id": "fast", "model": "openai/gpt-4o-mini" }],
                "decision": { "route": "fast" }
            }
        });
        let fixture = Fixture::new("qb-unreadable", uncapped_cfg.clone());
        let now_ms = 1_765_000_000_000i64;
        std::fs::create_dir_all(fixture.root.join("data/token-usage-rust.jsonl")).unwrap();

        let uncapped = is_daily_cap_exceeded(&fixture.context, &uncapped_cfg, now_ms);
        assert!(!uncapped.exceeded);

        let capped_cfg = json!({
            "harness": {
                "routes": [{ "id": "fast", "model": "openai/gpt-4o-mini" }],
                "decision": { "route": "fast" }
            },
            "socialV2": { "quotaBackoff": { "dailyTokensCap": 100 } }
        });
        let capped = is_daily_cap_exceeded(&fixture.context, &capped_cfg, now_ms);
        assert!(capped.exceeded, "unreadable ledger must fail closed when dailyTokensCap > 0");
        assert!(
            crate::harness::decision::is_decision_route_throttled(&fixture.context, &capped_cfg, "fast", now_ms),
            "decision route admission must fail closed when usage ledger is unreadable under cap"
        );
    }

    #[test]
    fn conversation_stays_admissible_while_fallback_route_pool_is_healthy() {
        let cfg = json!({
            "harness": {
                "routes": [
                    { "id": "r1", "model": "openai/gpt-4o-mini" },
                    { "id": "r2", "model": "anthropic/claude-3-5-sonnet" }
                ]
            },
            "socialV2": {
                "quotaBackoff": {
                    "baseMs": 30_000,
                    "maxMs": 120_000
                }
            }
        });
        let fixture = Fixture::new("qb-fallback-chain", cfg.clone());
        let endpoint = "http://127.0.0.1:18080/v1/";
        let k1 = resolve_pool_key(endpoint, "openai/gpt-4o-mini");
        let k2 = resolve_pool_key(endpoint, "anthropic/claude-3-5-sonnet");
        let now_ms = 1_790_000_000_000i64;

        record_quota_signal(
            &fixture.context,
            &cfg,
            &k1,
            QuotaSignal {
                reason: "429",
                retry_after_ms: None,
            },
            now_ms,
        )
        .unwrap();
        // r2 (anthropic) is still healthy -> conversation is NOT throttled.
        assert!(!is_conversation_throttled(
            &fixture.context,
            &cfg,
            "group:200",
            now_ms + 1_000
        ));

        // Now r2 is also backed off -> no non-backed-off route remains -> conversation IS throttled.
        record_quota_signal(
            &fixture.context,
            &cfg,
            &k2,
            QuotaSignal {
                reason: "quota",
                retry_after_ms: None,
            },
            now_ms + 500,
        )
        .unwrap();
        assert!(is_conversation_throttled(
            &fixture.context,
            &cfg,
            "group:200",
            now_ms + 1_000
        ));
    }

    #[test]
    fn absent_state_is_distinct_from_errors_and_creates_no_empty_file() {
        let cfg = json!({
            "ownerQQ": 999999,
            "harness": {
                "routes": [{ "id": "r1", "model": "openai/gpt-4o-mini" }]
            },
            "socialV2": { "quotaBackoff": { "baseMs": 10_000, "maxMs": 60_000 } }
        });
        let fixture = Fixture::new("qb-absent", cfg.clone());
        let state_path = fixture.root.join("data").join(FILE);
        let pool_a = resolve_pool_key("http://127.0.0.1:18080/v1/", "openai/gpt-4o-mini");
        let now_ms = 1_790_000_000_000i64;

        assert_eq!(read_state(&fixture.context), Ok(None));
        assert_eq!(
            check_backed_off(&fixture.context, &cfg, &pool_a, now_ms),
            Ok(None)
        );
        assert_eq!(is_backed_off(&fixture.context, &cfg, &pool_a, now_ms), None);
        assert_eq!(
            check_conversation_throttled(&fixture.context, &cfg, "group:100", now_ms),
            Ok(false)
        );
        assert!(!is_conversation_throttled(
            &fixture.context,
            &cfg,
            "group:100",
            now_ms
        ));

        let absent_status = status_json(&fixture.context, &cfg, now_ms);
        assert!(absent_status.get("error").is_none());
        assert_eq!(absent_status["active"], json!(false));

        try_record_healthy_completion(&fixture.context, &pool_a).unwrap();
        assert!(
            !state_path.exists(),
            "healthy completion on absent state must not create file"
        );
    }

    #[test]
    fn unreadable_malformed_and_unsupported_version_preserve_contents_and_surface_errors() {
        let cfg = json!({
            "ownerQQ": 999999,
            "harness": {
                "routes": [{ "id": "r1", "model": "openai/gpt-4o-mini" }]
            },
            "socialV2": { "quotaBackoff": { "baseMs": 10_000, "maxMs": 60_000 } }
        });
        let fixture = Fixture::new("qb-preserve-corrupt", cfg.clone());
        let state_path = fixture.root.join("data").join(FILE);
        let pool_a = resolve_pool_key("http://127.0.0.1:18080/v1/", "openai/gpt-4o-mini");
        let now_ms = 1_790_000_000_000i64;

        let cases: &[(&str, &[u8])] = &[
            ("truncated-json", br#"{"v":1,"pools":{"broken":"#),
            ("empty-file", b""),
            ("unsupported-version", br#"{"v":2,"pools":{}}"#),
            ("non-utf8", &[0xff, 0xfe, 0xfd]),
        ];

        for (label, bytes) in cases {
            std::fs::write(&state_path, bytes).unwrap();
            let err = record_quota_signal(
                &fixture.context,
                &cfg,
                &pool_a,
                QuotaSignal {
                    reason: "429",
                    retry_after_ms: None,
                },
                now_ms,
            )
            .expect_err(label);
            assert!(!err.is_empty(), "{label}");
            assert_eq!(
                std::fs::read(&state_path).unwrap(),
                *bytes,
                "{label} bytes must be preserved"
            );

            assert!(
                try_record_healthy_completion(&fixture.context, &pool_a).is_err(),
                "{label} healthy completion must fail and preserve"
            );
            assert_eq!(
                std::fs::read(&state_path).unwrap(),
                *bytes,
                "{label} preserved on completion"
            );

            assert!(
                check_backed_off(&fixture.context, &cfg, &pool_a, now_ms).is_err(),
                "{label}"
            );
            let fail_closed = is_backed_off(&fixture.context, &cfg, &pool_a, now_ms)
                .expect("is_backed_off must fail closed on unreadable/malformed state");
            assert_eq!(fail_closed.reason, "state-error", "{label}");

            let checker = ThrottleChecker::load(&fixture.context, &cfg, now_ms);
            assert!(checker.state_error().is_some(), "{label}");
            assert!(
                ThrottleChecker::try_load(&fixture.context, &cfg, now_ms).is_err(),
                "{label}"
            );
            assert!(
                checker
                    .check_throttled(&fixture.context, &cfg, "group:100", now_ms)
                    .is_err(),
                "{label} non-owner admission must surface error"
            );
            assert_eq!(
                checker.check_throttled(&fixture.context, &cfg, "private:999999", now_ms),
                Ok(false),
                "{label} owner private chat stays untouched"
            );
            assert!(
                is_conversation_throttled(&fixture.context, &cfg, "group:100", now_ms),
                "{label} opportunistic traffic fails closed"
            );
            assert!(
                !is_conversation_throttled(&fixture.context, &cfg, "private:999999", now_ms),
                "{label} owner private chat remains unthrottled"
            );

            let st = status_json(&fixture.context, &cfg, now_ms);
            assert!(
                st["error"].as_str().is_some_and(|s| !s.is_empty()),
                "{label} console status must surface error: {st}"
            );
        }

        // Unreadable directory at `data/quota-backoff.json` must fail and remain untouched.
        std::fs::remove_file(&state_path).unwrap();
        std::fs::create_dir_all(&state_path).unwrap();
        assert!(record_quota_signal(
            &fixture.context,
            &cfg,
            &pool_a,
            QuotaSignal {
                reason: "429",
                retry_after_ms: None
            },
            now_ms,
        )
        .is_err());
        assert!(
            state_path.is_dir(),
            "directory at state path must be preserved"
        );
        assert!(check_backed_off(&fixture.context, &cfg, &pool_a, now_ms).is_err());
        assert!(check_conversation_throttled(&fixture.context, &cfg, "group:100", now_ms).is_err());
        let dir_status = status_json(&fixture.context, &cfg, now_ms);
        assert!(dir_status["error"].as_str().is_some_and(|s| !s.is_empty()));

        // Run record logs once per error change instead of spamming repeated reads.
        let run_record =
            std::fs::read_to_string(fixture.root.join("data/run-record.jsonl")).unwrap();
        let error_lines: Vec<_> = run_record
            .lines()
            .filter(|line| line.contains("quota-backoff-state"))
            .collect();
        assert!(!error_lines.is_empty());
        let count_before = error_lines.len();
        let _ = status_json(&fixture.context, &cfg, now_ms);
        let _ = is_conversation_throttled(&fixture.context, &cfg, "group:100", now_ms);
        let run_record_after =
            std::fs::read_to_string(fixture.root.join("data/run-record.jsonl")).unwrap();
        let count_after = run_record_after
            .lines()
            .filter(|line| line.contains("quota-backoff-state"))
            .count();
        assert_eq!(
            count_before, count_after,
            "repeated identical read errors must deduplicate"
        );
    }

    #[test]
    fn oversized_state_preserved_and_surfaced_without_erasing_other_pools() {
        let cfg = json!({
            "ownerQQ": 999999,
            "socialV2": { "quotaBackoff": { "baseMs": 10_000, "maxMs": 60_000 } }
        });
        let fixture = Fixture::new("qb-preserve-oversized", cfg.clone());
        let state_path = fixture.root.join("data").join(FILE);
        let pool_a = resolve_pool_key("http://127.0.0.1:18080/v1/", "openai/gpt-4o");
        let now_ms = 1_790_000_000_000i64;

        let huge_pool =
            "https://other.example.com/v1#".to_string() + &"x".repeat(MAX_STATE_BYTES as usize);
        let oversized = serde_json::to_vec(&json!({
            "v": 1,
            "pools": {
                huge_pool: {
                    "untilMs": now_ms + 30_000,
                    "hits": 1,
                    "reason": "429",
                    "updatedAt": now_ms
                }
            }
        }))
        .unwrap();
        assert!(oversized.len() as u64 > MAX_STATE_BYTES);
        std::fs::write(&state_path, &oversized).unwrap();

        let err = record_quota_signal(
            &fixture.context,
            &cfg,
            &pool_a,
            QuotaSignal {
                reason: "429",
                retry_after_ms: None,
            },
            now_ms,
        )
        .expect_err("oversized state must refuse write instead of erasing existing pools");
        assert!(!err.is_empty());
        assert_eq!(std::fs::read(&state_path).unwrap(), oversized);
        assert!(try_record_healthy_completion(&fixture.context, &pool_a).is_err());
        assert_eq!(std::fs::read(&state_path).unwrap(), oversized);
        assert!(check_backed_off(&fixture.context, &cfg, &pool_a, now_ms).is_err());
        assert!(check_conversation_throttled(&fixture.context, &cfg, "group:100", now_ms).is_err());
        assert_eq!(
            check_conversation_throttled(&fixture.context, &cfg, "private:999999", now_ms),
            Ok(false)
        );
        let st = status_json(&fixture.context, &cfg, now_ms);
        assert!(
            st["error"].as_str().is_some_and(|s| !s.is_empty()),
            "status must surface oversized error: {st}"
        );
    }

    #[test]
    fn consistent_size_policy_exact_boundary_and_writer_refusal_preserve_prior_pools() {
        let cfg = json!({
            "socialV2": { "quotaBackoff": { "baseMs": 10_000, "maxMs": 60_000 } }
        });
        let fixture = Fixture::new("qb-writer-cap", cfg.clone());
        let state_path = fixture.root.join("data").join(FILE);
        let now_ms = 1_790_000_000_000i64;

        let first_pool = "http://127.0.0.1:18080/v1#pool-first".to_string();
        record_quota_signal(
            &fixture.context,
            &cfg,
            &first_pool,
            QuotaSignal {
                reason: "429",
                retry_after_ms: None,
            },
            now_ms,
        )
        .unwrap();

        // Pad valid state to exact MAX_STATE_BYTES and confirm reader accepts the exact limit.
        let mut exact = std::fs::read_to_string(&state_path).unwrap();
        let pad_len = (MAX_STATE_BYTES as usize).checked_sub(exact.len()).unwrap();
        exact.push_str(&" ".repeat(pad_len));
        assert_eq!(exact.len() as u64, MAX_STATE_BYTES);
        std::fs::write(&state_path, &exact).unwrap();
        assert!(
            check_backed_off(&fixture.context, &cfg, &first_pool, now_ms + 1_000)
                .unwrap()
                .is_some(),
            "exact MAX_STATE_BYTES state must remain readable"
        );
        assert!(status_json(&fixture.context, &cfg, now_ms + 1_000)
            .get("error")
            .is_none());

        // Single oversized addition must refuse without writing past MAX_STATE_BYTES.
        let huge_pool = format!(
            "http://127.0.0.1:18080/v1#{}",
            "p".repeat(MAX_STATE_BYTES as usize)
        );
        let err = record_quota_signal(
            &fixture.context,
            &cfg,
            &huge_pool,
            QuotaSignal {
                reason: "429",
                retry_after_ms: None,
            },
            now_ms,
        )
        .expect_err("writer must refuse creating a file above MAX_STATE_BYTES");
        assert!(!err.is_empty());
        assert_eq!(std::fs::read_to_string(&state_path).unwrap(), exact);

        // Multi-pool accumulation near MAX_STATE_BYTES also refuses cleanly without erasing earlier pools.
        let mut recorded_pools = vec![first_pool.clone()];
        let mut idx = 0usize;
        let overflow_err = loop {
            let pk = format!(
                "http://127.0.0.1:18080/v1#pool-{idx:04}-{}",
                "k".repeat(120)
            );
            match record_quota_signal(
                &fixture.context,
                &cfg,
                &pk,
                QuotaSignal {
                    reason: "429",
                    retry_after_ms: None,
                },
                now_ms,
            ) {
                Ok(_) => {
                    recorded_pools.push(pk);
                    idx += 1;
                    assert!(idx < 1_000, "loop must hit MAX_STATE_BYTES");
                }
                Err(err) => break err,
            }
        };
        assert!(!overflow_err.is_empty());
        let final_len = std::fs::metadata(&state_path).unwrap().len();
        assert!(
            final_len <= MAX_STATE_BYTES,
            "persisted file must never exceed MAX_STATE_BYTES, got {final_len}"
        );
        for pk in &recorded_pools {
            assert!(
                check_backed_off(&fixture.context, &cfg, pk, now_ms + 1_000)
                    .unwrap()
                    .is_some(),
                "previously recorded pool {pk} must be preserved after size refusal"
            );
        }
    }

    #[test]
    fn gate_contention_timeout_surfaces_error_and_preserves_state() {
        let cfg = json!({
            "socialV2": { "quotaBackoff": { "baseMs": 10_000, "maxMs": 60_000 } }
        });
        let fixture = Fixture::new("qb-gate-locked", cfg.clone());
        let state_path = fixture.root.join("data").join(FILE);
        let pool_a = resolve_pool_key("http://127.0.0.1:18080/v1/", "openai/gpt-4o");
        let now_ms = 1_790_000_000_000i64;

        record_quota_signal(
            &fixture.context,
            &cfg,
            &pool_a,
            QuotaSignal {
                reason: "429",
                retry_after_ms: None,
            },
            now_ms,
        )
        .unwrap();
        let before_bytes = std::fs::read(&state_path).unwrap();

        let _held_gate = fixture
            .context
            .open_locked_file(RuntimeArea::Data, GATE)
            .unwrap();
        assert!(check_backed_off(&fixture.context, &cfg, &pool_a, now_ms).is_err());
        assert!(record_quota_signal(
            &fixture.context,
            &cfg,
            "http://127.0.0.1:18080/v1#other",
            QuotaSignal {
                reason: "429",
                retry_after_ms: None
            },
            now_ms,
        )
        .is_err());
        assert_eq!(std::fs::read(&state_path).unwrap(), before_bytes);
        let st = status_json(&fixture.context, &cfg, now_ms);
        assert!(st["error"].as_str().is_some_and(|s| !s.is_empty()));
    }
}
