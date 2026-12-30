//! Canonical social-state ownership (`social-v2.json`), conversation authority predicates,
//! runtime mode transitions, token generation/revocation, and immediate access-change revocation.
//!
//! HTTP routes in `console.rs` and `console_access.rs` act as adapters over this module,
//! translating `SocialError` into HTTP status codes and messages at the transport boundary.

use crate::config::Mode;
use crate::console_auth::credential_eq;
use crate::conversation_state::{
    acquire as gate_acquire, acquire_config_gate as config_gate_acquire,
    ensure_or_rotate_agent_token, read_agent_token, read_console_document,
    revoke_agent_token_if_current, token_epoch, write_console_document, Conversation,
    ConversationState, Gate, PolicyRead, SocialDocument, FILE as SOCIAL_V2_FILE, PENDING_GLOBAL_RESET,
    PENDING_HISTORY_CLEAR,
};
use crate::runtime::{PathIntent, RuntimeArea, RuntimeContext};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub(crate) const KEY_FORMAT_ERROR: &str =
    "会话标识格式有误，群聊需写 group:<群ID>，单聊需写 private:<账号>";
pub(crate) const END_TURN: &str =
    "end this turn now: produce your final answer and make no further tool calls";
pub(crate) const PENDING_REVOCATIONS: &str = "access-revocations-pending.json";

const LIVE_RESTART_REASON: &str = "the live process serves the --live-groups list it was started with; the supervisor's watchdog restarts it with rollout.rustGroups on its next run (every two minutes), or run the watchdog task now (Schedule page, POST /api/schedule/system:watchdog/run)";
const ADMIN_WAKE_QUEUE: usize = 20;

/// Domain error returned by social-state operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SocialError {
    BadInput(String),
    Unauthorized(String),
    Forbidden(String),
    NotFound(String),
    Conflict(String),
    Storage(String),
    RetiredMode(String),
    Unavailable(String),
}

impl SocialError {
    pub(crate) fn http_status(&self) -> u16 {
        match self {
            Self::BadInput(_) => 400,
            Self::Unauthorized(_) => 401,
            Self::Forbidden(_) => 403,
            Self::NotFound(_) => 404,
            Self::Conflict(_) => 409,
            Self::Storage(_) | Self::RetiredMode(_) => 500,
            Self::Unavailable(_) => 503,
        }
    }

    pub(crate) fn message(&self) -> &str {
        match self {
            Self::BadInput(msg)
            | Self::Unauthorized(msg)
            | Self::Forbidden(msg)
            | Self::NotFound(msg)
            | Self::Conflict(msg)
            | Self::Storage(msg)
            | Self::RetiredMode(msg)
            | Self::Unavailable(msg) => msg,
        }
    }

    fn with_suffix(self, suffix: &str) -> Self {
        match self {
            Self::BadInput(m) => Self::BadInput(format!("{m}{suffix}")),
            Self::Unauthorized(m) => Self::Unauthorized(format!("{m}{suffix}")),
            Self::Forbidden(m) => Self::Forbidden(format!("{m}{suffix}")),
            Self::NotFound(m) => Self::NotFound(format!("{m}{suffix}")),
            Self::Conflict(m) => Self::Conflict(format!("{m}{suffix}")),
            Self::Storage(m) => Self::Storage(format!("{m}{suffix}")),
            Self::RetiredMode(m) => Self::RetiredMode(format!("{m}{suffix}")),
            Self::Unavailable(m) => Self::Unavailable(format!("{m}{suffix}")),
        }
    }

    pub(crate) fn into_http(self) -> (u16, String) {
        let status = self.http_status();
        let message = match self {
            Self::BadInput(msg)
            | Self::Unauthorized(msg)
            | Self::Forbidden(msg)
            | Self::NotFound(msg)
            | Self::Conflict(msg)
            | Self::Unavailable(msg)
            | Self::RetiredMode(msg)
            | Self::Storage(msg) => msg,
        };
        (status, message)
    }

    pub(crate) fn from_http(error: (u16, String)) -> Self {
        match error.0 {
            400 => Self::BadInput(error.1),
            401 => Self::Unauthorized(error.1),
            403 => Self::Forbidden(error.1),
            404 => Self::NotFound(error.1),
            409 => Self::Conflict(error.1),
            500 => Self::Storage(error.1),
            _ => Self::Unavailable(error.1),
        }
    }
}

impl fmt::Display for SocialError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for SocialError {}

impl From<SocialError> for String {
    fn from(error: SocialError) -> Self {
        error.to_string()
    }
}

// ── Session-stop seam & background stop tracker ──────────────────────────────────────────────────

/// Handles a stop request for a prior session.
pub(crate) trait SessionStopper: Send + Sync {
    fn stop_and_archive(
        &self,
        context: &RuntimeContext,
        cfg: &Value,
        key: &str,
        session_id: &str,
    ) -> Result<(), String>;
}

pub(crate) struct NoopSessionStopper;

impl SessionStopper for NoopSessionStopper {
    fn stop_and_archive(
        &self,
        _context: &RuntimeContext,
        _cfg: &Value,
        _key: &str,
        _session_id: &str,
    ) -> Result<(), String> {
        #[cfg(test)]
        tests::observe_direct_stop();
        Ok(())
    }
}

pub(crate) fn default_stopper() -> &'static Arc<dyn SessionStopper> {
    static STOPPER: OnceLock<Arc<dyn SessionStopper>> = OnceLock::new();
    STOPPER.get_or_init(|| Arc::new(NoopSessionStopper))
}

/// Tracks in-flight background session stop threads so short-lived CLI callers can wait cleanly.
pub(crate) struct StopTracker {
    count: Mutex<usize>,
    cond: Condvar,
    running_stops: Mutex<Vec<String>>,
}

impl StopTracker {
    pub(crate) fn new() -> Self {
        Self {
            count: Mutex::new(0),
            cond: Condvar::new(),
            running_stops: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn global() -> &'static Arc<Self> {
        static GLOBAL: OnceLock<Arc<StopTracker>> = OnceLock::new();
        GLOBAL.get_or_init(|| Arc::new(Self::new()))
    }

    fn enter_background(&self) {
        let mut count = self.count.lock().unwrap_or_else(|p| p.into_inner());
        *count += 1;
    }

    fn finish_background(&self) {
        let mut count = self.count.lock().unwrap_or_else(|p| p.into_inner());
        *count = count.saturating_sub(1);
        if *count == 0 {
            self.cond.notify_all();
        }
    }

    fn try_claim_session(&self, session: &str) -> bool {
        let mut running = self.running_stops.lock().unwrap_or_else(|p| p.into_inner());
        if running.iter().any(|existing| existing == session) {
            return false;
        }
        running.push(session.to_string());
        true
    }

    fn release_session(&self, session: &str) {
        self.running_stops
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|existing| existing != session);
    }

    /// Wait at most `limit` for tracked background stops to finish.
    pub(crate) fn wait(&self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        let mut count = self.count.lock().unwrap_or_else(|p| p.into_inner());
        while *count > 0 {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (guard, timeout) = self
                .cond
                .wait_timeout(count, deadline.saturating_duration_since(now))
                .unwrap_or_else(|p| p.into_inner());
            count = guard;
            if timeout.timed_out() && *count > 0 {
                return false;
            }
        }
        true
    }

    #[cfg(test)]
    pub(crate) fn start_for_test(self: &Arc<Self>) -> TestStopGuard {
        self.enter_background();
        TestStopGuard(Arc::clone(self))
    }
}

#[cfg(test)]
pub(crate) struct TestStopGuard(Arc<StopTracker>);

#[cfg(test)]
impl Drop for TestStopGuard {
    fn drop(&mut self) {
        self.0.finish_background();
    }
}

#[cfg(test)]
pub(crate) static AFTER_ACCESS_WRITE: Mutex<Option<Arc<dyn Fn(&std::path::Path) + Send + Sync>>> =
    Mutex::new(None);

#[cfg(test)]
pub(crate) static SCOPE_AFTER_READ: Mutex<Option<Arc<dyn Fn(&str) + Send + Sync>>> =
    Mutex::new(None);

// ── Clock & low-level storage helpers ────────────────────────────────────────────────────────────

pub(crate) fn now_ms() -> i64 {
    #[cfg(test)]
    if let Some(now) = crate::console::test_clock::now() {
        return now;
    }
    crate::parity_clock::now_ms() as i64
}

fn rand01() -> f64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    ((nanos ^ (nanos >> 17)) % 1_000_000) as f64 / 1_000_000.0
}

pub(crate) fn config_write_error() -> SocialError {
    SocialError::Unavailable("runtime config is unavailable".to_string())
}

pub(crate) fn acquire_gate(context: &RuntimeContext) -> Result<Gate, SocialError> {
    gate_acquire(context).map_err(SocialError::from_http)
}

pub(crate) fn acquire_config_gate(context: &RuntimeContext) -> Result<Option<Gate>, SocialError> {
    config_gate_acquire(context).map_err(SocialError::from_http)
}

// ── JS scalar / key / policy normalization & authority predicates ────────────────────────────────

pub(crate) fn is_js_trim_char(ch: char) -> bool {
    crate::text_util::js_is_space(ch)
}

pub(crate) fn js_trim(value: &str) -> &str {
    crate::text_util::js_trim(value)
}

pub(crate) fn js_string(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(value) => value.to_string(),
        Value::Number(value) => value
            .as_f64()
            .map(|number| {
                if number == 0.0 {
                    "0".to_string()
                } else if number.abs() >= 1.0e21 {
                    format!("{number:e}")
                } else {
                    number.to_string()
                }
            })
            .unwrap_or_else(|| value.to_string()),
        Value::String(value) => value.clone(),
        Value::Array(values) => values
            .iter()
            .map(|value| {
                if value.is_null() {
                    String::new()
                } else {
                    js_string(value)
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_string(),
    }
}

pub(crate) fn js_string_or(value: Option<&Value>, fallback: &str) -> String {
    match value {
        None | Some(Value::Null) => fallback.to_string(),
        Some(value) => js_string(value),
    }
}

pub(crate) fn js_finite_number(value: &Value) -> Option<f64> {
    if let Value::Number(n) = value {
        return n.as_f64().filter(|f| f.is_finite());
    }
    let text = js_string(value);
    let text = js_trim(&text);
    if text.is_empty() {
        return Some(0.0);
    }
    for (prefix, radix) in [
        ("0x", 16),
        ("0X", 16),
        ("0o", 8),
        ("0O", 8),
        ("0b", 2),
        ("0B", 2),
    ] {
        if let Some(digits) = text.strip_prefix(prefix) {
            return u64::from_str_radix(digits, radix).ok().map(|n| n as f64);
        }
    }
    let unsigned = text.trim_start_matches(['+', '-']);
    if unsigned
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic())
    {
        return None;
    }
    if !text
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, '+' | '-' | '.' | 'e' | 'E'))
    {
        return None;
    }
    text.parse::<f64>().ok().filter(|f| f.is_finite())
}

pub(crate) fn js_number_json(number: f64) -> Value {
    if number.fract() == 0.0 && number.abs() <= 9_007_199_254_740_991.0 {
        json!(number as i64)
    } else {
        json!(number)
    }
}

pub(crate) fn js_id_list(value: Option<&Value>) -> Option<Value> {
    let items = value?.as_array()?;
    let mut seen: Vec<f64> = Vec::new();
    for item in items {
        if let Some(n) = js_finite_number(item) {
            let n = if n == 0.0 { 0.0 } else { n };
            if !seen.contains(&n) {
                seen.push(n);
            }
        }
    }
    Some(Value::Array(seen.into_iter().map(js_number_json).collect()))
}

pub(crate) fn js_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

pub(crate) fn normalized_id(value: &Value) -> Option<String> {
    let value = js_string(value);
    let value = value.trim_matches(is_js_trim_char);
    (!value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| value.to_string())
}

/// Canonical social-v2 conversation key (`group:<id>` or `private:<id>` with positive JS safe integer).
pub(crate) fn canonical_key(key: &str) -> Option<String> {
    let (kind, id) = key.trim_matches(is_js_trim_char).split_once(':')?;
    if kind != "group" && kind != "private" {
        return None;
    }
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n: i64 = id.parse().ok()?;
    if n <= 0 || n > 9_007_199_254_740_991 {
        return None;
    }
    Some(format!("{kind}:{n}"))
}

pub(crate) fn key_parts(key: &str) -> Option<(&str, &str)> {
    let (kind, id) = key.split_once(':')?;
    let ok = matches!(kind, "group" | "private")
        && !id.is_empty()
        && id.bytes().all(|b| b.is_ascii_digit());
    ok.then_some((kind, id))
}

pub(crate) fn positive_id(id: &str) -> bool {
    id.parse::<f64>().is_ok_and(|n| n.is_finite() && n > 0.0)
}

/// `bridge.js` `/^(group|private):(\d+)$/` then `Number(id)`: `(kind, id text, id)`.
pub(crate) fn parse_key(key: &str) -> Option<(&str, &str, i64)> {
    let (kind, id_s) = key.split_once(':')?;
    if (kind != "group" && kind != "private")
        || id_s.is_empty()
        || !id_s.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let id = id_s
        .parse::<f64>()
        .ok()
        .filter(|n| n.is_finite() && *n > 0.0)? as i64;
    Some((kind, id_s, id))
}

pub(crate) fn normalize_owner(value: Option<&Value>) -> Result<Value, SocialError> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(Value::Null);
    };
    if let Value::String(text) = value {
        let trimmed = js_trim(text);
        if trimmed.is_empty() {
            return Ok(Value::Null);
        }
        if let Some(owner) = crate::config::OwnerId::parse_str(trimmed) {
            return Ok(json!(owner.as_i64()));
        }
    } else if let Some(owner) = crate::config::OwnerId::from_json(value) {
        return Ok(json!(owner.as_i64()));
    }
    Err(SocialError::BadInput(
        "ownerQQ 必须是 QQ 号（正整数）".to_string(),
    ))
}

pub(crate) fn owner_of(cfg: &Value) -> Value {
    crate::config::owner_id(cfg)
        .map(|id| json!(id.as_i64()))
        .unwrap_or(Value::Null)
}

/// The configured owner's private conversation (`private:<ownerQQ>`), if `ownerQQ` is valid.
pub(crate) fn owner_conversation(cfg: &Value) -> Option<String> {
    crate::config::owner_id(cfg).map(|id| id.conversation_key())
}

pub(crate) fn policy_list(cfg: &Value, root: &str, kind: &str) -> Option<Vec<String>> {
    let policy = cfg.get(root)?;
    let (preferred, fallback) = match kind {
        "group" => ("groups", "group"),
        "private" => ("private", "privates"),
        _ => return None,
    };
    let values = policy
        .get(preferred)
        .filter(|value| !value.is_null())
        .or_else(|| policy.get(fallback))?
        .as_array()?;
    Some(values.iter().filter_map(normalized_id).collect())
}

pub(crate) fn session_allowed(cfg: &Value, key: &str) -> bool {
    let Some(canonical) = canonical_key(key) else {
        return false;
    };
    let Some((kind, id)) = canonical.split_once(':') else {
        return false;
    };
    let deny = policy_list(cfg, "deny", kind).unwrap_or_default();
    if deny.iter().any(|value| value == id) {
        return false;
    }
    let allow = policy_list(cfg, "allow", kind).unwrap_or_default();
    if allow.is_empty() {
        cfg.get("allowAllWhenEmpty").and_then(Value::as_bool) == Some(true)
    } else {
        allow.iter().any(|value| value == id)
    }
}

/// Frozen social-v2 projection middleware check before storage canonical safe-integer check.
pub(crate) fn projection_session_allowed(cfg: &Value, key: &str) -> bool {
    let Some((kind, raw_id)) = key.trim_matches(is_js_trim_char).split_once(':') else {
        return false;
    };
    if !matches!(kind, "group" | "private")
        || raw_id.is_empty()
        || !raw_id.bytes().all(|byte| byte.is_ascii_digit())
    {
        return false;
    }
    let Ok(number) = raw_id.parse::<f64>() else {
        return false;
    };
    let id = if number.is_infinite() {
        if number.is_sign_negative() {
            "-Infinity".to_string()
        } else {
            "Infinity".to_string()
        }
    } else if let Some(number) = serde_json::Number::from_f64(number) {
        js_string(&Value::Number(number))
    } else {
        "NaN".to_string()
    };
    let deny = policy_list(cfg, "deny", kind).unwrap_or_default();
    if deny.iter().any(|value| value == &id) {
        return false;
    }
    let allow = policy_list(cfg, "allow", kind).unwrap_or_default();
    if allow.is_empty() {
        cfg.get("allowAllWhenEmpty").and_then(Value::as_bool) == Some(true)
    } else {
        allow.iter().any(|value| value == &id)
    }
}

pub(crate) fn key_in_allowlist(cfg: &Value, key: &str) -> bool {
    let Some(canonical) = canonical_key(key) else {
        return false;
    };
    let (kind, id) = canonical
        .split_once(':')
        .expect("canonical key carries a colon");
    let field = if kind == "group" { "groups" } else { "private" };
    let Some(list) = cfg
        .get("allow")
        .and_then(|a| a.get(field))
        .and_then(|v| v.as_array())
    else {
        return false;
    };
    let want: i64 = id.parse().unwrap_or(0);
    list.iter().any(|x| match x {
        Value::String(s) => s.trim() == id,
        Value::Number(n) => n.as_i64() == Some(want),
        _ => false,
    })
}

/// Whether `key` may act in `mode` under `cfg` (`closed-agent`: owner only; others: allow/deny policy).
pub(crate) fn access_allowed(cfg: &Value, mode: Mode, key: &str) -> bool {
    if mode == Mode::ClosedAgent {
        return crate::config::owner_id(cfg).is_some_and(|id| id.matches_conversation(key));
    }
    session_allowed(cfg, key)
}

/// Capture an admitted conversation's current affinity generation while serialized with
/// access/mode publication under `config_gate` (`locks/social-v2.lock`). Callers holding
/// `MemoryStore` already hold `locks/restore-writers.lock` (#2); taking `config_gate` (#4) here
/// guarantees first-time implicit-scope registration cannot race past an in-flight revocation.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn capture_affinity_generation(
    context: &RuntimeContext,
    store: &crate::memory::MemoryStore,
    key: &str,
) -> Result<Option<i64>, String> {
    let _gate = acquire_config_gate(context).map_err(|e| e.into_http().1)?;
    let cfg = context.load_config().map_err(|e| e.to_string())?;
    let mode = mode_checked(context).map_err(|e| e.into_http().1)?;
    if !scope_admitted(&cfg, mode, key) {
        return Ok(None);
    }
    store
        .current_admission_generation(key)
        .map_err(|e| format!("reading affinity admission generation failed: {e}"))
}

/// Whether `key` is admitted for active conversation work under `cfg` and `mode` (including
/// explicit `rollout.rustGroups` when configured in non-`closed-agent` modes).
pub(crate) fn scope_admitted(cfg: &Value, mode: Mode, key: &str) -> bool {
    access_allowed(cfg, mode, key) && (mode == Mode::ClosedAgent || service_covers(cfg, key))
}

fn service_keys(cfg: &Value) -> Option<impl Iterator<Item = String> + '_> {
    let served = cfg.pointer("/rollout/rustGroups")?.as_array()?;
    Some(served.iter().filter_map(Value::as_str).filter_map(canonical_key))
}

/// A missing list leaves coverage to the launch arguments. An explicit empty list serves nobody.
pub(crate) fn service_covers(cfg: &Value, key: &str) -> bool {
    service_keys(cfg).is_none_or(|mut served| {
        canonical_key(key).is_some_and(|storage| served.any(|s| s == storage))
    })
}

/// #186 inbound gate: listed in allow and permitted by session policy (`allowAllWhenEmpty` admits nothing here).
pub(crate) fn inbound_admitted(cfg: &Value, key: &str) -> bool {
    key_in_allowlist(cfg, key) && session_allowed(cfg, key)
}

/// Mimic needs both the explicit grant and current service coverage. The grant alone
/// still governs scoped settings, independent approvals and service-list diagnostics.
pub(crate) fn mimic_admitted(cfg: &Value, key: &str) -> bool {
    inbound_admitted(cfg, key) && service_covers(cfg, key)
}

/// Live work uses the selected mode's permission on the normalized policy.
/// Independent scopes and historical policy resets retain their own grant semantics.
pub(crate) fn participation_admitted(cfg: &Value, mode: Mode, key: &str) -> bool {
    crate::chat::allowed_in_mode(cfg, mode, key)
}

/// All IDs of `kind` (`"group"` or `"private"`) admitted by `inbound_admitted`, in allow-list order.
pub(crate) fn admitted_ids(cfg: &Value, kind: &str) -> Vec<String> {
    policy_list(cfg, "allow", kind)
        .unwrap_or_default()
        .into_iter()
        .filter(|id| inbound_admitted(cfg, &format!("{kind}:{id}")))
        .collect()
}

pub(crate) fn approved_group_allowed(cfg: &Value, key: &str, message: &str) -> bool {
    let limit = crate::settings::send::MAX_CHARS.integer(cfg).min(500) as usize;
    key.starts_with("group:")
        && canonical_key(key).as_deref() == Some(key)
        && inbound_admitted(cfg, key)
        && crate::settings::tool_enabled(cfg, "sendGroup")
        && !message.is_empty()
        && message.encode_utf16().count() <= limit
        && crate::pipeline::configured_outbound_violation(cfg, message, &[]).is_none()
}

/// Additional menu gates imposed by the reserved2 runtime/console contract (test helper without context).
#[cfg(test)]
pub(crate) fn reserved2_menu_tool(cfg: &Value, key: Option<&str>, name: &str) -> bool {
    reserved2_menu_tool_for_runtime(None, cfg, key, name)
}

/// Additional menu gates imposed by the reserved2 runtime/console contract, including per-conversation
/// settings-store overrides when `context` is available.
pub(crate) fn reserved2_menu_tool_for_runtime(
    context: Option<&RuntimeContext>,
    cfg: &Value,
    key: Option<&str>,
    name: &str,
) -> bool {
    if name.starts_with("qq_") && name != "qq_status" && !crate::config::social_v2_enabled(cfg) {
        return false;
    }
    match name {
        "qq_send_private_message" => key.is_none_or(|key| key.starts_with("private:")),
        "qq_send_group_message" | "qq_reply" | "qq_send_burst" => {
            key.is_none_or(|key| key.starts_with("group:"))
        }
        "qq_send_voice" | "qq_list_voices" => {
            crate::settings::VOICE_ENABLED.switch(cfg)
                && crate::settings::tool_enabled(cfg, "sendVoice")
        }
        "qq_say_voice" => {
            crate::settings::VOICE_ENABLED.switch(cfg)
                && crate::settings::tool_enabled(cfg, "sendVoice")
                && match (context, key) {
                    (Some(ctx), Some(conv)) => crate::voice_tts::is_opted_in(ctx, cfg, conv),
                    _ => crate::settings::VOICE_TTS_ENABLED.switch(cfg),
                }
        }
        "qq_set_sticker_remark" => crate::settings::tool_enabled(cfg, "setStickerRemark"),
        _ => true,
    }
}

pub(crate) fn js_number_coercion(value: &Value) -> f64 {
    match value {
        Value::Null => 0.0,
        Value::Bool(value) => {
            if *value {
                1.0
            } else {
                0.0
            }
        }
        Value::Number(value) => value.as_f64().unwrap_or(f64::NAN),
        Value::String(_) | Value::Array(_) => {
            let text = js_string(value);
            let text = text.trim_matches(is_js_trim_char);
            if text.is_empty() {
                return 0.0;
            }
            let (radix, digits) = if let Some(digits) =
                text.strip_prefix("0x").or_else(|| text.strip_prefix("0X"))
            {
                (16_u32, Some(digits))
            } else if let Some(digits) = text.strip_prefix("0b").or_else(|| text.strip_prefix("0B"))
            {
                (2_u32, Some(digits))
            } else if let Some(digits) = text.strip_prefix("0o").or_else(|| text.strip_prefix("0O"))
            {
                (8_u32, Some(digits))
            } else {
                (10_u32, None)
            };
            if let Some(digits) = digits {
                if digits.is_empty() {
                    return f64::NAN;
                }
                let mut number = 0.0;
                for ch in digits.chars() {
                    let Some(digit) = ch.to_digit(radix) else {
                        return f64::NAN;
                    };
                    number = number * f64::from(radix) + f64::from(digit);
                }
                number
            } else {
                text.parse::<f64>().unwrap_or(f64::NAN)
            }
        }
        Value::Object(_) => f64::NAN,
    }
}

// ── Mode & role-state authority ──────────────────────────────────────────────────────────────────

/// One validated mode document. Companion modes keep the saved preset for the
/// console, but only a closed-agent turn depends on it.
#[derive(Clone, Debug, Default)]
pub(crate) struct ModeStamp {
    pub(crate) mode: Mode,
    pub(crate) closed_agent_preset: String,
    revision: String,
    // Schedule decisions use the freshly read document, never a journal admission.
    pub(crate) reminder_retirement: Option<String>,
}

impl ModeStamp {
    pub(crate) fn new(mode: Mode, closed_agent_preset: String, revision: String) -> Self {
        Self {
            mode,
            closed_agent_preset,
            revision,
            reminder_retirement: None,
        }
    }

    pub(crate) fn revision(&self) -> &str {
        &self.revision
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Admission {
    pub(crate) mode: ModeStamp,
    pub(crate) reset_epoch: String,
    pub(crate) reset_count: u64,
    /// Only a proven, uninterrupted learning grant can supply lasting evidence.
    pub(crate) learning_revision: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AdmissionVerdict {
    Valid,
    LegacyAllowed,
    Mismatch(&'static str),
    Defer(String),
}

/// The audit revision binds both denial switches, including revoke and re-enable.
pub(crate) fn learning_revision_within(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    deadline: Instant,
) -> Result<Option<i64>, String> {
    if crate::settings::LEARNING_MODE.read(cfg) == "disabled" {
        return Ok(None);
    }
    let (temporary, revision) = crate::settings::learning_scope_within(context, cfg, key, deadline)?;
    Ok((!temporary).then_some(revision))
}

pub(crate) fn capture_learning_revision(
    context: &RuntimeContext,
    key: &str,
    mode: Mode,
) -> Result<Option<i64>, SocialError> {
    let deadline = Instant::now() + crate::conversation_state::SOCIAL_STATE_GATE_WAIT;
    let (policy, raw) = PolicyRead::begin(context, deadline, || {
        context.load_config_document_within(deadline).map_err(|_| (503, "runtime config is unavailable".into()))
    })
    .map_err(SocialError::from_http)?;
    let cfg = context.normalized_in_mode(&raw, Some(mode)).map_err(|e| SocialError::Unavailable(e.into()))?;
    let grant = learning_revision_within(context, &cfg, key, deadline).map_err(SocialError::Unavailable)?;
    if Instant::now() >= deadline || policy.try_finish(context).map_err(SocialError::from_http)?.is_none() {
        return Ok(None);
    }
    Ok(grant)
}

#[cfg(test)]
pub(crate) fn capture_admission(
    context: &RuntimeContext,
    key: &str,
) -> Result<Admission, SocialError> {
    capture_admission_with_epoch(context, key, false).map(|(admission, _)| admission)
}

/// Bind a live attachment to the generation in the existing admission read.
/// A conversation without a token can still mint its first one at dispatch.
pub(crate) fn capture_admission_with_epoch(
    context: &RuntimeContext,
    key: &str,
    bind_visual: bool,
) -> Result<(Admission, Option<String>), SocialError> {
    let mode1 = mode_stamp(context)?;
    let doc = ConversationState::for_runtime(context)
        .read_optional_document()
        .map_err(SocialError::from_http)?;
    let reset_epoch = doc.reset_epoch().as_str().unwrap_or("").to_string();
    let reset_count =
        crate::turn_ledger::reset_count(context, key).map_err(SocialError::Unavailable)? as u64;
    // A missing or unreadable learning policy cannot grant lasting evidence.
    // The mode/reset admission still preserves ordinary conversation continuity.
    let learning_revision = match capture_learning_revision(context, key, mode1.mode) {
        Ok(grant) => grant,
        Err(error) => {
            crate::safe_println!("[her] {key} inbound learning grant unavailable: {error}");
            None
        }
    };
    let mode2 = mode_stamp(context)?;
    if mode1 != mode2 {
        return Err(SocialError::Unavailable(
            "runtime mode changed during admission".to_string(),
        ));
    }
    let doc2 = ConversationState::for_runtime(context)
        .read_optional_document()
        .map_err(SocialError::from_http)?;
    if doc2.reset_epoch().as_str().unwrap_or("") != reset_epoch {
        return Err(SocialError::Unavailable(
            "reset epoch changed during admission".to_string(),
        ));
    }
    let epoch = if bind_visual && mode1.mode == Mode::Mimic {
        doc.conversation(key).and_then(|conv| conv.generation())
    } else {
        None
    };
    Ok((
        Admission { mode: mode1, reset_epoch, reset_count, learning_revision },
        epoch,
    ))
}

/// A historical stop is not a permission decision. Only genuine policy
/// obligations can hold a new admission. Never guess a missing legacy mode.
pub(crate) fn check_pending_access(context: &RuntimeContext, key: &str) -> Result<(), String> {
    let record = read_record(&context.without_read_retries())?;
    stop_pairs(&record)?;
    access::validate_binding(&record)?;
    for entry in pending_entries(&record)? {
        let waiting = "waiting for access repair";
        let mode = entry["mode"].as_str().and_then(Mode::parse).ok_or(waiting)?;
        let before = &entry["before"];
        let after = &entry["after"];
        let changed_owner = mode == Mode::ClosedAgent && owner_of(before) != owner_of(after);
        let incomplete = entry.pointer("/repairV1/selectionComplete") != Some(&Value::Bool(true));
        if (changed_owner && incomplete)
            || entry_targets(&entry).iter().any(|target| target == key)
            || participation_lost(before, after, mode, key)
            || unlisted_reset_policy(before, after, mode)
                .is_some_and(|policy| !scope_admitted(&policy, mode, key))
        {
            return Err(waiting.into());
        }
    }
    Ok(())
}

/// Take after a turn gate, before any social or ledger writes. This is a
/// nonblocking check. Never reacquire restore exclusion or await under it.
pub(crate) fn access_admission(context: &RuntimeContext, key: &str) -> Result<std::fs::File, String> {
    let guard = crate::closed_agent::try_lock(context)
        .map_err(|_| "access admission unavailable")?
        .ok_or("access change in progress")?;
    check_pending_access(context, key)?;
    Ok(guard)
}

pub(crate) fn validate_admission_now(
    context: &RuntimeContext,
    key: &str,
    admission: Option<&Admission>,
    received_ms: i64,
) -> AdmissionVerdict {
    if let Err(error) = check_pending_access(context, key) {
        return AdmissionVerdict::Defer(error);
    }
    let Some(adm) = admission else {
        return match crate::turn_ledger::has_reset_since_ms(context, key, received_ms) {
            Ok(true) => AdmissionVerdict::Mismatch("遗留入站事件在重置之前"),
            Ok(false) => AdmissionVerdict::LegacyAllowed,
            Err(err) => AdmissionVerdict::Defer(err),
        };
    };
    let mode1 = match mode_stamp(context) {
        Ok(m) => m,
        Err(err) => return AdmissionVerdict::Defer(err.to_string()),
    };
    if mode1 != adm.mode {
        return AdmissionVerdict::Mismatch("模式已切换");
    }
    let doc = match ConversationState::for_runtime(context).read_optional_document() {
        Ok(doc) => doc,
        Err((_, err)) => return AdmissionVerdict::Defer(err),
    };
    if doc.reset_epoch().as_str().unwrap_or("") != adm.reset_epoch {
        return AdmissionVerdict::Mismatch("会话已全局重置");
    }
    let count = match crate::turn_ledger::reset_count(context, key) {
        Ok(c) => c as u64,
        Err(err) => return AdmissionVerdict::Defer(err),
    };
    if count != adm.reset_count {
        return AdmissionVerdict::Mismatch("会话已被重置或授权变更");
    }
    AdmissionVerdict::Valid
}

impl PartialEq for ModeStamp {
    fn eq(&self, other: &Self) -> bool {
        self.mode == other.mode
            && self.revision == other.revision
            && (self.mode != Mode::ClosedAgent || self.closed_agent_preset == other.closed_agent_preset)
    }
}

impl Eq for ModeStamp {}

fn validate_mode_text(raw: Option<&str>) -> Result<ModeStamp, SocialError> {
    let (mode, closed_agent_preset, revision, reminder_retirement) = stored_selection(raw)?;
    let mode = mode.ok_or_else(|| SocialError::RetiredMode(crate::mode::RETIRED_RESERVED_MESSAGE.to_string()))?;
    Ok(ModeStamp { mode, closed_agent_preset, revision, reminder_retirement })
}

/// Only the retired top-level selection has no active mode. A deliberate switch
/// can replace it, but cannot skip validation of the other stored fields.
fn stored_selection(raw: Option<&str>) -> Result<(Option<Mode>, String, String, Option<String>), SocialError> {
    let Some(text) = raw else {
        return Ok((Some(Mode::default()), String::new(), String::new(), None));
    };
    let value: Value = serde_json::from_str(text)
        .map_err(|_| SocialError::Storage("runtime mode is invalid".to_string()))?;
    let Some(object) = value.as_object() else {
        return Err(SocialError::Storage("runtime mode is invalid".to_string()));
    };
    if let Some(convs) = object.get("conversations").and_then(Value::as_object) {
        for entry in convs.values() {
            let entry_mode = entry
                .as_str()
                .or_else(|| entry.get("mode").and_then(Value::as_str));
            if entry_mode.is_some_and(crate::mode::is_retired_reserved) {
                return Err(SocialError::Storage(
                    crate::mode::RETIRED_RESERVED_MESSAGE.to_string(),
                ));
            }
        }
    }
    let mode = match object.get("mode") {
        Some(Value::String(raw)) if crate::mode::is_retired_reserved(raw) => None,
        Some(Value::String(raw)) => Some(Mode::parse(raw)
            .ok_or_else(|| SocialError::Storage("runtime mode is invalid".to_string()))?),
        None => Some(Mode::default()),
        Some(_) => return Err(SocialError::Storage("runtime mode is invalid".to_string())),
    };
    let field = |key: &str| match object.get(key) {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(value)) => Ok(value.clone()),
        Some(_) => Err(SocialError::Storage("runtime mode is invalid".to_string())),
    };
    let revision = field("revision")?;
    let retirement = match object.get("reminderRetirement") {
        None => None,
        Some(Value::String(id)) if !id.trim().is_empty() => {
            // Only mimic can carry an earlier retirement across a transition.
            if mode.is_some_and(|m| !m.supports_reminders()) && id != &revision {
                return Err(SocialError::Storage("runtime mode is invalid".into()));
            }
            Some(id.clone())
        }
        _ => return Err(SocialError::Storage("runtime mode is invalid".into())),
    };
    Ok((mode, field("closedAgentPreset")?, revision, retirement))
}

pub(crate) fn mode_stamp(context: &RuntimeContext) -> Result<ModeStamp, SocialError> {
    read_mode_stamp(context, std::time::Duration::from_secs(1))
}

/// A store writer cannot wait on a mode file sharing conflict. Leave the work
/// unclaimed so the next tick can check it against a fresh snapshot.
pub(crate) fn mode_stamp_now(context: &RuntimeContext) -> Result<ModeStamp, SocialError> {
    read_mode_stamp(context, std::time::Duration::ZERO)
}

/// Recheck the selection and its effective permissions at the protected operation.
/// Never retry a sharing conflict or wait for a settings writer under a store gate.
pub(crate) fn current_policy_now(context: &RuntimeContext) -> Result<(ModeStamp, Value), SocialError> {
    let scoped = context.without_read_retries();
    let deadline = Instant::now() + crate::conversation_state::SOCIAL_STATE_GATE_WAIT;
    let raw = scoped.load_config_document_now(deadline, None).map_err(|_| config_write_error())?;
    selected_policy_now(&scoped, &raw)
}

fn selected_policy_now(context: &RuntimeContext, raw: &Value) -> Result<(ModeStamp, Value), SocialError> {
    let stamp = mode_stamp_now(context)?;
    let cfg = context.normalized_in_mode(raw, Some(stamp.mode)).map_err(|_| config_write_error())?;
    Ok((stamp, cfg))
}

/// Verify settings and any browser grant outside the social gate. Accept the
/// exact snapshot only if no writer intervened, then hold the gate through use.
pub(crate) fn acquire_wake_policy(
    context: &RuntimeContext,
    immediate: bool,
) -> Result<(Gate, ModeStamp, Value), SocialError> {
    let scoped = context.without_read_retries();
    let now = Instant::now();
    let deadline = now + crate::conversation_state::SOCIAL_STATE_GATE_WAIT;
    while Instant::now() < deadline {
        let (proof, raw) = PolicyRead::begin(&scoped, if immediate { now } else { deadline }, || {
            scoped.load_config_document_now(deadline, None)
                .map_err(|_| config_write_error().into_http())
        }).map_err(SocialError::from_http)?;
        if Instant::now() >= deadline {
            break;
        }
        if let Some(gate) = proof.try_finish(&scoped).map_err(SocialError::from_http)? {
            let (mode, cfg) = selected_policy_now(&scoped, &raw)?;
            return Ok((gate, mode, cfg));
        }
        // Another reader can consume the shared marker. No gate remains
        // held and no wake has been claimed. Discard the entire snapshot.
        if immediate {
            break;
        }
    }
    Err(SocialError::Unavailable("wake policy changed".into()))
}

fn read_mode_stamp(context: &RuntimeContext, wait: std::time::Duration) -> Result<ModeStamp, SocialError> {
    let text = context
        .read_optional_text_for_wait(
            RuntimeArea::Data,
            "mode.json",
            wait,
            std::time::Duration::from_millis(10),
        )
        .map_err(|_| SocialError::Storage("runtime mode is unavailable".to_string()))?;
    validate_mode_text(text.as_deref())
}

pub(crate) fn mode_checked(context: &RuntimeContext) -> Result<Mode, SocialError> {
    Ok(mode_stamp(context)?.mode)
}

enum ExpectedSelection<'a> {
    Active(Mode, &'a str),
    Retired,
}

fn expected_selection(value: &Value) -> Result<ExpectedSelection<'_>, SocialError> {
    let invalid = || SocialError::BadInput("原模式必须包含有效模式与预设，或明确指定修复已停用的模式".into());
    let Some(fields) = value.as_object() else {
        return Err(invalid());
    };
    if fields.len() == 1 && matches!(fields.get("retired"), Some(Value::Bool(true))) {
        return Ok(ExpectedSelection::Retired);
    }
    if fields.len() != 2 {
        return Err(invalid());
    }
    let mode = fields.get("mode").and_then(Value::as_str).and_then(Mode::parse).ok_or_else(invalid)?;
    let preset = fields.get("closedAgentPreset").and_then(Value::as_str).ok_or_else(invalid)?;
    Ok(ExpectedSelection::Active(mode, preset))
}

pub(crate) fn set_mode(
    context: &RuntimeContext,
    raw_mode: &str,
    preset: Option<&Value>,
    expected: Option<&Value>,
) -> Result<Value, SocialError> {
    if crate::mode::is_retired_reserved(raw_mode) {
        return Err(SocialError::BadInput(
            "一代仿真模式 \"reserved\" 已停用并移除，请迁移至 \"mimic\" 或 \"chatonly\""
                .to_string(),
        ));
    }
    let Some(mode) = Mode::parse(raw_mode) else {
        return Err(SocialError::BadInput(
            "无效的运行模式：mode 仅允许设为 chatonly、mimic 或 closed-agent"
                .to_string(),
        ));
    };
    let expected = expected.map(expected_selection).transpose()?;
    if preset.is_some() && matches!(expected, Some(ExpectedSelection::Retired)) {
        return Err(SocialError::BadInput("修复时不能同时修改预设".into()));
    }
    let _restore_gate =
        crate::restore::access_lease(context).map_err(SocialError::Unavailable)?;
    let interaction_gate = crate::closed_agent::lock(context).map_err(SocialError::Unavailable)?;
    drain_pending_before_mutation(context, &interaction_gate)?;
    set_mode_isolated_locked(context, mode, preset, expected)
}

fn set_mode_isolated_locked(
    context: &RuntimeContext,
    mode: Mode,
    preset: Option<&Value>,
    expected: Option<ExpectedSelection<'_>>,
) -> Result<Value, SocialError> {
    use crate::runtime::ModePublication;

    let existing = context
        .read_optional_text(RuntimeArea::Data, "mode.json")
        .map_err(|_| SocialError::Unavailable("runtime mode is unavailable".to_string()))?;
    let (existing_mode, existing_preset, mut revision, mut reminder_retirement) =
        stored_selection(existing.as_deref())?;
    // The interaction lock serializes mode writers. Compare the stored preset even
    // while inactive, before rotating tokens, retiring sessions or pausing reminders.
    if expected.is_some_and(|prior| match prior {
        ExpectedSelection::Active(original, preset) => existing_mode != Some(original) || existing_preset != preset,
        ExpectedSelection::Retired => existing_mode.is_some(),
    }) {
        return Err(SocialError::Conflict("运行模式或预设已变更，请刷新后重试".into()));
    }
    let preset_str = match preset {
        Some(v) => match v {
            Value::Null => String::new(),
            Value::Bool(b) => b.to_string(),
            Value::Number(n) => n.to_string(),
            Value::String(s) => s.clone(),
            _ => String::new(),
        },
        None => existing_preset.clone(),
    };
    let changed = existing_mode != Some(mode)
        || (mode == Mode::ClosedAgent && existing_preset != preset_str);
    if changed {
        revision = crate::turn_ledger::mint_id("mode-");
        if !mode.supports_reminders() {
            reminder_retirement = Some(revision.clone());
        }
    }
    let mut next = json!({
        "mode": mode,
        "closedAgentPreset": preset_str,
        "revision": revision,
    });
    // Keep the last retirement through a return to mimic and equivalent saves.
    // This fences the old queue at publication even if schedule.json is busy.
    if let Some(retirement) = &reminder_retirement {
        next["reminderRetirement"] = json!(retirement);
    }
    let contents = serde_json::to_vec_pretty(&next)
        .map_err(|e| SocialError::Storage(format!("序列化失败：{e}")))?;
    let raw = context
        .load_config_document()
        .map_err(|error| {
            SocialError::Unavailable(
                match error {
                    crate::runtime::ConfigReadError::Invalid => "runtime config is invalid",
                    crate::runtime::ConfigReadError::Unavailable(message) => message,
                }
                .to_string(),
            )
        })?;
    let old_mode = existing_mode.unwrap_or(Mode::Mimic);
    let before_cfg = context
        .normalized_in_mode(&raw, Some(old_mode))
        .map_err(|e| SocialError::Unavailable(e.to_string()))?;
    let after_cfg = context
        .normalized_in_mode(&raw, Some(mode))
        .map_err(|e| SocialError::Unavailable(e.to_string()))?;
    // An inactive preset edit also publishes mode.json and must recheck authority.
    let config_gate = acquire_gate(context)?;
    let affinity_sync = if changed {
        crate::config_tx::AffinityScopeSync::prepare_for_modes(
            context,
            &after_cfg,
            old_mode,
            mode,
            &before_cfg,
            &after_cfg,
            &[],
        )
        .map_err(SocialError::Unavailable)?
    } else {
        None
    };
    let social_bytes = if changed {
        let mut doc = read_console_document(context)
            .and_then(SocialDocument::from_value)
            .map_err(SocialError::from_http)?;
        // A missing session is valid. An unreadable inventory must block publication.
        sessions_for(context, &doc).map_err(SocialError::Unavailable)?;
        doc.rotate_all_tokens();
        Some(
            crate::conversation_state::console_document_bytes(&doc.into_value())
                .map_err(SocialError::Storage)?,
        )
    } else {
        None
    };
    // Never surrender transport authority between retiring the old generation
    // and publishing its replacement. Contention must leave the inbox intact.
    let authority = context.try_authority_gate().map_err(SocialError::Unavailable)?;
    let staged = authority
        .stage_mode_once(&contents)
        .map_err(|_| SocialError::Unavailable("runtime mode is unavailable".into()))?;
    if let Some(sync) = &affinity_sync {
        sync.mark_revoking_before_publish().map_err(SocialError::Unavailable)?;
    }
    let mut publication = ModePublication::NotReplaced;
    let write_mode = || {
        publication = staged.publish();
        match publication {
            ModePublication::Confirmed | ModePublication::ConfirmedAfterError => Ok(()),
            ModePublication::NotReplaced if changed => {
                Err("runtime mode was not saved after session retirement".to_string())
            }
            ModePublication::NotReplaced => Err("runtime mode is unavailable".to_string()),
            ModePublication::Unverified => Err("runtime mode change could not be verified".to_string()),
        }
    };
    let published = if let Some(bytes) = social_bytes {
        crate::inbound::Journal::publish_mode_change(context, now_ms(), || {
            authority.write_social_once(&config_gate, &bytes)?;
            write_mode()
        })
    } else {
        write_mode()
    }.map_err(SocialError::Unavailable);
    drop(authority);

    // A late inbox error cannot undo publication. A replacement that we cannot
    // verify must never re-enable either the old or the requested permissions.
    let affinity_result = if let Some(sync) = affinity_sync {
        match publication {
            ModePublication::Confirmed | ModePublication::ConfirmedAfterError => {
                sync.mark_readmitted_after_publish()
            }
            ModePublication::NotReplaced => sync.rollback_revoking(),
            ModePublication::Unverified => Ok(()),
        }
    } else {
        Ok(())
    };
    drop(config_gate);
    // The outer interaction lock still serializes mode and pause changes. Settle
    // reminders independently even if Affinity or the final inbox commit failed.
    if changed && matches!(publication, ModePublication::Confirmed | ModePublication::ConfirmedAfterError) {
        let selection = ModeStamp {
            mode,
            closed_agent_preset: preset_str.clone(),
            revision,
            reminder_retirement,
        };
        let reminders = crate::schedule::ScheduleStore::new(context).settle_mode(&selection);
        if reminders.is_err() || affinity_result.is_err() || published.is_err() {
            return Err(SocialError::Unavailable(
                "runtime mode changed but local settlement is incomplete".into(),
            ));
        }
    }
    if let Err(error) = published {
        return Err(if affinity_result.is_err() {
            error.with_suffix(" (mode permission repair is incomplete)")
        } else {
            error
        });
    }
    if publication == ModePublication::ConfirmedAfterError {
        return Err(SocialError::Unavailable(
            "runtime mode changed but its acknowledgement was incomplete".into(),
        ));
    }
    crate::safe_println!("[console] 选定运行环境的模式已设置为 {mode}");
    Ok(json!({
        "ok": true,
        "mode": mode,
        "closedAgentPreset": preset_str,
    }))
}

/// Startup and periodic callers already have a shared restore lease. Never
/// replay an earlier selection or wait for a concurrent mode/pause writer.
pub(crate) fn recover_reminders_under_restore(context: &RuntimeContext) {
    let repair = || -> Result<(), String> {
        if !crate::schedule::ScheduleStore::exists(context).map_err(|e| e.message())? {
            return Ok(());
        }
        let Some(_interaction) = crate::closed_agent::try_lock(context)? else {
            return Ok(());
        };
        let current = mode_stamp_now(context)?;
        crate::schedule::ScheduleStore::new(context)
            .settle_mode(&current)
            .map_err(|e| e.message())
    };
    if repair().is_err() {
        crate::safe_eprintln!("[schedule] mode settlement pending");
    }
}

fn default_role_state() -> Value {
    json!({ "role": null, "mode": "active" })
}

fn parse_role_state(text: Option<&str>) -> Result<Value, SocialError> {
    let Some(text) = text else {
        return Ok(default_role_state());
    };
    let invalid = || SocialError::Unavailable("runtime role state is invalid".to_string());
    let state: Value = serde_json::from_str(text).map_err(|_| invalid())?;
    if !matches!(
        state.get("mode").and_then(Value::as_str),
        Some("active" | "silent")
    ) || !matches!(state.get("role"), None | Some(Value::Null | Value::String(_)))
    {
        return Err(invalid());
    }
    Ok(state)
}

pub(crate) fn role_state(context: &RuntimeContext) -> Result<Value, SocialError> {
    let text = context
        .read_optional_text(RuntimeArea::Data, "current-role.json")
        .map_err(|_| SocialError::Unavailable("runtime role state is unavailable".to_string()))?;
    parse_role_state(text.as_deref())
}

fn role_state_once(context: &RuntimeContext) -> Result<Value, SocialError> {
    let text = context
        .read_optional_text_for_wait(
            RuntimeArea::Data,
            "current-role.json",
            std::time::Duration::ZERO,
            std::time::Duration::ZERO,
        )
        .map_err(|_| SocialError::Unavailable("runtime role state is unavailable".to_string()))?;
    parse_role_state(text.as_deref())
}

pub(crate) fn set_role_mode(
    context: &RuntimeContext,
    mode: &str,
    expected: Option<&str>,
) -> Result<(), SocialError> {
    let _gate = acquire_gate(context)?;
    let state = role_state_once(context)?;
    let current = state.get("mode").and_then(Value::as_str);
    if expected.is_some_and(|prior| Some(prior) != current) {
        return Err(SocialError::Conflict(
            "静默状态已变更，请刷新后再操作".to_string(),
        ));
    }
    let role = state.get("role").and_then(Value::as_str);
    write_role_state(context, role, mode)
}

pub(crate) fn set_paused(
    context: &RuntimeContext,
    paused: bool,
    expected: Option<bool>,
) -> Result<(), SocialError> {
    // Mode switches also reconcile reminders. Keep their outer lock through
    // that work, but release the social writer before opening the schedule.
    let _restore_gate = crate::restore::writer_gate_shared(context)
        .map_err(SocialError::Unavailable)?;
    let _interaction = crate::closed_agent::lock(context).map_err(SocialError::Unavailable)?;
    ConversationState::for_runtime(context)
        .update_document(|doc| {
            let current = doc.verified_pause()?;
            if expected.is_some_and(|prior| prior != current) {
                return Err((409, "暂停状态已变更，请刷新后再操作".to_string()));
            }
            doc.set_paused(paused);
            Ok(())
        })
        .map_err(SocialError::from_http)?;

    let schedule = crate::schedule::ScheduleStore::new(context);
    if paused {
        schedule
            .pause_active_by_mode()
            .map_err(|e| SocialError::from_http((e.status(), e.message())))?;
    } else if mode_checked(context)?.supports_reminders() {
        schedule
            .resume_mode_paused()
            .map_err(|e| SocialError::from_http((e.status(), e.message())))?;
    }
    Ok(())
}

pub(crate) fn write_role_state(
    context: &RuntimeContext,
    role: Option<&str>,
    role_mode: &str,
) -> Result<(), SocialError> {
    let value = json!({ "role": role, "mode": role_mode });
    let text = serde_json::to_string_pretty(&value)
        .map_err(|e| SocialError::Storage(format!("序列化失败：{e}")))?;
    context.write_role_once(text.as_bytes()).map_err(SocialError::Unavailable)
}

/// Silent mode blocks every non-owner send (`shouldBlockSilentReply`).
pub(crate) fn silent_blocks_send(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
) -> Result<bool, SocialError> {
    let state = role_state(context)?;
    let is_owner = crate::config::owner_id(cfg).is_some_and(|id| id.matches_conversation(key));
    Ok(state.get("mode").and_then(Value::as_str) == Some("silent") && !is_owner)
}

// ── Token & generation authority ─────────────────────────────────────────────────────────────────

pub(crate) fn live_sessions(context: &RuntimeContext) -> Result<BTreeMap<String, String>, String> {
    let doc = ConversationState::for_runtime(context)
        .read_document()
        .map_err(|(_, message)| message)?;
    crate::harness::store::Store::live_sessions(context, doc.session_generations()?)
}

fn sessions_for(
    context: &RuntimeContext,
    doc: &SocialDocument,
) -> Result<BTreeMap<String, String>, String> {
    crate::harness::store::Store::live_sessions_once(context, doc.session_generations()?)
}

pub(crate) fn token(context: &RuntimeContext, key: &str) -> Result<Option<String>, SocialError> {
    read_agent_token(context, key).map_err(SocialError::Storage)
}

pub(crate) fn generation(token_value: &str) -> String {
    token_epoch(token_value)
}

pub(crate) fn ensure_or_rotate(
    context: &RuntimeContext,
    key: &str,
    rotate: bool,
) -> Result<String, SocialError> {
    ensure_or_rotate_admitted(context, key, rotate, None, None)
}

/// Ensure or rotate `key`'s agent token atomically under `locks/social-v2.lock`. When `admission`
/// is supplied, validate mode, reset epoch, and zero-wait ledger reset count before creating or
/// mutating `social-v2.json`.
pub(crate) fn ensure_or_rotate_admitted(
    context: &RuntimeContext,
    key: &str,
    rotate: bool,
    admission: Option<&Admission>,
    expected_token: Option<&Option<String>>,
) -> Result<String, SocialError> {
    if admission.is_none() && expected_token.is_none() {
        return ensure_or_rotate_agent_token(context, key, rotate).map_err(SocialError::Storage);
    }
    let mut entered = false;
    crate::conversation_state::retry_pending_read_outside_gate(context, || {
        entered = false;
        let mut transient = false;
        let result = ConversationState::for_runtime(context).update_document(|doc| {
            entered = true;
            if let Some(adm) = admission {
                let current_mode = mode_stamp_now(context).map_err(|e| (503, e.to_string()))?;
                if current_mode != adm.mode {
                    return Err((409, "模式已切换".to_string()));
                }
                if doc.reset_epoch().as_str().unwrap_or("") != adm.reset_epoch {
                    return Err((409, "会话已全局重置".to_string()));
                }
                let reset_count = crate::turn_ledger::try_reset_count(context, key)
                    .map_err(|e| (503, e))? as u64;
                if reset_count != adm.reset_count {
                    return Err((409, "会话已被重置或授权变更".to_string()));
                }
            }
            if let Some(expected) = expected_token {
                let current = doc.conversation(key).and_then(|c| c.token().map(str::to_owned));
                if current != *expected {
                    return Err((409, "会话已被替换".to_string()));
                }
            }
            let mut conv = doc.conversation_or_new_default(context, key)?;
            let token = if rotate {
                if let Some(rotating_epoch) = conv.generation() {
                    crate::conversation_state::apply_token_rotation_for_repair(
                        context,
                        key,
                        &mut conv,
                        &rotating_epoch,
                        None,
                    )
                    .map_err(|error| {
                        transient = error.is_transient();
                        (503, error.message())
                    })?
                } else {
                    conv.rotate_token()
                }
            } else {
                conv.ensure_token()
            };
            doc.set_conversation(key, conv);
            Ok(token)
        });
        result.map_err(|error| (transient, error))
    })
    .map_err(|error| {
        if expected_token.is_some() && !entered {
            // No mutation ran. A later retry must still use the original generation.
            SocialError::Unavailable("会话检查未完成".into())
        } else {
            SocialError::from_http(error)
        }
    })
}

pub(crate) use crate::conversation_state::wake_repair_marker;

/// Atomically rotate `key`'s token under the conversation-state write lock only when its current
/// token still belongs to one of `epochs`, leaving any replacement token and queued work untouched.
pub(crate) fn rotate_if_epoch(
    context: &RuntimeContext,
    key: &str,
    epochs: &[String],
) -> Result<(), SocialError> {
    rotate_if_epoch_inner(context, key, epochs, None)
}

pub(crate) fn rotate_if_epoch_for_repair(
    context: &RuntimeContext,
    key: &str,
    epochs: &[String],
    turn_id: &str,
) -> Result<(), SocialError> {
    rotate_if_epoch_inner(context, key, epochs, Some(turn_id))
}

fn rotate_if_epoch_inner(
    context: &RuntimeContext,
    key: &str,
    epochs: &[String],
    repair_turn_id: Option<&str>,
) -> Result<(), SocialError> {
    crate::conversation_state::retry_pending_read_outside_gate(context, || {
        let mut transient = false;
        let result = ConversationState::for_runtime(context).update_existing(key, |conv| {
            if let Some(rotating_epoch) = conv
                .token()
                .map(token_epoch)
                .filter(|ep| epochs.iter().any(|target| target == ep))
            {
                crate::conversation_state::apply_token_rotation_for_repair(
                    context,
                    key,
                    conv,
                    &rotating_epoch,
                    repair_turn_id,
                )
                .map_err(|error| {
                    transient = error.is_transient();
                    (503, error.message())
                })?;
            }
            Ok(())
        });
        result.map_err(|error| (transient, error))
    })
    .map(|_| ())
    .map_err(|(_, message)| SocialError::Storage(message))
}

pub(crate) fn revoke_if_current(
    context: &RuntimeContext,
    key: &str,
    current_token: &str,
) -> Result<Option<String>, SocialError> {
    revoke_agent_token_if_current(context, key, current_token).map_err(SocialError::Storage)
}

pub(crate) fn revoke_if_current_for_repair(
    context: &RuntimeContext,
    key: &str,
    current_token: &str,
    repair_turn_id: Option<&str>,
) -> Result<Option<String>, SocialError> {
    crate::conversation_state::revoke_agent_token_if_current_for_repair(
        context,
        key,
        current_token,
        repair_turn_id,
    )
    .map_err(SocialError::Storage)
}

pub(crate) fn revoke(
    context: &RuntimeContext,
    key: &str,
    expected_token: &str,
) -> Result<Option<String>, SocialError> {
    revoke_if_current(context, key, expected_token).map(|token| token.as_deref().map(generation))
}

pub(crate) fn holds_token(
    context: &RuntimeContext,
    key: &str,
    candidate: &str,
) -> Result<bool, SocialError> {
    let live = token(context, key)?;
    Ok(
        !candidate.is_empty()
            && matches!(live, Some(current) if credential_eq(&current, candidate)),
    )
}

pub(crate) fn owner_holds_token(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    candidate: &str,
) -> Result<bool, SocialError> {
    let holds = holds_token(context, key, candidate)?;
    Ok(holds && owner_conversation(cfg).as_deref() == Some(key))
}

pub(crate) fn token_matches_doc(
    doc: &crate::conversation_state::SocialDocument,
    key: &str,
    candidate: &str,
) -> bool {
    if candidate.is_empty() {
        return false;
    }
    let canonical = canonical_key(key);
    let lookup_key = canonical.as_deref().unwrap_or(key);
    doc.conversation(lookup_key)
        .is_some_and(|conv| conv.matches_token(candidate))
}

pub(crate) fn token_ok(
    context: &RuntimeContext,
    key: &str,
    candidate: &str,
) -> Result<bool, SocialError> {
    if candidate.is_empty() {
        return Ok(false);
    }
    let doc = ConversationState::for_runtime(context)
        .read_document()
        .map_err(SocialError::from_http)?;
    Ok(token_matches_doc(&doc, key, candidate))
}

pub(crate) fn authorize_read(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    agent_token: &str,
) -> Result<String, SocialError> {
    let key = js_trim(key).to_string();
    let agent_token = js_trim(agent_token).to_string();
    let Some((_, id)) = key_parts(&key) else {
        return Err(SocialError::BadInput(KEY_FORMAT_ERROR.to_string()));
    };
    if agent_token.is_empty() || !token_ok(context, &key, &agent_token)? {
        return Err(SocialError::Forbidden(if agent_token.is_empty() {
            "缺少对话令牌；当前模式已关闭无令牌旧读接口，请改调携带令牌的 v2 只读工具".to_string()
        } else {
            "agent token 无效".to_string()
        }));
    }
    let current_mode = mode_checked(context)?;
    if !positive_id(id) || !participation_admitted(cfg, current_mode, &key) {
        return Err(SocialError::Forbidden(
            "当前运行模式下无权查看此会话".to_string(),
        ));
    }
    Ok(key)
}

// ── Selected config writes & engine-choice import ────────────────────────────────────────────────

pub(crate) fn raw_config_for_write(context: &RuntimeContext) -> Result<Value, SocialError> {
    let value = raw_config_object(context)?;
    let effective = context
        .overlay_config_checked(value.clone())
        .map_err(SocialError::Unavailable)?;
    crate::config::canonical_config(&effective)
        .map_err(|_| SocialError::Unavailable("runtime config is invalid".to_string()))?;
    Ok(value)
}

pub(crate) fn raw_config_object(context: &RuntimeContext) -> Result<Value, SocialError> {
    let text = context
        .read_text(RuntimeArea::Config, "config.json")
        .map_err(|_| SocialError::Unavailable("runtime config is unavailable".to_string()))?;
    let value: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .map_err(|_| SocialError::Unavailable("runtime config is invalid".to_string()))?;
    if !value.is_object() {
        return Err(SocialError::Unavailable(
            "runtime config is invalid".to_string(),
        ));
    }
    Ok(value)
}

// ── Wait policy & turn observation helpers ───────────────────────────────────────────────────────

pub(crate) struct WaitPolicy {
    pub window_ms: i64,
    pub max_ms: i64,
    pub max_per_turn: u64,
}

fn wait_section(cfg: &Value) -> Value {
    cfg.get("socialV2")
        .and_then(|s| s.get("wait"))
        .cloned()
        .unwrap_or_else(|| json!({}))
}

pub(crate) fn wait_policy(cfg: &Value) -> WaitPolicy {
    let section = wait_section(cfg);
    let duration = |name: &str, default: i64| {
        section
            .get(name)
            .and_then(Value::as_i64)
            .filter(|n| (1..=120_000).contains(n))
            .unwrap_or(default)
    };
    WaitPolicy {
        window_ms: duration("batchWindowMs", 8_000),
        max_ms: crate::settings::wake_timing::WAIT_BATCH_MAX.integer(cfg),
        max_per_turn: section
            .get("maxPerTurn")
            .and_then(Value::as_u64)
            .filter(|n| (1..=9_007_199_254_740_991).contains(n))
            .unwrap_or(4),
    }
}

pub(crate) fn turn_send_cap(cfg: &Value) -> u64 {
    crate::settings::send::TURN_MAX.integer(cfg) as u64
}

pub(crate) fn reserved2_deadline(
    deadline: i64,
    cap: i64,
    ceiling: i64,
    start: i64,
    conv: &Value,
) -> i64 {
    let engaged_at = crate::conversation_state::Conversation::from_value(conv)
        .map(|c| c.wake_lifecycle().engaged_at())
        .unwrap_or_else(|| conv["engagedAt"].as_i64().unwrap_or(0));
    crate::wake_sm::effective_turn_deadline(deadline, cap, ceiling, start, engaged_at)
}

fn wait_number(wait_cfg: &Value, key: &str, default: i64) -> i64 {
    wait_cfg
        .get(key)
        .and_then(Value::as_i64)
        .filter(|n| *n != 0)
        .unwrap_or(default)
}

fn wait_timeout_bounds(cfg: &Value) -> (i64, i64) {
    use crate::settings::wake_timing::{WAIT_MAX, WAIT_MIN};
    let min_ms = WAIT_MIN.integer(cfg).max(100);
    (min_ms, WAIT_MAX.integer(cfg).max(min_ms))
}

struct WaitBounds {
    min_quiet_after_new: i64,
    max_quiet_ms: i64,
}

fn wait_bounds(cfg: &Value) -> WaitBounds {
    let (_, max_ms) = wait_timeout_bounds(cfg);
    let min_quiet_after_new = crate::settings::wake_timing::WAIT_QUIET.integer(cfg);
    WaitBounds {
        min_quiet_after_new,
        max_quiet_ms: min_quiet_after_new.max((120_000i64).min(max_ms)),
    }
}

pub(crate) fn wait_timeout_range(cfg: &Value) -> (i64, i64) {
    wait_timeout_bounds(cfg)
}

pub(crate) fn wait_quiet_bounds(cfg: &Value) -> (i64, i64) {
    let bounds = wait_bounds(cfg);
    (bounds.min_quiet_after_new, bounds.max_quiet_ms)
}

pub(crate) fn wait_client_timeout_ms(cfg: &Value, args: &Value) -> u64 {
    let section = wait_section(cfg);
    let (min_ms, max_ms) = wait_timeout_bounds(cfg);
    let raw_timeout = match args.get("timeoutMs") {
        Some(v) => js_finite_number(v).unwrap_or(f64::NAN),
        None => f64::NAN,
    };
    let default_ms = wait_number(&section, "defaultMs", 30_000) as f64;
    let base = if raw_timeout.is_finite() {
        raw_timeout
    } else {
        default_ms
    };
    let timeout = if base.is_finite() {
        (base + 0.5).floor() as i64
    } else {
        0
    }
    .max(min_ms)
    .min(max_ms);
    let observation = crate::wake::pre_sleep_wait_ms(cfg);
    timeout
        .max(observation)
        .saturating_add(wait_policy(cfg).max_ms)
        .saturating_add(20_000)
        .clamp(1_000, 725_000) as u64
}

pub(crate) fn wait_max_quiet_ms(cfg: &Value) -> i64 {
    wait_bounds(cfg).max_quiet_ms.max(wait_policy(cfg).max_ms)
}

pub(crate) fn wait_console_generation() -> &'static str {
    static GENERATION: OnceLock<String> = OnceLock::new();
    GENERATION
        .get_or_init(|| crate::turn_ledger::mint_id("console-"))
        .as_str()
}

pub(crate) fn wait_live_path(console: &str, request: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(format!("{console}:{request}").as_bytes());
    format!("locks/observation-wait-{digest:x}.lock")
}

#[cfg(test)]
pub(crate) fn hold_test_observation_wait(
    context: &RuntimeContext,
    key: &str,
    agent_token: &str,
    turn: &str,
) -> std::fs::File {
    let console = wait_console_generation();
    let request = crate::turn_ledger::mint_id("wait-");
    let lock = context
        .open_locked_file(RuntimeArea::Data, &wait_live_path(console, &request))
        .unwrap();
    ConversationState::for_runtime(context)
        .update(key, |conv| {
            conv.set_field(
                "activeWait",
                json!({
                    "id": request,
                    "console": console,
                    "turn": turn,
                    "purpose": "messages",
                    "epoch": token_epoch(agent_token),
                }),
            );
            Ok(())
        })
        .unwrap();
    lock
}

pub(crate) fn observation_wait_turn(
    context: &RuntimeContext,
    key: &str,
) -> Result<Option<String>, SocialError> {
    let conv = ConversationState::for_runtime(context)
        .read(key)
        .map_err(SocialError::from_http)?
        .unwrap_or_default();
    probe_observation_wait(context, &conv)
}

fn probe_observation_wait(
    context: &RuntimeContext,
    conv: &Conversation,
) -> Result<Option<String>, SocialError> {
    let Some(pending) = conv.field("activeWait") else {
        return Ok(None);
    };
    let epoch = conv
        .token()
        .map(token_epoch)
        .unwrap_or_else(|| token_epoch(""));
    if pending["purpose"] != "messages" || pending["epoch"] != epoch {
        return Ok(None);
    }
    let (Some(console), Some(request), Some(turn)) = (
        pending["console"].as_str(),
        pending["id"].as_str(),
        pending["turn"].as_str(),
    ) else {
        return Ok(None);
    };
    let relative = wait_live_path(console, request);
    let path = context
        .resolve_path(RuntimeArea::Data, &relative, PathIntent::ReadOptionalFile)
        .map_err(|e| SocialError::Unavailable(e.to_string()))?;
    if !path.is_file() {
        return Ok(None);
    }
    match context.open_locked_file(RuntimeArea::Data, &relative) {
        Err(error) if error == "runtime file is already locked" => Ok(Some(turn.to_string())),
        Ok(_) => Ok(None),
        Err(error) => Err(SocialError::Unavailable(error)),
    }
}

/// The cap poll may race the console committing and retiring a messages
/// wait. Accept the live witness or its exact crossing of this turn's cap.
pub(crate) fn observation_at_cap(
    context: &RuntimeContext,
    key: &str,
    turn: &str,
    budget: Option<crate::pipeline::Reserved2Budget>,
) -> bool {
    check_observation_at_cap(context, key, turn, budget).unwrap_or_else(|_| {
        crate::safe_eprintln!("[wait] unable to verify observation at the turn deadline");
        false
    })
}

fn check_observation_at_cap(
    context: &RuntimeContext,
    key: &str,
    turn: &str,
    budget: Option<crate::pipeline::Reserved2Budget>,
) -> Result<bool, SocialError> {
    let live = observation_wait_turn(context, key);
    match &live {
        Ok(Some(current)) => return Ok(current == turn),
        Ok(None) if budget.is_none() => return Ok(false),
        _ => {}
    }
    // The first probe can fail while the console retires the witness file or
    // publishes its result. Read the current projection before classifying the
    // cap, even when that probe returned an error.
    let Some(conv) = ConversationState::for_runtime(context)
        .read(key)
        .map_err(SocialError::from_http)?
    else {
        return live.map(|_| false);
    };
    if let (Some(budget), Some(token), Some(wait)) =
        (budget, conv.token(), conv.field("waitBudget"))
    {
        let epoch = token_epoch(token);
        let same_wait = conv.field("activeWait").is_none_or(|pending| {
            pending["purpose"] == "messages" && pending["epoch"] == epoch && pending["turn"] == turn
        });
        if same_wait
            && conv.wake_lifecycle().turn_budget_ended() == Some(turn)
            && wait["scope"] == format!("{epoch}:{turn}")
            && wait["observationDeadline"].as_i64() == Some(budget.deadline_for(&conv.to_value()))
        {
            return Ok(true);
        }
    }
    // A fresh live witness can resolve a transient read or lease-probe error.
    // Preserve unresolved errors so the caller still warns and fails closed.
    if let Err(error) = live {
        return match probe_observation_wait(context, &conv)? {
            Some(current) => Ok(current == turn),
            None => Err(error),
        };
    }
    Ok(false)
}

pub(crate) fn turn_budget_ended(context: &RuntimeContext, key: &str, turn: &str) -> bool {
    ConversationState::for_runtime(context)
        .read(key)
        .ok()
        .flatten()
        .is_some_and(|c| c.wake_lifecycle().turn_budget_ended() == Some(turn))
}

pub(crate) fn turn_wait_limit_reached(
    context: &RuntimeContext,
    key: &str,
    turn: &str,
    token: &str,
) -> bool {
    let scope = format!("{}:{turn}", token_epoch(token));
    ConversationState::for_runtime(context)
        .read(key)
        .ok()
        .flatten()
        .is_some_and(|conv| {
            let budget = conv.field("waitBudget");
            let stored_max = budget.and_then(|b| b.get("max")).and_then(Value::as_u64);
            let live_max = context
                .load_config()
                .ok()
                .map(|cfg| wait_policy(&cfg).max_per_turn);
            let effective_max = match (stored_max, live_max) {
                (Some(s), Some(l)) => Some(s.min(l)),
                (a, b) => a.or(b),
            };
            conv.token() == Some(token)
                && budget.and_then(|b| b.get("scope")).and_then(Value::as_str)
                    == Some(scope.as_str())
                && effective_max.is_some_and(|max| {
                    budget
                        .and_then(|b| b.get("used"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0)
                        >= max
                })
        })
}

/// Replace a consumed finite deadline using the configured sleep range.
pub(crate) fn rearm_observation_sleep(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    token: &str,
    now: i64,
) -> Result<(), String> {
    let store = crate::wake_sm::RuntimeWakeStore::new(context);
    crate::wake_sm::finish_observation_sleep(&store, cfg, key, token, now, rand01())
}

/// Repair an interrupted `reserved2` conversation's wake config when neither the model nor an
/// operator wrote a newer configuration: if `infinite` is `false` and its finite `sleepUntil` was
/// consumed or invalid, restore a still-future deadline or draw a fresh default sleep; only repair
/// corrupted non-boolean `infinite` plans via `wake::ensure_wakeable`, never operator-cancelled
/// `infinite: true` plans.
#[cfg(test)]
pub(crate) fn rearm_interrupted_reserved2_wake(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    wake_claim: Option<&Value>,
    max_confirmed_at: Option<i64>,
    max_live_wake_at: Option<i64>,
) -> Result<(), String> {
    rearm_interrupted_reserved2_wake_for_token(
        context,
        cfg,
        key,
        wake_claim,
        max_confirmed_at,
        max_live_wake_at,
        None,
    )
}

pub(crate) fn rearm_interrupted_reserved2_wake_for_token(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    wake_claim: Option<&Value>,
    max_confirmed_at: Option<i64>,
    max_live_wake_at: Option<i64>,
    expected_token: Option<&str>,
) -> Result<(), String> {
    rearm_interrupted_reserved2_wake_checked(
        context,
        cfg,
        key,
        wake_claim,
        max_confirmed_at,
        max_live_wake_at,
        expected_token,
        None,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn rearm_interrupted_reserved2_wake_checked(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    wake_claim: Option<&Value>,
    max_confirmed_at: Option<i64>,
    max_live_wake_at: Option<i64>,
    expected_token: Option<&str>,
    expected_repair_marker: Option<&str>,
    allow_future_restore: bool,
) -> Result<(), String> {
    if !mimic_admitted(cfg, key) {
        return Ok(());
    }
    let store = crate::wake_sm::RuntimeWakeStore::new(context);
    crate::wake_sm::rearm_interrupted_wake(
        &store,
        key,
        wake_claim,
        max_confirmed_at,
        max_live_wake_at,
        expected_token,
        expected_repair_marker,
        allow_future_restore,
        now_ms(),
        rand01(),
    )
}

// ── Conversation lifecycle, wake bookkeeping & resets ────────────────────────────────────────────

#[cfg(test)]
pub(crate) fn record_reserved2_incoming(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    event_key: &str,
    message: Value,
) -> Result<i64, SocialError> {
    record_mimic_incoming(context, cfg, &mode_stamp(context)?, key, event_key, message, None)?
        .ok_or_else(|| SocialError::Conflict("fixture mode changed".to_string()))
}

#[cfg(test)]
thread_local! {
    static AFTER_INBOUND_CREDENTIALS_READ: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn after_inbound_credentials_read() {
    let hook = AFTER_INBOUND_CREDENTIALS_READ.with(|slot| slot.borrow_mut().take());
    if let Some(hook) = hook {
        hook();
    }
}

/// Read redaction material and the learning revision outside the social gate.
/// Keep a denial through every retry. The returned gate approves publication
/// of the same policy and credentials read, including the original admission.
fn inbound_credentials(
    context: &RuntimeContext,
    key: &str,
    mode: Mode,
    admission: Option<&Admission>,
) -> Result<Option<(crate::harness::store::verbatim::Credentials, Gate)>, SocialError> {
    use crate::harness::store::verbatim::Credentials;
    let deadline = Instant::now() + crate::conversation_state::SOCIAL_STATE_GATE_WAIT;
    let mut captured = admission.and_then(|adm| adm.learning_revision);
    loop {
        if Instant::now() >= deadline {
            return Err(SocialError::Unavailable("inbound policy approval timed out".into()));
        }
        let (policy, raw) = PolicyRead::begin(context, deadline, || {
            context.load_config_document_within(deadline).map_err(|_| (503, "runtime config is unavailable".into()))
        })
        .map_err(SocialError::from_http)?;
        let cfg = context.without_read_retries().normalized_in_mode(&raw, Some(mode))
            .map_err(|error| SocialError::Unavailable(error.to_string()))?;
        let (credentials, grant) = Credentials::admission(context, key, &cfg, &raw, deadline, captured)
            .map_err(SocialError::Unavailable)?;
        captured = grant;
        #[cfg(test)]
        after_inbound_credentials_read();
        if Instant::now() >= deadline {
            return Err(SocialError::Unavailable("inbound policy approval timed out".into()));
        }
        // Quote or speech processing may outlive the participation grant. Use the verified
        // settings snapshot here, before either history or social state can be created.
        let admitted = participation_admitted(&cfg, mode, key);
        if let Some(gate) = policy.try_finish(context).map_err(SocialError::from_http)? {
            return Ok(admitted.then_some((credentials, gate)));
        }
    }
}

/// Chat-only messages share the sequence with mimic but never enter its unread queue.
#[allow(clippy::too_many_arguments)]
pub(crate) fn record_chat_incoming_admitted(
    context: &RuntimeContext,
    initialize_with: Option<&Value>,
    expected: &ModeStamp,
    admission: Option<&Admission>,
    key: &str,
    entry: crate::harness::store::verbatim::Entry<'_>,
) -> Result<bool, SocialError> {
    use crate::harness::store::verbatim;
    let Some((credentials, gate)) = inbound_credentials(context, key, expected.mode, admission)? else {
        return Ok(false);
    };
    if expected.mode != Mode::ChatOnly || &mode_stamp_now(context)? != expected {
        return Ok(false);
    }
    let state = ConversationState::for_runtime(context);
    let doc = state
        .read_optional_document()
        .map_err(SocialError::from_http)?;
    if let Some(adm) = admission {
        if &adm.mode != expected
            || doc.reset_epoch().as_str().unwrap_or("") != adm.reset_epoch
            || crate::turn_ledger::try_reset_count(context, key).map_err(SocialError::Unavailable)?
                as u64
                != adm.reset_count
        {
            return Ok(false);
        }
    }
    let conv = doc.conversation(key);
    let floor = conv
        .as_ref()
        .map(verbatim::projection_floor)
        .unwrap_or_default();
    if verbatim::record(context, key, floor, &credentials, entry)
        .map_err(SocialError::Unavailable)?
        .is_none()
    {
        return Ok(false);
    }
    if let Some(cfg) = initialize_with.filter(|_| conv.is_none()) {
        state
            .update_or_init_locked(&gate, cfg, key, |_| Ok(()))
            .map_err(SocialError::from_http)?;
    }
    Ok(true)
}

/// A mode switch rotates tokens and publishes the new selection under the
/// social gate. Refuse stale ingress before creating even an empty record.
#[cfg(test)]
pub(crate) fn record_mimic_incoming(
    context: &RuntimeContext,
    cfg: &Value,
    expected: &ModeStamp,
    key: &str,
    event_key: &str,
    message: Value,
    full: Option<(&str, i64)>,
) -> Result<Option<i64>, SocialError> {
    let admission = capture_admission(context, key)?;
    record_mimic_incoming_admitted(context, cfg, expected, Some(&admission), key, event_key, message, full, |_, _| {})
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn record_mimic_incoming_admitted(
    context: &RuntimeContext,
    cfg: &Value,
    expected: &ModeStamp,
    admission: Option<&Admission>,
    key: &str,
    event_key: &str,
    mut message: Value,
    full: Option<(&str, i64)>,
    publish: impl FnOnce(&Value, &str),
) -> Result<Option<i64>, SocialError> {
    use crate::harness::store::verbatim;
    let Some((credentials, gate)) = inbound_credentials(context, key, expected.mode, admission)? else {
        return Ok(None);
    };
    if expected.mode != Mode::Mimic || &mode_stamp_now(context)? != expected {
        return Ok(None);
    }
    let state = ConversationState::for_runtime(context);
    if let Some(adm) = admission {
        let doc = state
            .read_optional_document()
            .map_err(SocialError::from_http)?;
        if &adm.mode != expected
            || doc.reset_epoch().as_str().unwrap_or("") != adm.reset_epoch
            || crate::turn_ledger::try_reset_count(context, key).map_err(SocialError::Unavailable)?
                as u64
                != adm.reset_count
        {
            return Ok(None);
        }
    }
    let mut inserted = None;
    let result = state
        .update_or_init_locked(&gate, cfg, key, |conv| {
            if let Some(seq) = conv
                .field("recentMessages")
                .and_then(Value::as_array)
                .and_then(|a| a.iter().find(|m| m["inboundKey"] == event_key))
                .and_then(|m| m["seq"].as_i64())
            {
                return Ok(Some(seq));
            }
            let floor = verbatim::projection_floor(conv);
            let (text, at_ms) = full.unwrap_or_else(|| {
                (
                    message["fullText"]
                        .as_str()
                        .or_else(|| message["text"].as_str())
                        .unwrap_or_default(),
                    message["time"].as_i64().unwrap_or_default(),
                )
            });
            let Some(seq) = verbatim::record(
                context,
                key,
                floor,
                &credentials,
                verbatim::Entry {
                    identity: &format!("in:{event_key}"),
                    message_id: message["messageId"].as_str(),
                    sender_id: message["userId"].as_str(),
                    sender: message["sender"].as_str().unwrap_or_default(),
                    text,
                    at_ms,
                    direction: "inbound",
                },
            )
            .map_err(|error| (503, error))?
            else {
                return Ok(None);
            };
            if seq <= floor {
                return Ok(Some(seq));
            }
            message["seq"] = json!(seq);
            message["inboundKey"] = json!(event_key);
            if message["isSelf"] != true {
                let sender_uid = crate::chat::scalar_raw(message.get("userId"));
                if key.starts_with("group:") {
                    conv.note_member_seen(&sender_uid, message["time"].as_i64().unwrap_or(0));
                }
                let sender_name = message["sender"].as_str().unwrap_or("").trim();
                let is_poke_other = message["text"]
                    .as_str()
                    .is_some_and(|t| t.starts_with("[拍一拍]"))
                    && message["forYou"] == false;
                let reset_reach_out = if key.starts_with("private:") {
                    let expected = conv
                        .wake_lifecycle()
                        .last_reach_out_target()
                        .map(str::to_string)
                        .or_else(|| key.strip_prefix("private:").map(str::to_string));
                    !is_poke_other
                        && (sender_uid.is_empty()
                            || expected.as_deref() == Some(sender_uid.as_str()))
                } else {
                    let (is_for_you, _) = crate::question::for_you(&message, key);
                    let target_replied = !is_poke_other
                        && conv
                            .wake_lifecycle()
                            .last_reach_out_target()
                            .is_some_and(|t| {
                                (!sender_uid.is_empty() && sender_uid == t)
                                    || (!sender_name.is_empty() && sender_name == t)
                            });
                    is_for_you || target_replied
                };
                if reset_reach_out {
                    conv.wake_lifecycle_mut().set_unanswered_reach_outs(0);
                    conv.wake_lifecycle_mut().set_last_reach_out_target(None);
                }
            }
            conv.set_field("lastUnreadSeq", json!(seq));
            if message["quietNeutral"] != true {
                conv.set_field("lastReplyIncomingAt", message["time"].clone());
            } else if conv.field("lastReplyIncomingAt").is_none() {
                let anchor = conv
                    .field("lastIncomingAt")
                    .filter(|v| v.as_i64().is_some_and(|t| t > 0))
                    .cloned()
                    .unwrap_or_else(|| message["time"].clone());
                conv.set_field("lastReplyIncomingAt", anchor);
            }
            let urgent = message["isOwner"] == true || message["atSelf"] == true;
            if message["quietNeutral"] != true || urgent {
                conv.set_field("lastReplyUrgent", json!(urgent));
            }
            conv.set_field("lastIncomingAt", message["time"].clone());
            conv.wake_lifecycle_mut().reset_pre_sleep_wait();
            let limits = crate::config::social_v2(cfg).context;
            let recent_limit = limits.recent_limit;
            let mut recent = conv
                .field("recentMessages")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            recent.push(message.clone());
            if recent.len() > recent_limit {
                recent.drain(..recent.len() - recent_limit);
            }
            conv.set_field("recentMessages", Value::Array(recent));
            let unread_limit = limits.unread_limit;
            let unread_msg =
                crate::conversation_state::UnreadMessage::from_value(&message).unwrap_or_default();
            conv.push_unread(unread_msg, unread_limit);
            inserted = conv.generation().map(|generation| (message, generation));
            Ok(Some(seq))
        })
        .map_err(SocialError::from_http)?;
    // The console takes this same gate to commit its read. Publish only
    // after a successful new write, before releasing the gate.
    if let Some((row, generation)) = inserted {
        publish(&row, &generation);
    }
    Ok(result)
}

/// Patch an already-recorded reserved2 voice message (`seq` + `inboundKey`) with its transcript
/// label in `recentMessages` and `unread` under `social-v2.lock`, without touching `qq-activity.log`.
#[cfg(test)]
pub(crate) fn patch_reserved2_incoming_transcript(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    seq: i64,
    inbound_key: &str,
    expected_token: Option<&str>,
    untruncated_plain: Option<&str>,
    transcript_label: &str,
    set_for_you_name: bool,
) -> Result<bool, SocialError> {
    patch_reserved2_incoming_transcript_with_record(
        context,
        cfg,
        key,
        seq,
        inbound_key,
        expected_token,
        untruncated_plain,
        transcript_label,
        None,
        set_for_you_name,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn patch_reserved2_incoming_transcript_with_record(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    seq: i64,
    inbound_key: &str,
    expected_token: Option<&str>,
    untruncated_plain: Option<&str>,
    transcript_label: &str,
    voice_record: Option<&crate::voice_stt::TranscriptRecord>,
    set_for_you_name: bool,
) -> Result<bool, SocialError> {
    let cap = crate::inbound_text::full_text_cap(cfg);
    use crate::harness::store::verbatim;
    let credentials = verbatim::Credentials::load(context).map_err(SocialError::Unavailable)?;
    let voice_meta = voice_record.map(crate::voice_stt::transcript_record_to_json);
    let patched = ConversationState::for_runtime(context)
        .update_existing(key, |conv| {
            if expected_token.is_some_and(|tok| conv.token().unwrap_or("") != tok) {
                return Ok(false);
            }
            let has_voice = |text: Option<&str>, plain: Option<&str>| {
                text.is_some_and(|s| s.contains("[语音]"))
                    || plain.is_some_and(|s| s.contains("[语音]"))
            };
            let mut patched = verbatim::patch_voice(
                context,
                key,
                seq,
                inbound_key,
                transcript_label,
                &credentials,
            )
            .map_err(|error| (503, error))?;
            let mut updated_for_you = false;
            let mut computed: Option<(String, String, String, Option<usize>)> = None;

            if let Some(mut recent) = conv
                .field("recentMessages")
                .and_then(Value::as_array)
                .cloned()
            {
                if let Some(m) = recent.iter_mut().find(|m| {
                    m["seq"].as_i64() == Some(seq) && m["inboundKey"].as_str() == Some(inbound_key)
                }) {
                    if m.get("voiceTranscribed").and_then(Value::as_bool) == Some(true) {
                        return Ok(false);
                    }
                    let base_text = m
                        .get("fullText")
                        .and_then(Value::as_str)
                        .or_else(|| m.get("text").and_then(Value::as_str));
                    let base_plain =
                        untruncated_plain.or_else(|| m.get("plain").and_then(Value::as_str));
                    if has_voice(base_text, base_plain) {
                        let patched_text =
                            crate::voice_stt::apply(base_text.unwrap_or(""), transcript_label);
                        let patched_plain =
                            crate::voice_stt::apply(base_plain.unwrap_or(""), transcript_label);
                        let (stored_text, stored_plain, stored_tail) =
                            crate::inbound_text::stored_texts(&patched_text, &patched_plain);
                        let full = crate::inbound_text::stored_full_text(&patched_text, cap);
                        m["text"] = json!(stored_text);
                        m["plain"] = json!(stored_plain);
                        m["tail"] = json!(stored_tail);
                        m["voiceTranscribed"] = json!(true);
                        if let Some(meta) = &voice_meta {
                            m["voiceTranscript"] = meta.clone();
                        }
                        let full_chars = if let Some((full_text, chars)) = full {
                            m["fullText"] = json!(full_text);
                            m["textChars"] = json!(chars);
                            m["textTruncated"] = json!(true);
                            Some(chars)
                        } else {
                            if let Some(obj) = m.as_object_mut() {
                                obj.remove("fullText");
                                obj.remove("textChars");
                                obj.remove("textTruncated");
                            }
                            None
                        };
                        if set_for_you_name && m["forYou"] != true {
                            m["forYou"] = json!(true);
                            m["forYouReason"] = json!(crate::question::FOR_YOU_NAME);
                            updated_for_you = true;
                        }
                        computed = Some((stored_text, stored_plain, stored_tail, full_chars));
                        conv.set_field("recentMessages", Value::Array(recent));
                        patched = true;
                    }
                }
            }

            let unread_idx = conv.unread().iter().position(|u| {
                u.raw_i64_seq() == Some(seq)
                    && u.field("inboundKey").and_then(Value::as_str) == Some(inbound_key)
            });
            if let Some(idx) = unread_idx {
                let u_ref = &conv.unread()[idx];
                if u_ref.field("voiceTranscribed").and_then(Value::as_bool) != Some(true) {
                    let u_text = u_ref.text();
                    let u_plain =
                        untruncated_plain.or_else(|| u_ref.field("plain").and_then(Value::as_str));
                    let fallback = if computed.is_none() && has_voice(u_text, u_plain) {
                        let patched_text =
                            crate::voice_stt::apply(u_text.unwrap_or(""), transcript_label);
                        let patched_plain =
                            crate::voice_stt::apply(u_plain.unwrap_or(""), transcript_label);
                        let (stored_text, stored_plain, stored_tail) =
                            crate::inbound_text::stored_texts(&patched_text, &patched_plain);
                        let chars = crate::inbound_text::stored_full_text(&patched_text, cap)
                            .map(|(_, c)| c);
                        Some((stored_text, stored_plain, stored_tail, chars))
                    } else {
                        None
                    };
                    if let Some((stored_text, stored_plain, stored_tail, full_chars)) =
                        computed.or(fallback)
                    {
                        let u = &mut conv.unread_mut()[idx];
                        u.set_field("text", json!(stored_text));
                        u.set_field("plain", json!(stored_plain));
                        u.set_field("tail", json!(stored_tail));
                        u.set_field("voiceTranscribed", json!(true));
                        if let Some(meta) = &voice_meta {
                            u.set_field("voiceTranscript", meta.clone());
                        }
                        if let Some(chars) = full_chars {
                            u.set_field("textChars", json!(chars));
                            u.set_field("textTruncated", json!(true));
                        } else {
                            u.remove_field("textChars");
                            u.remove_field("textTruncated");
                        }
                        if set_for_you_name
                            && u.field("forYou").and_then(Value::as_bool) != Some(true)
                        {
                            u.set_field("forYou", json!(true));
                            u.set_field("forYouReason", json!(crate::question::FOR_YOU_NAME));
                            updated_for_you = true;
                        }
                        patched = true;
                    }
                }
            }

            if updated_for_you && !key.starts_with("private:") {
                conv.wake_lifecycle_mut().set_unanswered_reach_outs(0);
                conv.wake_lifecycle_mut().set_last_reach_out_target(None);
            }
            Ok(patched)
        })
        .map_err(SocialError::from_http)?;
    Ok(patched.unwrap_or(false))
}

pub(crate) const WAKE_ACCESS_REFUSED: &str = crate::wake_sm::WAKE_ACCESS_REFUSED;
pub(crate) const WAKE_SUSPENDED: &str = crate::wake_sm::WAKE_SUSPENDED;
pub(crate) const WAKE_TIMEOUT_STALE: &str = crate::wake_sm::WAKE_TIMEOUT_STALE;
pub(crate) const WAKE_PROACTIVE_SKIPPED: &str = crate::wake_sm::WAKE_PROACTIVE_SKIPPED;

#[cfg(test)]
pub(crate) fn claim_reserved2_wake(
    context: &RuntimeContext,
    key: &str,
    reason: &str,
    now: i64,
    expected: Option<&str>,
) -> Result<(Value, String), SocialError> {
    let store = crate::wake_sm::RuntimeWakeStore::new(context);
    crate::wake_sm::claim_wake(&store, key, reason, now, expected)
}

#[cfg(test)]
pub(crate) fn claim_reserved2_wake_for_deadline(
    context: &RuntimeContext,
    key: &str,
    reason: &str,
    now: i64,
    expected: Option<&str>,
    expected_sleep: Option<&str>,
) -> Result<(Value, String), SocialError> {
    let store = crate::wake_sm::RuntimeWakeStore::new(context);
    crate::wake_sm::claim_wake_for_deadline(&store, key, reason, now, expected, expected_sleep)
}

pub(crate) fn consume_reserved2_deadline(
    context: &RuntimeContext,
    key: &str,
    expected_token: &str,
    at: i64,
    previous: &Value,
) -> Result<(), SocialError> {
    let store = crate::wake_sm::RuntimeWakeStore::new(context);
    crate::wake_sm::consume_deadline(&store, key, expected_token, at, previous)
}

pub(crate) fn retire_reserved2_deadline(
    context: &RuntimeContext,
    key: &str,
    expected_token: &str,
    at: i64,
    previous: &Value,
) -> Result<(), SocialError> {
    let store = crate::wake_sm::RuntimeWakeStore::new(context);
    crate::wake_sm::retire_deadline(&store, key, expected_token, at, previous)
}

pub(crate) fn retire_reserved2_deadline_for_recovery(
    context: &RuntimeContext,
    key: &str,
    at: i64,
    previous: &Value,
) -> Result<(), SocialError> {
    let store = crate::wake_sm::RuntimeWakeStore::new(context);
    crate::wake_sm::retire_deadline_for_recovery(&store, key, at, previous)
}

pub(crate) fn rollback_reserved2_wake(
    context: &RuntimeContext,
    key: &str,
    at: i64,
    previous: &Value,
) -> Result<(), SocialError> {
    let store = crate::wake_sm::RuntimeWakeStore::new(context);
    crate::wake_sm::rollback_wake(&store, key, at, previous)
}

#[cfg(test)]
pub(crate) fn rollback_and_retire_reserved2_wake(
    context: &RuntimeContext,
    key: &str,
    at: i64,
    expected_token: &str,
    previous: &Value,
) -> Result<(), SocialError> {
    let store = crate::wake_sm::RuntimeWakeStore::new(context);
    crate::wake_sm::rollback_and_retire_wake(&store, key, at, expected_token, previous)
}

#[cfg(test)]
pub(crate) fn complete_reserved2_turn(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    expected_token: &str,
    started: Option<i64>,
    closing_seen: &Value,
    miss: u32,
) -> Result<(bool, Value), SocialError> {
    let store = crate::wake_sm::RuntimeWakeStore::new(context);
    let outcome = crate::wake_sm::complete_turn_with_baseline(
        &store,
        cfg,
        key,
        expected_token,
        started,
        crate::parity_clock::now_ms() as i64,
        rand01(),
        (closing_seen, miss),
        false,
    )?;
    Ok((outcome.remind, outcome.confirmed_at))
}

#[cfg(test)]
pub(crate) fn claim_first_wake(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
) -> Result<bool, SocialError> {
    let token = token(context, key)?;
    Ok(claim_inbound_wake(context, cfg, key, None, None, token.as_deref())?.unwrap_or(false))
}

/// None settles stale input. A current event can proceed with its ordinary
/// trigger (false), or with the first wake it just claimed (true).
pub(crate) fn claim_inbound_wake(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    expected_mode: Option<&ModeStamp>,
    admission: Option<&Admission>,
    expected_token: Option<&str>,
) -> Result<Option<bool>, SocialError> {
    if !crate::config::social_v2_enabled(cfg) || !mimic_admitted(cfg, key) {
        return Ok(None);
    }
    let (gate, current, fresh) = acquire_wake_policy(context, false)?;
    if current.mode != Mode::Mimic || expected_mode.is_some_and(|stamp| stamp != &current)
        || !crate::config::social_v2_enabled(&fresh) || !mimic_admitted(&fresh, key)
    {
        return Ok(None);
    }
    ConversationState::for_runtime(context)
        .update_wake_locked(&gate, key, None, |doc, conv| {
            let Some(conv) = conv else { return Ok(None) };
            let same_generation = match expected_token {
                Some(token) => conv.matches_token(token),
                None => conv.token().is_none(),
            };
            if !same_generation || doc.verified_pause()? {
                return Ok(None);
            }
            if let Some(adm) = admission {
                if adm.mode != current || doc.reset_epoch().as_str().unwrap_or("") != adm.reset_epoch
                    || crate::turn_ledger::reset_count_for_wake(context, key).map_err(|e| (503, e))? as u64
                        != adm.reset_count
                {
                    return Ok(None);
                }
            }
            let first = !conv.wake_lifecycle().bootstrap_sent();
            if first {
                conv.wake_lifecycle_mut().set_bootstrap_sent(true);
            }
            Ok(Some(first))
        })
        .map_err(SocialError::from_http)
}

pub(crate) fn queue_admin_wake(
    context: &RuntimeContext,
    cfg: &Value,
    key_raw: &str,
    reason_raw: &str,
    still_authorized: &dyn Fn(&Value) -> bool,
) -> Result<Value, SocialError> {
    let key = js_trim(key_raw).to_string();
    let requested = js_trim(reason_raw).to_string();
    let reason = if requested.is_empty() {
        "admin".to_string()
    } else {
        requested
    };
    if key.is_empty() {
        return Err(SocialError::BadInput("key 不能为空".to_string()));
    }
    let current_mode = mode_checked(context)?;
    if current_mode != Mode::Mimic {
        return Err(SocialError::Forbidden(
            "当前接口仅限 mimic 模式调用".to_string(),
        ));
    }
    let Some((_, id)) = key_parts(&key) else {
        return Err(SocialError::BadInput(KEY_FORMAT_ERROR.to_string()));
    };
    if !positive_id(id) || !mimic_admitted(cfg, &key) {
        return Err(SocialError::Forbidden(
            "目标会话未被当前运行模式放行".to_string(),
        ));
    }
    let canonical = canonical_key(&key)
        .ok_or_else(|| SocialError::BadInput(format!("无效的会话 key：{key}")))?;
    let at = now_ms();
    let (gate, current, fresh) = acquire_wake_policy(context, false)?;
    if current.mode != Mode::Mimic {
        return Err(SocialError::Forbidden("当前接口仅限 mimic 模式调用".to_string()));
    }
    if !still_authorized(&fresh) {
        return Err(SocialError::Unauthorized("console credential was revoked".to_string()));
    }
    if !mimic_admitted(&fresh, &canonical) {
        return Err(SocialError::Forbidden("目标会话未被当前运行模式放行".to_string()));
    }
    let (first, effective) = ConversationState::for_runtime(context)
        .update_wake_locked(&gate, &canonical, Some(&fresh), |_, conversation| {
            let conversation = conversation.ok_or_else(|| (500, "runtime data is invalid".to_string()))?;
            let first = !conversation.wake_lifecycle().bootstrap_sent();
            if first {
                conversation.wake_lifecycle_mut().set_bootstrap_sent(true);
            }
            let effective = if first {
                "bootstrap".to_string()
            } else {
                reason.clone()
            };
            let epoch = conversation.generation().unwrap_or_default();
            let mut queue = conversation
                .field("adminWakes")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            queue.push(json!({ "reason": effective, "epoch": epoch, "at": at }));
            if queue.len() > ADMIN_WAKE_QUEUE {
                queue.drain(..queue.len() - ADMIN_WAKE_QUEUE);
            }
            conversation.set_field("adminWakes", Value::Array(queue));
            Ok((first, effective))
        })
        .map_err(SocialError::from_http)?;
    drop(gate);
    crate::safe_println!(
        "[console] 控制台：手动唤醒 {key}（{effective}{}）",
        if first && reason != effective {
            format!("，初次启动唤醒，已将原因 {reason} 转为 bootstrap")
        } else {
            String::new()
        }
    );
    Ok(json!({
        "ok": true,
        "key": key,
        "reason": effective,
        "requestedReason": reason,
        "firstWake": first,
    }))
}

pub(crate) fn take_admin_wake(
    context: &RuntimeContext,
    key: &str,
    expected: &ModeStamp,
) -> Result<Option<String>, SocialError> {
    use crate::wake_sm::WakeStateStore;
    crate::wake_sm::RuntimeWakeStore::for_mode(context, expected)
        .update_for_claim(key, |env, conversation| {
            if !env.reserved2_mode {
                return Ok(None);
            }
            let Some(conversation) = conversation else {
                return Ok(None);
            };
            let Some(mut queue) = conversation
                .field("adminWakes")
                .and_then(Value::as_array)
                .cloned()
            else {
                return Ok(None);
            };
            if queue.is_empty() {
                return Ok(None);
            }
            let request = queue.remove(0);
            if queue.is_empty() {
                conversation.remove_field("adminWakes");
            } else {
                conversation.set_field("adminWakes", Value::Array(queue));
            }
            let current = conversation.generation().unwrap_or_default();
            // Consume superseded work once. An unreadable policy or changed mode
            // leaves the request untouched for the corresponding retry path.
            if !env.admitted || env.paused || !env.social_v2_enabled
                || request.get("epoch").and_then(Value::as_str).unwrap_or("") != current
            {
                return Ok(None);
            }
            Ok(request
                .get("reason")
                .and_then(Value::as_str)
                .map(str::to_string))
        })
}

pub(crate) fn preserve_reset_sticker_liabilities(previous: &Value, replacement: &mut Value) {
    for field in [
        "stickerSendProtected",
        "stickerSendPending",
        "stickerCollectPending",
    ] {
        if let Some(value) = previous.get(field) {
            replacement[field] = value.clone();
        }
    }
    for field in ["stickerSendPending", "stickerCollectPending"] {
        if let Some(entries) = replacement.get_mut(field).and_then(Value::as_array_mut) {
            for entry in entries {
                if let Some(object) = entry.as_object_mut() {
                    object.insert("revoked".to_string(), json!(true));
                }
            }
        }
    }
}

pub(crate) fn reset_conversation(
    context: &RuntimeContext,
    key: &str,
) -> Result<Value, SocialError> {
    reset_session(context, key, false)
}

pub(crate) fn clear_history(context: &RuntimeContext, key: &str) -> Result<Value, SocialError> {
    reset_session(context, key, true)
}

fn reset_projection(cfg: &Value, previous: &Conversation) -> Result<Conversation, String> {
    let mut replacement = Conversation::new_with_config(cfg).to_value();
    preserve_reset_sticker_liabilities(&previous.to_value(), &mut replacement);
    Conversation::from_value(&replacement).ok_or_else(|| "cannot prepare reset".into())
}

/// A marked social document is never returned to readers. SQL is the commit point:
/// if the epoch is present retire the old projection, otherwise keep it intact.
/// No recovery path needs the old text in a second journal.
fn finish_clear_locked(context: &RuntimeContext, _gate: &Gate, cfg: &Value) -> Result<(), String> {
    let mut state = crate::conversation_state::pending_clear_document(context)?;
    let Some(pending) = state
        .as_object_mut()
        .and_then(|obj| obj.remove(PENDING_HISTORY_CLEAR))
    else {
        return Ok(());
    };
    let key = pending["key"]
        .as_str()
        .filter(|k| parse_key(k).is_some())
        .ok_or("invalid history clear")?;
    let epoch = pending["epoch"]
        .as_str()
        .filter(|v| !v.is_empty())
        .ok_or("invalid history clear")?;
    if crate::harness::store::verbatim::clear_epoch(context, key)? == epoch
        && pending["historyOnly"] != true
    {
        let previous = Conversation::from_value(&state["conversations"][key])
            .ok_or("invalid history projection")?;
        state["conversations"][key] = reset_projection(cfg, &previous)?.to_value();
    }
    write_console_document(context, &state)
}

pub(crate) fn recover_history_clear(context: &RuntimeContext) -> Result<(), String> {
    if crate::conversation_state::pending_clear_document(context)?
        .get(PENDING_HISTORY_CLEAR)
        .is_none()
    {
        return Ok(());
    }
    let _interaction = crate::closed_agent::lock(context)?;
    let cfg = context
        .load_config()
        .map_err(|_| "runtime configuration is unavailable")?;
    let gate = gate_acquire(context).map_err(|(_, message)| message)?;
    finish_clear_locked(context, &gate, &cfg)
}

#[cfg(test)]
thread_local! {
    pub(crate) static BEFORE_RESET_SETTLEMENT: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
}

fn reset_session(
    context: &RuntimeContext,
    key: &str,
    clear: bool,
) -> Result<Value, SocialError> {
    let _interaction_gate = crate::closed_agent::lock(context).map_err(SocialError::Unavailable)?;
    check_pending_access(context, key).map_err(SocialError::Unavailable)?;
    let cfg = context.load_config().map_err(|_| {
        SocialError::Unavailable("runtime configuration is unavailable".to_string())
    })?;
    let preflight = |error| {
        if clear {
            crate::safe_println!("[console] 清除聊天记录前检查失败：{error}");
            SocialError::Unavailable("聊天记录库暂时不可用，请稍后重试。".into())
        } else {
            SocialError::Unavailable(error)
        }
    };
    let publication = |error| {
        if clear {
            crate::safe_println!("[console] 清除聊天记录时未能确认结果：{error}");
            SocialError::Unavailable("暂时无法确认清除结果，请先刷新并核对会话状态。".into())
        } else {
            SocialError::Unavailable(error)
        }
    };
    let state = ConversationState::for_runtime(context);
    let (old, reset_seq) = {
        let gate = gate_acquire(context).map_err(SocialError::from_http)?;
        let mut doc = if clear {
            state.read_optional_document()
        } else {
            state.read_document()
        }
        .map_err(|(_, error)| SocialError::Unavailable(error))?;
        let mut sessions = sessions_for(context, &doc).map_err(preflight)?;
        // Muted chat and a first reset can have a transcript without a social record.
        let history_only = clear
            && !doc.has_conversation(key)
            && crate::harness::store::verbatim::has_transcript(context, key).map_err(preflight)?;
        let previous = if history_only {
            Conversation::new_with_config(&cfg)
        } else {
            doc.conversation(key)
                .filter(|_| !key.is_empty())
                .ok_or_else(|| SocialError::NotFound("会话不存在".into()))?
        };
        context.resolve_path(RuntimeArea::Data, SOCIAL_V2_FILE, PathIntent::WriteFile)
            .map_err(|_| SocialError::Unavailable("runtime data is unavailable".into()))?;
        let fresh = reset_projection(&cfg, &previous).map_err(SocialError::Unavailable)?;
        let floor = crate::harness::store::verbatim::projection_floor(&previous);
        let reset_seq = if clear {
            let pending = crate::inbound::pending_for_clear(context, key).map_err(preflight)?;
            let epoch = crate::turn_ledger::mint_id("");
            // Refuse an already busy store before touching the social document.
            crate::harness::store::verbatim::check_writer(context).map_err(preflight)?;
            let mut marked = doc.clone().into_value();
            marked[PENDING_HISTORY_CLEAR] =
                json!({"key":key, "epoch":epoch, "historyOnly":history_only});
            write_console_document(context, &marked).map_err(publication)?;
            match crate::turn_ledger::record_session_reset(
                context,
                key,
                floor,
                Some((&epoch, &pending)),
            ) {
                Ok(seq) => seq,
                Err(error) => {
                    finish_clear_locked(context, &gate, &cfg).map_err(publication)?;
                    return Err(publication(error));
                }
            }
        } else {
            crate::turn_ledger::record_session_reset(context, key, floor, None)
                .map_err(SocialError::Unavailable)?
        };
        if !history_only {
            doc.set_conversation(key, fresh);
        }
        write_console_document(context, &doc.into_value()).map_err(publication)?;
        (sessions.remove(key), reset_seq)
    };
    let old_session = old.as_deref().unwrap_or_default();

    #[cfg(test)]
    if let Some(hook) = BEFORE_RESET_SETTLEMENT.take() {
        hook();
    }

    let mut deferred: Option<SocialError> = None;
    {
        let turns = crate::turn_ledger::read_turns(context).map_err(SocialError::Storage)?;
        for turn in turns.iter().filter(|t| {
            t.key == key
                && t.begun_order < reset_seq
                && (t.state.is_open() || t.state == crate::turn_ledger::State::Paused)
        }) {
            if turn.backend == "harness"
                && !crate::harness::resolve_reset(context, &turn.id).map_err(|error| {
                    SocialError::Storage(format!("harness reset partially failed: {error}"))
                })?
            {
                continue;
            }
            if let Err(error) = crate::turn_ledger::Recorder::attach(context, &turn.id, key)
                .end("cancelled", "session-reset")
            {
                crate::safe_println!("[console] ⚠️ 重置时未能结算回合 {}：{error}", turn.id);
                deferred.get_or_insert(SocialError::Storage(format!(
                    "turn {} was not settled: {error}",
                    turn.id
                )));
            }
        }
    }
    if let Some(error) = deferred {
        return Err(error);
    }
    crate::safe_println!(
        "[console] 已清除选定运行环境中的会话上下文 {key}（旧会话 {old_session}）"
    );
    Ok(json!({ "ok": true, "key": key, "archived": old_session }))
}

/// The lifecycle caller holds the stopped-runtime owner guards. Fence even a token that
/// has no Harness session yet, and keep unrelated social data and conversation history.
pub(crate) fn reset_stopped_sessions(context: &RuntimeContext) -> Result<usize, String> {
    let _interaction = crate::closed_agent::lock(context)?;
    let record = read_record(&context.without_read_retries())?;
    stop_pairs(&record)?;
    access::validate_binding(&record)?;
    if !pending_entries(&record)?.is_empty() {
        return Err("pending access repair must finish before resetting sessions".into());
    }
    let gate = gate_acquire(context).map_err(|(_, error)| error)?;
    let state = ConversationState::for_runtime(context);
    let doc = state.read_document().map_err(|(_, error)| error)?;
    let generations = doc.session_generations()?;
    let count = generations.len();
    crate::harness::store::Store::try_live_sessions(context, generations)?;
    if count == 0 {
        return Ok(0);
    }
    let audit = |result: &str| {
        let mut event = json!({"v":1, "event":"sessions-reset", "result":result, "at":now_ms(), "count":count}).to_string();
        event.push('\n');
        context.append_bytes_durable(RuntimeArea::Data, "lifecycle/audit.jsonl", event.as_bytes())
    };
    audit("intent")?;
    crate::turn_ledger::record_reset(context, "*", Some("sessions-reset"))?;
    state.update_document_locked(&gate, |doc| {
        for key in doc.conversation_keys() {
            if let Some(mut conv) = doc.conversation(&key).filter(|conv| conv.token().is_some()) {
                conv.rotate_token();
                conv.wake_lifecycle_mut().set_bootstrap_sent(false);
                conv.remove_field("engineHandover");
                doc.set_conversation(&key, conv);
            }
        }
        Ok(())
    }).map_err(|(_, error)| error)?;
    audit("applied").map_err(|error| format!("session reset was applied but audit failed: {error}"))?;
    Ok(count)
}

mod global_reset;
pub(crate) use global_reset::{
    recover_global_reset, recover_global_reset_under_restore, reset_all_v2, GlobalResetOutcome,
};
#[cfg(test)]
pub(crate) use global_reset::{BEFORE_HARNESS_SETTLE, BEFORE_SETTLE as BEFORE_GLOBAL_RESET_SETTLE};

pub(crate) fn reconcile_default_wake_configs(
    context: &RuntimeContext,
    before: Option<&Value>,
) -> Result<(), SocialError> {
    let cfg = context
        .load_config_requiring_settings()
        .map_err(SocialError::Unavailable)?;
    let mut state = read_console_document(context).map_err(SocialError::from_http)?;
    let Some(conversations) = state
        .get_mut("conversations")
        .and_then(Value::as_object_mut)
    else {
        return Ok(());
    };
    let defaults = crate::wake::default_wake_plan(&cfg);
    let target = crate::session::wake_config_from_json(Some(&defaults));
    let batch = crate::settings::wake_timing::BATCH.integer(&cfg);
    let range = crate::wake::default_sleep_range(&cfg);
    let previous_range = before.map(crate::wake::default_sleep_range);
    let mut changed = false;
    for conversation in conversations.values_mut() {
        let Some(plan) = conversation
            .get_mut("wakeConfig")
            .filter(|w| w["confirmedBy"] == "default")
        else {
            continue;
        };
        let current = crate::session::wake_config_from_json(Some(plan));
        let range_changed = plan
            .get("sleepRangeMs")
            .or(previous_range.as_ref())
            .is_some_and(|old| old != &range);
        if target.infinite && !current.infinite {
            if let Some(fields) = plan.as_object_mut() {
                fields.remove("sleepUntil");
                fields.remove("sleepRangeMs");
                fields.remove("sleepRetired");
            }
        } else if !target.infinite && (current.infinite || range_changed) {
            crate::wake::draw_default_sleep(plan, &cfg, now_ms(), rand01());
            changed = true;
        }
        for (field, stale) in [
            ("mode", current.mode_active != target.mode_active),
            ("infinite", current.infinite != target.infinite),
            (
                "batchWindowMs",
                current.batch_window_ms.unwrap_or(batch).max(1000) != batch,
            ),
        ] {
            if stale {
                plan[field] = defaults[field].clone();
                changed = true;
            }
        }
        for (field, stale) in [
            ("atMention", current.at_mention != target.at_mention),
            ("nameMention", current.name_mention != target.name_mention),
            (
                "question",
                current.question_boolean != target.question_boolean,
            ),
            ("poke", current.poke != target.poke),
            ("anyMessage", current.any_message != target.any_message),
            ("probability", current.probability != target.probability),
            (
                "speakerIds",
                !current.speaker_ids.is_empty()
                    || !crate::wake::normalize_speaker_ids(plan["triggers"].get("speakerIds"))
                        .is_empty(),
            ),
        ] {
            if stale {
                if !plan["triggers"].is_object() {
                    plan["triggers"] = json!({});
                }
                plan["triggers"][field] = defaults["triggers"][field].clone();
                changed = true;
            }
        }
        changed |= reconcile_default_keywords(
            plan,
            &defaults["triggers"]["keywords"],
            before,
            current.keywords != target.keywords,
        );
    }
    if changed {
        write_console_document(context, &state)
            .map_err(|error| SocialError::Storage(format!("social-state/write: {error}")))?;
    }
    Ok(())
}

fn reconcile_default_keywords(
    plan: &mut Value,
    recommended: &Value,
    before: Option<&Value>,
    stale: bool,
) -> bool {
    let words = &plan["triggers"]["keywords"];
    let copied_for = plan.get("customKeywordsFor");
    let empty = recommended.as_array().is_none_or(Vec::is_empty);
    let inherited = plan["inheritsKeywords"] == true
        || before.and_then(|cfg| cfg.pointer("/socialV2/wake/recommendedKeywords")) == Some(words);
    if copied_for == Some(recommended) {
        return false;
    }
    if empty && copied_for.is_some() {
        plan["customKeywordsFor"] = recommended.clone();
        return true;
    }
    if (empty && !inherited) || (!stale && copied_for.is_none()) {
        return false;
    }
    if stale {
        if !plan["triggers"].is_object() {
            plan["triggers"] = json!({});
        }
        plan["triggers"]["keywords"] = recommended.clone();
    }
    if let Some(fields) = plan.as_object_mut() {
        fields.remove("customKeywordsFor");
        if empty {
            fields.remove("inheritsKeywords");
        } else {
            plan["inheritsKeywords"] = json!(true);
        }
    }
    true
}

pub(crate) fn undo_wake_words_locked(
    context: &RuntimeContext,
    body: &Value,
    authority: crate::persona::Authority<'_>,
) -> Result<Value, SocialError> {
    let key = body["conversation"]
        .as_str()
        .and_then(crate::initial_prompts::canonical_key)
        .ok_or_else(|| {
            SocialError::BadInput("conversation must be group:<id> or private:<id>".to_string())
        })?;
    let id = body["id"]
        .as_u64()
        .ok_or_else(|| SocialError::BadInput("id is required".to_string()))?;
    let _authority = authority().map_err(SocialError::from_http)?;
    let mut state = read_console_document(context).map_err(SocialError::from_http)?;
    let result =
        crate::wake_words::undo(&mut state, &key, id, now_ms()).map_err(SocialError::from_http)?;
    write_console_document(context, &state)
        .map_err(|error| SocialError::Storage(format!("social-state/write: {error}")))?;
    Ok(result)
}

// ── Immediate access revocation & configuration changes ──────────────────────────────────────────

#[derive(Default)]
struct RevocationInventory {
    keys: Vec<String>,
    live: BTreeMap<String, String>,
    owner_bound: HashSet<String>,
    epochs: Option<BTreeMap<String, String>>,
    sessions_unavailable: bool,
    requires_existing_ledger: bool,
    requires_legacy_ledger: bool,
    failures: Vec<String>,
}

fn candidate_keys(context: &RuntimeContext, stops: &[(String, String)]) -> RevocationInventory {
    let mut inventory = RevocationInventory::default();
    let keys = &mut inventory.keys;
    let failures = &mut inventory.failures;
    match ConversationState::for_runtime(context).read_document() {
        Ok(doc) => {
            keys.extend(doc.conversation_keys());
            // An owner change fences every issued token, including work admitted before
            // the first Harness row and a revocation interrupted after a token rotation.
            match doc.session_generations() {
                Ok(generations) => {
                    inventory.owner_bound.extend(generations.keys().cloned());
                    match crate::harness::store::Store::revocation_sessions(context, &generations) {
                        Ok(sessions) => inventory.live = sessions,
                        Err(_) => {
                            inventory.sessions_unavailable = true;
                            failures.push("session inventory unavailable".into());
                        }
                    }
                    inventory.epochs = Some(generations);
                }
                Err(_) => {
                    // Report the bad inventory and keep its retry pending. A malformed neighbor
                    // must never allow an otherwise valid token to survive an owner change.
                    let epochs = doc.conversations().filter_map(|(key, conv)| {
                        conv.generation().map(|epoch| (key.to_owned(), epoch))
                    }).collect::<BTreeMap<_, _>>();
                    inventory.owner_bound.extend(epochs.keys().cloned());
                    // Valid issued keys still select owner-transfer targets.
                    // A partial inventory cannot prove absence for other keys.
                    inventory.sessions_unavailable = true;
                    failures.push("invalid session inventory".into());
                }
            }
        }
        Err(_) => {
            inventory.sessions_unavailable = true;
            failures.push("social inventory unavailable".into());
        }
    }
    match crate::turn_ledger::read_turns_for_revocation(context) {
        Ok(turns) => {
            keys.extend(
                turns
                    .into_iter()
                    .filter(|t| t.state.is_open() || t.state == crate::turn_ledger::State::Paused)
                    .map(|t| t.key),
            );
        }
        Err(error) => {
            inventory.requires_existing_ledger = error.requires_existing_ledger;
            inventory.requires_legacy_ledger = !error.requires_existing_ledger;
            failures.push("turn inventory unavailable".into());
        }
    }
    for (key, _) in stops {
        inventory.owner_bound.insert(key.clone());
        keys.push(key.clone());
    }
    inventory
}

fn select_targets(
    inventory: &RevocationInventory,
    before: &Value,
    after: &Value,
    mode: Mode,
    saved: Vec<String>,
) -> BTreeSet<String> {
    let mut candidates = inventory.keys.clone();
    for (cfg, root) in [(before, "allow"), (after, "deny")] {
        for kind in ["group", "private"] {
            for id in policy_list(cfg, root, kind).unwrap_or_default() {
                let key = format!("{kind}:{id}");
                if canonical_key(&key).as_deref() == Some(&key) {
                    candidates.push(key);
                }
            }
        }
    }
    // Include first-contact work that has no social or ledger row yet.
    if let Some(served) = service_keys(before) {
        candidates.extend(served);
    }
    candidates.extend(owner_conversation(before));
    let owner_changed = mode == Mode::ClosedAgent && owner_of(before) != owner_of(after);
    let mut targets = BTreeSet::from_iter(saved);
    targets.extend(candidates.into_iter().filter(|key| {
        participation_lost(before, after, mode, key)
            || (owner_changed && inventory.owner_bound.contains(key))
    }));
    targets
}

fn grant_policy(cfg: &Value) -> Value {
    let mut policy = serde_json::Map::new();
    for field in ["allow", "deny", "allowAllWhenEmpty", "ownerQQ"] {
        if let Some(value) = cfg.get(field) {
            policy.insert(field.into(), value.clone());
        }
    }
    Value::Object(policy)
}

fn access_policy(cfg: &Value) -> Value {
    let mut policy = grant_policy(cfg);
    if let Some(served) = service_keys(cfg) {
        let mut keys: Vec<_> = served.collect();
        keys.sort();
        keys.dedup();
        policy["rollout"] = json!({ "rustGroups": keys });
    }
    policy
}

pub(crate) fn participation_lost(before: &Value, after: &Value, mode: Mode, key: &str) -> bool {
    if !access_allowed(before, mode, key) {
        return false;
    }
    // Retire an independent permission even if the service list already omitted this key.
    // Mimic loses its last explicit entry even when the general empty-list fallback opens.
    !access_allowed(after, mode, key)
        || (mode == Mode::Mimic && key_in_allowlist(before, key) && !key_in_allowlist(after, key))
        || (mode.is_companion() && service_covers(before, key) && !service_covers(after, key))
}

fn admits_unlisted(cfg: &Value, current_mode: Mode) -> bool {
    current_mode.is_companion()
        && cfg.get("allowAllWhenEmpty").and_then(Value::as_bool) == Some(true)
        && ["group", "private"].iter().any(|kind| {
            policy_list(cfg, "allow", kind)
                .unwrap_or_default()
                .is_empty()
        })
}

fn unlisted_reset_policy(before: &Value, after: &Value, mode: Mode) -> Option<Value> {
    if !admits_unlisted(before, mode) {
        return None;
    }
    // Before the first service list, a Normal chat job can lack every durable key.
    // Once a list exists its prior members are already individual candidates.
    if mode == Mode::ChatOnly && service_keys(before).is_none() && service_keys(after).is_some() {
        return Some(access_policy(after));
    }
    let grants = grant_policy(after);
    (grant_policy(before) != grants).then_some(grants)
}

fn cancel_ledger_turns_before(
    context: &RuntimeContext,
    key: Option<&str>,
    before_seq: i64,
    why: &str,
) -> Result<(), String> {
    cancel_ledger_turns_with_filter(context, key, Some(before_seq), why)
}

fn cancel_ledger_turns_with_filter(
    context: &RuntimeContext,
    key: Option<&str>,
    before_seq: Option<i64>,
    why: &str,
) -> Result<(), String> {
    let turns =
        crate::turn_ledger::read_turns_for_revocation(context).map_err(|e| format!("读取回合账本失败：{}", e.message))?;
    let mut failures = Vec::new();
    for turn in turns.iter().filter(|t| {
        key.is_none_or(|k| t.key == k)
            && before_seq.is_none_or(|seq| t.begun_order < seq)
            && (t.state.is_open() || t.state == crate::turn_ledger::State::Paused)
    }) {
        if let Err(error) =
            crate::turn_ledger::Recorder::attach(context, &turn.id, &turn.key).try_cancel_revoked(why)
        {
            failures.push(format!("{}：取消回合 {} 失败：{error}", turn.key, turn.id));
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("；"))
    }
}

fn stop_recorded_session_with(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    session: &str,
    tracker: &Arc<StopTracker>,
    stopper: &Arc<dyn SessionStopper>,
) {
    if !tracker.try_claim_session(session) {
        return;
    }
    let (context, cfg, key, session) = (
        context.clone(),
        cfg.clone(),
        key.to_string(),
        session.to_string(),
    );
    let tracker_bg = Arc::clone(tracker);
    let stopper_bg = Arc::clone(stopper);
    tracker.enter_background();
    std::thread::spawn(move || {
        // Only serialized local repair owns the record. A delayed callback may
        // outlive both its policy and the installation that produced the pair.
        let _ = stopper_bg.stop_and_archive(&context, &cfg, &key, &session);
        tracker_bg.release_session(&session);
        tracker_bg.finish_background();
    });
}

pub(crate) mod access;

fn publish_record(context: &RuntimeContext, record: &Value) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(record)
        .map_err(|_| format!("cannot serialize data/{PENDING_REVOCATIONS}"))?;
    context.write_revocations_once(&bytes)
}

fn read_record(context: &RuntimeContext) -> Result<Value, String> {
    let Some(text) = context
        .read_optional_text(RuntimeArea::Data, PENDING_REVOCATIONS)
        .map_err(|e| format!("data/{PENDING_REVOCATIONS} is unreadable: {e}"))?
    else {
        return Ok(json!({ "pending": [] }));
    };
    serde_json::from_str::<Value>(&text)
        .ok()
        .filter(|record| record.get("pending").is_some_and(Value::is_array))
        .ok_or_else(|| {
            format!(
                "data/{PENDING_REVOCATIONS} is not a pending-revocation record; repair or remove it"
            )
        })
}

fn write_record_field(context: &RuntimeContext, field: &str, value: Value) -> Result<(), String> {
    let mut record = read_record(context)?;
    record[field] = value;
    publish_record(context, &record)
}

fn write_pending_revocations(context: &RuntimeContext, pending: &[Value]) -> Result<(), String> {
    write_record_field(context, "pending", Value::Array(pending.to_vec()))
}

fn canonical_targets(targets: &Value) -> bool {
    targets.as_array().is_some_and(|keys| {
        keys.iter().all(|key| {
            key.as_str()
                .is_some_and(|key| canonical_key(key).as_deref() == Some(key))
        })
    })
}

fn usable_entry(entry: &Value) -> bool {
    ["before", "after"].iter().all(|side| {
        entry
            .get(*side)
            .and_then(Value::as_object)
            .is_some_and(|policy| {
                ["allow", "deny"]
                    .iter()
                    .all(|list| policy.get(*list).is_none_or(|value| {
                        value.is_object() && ["groups", "group", "private", "privates"].iter().all(|name| {
                            value.get(*name).is_none_or(|items| items.is_null() || items.is_array())
                        })
                    }))
                    && policy.get("rollout").is_none_or(|rollout| canonical_targets(&rollout["rustGroups"]))
            })
    }) && entry.get("targets").is_none_or(canonical_targets)
}

fn entry_targets(entry: &Value) -> Vec<String> {
    entry["targets"]
        .as_array()
        .map(|keys| {
            keys.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn pending_revocations(context: &RuntimeContext) -> Result<Vec<Value>, String> {
    pending_entries(&read_record(context)?)
}

fn pending_entries(record: &Value) -> Result<Vec<Value>, String> {
    let pending = record["pending"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if let Some(index) = pending.iter().position(|entry| !usable_entry(entry)) {
        return Err(format!(
            concat!(
                "data/{} entry {} has no usable before/after policy; ",
                "repair or remove it"
            ),
            PENDING_REVOCATIONS, index
        ));
    }
    for (index, entry) in pending.iter().enumerate() {
        for name in ["id", "why", "mode"] {
            if let Some(value) = entry.get(name) {
                let valid = value.as_str().is_some_and(|raw| {
                    !raw.trim().is_empty() && (name != "mode" || Mode::parse(raw).is_some())
                });
                if !valid {
                    return Err(format!("data/{PENDING_REVOCATIONS} entry {index} has invalid {name}"));
                }
            }
        }
    }
    let mut ids = HashSet::new();
    for id in pending.iter().filter_map(|entry| entry["id"].as_str()) {
        if !ids.insert(id) {
            return Err(format!(
                "data/{PENDING_REVOCATIONS} has a duplicate pending id; repair or remove it"
            ));
        }
    }
    access::validate(&pending)?;
    Ok(pending)
}

fn stop_pairs(record: &Value) -> Result<Vec<(String, String)>, String> {
    let Some(stops) = record.get("stops") else {
        return Ok(Vec::new());
    };
    let malformed = || format!("data/{PENDING_REVOCATIONS} has a malformed stop record");
    stops.as_array().ok_or_else(malformed)?.iter().enumerate().map(|(index, stop)| {
        match (stop["key"].as_str(), stop["session"].as_str()) {
            (Some(key), Some(session)) if !session.trim().is_empty()
                && canonical_key(key).as_deref() == Some(key) => Ok((key.to_owned(), session.to_owned())),
            _ => Err(format!("{} at {index}", malformed())),
        }
    }).collect()
}

#[cfg(test)]
pub(crate) fn begin_access_change(
    context: &RuntimeContext,
    before: &Value,
    after: &Value,
    why: &str,
) -> Result<Option<String>, SocialError> {
    begin_checked_access_change(context, before, after, why, access::LedgerObservation::capture(context))
}

pub(crate) fn begin_checked_access_change(
    context: &RuntimeContext,
    before: &Value,
    after: &Value,
    why: &str,
    observation: access::LedgerObservation,
) -> Result<Option<String>, SocialError> {
    let current_mode = mode_checked(context)?;
    let record = read_record(&context.without_read_retries()).map_err(SocialError::Unavailable)?;
    let mut pending = pending_entries(&record).map_err(SocialError::Unavailable)?;
    if !pending.is_empty() || record.get("restoreAccessV1").is_some() || record.get("memoryRestoreV1").is_some() {
        return Err(SocialError::Unavailable("pending access repair must finish first".into()));
    }
    let id = crate::turn_ledger::mint_id("revoke-");
    let mut entry = json!({
        "id": id,
        "why": why,
        "mode": current_mode,
        "before": access_policy(before),
        "after": access_policy(after),
        "at": now_ms(),
    });
    access::record_prior_inventory(context, &mut entry, current_mode, observation)?;
    pending.push(entry);
    write_pending_revocations(context, &pending).map_err(|e| {
        SocialError::Unavailable(format!(
            "the access change was not recorded, nothing was written: {e}"
        ))
    })?;
    Ok(Some(id))
}

pub(crate) fn forget_access_change(
    context: &RuntimeContext,
    id: &Option<String>,
) -> Result<(), String> {
    let Some(id) = id else { return Ok(()) };
    let mut pending = pending_revocations(context)?;
    pending.retain(|entry| entry["id"].as_str() != Some(id.as_str()));
    write_pending_revocations(context, &pending)
}

pub(crate) fn finish_access_change(
    context: &RuntimeContext,
    interaction_gate: &std::fs::File,
    before: &Value,
    after: &Value,
    why: &str,
    pending: Option<String>,
) -> (Vec<String>, Vec<String>) {
    finish_access_change_with(
        context,
        interaction_gate,
        before,
        after,
        why,
        pending,
        StopTracker::global(),
        default_stopper(),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn finish_access_change_with(
    context: &RuntimeContext,
    _interaction_gate: &std::fs::File,
    before: &Value,
    after: &Value,
    why: &str,
    pending: Option<String>,
    tracker: &Arc<StopTracker>,
    stopper: &Arc<dyn SessionStopper>,
) -> (Vec<String>, Vec<String>) {
    #[cfg(test)]
    {
        let hook = AFTER_ACCESS_WRITE
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(hook) = hook {
            hook(context.config_file());
        }
    }
    let Some(id) = pending else { return (Vec::new(), Vec::new()) };
    repair_batch(context, Some(FreshChange { id: &id, before, cfg: after, why, tracker, stopper }))
        .unwrap_or_else(|error| (Vec::new(), vec![error]))
}

fn affinity_generation_mismatches(
    cfg: &Value,
    mode: Mode,
    states: &[(String, String)],
) -> (Vec<String>, Vec<String>) {
    let mut to_revoke = Vec::new();
    let mut to_activate = Vec::new();
    for (scope, state) in states {
        let admitted = participation_admitted(cfg, mode, scope);
        if !admitted && state == "active" {
            to_revoke.push(scope.clone());
        } else if admitted && state == "revoking" {
            to_activate.push(scope.clone());
        }
    }
    (to_revoke, to_activate)
}

fn read_affinity_generation_states_ro(
    context: &RuntimeContext,
) -> Result<Option<Vec<(String, String)>>, String> {
    let ro = crate::memory::open_read_only_for_runtime(context)?;
    let user_version: i64 = ro
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(|e| format!("reading memory.db user_version failed: {e}"))?;
    if user_version < 7 {
        return Ok(None);
    }
    let mut stmt = ro
        .prepare(
            "SELECT canonical_scope, state FROM affinity_scope_generations ORDER BY canonical_scope ASC",
        )
        .map_err(|e| format!("preparing affinity_scope_generations query failed: {e}"))?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .map_err(|e| format!("querying affinity_scope_generations failed: {e}"))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| format!("reading affinity_scope_generations failed: {e}"))?;
    Ok(Some(rows))
}

fn reconcile_affinity_generations_locked(
    context: &RuntimeContext,
    current: &Value,
    store: &crate::memory::MemoryStore,
) -> Result<(), String> {
    if !current.is_object() || current.as_object().is_none_or(serde_json::Map::is_empty) {
        return Ok(());
    }
    let current_mode = mode_checked(context).map_err(|e| e.into_http().1)?;
    let states = store
        .affinity_generation_states()
        .map_err(|e| format!("reading memory.db affinity generations failed: {e}"))?;
    let (to_revoke, to_activate) = affinity_generation_mismatches(current, current_mode, &states);
    if !to_revoke.is_empty() {
        let refs: Vec<&str> = to_revoke.iter().map(String::as_str).collect();
        store
            .mark_scopes_revoking(&refs)
            .map_err(|e| format!("reconciling revoked affinity scopes in memory.db failed: {e}"))?;
    }
    if !to_activate.is_empty() {
        let refs: Vec<&str> = to_activate.iter().map(String::as_str).collect();
        store
            .mark_scopes_active(&refs)
            .map_err(|e| format!("reconciling active affinity scopes in memory.db failed: {e}"))?;
    }
    Ok(())
}

struct FreshChange<'a> {
    id: &'a str,
    before: &'a Value,
    cfg: &'a Value,
    why: &'a str,
    tracker: &'a Arc<StopTracker>,
    stopper: &'a Arc<dyn SessionStopper>,
}

fn repair_batch(
    context: &RuntimeContext,
    fresh: Option<FreshChange<'_>>,
) -> Result<(Vec<String>, Vec<String>), String> {
    let mut record = read_record(&context.without_read_retries())?;
    let mut pending = pending_entries(&record)?;
    let stops = stop_pairs(&record)?;
    access::validate_binding(&record)?;
    if let Some(change) = &fresh {
        if pending.len() != 1
            || pending[0]["id"] != change.id
            || pending[0]["before"] != access_policy(change.before)
            || pending[0]["after"] != access_policy(change.cfg)
            || pending[0]["why"] != change.why
            || pending[0].get("targets").is_some()
            || pending[0].get("repairV1").is_some()
            || record.get("restoreAccessV1").is_some()
        {
            return Err("pending policy identity changed".into());
        }
    }
    if pending.is_empty() {
        if !stops.is_empty() {
            record["stops"] = json!([]);
            publish_record(context, &record)?;
        }
        return finish_affinity(context, &[]).map(|()| (Vec::new(), Vec::new()));
    }
    let inventory = access::candidates(context, &record, &stops)?;
    let mut failures = inventory.failures.clone();
    let mut targets = BTreeSet::new();
    for entry in &mut pending {
        let mode = match entry.get("mode") {
            Some(raw) => raw.as_str().and_then(Mode::parse).ok_or("invalid pending mode")?,
            None => mode_checked(context).map_err(|_| "current mode unavailable")?,
        };
        if entry.get("id").is_none() {
            entry["id"] = json!(crate::turn_ledger::mint_id("revoke-"));
        }
        let why = entry["why"].as_str().unwrap_or("access-revoked").to_owned();
        entry["why"] = json!(why);
        entry["mode"] = json!(mode);
        let before = &entry["before"];
        let after = &entry["after"];
        let selected = if entry.pointer("/repairV1/selectionComplete") == Some(&Value::Bool(true)) {
            BTreeSet::from_iter(entry_targets(entry))
        } else {
            select_targets(&inventory, before, after, mode, entry_targets(entry))
        };
        targets.extend(selected.iter().cloned());
        entry["targets"] = json!(selected);
        access::prepare_outage(entry, &inventory, fresh.is_some())?;
    }
    // Freeze every overlapping selection before the first boundary. Previously
    // recorded targets and unrelated fields survive a failure on a sibling.
    record["pending"] = Value::Array(pending);
    let mut dispatch = Vec::new();
    if fresh.is_some() {
        for key in &targets {
            if let Some(session) = inventory.live.get(key) {
                let pair = json!({"key":key, "session":session});
                if record.get("stops").is_none() {
                    record["stops"] = json!([]);
                }
                let pairs = record["stops"].as_array_mut().ok_or("invalid pending stops")?;
                if !pairs.contains(&pair) {
                    pairs.push(pair);
                }
                dispatch.push((key, session));
            }
        }
    }
    publish_record(context, &record)?;
    let revoked = match access::apply(context, &mut record, &inventory, &stops, fresh.is_some()) {
        Ok(keys) => keys,
        Err(error) => {
            failures.push(error);
            return Ok((Vec::new(), failures));
        }
    };
    if let Some(change) = &fresh {
        for (key, session) in dispatch {
            stop_recorded_session_with(context, change.cfg, key, session, change.tracker, change.stopper);
        }
    }
    if failures.is_empty() {
        if read_record(&context.without_read_retries())? != record {
            return Err("pending revocation evidence changed".into());
        }
        record["pending"] = json!([]);
        if let Some(object) = record.as_object_mut() {
            object.remove("restoreAccessV1");
            object.remove("memoryRestoreV1");
        }
        if fresh.is_none() && !stops.is_empty() {
            record["stops"] = json!([]);
        }
        publish_record(context, &record)?;
    }
    Ok((revoked, failures))
}

fn finish_affinity(context: &RuntimeContext, revoked: &[String]) -> Result<(), String> {
    if !crate::memory::db_exists_for_runtime(context)? {
        return Ok(());
    }
    let Some(states) = read_affinity_generation_states_ro(context)? else {
        return Ok(());
    };
    let current = context.load_config_requiring_settings()?;
    let mode = mode_checked(context).map_err(|_| "current mode unavailable")?;
    let (remove, activate) = affinity_generation_mismatches(&current, mode, &states);
    if revoked.is_empty() && remove.is_empty() && activate.is_empty() {
        return Ok(());
    }
    let store = crate::memory::open_store_under_gate(context, &current, None)?;
    if !revoked.is_empty() {
        let refs: Vec<_> = revoked.iter().map(String::as_str).collect();
        store.mark_scopes_revoking(&refs).map_err(|_| "affinity fence unavailable")?;
    }
    reconcile_affinity_generations_locked(context, &current, &store)
}

pub(super) fn drain_pending_before_mutation(
    context: &RuntimeContext,
    _interaction_gate: &std::fs::File,
) -> Result<(), SocialError> {
    if matches!(mode_checked(context), Err(SocialError::RetiredMode(_))) {
        let record = read_record(&context.without_read_retries())
            .map_err(SocialError::Unavailable)?;
        stop_pairs(&record).map_err(SocialError::Unavailable)?;
        access::validate_binding(&record).map_err(SocialError::Unavailable)?;
        if !pending_entries(&record)
            .map_err(SocialError::Unavailable)?
            .is_empty()
        {
            return Err(SocialError::Unavailable(
                "pending access repair must finish before changing retired mode".into(),
            ));
        }
        return Ok(());
    }
    let (_, failures) = repair_batch(context, None).map_err(SocialError::Unavailable)?;
    if failures.is_empty() {
        Ok(())
    } else {
        Err(SocialError::Unavailable(format!(
            "an earlier access change's revocation did not finish, nothing was written: {}",
            failures.join("; ")
        )))
    }
}

pub(crate) fn finish_pending_before_change(
    context: &RuntimeContext,
    interaction_gate: &std::fs::File,
) -> Result<access::LedgerObservation, SocialError> {
    finish_pending_before_change_with(
        context,
        interaction_gate,
        StopTracker::global(),
        default_stopper(),
    )
}

pub(crate) fn finish_pending_before_change_with(
    context: &RuntimeContext,
    _interaction_gate: &std::fs::File,
    _tracker: &Arc<StopTracker>,
    _stopper: &Arc<dyn SessionStopper>,
) -> Result<access::LedgerObservation, SocialError> {
    let (_, failures) =
        repair_batch(context, None)
            .map_err(SocialError::Unavailable)?;
    if failures.is_empty() {
        Ok(access::LedgerObservation::capture(context))
    } else {
        Err(SocialError::Unavailable(format!(
            "an earlier access change's revocation did not finish, nothing was written: {}",
            failures.join("; ")
        )))
    }
}

pub(crate) fn finish_pending_revocations(
    context: &RuntimeContext,
) -> Result<(Vec<String>, Vec<String>), SocialError> {
    finish_pending_revocations_with(context, StopTracker::global(), default_stopper())
}

pub(crate) fn finish_pending_revocations_with(
    context: &RuntimeContext,
    _tracker: &Arc<StopTracker>,
    _stopper: &Arc<dyn SessionStopper>,
) -> Result<(Vec<String>, Vec<String>), SocialError> {
    let _lease = crate::restore::access_lease(context).map_err(SocialError::Unavailable)?;
    // Only a single, valid idle snapshot may bypass the locked read.
    if read_record(&context.without_read_retries()).is_ok_and(|record| {
        record["pending"].as_array().is_some_and(Vec::is_empty)
            && access::validate_binding(&record).is_ok()
            && record.get("stops").is_none_or(|stops| stops.as_array().is_some_and(Vec::is_empty))
    }) {
        let db_exists =
            crate::memory::db_exists_for_runtime(context).map_err(SocialError::Unavailable)?;
        if !db_exists {
            return Ok((Vec::new(), Vec::new()));
        }
        let needs_affinity_reconcile = {
            match read_affinity_generation_states_ro(context).map_err(SocialError::Unavailable)? {
                None => false,
                Some(states) if states.is_empty() => false,
                Some(states) => {
                    let current = context
                        .load_config_requiring_settings()
                        .map_err(SocialError::Unavailable)?;
                    if !current.is_object()
                        || current.as_object().is_none_or(serde_json::Map::is_empty)
                    {
                        false
                    } else {
                        let current_mode = mode_checked(context)?;
                        let (rev, act) =
                            affinity_generation_mismatches(&current, current_mode, &states);
                        !rev.is_empty() || !act.is_empty()
                    }
                }
            }
        };
        if !needs_affinity_reconcile {
            return Ok((Vec::new(), Vec::new()));
        }
    }
    let _interaction = crate::closed_agent::lock(context).map_err(SocialError::Unavailable)?;
    repair_batch(context, None)
        .map_err(SocialError::Unavailable)
}

pub(crate) fn live_restart(context: &RuntimeContext, target: &[String]) -> Value {
    let Ok(path) = context.resolve_path(
        RuntimeArea::Data,
        &format!("logs/{}", crate::lifecycle::OwnerRole::Live.lock_file()),
        PathIntent::ReadOptionalFile,
    ) else {
        return json!({
            "state": "unknown",
            "reason": "the live owner gate is unavailable",
        });
    };
    match std::fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return json!({
                "state": "none",
                "reason": "no live process runs; the next start serves rollout.rustGroups",
            });
        }
        Ok(meta) if meta.is_file() && !crate::guarded_file::is_link(&meta) => {}
        _ => {
            return json!({
                "state": "unknown",
                "reason": "the live owner gate is unavailable",
            });
        }
    }
    let mut backend = crate::lifecycle::LiveLifecycle;
    match crate::lifecycle::LifecycleBackend::probe_owner(
        &mut backend,
        context.data_dir(),
        crate::lifecycle::OwnerRole::Live,
        crate::lifecycle::ProbeMode::Existing,
    ) {
        crate::lifecycle::OwnerProbe::Free { .. } => {
            json!({
                "state": "none",
                "reason": "no live process runs; the next start serves rollout.rustGroups",
            })
        }
        crate::lifecycle::OwnerProbe::Held {
            marker: Some(marker),
        } if marker.role == crate::lifecycle::OwnerRole::Live.as_str() => {
            let serving = marker.groups.clone().unwrap_or_default();
            let canonical = |list: &[String]| {
                let mut keys: Vec<String> = list
                    .iter()
                    .filter_map(|entry| canonical_key(entry))
                    .collect();
                keys.sort();
                keys.dedup();
                keys
            };
            if canonical(serving.as_slice()) == canonical(target) {
                json!({
                    "state": "none",
                    "serving": serving,
                    "reason": "the live process already serves rollout.rustGroups",
                })
            } else {
                json!({
                    "state": "required",
                    "serving": serving,
                    "reason": LIVE_RESTART_REASON,
                })
            }
        }
        _ => json!({
            "state": "unknown",
            "reason": "the live owner cannot be identified",
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation_state::update_raw;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct TestDir(std::path::PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let safe: String = label
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                .collect();
            let dir = crate::install_root::development_root(std::env::temp_dir().join(format!(
                "her-social-state-{}-{}-{safe}",
                std::process::id(),
                crate::parity_clock::now_ms()
            )));
            let _ = std::fs::remove_dir_all(&dir);
            for sub in ["config", "data", "resources", "logs"] {
                std::fs::create_dir_all(dir.join(sub)).unwrap();
            }
            Self(dir)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn test_context(root: &TestDir, mut cfg: Value) -> RuntimeContext {
        if cfg
            .get("consoleToken")
            .and_then(Value::as_str)
            .map(str::trim)
            .is_none_or(str::is_empty)
        {
            cfg["consoleToken"] = json!("synthetic-social-state-test-token");
        }
        std::fs::write(
            root.0.join("config/config.json"),
            serde_json::to_string_pretty(&cfg).unwrap(),
        )
        .unwrap();
        std::fs::write(
            root.0.join("data/social-v2.json"),
            r#"{"paused":false,"conversations":{}}"#,
        )
        .unwrap();
        std::fs::write(
            root.0.join("dependencies.json"),
            json!({
                "model": "http://127.0.0.1:1",
                "onebot": "http://127.0.0.1:1"
            })
            .to_string(),
        )
        .unwrap();
        RuntimeContext::from_root(&root.0).unwrap()
    }

    #[test]
    fn participation_compares_only_the_current_target() {
        let root = TestDir::new("participation-target");
        let context = test_context(&root, json!({}));
        write_role_state(&context, Some("alice"), "active").unwrap();
        set_paused(&context, true, Some(false)).unwrap();
        set_role_mode(&context, "silent", Some("active")).unwrap();
        assert_eq!(
            role_state(&context).unwrap(),
            json!({"role": "alice", "mode": "silent"})
        );
        assert!(matches!(
            set_role_mode(&context, "active", Some("active")),
            Err(SocialError::Conflict(_))
        ));
        assert!(matches!(
            set_paused(&context, true, Some(false)),
            Err(SocialError::Conflict(_))
        ));
        set_paused(&context, false, Some(true)).unwrap();
        assert_eq!(role_state(&context).unwrap()["mode"], "silent");
    }

    #[test]
    fn pause_serializes_with_mode_until_reminder_maintenance_finishes() {
        let root = TestDir::new("participation-schedule");
        let context = test_context(&root, json!({}));
        // The store skips locking entirely when the schedule file is absent.
        std::fs::write(root.0.join("data/schedule.json"), r#"{"version":1,"items":[]}"#).unwrap();
        let schedule = context.open_locked_file(RuntimeArea::Data, "locks/schedule.lock").unwrap();
        std::thread::scope(|threads| {
            let writer = threads.spawn(|| set_paused(&context, true, Some(false)));
            let path = root.0.join("data/social-v2.json");
            let published = loop {
                if let Ok(bytes) = std::fs::read(&path) {
                    let doc: Value = serde_json::from_slice(&bytes).unwrap();
                    if doc["paused"] == true {
                        break true;
                    }
                }
                if writer.is_finished() {
                    break false;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            };
            let locked = crate::closed_agent::try_lock(&context).unwrap().is_none();
            drop(schedule);
            writer.join().unwrap().unwrap();
            assert!(published && locked, "another mode writer could overtake the paused flag");
        });
    }

    #[test]
    fn pause_takes_the_restore_writer_gate_before_the_interaction_lock() {
        let root = TestDir::new("participation-restore-order");
        let context = test_context(&root, json!({}));
        std::fs::write(root.0.join("data/schedule.json"), r#"{"version":1,"items":[]}"#).unwrap();
        let restore = context
            .open_locked_file(RuntimeArea::Data, "locks/restore-writers.lock")
            .unwrap();
        let schedule = context
            .open_locked_file(RuntimeArea::Data, "locks/schedule.lock")
            .unwrap();
        std::thread::scope(|threads| {
            let writer = threads.spawn(|| set_paused(&context, true, Some(false)));
            crate::restore::wait_until_writer_gate_contended(&[writer.thread().id()]);
            assert!(
                crate::closed_agent::try_lock(&context).unwrap().is_some(),
                "set_paused held the interaction lock while waiting for restore writers"
            );
            drop(restore);
            drop(schedule);
            writer.join().unwrap().unwrap();
        });
    }

    #[test]
    fn observation_cap_receipt_survives_an_unavailable_lease_probe() {
        let root = TestDir::new("observation-cap-lease-probe");
        let context = test_context(&root, json!({}));
        let key = "group:42";
        let turn = "fixture-turn";
        let agent = "fixture-agent";
        let epoch = token_epoch(agent);
        let console = "fixture-console";
        let request = "fixture-wait";
        let budget = crate::pipeline::Reserved2Budget {
            deadline: 1000,
            cap_ms: 100,
            began: 900,
            ceiling: 1000,
        };
        let state = ConversationState::for_runtime(&context);
        state
            .update(key, |conv| {
                conv.set_token(agent);
                conv.set_field(
                    "activeWait",
                    json!({"console":console,"id":request,"purpose":"messages","epoch":epoch,"turn":turn}),
                );
                Ok(())
            })
            .unwrap();
        // A non-file witness deterministically exercises the same unavailable
        // probe result as a selected witness path disappearing during retirement.
        std::fs::create_dir_all(root.0.join("data").join(wait_live_path(console, request)))
            .unwrap();
        assert!(observation_wait_turn(&context, key).is_err());
        assert!(check_observation_at_cap(&context, key, turn, Some(budget)).is_err());
        assert!(!observation_at_cap(&context, key, turn, Some(budget)));

        state
            .update(key, |conv| {
                conv.wake_lifecycle_mut().set_turn_budget_ended(turn);
                conv.set_field(
                    "waitBudget",
                    json!({"scope":format!("{epoch}:{turn}"),"observationDeadline":budget.deadline}),
                );
                Ok(())
            })
            .unwrap();
        assert!(observation_wait_turn(&context, key).is_err());
        assert_eq!(
            check_observation_at_cap(&context, key, turn, Some(budget)),
            Ok(true)
        );
        assert!(!observation_at_cap(
            &context,
            key,
            "different-turn",
            Some(budget)
        ));
        assert!(!observation_at_cap(
            &context,
            key,
            turn,
            Some(crate::pipeline::Reserved2Budget {
                deadline: 1001,
                ceiling: 1001,
                ..budget
            }),
        ));

        state
            .update(key, |conv| {
                let mut replacement = conv.field("activeWait").unwrap().clone();
                replacement["purpose"] = json!("reply");
                conv.set_field("activeWait", replacement);
                Ok(())
            })
            .unwrap();
        assert!(!observation_at_cap(&context, key, turn, Some(budget)));
        let replacement = hold_test_observation_wait(&context, key, agent, "different-turn");
        assert_eq!(
            observation_wait_turn(&context, key),
            Ok(Some("different-turn".into()))
        );
        assert!(!observation_at_cap(&context, key, turn, Some(budget)));
        drop(replacement);
        assert_eq!(observation_wait_turn(&context, key), Ok(None));
        assert!(!observation_at_cap(&context, key, turn, Some(budget)));
        state
            .update(key, |conv| {
                conv.remove_field("activeWait");
                Ok(())
            })
            .unwrap();
        assert!(observation_at_cap(&context, key, turn, Some(budget)));
        #[cfg(windows)]
        {
            // The console may atomically publish while the first social read
            // resolves its path. A transient failure must allow a fresh proof.
            let refused = std::rc::Rc::new(std::cell::Cell::new(false));
            let hit = refused.clone();
            crate::runtime::BEFORE_CANONICALIZE.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move |path| {
                    if path
                        .file_name()
                        .is_some_and(|name| name == "social-v2.json")
                        && !hit.replace(true)
                    {
                        return Err(std::io::Error::from_raw_os_error(32));
                    }
                    Ok(())
                }));
            });
            let observed = observation_at_cap(&context, key, turn, Some(budget));
            crate::runtime::BEFORE_CANONICALIZE.with(|slot| *slot.borrow_mut() = None);
            assert!(refused.get());
            assert!(observed);
        }
        state
            .update(key, |conv| {
                conv.rotate_token();
                Ok(())
            })
            .unwrap();
        assert!(!observation_at_cap(&context, key, turn, Some(budget)));
        std::fs::write(root.0.join("data/social-v2.json"), b"invalid json").unwrap();
        assert!(check_observation_at_cap(&context, key, turn, Some(budget)).is_err());
        assert!(!observation_at_cap(&context, key, turn, Some(budget)));
    }

    // Observe only synchronous calls from the operation under test.
    thread_local! {
        static DIRECT_STOPS: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    }

    pub(super) fn observe_direct_stop() {
        if let Some(count) = DIRECT_STOPS.get() {
            DIRECT_STOPS.set(Some(count + 1));
        }
    }

    fn assert_no_direct_stop(run: impl FnOnce()) {
        struct Scope;
        impl Drop for Scope {
            fn drop(&mut self) {
                DIRECT_STOPS.set(None);
            }
        }

        assert!(DIRECT_STOPS.get().is_none());
        let _scope = Scope;
        DIRECT_STOPS.set(Some(0));
        run();
        assert_eq!(DIRECT_STOPS.get(), Some(0), "unexpected direct session stop");
    }

    struct FakeStopper {
        allow_stop: AtomicBool,
        stopped: Mutex<Vec<(String, String)>>,
    }

    impl FakeStopper {
        fn new(allow_stop: bool) -> Arc<Self> {
            Arc::new(Self {
                allow_stop: AtomicBool::new(allow_stop),
                stopped: Mutex::new(Vec::new()),
            })
        }

        fn recorded_stops(&self) -> Vec<(String, String)> {
            self.stopped.lock().unwrap().clone()
        }
    }

    impl SessionStopper for FakeStopper {
        fn stop_and_archive(
            &self,
            _context: &RuntimeContext,
            _cfg: &Value,
            key: &str,
            session_id: &str,
        ) -> Result<(), String> {
            self.stopped
                .lock()
                .unwrap()
                .push((key.to_string(), session_id.to_string()));
            if self.allow_stop.load(Ordering::SeqCst) {
                Ok(())
            } else {
                Err("fake session stop failed".to_string())
            }
        }
    }

    #[test]
    fn authority_predicates_enforce_owner_tokens_and_canonical_keys() {
        assert_eq!(
            owner_conversation(&json!({ "ownerQQ": 10001 })).as_deref(),
            Some("private:10001")
        );
        assert_eq!(
            owner_conversation(&json!({ "ownerQQ": "1" })).as_deref(),
            Some("private:1")
        );
        assert_eq!(owner_conversation(&json!({ "ownerQQ": 1.5 })), None);
        assert_eq!(owner_conversation(&json!({ "ownerQQ": 0 })), None);
        assert_eq!(owner_conversation(&json!({ "ownerQQ": "bad" })), None);

        assert_eq!(canonical_key(" group:0042 ").as_deref(), Some("group:42"));
        assert_eq!(canonical_key("private:0"), None);
        let beyond_js_safe = format!("group:{}", 1u64 << 53);
        assert_eq!(canonical_key(&beyond_js_safe), None);

        let cfg = json!({
            "ownerQQ": 7001,
            "allow": { "groups": [42, "100"], "private": ["7001"] },
            "deny": { "groups": [100] },
            "socialV2": { "tools": { "sendGroup": true, "setStickerRemark": false } }
        });
        assert!(inbound_admitted(&cfg, "group:42"));
        assert!(!inbound_admitted(&cfg, "group:100"));
        assert!(!inbound_admitted(&cfg, "group:43"));
        assert_eq!(admitted_ids(&cfg, "group"), vec!["42".to_string()]);
        assert!(access_allowed(&cfg, Mode::ClosedAgent, "private:7001"));
        assert!(!access_allowed(&cfg, Mode::ClosedAgent, "group:42"));
        assert!(approved_group_allowed(&cfg, "group:42", "hello"));
        assert!(!approved_group_allowed(&cfg, "private:7001", "hello"));
        assert!(!approved_group_allowed(&cfg, "group:042", "hello"));
        assert!(reserved2_menu_tool(
            &cfg,
            Some("group:42"),
            "qq_send_group_message"
        ));
        assert!(!reserved2_menu_tool(
            &cfg,
            Some("private:7001"),
            "qq_send_group_message"
        ));
        assert!(!reserved2_menu_tool(
            &cfg,
            Some("group:42"),
            "qq_set_sticker_remark"
        ));

        let root = TestDir::new("authority");
        let context = test_context(&root, cfg.clone());
        let first = ensure_or_rotate(&context, "private:7001", false).unwrap();
        assert!(owner_holds_token(&context, &cfg, "private:7001", &first).unwrap());
        assert!(!owner_holds_token(&context, &cfg, "group:42", &first).unwrap());
        assert!(!holds_token(&context, "private:7001", "wrong-token").unwrap());
        let rotated = ensure_or_rotate(&context, "private:7001", true).unwrap();
        assert_ne!(rotated, first);
        assert_ne!(generation(&rotated), generation(&first));
        assert!(!holds_token(&context, "private:7001", &first).unwrap());
        assert!(holds_token(&context, "private:7001", &rotated).unwrap());
        let after = revoke_if_current(&context, "private:7001", &rotated)
            .unwrap()
            .expect("matching token rotates");
        assert_ne!(after, rotated);
        assert!(!holds_token(&context, "private:7001", &rotated).unwrap());
        assert_eq!(token(&context, "private:7001").unwrap(), Some(after));

        // Corrupt social-v2.json must fail closed even when presented token is empty or non-owner.
        std::fs::write(root.0.join("data/social-v2.json"), "{corrupt").unwrap();
        assert!(matches!(
            holds_token(&context, "private:7001", ""),
            Err(SocialError::Storage(_))
        ));
        assert!(matches!(
            owner_holds_token(&context, &cfg, "group:42", ""),
            Err(SocialError::Storage(_))
        ));
    }

    fn assert_session_retired(context: &RuntimeContext, key: &str, old_token: &str, id: &str) {
        assert!(!holds_token(context, key, old_token).unwrap());
        assert!(!live_sessions(context).unwrap().contains_key(key));
        let prior = BTreeMap::from([(key.to_owned(), generation(old_token))]);
        let archived = crate::harness::store::Store::live_sessions(context, prior).unwrap();
        assert_eq!(archived.get(key).map(String::as_str), Some(id));
    }

    fn check_busy_inventory(
        label: &str,
        change: fn(&RuntimeContext, &str) -> Result<Value, SocialError>,
    ) {
        use crate::harness::store::{seed_session, INSPECT_BUSY_TIMEOUT_OBSERVER};

        struct Observer;
        impl Drop for Observer {
            fn drop(&mut self) {
                INSPECT_BUSY_TIMEOUT_OBSERVER.with(|slot| *slot.borrow_mut() = None);
            }
        }

        let root = TestDir::new(label);
        let context = test_context(&root, json!({"allow":{"groups":[42]}}));
        let key = "group:42";
        let original = ensure_or_rotate(&context, key, false).unwrap();
        seed_session(&context, key, "prior", &original);
        let before = context.read_social_state().unwrap();
        let mode = mode_stamp(&context).unwrap();
        let writer = rusqlite::Connection::open(context.data_dir().join("conversations.db")).unwrap();
        writer.execute_batch("PRAGMA journal_mode=DELETE; BEGIN EXCLUSIVE").unwrap();

        let waits = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let observed = waits.clone();
        INSPECT_BUSY_TIMEOUT_OBSERVER.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |ms| observed.borrow_mut().push(ms)));
        });
        let observer = Observer;
        let refused = change(&context, key);
        drop(observer);
        writer.execute_batch("ROLLBACK").unwrap();
        drop(writer);

        assert_eq!(refused.unwrap_err().http_status(), 503);
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        assert_eq!(reopened.read_social_state().unwrap(), before);
        assert_eq!(mode_stamp(&reopened).unwrap(), mode);
        assert_eq!(live_sessions(&reopened).unwrap()[key], "prior");
        assert_eq!(crate::turn_ledger::reset_count(&reopened, key).unwrap(), 0);
        change(&reopened, key).unwrap();
        assert_session_retired(&reopened, key, &original, "prior");
        assert_eq!(*waits.borrow(), [0], "inventory queued under the social gate");
    }

    #[test]
    fn local_inventory_mode_change_has_no_busy_wait() {
        check_busy_inventory("inventory-mode", |context, _| {
            set_mode(context, "chatonly", None, None)
        });
    }

    #[test]
    fn local_inventory_reset_has_no_busy_wait() {
        check_busy_inventory("inventory-reset", reset_conversation);
    }

    #[test]
    fn local_inventory_clear_has_no_busy_wait() {
        check_busy_inventory("inventory-clear", clear_history);
    }

    #[cfg(windows)]
    #[test]
    fn local_inventory_refuses_a_transient_sidecar_conflict_without_retrying() {
        use crate::runtime::BEFORE_CANONICALIZE;
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;

        struct Observer;
        impl Drop for Observer {
            fn drop(&mut self) {
                BEFORE_CANONICALIZE.with(|slot| *slot.borrow_mut() = None);
            }
        }

        let root = TestDir::new("inventory-sidecar");
        let context = test_context(&root, json!({"allow":{"groups":[42]}}));
        let key = "group:42";
        let original = ensure_or_rotate(&context, key, false).unwrap();
        crate::harness::store::seed_session(&context, key, "prior", &original);
        let sidecar = context.data_dir().join("conversations.db-journal");
        std::fs::write(&sidecar, []).unwrap();
        let target = sidecar.clone();
        let attempts = std::rc::Rc::new(std::cell::Cell::new(0));
        let visits = attempts.clone();
        BEFORE_CANONICALIZE.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |path| {
                if path == target {
                    visits.set(visits.get() + 1);
                    if visits.get() == 1 {
                        // Return a real sharing error once. A retry would find the file available.
                        let _held = std::fs::OpenOptions::new().read(true).share_mode(0).open(path)?;
                        let error = std::fs::File::open(path).unwrap_err();
                        assert_eq!(error.raw_os_error(), Some(ERROR_SHARING_VIOLATION as i32));
                        return Err(error);
                    }
                }
                Ok(())
            }));
        });
        let observer = Observer;
        let refused = set_mode(&context, "chatonly", None, None);
        drop(observer);
        assert_eq!(attempts.get(), 1, "inventory retried the locked sidecar");
        assert_eq!(refused.unwrap_err().http_status(), 503);
        std::fs::remove_file(sidecar).unwrap();
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        assert_eq!(mode_checked(&reopened).unwrap(), Mode::Mimic);
        assert_eq!(live_sessions(&reopened).unwrap()[key], "prior");
        set_mode(&reopened, "chatonly", None, None).unwrap();
        assert_session_retired(&reopened, key, &original, "prior");
    }

    fn check_local_mode_change(initial: Mode, next_preset: &str) {
        let root = TestDir::new(&format!("local-mode-{}", initial.as_str()));
        let cfg = json!({"ownerQQ":7001,"allow":{"groups":[42],"private":[7001]}});
        let context = test_context(&root, cfg.clone());
        let key = "private:7001";
        set_mode(&context, initial.as_str(), Some(&json!("p1")), None).unwrap();
        let before = mode_stamp(&context).unwrap();
        let original = ensure_or_rotate(&context, key, false).unwrap();
        crate::harness::store::seed_session(&context, key, "prior", &original);
        assert!(owner_holds_token(&context, &cfg, key, &original).unwrap());

        assert_no_direct_stop(|| {
            set_mode(&context, "closed-agent", Some(&json!(next_preset)), None).unwrap();

            let reopened = RuntimeContext::from_root(&root.0).unwrap();
            let after = mode_stamp(&reopened).unwrap();
            assert_eq!(after.mode, Mode::ClosedAgent);
            assert_eq!(after.closed_agent_preset, next_preset);
            assert_ne!(after.revision(), before.revision());
            assert_session_retired(&reopened, key, &original, "prior");
            let current = token(&reopened, key).unwrap().unwrap();
            assert!(owner_holds_token(&reopened, &cfg, key, &current).unwrap());
            assert!(access_allowed(&cfg, after.mode, key));
            assert!(!access_allowed(&cfg, after.mode, "group:42"));
        });
    }

    #[test]
    fn local_retirement_mode_change() {
        check_local_mode_change(Mode::Mimic, "p1");
    }

    #[test]
    fn local_retirement_active_admin_preset_change() {
        check_local_mode_change(Mode::ClosedAgent, "p2");
    }

    fn check_local_reset(clear: bool) {
        use crate::harness::store::{seed_session, verbatim};
        use crate::turn_ledger::{read_turn, reset_count, Recorder, State};

        let root = TestDir::new(if clear { "local-clear" } else { "local-reset" });
        let cfg = json!({"allow":{"groups":[42]}});
        let context = test_context(&root, cfg.clone());
        let key = "group:42";
        let incoming = |ctx: &RuntimeContext, event| {
            record_reserved2_incoming(ctx, &cfg, key, event, json!({"text":"fixture","time":1000}))
                .unwrap()
        };
        let first = incoming(&context, "first");
        let original = ensure_or_rotate(&context, key, false).unwrap();
        seed_session(&context, key, "prior", &original);
        let turn = Recorder::begin_reserved2(&context, key, "harness", "manual", &generation(&original), &[])
            .unwrap();
        turn.unknown("harness-interrupted", "fixture").unwrap();
        assert_eq!(read_turn(&context, &turn.id).unwrap().unwrap().state, State::Paused);
        assert!(verbatim::has_transcript(&context, key).unwrap());

        assert_no_direct_stop(|| {
            let reply = if clear {
                clear_history(&context, key)
            } else {
                reset_conversation(&context, key)
            }
            .unwrap();
            assert_eq!(reply["archived"], "prior");

            let reopened = RuntimeContext::from_root(&root.0).unwrap();
            assert_session_retired(&reopened, key, &original, "prior");
            assert_eq!(reset_count(&reopened, key).unwrap(), 1);
            let old = read_turn(&reopened, &turn.id).unwrap().unwrap();
            assert_eq!(old.state, State::Cancelled);
            assert_eq!(old.outcome_reason, "session-reset");
            assert_eq!(verbatim::has_transcript(&reopened, key).unwrap(), !clear);
            assert_eq!(incoming(&reopened, "second"), first + 1);
        });
    }

    #[test]
    fn local_retirement_single_reset() {
        check_local_reset(false);
    }

    #[test]
    fn local_retirement_confirmed_clear() {
        check_local_reset(true);
    }

    #[test]
    fn canonical_mode_rewrites_preserve_revision_tokens_and_stored_bytes_until_write() {
        for (old, canonical) in [("chat", "chatonly"), ("reserved2", "mimic")] {
            let root = TestDir::new(canonical);
            let context = test_context(&root, json!({"allow":{"groups":[42]}}));
            let path = root.0.join("data/mode.json");
            let original = format!(r#"{{ "extra": true, "revision":"original", "mode":"{old}" }}"#);
            std::fs::write(&path, &original).unwrap();
            let key = "group:42";
            let tok = ensure_or_rotate(&context, key, false).unwrap();
            crate::harness::store::seed_session(&context, key, "mode-session", &tok);
            let before = mode_stamp(&context).unwrap();
            assert_eq!(mode_checked(&context).unwrap().as_str(), canonical);
            assert_eq!(std::fs::read(&path).unwrap(), original.as_bytes());
            for input in [old, canonical] {
                assert_no_direct_stop(|| {
                    let reply = set_mode(&context, input, Some(&json!("unused")), None).unwrap();
                    assert_eq!(reply["mode"], canonical);
                });
                let stored: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                assert_eq!(stored["mode"], canonical);
                assert_eq!(stored["revision"], "original");
                assert_eq!(mode_stamp(&context).unwrap(), before);
                assert_eq!(token(&context, key).unwrap().as_deref(), Some(tok.as_str()));
                assert_eq!(
                    crate::social_state::live_sessions(&context).unwrap().remove(key).as_deref(),
                    Some("mode-session")
                );
            }
        }
    }

    #[test]
    fn mode_defaults_and_optional_nulls_preserve_a_live_generation() {
        let root = TestDir::new("mode-defaults");
        let context = test_context(&root, json!({"allow":{"groups":[42]}}));
        let key = "group:42";
        let token_before = ensure_or_rotate(&context, key, false).unwrap();
        let path = root.0.join("data/mode.json");
        let before = mode_stamp(&context).unwrap();
        for doc in [None, Some("{}"), Some(r#"{"mode":"reserved2","closedAgentPreset":null,"revision":null}"#)] {
            if let Some(text) = doc {
                std::fs::write(&path, text).unwrap();
            }
            assert_eq!(mode_stamp(&context).unwrap(), before);
            set_mode(&context, "mimic", None, None).unwrap();
            assert_eq!(mode_stamp(&context).unwrap(), before);
            assert_eq!(token(&context, key).unwrap().as_deref(), Some(token_before.as_str()));
        }
        for invalid in [r#"{"mode":"mimic","revision":false}"#, r#"{"conversations":{"group:42":"reserved"}}"#] {
            std::fs::write(&path, invalid).unwrap();
            assert!(set_mode(&context, "mimic", None, None).is_err());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), invalid);
            assert_eq!(token(&context, key).unwrap().as_deref(), Some(token_before.as_str()));
        }
        std::fs::write(&path, r#"{"mode":"reserved"}"#).unwrap();
        assert!(mode_checked(&context).is_err());
        set_mode(&context, "chatonly", None, None).unwrap();
        assert_eq!(mode_checked(&context).unwrap(), Mode::ChatOnly);
        assert_ne!(token(&context, key).unwrap().as_deref(), Some(token_before.as_str()));
    }

    #[test]
    fn mode_stamp_uses_effective_preset_and_revision_and_rejects_invalid_data() {
        let root = TestDir::new("mode-stamp");
        let context = test_context(&root, json!({}));
        let path = root.0.join("data/mode.json");
        let snapshot = |doc: &str| {
            std::fs::write(&path, doc).unwrap();
            mode_stamp(&context)
        };
        let default = mode_stamp(&context).unwrap();
        assert_eq!(snapshot(r#"{"mode":"reserved2","revision":""}"#).unwrap(), default);
        assert_eq!(snapshot(r#"{"mode":"simulation","closedAgentPreset":"x"}"#).unwrap(), default);
        let closed = snapshot(r#"{"mode":"closed-agent","closedAgentPreset":"a"}"#).unwrap();
        assert_ne!(closed, default);
        assert_eq!(
            snapshot(r#"{"mode":"closed-agent","closedAgentPreset":null,"revision":null}"#).unwrap(),
            snapshot(r#"{"mode":"closed-agent","closedAgentPreset":"","revision":""}"#).unwrap()
        );
        assert_ne!(snapshot(r#"{"mode":"closed-agent","closedAgentPreset":"b"}"#).unwrap(), closed);
        assert_ne!(snapshot(r#"{"mode":"closed-agent","closedAgentPreset":"a","revision":"r"}"#).unwrap(), closed);
        for invalid in [r#"{"mode":"chat","revision":false}"#, r#"{"mode":"reserved"}"#, "{"] {
            assert!(snapshot(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn mode_change_busy_transport_or_inbox_preserves_tokens_and_queued_input_until_retry() {
        use crate::schedule::{Creator, ItemStatus, NewItem, PendingApprovalRequest, Repeat, ScheduleStore};

        let root = TestDir::new("mode-authority-busy");
        let context = test_context(&root, json!({"ownerQQ":7001,"allow":{"groups":[42],"private":[7001]}}));
        set_mode(&context, "mimic", None, None).unwrap();
        let key = "group:42";
        let original = ensure_or_rotate(&context, key, false).unwrap();
        crate::harness::store::seed_session(&context, key, "mode-session", &original);
        let store = ScheduleStore::new(&context);
        let now = crate::parity_clock::now_ms();
        let active = store
            .create(
                NewItem {
                    creator: Creator::Her,
                    conversation: "private:7001".into(),
                    text: "喝水".into(),
                    at: now + 60_000,
                    repeat: Repeat::Once,
                    target_user_id: None,
                    target_name: None,
                },
                now,
            )
            .unwrap();
        store
            .request_group_approval(
                PendingApprovalRequest::Create(NewItem {
                    creator: Creator::Her,
                    conversation: key.into(),
                    text: "待审批提醒".into(),
                    at: now + 120_000,
                    repeat: Repeat::Once,
                    target_user_id: Some("1001".into()),
                    target_name: Some("审批对象".into()),
                }),
                now,
            )
            .unwrap();
        let admission = capture_admission(&context, key).unwrap();
        let journal = crate::inbound::Journal::open(&context).unwrap();
        let event = "group:42|message:1";
        journal.record_received_with_admission_sync(event, key, "{}", now_ms(), Some(&admission)).unwrap();
        let processing = "group:42|message:2";
        journal.record_received_with_admission_sync(processing, key, "{}", now_ms(), Some(&admission)).unwrap();
        journal.mark_processing(&[processing.to_string()], now_ms()).unwrap();
        let backfilled = "group:42|message:3";
        journal.record_backfilled(backfilled, key, "{}", now_ms(), now_ms()).unwrap();
        drop(journal);

        let inbox_db = root.0.join("data/inbound.db");
        let state = |event_key: &str| -> (String, String) {
            let conn = rusqlite::Connection::open(&inbox_db).unwrap();
            conn.query_row(
                "SELECT stage, origin FROM inbound_events WHERE event_key = ?1",
                [event_key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
        };
        let queued = || crate::inbound::Journal::open(&context).unwrap().replayable().unwrap();
        assert_eq!(queued().len(), 1);

        let reminder_state = || {
            (
                store.item(&active.id).unwrap().unwrap().status,
                store.pending_approvals().unwrap().len(),
            )
        };
        let assert_preserved = || {
            assert_eq!(mode_checked(&context).unwrap(), Mode::Mimic);
            assert_eq!(token(&context, key).unwrap().as_deref(), Some(original.as_str()));
            assert_eq!(
                live_sessions(&context).unwrap().get(key).map(String::as_str),
                Some("mode-session")
            );
            let replayable = queued();
            assert_eq!(replayable.len(), 1);
            assert_eq!(replayable[0].event_key, event);
            assert_eq!(state(event), ("received".to_string(), "live".to_string()));
            assert_eq!(state(processing), ("processing".to_string(), "live".to_string()));
            assert_eq!(state(backfilled), ("backfilled".to_string(), "backfill".to_string()));
            assert_eq!(reminder_state(), (ItemStatus::Active, 1));
        };
        let change = || set_mode(&context, "closed-agent", None, None);
        let assert_rejected = || {
            assert_no_direct_stop(|| assert_eq!(change().unwrap_err().http_status(), 503));
        };

        let guard = context.authority_gate().unwrap();
        assert_rejected();
        drop(guard);
        assert_preserved();

        let inbox = rusqlite::Connection::open(&inbox_db).unwrap();
        let blocker = rusqlite::Transaction::new_unchecked(
            &inbox,
            rusqlite::TransactionBehavior::Immediate,
        )
        .unwrap();
        assert_rejected();
        assert_preserved();
        blocker.commit().unwrap();
        drop(inbox);

        assert_no_direct_stop(|| {
            let err = crate::inbound::Journal::publish_mode_change(&context, now_ms(), || {
                Err("synthetic social publish failed".to_string())
            }).unwrap_err();
            assert_eq!(err, "synthetic social publish failed");
        });
        assert_preserved();

        assert_no_direct_stop(|| {
            change().unwrap();
        });
        assert_eq!(mode_checked(&context).unwrap(), Mode::ClosedAgent);
        assert_session_retired(&context, key, &original, "mode-session");
        assert!(queued().is_empty());
        assert_eq!(reminder_state(), (ItemStatus::Paused, 0));
        assert_eq!(state(processing), ("processing".to_string(), "live".to_string()));
        assert_eq!(state(backfilled), ("backfilled".to_string(), "backfill".to_string()));
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ModeWriteFault {
        Staging,
        Replacement,
        Acknowledgement,
    }

    fn check_mode_write_failure(fault: ModeWriteFault) {
        use crate::guarded_file::STEP_HOOK;
        use crate::inbound::Journal;
        use crate::schedule::{Creator, ItemStatus, NewItem, PendingApprovalRequest, Repeat, ScheduleStore};

        let phase = match fault {
            ModeWriteFault::Staging => "temp/sync",
            ModeWriteFault::Replacement => "leaf/replace",
            ModeWriteFault::Acknowledgement => "dir/sync",
        };
        let root = TestDir::new(&format!("mode-write-{phase}"));
        let context = test_context(&root, json!({"ownerQQ":7001,"allow":{"groups":[42],"private":[7001]}}));
        let key = "group:42";
        let expected = json!({"mode":"mimic","closedAgentPreset":"p1"});
        set_mode(&context, "mimic", Some(&json!("p1")), None).unwrap();
        let original = ensure_or_rotate(&context, key, false).unwrap();
        crate::harness::store::seed_session(&context, key, "prior", &original);
        let admission = capture_admission(&context, key).unwrap();
        let now = now_ms();
        let received = "group:42|message:1";
        let processing = "group:42|message:2";
        let backfill = "group:42|message:3";
        let journal = Journal::open(&context).unwrap();
        for event in [received, processing] {
            journal.record_received_with_admission_sync(event, key, "{}", now, Some(&admission)).unwrap();
        }
        journal.mark_processing(&[processing.to_owned()], now).unwrap();
        journal.record_backfilled(backfill, key, "{}", now, now).unwrap();
        drop(journal);
        let schedule = ScheduleStore::new(&context);
        let reminder = |conversation: &str| NewItem {
            creator: Creator::Her,
            conversation: conversation.to_owned(),
            text: "fixture".into(),
            at: now + 120_000,
            repeat: Repeat::Once,
            target_user_id: None,
            target_name: None,
        };
        let active = schedule.create(reminder("private:7001"), now).unwrap();
        let approval = schedule
            .request_group_approval(PendingApprovalRequest::Create(reminder(key)), now)
            .unwrap();
        let mode_path = context.data_dir().join("mode.json");
        let social_path = context.data_dir().join(SOCIAL_V2_FILE);
        let prior_mode = std::fs::read(&mode_path).unwrap();
        let prior_social = std::fs::read(&social_path).unwrap();

        // Target the real mode file even when its temporary file is staged before social.
        struct Steps(Option<Box<dyn FnMut(&'static str) -> std::io::Result<()>>>);
        impl Drop for Steps {
            fn drop(&mut self) {
                STEP_HOOK.with(|slot| slot.replace(self.0.take()));
            }
        }
        let steps = Steps(STEP_HOOK.with(|slot| slot.take()));
        let snapshot = std::rc::Rc::new(std::cell::RefCell::new(None));
        let seen = snapshot.clone();
        let ctx = context.clone();
        let previous = prior_mode.clone();
        STEP_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |step| {
                if step != phase || seen.borrow().is_some() {
                    return Ok(());
                }
                let data = ctx.data_dir();
                let mode = std::fs::read(data.join("mode.json"))?;
                let target = match fault {
                    ModeWriteFault::Staging | ModeWriteFault::Replacement => {
                        let mut mode_temp = false;
                        let mut social_temp = false;
                        for entry in std::fs::read_dir(data)? {
                            let name = entry?.file_name();
                            let name = name.to_string_lossy();
                            mode_temp |= name.starts_with(".mode.json.her-tmp.");
                            social_temp |= name.starts_with(".social-v2.json.her-tmp.");
                        }
                        mode_temp && (fault == ModeWriteFault::Staging || !social_temp)
                    }
                    ModeWriteFault::Acknowledgement => mode != previous,
                };
                if !target {
                    return Ok(());
                }
                if fault != ModeWriteFault::Staging {
                    assert!(matches!(ctx.try_authority_gate(), Err(e) if e == "runtime file is already locked"));
                    assert!(matches!(crate::conversation_state::try_acquire(&ctx), Err((503, _))));
                }
                *seen.borrow_mut() = Some((mode, std::fs::read(data.join(SOCIAL_V2_FILE))?));
                Err(std::io::Error::other("mode publication fixture"))
            }));
        });
        let change = |ctx: &RuntimeContext| set_mode(ctx, "closed-agent", Some(&json!("p2")), Some(&expected));
        assert_no_direct_stop(|| assert_eq!(change(&context).unwrap_err().http_status(), 503));
        drop(steps);
        let (mode_at_failure, social_at_failure) = snapshot.take().expect("mode write fault was not reached");
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        for entry in std::fs::read_dir(reopened.data_dir()).unwrap() {
            assert!(!entry.unwrap().file_name().to_string_lossy().contains(".her-tmp."));
        }
        let installed = fault == ModeWriteFault::Acknowledgement;
        assert_eq!(std::fs::read(&mode_path).unwrap(), mode_at_failure);
        assert!(std::fs::read(&social_path).unwrap() == social_at_failure);
        if fault == ModeWriteFault::Staging {
            assert!(social_at_failure == prior_social, "mode staging retired live authority");
            assert_eq!(live_sessions(&reopened).unwrap()[key], "prior");
        } else {
            assert_session_retired(&reopened, key, &original, "prior");
        }
        if installed {
            let current = mode_stamp(&reopened).unwrap();
            assert_eq!(current.mode, Mode::ClosedAgent);
            assert_eq!(current.closed_agent_preset, "p2");
            assert_ne!(current.revision(), admission.mode.revision());
            assert_eq!(change(&reopened).unwrap_err().http_status(), 409);
            assert_eq!(std::fs::read(&mode_path).unwrap(), mode_at_failure);
            assert!(std::fs::read(&social_path).unwrap() == social_at_failure);
        } else {
            assert_eq!(mode_at_failure, prior_mode);
        }
        let journal = Journal::open(&reopened).unwrap();
        assert_eq!(journal.stage_of(processing).unwrap().as_deref(), Some("processing"));
        assert_eq!(journal.stage_of(backfill).unwrap().as_deref(), Some("backfilled"));
        let queued = journal.stage_of(received).unwrap().unwrap();
        drop(journal);
        let schedule = ScheduleStore::new(&reopened);
        let item = schedule.item(&active.id).unwrap().unwrap();
        let pending = schedule.pending_approvals().unwrap();
        if installed {
            assert_eq!(
                (queued.as_str(), item.status, item.paused_by_mode, pending.len()),
                ("handled", ItemStatus::Paused, true, 0),
                "installed mode lost its local effects after the acknowledgement failed"
            );
        } else {
            assert_eq!(queued, "received");
            assert_eq!(item, active);
            assert_eq!(pending, [approval]);
        }
    }

    #[test]
    fn mode_file_failure_while_staging_preserves_live_state() {
        check_mode_write_failure(ModeWriteFault::Staging);
    }

    #[test]
    fn mode_file_failure_at_replacement_never_restores_retired_authority() {
        check_mode_write_failure(ModeWriteFault::Replacement);
    }

    #[test]
    fn mode_file_failure_after_replacement_honors_the_installed_revision() {
        check_mode_write_failure(ModeWriteFault::Acknowledgement);
    }

    fn mode_reminder(now: i64) -> crate::schedule::NewItem {
        crate::schedule::NewItem {
            creator: crate::schedule::Creator::Her,
            conversation: "group:42".into(),
            text: "original".into(),
            at: now + 120_000,
            repeat: crate::schedule::Repeat::Once,
            target_user_id: None,
            target_name: None,
        }
    }

    fn assert_old_approvals_retired(lock_schedule: bool) {
        use crate::guarded_file::STEP_HOOK;
        use crate::schedule::{ItemChange, PendingApprovalRequest, ScheduleStore};

        let root = TestDir::new(if lock_schedule { "mode-busy-schedule" } else { "mode-sync-lost" });
        let context = test_context(&root, json!({"ownerQQ":7001,"allow":{"groups":[42],"private":[7001]}}));
        set_mode(&context, "mimic", None, None).unwrap();
        let before = mode_stamp(&context).unwrap();
        let now = now_ms();
        let store = ScheduleStore::new(&context);
        let item = store.create(mode_reminder(now), now).unwrap();
        let create = store
            .request_group_approval(PendingApprovalRequest::Create(mode_reminder(now)), now)
            .unwrap();
        let edit = store
            .request_group_approval(
                PendingApprovalRequest::Change {
                    conversation: item.conversation.clone(),
                    item_id: item.id.clone(),
                    change: ItemChange { text: Some("stale edit".into()), ..Default::default() },
                },
                now,
            )
            .unwrap();
        assert_eq!(store.pending_approvals().unwrap().len(), 2);

        let result = if lock_schedule {
            let _held = context.open_locked_file(RuntimeArea::Data, "locks/schedule.lock").unwrap();
            set_mode(&context, "chatonly", None, None)
        } else {
            struct Steps(Option<Box<dyn FnMut(&'static str) -> std::io::Result<()>>>);
            impl Drop for Steps {
                fn drop(&mut self) {
                    STEP_HOOK.with(|slot| slot.replace(self.0.take()));
                }
            }
            let _restore = Steps(STEP_HOOK.with(|slot| slot.take()));
            let path = context.data_dir().join("mode.json");
            let old = std::fs::read(&path).unwrap();
            let failures = std::rc::Rc::new(std::cell::Cell::new(0));
            let seen = failures.clone();
            STEP_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move |phase| {
                    if phase == "dir/sync" && std::fs::read(&path)? != old {
                        seen.set(seen.get() + 1);
                        return Err(std::io::Error::other("mode directory sync failed"));
                    }
                    Ok(())
                }));
            });
            let result = set_mode(&context, "chatonly", None, None);
            assert_eq!(failures.get(), 2, "both mode sync attempts must fail");
            result
        };
        let status = result.map_or_else(|error| error.http_status(), |_| 200);
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        let current = mode_stamp(&reopened).unwrap();
        assert_eq!(current.mode, Mode::ChatOnly);
        assert_ne!(current.revision(), before.revision());
        let pending = crate::closed_agent::pending_view(&reopened).unwrap();
        let visible = pending["pending"].as_array().unwrap().len();
        let (approval_status, _) = crate::console::admin_request(
            &reopened,
            "POST",
            &format!("/api/schedule/approval:{}/approve", create.id),
            Some(&json!({})),
        );
        let cfg = reopened.load_config_in_mode(Some(current.mode)).unwrap();
        let _ = crate::schedule::resolve_owner_approval_command(
            &reopened, &cfg, &current, "private:7001", "7001", &format!("/approve {}", edit.id),
        );
        let stored = ScheduleStore::new(&reopened);
        let count = stored.items().unwrap().len();
        let changed = stored.item(&item.id).unwrap().unwrap().text != item.text;
        assert_eq!(
            (status, visible, matches!(approval_status, 404 | 409 | 503), count, changed),
            (503, 0, true, 1, false),
            "mode save, exposed approvals, console refusal ({approval_status}), reminders, owner edit"
        );
    }

    #[test]
    fn mode_settlement_busy_schedule_cannot_leave_old_approvals_actionable() {
        assert_old_approvals_retired(true);
    }

    #[test]
    fn mode_settlement_lost_sync_cannot_leave_old_approvals_actionable() {
        assert_old_approvals_retired(false);
    }

    #[test]
    fn mode_settlement_legacy_approval_survives_pause_but_releases_capacity_on_exit() {
        use crate::schedule::{ItemStatus, PendingApprovalRequest, ScheduleStore};

        let root = TestDir::new("mode-legacy-capacity");
        let context = test_context(&root, json!({
            "ownerQQ":7001, "allow":{"groups":[42],"private":[7001]},
            "reminders":{"maxPerConversation":1,"maxTotal":1}
        }));
        std::fs::write(
            context.data_dir().join("mode.json"),
            br#"{"mode":"reserved2","revision":"old-selection"}"#,
        ).unwrap();
        let now = now_ms();
        let store = ScheduleStore::new(&context);
        let request = || store.request_group_approval(PendingApprovalRequest::Create(mode_reminder(now)), now);
        let old = request().unwrap();
        assert!(request().is_err());
        let path = context.data_dir().join(crate::schedule::STORE_FILE);
        let original = std::fs::read(&path).unwrap();
        set_mode(&context, "mimic", Some(&json!("inactive")), None).unwrap();
        set_paused(&context, true, None).unwrap();
        set_paused(&context, false, None).unwrap();
        crate::turn_recovery::recover_history_pass(&context).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(store.visible_approvals().unwrap().0, [old]);

        let held = context.open_locked_file(RuntimeArea::Data, "locks/schedule.lock").unwrap();
        assert_eq!(set_mode(&context, "chatonly", None, None).unwrap_err().http_status(), 503);
        drop(held);
        let (entries, approvals) = store.entries_and_approvals(&[], now).unwrap();
        assert!(entries.is_empty() && approvals.is_empty());
        assert_eq!(std::fs::read(&path).unwrap(), original, "a read changed schedule storage");
        let fresh = request().unwrap();
        let (status, _) = crate::console::admin_request(
            &context, "POST", &format!("/api/schedule/approval:{}/approve", fresh.id),
            Some(&json!({})),
        );
        assert_eq!(status, 200);
        let items = store.items().unwrap();
        assert_eq!(items.len(), 1);
        assert!(items[0].paused_by_mode);
        set_mode(&context, "mimic", None, None).unwrap();
        assert_eq!(store.item(&items[0].id).unwrap().unwrap().status, ItemStatus::Active);
    }

    #[test]
    fn mode_settlement_retries_preserve_later_owner_intent_and_approvals() {
        use crate::schedule::{Creator, ItemStatus, PendingApprovalRequest, ScheduleStore};

        let root = TestDir::new("mode-later-intent");
        let context = test_context(&root, json!({"ownerQQ":7001,"allow":{"groups":[42],"private":[7001]}}));
        let store = ScheduleStore::new(&context);
        let now = now_ms();
        let first = store.create(mode_reminder(now), now).unwrap();
        let resume = store.create(mode_reminder(now), now).unwrap();
        let approval = || store.request_group_approval(PendingApprovalRequest::Create(mode_reminder(now)), now).unwrap();
        let old = approval();
        let busy = context.open_locked_file(RuntimeArea::Data, "locks/schedule.lock").unwrap();
        let _ = set_mode(&context, "chatonly", None, None);
        drop(busy);
        assert_eq!(mode_checked(&context).unwrap(), Mode::ChatOnly);
        store.set_item_paused(&resume.id, false).unwrap();
        let later = store.create(crate::schedule::NewItem { creator: Creator::Owner, ..mode_reminder(now) }, now).unwrap();
        let new = approval();
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        let saved = ScheduleStore::new(&reopened);
        let mut history = crate::turn_recovery::HistoryMaintenanceState::default();
        for _ in 0..2 {
            crate::turn_recovery::run_history_maintenance_step(&reopened, &mut history);
            assert!(saved.item(&first.id).unwrap().unwrap().paused_by_mode);
            assert_eq!(saved.item(&resume.id).unwrap().unwrap().status, ItemStatus::Active);
            assert_eq!(saved.item(&later.id).unwrap().unwrap(), later);
            assert_eq!(saved.pending_approvals().unwrap(), [new.clone()]);
        }
        set_mode(&reopened, "mimic", None, None).unwrap();
        crate::turn_recovery::recover_history_pass(&reopened).unwrap();
        assert_eq!(saved.item(&first.id).unwrap().unwrap().status, ItemStatus::Active);
        let deny = |id: &str| crate::console::admin_request(
            &reopened, "POST", &format!("/api/schedule/approval:{id}/deny"), Some(&json!({})),
        ).0;
        assert!(matches!(deny(&old.id), 404 | 409));
        assert_eq!(deny(&new.id), 200);
        assert!(saved.pending_approvals().unwrap().is_empty());
    }

    #[test]
    fn mode_settlement_affinity_failure_still_resumes_only_mode_paused_reminders() {
        use crate::schedule::{ItemStatus, ScheduleStore};

        let root = TestDir::new("mode-readmission-failure");
        let cfg = json!({"ownerQQ":7001,"allow":{"groups":[42],"private":[7001]}});
        let context = test_context(&root, cfg.clone());
        let memory = crate::memory::open_store(&context, &cfg).unwrap();
        assert!(memory.current_admission_generation("group:42").unwrap().is_some());
        drop(memory);
        let now = now_ms();
        let store = ScheduleStore::new(&context);
        let active = store.create(mode_reminder(now), now).unwrap();
        let paused = store.create(mode_reminder(now), now).unwrap();
        store.set_item_paused(&paused.id, true).unwrap();
        set_mode(&context, "closed-agent", None, None).unwrap();
        assert!(store.item(&active.id).unwrap().unwrap().paused_by_mode);
        crate::memory::open_for_runtime(&context).unwrap().execute_batch(
            "CREATE TRIGGER refuse_readmission BEFORE UPDATE OF state ON affinity_scope_generations
             WHEN NEW.canonical_scope='group:42' AND NEW.state='active'
             BEGIN SELECT RAISE(ABORT, 'fixture readmission failed'); END;",
        ).unwrap();

        assert_eq!(set_mode(&context, "mimic", None, None).unwrap_err().http_status(), 503);
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        assert_eq!(mode_checked(&reopened).unwrap(), Mode::Mimic);
        let memory = crate::memory::open_store(&reopened, &cfg).unwrap();
        assert_eq!(memory.current_admission_generation("group:42").unwrap(), None);
        drop(memory);
        let saved = ScheduleStore::new(&reopened);
        assert_eq!(saved.item(&paused.id).unwrap().unwrap().status, ItemStatus::Paused);
        assert_eq!(saved.item(&active.id).unwrap().unwrap().status, ItemStatus::Active);
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ModeBoundary {
        Refused,
        Recovered,
        Conflicting,
    }

    fn check_mode_boundary(boundary: ModeBoundary) {
        use crate::guarded_file::STEP_HOOK;
        use crate::inbound::Journal;
        use crate::schedule::{PendingApprovalRequest, ScheduleStore};

        let root = TestDir::new("mode-boundary");
        let cfg = json!({"ownerQQ":7001,"allow":{"groups":[42],"private":[7001]}});
        let context = test_context(&root, cfg.clone());
        let key = "group:42";
        let event = "group:42|message:4";
        let before = crate::memory::open_store(&context, &cfg).unwrap()
            .current_admission_generation(key).unwrap().unwrap();
        ensure_or_rotate(&context, key, false).unwrap();
        let readmit = boundary == ModeBoundary::Recovered;
        set_mode(&context, if readmit { "closed-agent" } else { "mimic" }, None, None).unwrap();
        if readmit {
            let store = crate::memory::open_store(&context, &cfg).unwrap();
            assert_eq!(store.current_admission_generation(key).unwrap(), None);
        }
        let original = token(&context, key).unwrap().unwrap();
        let admission = capture_admission(&context, key).unwrap();
        Journal::open(&context).unwrap()
            .record_received_with_admission_sync(event, key, "{}", now_ms(), Some(&admission)).unwrap();
        let now = now_ms();
        let pending = ScheduleStore::new(&context)
            .request_group_approval(PendingApprovalRequest::Create(mode_reminder(now)), now)
            .unwrap();
        let mode_path = context.data_dir().join("mode.json");
        let social_path = context.data_dir().join(SOCIAL_V2_FILE);
        let mode_before = std::fs::read(&mode_path).unwrap();
        let social_before = std::fs::read(&social_path).unwrap();
        struct Steps(Option<Box<dyn FnMut(&'static str) -> std::io::Result<()>>>);
        impl Drop for Steps {
            fn drop(&mut self) {
                STEP_HOOK.with(|slot| slot.replace(self.0.take()));
            }
        }
        let steps = Steps(STEP_HOOK.with(|slot| slot.take()));
        let fired = std::rc::Rc::new(std::cell::Cell::new(false));
        let hit = fired.clone();
        STEP_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |phase| {
                if hit.get() {
                    return Ok(());
                }
                if boundary == ModeBoundary::Refused {
                    if phase != "leaf/replace" || std::fs::read(&social_path)? == social_before {
                        return Ok(());
                    }
                } else if phase != "dir/sync" || std::fs::read(&mode_path)? == mode_before {
                    return Ok(());
                }
                hit.set(true);
                if boundary == ModeBoundary::Conflicting {
                    let mut competing: Value = serde_json::from_slice(&std::fs::read(&mode_path)?).unwrap();
                    competing["closedAgentPreset"] = json!("other");
                    std::fs::write(&mode_path, competing.to_string())?;
                    return Ok(());
                }
                Err(std::io::Error::other("mode boundary fixture"))
            }));
        });
        let target = if readmit { "mimic" } else { "closed-agent" };
        let result = set_mode(&context, target, None, None);
        drop(steps);
        assert!(fired.get());
        assert_eq!(result.unwrap_err().http_status(), 503);

        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        assert!(!holds_token(&reopened, key, &original).unwrap());
        let current = mode_stamp(&reopened).unwrap();
        let stage = Journal::open(&reopened).unwrap().stage_of(event).unwrap().unwrap();
        assert_eq!(stage, if readmit { "handled" } else { "received" });
        let generation = crate::memory::open_store(&reopened, &cfg).unwrap()
            .current_admission_generation(key).unwrap();
        if boundary == ModeBoundary::Conflicting {
            assert_eq!(current.closed_agent_preset, "other");
            assert_eq!(generation, None, "an unverified replacement reopened access");
            let (status, _) = crate::console::admin_request(
                &reopened, "POST", &format!("/api/schedule/approval:{}/approve", pending.id),
                Some(&json!({})),
            );
            assert!(matches!(status, 404 | 409 | 503));
            assert!(ScheduleStore::new(&reopened).items().unwrap().is_empty());
        } else {
            assert_eq!(current.mode, Mode::Mimic);
            assert!(generation.is_some_and(|value| value > before));
            assert_eq!(ScheduleStore::new(&reopened).visible_approvals().unwrap().0, [pending]);
        }
    }

    #[test]
    fn mode_settlement_refused_rename_restores_affinity_without_restoring_tokens() {
        check_mode_boundary(ModeBoundary::Refused);
    }

    #[test]
    fn mode_settlement_proven_late_publication_readmits_affinity() {
        check_mode_boundary(ModeBoundary::Recovered);
    }

    #[test]
    fn mode_settlement_competing_replacement_keeps_affinity_and_approvals_fenced() {
        check_mode_boundary(ModeBoundary::Conflicting);
    }

    #[test]
    fn mode_settlement_competing_old_retirement_cannot_authorize_its_queue() {
        use crate::guarded_file::STEP_HOOK;
        use crate::schedule::{PendingApprovalRequest, ScheduleStore};

        let root = TestDir::new("competing-retirement");
        let context = test_context(
            &root,
            json!({"ownerQQ":7001,"allow":{"groups":[42],"private":[7001]}}),
        );
        set_mode(&context, "chatonly", None, None).unwrap();
        let now = now_ms();
        let store = ScheduleStore::new(&context);
        let approval = store
            .request_group_approval(PendingApprovalRequest::Create(mode_reminder(now)), now)
            .unwrap();
        let path = context.data_dir().join("mode.json");
        let old = std::fs::read(&path).unwrap();
        let previous: Value = serde_json::from_slice(&old).unwrap();
        assert!(previous["reminderRetirement"].is_string());
        let replaced = std::rc::Rc::new(std::cell::Cell::new(false));
        let changed = replaced.clone();
        struct Steps(Option<Box<dyn FnMut(&'static str) -> std::io::Result<()>>>);
        impl Drop for Steps {
            fn drop(&mut self) {
                STEP_HOOK.with(|slot| slot.replace(self.0.take()));
            }
        }
        let steps = Steps(STEP_HOOK.with(|slot| slot.take()));
        STEP_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |phase| {
                if phase == "dir/sync" && !changed.get() && std::fs::read(&path)? != old {
                    let mut current: Value =
                        serde_json::from_slice(&std::fs::read(&path)?).unwrap();
                    assert_ne!(current["revision"], previous["revision"]);
                    current["reminderRetirement"] = previous["reminderRetirement"].clone();
                    std::fs::write(&path, current.to_string())?;
                    changed.set(true);
                }
                Ok(())
            }));
        });
        let result = set_mode(&context, "closed-agent", None, None);
        drop(steps);
        assert!(replaced.get());
        assert_eq!(result.unwrap_err().http_status(), 503);
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        let (status, _) = crate::console::admin_request(
            &reopened,
            "POST",
            &format!("/api/schedule/approval:{}/approve", approval.id),
            Some(&json!({})),
        );
        assert!(
            status >= 400 && ScheduleStore::new(&reopened).items().unwrap().is_empty(),
            "a previous retirement authorized a different revision ({status})"
        );
    }

    #[test]
    fn mode_settlement_malformed_queue_evidence_is_never_legacy_or_retired() {
        use crate::schedule::{PendingApprovalRequest, ScheduleStore};
        let root = TestDir::new("invalid-retirement");
        let context = test_context(&root, json!({"ownerQQ":7001,"allow":{"groups":[42]}}));
        set_mode(&context, "chatonly", None, None).unwrap();
        let now = now_ms();
        let store = ScheduleStore::new(&context);
        store.request_group_approval(PendingApprovalRequest::Create(mode_reminder(now)), now).unwrap();
        let path = context.data_dir().join(crate::schedule::STORE_FILE);
        let mut doc: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        for invalid in [Value::Null, json!(""), json!("   ")] {
            doc["reminderRetirement"] = invalid;
            let damaged = doc.to_string();
            std::fs::write(&path, &damaged).unwrap();
            let unavailable = store.visible_approvals().is_err();
            crate::turn_recovery::recover_history_pass(&context).unwrap();
            assert!(unavailable && std::fs::read_to_string(&path).unwrap() == damaged,
                "malformed approval evidence was treated as a retired queue");
        }
    }

    #[test]
    fn mode_transitions_normalize_aliases_reject_invalid_files_and_retire_sessions_locally() {
        let root = TestDir::new("mode");
        let cfg = json!({
            "ownerQQ": 7001,
            "allow": { "groups": [42], "private": [7001] }
        });
        let context = test_context(&root, cfg);
        let tok = ensure_or_rotate(&context, "group:42", false).unwrap();
        crate::harness::store::seed_session(&context, "group:42", "mode-session", &tok);

        let bad = set_mode(&context, "bogus", None, None).unwrap_err();
        assert_eq!(bad.http_status(), 400);

        let reply = set_mode(&context, "simulation", None, None).unwrap();
        assert_eq!(reply["mode"], "mimic");
        assert_eq!(mode_checked(&context).unwrap(), Mode::Mimic);

        assert_no_direct_stop(|| {
            let reply = set_mode(&context, "closed-agent", Some(&json!("p1")), None).unwrap();
            assert_eq!(reply["mode"], "closed-agent");
            assert!(reply.get("dshSynced").is_none());
        });
        assert_session_retired(&context, "group:42", &tok, "mode-session");

        std::fs::write(root.0.join("data/mode.json"), "not json").unwrap();
        let err = mode_checked(&context).unwrap_err();
        assert_eq!(err.http_status(), 500);
        assert_eq!(err.message(), "runtime mode is invalid");
    }

    #[test]
    fn mode_change_pauses_active_reminders_and_resumes_only_mode_paused_on_return() {
        use crate::schedule::{Creator, ItemStatus, NewItem, Repeat, ScheduleStore};

        let root = TestDir::new("mode-reminder-pause");
        let cfg = json!({
            "ownerQQ": 7001,
            "allow": { "groups": [42], "private": [7001] }
        });
        let context = test_context(&root, cfg);
        std::fs::write(root.0.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        std::fs::write(
            root.0.join("data/social-v2.json"),
            r#"{"paused":false,"conversations":{}}"#,
        )
        .unwrap();

        let store = ScheduleStore::new(&context);
        let now = crate::parity_clock::now_ms();
        let active = store
            .create(
                NewItem {
                    creator: Creator::Her,
                    conversation: "private:7001".into(),
                    text: "喝水".into(),
                    at: now + 60_000,
                    repeat: Repeat::Once,
                    target_user_id: None,
                    target_name: None,
                },
                now,
            )
            .unwrap();
        let owner_paused = store
            .create(
                NewItem {
                    creator: Creator::Owner,
                    conversation: "group:42".into(),
                    text: "开会".into(),
                    at: now + 120_000,
                    repeat: Repeat::Once,
                    target_user_id: None,
                    target_name: None,
                },
                now,
            )
            .unwrap();
        store.set_item_paused(&owner_paused.id, true).unwrap();

        set_mode(&context, "mimic", None, None).unwrap();
        assert_eq!(store.item(&active.id).unwrap().unwrap().status, ItemStatus::Active);
        assert_eq!(store.item(&owner_paused.id).unwrap().unwrap().status, ItemStatus::Paused);
        set_mode(&context, "chat", None, None).unwrap();
        assert_eq!(
            store.item(&active.id).unwrap().unwrap().status,
            ItemStatus::Paused,
            "switching away from mimic must pause active reminders"
        );
        assert_eq!(
            store.item(&owner_paused.id).unwrap().unwrap().status,
            ItemStatus::Paused
        );

        set_mode(&context, "reserved2", None, None).unwrap();
        assert_eq!(
            store.item(&active.id).unwrap().unwrap().status,
            ItemStatus::Active,
            "returning to mimic must resume mode-paused reminders"
        );
        assert_eq!(
            store.item(&owner_paused.id).unwrap().unwrap().status,
            ItemStatus::Paused,
            "explicitly owner-paused reminders must stay paused across mode changes"
        );
    }

    #[cfg(windows)]
    #[test]
    fn mode_checked_retries_transient_windows_sharing_and_lock_holds() {
        use std::os::windows::fs::OpenOptionsExt;

        let root = TestDir::new("mode-lock-retry");
        let cfg = json!({
            "ownerQQ": 7001,
            "allow": { "groups": [42], "private": [7001] }
        });
        let context = test_context(&root, cfg);
        let mode_path = root.0.join("data/mode.json");
        std::fs::write(&mode_path, r#"{"mode":"chat"}"#).unwrap();

        // Hold beyond READ_CONFLICT_WAIT (500 ms) so mode_checked must retry up to 1 s
        // rather than letting social_state::mode() fall back to Mode::Mimic.
        let holder = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&mode_path)
            .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let join = std::thread::spawn(move || {
            let _ = tx.send(());
            std::thread::sleep(std::time::Duration::from_millis(650));
            drop(holder);
        });
        rx.recv().unwrap();
        assert_eq!(mode_checked(&context).unwrap(), Mode::ChatOnly);
        join.join().unwrap();

        // Mandatory whole-file lock (ERROR_LOCK_VIOLATION, os=33) held for 650 ms.
        let lock_holder = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&mode_path)
            .unwrap();
        lock_holder.lock().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let join = std::thread::spawn(move || {
            let _ = tx.send(());
            std::thread::sleep(std::time::Duration::from_millis(650));
            drop(lock_holder);
        });
        rx.recv().unwrap();
        assert_eq!(mode_checked(&context).unwrap(), Mode::ChatOnly);
        join.join().unwrap();
    }

    #[test]
    fn isolated_stop_cleanup_after_rotation_preserves_tracker_waits() {
        let root = TestDir::new("revocation");
        let cfg = json!({
            "ownerQQ": 7001,
            "allow": { "groups": [42], "private": [7001] },
            "rollout": { "enabled": true, "rustGroups": ["group:42"] }
        });
        let context = test_context(&root, cfg);
        let old_tok = ensure_or_rotate(&context, "group:42", false).unwrap();
        crate::harness::store::seed_session(&context, "group:42", "revoke-session", &old_tok);

        let tracker = Arc::new(StopTracker::new());
        let stopper: Arc<FakeStopper> = FakeStopper::new(false);
        let stopper_dyn: Arc<dyn SessionStopper> = stopper.clone();
        let reply = crate::config_tx::change_conversation_scope_waiting_with(
            &context,
            "group:42",
            "remove",
            Duration::from_secs(5),
            &tracker,
            &stopper_dyn,
        )
        .unwrap();
        assert_eq!(reply["revoked"], json!(["group:42"]));
        assert_eq!(
            crate::social_state::live_sessions(&context).unwrap().remove("group:42"),
            None
        );
        assert_ne!(
            token(&context, "group:42").unwrap().as_deref(),
            Some(old_tok.as_str())
        );
        let pending_raw = context
            .read_optional_text(RuntimeArea::Data, PENDING_REVOCATIONS)
            .unwrap()
            .unwrap();
        let pending_json: Value = serde_json::from_str(&pending_raw).unwrap();
        assert_eq!(
            pending_json["stops"],
            json!([{ "key": "group:42", "session": "revoke-session" }])
        );

        assert_eq!(stopper.recorded_stops().len(), 1);
        let (revoked, failures) =
            finish_pending_revocations_with(&context, &tracker, &stopper_dyn).unwrap();
        assert!(revoked.is_empty());
        assert!(failures.is_empty());
        assert!(tracker.wait(Duration::from_secs(5)));
        let after_raw = context
            .read_optional_text(RuntimeArea::Data, PENDING_REVOCATIONS)
            .unwrap()
            .unwrap();
        let after_json: Value = serde_json::from_str(&after_raw).unwrap();
        assert_eq!(after_json["stops"], json!([]));
        assert_eq!(stopper.recorded_stops().len(), 1);

        // Guarded test stop timeout reports unfinished without blocking indefinitely.
        let guard = tracker.start_for_test();
        let timeout_reply = crate::config_tx::change_conversation_scope_waiting_with(
            &context,
            "group:42",
            "admit",
            Duration::from_millis(50),
            &tracker,
            &stopper_dyn,
        )
        .unwrap();
        assert_eq!(
            timeout_reply["sessionStops"],
            "unfinished: check the retired sessions' tasks"
        );
        drop(guard);
        assert!(tracker.wait(Duration::from_secs(5)));
    }

    #[test]
    fn cold_start_revocation_keeps_pending_work_on_a_busy_ledger() {
        use crate::harness::store::INSPECT_BUSY_TIMEOUT_OBSERVER;
        use std::time::{Duration, Instant};

        let root = TestDir::new("cold-start-revocation-busy-ledger");
        let cfg = json!({
            "ownerQQ": 7001,
            "allow": { "groups": [], "private": [7001] },
        });
        let context = test_context(&root, cfg.clone());
        let store = crate::memory::open_store(&context, &cfg).unwrap();
        assert!(store.current_admission_generation("group:42").unwrap().is_some());
        drop(store);

        let before = json!({ "allow": { "groups": [42], "private": [7001] } });
        let after = json!({ "allow": { "groups": [], "private": [7001] } });
        let pending_id = begin_access_change(&context, &before, &after, "access-revoked")
            .unwrap()
            .unwrap();

        let key = "group:42";
        let turn_id = crate::turn_ledger::Recorder::begin(
            &context, key, "harness", "mention", "epoch", &[], None,
        ).unwrap().id;

        let busy = rusqlite::Connection::open(root.0.join("data/conversations.db")).unwrap();
        let mode: String = busy
            .query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "delete");
        for begin in ["BEGIN IMMEDIATE", "BEGIN EXCLUSIVE"] {
            busy.execute_batch(begin).unwrap();
            let observed = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
            let record = observed.clone();
            INSPECT_BUSY_TIMEOUT_OBSERVER.with(|cell| {
                *cell.borrow_mut() = Some(Box::new(move |ms| record.borrow_mut().push(ms)));
            });
            let started = Instant::now();
            let (_, failures) = finish_pending_revocations(&context).unwrap();
            let elapsed = started.elapsed();
            INSPECT_BUSY_TIMEOUT_OBSERVER.with(|cell| cell.borrow_mut().take());
            busy.execute_batch("ROLLBACK").unwrap();
            assert!(!failures.is_empty(), "busy ledger must leave revocation pending");
            assert!(
                elapsed < Duration::from_secs(4),
                "revocation waited for a WAL upgrade under {begin}, took {elapsed:?}"
            );
            let waits = observed.borrow();
            assert!(!waits.is_empty() && waits.iter().all(|ms| *ms == 0), "{begin}: {waits:?}");
            let pending = pending_revocations(&context).unwrap();
            assert!(pending.iter().any(|entry| entry["id"] == pending_id));
        }
        drop(busy);

        let (revoked, failures) = finish_pending_revocations(&context).unwrap();
        assert!(failures.is_empty(), "{failures:?}");
        assert_eq!(revoked, vec!["group:42".to_string()]);

        let turn = crate::turn_ledger::read_turn(&context, &turn_id)
            .unwrap()
            .expect("seeded turn must remain readable");
        assert_eq!(turn.state, crate::turn_ledger::State::Cancelled);
        assert_eq!(turn.outcome_reason, "access-revoked");
        assert_eq!(crate::turn_ledger::reset_count(&context, key).unwrap(), 1);
        assert!(pending_revocations(&context).unwrap().is_empty());
    }

    #[test]
    fn finish_pending_revocations_marks_memory_scope_revoking() {
        let root = TestDir::new("pending-affinity-revoke");
        let cfg = json!({
            "ownerQQ": 7001,
            "allow": { "groups": [], "private": [7001] },
        });
        let context = test_context(&root, cfg.clone());
        let store = crate::memory::open_store(&context, &cfg).unwrap();
        let gen_before = store
            .current_admission_generation("group:42")
            .unwrap()
            .unwrap();
        drop(store);

        let before = json!({ "allow": { "groups": [42], "private": [7001] } });
        let after = json!({ "allow": { "groups": [], "private": [7001] } });
        let pending_id = begin_access_change(&context, &before, &after, "access-revoked").unwrap();
        assert!(pending_id.is_some());

        let (revoked, failures) = finish_pending_revocations(&context).unwrap();
        assert!(failures.is_empty(), "{failures:?}");
        assert_eq!(revoked, vec!["group:42".to_string()]);

        let store = crate::memory::open_store(&context, &cfg).unwrap();
        assert_eq!(
            store.current_admission_generation("group:42").unwrap(),
            None,
            "crash-recovery pending revocation must mark scope revoking in memory.db"
        );
        let outcome = store
            .apply_automated_affinity_update(
                "1001",
                "group:42",
                "turn-crash-recovery-1",
                4,
                gen_before,
                0,
            )
            .unwrap();
        assert_eq!(
            outcome,
            crate::memory::AffinityUpdateOutcome::Rejected(
                crate::memory::AffinityRejectReason::ScopeRevokingOrGenerationMismatch
            )
        );
    }

    #[test]
    fn finish_pending_revocations_reconciles_interrupted_revocation_and_readmission_boundaries() {
        let root = TestDir::new("reconcile-both-directions");
        let cfg = json!({
            "ownerQQ": 7001,
            "allow": { "groups": [42], "private": [7001] },
        });
        let context = test_context(&root, cfg.clone());
        std::fs::write(root.0.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        let store = crate::memory::open_store(&context, &cfg).unwrap();
        let gen_before = store
            .current_admission_generation("group:42")
            .unwrap()
            .unwrap();

        // Crash boundary A: mark_revoking_before_publish ran, but mode/config still admits group:42.
        store.mark_scope_revoking("group:42").unwrap();
        assert_eq!(
            store.current_admission_generation("group:42").unwrap(),
            None
        );
        drop(store);

        let (_, failures) = finish_pending_revocations(&context).unwrap();
        assert!(failures.is_empty(), "{failures:?}");
        let store = crate::memory::open_store(&context, &cfg).unwrap();
        let gen_recovered = store
            .current_admission_generation("group:42")
            .unwrap()
            .expect("admitted scope stuck revoking must recover to active");
        assert!(gen_recovered > gen_before);
        assert_eq!(
            store
                .apply_automated_affinity_update("1001", "group:42", "stale-a", 3, gen_before, 0)
                .unwrap(),
            crate::memory::AffinityUpdateOutcome::Rejected(
                crate::memory::AffinityRejectReason::ScopeRevokingOrGenerationMismatch
            )
        );
        drop(store);

        // Crash boundary B: mode.json switched to closed-agent before mark_scope_revoking finished.
        std::fs::write(root.0.join("data/mode.json"), r#"{"mode":"closed-agent"}"#).unwrap();
        let (_, failures) = finish_pending_revocations(&context).unwrap();
        assert!(failures.is_empty(), "{failures:?}");
        let store = crate::memory::open_store(&context, &cfg).unwrap();
        assert_eq!(
            store.current_admission_generation("group:42").unwrap(),
            None,
            "revoked mode must fence active scope on recovery"
        );
        assert_eq!(
            store
                .apply_automated_affinity_update("1001", "group:42", "stale-b", 3, gen_recovered, 0)
                .unwrap(),
            crate::memory::AffinityUpdateOutcome::Rejected(
                crate::memory::AffinityRejectReason::ScopeRevokingOrGenerationMismatch
            )
        );
    }

    #[test]
    fn isolated_stop_cleanup_uses_only_the_record_after_exclusion() {
        let root = TestDir::new("stop-recheck");
        let context = test_context(&root, json!({"ownerQQ":7001}));
        let path = root.0.join("data").join(PENDING_REVOCATIONS);
        let tracker = Arc::new(StopTracker::new());
        let stopper = FakeStopper::new(false);
        let callback: Arc<dyn SessionStopper> = stopper.clone();
        let pair = json!({"key":"group:42", "session":"old"});
        for after in [
            None,
            Some(json!({"pending":[], "stops":[]})),
            Some(json!({"pending":[], "stops":null})),
            Some(json!({"pending":[], "stops":[pair], "extra":true})),
        ] {
            let writer = context.open_locked_file(RuntimeArea::Data, "locks/restore-writers.lock").unwrap();
            std::fs::write(&path, json!({"pending":[], "stops":[pair]}).to_string()).unwrap();
            let result = std::thread::scope(|threads| {
                let repair = threads.spawn(|| finish_pending_revocations_with(&context, &tracker, &callback));
                crate::restore::wait_until_writer_gate_contended(&[repair.thread().id()]);
                match &after {
                    Some(value) => std::fs::write(&path, value.to_string()).unwrap(),
                    None => std::fs::remove_file(&path).unwrap(),
                }
                drop(writer);
                repair.join().unwrap()
            });
            match after {
                None => {
                    result.unwrap();
                    assert!(!path.exists());
                }
                Some(value) if value["stops"].is_null() => {
                    assert!(result.is_err());
                    assert_eq!(std::fs::read_to_string(&path).unwrap(), value.to_string());
                }
                Some(mut value) => {
                    result.unwrap();
                    value["stops"] = json!([]);
                    assert_eq!(read_record(&context).unwrap(), value);
                }
            }
        }
        assert!(tracker.wait(Duration::from_secs(5)));
        assert!(stopper.recorded_stops().is_empty());
        assert!(!root.0.join("data/memory.db").exists());
        assert!(!root.0.join("data/conversations.db").exists());
    }

    #[test]
    fn isolated_stop_cleanup_needs_no_callback_or_v1_database_upgrade() {
        let root = TestDir::new("pending-stop-v1-no-upgrade");
        let cfg = json!({
            "ownerQQ": 7001,
            "allow": { "groups": [42], "private": [7001] },
        });
        let context = test_context(&root, cfg);
        let db_path = crate::memory::db_path_for_runtime(&context).unwrap();
        std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(include_str!("../../her-memory/spec/memory-schema.sql"))
            .unwrap();
        conn.execute_batch("PRAGMA user_version = 1;").unwrap();
        drop(conn);

        context
            .write_atomic(
                RuntimeArea::Data,
                PENDING_REVOCATIONS,
                json!({
                    "pending": [],
                    "stops": [{ "key": "group:42", "session": "dsh-sess-v1" }]
                })
                .to_string()
                .as_bytes(),
            )
            .unwrap();

        let tracker = Arc::new(StopTracker::new());
        let stopper = FakeStopper::new(false);
        let stopper_dyn: Arc<dyn SessionStopper> = stopper.clone();
        let (_, failures) =
            finish_pending_revocations_with(&context, &tracker, &stopper_dyn).unwrap();
        assert!(failures.is_empty(), "{failures:?}");
        assert!(tracker.wait(Duration::from_secs(5)));
        assert!(stopper.recorded_stops().is_empty(), "cleanup dispatched a stop");
        assert_eq!(read_record(&context).unwrap()["stops"], json!([]));

        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let user_version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            user_version, 1,
            "recorded stop recovery must not upgrade legacy v1 database before migration backup"
        );
    }

    #[test]
    fn mode_switch_to_closed_agent_and_back_advances_affinity_scope_generations() {
        let root = TestDir::new("mode-affinity-revoke");
        let cfg = json!({
            "ownerQQ": 7001,
            "allow": { "groups": [42], "private": [7001] },
        });
        let context = test_context(&root, cfg.clone());
        std::fs::write(root.0.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        std::fs::write(
            root.0.join("data/social-v2.json"),
            r#"{"paused":false,"conversations":{}}"#,
        )
        .unwrap();

        let store = crate::memory::open_store(&context, &cfg).unwrap();
        let gen_before = store
            .current_admission_generation("group:42")
            .unwrap()
            .unwrap();
        drop(store);

        set_mode(&context, "closed-agent", None, None).unwrap();

        let store = crate::memory::open_store(&context, &cfg).unwrap();
        assert_eq!(
            store.current_admission_generation("group:42").unwrap(),
            None,
            "switching to closed-agent must mark non-owner group scope revoking"
        );
        drop(store);

        set_mode(&context, "reserved2", None, None).unwrap();

        let store = crate::memory::open_store(&context, &cfg).unwrap();
        let gen_after = store
            .current_admission_generation("group:42")
            .unwrap()
            .expect("returning to mimic must mark group scope active");
        assert!(
            gen_after > gen_before,
            "mode switch revoke+readmit must advance generation ({gen_before} -> {gen_after})"
        );
        let outcome = store
            .apply_automated_affinity_update(
                "1001",
                "group:42",
                "turn-mode-switch-1",
                4,
                gen_before,
                0,
            )
            .unwrap();
        assert_eq!(
            outcome,
            crate::memory::AffinityUpdateOutcome::Rejected(
                crate::memory::AffinityRejectReason::ScopeRevokingOrGenerationMismatch
            )
        );
    }

    #[test]
    fn reserved2_wake_and_reset_lifecycle_preserve_sticker_liabilities_and_fence_wakes() {
        use crate::harness::store::{self, verbatim::read::Reader};
        use crate::inbound::{self, Journal, ResetCutoff};
        use crate::turn_ledger::{self, Recorder, State};

        let root = TestDir::new("wake-reset");
        let cfg = json!({
            "ownerQQ": 7001,
            "allow": { "groups": [42], "private": [7001] }
        });
        let context = test_context(&root, cfg.clone());
        let seq = record_reserved2_incoming(
            &context,
            &cfg,
            "group:42",
            "evt-1",
            json!({
                "sender": "Alice",
                "userId": "2001",
                "text": "hi",
                "time": 1000,
                "isSelf": false
            }),
        )
        .unwrap();
        assert_eq!(seq, 1);
        assert!(claim_first_wake(&context, &cfg, "group:42").unwrap());
        assert!(!claim_first_wake(&context, &cfg, "group:42").unwrap());

        let old_tok = ensure_or_rotate(&context, "group:42", false).unwrap();
        let wake = queue_admin_wake(&context, &cfg, "group:42", "manual", &|_| true).unwrap();
        assert_eq!(wake["reason"], "manual");
        let stamp = mode_stamp(&context).unwrap();
        assert_eq!(
            take_admin_wake(&context, "group:42", &stamp).unwrap().as_deref(),
            Some("manual")
        );
        assert_eq!(take_admin_wake(&context, "group:42", &stamp).unwrap(), None);

        // Stale token epoch queued wake is dropped cleanly.
        let _ = queue_admin_wake(&context, &cfg, "group:42", "stale", &|_| true).unwrap();
        let new_tok = ensure_or_rotate(&context, "group:42", true).unwrap();
        assert_ne!(old_tok, new_tok);
        assert_eq!(take_admin_wake(&context, "group:42", &stamp).unwrap(), None);

        let (prev, claimed_tok) =
            claim_reserved2_wake(&context, "group:42", "manual", 2000, Some(&new_tok)).unwrap();
        assert_eq!(claimed_tok, new_tok);
        consume_reserved2_deadline(&context, "group:42", &new_tok, 2000, &prev).unwrap();
        rollback_reserved2_wake(&context, "group:42", 2000, &prev).unwrap();

        let key = "group:42";
        let owner = "private:7001";
        let owner_token = ensure_or_rotate(&context, owner, false).unwrap();
        store::seed_session(&context, key, "reset-all", &new_tok);
        let selected = live_sessions(&context).unwrap();
        assert_eq!(selected.get(key).map(String::as_str), Some("reset-all"));

        let journal = Journal::open(&context).unwrap();
        journal.record_received("evt-1", key, "{}", 1000).unwrap();
        journal.mark_processing(&["evt-1".into()], 1001).unwrap();
        journal.record_received("queued", owner, "{}", 1002).unwrap();
        drop(journal);
        let cutoff = ResetCutoff::Sequence(inbound::global_reset_cutoff(&context).unwrap());
        let active = Recorder::begin_reserved2(
            &context, key, "harness", "mention", &generation(&new_tok), &["evt-1".into()],
        ).unwrap();
        active.attempt("in-flight", "reset-all").unwrap();
        active.accepted("in-flight").unwrap();
        let paused = Recorder::begin_reserved2(
            &context, owner, "harness", "mention", &generation(&owner_token), &[],
        ).unwrap();
        paused.unknown("send-unresolved", "pending confirmation").unwrap();

        // Keep the liability, but revoke its authorization to submit.
        update_raw(&context, |doc| {
            doc["paused"] = json!(true);
            doc["conversations"]["group:42"]["stickerSendPending"] =
                json!([{ "id": "stk-1", "time": 2000 }]);
            doc["conversations"]["group:42"]["stickerSendProtected"] =
                json!([{ "id": "protected", "time": 2000 }]);
            Ok(())
        })
        .unwrap();
        let reset_reply = reset_all_v2(&context).unwrap();
        assert_eq!(reset_reply, GlobalResetOutcome::Installed { cleanup_pending: false });

        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        let doc = read_console_document(&reopened).unwrap();
        let (fence, epoch) = turn_ledger::global_reset_snapshot(&reopened).unwrap().latest.unwrap();
        assert_eq!(doc["resetEpoch"], epoch);
        assert!(doc.get(PENDING_GLOBAL_RESET).is_none());
        inbound::verify_reset_receipt(&reopened, &epoch, fence, cutoff).unwrap();
        let journal = Journal::open(&reopened).unwrap();
        for event in ["evt-1", "queued"] {
            assert_eq!(journal.stage_of(event).unwrap().as_deref(), Some("handled"));
        }
        for id in [&active.id, &paused.id] {
            let turn = turn_ledger::read_turn(&reopened, id).unwrap().unwrap();
            assert!(turn.begun_order < fence);
            assert_eq!(turn.state, State::Cancelled);
            assert_eq!(turn.outcome_reason, "socialV2-reset");
            assert_eq!(turn.notification_intent, id == &paused.id);
        }
        assert!(live_sessions(&reopened).unwrap().is_empty());
        let retired = BTreeMap::from([(key.to_owned(), generation(&new_tok))]);
        assert_eq!(store::Store::live_sessions(&reopened, retired).unwrap(), selected);
        let history = Reader::open(&reopened, key, &cfg).unwrap().range(seq, seq, 1).unwrap();
        assert_eq!(history.messages.len(), 1);
        assert_eq!(history.messages[0].text, "hi");
        assert!(!doc["paused"].as_bool().unwrap_or(false));
        assert_eq!(
            doc["conversations"]["group:42"]["stickerSendPending"][0]["revoked"],
            true
        );
        assert_eq!(
            doc["conversations"][key]["stickerSendProtected"],
            json!([{ "id": "protected", "time": 2000 }])
        );
        assert!(
            !reopened.data_dir().join(PENDING_REVOCATIONS).try_exists().unwrap(),
            "global reset left an external stop for access repair"
        );

        write_role_state(&context, Some("alice"), "silent").unwrap();
        assert!(silent_blocks_send(&context, &cfg, "group:42").unwrap());
        assert!(!silent_blocks_send(&context, &cfg, "private:7001").unwrap());
    }

    #[test]
    fn turn_wait_limit_reached_honors_lowered_max_per_turn() {
        let root = TestDir::new("wait-limit-lowered");
        let cfg = json!({
            "allow": { "groups": [42] },
            "socialV2": { "wait": { "maxPerTurn": 4 } }
        });
        let context = test_context(&root, cfg);
        let token = ensure_or_rotate(&context, "group:42", false).unwrap();
        let turn = "turn-42";
        let scope = format!("{}:{turn}", token_epoch(&token));
        update_raw(&context, |doc| {
            doc["conversations"]["group:42"]["waitBudget"] =
                json!({ "scope": scope, "used": 2, "max": 4 });
            Ok(())
        })
        .unwrap();
        assert!(!turn_wait_limit_reached(&context, "group:42", turn, &token));

        let mut lowered = context.load_config().unwrap();
        lowered["socialV2"]["wait"]["maxPerTurn"] = json!(2);
        context
            .write_atomic(
                RuntimeArea::Config,
                "config.json",
                lowered.to_string().as_bytes(),
            )
            .unwrap();
        assert!(turn_wait_limit_reached(&context, "group:42", turn, &token));
        assert!(!turn_wait_limit_reached(
            &context,
            "group:42",
            "other-turn",
            &token
        ));
        assert!(!turn_wait_limit_reached(
            &context,
            "group:42",
            turn,
            "wrong-token"
        ));
    }

    #[test]
    fn rearm_interrupted_reserved2_wake_preserves_future_and_newer_configs() {
        let root = TestDir::new("rearm-interrupted-r2");
        let cfg = json!({
            "allow": { "groups": [42] },
            "socialV2": { "wake": { "recommendedSleepMinMs": 60_000, "recommendedSleepMaxMs": 60_000 } }
        });
        let context = test_context(&root, cfg.clone());
        std::fs::write(root.0.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();

        let future = crate::sticker::iso_at(now_ms() + 500_000);
        update_raw(&context, |doc| {
            doc["conversations"]["group:42"] = json!({
                "agentToken": "tok-42",
                "wakeConfig": {
                    "mode": "diving",
                    "infinite": false,
                    "lastWakeAt": 10,
                    "sleepUntil": null,
                    "triggers": {"atMention": true},
                    "confirmedAt": 2
                }
            });
            Ok(())
        })
        .unwrap();
        let future_claim =
            json!({"at": 10, "previous": {"wakeConfig": {"confirmedAt": 2, "sleepUntil": future}}});
        rearm_interrupted_reserved2_wake(
            &context,
            &cfg,
            "group:42",
            Some(&future_claim),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            context.read_social_state().unwrap()["conversations"]["group:42"]["wakeConfig"]
                ["sleepUntil"],
            future,
            "still-future deadline from wake_claim must be restored"
        );

        // Consumed past deadline draws a new default sleep even when a crashed provisional lastWakeAt <= cutoff exists.
        update_raw(&context, |doc| {
            doc["conversations"]["group:42"]["wakeConfig"]["lastWakeAt"] = json!(12);
            doc["conversations"]["group:42"]["wakeConfig"]["sleepUntil"] = Value::Null;
            Ok(())
        })
        .unwrap();
        let past_claim = json!({"at": 10, "previous": {"wakeConfig": {"confirmedAt": 2, "sleepUntil": "2000-01-01T00:00:00.000Z"}}});
        let before = now_ms();
        rearm_interrupted_reserved2_wake(
            &context,
            &cfg,
            "group:42",
            Some(&past_claim),
            Some(10),
            Some(15),
        )
        .unwrap();
        let rearmed = context.read_social_state().unwrap()["conversations"]["group:42"]
            ["wakeConfig"]["sleepUntil"]
            .as_str()
            .and_then(crate::wake::parse_iso_ms)
            .expect("past deadline must re-arm a new sleepUntil across provisional claim");
        assert!(rearmed >= before + 60_000);

        // Newer live wake (lastWakeAt > cutoff) on the same confirmedAt must never be overwritten.
        update_raw(&context, |doc| {
            doc["conversations"]["group:42"]["wakeConfig"]["lastWakeAt"] = json!(20);
            doc["conversations"]["group:42"]["wakeConfig"]["sleepUntil"] = Value::Null;
            Ok(())
        })
        .unwrap();
        rearm_interrupted_reserved2_wake(
            &context,
            &cfg,
            "group:42",
            Some(&past_claim),
            Some(10),
            Some(15),
        )
        .unwrap();
        assert!(
            context.read_social_state().unwrap()["conversations"]["group:42"]["wakeConfig"]
                ["sleepUntil"]
                .is_null(),
            "newer live wake must keep its consumed sleepUntil untouched by older claim"
        );

        // Newer model/operator config (infinite: true) is left untouched.
        update_raw(&context, |doc| {
            doc["conversations"]["group:42"]["wakeConfig"] = json!({
                "mode": "active",
                "infinite": true,
                "sleepUntil": null,
                "triggers": {"atMention": true, "anyMessage": true},
                "confirmedAt": 9
            });
            Ok(())
        })
        .unwrap();
        rearm_interrupted_reserved2_wake(&context, &cfg, "group:42", Some(&past_claim), None, None)
            .unwrap();
        let kept = &context.read_social_state().unwrap()["conversations"]["group:42"]["wakeConfig"];
        assert_eq!(kept["confirmedAt"], 9);
        assert_eq!(kept["infinite"], true);
        assert!(kept["sleepUntil"].is_null());

        // Newer finite config with null sleepUntil (confirmedAt changed) is also left untouched.
        update_raw(&context, |doc| {
            doc["conversations"]["group:42"]["wakeConfig"] = json!({
                "mode": "diving",
                "infinite": false,
                "sleepUntil": null,
                "triggers": {"atMention": true},
                "confirmedAt": 10
            });
            Ok(())
        })
        .unwrap();
        rearm_interrupted_reserved2_wake(&context, &cfg, "group:42", Some(&past_claim), None, None)
            .unwrap();
        let kept_finite =
            &context.read_social_state().unwrap()["conversations"]["group:42"]["wakeConfig"];
        assert_eq!(kept_finite["confirmedAt"], 10);
        assert_eq!(kept_finite["infinite"], false);
        assert!(kept_finite["sleepUntil"].is_null());

        // Globally paused documents and socialV2.enabled=false restarts still re-arm consumed finite deadlines.
        update_raw(&context, |doc| {
            doc["paused"] = json!(true);
            doc["conversations"]["group:42"]["wakeConfig"]["confirmedAt"] = json!(2);
            doc["conversations"]["group:42"]["wakeConfig"]["lastWakeAt"] = json!(10);
            doc["conversations"]["group:42"]["wakeConfig"]["sleepUntil"] = Value::Null;
            Ok(())
        })
        .unwrap();
        let mut disabled_cfg = cfg.clone();
        disabled_cfg["socialV2"]["enabled"] = json!(false);
        let before_paused = now_ms();
        rearm_interrupted_reserved2_wake(
            &context,
            &disabled_cfg,
            "group:42",
            Some(&past_claim),
            Some(10),
            Some(15),
        )
        .unwrap();
        let paused_rearmed = context.read_social_state().unwrap()["conversations"]["group:42"]["wakeConfig"]["sleepUntil"]
            .as_str()
            .and_then(crate::wake::parse_iso_ms)
            .expect("global pause and disabled socialV2 restart must still re-arm consumed finite sleepUntil");
        assert!(paused_rearmed >= before_paused + 60_000);

        // Unclaimed turn (wake_claim = None) must not overwrite a newer config whose confirmedAt > cutoff.
        update_raw(&context, |doc| {
            doc["paused"] = json!(false);
            doc["conversations"]["group:42"]["wakeConfig"] = json!({
                "mode": "diving",
                "infinite": false,
                "lastWakeAt": 100,
                "sleepUntil": null,
                "triggers": {"atMention": true},
                "confirmedAt": 200
            });
            Ok(())
        })
        .unwrap();
        rearm_interrupted_reserved2_wake(&context, &cfg, "group:42", None, Some(150), Some(150))
            .unwrap();
        assert!(
            context.read_social_state().unwrap()["conversations"]["group:42"]["wakeConfig"]
                ["sleepUntil"]
                .is_null(),
            "unclaimed turn must keep newer config (confirmedAt > begun_at) untouched"
        );

        // Rollback must preserve an already-valid finite sleepUntil (e.g., drawn by newer operator defaults).
        update_raw(&context, |doc| {
            doc["conversations"]["group:42"]["wakeConfig"] = json!({
                "mode": "diving",
                "infinite": false,
                "lastWakeAt": 10,
                "sleepUntil": future,
                "confirmedAt": 2
            });
            Ok(())
        })
        .unwrap();
        rollback_reserved2_wake(&context, "group:42", 10, &past_claim["previous"]).unwrap();
        let rolled_back =
            context.read_social_state().unwrap()["conversations"]["group:42"]["wakeConfig"].clone();
        assert!(
            rolled_back["lastWakeAt"].is_null(),
            "rollback must run when confirmedAt and lastWakeAt match"
        );
        assert_eq!(
            rolled_back["sleepUntil"], future,
            "rollback must not overwrite an already-valid finite sleepUntil with an old deadline"
        );
    }

    #[test]
    fn rearm_interrupted_reserved2_wake_preserves_zero_delay_finite_plan() {
        let root = TestDir::new("rearm-zero-delay-r2");
        let cfg = json!({
            "allow": { "groups": [42] },
            "socialV2": {
                "wake": {
                    "sleepMinMs": 0,
                    "sleepMaxMs": 0,
                    "recommendedSleepMinMs": 0,
                    "recommendedSleepMaxMs": 0,
                    "recommendedDefaultInfinite": true
                }
            }
        });
        let context = test_context(&root, cfg.clone());
        std::fs::write(root.0.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();

        update_raw(&context, |doc| {
            doc["conversations"]["group:42"] = json!({
                "agentToken": "tok-42",
                "wakeConfig": {
                    "mode": "diving",
                    "infinite": false,
                    "lastWakeAt": 10,
                    "sleepUntil": null,
                    "triggers": {
                        "atMention": false,
                        "nameMention": false,
                        "speakerIds": [],
                        "keywords": [],
                        "question": false,
                        "poke": false,
                        "anyMessage": false,
                        "probability": 0.0
                    },
                    "confirmedAt": 2
                }
            });
            Ok(())
        })
        .unwrap();

        let claim = json!({"at": 10, "previous": {"wakeConfig": {"confirmedAt": 2, "sleepUntil": "2000-01-01T00:00:00.000Z"}}});
        let before = now_ms();
        rearm_interrupted_reserved2_wake(
            &context,
            &cfg,
            "group:42",
            Some(&claim),
            Some(10),
            Some(15),
        )
        .unwrap();
        let after = now_ms();
        let wc =
            context.read_social_state().unwrap()["conversations"]["group:42"]["wakeConfig"].clone();
        assert_eq!(
            wc["infinite"], false,
            "zero-delay finite plan must not flip to infinite: true"
        );
        let rearmed_iso = wc["sleepUntil"].as_str().expect("sleepUntil must be set");
        let rearmed_ms =
            crate::wake::parse_iso_ms(rearmed_iso).expect("sleepUntil must parse as ISO");
        assert!(
            rearmed_ms >= before
                && rearmed_ms <= after
                && rearmed_iso == crate::sticker::iso_at(rearmed_ms),
            "zero-delay bounds must re-arm sleepUntil to iso_at(now), got {rearmed_iso}"
        );

        // Unparseable sleepUntil with infinite=false is also re-armed rather than left invalid or flipped to infinite.
        update_raw(&context, |doc| {
            doc["conversations"]["group:42"]["wakeConfig"]["sleepUntil"] =
                json!("invalid-timestamp");
            Ok(())
        })
        .unwrap();
        let before_bad = now_ms();
        rearm_interrupted_reserved2_wake(
            &context,
            &cfg,
            "group:42",
            Some(&claim),
            Some(10),
            Some(15),
        )
        .unwrap();
        let after_bad = now_ms();
        let wc_bad =
            context.read_social_state().unwrap()["conversations"]["group:42"]["wakeConfig"].clone();
        assert_eq!(wc_bad["infinite"], false);
        let bad_rearmed_ms = wc_bad["sleepUntil"]
            .as_str()
            .and_then(crate::wake::parse_iso_ms)
            .expect("unparseable sleepUntil must be replaced with valid iso_at(now)");
        assert!(bad_rearmed_ms >= before_bad && bad_rearmed_ms <= after_bad);
    }

    #[test]
    fn rearm_interrupted_reserved2_wake_preserves_operator_cancelled_infinite_plan() {
        let root = TestDir::new("rearm-operator-cancelled-infinite-r2");
        let cfg = json!({
            "allow": { "groups": [42] },
            "socialV2": {
                "wake": {
                    "recommendedDefaultInfinite": false,
                    "recommendedSleepMinMs": 60_000,
                    "recommendedSleepMaxMs": 60_000
                }
            }
        });
        let context = test_context(&root, cfg.clone());
        std::fs::write(root.0.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();

        update_raw(&context, |doc| {
            doc["conversations"]["group:42"] = json!({
                "agentToken": "tok-42",
                "wakeConfig": {
                    "mode": "diving",
                    "infinite": true,
                    "lastWakeAt": 10,
                    "sleepUntil": null,
                    "triggers": {
                        "atMention": false,
                        "nameMention": false,
                        "question": false,
                        "poke": false,
                        "anyMessage": false,
                        "probability": 0,
                        "keywords": [],
                        "speakerIds": []
                    },
                    "confirmedAt": 2
                }
            });
            Ok(())
        })
        .unwrap();

        let claim = json!({"at": 10, "previous": {"wakeConfig": {"confirmedAt": 2, "infinite": true, "sleepUntil": null}}});
        rearm_interrupted_reserved2_wake(
            &context,
            &cfg,
            "group:42",
            Some(&claim),
            Some(10),
            Some(15),
        )
        .unwrap();

        let wc =
            context.read_social_state().unwrap()["conversations"]["group:42"]["wakeConfig"].clone();
        assert_eq!(
            wc["infinite"], true,
            "operator-cancelled infinite plan must stay infinite: true"
        );
        assert!(
            wc["sleepUntil"].is_null(),
            "operator-cancelled infinite plan must keep sleepUntil null"
        );
    }

    #[test]
    fn t75_mode_and_owner_boundary_reject_invalid_and_unify_canonical_owner() {
        assert!(
            validate_mode_text(Some(r#"{"mode":"bogus"}"#)).is_err(),
            "unknown mode string in mode.json must fail closed"
        );
        assert_eq!(
            owner_conversation(&json!({ "ownerQQ": " 424242 " })).as_deref(),
            Some("private:424242"),
            "numeric string ownerQQ must resolve through the canonical owner reader"
        );
        assert!(
            !access_allowed(&json!({"ownerQQ": 0}), Mode::ClosedAgent, "private:0"),
            "zero ownerQQ must never admit private:0 in closed-agent"
        );
        assert!(
            !access_allowed(&json!({}), Mode::ClosedAgent, "private:"),
            "missing ownerQQ must never admit private: in closed-agent"
        );
    }

    #[test]
    fn t526_retired_reserved_mode_fails_closed_with_migration_diagnostic() {
        for (label, doc) in [
            ("global reserved", r#"{"mode":"reserved"}"#),
            (
                "per-conversation reserved string",
                r#"{"mode":"reserved2","conversations":{"group:42":"reserved"}}"#,
            ),
            (
                "per-conversation reserved object",
                r#"{"mode":"reserved2","conversations":{"group:42":{"mode":"reserved"}}}"#,
            ),
        ] {
            let err = validate_mode_text(Some(doc)).expect_err(label);
            assert_eq!(err.http_status(), 500, "{label}: {err:?}");
            assert!(
                err.message().contains("reserved") && err.message().contains("mimic") && err.message().contains("chatonly"),
                "{label} must explain migration to mimic/chatonly: {}",
                err.message()
            );
        }

        let root = TestDir::new("retired-reserved-mode");
        let context = test_context(&root, json!({}));
        std::fs::write(root.0.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        let err = set_mode(&context, "reserved", None, None).unwrap_err();
        assert_eq!(err.http_status(), 400);
        assert!(
            err.message().contains("reserved") && err.message().contains("mimic") && err.message().contains("chatonly"),
            "POST /api/mode refusal must explain migration: {}",
            err.message()
        );
        assert_eq!(mode_checked(&context).unwrap(), Mode::Mimic);

        std::fs::write(root.0.join("data/mode.json"), r#"{"mode":"reserved"}"#).unwrap();
        let err = mode_checked(&context).unwrap_err();
        assert_eq!(err.http_status(), 500);
        assert!(
            err.message().contains("reserved") && err.message().contains("mimic") && err.message().contains("chatonly"),
            "mode_checked must fail closed with migration diagnostic: {}",
            err.message()
        );
    }

    #[test]
    fn incoming_message_resets_unanswered_reach_outs_only_on_reply() {
        let root = TestDir::new("reachout-reset");
        let ctx = test_context(&root, json!({"allow":{"groups":[1],"private":[7001]}}));
        let cfg = json!({});

        // Seed unanswered reach-out count and target on group:1 and private:7001
        ConversationState::for_runtime(&ctx)
            .update_or_init("group:1", |conv| {
                conv.set_unanswered_reach_outs(2);
                conv.set_last_reach_out_target(Some("1001".to_string()));
                Ok(())
            })
            .unwrap();
        ConversationState::for_runtime(&ctx)
            .update_or_init("private:7001", |conv| {
                conv.set_unanswered_reach_outs(2);
                conv.set_last_reach_out_target(Some("7001".to_string()));
                Ok(())
            })
            .unwrap();

        // Bot echo must not reset
        record_reserved2_incoming(
            &ctx,
            &cfg,
            "group:1",
            "bot-1",
            json!({"sender": "小鲸鱼", "userId": "9999", "text": "在吗", "isSelf": true, "time": 1000}),
        )
        .unwrap();
        let group = ConversationState::for_runtime(&ctx)
            .read("group:1")
            .unwrap()
            .unwrap();
        assert_eq!(group.unanswered_reach_outs(), 2);

        // Unrelated group chatter from another user without addressing her must not reset
        record_reserved2_incoming(
            &ctx,
            &cfg,
            "group:1",
            "other-1",
            json!({"sender": "路人", "userId": "1002", "text": "午饭吃啥", "isSelf": false, "time": 2000}),
        )
        .unwrap();
        let group = ConversationState::for_runtime(&ctx)
            .read("group:1")
            .unwrap()
            .unwrap();
        assert_eq!(group.unanswered_reach_outs(), 2);

        // Non-bot member answering her (@bot / reply to her) resets cap
        record_reserved2_incoming(
            &ctx,
            &cfg,
            "group:1",
            "reply-1",
            json!({"sender": "路人", "userId": "1002", "text": "刚看到", "isSelf": false, "atSelf": true, "time": 3000}),
        )
        .unwrap();
        let group = ConversationState::for_runtime(&ctx)
            .read("group:1")
            .unwrap()
            .unwrap();
        assert_eq!(group.unanswered_reach_outs(), 0);
        assert_eq!(group.last_reach_out_target(), None);

        // Re-set cap and test target user speaking directly in group resets too
        ConversationState::for_runtime(&ctx)
            .update_or_init("group:1", |conv| {
                conv.set_unanswered_reach_outs(2);
                conv.set_last_reach_out_target(Some("1001".to_string()));
                Ok(())
            })
            .unwrap();
        record_reserved2_incoming(
            &ctx,
            &cfg,
            "group:1",
            "target-1",
            json!({"sender": "阿明", "userId": "1001", "text": "怎么啦", "isSelf": false, "time": 4000}),
        )
        .unwrap();
        let group = ConversationState::for_runtime(&ctx)
            .read("group:1")
            .unwrap()
            .unwrap();
        assert_eq!(group.unanswered_reach_outs(), 0);

        // Private chat: poke of someone else must not reset, target reply resets
        record_reserved2_incoming(
            &ctx,
            &cfg,
            "private:7001",
            "poke-other",
            json!({"sender": "小北", "userId": "7001", "text": "[拍一拍] 小北拍了拍别人", "isSelf": false, "forYou": false, "time": 5000}),
        )
        .unwrap();
        let priv_conv = ConversationState::for_runtime(&ctx)
            .read("private:7001")
            .unwrap()
            .unwrap();
        assert_eq!(priv_conv.unanswered_reach_outs(), 2);

        record_reserved2_incoming(
            &ctx,
            &cfg,
            "private:7001",
            "priv-reply",
            json!({"sender": "小北", "userId": "7001", "text": "刚看到你消息", "isSelf": false, "time": 6000}),
        )
        .unwrap();
        let priv_conv = ConversationState::for_runtime(&ctx)
            .read("private:7001")
            .unwrap()
            .unwrap();
        assert_eq!(priv_conv.unanswered_reach_outs(), 0);
        assert_eq!(priv_conv.last_reach_out_target(), None);
    }

    #[test]
    fn patch_reserved2_incoming_transcript_updates_recent_and_unread_without_activity_log() {
        let root = TestDir::new("patch-transcript");
        let ctx = test_context(&root, json!({"allow":{"groups":[8801]}}));
        let cfg = json!({"socialV2": {"context": {"fullTextMaxChars": 4000}}});
        let key = "group:8801";
        let inbound_key = "group:8801|message:55";
        let token = ConversationState::for_runtime(&ctx)
            .update_or_init(key, |conv| {
                conv.set_unanswered_reach_outs(1);
                conv.set_last_reach_out_target(Some("9999".to_string()));
                Ok(conv.ensure_token())
            })
            .unwrap();
        let seq = record_reserved2_incoming(
            &ctx,
            &cfg,
            key,
            inbound_key,
            json!({
                "messageId": "55",
                "sender": "阿明",
                "userId": "1001",
                "text": "[引用 小明：[语音]] [语音]",
                "plain": "[语音]",
                "tail": "[语音]",
                "isSelf": false,
                "time": 1000,
                "forYou": false,
                "forYouReason": crate::question::NOT_FOR_YOU,
            }),
        )
        .unwrap();

        // Wrong token must refuse without modifying stored state.
        let wrong = patch_reserved2_incoming_transcript(
            &ctx,
            &cfg,
            key,
            seq,
            inbound_key,
            Some("wrong-token"),
            None,
            "[语音转文字] 不会写入",
            true,
        )
        .unwrap();
        assert!(!wrong);

        // Long transcript (> 200 UTF-16 units) sets fullText/textChars/textTruncated on recentMessages,
        // keeps unread without fullText, updates forYou/forYouReason, and never writes qq-activity.log.
        let long_body = "测试语音".repeat(60); // 240 chars > 200
        let heard = crate::voice_stt::label(&long_body);
        let patched = patch_reserved2_incoming_transcript(
            &ctx,
            &cfg,
            key,
            seq,
            inbound_key,
            Some(&token),
            None,
            &heard,
            true,
        )
        .unwrap();
        assert!(patched, "matching seq/inboundKey/[语音] must patch");

        let conv = ConversationState::for_runtime(&ctx)
            .read(key)
            .unwrap()
            .unwrap();
        let recent = conv
            .field("recentMessages")
            .and_then(Value::as_array)
            .and_then(|a| a.last())
            .unwrap();
        let expected_full = format!("[引用 小明：[语音]] {heard}");
        assert_eq!(recent["fullText"], json!(expected_full));
        assert_eq!(
            recent["textChars"],
            json!(expected_full.encode_utf16().count())
        );
        assert_eq!(recent["textTruncated"], json!(true));
        assert_eq!(recent["text"].as_str().unwrap().encode_utf16().count(), 200);
        assert_eq!(
            recent["plain"].as_str().unwrap().encode_utf16().count(),
            200
        );
        assert_eq!(recent["forYou"], json!(true));
        assert_eq!(recent["forYouReason"], json!(crate::question::FOR_YOU_NAME));

        let unread = conv.unread().last().unwrap();
        assert!(
            unread.field("fullText").is_none(),
            "unread must not carry fullText"
        );
        assert_eq!(unread.field("textTruncated"), Some(&json!(true)));
        assert_eq!(
            unread.field("textChars"),
            Some(&json!(expected_full.encode_utf16().count()))
        );
        assert_eq!(unread.field("forYou"), Some(&json!(true)));
        assert_eq!(
            unread.field("forYouReason"),
            Some(&json!(crate::question::FOR_YOU_NAME))
        );
        assert_eq!(conv.unanswered_reach_outs(), 0);
        assert!(
            !root.0.join("data/qq-activity.log").exists(),
            "patching must not touch qq-activity.log"
        );

        // Second patch on same seq is a no-op because [语音] was already replaced.
        let second = patch_reserved2_incoming_transcript(
            &ctx,
            &cfg,
            key,
            seq,
            inbound_key,
            Some(&token),
            None,
            "[语音转文字] 重复",
            false,
        )
        .unwrap();
        assert!(!second);
    }

    #[test]
    fn service_loss_final_mimic_entry_blocks_old_reads_and_bound_tools_but_keeps_owner_settings() {
        for mode in [Mode::ChatOnly, Mode::ClosedAgent, Mode::Mimic] {
            let root = TestDir::new("last-private-permission");
            let key = "private:7001";
            let context = test_context(&root, json!({
                "ownerQQ": if mode == Mode::ClosedAgent { 7002 } else { 7001 },
                "allow":{"private":[7001]}, "allowAllWhenEmpty":true
            }));
            std::fs::write(root.0.join("data/mode.json"), json!({"mode":mode}).to_string()).unwrap();
            if mode == Mode::ClosedAgent {
                std::fs::write(root.0.join("data/closed-agent-owner.json"), br#"{"ownerQQ":7001}"#).unwrap();
            }
            let old = ensure_or_rotate(&context, key, false).unwrap();
            let setting = "conversation.voiceTts";
            crate::settings::apply_conversation(&context, key, setting, &json!(true), "administrator", "console").unwrap();
            let rights = |ctx: &RuntimeContext, cfg: &Value| {
                let request = json!({"key":key, "token":old});
                let status = crate::console::admin_request(ctx, "POST", "/api/authorize/read", Some(&request)).0;
                let menu = crate::mcp::discovered_tools_for_runtime(Some(ctx), cfg, Some(mode), Some(key));
                (status, !menu.is_empty())
            };
            let before = context.load_config().unwrap();
            assert_eq!(rights(&context, &before), (200, true));
            crate::settings::apply(&context, "allow.private", &json!([]), "administrator", "console").unwrap();
            let reopened = RuntimeContext::from_root(&root.0).unwrap();
            let after = reopened.load_config().unwrap();
            assert_eq!(after.pointer("/rollout/rustGroups"), before.pointer("/rollout/rustGroups"));
            assert!(after.pointer("/rollout/rustGroups").is_none());
            assert!(token_ok(&reopened, key, &old).unwrap());
            assert!(!inbound_admitted(&after, key));
            assert!(session_allowed(&after, key));
            assert!(crate::settings::conversation_admitted(&after, key));
            assert_eq!(crate::settings::conversation_value(&reopened, key, setting), Some(json!(true)));
            let expected = if mode == Mode::Mimic { (403, false) } else { (200, true) };
            assert_eq!(rights(&reopened, &after), expected, "{mode}");
        }
    }

    fn interrupted_inbound_permission(mode: Mode, deny: bool) {
        use crate::harness::store::verbatim;
        let root = TestDir::new("interrupted-inbound-grant");
        let key = "group:42";
        let mut cfg = json!({"allow":{"group":[42]}, "allowAllWhenEmpty":true});
        if deny {
            cfg["rollout"] = json!({"rustGroups":[key]});
        }
        let context = test_context(&root, cfg);
        std::fs::write(root.0.join("data/mode.json"), json!({"mode":mode}).to_string()).unwrap();
        let before = context.load_config().unwrap();
        assert!(crate::live_bridge::replay_admitted(mode, &before, key));
        let admission = capture_admission(&context, key).unwrap();
        let change = context.clone();
        AFTER_INBOUND_CREDENTIALS_READ.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                // Invalidate the policy marker and publish permission before token or ledger repair.
                let _gate = acquire_gate(&change).unwrap();
                let (setting, value) = if deny { ("deny.groups", json!([42])) } else { ("allow.groups", json!([])) };
                crate::settings::apply(&change, setting, &value, "administrator", "console").unwrap();
            }));
        });
        let published = if mode == Mode::Mimic {
            record_mimic_incoming_admitted(
                &context, &before, &admission.mode, Some(&admission), key, "pending",
                json!({"userId":"41","sender":"member","text":"pending","time":42}), None, |_, _| {},
            ).unwrap().is_some()
        } else {
            record_chat_incoming_admitted(
                &context, Some(&before), &admission.mode, Some(&admission), key,
                verbatim::Entry {
                    identity:"in:pending", message_id:None, sender_id:Some("41"),
                    sender:"member", text:"pending", at_ms:42, direction:"inbound",
                },
            ).unwrap()
        };
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        let after = reopened.load_config().unwrap();
        assert_eq!(after.pointer("/rollout/rustGroups"), before.pointer("/rollout/rustGroups"));
        assert_eq!(crate::turn_ledger::reset_count(&reopened, key).unwrap(), 0);
        assert!(!inbound_admitted(&after, key));
        let expected = !deny && mode == Mode::ChatOnly;
        assert_eq!(crate::live_bridge::replay_admitted(mode, &after, key), expected);
        let history = verbatim::read::Reader::open(&reopened, key, &after).unwrap().range(1, 10, 10).unwrap();
        let created = reopened.read_social_state().unwrap()["conversations"].get(key).is_some();
        assert_eq!((published, created, history.messages.len()), (expected, expected, usize::from(expected)),
            "current grant must decide publication for {mode}, deny={deny}");
    }

    #[test]
    fn service_loss_inbound_rechecks_last_explicit_entry() {
        interrupted_inbound_permission(Mode::ChatOnly, false);
        interrupted_inbound_permission(Mode::Mimic, false);
    }

    #[test]
    fn service_loss_inbound_rechecks_chat_deny() {
        interrupted_inbound_permission(Mode::ChatOnly, true);
    }

    #[test]
    fn service_loss_inbound_rechecks_mimic_deny() {
        interrupted_inbound_permission(Mode::Mimic, true);
    }

    fn set_inbound_learning_denial(context: &RuntimeContext, scoped: bool, deny: bool) {
        let (route, request) = if scoped {
            (
                "/api/settings/conversation/set",
                json!({"conversation":"group:42","setting":"conversation.temporary","value":deny}),
            )
        } else {
            (
                "/api/settings/set",
                json!({"setting":"memory.learning.mode","value":if deny { "disabled" } else { "scheduled" }}),
            )
        };
        let (status, body) = crate::console::admin_request(context, "POST", route, Some(&request));
        assert_eq!(status, 200, "{body}");
    }

    fn publish_inbound_for_learning_test(
        context: &RuntimeContext,
        admission: Option<&Admission>,
        event: &str,
    ) {
        let key = "group:42";
        let stamp = mode_stamp(context).unwrap();
        let cfg = context.load_config().unwrap();
        if stamp.mode == Mode::Mimic {
            assert!(record_mimic_incoming_admitted(
                context,
                &cfg,
                &stamp,
                admission,
                key,
                event,
                json!({"userId":"41","sender":"member","text":"original","time":42}),
                None,
                |_, _| {},
            )
            .unwrap()
            .is_some());
        } else {
            assert!(record_chat_incoming_admitted(
                context,
                Some(&cfg),
                &stamp,
                admission,
                key,
                crate::harness::store::verbatim::Entry {
                    identity: &format!("in:{event}"),
                    message_id: None,
                    sender_id: Some("41"),
                    sender: "member",
                    text: "original",
                    at_ms: 42,
                    direction: "inbound",
                },
            )
            .unwrap());
        }
    }

    fn assert_inbound_evidence(context: &RuntimeContext, retained: i64, excluded: i64) {
        let db = rusqlite::Connection::open(context.data_dir().join("conversations.db")).unwrap();
        let count = |sql: &str| db.query_row(sql, [], |row| row.get::<_, i64>(0)).unwrap();
        assert_eq!(
            count("SELECT count(*) FROM verbatim_messages WHERE text='original'"),
            retained
        );
        let exists = count("SELECT count(*) FROM sqlite_master WHERE type='table' AND name='digest_excluded'");
        let actual = if exists == 0 {
            0
        } else {
            count(
                "SELECT count(*) FROM digest_excluded e JOIN verbatim_messages m
                 ON m.conversation=e.conversation AND m.seq=e.seq WHERE m.text='original'",
            )
        };
        assert_eq!(
            actual, excluded,
            "an inbound original without an uninterrupted learning grant entered Digest evidence"
        );
    }

    #[test]
    fn inbound_policy_revocation_between_read_and_publish_preserves_continuity_without_learning() {
        for (mode, scoped) in [("mimic", true), ("chatonly", false)] {
            let root = TestDir::new(mode);
            let context = test_context(&root, json!({"allow":{"groups":[42]}}));
            std::fs::write(
                root.0.join("data/mode.json"),
                json!({"mode":mode}).to_string(),
            )
            .unwrap();
            let admission = capture_admission(&context, "group:42").unwrap();
            let owner_context = context.clone();
            AFTER_INBOUND_CREDENTIALS_READ.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move || {
                    set_inbound_learning_denial(&owner_context, scoped, true);
                    set_inbound_learning_denial(&owner_context, scoped, false);
                }));
            });
            publish_inbound_for_learning_test(&context, Some(&admission), "interleaved");
            assert_inbound_evidence(&context, 1, 1);
            let fresh = capture_admission(&context, "group:42").unwrap();
            publish_inbound_for_learning_test(&context, Some(&fresh), "fresh");
            assert_inbound_evidence(&context, 2, 1);

            let scheduled = capture_admission(&context, "group:42").unwrap();
            for enabled in [false, true] {
                let (status, body) = crate::console::admin_request(
                    &context,
                    "POST",
                    "/api/settings/set",
                    Some(&json!({"setting":"memory.autoFlush.enabled","value":enabled})),
                );
                assert_eq!(status, 200, "{body}");
            }
            publish_inbound_for_learning_test(&context, Some(&scheduled), "schedule-pause");
            assert_inbound_evidence(&context, 3, 1);
        }
    }

    #[test]
    fn inbound_unreadable_learning_grant_keeps_the_original_without_learning() {
        let root = TestDir::new("unreadable-learning-grant");
        let context = test_context(&root, json!({"allow":{"groups":[42]}}));
        set_inbound_learning_denial(&context, true, false);
        let admission = capture_admission(&context, "group:42").unwrap();
        let change = |value: &str| {
            let db = rusqlite::Connection::open(context.data_dir().join("settings.db")).unwrap();
            assert_eq!(
                db.execute(
                    "UPDATE conversation_settings SET value=?1
                     WHERE conversation='group:42' AND key='conversation.temporary'",
                    [value],
                )
                .unwrap(),
                1
            );
        };
        // Only the scoped policy is unreadable. Global config and credential
        // material are intact, so in-session continuity remains safe.
        change("invalid");
        publish_inbound_for_learning_test(&context, Some(&admission), "unreadable");
        assert_inbound_evidence(&context, 1, 1);
        change("false");
        let fresh = capture_admission(&context, "group:42").unwrap();
        publish_inbound_for_learning_test(&context, Some(&fresh), "fresh");
        assert_inbound_evidence(&context, 2, 1);
    }

    #[tokio::test]
    async fn inbound_journal_replay_never_regrants_denied_or_withdrawn_learning() {
        for scoped in [true, false] {
            let root = TestDir::new(if scoped { "queued-temporary" } else { "queued-disabled" });
            let context = test_context(&root, json!({"allow":{"groups":[42]}}));
            let key = "group:42";
            let first = capture_admission(&context, key).unwrap();
            set_inbound_learning_denial(&context, scoped, true);
            let second = capture_admission(&context, key).unwrap();
            let journal = crate::inbound::Journal::open(&context).unwrap();
            for (event, admission) in [
                ("withdrawn", Some(&first)),
                ("denied", Some(&second)),
                ("legacy", None),
            ] {
                journal
                    .record_received_with_admission_sync(event, key, "{}", 42, admission)
                    .unwrap();
            }
            drop(journal);
            set_inbound_learning_denial(&context, scoped, false);
            let fresh = capture_admission(&context, key).unwrap();
            let journal = crate::inbound::SharedJournal::new(
                crate::inbound::Journal::open(&context).unwrap(),
            );
            journal
                .record_received_with_admission("fresh".into(), key.into(), "{}".into(), 43, Some(fresh.clone()))
                .await
                .unwrap();
            let replay = journal.admitted_replayable_with_seq().await.unwrap();
            assert_eq!(replay.len(), 4);
            assert_eq!(replay[3].1.admission.as_ref(), Some(&fresh));
            for (_, entry) in replay {
                publish_inbound_for_learning_test(
                    &context,
                    entry.admission.as_ref(),
                    &entry.item.event_key,
                );
            }
            journal.drain().await;
            drop(journal);
            assert_inbound_evidence(&context, 4, 3);
        }
    }

    #[test]
    fn global_reset_keeps_the_bound_journal_when_its_identity_is_damaged() {
        use crate::conversation_state::pending_clear_document;
        use crate::inbound::Journal;

        let root = TestDir::new("reset-journal-binding");
        let ctx = test_context(&root, json!({}));
        let journal = Journal::open(&ctx).unwrap();
        journal.record_received("waiting", "group:1", "{}", 1).unwrap();
        crate::turn_ledger::LOSE_RESET_ACK.set(true);
        reset_all_v2(&ctx).unwrap_err();
        let original = pending_clear_document(&ctx).unwrap();
        let id = original[PENDING_GLOBAL_RESET]["boundaryV1"]["journalId"].as_str().unwrap();
        let db = rusqlite::Connection::open(root.0.join("data/inbound.db")).unwrap();
        let mut stripped = original.clone();
        let binding = stripped[PENDING_GLOBAL_RESET]["boundaryV1"].as_object_mut().unwrap();
        assert!(binding.remove("journalFile").is_some());
        write_console_document(&ctx, &stripped).unwrap();
        assert!(recover_global_reset(&ctx).is_err());
        assert_eq!(pending_clear_document(&ctx).unwrap(), stripped);
        for substitute in [None, Some(Value::Null), Some(json!("absent")), Some(json!("invalid"))] {
            let mut raw = original.clone();
            let boundary = raw[PENDING_GLOBAL_RESET]["boundaryV1"].as_object_mut().unwrap();
            boundary.remove("journalId");
            if let Some(value) = substitute {
                boundary.insert("journalId".into(), value);
            }
            write_console_document(&ctx, &raw).unwrap();
            assert!(recover_global_reset(&ctx).is_err());
            assert_eq!(pending_clear_document(&ctx).unwrap(), raw);
        }
        write_console_document(&ctx, &original).unwrap();
        assert_eq!(db.execute("DELETE FROM inbound_meta WHERE key='journal_id'", []).unwrap(), 1);
        assert!(Journal::open(&ctx).is_err(), "a partial identity was silently regenerated");
        assert!(recover_global_reset(&ctx).is_err());
        db.execute(
            "INSERT INTO inbound_meta(key,value) VALUES('journal_id',?1)",
            [crate::turn_ledger::mint_id("journal-")],
        ).unwrap();
        assert!(recover_global_reset(&ctx).is_err());
        assert_eq!(journal.stage_of("waiting").unwrap().as_deref(), Some("received"));
        assert!(pending_clear_document(&ctx).unwrap().get(PENDING_GLOBAL_RESET).is_some());
        db.execute("UPDATE inbound_meta SET value=?1 WHERE key='journal_id'", [id]).unwrap();
        recover_global_reset(&ctx).unwrap();
        assert_eq!(journal.stage_of("waiting").unwrap().as_deref(), Some("handled"));
        assert!(ctx.read_social_state().unwrap().get(PENDING_GLOBAL_RESET).is_none());
    }

    #[test]
    fn global_reset_first_use_keeps_new_stamped_and_unstamped_receipts() {
        use crate::inbound::Journal;

        let root = TestDir::new("reset-first-journal");
        let ctx = test_context(&root, json!({}));
        let earlier = capture_admission(&ctx, "group:1").unwrap();
        let writer = ctx.clone();
        global_reset::BEFORE_SETTLE.set(Some(Box::new(move || {
            assert!(!writer.data_dir().join("inbound.db").try_exists().unwrap());
            let key = "group:1";
            let fresh = capture_admission(&writer, key).unwrap();
            assert_ne!(earlier.reset_epoch, fresh.reset_epoch);
            let journal = Journal::open(&writer).unwrap();
            journal.record_received("unstamped", key, "{}", 1).unwrap();
            journal.record_received_with_admission_sync("current", key, "{}", 2, Some(&fresh)).unwrap();
            journal.record_received_with_admission_sync("delayed", key, "{}", 3, Some(&earlier)).unwrap();
        })));
        reset_all_v2(&ctx).unwrap();
        recover_global_reset(&ctx).unwrap();
        let journal = Journal::open(&ctx).unwrap();
        for event in ["unstamped", "current"] {
            assert_eq!(journal.stage_of(event).unwrap().as_deref(), Some("received"));
        }
        assert_eq!(
            journal.stage_of("delayed").unwrap().as_deref(),
            Some("handled"),
            "a delayed admission kept the previous epoch alive in the first journal"
        );
    }

    #[test]
    fn global_reset_first_use_refuses_a_changed_prior_root_after_publication() {
        use crate::conversation_state::pending_clear_document;
        use crate::inbound::Journal;

        let root = TestDir::new("reset-first-use-binding");
        let ctx = test_context(&root, json!({}));
        let key = "group:1";
        let earlier = capture_admission(&ctx, key).unwrap();
        let unrelated = Admission { reset_epoch: "other-root".into(), ..earlier.clone() };
        let writer = ctx.clone();
        global_reset::BEFORE_SETTLE.set(Some(Box::new(move || {
            assert!(!writer.data_dir().join("inbound.db").try_exists().unwrap());
            let fresh = capture_admission(&writer, key).unwrap();
            let journal = Journal::open(&writer).unwrap();
            for (event, admission) in [
                ("old", Some(&earlier)),
                ("other", Some(&unrelated)),
                ("fresh", Some(&fresh)),
                ("unstamped", None),
            ] {
                journal.record_received_with_admission_sync(event, key, "{}", 1, admission).unwrap();
            }
            crate::turn_ledger::FAIL_RESET_PROOF.set(true);
        })));
        reset_all_v2(&ctx).unwrap_err();
        let original = pending_clear_document(&ctx).unwrap();
        assert_eq!(original[PENDING_GLOBAL_RESET]["wiped"], true);
        assert_eq!(original[PENDING_GLOBAL_RESET]["boundaryV1"]["journalId"], "absent");
        let mut changed = original.clone();
        changed[PENDING_GLOBAL_RESET]["boundaryV1"]["priorRoot"] = json!("other-root");
        write_console_document(&ctx, &changed).unwrap();

        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        let result = recover_global_reset(&reopened);
        let journal = Journal::open(&reopened).unwrap();
        assert_eq!(
            journal.stage_of("other").unwrap().as_deref(), Some("received"),
            "a changed prior root retired an unrelated admission"
        );
        assert!(result.is_err());
        assert_eq!(pending_clear_document(&reopened).unwrap(), changed);
        assert!(reset_all_v2(&reopened).is_err());
        assert_eq!(pending_clear_document(&reopened).unwrap(), changed);
        for event in ["old", "other", "fresh", "unstamped"] {
            assert_eq!(journal.stage_of(event).unwrap().as_deref(), Some("received"));
        }

        write_console_document(&reopened, &original).unwrap();
        recover_global_reset(&reopened).unwrap();
        recover_global_reset(&reopened).unwrap();
        assert_eq!(journal.stage_of("old").unwrap().as_deref(), Some("handled"));
        for event in ["other", "fresh", "unstamped"] {
            assert_eq!(journal.stage_of(event).unwrap().as_deref(), Some("received"));
        }
        assert!(reopened.read_social_state().unwrap().get(PENDING_GLOBAL_RESET).is_none());
        assert_eq!(crate::turn_ledger::read_resets(&reopened).unwrap().len(), 1);
    }

    #[test]
    fn global_reset_selects_an_untagged_journal_read_only_and_accepts_its_later_upgrade() {
        use crate::inbound::Journal;

        let root = TestDir::new("reset-legacy-journal");
        let ctx = test_context(&root, json!({}));
        let journal = Journal::open(&ctx).unwrap();
        journal.record_received("before", "group:1", "{}", 1).unwrap();
        drop(journal);
        let db = rusqlite::Connection::open(root.0.join("data/inbound.db")).unwrap();
        db.execute("DELETE FROM inbound_meta WHERE key IN ('journal_id','journal_id_version')", []).unwrap();
        let untagged = || db.query_row(
            "SELECT COUNT(*) FROM inbound_meta WHERE key IN ('journal_id','journal_id_version')",
            [], |row| row.get::<_, i64>(0),
        ).unwrap() == 0;
        crate::turn_ledger::ROLL_BACK_RESET.set(true);
        assert!(reset_all_v2(&ctx).is_err());
        recover_global_reset(&ctx).unwrap();
        assert!(untagged());
        crate::turn_ledger::LOSE_RESET_ACK.set(true);
        assert!(reset_all_v2(&ctx).is_err());
        assert!(untagged());
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        let journal = Journal::open(&reopened).unwrap();
        assert!(!untagged());
        recover_global_reset(&reopened).unwrap();
        assert_eq!(journal.stage_of("before").unwrap().as_deref(), Some("handled"));
        assert_eq!(crate::turn_ledger::read_resets(&reopened).unwrap().len(), 1);
    }

    fn recover_legacy_bound_reset(with_file: bool) {
        use crate::inbound::Journal;
        use crate::turn_ledger::{global_reset_snapshot, record_global_reset};
        use sha2::{Digest, Sha256};

        let root = TestDir::new("reset-legacy-bound-journal");
        let ctx = test_context(&root, json!({}));
        let journal = Journal::open(&ctx).unwrap();
        journal.record_received("old", "group:1", "{}", 1).unwrap();
        let (cutoff, id, file) = crate::inbound::global_reset_boundary(&ctx).unwrap();
        let file = file.unwrap();
        let (version, binding) = if with_file {
            ("j2", format!("{cutoff}:{id}:{file}"))
        } else {
            ("j1", format!("{cutoff}:{id}"))
        };
        let digest = format!("{:x}", Sha256::digest(binding));
        let epoch = crate::turn_ledger::mint_id(&format!("reset-{version}-{}-", &digest[..24]));
        let prior = global_reset_snapshot(&ctx).unwrap();
        record_global_reset(&ctx, &BTreeMap::new(), &epoch, &prior).unwrap();
        let mut raw = ctx.read_social_state().unwrap();
        raw[PENDING_GLOBAL_RESET] = json!({
            "resetEpoch":epoch, "resetAt":10,
            "boundaryV1":{
                "priorRoot":"", "priorDecision":false, "priorGlobalSeq":prior.max_seq,
                "hadLedger":prior.had_ledger, "receiptCutoff":cutoff, "journalId":id
            }
        });
        if with_file {
            raw[PENDING_GLOBAL_RESET]["boundaryV1"]["journalFile"] = json!(file);
        }
        write_console_document(&ctx, &raw).unwrap();
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        recover_global_reset(&reopened).unwrap();
        assert_eq!(journal.stage_of("old").unwrap().as_deref(), Some("handled"));
        assert!(reopened.read_social_state().unwrap().get(PENDING_GLOBAL_RESET).is_none());
    }

    #[test]
    fn global_reset_recovers_a_j1_marker_that_predates_the_file_binding() {
        recover_legacy_bound_reset(false);
    }

    #[test]
    fn global_reset_recovers_a_j2_marker_with_its_original_journal_and_file() {
        recover_legacy_bound_reset(true);
    }

    #[test]
    fn global_reset_recovers_a_legacy_sequence_marker_without_claiming_a_journal_id() {
        use crate::inbound::Journal;
        use crate::turn_ledger::{global_reset_snapshot, record_global_reset};

        let root = TestDir::new("reset-legacy-boundary");
        let ctx = test_context(&root, json!({}));
        let journal = Journal::open(&ctx).unwrap();
        journal.record_received("old", "group:1", "{}", 3).unwrap();
        let prior = global_reset_snapshot(&ctx).unwrap();
        let epoch = "reset-legacy";
        record_global_reset(&ctx, &BTreeMap::new(), epoch, &prior).unwrap();
        let mut raw = ctx.read_social_state().unwrap();
        raw[PENDING_GLOBAL_RESET] = json!({
            "resetEpoch":epoch, "resetAt":10,
            "boundaryV1":{
                "priorRoot":"", "priorDecision":false, "priorGlobalSeq":prior.max_seq,
                "hadLedger":prior.had_ledger, "receiptCutoff":1
            }
        });
        write_console_document(&ctx, &raw).unwrap();
        journal.record_received("new", "group:1", "{}", 1).unwrap();
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        recover_global_reset(&reopened).unwrap();
        assert_eq!(journal.stage_of("old").unwrap().as_deref(), Some("handled"));
        assert_eq!(journal.stage_of("new").unwrap().as_deref(), Some("received"));
        assert!(reopened.read_social_state().unwrap().get(PENDING_GLOBAL_RESET).is_none());
    }

    #[test]
    fn global_reset_zero_cutoff_rejects_in_place_loss_of_an_untagged_journal() {
        use crate::inbound::Journal;

        let mut accepted = Vec::new();
        for case in ["truncated", "unrelated"] {
            let root = TestDir::new(case);
            let ctx = test_context(&root, json!({}));
            let path = ctx.data_dir().join("inbound.db");
            drop(Journal::open(&ctx).unwrap());
            let db = rusqlite::Connection::open(&path).unwrap();
            db.execute("DELETE FROM inbound_meta WHERE key IN ('journal_id','journal_id_version')", []).unwrap();
            drop(db);
            let saved = std::fs::read(&path).unwrap();
            let substitute = if case == "truncated" {
                Vec::new()
            } else {
                let other = ctx.data_dir().join("other.db");
                let db = rusqlite::Connection::open(&other).unwrap();
                db.execute_batch("CREATE TABLE unrelated(id INTEGER PRIMARY KEY AUTOINCREMENT)").unwrap();
                drop(db);
                std::fs::read(other).unwrap()
            };
            let replacement = substitute.clone();
            let selected = path.clone();
            global_reset::BEFORE_SETTLE.set(Some(Box::new(move || {
                // Overwrite only this closed test database, preserving the file ID.
                std::fs::write(selected, replacement).unwrap();
            })));
            let result = reset_all_v2(&ctx);
            let state = ctx.read_social_state().unwrap();
            if result.is_ok() || state[PENDING_GLOBAL_RESET]["wiped"] != true
                || std::fs::read(&path).unwrap() != substitute
            {
                accepted.push(case);
                continue;
            }
            let boundary = &state[PENDING_GLOBAL_RESET]["boundaryV1"];
            assert_eq!(boundary["receiptCutoff"], 0);
            assert!(boundary["journalId"].as_str().unwrap().starts_with("file-"));
            assert!(recover_global_reset(&ctx).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), substitute);
            std::fs::write(path, saved).unwrap();
            recover_global_reset(&ctx).unwrap();
            assert!(ctx.read_social_state().unwrap().get(PENDING_GLOBAL_RESET).is_none());
            assert_eq!(crate::turn_ledger::read_resets(&ctx).unwrap().len(), 1);
        }
        assert!(accepted.is_empty(), "global reset initialized an unrelated zero-cutoff file: {accepted:?}");
    }

    #[test]
    fn global_reset_zero_cutoff_checks_the_allocator_for_bound_and_first_use_journals() {
        use crate::inbound::Journal;

        let mut accepted = Vec::new();
        for first_use in [false, true] {
            let root = TestDir::new("reset-zero-allocator");
            let ctx = test_context(&root, json!({}));
            if !first_use {
                drop(Journal::open(&ctx).unwrap());
            }
            let key = "group:1";
            let earlier = capture_admission(&ctx, key).unwrap();
            let writer = ctx.clone();
            global_reset::BEFORE_SETTLE.set(Some(Box::new(move || {
                let journal = Journal::open(&writer).unwrap();
                journal.record_received_with_admission_sync("old", key, "{}", 1, Some(&earlier)).unwrap();
                let db = rusqlite::Connection::open(writer.data_dir().join("inbound.db")).unwrap();
                assert_eq!(db.execute("UPDATE sqlite_sequence SET seq=0 WHERE name='inbound_events'", []).unwrap(), 1);
            })));
            let result = reset_all_v2(&ctx);
            let state = ctx.read_social_state().unwrap();
            let journal = Journal::open(&ctx).unwrap();
            if result.is_ok() || state[PENDING_GLOBAL_RESET]["wiped"] != true
                || journal.stage_of("old").unwrap().as_deref() != Some("received")
            {
                accepted.push(first_use);
                continue;
            }
            let boundary = &state[PENDING_GLOBAL_RESET]["boundaryV1"];
            assert_eq!(boundary["receiptCutoff"], 0);
            assert_eq!(boundary["journalId"] == "absent", first_use);
            let db = rusqlite::Connection::open(ctx.data_dir().join("inbound.db")).unwrap();
            db.execute("UPDATE sqlite_sequence SET seq=1 WHERE name='inbound_events'", []).unwrap();
            recover_global_reset(&ctx).unwrap();
            assert_eq!(journal.stage_of("old").unwrap().as_deref(), Some("handled"));
            assert!(ctx.read_social_state().unwrap().get(PENDING_GLOBAL_RESET).is_none());
        }
        assert!(accepted.is_empty(), "allocator loss was accepted at zero cutoff, first use: {accepted:?}");
    }

    #[test]
    fn global_reset_legacy_time_marker_uses_receipt_time_when_sequence_order_differs() {
        use crate::inbound::Journal;
        use crate::turn_ledger::{global_reset_snapshot, record_global_reset};

        let root = TestDir::new("reset-legacy-time");
        let ctx = test_context(&root, json!({}));
        let journal = Journal::open(&ctx).unwrap();
        journal.record_received("later", "group:1", "{}", 11).unwrap();
        journal.record_received("at-cutoff", "group:1", "{}", 10).unwrap();
        let epoch = "reset-time";
        record_global_reset(&ctx, &BTreeMap::new(), epoch, &global_reset_snapshot(&ctx).unwrap()).unwrap();
        let mut raw = ctx.read_social_state().unwrap();
        raw[PENDING_GLOBAL_RESET] = json!({"resetEpoch":epoch, "resetAt":10});
        write_console_document(&ctx, &raw).unwrap();
        recover_global_reset(&ctx).unwrap();
        assert_eq!(journal.stage_of("later").unwrap().as_deref(), Some("received"));
        assert_eq!(journal.stage_of("at-cutoff").unwrap().as_deref(), Some("handled"));
        assert!(ctx.read_social_state().unwrap().get(PENDING_GLOBAL_RESET).is_none());
    }

    // The original journal schema predates admission stamps and media columns.
    const LEGACY_EVENTS: &str = "CREATE TABLE inbound_events (
        seq INTEGER PRIMARY KEY AUTOINCREMENT, event_key TEXT NOT NULL UNIQUE,
        conversation TEXT NOT NULL, origin TEXT NOT NULL, stage TEXT NOT NULL,
        received_ms INTEGER NOT NULL, updated_ms INTEGER NOT NULL, raw TEXT NOT NULL
    )";

    fn install_legacy_reset(ctx: &RuntimeContext, through: Option<i64>) -> (Value, i64) {
        use crate::turn_ledger::{global_reset_snapshot, record_global_reset};

        let epoch = "legacy-reset";
        let prior = global_reset_snapshot(ctx).unwrap();
        let seq = record_global_reset(ctx, &BTreeMap::new(), epoch, &prior).unwrap();
        let mut installed = ctx.read_social_state().unwrap();
        installed["resetEpoch"] = json!(epoch);
        let mut marker = json!({"resetEpoch":epoch, "resetAt":10, "wiped":true});
        if let Some(cutoff) = through {
            marker["boundaryV1"] = json!({
                "priorRoot":"", "priorDecision":false, "priorGlobalSeq":prior.max_seq,
                "hadLedger":prior.had_ledger, "receiptCutoff":cutoff
            });
        }
        installed[PENDING_GLOBAL_RESET] = marker;
        write_console_document(ctx, &installed).unwrap();
        (installed, seq)
    }

    #[test]
    fn global_reset_legacy_markers_only_initialize_missing_or_valid_empty_journals() {
        use crate::inbound::{self, Journal, ResetCutoff};

        let mut unsafe_opens = Vec::new();
        for (format, cutoff) in [("sequence", ResetCutoff::Sequence(0)), ("time", ResetCutoff::ReceivedAt(10))] {
            for condition in ["missing", "empty", "legacy", "truncated", "unrelated", "partial", "rewound"] {
                let root = TestDir::new(&format!("legacy-{format}-{condition}"));
                let ctx = test_context(&root, json!({}));
                let path = ctx.data_dir().join("inbound.db");
                let (installed, seq) = install_legacy_reset(&ctx, (format == "sequence").then_some(0));

                // A pre-upgrade journal has no identity pair. An early init
                // would add one even if settlement eventually refused the file.
                if condition == "legacy" {
                    let db = rusqlite::Connection::open(&path).unwrap();
                    db.execute_batch(LEGACY_EVENTS).unwrap();
                } else if condition != "missing" {
                    let journal = Journal::open(&ctx).unwrap();
                    if condition == "rewound" {
                        journal.record_received("old", "group:1", "{}", 1).unwrap();
                    }
                    drop(journal);
                    let db = rusqlite::Connection::open(&path).unwrap();
                    db.execute("DELETE FROM inbound_meta WHERE key IN ('journal_id','journal_id_version')", []).unwrap();
                }
                if matches!(condition, "truncated" | "unrelated" | "partial" | "rewound") {
                    let healthy = std::fs::read(&path).unwrap();
                    match condition {
                        "truncated" => std::fs::write(&path, []).unwrap(),
                        "unrelated" | "partial" => {
                            let other = ctx.data_dir().join("other.db");
                            let db = rusqlite::Connection::open(&other).unwrap();
                            let schema = if condition == "partial" {
                                // Enough columns for the settlement UPDATE, but no event identity or source.
                                "CREATE TABLE inbound_events (
                                    seq INTEGER PRIMARY KEY AUTOINCREMENT, stage TEXT,
                                    received_ms INTEGER, updated_ms INTEGER
                                )"
                            } else {
                                "CREATE TABLE unrelated(id INTEGER PRIMARY KEY AUTOINCREMENT)"
                            };
                            db.execute_batch(schema).unwrap();
                            drop(db);
                            std::fs::write(&path, std::fs::read(other).unwrap()).unwrap();
                        }
                        _ => {
                            let db = rusqlite::Connection::open(&path).unwrap();
                            assert_eq!(db.execute("UPDATE sqlite_sequence SET seq=0 WHERE name='inbound_events'", []).unwrap(), 1);
                        }
                    }
                    let damaged = std::fs::read(&path).unwrap();
                    let selected = inbound::global_reset_boundary(&ctx).is_ok();
                    let result = recover_global_reset(&ctx);
                    if selected || result.is_ok() || ctx.read_social_state().unwrap() != installed
                        || std::fs::read(&path).unwrap() != damaged
                    {
                        unsafe_opens.push((format, condition));
                        continue;
                    }
                    assert!(recover_global_reset(&ctx).is_err());
                    assert!(std::fs::read(&path).unwrap() == damaged);
                    std::fs::write(&path, healthy).unwrap();
                }
                let reopened = RuntimeContext::from_root(&root.0).unwrap();
                recover_global_reset(&reopened).unwrap();
                recover_global_reset(&reopened).unwrap();
                inbound::verify_reset_receipt(&reopened, "legacy-reset", seq, cutoff).unwrap();
                assert!(reopened.read_social_state().unwrap().get(PENDING_GLOBAL_RESET).is_none());
                if condition == "rewound" {
                    let journal = Journal::open(&reopened).unwrap();
                    let expected = if format == "time" { "handled" } else { "received" };
                    assert_eq!(journal.stage_of("old").unwrap().as_deref(), Some(expected));
                }
            }
        }
        assert!(unsafe_opens.is_empty(), "legacy reset changed damaged journals: {unsafe_opens:?}");
    }

    #[test]
    fn global_reset_legacy_upgrade_preserves_rows_and_uses_the_original_boundary() {
        use crate::inbound::{self, Journal, ResetCutoff};

        for through in [None, Some(1)] {
            let root = TestDir::new("legacy-populated");
            let ctx = test_context(&root, json!({}));
            let db = rusqlite::Connection::open(ctx.data_dir().join("inbound.db")).unwrap();
            db.execute_batch(LEGACY_EVENTS).unwrap();
            db.execute_batch(
                "INSERT INTO inbound_events(event_key, conversation, origin, stage, received_ms, updated_ms, raw)
                 VALUES ('first','group:1','live','received',11,11,'{}'),
                        ('second','group:1','live','received',10,10,'{}')",
            ).unwrap();
            drop(db);
            let (_, seq) = install_legacy_reset(&ctx, through);
            recover_global_reset(&ctx).unwrap();
            let reopened = RuntimeContext::from_root(&root.0).unwrap();
            recover_global_reset(&reopened).unwrap();
            let journal = Journal::open(&reopened).unwrap();
            let (first, second, cutoff) = match through {
                Some(n) => ("handled", "received", ResetCutoff::Sequence(n)),
                None => ("received", "handled", ResetCutoff::ReceivedAt(10)),
            };
            assert_eq!(journal.stage_of("first").unwrap().as_deref(), Some(first));
            assert_eq!(journal.stage_of("second").unwrap().as_deref(), Some(second));
            inbound::verify_reset_receipt(&reopened, "legacy-reset", seq, cutoff).unwrap();
            let (high, id, _) = inbound::global_reset_boundary(&reopened).unwrap();
            assert!(id.starts_with("journal-"));
            assert_eq!(high, 2);
            journal.record_received("second", "group:1", "{}", 12).unwrap();
            assert_eq!(journal.stage_of("second").unwrap().as_deref(), Some(second));
            assert_eq!(crate::turn_ledger::read_resets(&reopened).unwrap().len(), 1);
        }
    }

    #[test]
    fn global_reset_legacy_links_block_open_commit_and_receipt_proof() {
        use crate::inbound::{self, Journal, ResetCutoff, BEFORE_RESET_JOURNAL_COMMIT};

        let mut accepted = Vec::new();
        for (through, cutoff) in [(Some(1), ResetCutoff::Sequence(1)), (None, ResetCutoff::ReceivedAt(10))] {
            for phase in ["open", "commit", "proof"] {
                let root = TestDir::new("legacy-link");
                let ctx = test_context(&root, json!({}));
                let path = ctx.data_dir().join("inbound.db");
                let alias = ctx.data_dir().join("linked.db");
                if phase == "proof" {
                    Journal::open(&ctx).unwrap().record_received("old", "group:1", "{}", 1).unwrap();
                    let (_installed, seq) = install_legacy_reset(&ctx, through);
                    recover_global_reset(&ctx).unwrap();
                    std::fs::hard_link(&path, &alias).unwrap();
                    if inbound::verify_reset_receipt(&ctx, "legacy-reset", seq, cutoff).is_ok() {
                        accepted.push((through, phase));
                    }
                    std::fs::remove_file(&alias).unwrap();
                    inbound::verify_reset_receipt(&ctx, "legacy-reset", seq, cutoff).unwrap();
                } else if phase == "open" {
                    let db = rusqlite::Connection::open(&path).unwrap();
                    db.execute_batch(LEGACY_EVENTS).unwrap();
                    db.execute(
                        "INSERT INTO inbound_events VALUES(1,'old','group:1','live','received',1,1,'{}')",
                        [],
                    )
                    .unwrap();
                    drop(db);
                    let (installed, seq) = install_legacy_reset(&ctx, through);
                    let before = std::fs::read(&path).unwrap();
                    std::fs::hard_link(&path, &alias).unwrap();
                    let direct = Journal::open_for_global_reset(&ctx, "legacy-reset", seq, cutoff);
                    let recovered = recover_global_reset(&ctx);
                    std::fs::remove_file(&alias).unwrap();
                    if direct.is_ok()
                        || recovered.is_ok()
                        || ctx.read_social_state().unwrap() != installed
                        || std::fs::read(&path).unwrap() != before
                    {
                        accepted.push((through, phase));
                        continue;
                    }
                    recover_global_reset(&ctx).unwrap();
                    inbound::verify_reset_receipt(&ctx, "legacy-reset", seq, cutoff).unwrap();
                } else {
                    Journal::open(&ctx).unwrap().record_received("old", "group:1", "{}", 1).unwrap();
                    let (installed, seq) = install_legacy_reset(&ctx, through);
                    let link = alias.clone();
                    BEFORE_RESET_JOURNAL_COMMIT.set(Some(Box::new(move || {
                        std::fs::hard_link(path, link).unwrap();
                    })));
                    let result = recover_global_reset(&ctx);
                    std::fs::remove_file(&alias).unwrap();
                    if result.is_ok() || ctx.read_social_state().unwrap() != installed
                        || Journal::open(&ctx).unwrap().stage_of("old").unwrap().as_deref() != Some("received")
                    {
                        accepted.push((through, phase));
                        continue;
                    }
                    recover_global_reset(&ctx).unwrap();
                    inbound::verify_reset_receipt(&ctx, "legacy-reset", seq, cutoff).unwrap();
                }
            }
        }
        assert!(accepted.is_empty(), "legacy reset trusted a shared journal: {accepted:?}");
    }

    #[test]
    fn global_reset_legacy_invalid_structure_or_metadata_never_reaches_initialization() {
        let mut changed = Vec::new();
        let meta = "CREATE TABLE inbound_meta(key TEXT PRIMARY KEY,value INTEGER NOT NULL);";
        for through in [Some(0), None] {
            for case in ["view", "no-auto", "no-dedup", "partial-index", "nullable", "zero",
                         "bad-meta", "half-id", "half-version", "bad-id", "partial-receipt", "conflict"] {
                let root = TestDir::new(case);
                let ctx = test_context(&root, json!({}));
                let path = ctx.data_dir().join("inbound.db");
                let db = rusqlite::Connection::open(&path).unwrap();
                db.execute_batch("CREATE TABLE other(id INTEGER PRIMARY KEY AUTOINCREMENT)").unwrap();
                let schema = match case {
                    "view" => "CREATE VIEW inbound_events AS SELECT 1 AS seq, '' AS event_key,
                        '' AS conversation, '' AS origin, '' AS stage, 0 AS received_ms,
                        0 AS updated_ms, '' AS raw WHERE 0".to_string(),
                    "no-auto" => LEGACY_EVENTS.replace(" AUTOINCREMENT", ""),
                    "no-dedup" | "partial-index" => LEGACY_EVENTS.replace(" UNIQUE", ""),
                    "nullable" => LEGACY_EVENTS.replace("raw TEXT NOT NULL", "raw TEXT"),
                    _ => LEGACY_EVENTS.to_string(),
                };
                db.execute_batch(&schema).unwrap();
                let extra = match case {
                    "partial-index" => "CREATE UNIQUE INDEX partial_key ON inbound_events(event_key) WHERE stage='received'",
                    "zero" => "INSERT INTO inbound_events VALUES(0,'zero','group:1','live','received',1,1,'{}')",
                    "bad-meta" => "CREATE TABLE inbound_meta(other TEXT)",
                    "half-id" => "INSERT INTO inbound_meta VALUES('journal_id_version',1)",
                    "half-version" => "INSERT INTO inbound_meta VALUES('journal_id','journal-abcdefabcdefabcdefabcdef')",
                    "bad-id" => "INSERT INTO inbound_meta VALUES('journal_id_version',1),('journal_id','invalid')",
                    "partial-receipt" => "INSERT INTO inbound_meta VALUES('last_global_reset_seq',1)",
                    "conflict" => "INSERT INTO inbound_meta VALUES('last_global_reset_seq',1),('last_global_reset_epoch','different')",
                    _ => "",
                };
                if extra.starts_with("INSERT INTO inbound_meta") {
                    db.execute_batch(meta).unwrap();
                }
                db.execute_batch(extra).unwrap();
                drop(db);
                let (installed, _) = install_legacy_reset(&ctx, through);
                let before = std::fs::read(&path).unwrap();
                let result = recover_global_reset(&ctx);
                if result.is_ok() || ctx.read_social_state().unwrap() != installed
                    || std::fs::read(&path).unwrap() != before
                {
                    changed.push((through, case));
                }
            }
        }
        assert!(changed.is_empty(), "legacy reset initialized invalid evidence: {changed:?}");
    }

    #[test]
    fn global_reset_legacy_proof_rejects_a_partial_journal_identity() {
        use crate::inbound::{self, Journal, ResetCutoff};

        let root = TestDir::new("legacy-identity-proof");
        let ctx = test_context(&root, json!({}));
        let journal = Journal::open(&ctx).unwrap();
        let cutoff = ResetCutoff::Sequence(0);
        journal.settle_for_global_reset("legacy", 1, cutoff, 10).unwrap();
        let db = rusqlite::Connection::open(ctx.data_dir().join("inbound.db")).unwrap();
        db.execute("DELETE FROM inbound_meta WHERE key='journal_id'", []).unwrap();
        assert!(
            inbound::verify_reset_receipt(&ctx, "legacy", 1, cutoff).is_err()
                && journal.settle_for_global_reset("legacy", 1, cutoff, 11).is_err(),
            "a partial journal identity proved legacy settlement"
        );
    }

    #[test]
    fn global_reset_refuses_files_racing_first_journal_publication() {
        use crate::inbound::BEFORE_RESET_JOURNAL_CREATE;

        let mut adopted = Vec::new();
        for format in ["first", "sequence", "time"] {
            for race in ["empty", "half-id", "sidecar"] {
                let root = TestDir::new("journal-create-race");
                let ctx = test_context(&root, json!({}));
                if format != "first" {
                    install_legacy_reset(&ctx, (format == "sequence").then_some(0));
                }
                let data = ctx.data_dir().to_owned();
                let path = data.join("inbound.db");
                let witness = data.join("witness");
                let sidecar = data.join("inbound.db-wal");
                let evidence = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
                let saved = evidence.clone();
                BEFORE_RESET_JOURNAL_CREATE.set(Some(Box::new(move || {
                    let file = data.join("inbound.db");
                    assert!(!file.try_exists().unwrap());
                    if race == "sidecar" {
                        std::fs::write(data.join("witness"), b"isolated").unwrap();
                        std::fs::hard_link(data.join("witness"), data.join("inbound.db-wal")).unwrap();
                    } else {
                        std::fs::File::create_new(&file).unwrap();
                        if race == "half-id" {
                            let db = rusqlite::Connection::open(&file).unwrap();
                            db.execute_batch(LEGACY_EVENTS).unwrap();
                            db.execute_batch("CREATE TABLE inbound_meta(key TEXT PRIMARY KEY,value INTEGER NOT NULL);
                                INSERT INTO inbound_meta VALUES('journal_id_version',1)").unwrap();
                        }
                        saved.replace(std::fs::read(&file).unwrap());
                    }
                })));
                let failed = if format == "first" {
                    reset_all_v2(&ctx).is_err()
                } else {
                    recover_global_reset(&ctx).is_err()
                };
                assert!(BEFORE_RESET_JOURNAL_CREATE.take().is_none());
                let still_intact = || {
                    if race == "sidecar" {
                        !path.try_exists().unwrap() && sidecar.try_exists().unwrap()
                            && std::fs::read(&witness).unwrap() == b"isolated"
                    } else {
                        std::fs::read(&path).unwrap() == *evidence.borrow()
                    }
                };
                if !failed || !still_intact() || ctx.read_social_state().unwrap()[PENDING_GLOBAL_RESET]["wiped"] != true {
                    adopted.push((format, race));
                    continue;
                }
                assert!(recover_global_reset(&ctx).is_err());
                assert!(still_intact());
                std::fs::remove_file(if race == "sidecar" { &sidecar } else { &path }).unwrap();
                recover_global_reset(&ctx).unwrap();
                assert!(ctx.read_social_state().unwrap().get(PENDING_GLOBAL_RESET).is_none());
            }
        }
        assert!(adopted.is_empty(), "global reset adopted a competing journal: {adopted:?}");
    }

    #[test]
    fn global_reset_first_journal_publication_recovers_before_and_after_directory_sync() {
        use crate::guarded_file::STEP_HOOK;
        use crate::inbound::{self, ResetCutoff};

        let mut failed = Vec::new();
        for barrier in ["temp/sync", "dir/sync"] {
            let root = TestDir::new("journal-publication");
            let ctx = test_context(&root, json!({}));
            let (installed, seq) = install_legacy_reset(&ctx, Some(0));
            let hit = std::rc::Rc::new(std::cell::Cell::new(false));
            let signal = hit.clone();
            STEP_HOOK.set(Some(Box::new(move |step| {
                if step == barrier && !signal.replace(true) {
                    return Err(std::io::Error::other("fixture sync failure"));
                }
                Ok(())
            })));
            let result = recover_global_reset(&ctx);
            STEP_HOOK.set(None);
            let path = ctx.data_dir().join("inbound.db");
            if !hit.get() || result.is_ok() || ctx.read_social_state().unwrap() != installed
                || path.try_exists().unwrap() != (barrier == "dir/sync")
            {
                failed.push(barrier);
                continue;
            }
            let retained = inbound::global_reset_boundary(&ctx).unwrap();
            if barrier == "dir/sync" {
                assert!(retained.1.starts_with("journal-"));
            }
            assert!(inbound::verify_reset_receipt(&ctx, "legacy-reset", seq, ResetCutoff::Sequence(0)).is_err());
            recover_global_reset(&ctx).unwrap();
            if barrier == "dir/sync" {
                assert_eq!(inbound::global_reset_boundary(&ctx).unwrap(), retained);
            }
            inbound::verify_reset_receipt(&ctx, "legacy-reset", seq, ResetCutoff::Sequence(0)).unwrap();
            assert!(ctx.read_social_state().unwrap().get(PENDING_GLOBAL_RESET).is_none());
        }
        assert!(failed.is_empty(), "unsafe interrupted first journal publication: {failed:?}");
    }

    #[test]
    fn global_reset_legacy_time_checks_the_allocator_at_settlement_and_proof() {
        use crate::inbound::{self, Journal, ResetCutoff};

        let root = TestDir::new("legacy-receipt-proof");
        let ctx = test_context(&root, json!({}));
        let journal = Journal::open(&ctx).unwrap();
        let cutoff = ResetCutoff::ReceivedAt(10);
        journal.record_received("old", "group:1", "{}", 1).unwrap();
        let db = rusqlite::Connection::open(ctx.data_dir().join("inbound.db")).unwrap();
        let allocate = |n: i64| {
            assert_eq!(db.execute("UPDATE sqlite_sequence SET seq=?1 WHERE name='inbound_events'", [n]).unwrap(), 1);
        };
        allocate(0);
        let refused = journal.settle_for_global_reset("legacy", 1, cutoff, 11).is_err();
        let unchanged = journal.stage_of("old").unwrap().as_deref() == Some("received");
        allocate(1);
        journal.settle_for_global_reset("legacy", 1, cutoff, 12).unwrap();
        assert_eq!(journal.stage_of("old").unwrap().as_deref(), Some("handled"));
        inbound::verify_reset_receipt(&ctx, "legacy", 1, cutoff).unwrap();
        allocate(0);
        let rejected = inbound::verify_reset_receipt(&ctx, "legacy", 1, cutoff).is_err();
        assert_eq!((refused, unchanged, rejected), (true, true, true),
            "a time cutoff bypassed allocator verification");
    }

    #[test]
    fn global_reset_other_pass_finishes_before_clear_recovery_takes_interaction() {
        let root = TestDir::new("global-reset-clear");
        let ctx = test_context(&root, json!({}));
        let clear = json!({"key":"group:42","epoch":"pending-clear","historyOnly":true});
        let mut unpublished = crate::conversation_state::read_document(&ctx).unwrap();
        unpublished[PENDING_HISTORY_CLEAR] = clear.clone();
        unpublished[PENDING_GLOBAL_RESET] = json!({"resetEpoch":"pending", "resetAt":5});
        write_console_document(&ctx, &unpublished).unwrap();
        assert!(recover_global_reset(&ctx).is_err());
        assert_eq!(crate::conversation_state::pending_clear_document(&ctx).unwrap(), unpublished);
        unpublished.as_object_mut().unwrap().remove(PENDING_HISTORY_CLEAR);
        write_console_document(&ctx, &unpublished).unwrap();
        recover_global_reset(&ctx).unwrap();

        let writer = ctx.clone();
        let original_clear = clear.clone();
        global_reset::BEFORE_SETTLE.set(Some(Box::new(move || {
            let mut installed = crate::conversation_state::read_document(&writer).unwrap();
            assert_eq!(installed[PENDING_GLOBAL_RESET]["wiped"], true);
            installed[PENDING_HISTORY_CLEAR] = original_clear;
            write_console_document(&writer, &installed).unwrap();
            crate::turn_ledger::FAIL_RESET_PROOF.set(true);
        })));
        assert!(reset_all_v2(&ctx).is_err());
        let both = crate::conversation_state::pending_clear_document(&ctx).unwrap();
        assert_eq!(both[PENDING_HISTORY_CLEAR], clear);
        assert!(reset_all_v2(&ctx).is_err());
        assert_eq!(crate::conversation_state::pending_clear_document(&ctx).unwrap(), both);

        // A second pass wins interaction after the marker probe, using the
        // shared restore lease already held by the outer maintenance pass.
        let other = ctx.clone();
        global_reset::BEFORE_RECOVERY_LOCK.set(Some(Box::new(move || {
            recover_global_reset_under_restore(&other).unwrap();
            let after = crate::conversation_state::pending_clear_document(&other).unwrap();
            assert!(after.get(PENDING_GLOBAL_RESET).is_none());
            assert_eq!(after[PENDING_HISTORY_CLEAR], clear);
        })));
        assert!(
            crate::turn_recovery::recover_history_pass(&ctx).is_ok(),
            "completed global reset blocked the pending history clear"
        );
        let state = crate::conversation_state::read_document(&ctx).unwrap();
        assert!(state.get(PENDING_HISTORY_CLEAR).is_none());
        assert_eq!(crate::turn_ledger::read_resets(&ctx).unwrap().len(), 1);
    }

    #[test]
    fn global_reset_lost_ack_keeps_intent_until_the_committed_decision_can_be_read() {
        let root = TestDir::new("global-reset-lost-ack");
        let context = test_context(&root, json!({}));
        ensure_or_rotate(&context, "group:42", false).unwrap();
        crate::turn_ledger::LOSE_RESET_ACK.set(true);
        reset_all_v2(&context).unwrap_err();
        let raw = crate::conversation_state::pending_clear_document(&context).unwrap();
        assert!(raw.get(PENDING_GLOBAL_RESET).is_some(), "lost commit reply erased the reset intent");
        assert!(!crate::turn_ledger::FAIL_RESET_PROOF.get(), "missing decision verification");
        let epoch = raw[PENDING_GLOBAL_RESET]["resetEpoch"].clone();
        assert!(raw["conversations"]["group:42"].is_object());
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        recover_global_reset(&reopened).unwrap();
        recover_global_reset(&reopened).unwrap();
        let installed = crate::conversation_state::read_document(&reopened).unwrap();
        assert_eq!(installed["resetEpoch"], epoch);
        assert!(installed.get(PENDING_GLOBAL_RESET).is_none());
        assert!(installed["conversations"].get("group:42").is_none());
        assert_eq!(crate::turn_ledger::read_resets(&reopened).unwrap().len(), 1);
    }

    #[test]
    fn global_reset_requires_consistent_proof_and_never_replaces_an_installed_epoch_twice() {
        let root = TestDir::new("global-reset-proof");
        let ctx = test_context(&root, json!({}));
        crate::turn_ledger::LOSE_RESET_ACK.set(true);
        reset_all_v2(&ctx).unwrap_err();
        let initial = crate::conversation_state::pending_clear_document(&ctx).unwrap();
        recover_global_reset(&ctx).unwrap();
        let fresh = ensure_or_rotate(&ctx, "group:42", false).unwrap();
        let installed = crate::conversation_state::read_document(&ctx).unwrap();
        let epoch = &installed["resetEpoch"];
        let mut pending = installed.clone();
        let original = initial[PENDING_GLOBAL_RESET].clone();
        let mut existing = original.clone();
        existing["wiped"] = json!(true);
        let mut accepted = Vec::new();
        let mut reject = |label, marker| {
            pending[PENDING_GLOBAL_RESET] = marker;
            write_console_document(&ctx, &pending).unwrap();
            let result = recover_global_reset(&ctx);
            if result.is_ok()
                || crate::conversation_state::pending_clear_document(&ctx).unwrap() != pending
            {
                accepted.push(label);
            }
        };
        reject("missing epoch", json!({"resetAt":5}));
        reject("invalid time", json!({"resetEpoch":epoch,"resetAt":null}));
        reject("invalid phase", json!({"resetEpoch":epoch,"resetAt":5,"wiped":null}));
        reject("invalid boundary", json!({"resetEpoch":epoch,"resetAt":5,"boundaryV1":null}));
        reject("wrong root", json!({"resetEpoch":"different","resetAt":5,"wiped":true}));
        reject("changed journal cutoff kind", json!({"resetEpoch":epoch,"resetAt":5,"wiped":true}));
        for (label, field, replacement) in [
            ("changed prior root", "priorRoot", json!("unrelated")),
            ("changed ledger presence", "hadLedger", json!(true)),
        ] {
            let mut changed = existing.clone();
            assert_ne!(changed["boundaryV1"][field], replacement);
            changed["boundaryV1"][field] = replacement;
            reject(label, changed);
        }
        let mut changed = existing.clone();
        changed["boundaryV1"]["receiptCutoff"] = json!(99);
        reject("changed journal cutoff", changed);
        let db = crate::harness::store::open_write_connection(&ctx).unwrap();
        db.execute_batch("UPDATE turn_ledger_resets SET key='group:42'").unwrap();
        reject("wrong ledger scope", existing.clone());
        db.execute_batch("UPDATE turn_ledger_resets SET key='*';
            DELETE FROM turn_ledger_meta WHERE key='last_global_reset_epoch'").unwrap();
        reject("partial decision", existing.clone());
        db.execute_batch("DELETE FROM turn_ledger_meta WHERE key='last_global_reset_seq'").unwrap();
        reject("missing decision", existing);
        db.execute(
            "INSERT INTO turn_ledger_meta(key,value) VALUES
             ('last_global_reset_epoch',?1),('last_global_reset_seq','1')",
            [epoch.as_str().unwrap()],
        ).unwrap();
        drop(db);

        pending[PENDING_GLOBAL_RESET] = original;
        write_console_document(&ctx, &pending).unwrap();
        recover_global_reset(&ctx).unwrap();
        if token(&ctx, "group:42").unwrap() != Some(fresh) {
            accepted.push("replaced newer work");
        }
        assert!(accepted.is_empty(), "unsafe reset recovery: {accepted:?}");
        assert_eq!(crate::conversation_state::read_document(&ctx).unwrap(), installed);
        assert_eq!(crate::turn_ledger::read_resets(&ctx).unwrap().len(), 1);
    }

    #[test]
    fn global_reset_retry_uses_the_original_cutoff_and_a_later_rollback_keeps_new_work() {
        let root = TestDir::new("global-reset-retry");
        let ctx = test_context(&root, json!({}));
        let key = "group:42";
        let first = capture_admission(&ctx, key).unwrap();
        assert!(first.reset_epoch.is_empty());
        let journal = crate::inbound::Journal::open(&ctx).unwrap();
        let future = now_ms() + 60_000;
        journal.record_received("old", key, "{}", future).unwrap();
        journal.mark_processing(&["old".to_owned()], future).unwrap();
        crate::turn_ledger::LOSE_RESET_ACK.set(true);
        reset_all_v2(&ctx).unwrap_err();
        let raw = crate::conversation_state::pending_clear_document(&ctx).unwrap();
        let epoch = raw[PENDING_GLOBAL_RESET]["resetEpoch"].as_str().unwrap();
        journal.record_received("later", key, "{}", 1).unwrap();
        journal.record_received_with_admission_sync(
            "delayed", key, "{}", future, Some(&first),
        ).unwrap();
        drop(journal);
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        reset_all_v2(&reopened).unwrap();
        let journal = crate::inbound::Journal::open(&reopened).unwrap();
        let result = (
            crate::turn_ledger::read_resets(&reopened).unwrap().len(),
            journal.stage_of("old").unwrap(),
            journal.stage_of("later").unwrap(),
            journal.stage_of("delayed").unwrap(),
        );
        assert_eq!(
            result,
            (1, Some("handled".into()), Some("received".into()), Some("handled".into())),
            "a retried reset must settle only the original inputs"
        );
        assert_eq!(capture_admission(&reopened, key).unwrap().reset_epoch, epoch);
        let new_token = ensure_or_rotate(&reopened, key, false).unwrap();
        let admitted = capture_admission(&reopened, key).unwrap();
        journal.record_received_with_admission_sync(
            "current", key, "{}", 1, Some(&admitted),
        ).unwrap();
        for restored in [false, true] {
            if restored {
                // LiveSnapshot keeps reset rows, while the installed root can
                // differ from retained ledger metadata after restore.
                let db = crate::harness::store::open_write_connection(&reopened).unwrap();
                db.execute_batch("DELETE FROM turn_ledger_meta WHERE key IN
                    ('last_global_reset_epoch','last_global_reset_seq')").unwrap();
            }
            crate::turn_ledger::ROLL_BACK_RESET.set(true);
            reset_all_v2(&reopened).unwrap_err();
            let pending = crate::conversation_state::pending_clear_document(&reopened).unwrap();
            assert!(pending.get(PENDING_GLOBAL_RESET).is_some());
            // A restored ledger can retain reset rows without a current
            // decision. Both shapes must protect the original rollback proof.
            let mut changed = pending.clone();
            let boundary = &mut changed[PENDING_GLOBAL_RESET]["boundaryV1"];
            if restored {
                assert_eq!(boundary["priorDecision"], false);
                assert_ne!(boundary["priorGlobalSeq"], 0);
                boundary["priorGlobalSeq"] = json!(0);
            } else {
                assert!(boundary["priorDecision"]["epoch"].is_string());
                boundary["priorDecision"]["epoch"] = json!("unrelated");
            }
            assert!(
                crate::conversation_state::pending_reset(&changed).is_err(),
                "changed rollback evidence still matched the reset decision (restored={restored})"
            );
            recover_global_reset(&reopened).unwrap();
            recover_global_reset(&reopened).unwrap();
            assert_eq!(token(&reopened, key).unwrap().as_deref(), Some(new_token.as_str()));
            assert_eq!(journal.stage_of("current").unwrap().as_deref(), Some("received"));
            assert_eq!(crate::turn_ledger::read_resets(&reopened).unwrap().len(), 1);
        }
    }

    #[test]
    fn global_reset_handles_historical_volatile_receipts_during_publication() {
        let root = TestDir::new("global-reset-volatile");
        let ctx = test_context(&root, json!({}));
        let raw = json!({"conversations":{"group:42":{
            "modelSeenSeqs":[1], "stickerSendProtected":[{"id":"reserved"}]
        }}});
        std::fs::write(root.0.join("data/social-v2.json"), raw.to_string()).unwrap();
        assert!(reset_all_v2(&ctx).is_ok(), "reset compared volatile receipts after stripping them");
        let installed = crate::conversation_state::read_document(&ctx).unwrap();
        let kept = &installed["conversations"]["group:42"];
        assert_eq!(kept["stickerSendProtected"], json!([{"id":"reserved"}]));
        assert!(kept.get("modelSeenSeqs").is_none());
        assert!(installed.get(PENDING_GLOBAL_RESET).is_none());
    }

    #[test]
    fn global_reset_cleanup_distinguishes_a_locked_marker_from_a_lost_write_reply() {
        let root = TestDir::new("global-reset-cleanup");
        let ctx = test_context(&root, json!({}));
        let key = "group:42";
        let journal = crate::inbound::Journal::open(&ctx).unwrap();
        journal.record_received("old-cleanup", key, "{}", 10).unwrap();

        // Keep a real reader through the attempted marker removal, after
        // replacement has already made the new generation available.
        #[cfg(windows)]
        let pending = {
            use std::os::windows::fs::OpenOptionsExt;
            let lock = std::rc::Rc::new(std::cell::RefCell::new(None));
            let hold = lock.clone();
            let path = root.0.join("data/social-v2.json");
            global_reset::BEFORE_SETTLE.set(Some(Box::new(move || {
                let reader = std::fs::OpenOptions::new().read(true).share_mode(1 | 2).open(path).unwrap();
                hold.replace(Some(reader));
            })));
            reset_all_v2(&ctx).unwrap_err();
            assert!(lock.take().is_some());
            assert_eq!(journal.stage_of("old-cleanup").unwrap().as_deref(), Some("handled"));
            let raw = crate::conversation_state::pending_clear_document(&ctx).unwrap();
            assert_eq!(raw[PENDING_GLOBAL_RESET]["wiped"], true);
            true
        };
        #[cfg(not(windows))]
        let pending = false;

        let current = if pending {
            let fresh = ensure_or_rotate(&ctx, key, false).unwrap();
            let admission = capture_admission(&ctx, key).unwrap();
            journal.record_received_with_admission_sync(
                "new-cleanup", key, "{}", 5, Some(&admission)
            ).unwrap();
            Some(fresh)
        } else {
            None
        };
        global_reset::LOSE_CLEANUP_ACK.set(true);
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        let result = reset_all_v2(&reopened);
        assert!(!global_reset::LOSE_CLEANUP_ACK.get());
        assert!(
            result.is_ok(),
            "lost marker removal reply must be checked against the installed epoch and receipts"
        );
        let expected = if pending {
            GlobalResetOutcome::RecoveredExisting { cleanup_pending: false }
        } else {
            GlobalResetOutcome::Installed { cleanup_pending: false }
        };
        assert_eq!(result.unwrap(), expected);
        crate::turn_recovery::recover_history_pass(&reopened).unwrap();
        let state = crate::conversation_state::read_document(&reopened).unwrap();
        assert!(state.get(PENDING_GLOBAL_RESET).is_none());
        assert_eq!(crate::turn_ledger::read_resets(&reopened).unwrap().len(), 1);
        if let Some(fresh) = current {
            assert_eq!(token(&reopened, key).unwrap(), Some(fresh));
            assert_eq!(journal.stage_of("new-cleanup").unwrap().as_deref(), Some("received"));
        }
    }

    #[test]
    fn wave_c_global_reset_recovery_busy_rollback_and_post_reset_fencing() {
        let root = TestDir::new("wave-c-global-reset");
        let cfg = json!({
            "consoleToken": "synthetic-wave-c-token",
            "ownerQQ": 7001,
            "allow": { "groups": [42], "private": [7001] }
        });
        let context = test_context(&root, cfg.clone());
        let key = "group:42";
        record_reserved2_incoming(
            &context,
            &cfg,
            key,
            "evt-pre",
            json!({
                "sender": "Alice",
                "userId": "2001",
                "text": "hello",
                "time": 1000,
                "isSelf": false
            }),
        )
        .unwrap();
        let tok_before = token(&context, key).unwrap().unwrap();
        // Attach a sticker liability so we verify reset preserves it across crash recovery.
        ConversationState::for_runtime(&context)
            .update_existing(key, |conv| {
                conv.set_field("stickerSendPending", json!([{"id": "stk-1", "count": 1}]));
                conv.set_field("lastReadThroughSeq", json!(7));
                Ok(())
            })
            .unwrap();
        let pre_turn = crate::turn_ledger::Recorder::begin(
            &context,
            key,
            "harness",
            "mention",
            &crate::send_outbox::token_epoch(&tok_before),
            &["group:42|message:1".to_string()],
            None,
        )
        .unwrap();
        let journal = crate::inbound::Journal::open(&context).unwrap();
        journal
            .record_received_with_admission_sync("group:42|message:1", key, "{}", 100, None)
            .unwrap();
        journal
            .record_received_with_admission_sync("group:42|message:2", key, "{}", 100, None)
            .unwrap();
        journal
            .mark_processing(&["group:42|message:2".to_string()], 101)
            .unwrap();

        // 1. Busy conversations.db fails reset_all_v2 BEFORE wiping state and strips pendingGlobalReset.
        {
            let mut busy_conn = crate::harness::store::open_write_connection(&context).unwrap();
            let busy_tx = busy_conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .unwrap();
            let err = reset_all_v2(&context).unwrap_err();
            assert_eq!(err.http_status(), 503, "unexpected busy error: {err:?}");
            drop(busy_tx);
        }
        assert_eq!(token(&context, key).unwrap().as_deref(), Some(tok_before.as_str()));
        let raw_after_busy = crate::conversation_state::pending_clear_document(&context).unwrap();
        assert!(raw_after_busy.get(PENDING_GLOBAL_RESET).is_none());

        // 2. Crash BEFORE SQLite commit: pendingGlobalReset present, nonce uncommitted -> strips intent without wiping.
        let mut uncommitted = crate::conversation_state::pending_clear_document(&context).unwrap();
        uncommitted[PENDING_GLOBAL_RESET] = json!({"resetEpoch": "uncommitted-ep", "resetAt": 500});
        write_console_document(&context, &uncommitted).unwrap();
        let backup_err = crate::backup::create(&context, &|| Ok(())).unwrap_err();
        assert!(backup_err.contains("global reset is in progress"), "{backup_err}");
        assert!(ConversationState::for_runtime(&context).read_document().is_err());
        recover_global_reset(&context).unwrap();
        assert_eq!(token(&context, key).unwrap().as_deref(), Some(tok_before.as_str()));

        // 3. Crash AFTER SQLite commit: pendingGlobalReset + committed global_reset -> finishes wipe, turn cancel & inbound settle.
        let mut floors = BTreeMap::new();
        floors.insert(key.to_string(), 7i64);
        let committed_epoch = "reset-committed-ep";
        let reset_seq = crate::turn_ledger::record_global_reset(
            &context,
            &floors,
            committed_epoch,
            &crate::turn_ledger::global_reset_snapshot(&context).unwrap(),
        )
        .unwrap();
        let mut committed_doc = crate::conversation_state::pending_clear_document(&context).unwrap();
        committed_doc[PENDING_GLOBAL_RESET] =
            json!({"resetEpoch": committed_epoch, "resetAt": now_ms() + 10_000});
        write_console_document(&context, &committed_doc).unwrap();
        recover_global_reset(&context).unwrap();

        let post_doc = ConversationState::for_runtime(&context).read_document().unwrap();
        assert_eq!(post_doc.reset_epoch(), json!(committed_epoch));
        let post_conv = post_doc.conversation(key).unwrap();
        assert_eq!(
            post_conv.field("stickerSendPending"),
            Some(&json!([{"id": "stk-1", "count": 1, "revoked": true}]))
        );
        assert_ne!(post_conv.token(), Some(tok_before.as_str()));
        assert_eq!(
            crate::turn_ledger::read_turn(&context, &pre_turn.id)
                .unwrap()
                .unwrap()
                .state,
            crate::turn_ledger::State::Cancelled
        );
        assert_eq!(
            journal.stage_of("group:42|message:1").unwrap().as_deref(),
            Some("handled")
        );
        assert_eq!(
            journal.stage_of("group:42|message:2").unwrap().as_deref(),
            Some("handled")
        );

        // 4. Fresh post-reset turn (begun_order > reset_seq) and fresh post-reset inbound event
        //    must survive delayed turn and journal settlement.
        let post_adm = capture_admission(&context, key).unwrap();
        assert_eq!(post_adm.reset_epoch, committed_epoch);
        journal
            .record_received_with_admission_sync(
                "group:42|message:3",
                key,
                "{}",
                now_ms() + 1,
                Some(&post_adm),
            )
            .unwrap();
        let post_turn = crate::turn_ledger::Recorder::begin(
            &context,
            key,
            "harness",
            "mention",
            "post-ep",
            &["group:42|message:3".to_string()],
            None,
        )
        .unwrap();
        cancel_ledger_turns_before(&context, None, reset_seq, "socialV2-reset").unwrap();
        journal.settle_for_global_reset(
            committed_epoch, reset_seq, crate::inbound::ResetCutoff::ReceivedAt(committed_doc[PENDING_GLOBAL_RESET]["resetAt"].as_i64().unwrap()), now_ms(),
        ).unwrap();
        assert_eq!(
            crate::turn_ledger::read_turn(&context, &post_turn.id)
                .unwrap()
                .unwrap()
                .state,
            crate::turn_ledger::State::Begun
        );
        assert_eq!(
            journal.stage_of("group:42|message:3").unwrap().as_deref(),
            Some("received")
        );

        // 5. ensure_or_rotate_admitted rejects stale admission without creating a social record.
        let stale_adm = Admission {
            reset_epoch: "stale-epoch".to_string(),
            ..post_adm.clone()
        };
        let rejected = ensure_or_rotate_admitted(&context, "group:99", false, Some(&stale_adm), None);
        assert!(matches!(rejected, Err(SocialError::Conflict(_))), "{rejected:?}");
        assert!(
            ConversationState::for_runtime(&context)
                .read("group:99")
                .unwrap()
                .is_none()
        );

        // 6. recover_global_reset keeps pendingGlobalReset(wiped=true) if inbound settlement fails,
        //    then clears it on retry once inbound storage recovers.
        let retry_epoch = "reset-retry-ep";
        let _ = crate::turn_ledger::record_global_reset(
            &context,
            &floors,
            retry_epoch,
            &crate::turn_ledger::global_reset_snapshot(&context).unwrap(),
        )
        .unwrap();
        let mut retry_doc = crate::conversation_state::pending_clear_document(&context).unwrap();
        retry_doc[PENDING_GLOBAL_RESET] = json!({"resetEpoch": retry_epoch, "resetAt": now_ms() + 20_000});
        write_console_document(&context, &retry_doc).unwrap();
        drop(journal);
        for suffix in ["", "-wal", "-shm"] {
            let p = context.data_dir().join(format!("inbound.db{suffix}"));
            if p.exists() {
                let _ = std::fs::remove_file(&p);
            }
        }
        std::fs::create_dir_all(context.data_dir().join("inbound.db")).unwrap();
        assert!(recover_global_reset(&context).is_err());
        let after_partial = crate::conversation_state::pending_clear_document(&context).unwrap();
        assert_eq!(after_partial[PENDING_GLOBAL_RESET]["wiped"], json!(true));
        std::fs::remove_dir_all(context.data_dir().join("inbound.db")).unwrap();
        recover_global_reset(&context).unwrap();
        let after_finish = crate::conversation_state::pending_clear_document(&context).unwrap();
        assert!(after_finish.get(PENDING_GLOBAL_RESET).is_none());

        // 7a. Finish A in a second pass, then commit B before A resumes.
        let mut reset_a_doc = crate::conversation_state::pending_clear_document(&context).unwrap();
        let reset_a_epoch = "reset-fence-a";
        let reset_a_at = now_ms() + 25_000;
        let reset_a_seq = crate::turn_ledger::record_global_reset(
            &context,
            &floors,
            reset_a_epoch,
            &crate::turn_ledger::global_reset_snapshot(&context).unwrap(),
        )
        .unwrap();
        reset_a_doc[PENDING_GLOBAL_RESET] = json!({"resetEpoch": reset_a_epoch, "resetAt": reset_a_at});
        write_console_document(&context, &reset_a_doc).unwrap();
        let hook_ctx = context.clone();
        global_reset::BEFORE_SETTLE.set(Some(Box::new(move || {
                recover_global_reset(&hook_ctx).unwrap();
                reset_all_v2(&hook_ctx).unwrap();
                let adm_b = capture_admission(&hook_ctx, key).unwrap();
                assert_ne!(adm_b.reset_epoch, reset_a_epoch);
                let j2 = crate::inbound::Journal::open(&hook_ctx).unwrap();
                j2.record_received_with_admission_sync(
                    "group:42|message:fence-b",
                    key,
                    "{}",
                    now_ms() + 26_000,
                    Some(&adm_b),
                )
                .unwrap();
        })));
        assert!(recover_global_reset(&context).is_err());
        let j3 = crate::inbound::Journal::open(&context).unwrap();
        assert_eq!(
            j3.stage_of("group:42|message:fence-b").unwrap().as_deref(),
            Some("received"),
            "older reset A must never retire event admitted under newer reset B via inbound_meta"
        );

        // The journal independently rejects an older decision.
        assert!(j3.settle_for_global_reset(
            reset_a_epoch, reset_a_seq, crate::inbound::ResetCutoff::ReceivedAt(reset_a_at), now_ms()
        ).is_err());

        // 7b. Superseding Reset C commits only to the ledger before cleanup.
        let mut base_adm = capture_admission(&context, key).unwrap();
        let mut reset_b2_doc = crate::conversation_state::pending_clear_document(&context).unwrap();
        let reset_b2_epoch = "reset-fence-b2";
        let reset_b2_at = now_ms() + 27_000;
        crate::turn_ledger::record_global_reset(
            &context,
            &floors,
            reset_b2_epoch,
            &crate::turn_ledger::global_reset_snapshot(&context).unwrap(),
        )
        .unwrap();
        reset_b2_doc[PENDING_GLOBAL_RESET] = json!({"resetEpoch": reset_b2_epoch, "resetAt": reset_b2_at});
        write_console_document(&context, &reset_b2_doc).unwrap();
        let hook_ctx_c = context.clone();
        global_reset::BEFORE_SETTLE.set(Some(Box::new(move || {
                let reset_c_epoch = "reset-fence-c";
                let _ = crate::turn_ledger::record_global_reset(
                    &hook_ctx_c,
                    &floors,
                    reset_c_epoch,
                    &crate::turn_ledger::global_reset_snapshot(&hook_ctx_c).unwrap(),
                )
                .unwrap();
                let adm_c = crate::inbound::Journal::open(&hook_ctx_c).unwrap();
                base_adm.reset_epoch = reset_c_epoch.to_string();
                base_adm.reset_count += 2;
                adm_c
                    .record_received_with_admission_sync(
                        "group:42|message:fence-c",
                        key,
                        "{}",
                        now_ms() + 28_000,
                        Some(&base_adm),
                    )
                    .unwrap();
        })));
        assert!(recover_global_reset(&context).is_err());
        assert!(recover_global_reset(&context).is_err());
        let remaining = crate::conversation_state::pending_clear_document(&context).unwrap();
        assert_eq!(remaining[PENDING_GLOBAL_RESET]["resetEpoch"], reset_b2_epoch);
        assert_eq!(
            j3.stage_of("group:42|message:fence-c").unwrap().as_deref(),
            Some("received"),
            "older reset B2 must stop when reset C has committed to the ledger"
        );
    }
}
