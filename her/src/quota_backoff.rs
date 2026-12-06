//! Persisted per-pool `Quota backoff` and daily token-cap gating (#15).
//!
//! State lives in `data/quota-backoff.json` serialized under the leaf file gate
//! `locks/quota-backoff.lock` (never held across `.await`) so `live` and `console` share one
//! authoritative backoff view across restarts without leaking credentials.

use crate::harness::routes::{self, ModelRoute, RouteSpec};
use crate::runtime::{RuntimeArea, RuntimeContext};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

pub(crate) const FILE: &str = "quota-backoff.json";
const GATE: &str = "locks/quota-backoff.lock";
const GATE_WAIT: Duration = Duration::from_secs(2);
const MAX_STATE_BYTES: u64 = 64 * 1024;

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

fn read_state(context: &RuntimeContext) -> PersistedState {
    if context
        .optional_file_len(RuntimeArea::Data, FILE)
        .ok()
        .is_none_or(|len| len > MAX_STATE_BYTES)
    {
        return PersistedState::default();
    }
    let Some(text) = context.read_optional_text(RuntimeArea::Data, FILE).ok().flatten() else {
        return PersistedState::default();
    };
    serde_json::from_str::<PersistedState>(&text).unwrap_or_default()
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

fn with_state<T>(
    context: &RuntimeContext,
    change: impl FnOnce(&mut PersistedState) -> T,
) -> Result<T, String> {
    let _gate = gate(context)?;
    let before = read_state(context);
    let mut state = before.clone();
    state.v = 1;
    let out = change(&mut state);
    if state != before {
        let mut bytes = serde_json::to_vec(&state)
            .map_err(|_| "quota backoff state could not be serialized".to_string())?;
        bytes.push(b'\n');
        context.write_atomic(RuntimeArea::Data, FILE, &bytes)?;
    }
    Ok(out)
}

fn read_state_locked(context: &RuntimeContext) -> PersistedState {
    let _gate = gate(context);
    read_state(context)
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

// Shared M2 admission seam for Wave 2 `harness::decision` (#574).
#[allow(dead_code)]
pub(crate) fn is_backed_off(
    context: &RuntimeContext,
    _cfg: &Value,
    pool_key: &str,
    now_ms: i64,
) -> Option<BackoffWindow> {
    let state = read_state_locked(context);
    let entry = state.pools.get(pool_key)?;
    if entry.until_ms <= now_ms {
        return None;
    }
    Some(BackoffWindow {
        pool_key: pool_key.to_string(),
        until_ms: entry.until_ms,
        remaining_ms: entry.until_ms.saturating_sub(now_ms),
        hits: entry.hits,
        reason: entry.reason.clone(),
    })
}

pub(crate) fn record_healthy_completion(context: &RuntimeContext, pool_key: &str) {
    if pool_key.trim().is_empty() {
        return;
    }
    let _ = with_state(context, |state| {
        state.pools.remove(pool_key);
    });
}

pub(crate) fn is_daily_cap_exceeded(
    context: &RuntimeContext,
    cfg: &Value,
    now_ms: i64,
) -> DailyCapStatus {
    let cap = crate::settings::QUOTA_BACKOFF_DAILY_TOKENS_CAP
        .integer(cfg)
        .max(0) as u64;
    let tokens_today = crate::harness::usage::daily_tokens_for_day(context, cfg, now_ms);
    DailyCapStatus {
        exceeded: cap > 0 && tokens_today >= cap,
        tokens_today,
        cap,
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
    state: PersistedState,
    daily_cap_exceeded: bool,
}

impl ThrottleChecker {
    pub(crate) fn load(context: &RuntimeContext, cfg: &Value, now_ms: i64) -> Self {
        Self {
            state: read_state_locked(context),
            daily_cap_exceeded: is_daily_cap_exceeded(context, cfg, now_ms).exceeded,
        }
    }

    pub(crate) fn is_throttled(
        &self,
        context: &RuntimeContext,
        cfg: &Value,
        conversation: &str,
        now_ms: i64,
    ) -> bool {
        if crate::config::owner_id(cfg).is_some_and(|id| id.matches_conversation(conversation)) {
            return false;
        }
        if self.daily_cap_exceeded {
            return true;
        }
        if !self.state.pools.values().any(|entry| entry.until_ms > now_ms) {
            return false;
        }
        let pools = conversation_pool_keys(context, cfg, conversation);
        if pools.is_empty() {
            return false;
        }
        pools.iter().all(|pk| {
            self.state
                .pools
                .get(pk)
                .is_some_and(|entry| entry.until_ms > now_ms)
        })
    }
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
    let state = read_state_locked(context);
    let cap_status = is_daily_cap_exceeded(context, cfg, now_ms);
    let sleep_multiplier = crate::settings::QUOTA_BACKOFF_SLEEP_MULTIPLIER.probability(cfg);
    let pools: Vec<PoolBackoffView> = state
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
    }
}

pub(crate) fn status_json(context: &RuntimeContext, cfg: &Value, now_ms: i64) -> Value {
    let status = status_snapshot(context, cfg, now_ms);
    json!({
        "active": status.active,
        "dailyCapExceeded": status.daily_cap_exceeded,
        "untilMs": status.until_ms,
        "remainingSecs": status.remaining_secs,
        "pools": status.pools,
        "dailyTokensToday": status.daily_tokens_today,
        "dailyTokensCap": status.daily_tokens_cap,
        "sleepMultiplier": status.sleep_multiplier,
    })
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
                std::env::temp_dir().join(format!("her-15-{name}-{}", crate::turn_ledger::mint_id(""))),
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
        assert_eq!(ep_a, ep_a_reasoning, "same endpoint + provider prefix share pool_key");
        assert_eq!(ep_a, "https://api.example.com/v1#openai");

        let ep_b = resolve_pool_key("https://api.example.com/v1/", "anthropic/claude-sonnet");
        assert_ne!(ep_a, ep_b, "different provider prefixes get distinct pool_keys");

        let bare_one = resolve_pool_key("http://127.0.0.1:8317/v1/", "DeepSeek-V4");
        let bare_two = resolve_pool_key("http://127.0.0.1:8317/v1", "deepseek-v4");
        let bare_other = resolve_pool_key("http://127.0.0.1:8317/v1", "qwen-max");
        assert_eq!(bare_one, bare_two);
        assert_ne!(bare_one, bare_other);

        let r1 = RouteSpec {
            id: "r1".into(),
            model: "fast-model".into(),
            effort: None,
            max_output_tokens: 1024,
            retry_429: true,
            pool: Some("shared-upstream".into()),
        };
        let r2 = RouteSpec {
            id: "r2".into(),
            model: "reasoning-model".into(),
            effort: Some("high".into()),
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
            QuotaSignal { reason: "429", retry_after_ms: None },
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
            QuotaSignal { reason: "429", retry_after_ms: None },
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
            QuotaSignal { reason: "retry-after", retry_after_ms: Some(90_000) },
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
            QuotaSignal { reason: "429", retry_after_ms: Some(5_000) },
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
            QuotaSignal { reason: "429", retry_after_ms: None },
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
            id: "r1".into(),
            model: "openai/gpt-4o-mini".into(),
            effort: None,
            max_output_tokens: 4096,
            retry_429: true,
            pool: None,
        };
        let r2 = RouteSpec {
            id: "r2".into(),
            model: "openai/o3-mini".into(),
            effort: None,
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
            QuotaSignal { reason: "429", retry_after_ms: None },
            now_ms,
        )
        .unwrap();
        assert!(is_backed_off(&fixture.context, &cfg, &k2, now_ms + 1_000).is_some());
        assert!(is_conversation_throttled(&fixture.context, &cfg, "group:100", now_ms + 1_000));
        assert!(!is_conversation_throttled(&fixture.context, &cfg, "private:999999", now_ms + 1_000));

        // r2 completes after cooldown -> clears shared pool.
        record_healthy_completion(&fixture.context, &k2);
        assert!(!is_conversation_throttled(&fixture.context, &cfg, "group:100", now_ms + 70_000));

        // Exceed dailyTokensCap without touching per-pool 429 streak.
        let rec = usage::row(
            &usage::Place { key: "group:100".into(), turn: 1, step: 0, retry: 0 },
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
        assert!(is_conversation_throttled(&fixture.context, &cfg, "group:100", now_ms + 72_000));
        assert!(!is_conversation_throttled(&fixture.context, &cfg, "private:999999", now_ms + 72_000));
        assert!(is_backed_off(&fixture.context, &cfg, &k1, now_ms + 72_000).is_none());

        let json_view = status_json(&fixture.context, &cfg, now_ms + 72_000);
        assert_eq!(json_view["active"], json!(true));
        assert_eq!(json_view["dailyCapExceeded"], json!(true));
        assert_eq!(json_view["dailyTokensToday"], json!(110));
        assert_eq!(json_view["dailyTokensCap"], json!(100));
        assert!(!json_view.to_string().contains("synthetic-test-key-m2"));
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
            QuotaSignal { reason: "429", retry_after_ms: None },
            now_ms,
        )
        .unwrap();
        // r2 (anthropic) is still healthy -> conversation is NOT throttled.
        assert!(!is_conversation_throttled(&fixture.context, &cfg, "group:200", now_ms + 1_000));

        // Now r2 is also backed off -> no non-backed-off route remains -> conversation IS throttled.
        record_quota_signal(
            &fixture.context,
            &cfg,
            &k2,
            QuotaSignal { reason: "quota", retry_after_ms: None },
            now_ms + 500,
        )
        .unwrap();
        assert!(is_conversation_throttled(&fixture.context, &cfg, "group:200", now_ms + 1_000));
    }
}
