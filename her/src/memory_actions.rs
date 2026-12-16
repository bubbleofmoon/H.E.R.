//! Memory and settings actions behind the console `/api/memory/*` routes, stdio MCP memory tools and
//! harness memory tools. Conversation authority decides who may act; rows are reached only through
//! `memory::MemoryStore`, which applies scope and the private rule.
use std::collections::HashMap;
use std::num::NonZeroU32;
use std::ops::Add;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};

use governor::clock::{Clock, Reference};
use governor::middleware::NoOpMiddleware;
use governor::nanos::Nanos;
use governor::state::keyed::DashMapStateStore;
use governor::{Quota, RateLimiter};
use serde_json::{json, Value};

const CHAT_SETTINGS_MAX_WRITES_PER_MINUTE: NonZeroU32 = match NonZeroU32::new(6) {
    Some(n) => n,
    None => unreachable!(),
};
const CHAT_SETTINGS_RATE_LIMITED: &str = "配置修改过于频繁，请稍后再试";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ParityInstant(u64);

impl Add<Nanos> for ParityInstant {
    type Output = Self;

    fn add(self, other: Nanos) -> Self {
        Self(self.0.saturating_add(other.as_u64()))
    }
}

impl Reference for ParityInstant {
    fn duration_since(&self, earlier: Self) -> Nanos {
        self.0.saturating_sub(earlier.0).into()
    }

    fn saturating_sub(&self, duration: Nanos) -> Self {
        Self(self.0.saturating_sub(duration.as_u64()))
    }
}

/// Clock adapter for `governor` backed by `crate::parity_clock::now_ms()` (via
/// `social_state::now_ms()`, which honors `console::test_clock` in unit tests).
/// Returns `ParityInstant(0)` on the initial `RateLimiter::new` read so virtual
/// test clocks at any epoch compare >= start.
#[derive(Clone, Debug, Default)]
struct ParityClock {
    booted: Arc<AtomicBool>,
}

impl Clock for ParityClock {
    type Instant = ParityInstant;

    fn now(&self) -> Self::Instant {
        if !self.booted.swap(true, Ordering::AcqRel) {
            return ParityInstant(0);
        }
        let now_ms = crate::social_state::now_ms().max(0) as u64;
        ParityInstant(now_ms.saturating_mul(1_000_000))
    }
}

/// Per-`(runtime_data_dir, canonical_conv_key)` rate limiter for chat `settings-set` writes.
///
/// Lock order (`CODING_STANDARDS.md`): the in-memory `DashMapStateStore` shard lock performs no
/// I/O, awaits, sleeps, or nested lock acquisitions and is released before `check_key` returns;
/// it is strictly a leaf inside `locks/restore-writers.lock -> locks/social-v2.lock`.
static CHAT_SETTINGS_LIMITER: LazyLock<
    RateLimiter<
        (String, String),
        DashMapStateStore<(String, String)>,
        ParityClock,
        NoOpMiddleware<ParityInstant>,
    >,
> = LazyLock::new(|| {
    RateLimiter::dashmap_with_clock(
        Quota::per_minute(CHAT_SETTINGS_MAX_WRITES_PER_MINUTE),
        ParityClock::default(),
    )
});

use crate::console::Request;
use crate::console_auth::{credential_digest, digests_equal, ConsoleAuthority};
use crate::social_state as authority;
use crate::memory::{
    EventSourceLink, ForgetError, MemoryStore, NewDatedEvent, NewMemory, VerifiedMessage,
};
use crate::runtime::RuntimeContext;

/// The MCP memory tools use the same authorization and mutations as the HTTP surface.
/// No console credential is supplied: a session cannot acquire administrator authority.
#[cfg(test)]
pub(crate) fn tool_action(context: &RuntimeContext, action: &str, args: &Value) -> Result<Value, String> {
    tool_action_with_status(context, action, args).map_err(|(_, error)| error)
}

fn action_config(context: &RuntimeContext, action: &str) -> Result<Value, (u16, String)> {
    context.load_config().map_err(|error| match (action, error) {
        ("settings-get" | "settings-set", crate::settings::STORAGE_ERROR) =>
            (503, crate::config_tx::SETTINGS_STORE_UNAVAILABLE.to_string()),
        ("settings-set", "runtime config is invalid") => (400, "selected runtime config is invalid".to_string()),
        _ => (503, error.to_string()),
    })
}

pub(crate) fn tool_action_with_status(
    context: &RuntimeContext,
    action: &str,
    args: &Value,
) -> Result<Value, (u16, String)> {
    let (body, headers) = normalize_tool_call(action, args);
    handle_inner(action, &headers, &HashMap::new(), &body, &Value::Null, context,
        ConsoleCapability::Conversation, None, &mut None)
}

fn normalize_tool_call(action: &str, args: &Value) -> (String, HashMap<String, String>) {
    let mut body = args.clone();
    if let Some(obj) = body.as_object_mut() {
        // Keep old Rust callers usable while exposing the frozen JS parameter names.
        for (old, new) in [("setting", "settingKey"), ("read_type", "readType"), ("read_id", "readId")] {
            if !obj.contains_key(new) { if let Some(v) = obj.get(old).cloned() { obj.insert(new.to_string(), v); } }
        }
        if action == "write" {
            obj.remove("messageId");
            obj.remove("supersedes");
        }
    }
    let headers = HashMap::from([("x-agent-token".to_string(), args["token"].as_str().unwrap_or("").to_string())]);
    (body.to_string(), headers)
}

struct VerifiedWrite {
    id: String,
    text: String,
    author_id: String,
    position: (i64, i64),
}

pub(crate) struct PreparedMemoryOp(MemoryOpKind);

struct MemoryWriteOp {
    key: String,
    owner_type: String,
    scope: Option<String>,
    kind: String,
    subject: Option<String>,
    content: String,
    tags: Option<String>,
    source: String,
    importance: f64,
    supersedes: Option<i64>,
    verified: Option<VerifiedWrite>,
    enforce_attribution: bool,
    is_owner_conv: bool,
    occurred_at: Option<String>,
    default_occurred_at: String,
    participants: Vec<String>,
    sources: Vec<EventSourceLink>,
}

enum MemoryOpKind {
    Acl {
        action: Option<AclAction>,
        reader_type: String,
        reader_id: String,
        read_type: String,
        read_id: String,
        level: String,
    },
    Archive {
        id: i64,
        archived: bool,
    },
    Write(Box<MemoryWriteOp>),
    History {
        key: String,
        id: i64,
    },
    Search {
        key: String,
        query: String,
        kinds: Vec<String>,
        limit: usize,
    },
    Forget {
        key: String,
        id: i64,
    },
    Preview {
        key: String,
        agent_token: String,
        conv: Value,
        cfg: Value,
    },
    Index {
        key: String,
    },
}

/// Authorize and parse a `memory_*` tool action under `locks/social-v2.lock`, releasing the
/// lock before returning so callers can subsequently lock a turn-scoped `MemoryStore` without
/// holding it across `locks/social-v2.lock`.
pub(crate) fn prepare_tool_action(
    context: &RuntimeContext,
    action: &str,
    args: &Value,
    acquire_restore_gate: bool,
) -> Result<PreparedMemoryOp, (u16, String)> {
    let _restore_gate = if acquire_restore_gate {
        Some(crate::restore::writer_gate_shared(context).map_err(|error| (503, error))?)
    } else {
        None
    };
    if crate::restore::recovery_pending(context) {
        return Err((503, crate::restore::RECOVERY_REASON.into()));
    }
    let _gate = crate::conversation_state::acquire(context)?;
    let fresh_cfg = action_config(context, action)?;
    let (body, headers) = normalize_tool_call(action, args);
    match parse_and_authorize(
        action,
        &headers,
        &HashMap::new(),
        &body,
        &fresh_cfg,
        context,
        ConsoleCapability::Conversation,
        None,
        &mut None,
        Some(&_gate),
    )? {
        Ok(_) => Err((404, format!("未知动作: {action}"))),
        Err(op) => Ok(op),
    }
}

pub(crate) fn execute_tool_action_with_store(
    context: &RuntimeContext,
    store: &MemoryStore,
    op: PreparedMemoryOp,
) -> Result<Value, (u16, String)> {
    if !store.has_guard() {
        return Err((503, "missing restore gate for memory action".to_string()));
    }
    if crate::restore::recovery_pending(context) {
        return Err((503, crate::restore::RECOVERY_REASON.into()));
    }
    execute_memory_op(store, op)
}

#[derive(Default)]
pub(crate) enum ConsoleCapability {
    #[default]
    Conversation,
    Configured([u8; 32]),
    Desktop(ConsoleAuthority),
}

pub(crate) enum AclAction { Grant, Revoke }

pub(crate) enum BrowserAcl {
    List,
    Write(AclAction, Value),
}

pub(crate) fn handle_http_tx(
    action: &str,
    req: &Request,
    cfg: &Value,
    context: &RuntimeContext,
    capability: ConsoleCapability,
    browser_acl: Option<BrowserAcl>,
) -> Result<crate::config_tx::CommitOutcome<Value>, crate::config_tx::CommitError> {
    let mut config_diff = None;
    match handle_inner(
        action,
        &req.headers,
        &req.query,
        &req.body,
        cfg,
        context,
        capability,
        browser_acl,
        &mut config_diff,
    ) {
        Ok(value) => Ok(crate::config_tx::CommitOutcome { value, config_diff }),
        Err((status, message)) => {
            Err(crate::config_tx::CommitError::with_diff(status, message, config_diff))
        }
    }
}

#[cfg(test)]
fn configured_header(headers: &HashMap<String, String>, cfg: &Value) -> ConsoleCapability {
    let expected = cfg["consoleToken"].as_str().unwrap_or("").trim();
    if let Some(value) = headers.get("x-console-token").map(|value| value.trim()) {
        if crate::console_auth::credential_eq(expected, value) {
            return ConsoleCapability::Configured(credential_digest(value));
        }
    }
    ConsoleCapability::Conversation
}

/// Focused tests of the conversation and configured-header policies.
#[cfg(test)]
pub(crate) fn handle(
    action: &str, headers: &HashMap<String, String>, query: &HashMap<String, String>,
    body: &str, cfg: &Value, context: &RuntimeContext,
) -> Result<Value, (u16, String)> {
    handle_inner(
        action,
        headers,
        query,
        body,
        cfg,
        context,
        configured_header(headers, cfg),
        None,
        &mut None,
    )
}

fn admin_token_ok(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    agent_token: &str,
) -> Result<bool, authority::SocialError> {
    if crate::rules::no_group_admin_enabled(cfg) {
        authority::owner_holds_token(context, cfg, key, agent_token)
    } else if key.starts_with("group:") {
        authority::holds_token(context, key, agent_token)
    } else {
        authority::owner_holds_token(context, cfg, key, agent_token)
    }
}

fn revalidate_preview_post_recall(
    context: &RuntimeContext,
    action: &str,
    key: &str,
    agent_token: &str,
    initial_cfg: &Value,
    block: &str,
) -> Result<(), (u16, String)> {
    let _restore_gate =
        crate::restore::writer_gate_shared(context).map_err(|error| (503, error))?;
    if crate::restore::recovery_pending(context) {
        return Err((503, crate::restore::RECOVERY_REASON.into()));
    }
    let _gate = crate::conversation_state::acquire(context)?;
    let fresh_after_cfg = action_config(context, action)?;
    if fresh_after_cfg
        .pointer("/memory/enabled")
        .and_then(Value::as_bool)
        == Some(false)
        && (initial_cfg
            .pointer("/memory/enabled")
            .and_then(Value::as_bool)
            != Some(false)
            || !block.is_empty())
    {
        return Err((403, "记忆模块已禁用".to_string()));
    }
    if !authority::holds_token(context, key, agent_token).map_err(|e| (503, e.to_string()))? {
        return Err((403, "会话令牌校验失败（须附上该对话的专属 token）".to_string()));
    }
    Ok(())
}

#[cfg(test)]
std::thread_local! {
    static AFTER_PREVIEW_RECALL_HOOK: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        const { std::cell::RefCell::new(None) };
}

/// One memory or settings action; native query parameters and JSON still merge, body first.
fn handle_inner(
    action: &str,
    headers: &HashMap<String, String>,
    query: &HashMap<String, String>,
    body: &str,
    _cfg: &Value,
    context: &RuntimeContext,
    capability: ConsoleCapability,
    browser_acl: Option<BrowserAcl>,
    config_diff: &mut Option<crate::config_tx::ConfigDiff>,
) -> Result<Value, (u16, String)> {
    // Block/defer unstopped memory.db and chat-tool settings.db/config.json access during an
    // active restore before acquiring the social/configuration gate.
    let mut restore_gate =
        Some(crate::restore::writer_gate_shared(context).map_err(|error| (503, error))?);
    if crate::restore::recovery_pending(context) {
        return Err((503, crate::restore::RECOVERY_REASON.into()));
    }
    let fresh_cfg = action_config(context, action)?;
    // Serialize with session reset/token rotation, and re-read configuration after waiting.
    // SQLite writers and ACL revocation below share this gate with MCP calls.
    let _gate = crate::conversation_state::acquire(context)?;
    let cfg = &fresh_cfg;
    match parse_and_authorize(
        action,
        headers,
        query,
        body,
        cfg,
        context,
        capability,
        browser_acl,
        config_diff,
        Some(&_gate),
    )? {
        Ok(value) => Ok(value),
        Err(PreparedMemoryOp(MemoryOpKind::Preview {
            key,
            agent_token,
            conv,
            cfg,
        })) => {
            drop(_gate);
            drop(restore_gate);
            let block = crate::briefing::preview_recall_block(context, &cfg, &conv, &key);
            #[cfg(test)]
            AFTER_PREVIEW_RECALL_HOOK.with(|slot| {
                if let Some(mut hook) = slot.borrow_mut().take() {
                    hook();
                }
            });
            revalidate_preview_post_recall(context, action, &key, &agent_token, &cfg, &block)?;
            Ok(json!({ "ok": true, "chars": block.encode_utf16().count(), "block": block }))
        }
        Err(op) => {
            let guard = restore_gate
                .take()
                .ok_or_else(|| (500, "missing restore gate for memory action".to_string()))?;
            let store = open_store_under_gate(context, cfg, guard)?;
            execute_memory_op(&store, op)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn parse_and_authorize(
    action: &str,
    headers: &HashMap<String, String>,
    query: &HashMap<String, String>,
    body: &str,
    cfg: &Value,
    context: &RuntimeContext,
    capability: ConsoleCapability,
    browser_acl: Option<BrowserAcl>,
    config_diff: &mut Option<crate::config_tx::ConfigDiff>,
    gate: Option<&crate::conversation_state::Gate>,
) -> Result<Result<Value, PreparedMemoryOp>, (u16, String)> {
    if let Some(browser_acl) = browser_acl {
        let (action, fields) = match browser_acl {
            BrowserAcl::List => (None, Value::Null),
            BrowserAcl::Write(action, fields) => (Some(action), fields),
        };
        return Ok(Err(parse_acl_op(action, &fields)));
    }
    // JS 的写法：POST 读 body、其它方法用 query 参数。两边都合进来，body 优先。
    let mut merged = serde_json::Map::new();
    for (k, v) in query {
        merged.insert(k.clone(), json!(v));
    }
    if let Value::Object(o) = crate::console::parse_object_body(body)? {
        for (k, v) in o {
            merged.insert(k, v);
        }
    }
    let b = Value::Object(merged);
    let console_ok = match capability {
        ConsoleCapability::Conversation => action == "archive"
            && matches!(context.console_authority, Some(ConsoleAuthority::Browser { .. })),
        ConsoleCapability::Configured(digest) => {
            let expected = cfg["consoleToken"].as_str().unwrap_or("").trim();
            if expected.is_empty() || !digests_equal(&digest, &credential_digest(expected)) {
                return Err((401, "console credential was revoked".into()));
            }
            true
        }
        ConsoleCapability::Desktop(proof) => {
            proof.recheck(context, cfg)?;
            true
        }
    };
    let agent_token = headers.get("x-agent-token").cloned().unwrap_or_default();
    let unavailable = |error: String| (503_u16, error);
    // `acl` 在 key 校验**之前**处理：控制台调用可以不带 key（JS 同序）
    if action == "acl" {
        let key0 = b.get("key").and_then(Value::as_str).unwrap_or("").trim();
        let owner_ok = admin_token_ok(context, cfg, key0, &agent_token)
            .map_err(|e| unavailable(e.to_string()))?;
        if !console_ok && !owner_ok {
            return Err((403, "权限调整仅限管理端私聊或控制台操作".to_string()));
        }
        let sub = match b.get("action").and_then(Value::as_str) {
            Some("grant") => Some(AclAction::Grant),
            Some("revoke") => Some(AclAction::Revoke),
            _ => None,
        };
        return Ok(Err(parse_acl_op(sub, &b)));
    }
    // `settings-*` 允许管理员私聊调用；控制台令牌拥有管理全权，不能从聊天上下文借用。
    if action == "settings-get" || action == "settings-set" {
        let key0 = b.get("key").and_then(Value::as_str).unwrap_or("").trim();
        if !admin_token_ok(context, cfg, key0, &agent_token)
            .map_err(|e| unavailable(e.to_string()))?
        {
            return Err((403, "配置调整仅限管理员私聊".to_string()));
        }
        if action == "settings-set" {
            let scope = context.data_dir().to_string_lossy().into_owned();
            let canonical_conv_key =
                authority::canonical_key(key0).unwrap_or_else(|| key0.to_string());
            if CHAT_SETTINGS_LIMITER
                .check_key(&(scope, canonical_conv_key))
                .is_err()
            {
                return Err((429, CHAT_SETTINGS_RATE_LIMITED.to_string()));
            }
        }
        match crate::config_tx::commit_chat_settings(
            action,
            &b,
            cfg,
            context,
            gate,
        ) {
            Ok(outcome) => {
                *config_diff = outcome.config_diff;
                return Ok(Ok(outcome.value));
            }
            Err(err) => {
                *config_diff = err.config_diff;
                return Err((err.status, err.message));
            }
        }
    }
    if action == "archive" {
        let key = b.get("key").and_then(Value::as_str).unwrap_or("");
        let owner_ok = admin_token_ok(context, cfg, key, &agent_token)
            .map_err(|e| unavailable(e.to_string()))?;
        if !console_ok && !owner_ok {
            return Err((403, "条目归档仅限管理端私聊或控制台执行".to_string()));
        }
        let id = b.get("id").and_then(Value::as_i64).filter(|id| *id > 0).ok_or((400, "id 无效".to_string()))?;
        let archived = b.get("archived").and_then(Value::as_bool).unwrap_or(true);
        return Ok(Err(PreparedMemoryOp(MemoryOpKind::Archive { id, archived })));
    }
    let key = b.get("key").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    if key.is_empty() {
        return Err((400, "key 不能为空".to_string()));
    }
    // 必须校验目标会话自己的 agent token，避免借控制台令牌跨会话读取语料。
    if !authority::holds_token(context, &key, &agent_token)
        .map_err(|e| unavailable(e.to_string()))?
    {
        return Err((403, "会话令牌校验失败（须附上该对话的专属 token）".to_string()));
    }
    match action {
        "write" => {
            let content = b.get("content").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            if content.is_empty() {
                return Err((400, "content 不能为空".to_string()));
            }
            let kind = b.get("kind").and_then(|v| v.as_str()).unwrap_or("fact").to_string();
            let subject = b.get("subject").and_then(|v| v.as_str()).map(|s| s.to_string());
            let tags = b.get("tags").and_then(|v| v.as_str()).map(|s| s.to_string());
            let source = b.get("source").and_then(|v| v.as_str()).unwrap_or("agent").to_string();
            let importance = b.get("importance").and_then(|v| v.as_f64()).unwrap_or(0.5);
            let supersedes = b.get("supersedes").map(|value| {
                value.as_i64().filter(|id| *id > 0).ok_or((400, "supersedes 无效".to_string()))
            }).transpose()?;
            let verified = if let Some(message_id) = b.get("messageId") {
                let message_id = message_id.as_str().filter(|id| !id.is_empty())
                    .ok_or((400, "messageId 无效".to_string()))?;
                let conversation = crate::conversation_state::ConversationState::for_runtime(context)
                    .read(&key)
                    .map_err(|(_, e)| e)
                    .map_err(unavailable)?
                    .map(|c| c.to_value())
                    .unwrap_or_else(|| json!({}));
                let message = verified_message(&conversation, &key, message_id, &content)
                    .ok_or((400, "内容必须与本会话的原消息一致".to_string()))?;
                Some(VerifiedWrite {
                    id: message.id.to_string(),
                    text: message.text.to_string(),
                    author_id: message.author_id.to_string(),
                    position: message.position,
                })
            } else {
                if supersedes.is_some() {
                    return Err((400, "更正需要原消息".to_string()));
                }
                None
            };
            let owner_type = b.get("ownerType").and_then(|v| v.as_str()).unwrap_or("session").to_string();
            let scope = b.get("scope").and_then(|v| v.as_str()).map(str::to_string);
            let is_owner_conv = authority::owner_conversation(cfg).as_deref() == Some(key.as_str());
            let enforce_attribution = crate::rules::no_group_rewrite_owner_or_persona_enabled(cfg);
            if !is_owner_conv && enforce_attribution && (owner_type != "session" || scope.as_deref() == Some("private")) {
                return Err((403, "群聊或非管理员对话无权改写管理员或私聊记忆".to_string()));
            }
            let occurred_at = b
                .get("occurredAt")
                .or_else(|| b.get("occurred_at"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.chars().take(64).collect());
            let default_occurred_at = crate::local_time::at(
                authority::now_ms(),
                &crate::local_time::configured_zone(cfg),
            )
            .date()
            .to_string();
            let participants = parse_event_participants(b.get("participants"));
            let sources = parse_event_sources(&key, b.get("sources"));
            Ok(Err(PreparedMemoryOp(MemoryOpKind::Write(Box::new(
                MemoryWriteOp {
                    key,
                    owner_type,
                    scope,
                    kind,
                    subject,
                    content,
                    tags,
                    source,
                    importance,
                    supersedes,
                    verified,
                    enforce_attribution,
                    is_owner_conv,
                    occurred_at,
                    default_occurred_at,
                    participants,
                    sources,
                },
            )))))
        }
        "history" => {
            let id = b.get("id").and_then(Value::as_i64).filter(|id| *id > 0)
                .ok_or((400, "id 无效".to_string()))?;
            Ok(Err(PreparedMemoryOp(MemoryOpKind::History { key, id })))
        }
        "search" => {
            let query = b.get("query").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let kinds: Vec<String> = b
                .get("kinds")
                .and_then(|v| v.as_str())
                .map(|s| s.split(',').filter(|x| !x.is_empty()).map(|x| x.to_string()).collect())
                .unwrap_or_default();
            // query 参数都是**字符串**，只认 as_i64 会让 limit=3 变成默认 8
            let limit = b
                .get("limit")
                .and_then(|v| {
                    v.as_f64()
                        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
                })
                .filter(|n| n.is_finite())
                .unwrap_or(8.0)
                .clamp(1.0, 50.0) as usize;
            Ok(Err(PreparedMemoryOp(MemoryOpKind::Search { key, query, kinds, limit })))
        }
        "forget" => {
            let Some(number) = b.get("id").and_then(|v| v.as_f64().or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))).filter(|n| n.is_finite()) else {
                return Err((400, "id 无效".to_string()));
            };
            if number.fract() != 0.0 { return Err((403, "无权操作该条目（不在当前授权范围）".to_string())); }
            Ok(Err(PreparedMemoryOp(MemoryOpKind::Forget { key, id: number as i64 })))
        }
        "preview" => {
            let conv = crate::conversation_state::ConversationState::for_runtime(context)
                .read(&key)
                .map_err(|(_, e)| e)
                .map_err(unavailable)?
                .map(|c| c.to_value())
                .unwrap_or_else(|| json!({}));
            Ok(Err(PreparedMemoryOp(MemoryOpKind::Preview {
                key,
                agent_token,
                conv,
                cfg: cfg.clone(),
            })))
        }
        "index" => Ok(Err(PreparedMemoryOp(MemoryOpKind::Index { key }))),
        _ => Err((404, format!("未知动作: {action}"))),
    }
}

fn parse_event_participants(value: Option<&Value>) -> Vec<String> {
    let mut participants = Vec::new();
    let Some(arr) = value.and_then(Value::as_array) else {
        return participants;
    };
    for item in arr {
        let s = item
            .as_str()
            .map(str::trim)
            .map(str::to_string)
            .or_else(|| item.as_i64().map(|n| n.to_string()))
            .unwrap_or_default();
        let s: String = s.chars().take(64).collect();
        if !s.is_empty() && !participants.contains(&s) {
            participants.push(s);
            if participants.len() >= 20 {
                break;
            }
        }
    }
    participants
}

fn parse_event_sources(key: &str, value: Option<&Value>) -> Vec<EventSourceLink> {
    let mut sources = Vec::new();
    let Some(arr) = value.and_then(Value::as_array) else {
        return sources;
    };
    for item in arr.iter().take(20) {
        if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            sources.push(EventSourceLink {
                conversation: key.to_string(),
                message_seq: None,
                message_id: Some(s.chars().take(128).collect()),
                quote: None,
            });
        } else if let Some(obj) = item.as_object() {
            let message_seq = obj
                .get("messageSeq")
                .or_else(|| obj.get("seq"))
                .and_then(Value::as_i64)
                .filter(|seq| *seq > 0);
            let message_id = obj
                .get("messageId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.chars().take(128).collect());
            let quote = obj
                .get("quote")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.chars().take(240).collect());
            if message_seq.is_some() || message_id.is_some() || quote.is_some() {
                sources.push(EventSourceLink {
                    conversation: key.to_string(),
                    message_seq,
                    message_id,
                    quote,
                });
            }
        }
    }
    sources
}

fn parse_acl_op(action: Option<AclAction>, b: &Value) -> PreparedMemoryOp {
    PreparedMemoryOp(MemoryOpKind::Acl {
        action,
        reader_type: b.get("readerType").and_then(Value::as_str).unwrap_or("session").to_string(),
        reader_id: b.get("readerId").and_then(Value::as_str).unwrap_or("").to_string(),
        read_type: b.get("readType").and_then(Value::as_str).unwrap_or("*").to_string(),
        read_id: b.get("readId").and_then(Value::as_str).unwrap_or("*").to_string(),
        level: b.get("level").and_then(Value::as_str).unwrap_or("read").to_string(),
    })
}

fn execute_memory_op(
    store: &MemoryStore,
    op: PreparedMemoryOp,
) -> Result<Value, (u16, String)> {
    match op.0 {
        MemoryOpKind::Acl { action, reader_type, reader_id, read_type, read_id, level } => {
            let admin = store.admin();
            let error = |e: rusqlite::Error| (500, e.to_string());
            let mut result = json!({ "ok": true });
            match action {
                Some(AclAction::Grant) => {
                    result["id"] = json!(admin.grant(&reader_type, &reader_id, &read_type, &read_id, &level, "console").map_err(error)?);
                }
                Some(AclAction::Revoke) => {
                    result["removed"] = json!(admin.revoke(&reader_type, &reader_id, &read_type, &read_id, "console").map_err(error)?);
                }
                None => {}
            }
            result["acl"] = json!(admin.acl().map_err(error)?);
            Ok(result)
        }
        MemoryOpKind::Archive { id, archived } => {
            let changed = store.admin().archive(id, archived, "console").map_err(|e| (500, e.to_string()))?;
            Ok(json!({"ok":true,"changed":changed,"id":id,"archived":archived}))
        }
        MemoryOpKind::Write(write_op) => {
            let MemoryWriteOp {
                key,
                owner_type,
                scope,
                kind,
                subject,
                content,
                tags,
                source,
                importance,
                supersedes,
                verified,
                enforce_attribution,
                is_owner_conv,
                occurred_at,
                default_occurred_at,
                participants,
                mut sources,
            } = *write_op;
            let reader = store.for_reader(&key);
            let write_failed = |error| (500, format!("写入记忆失败：{}", crate::memory::search_error_message(&error)));
            let verified_provenance = if verified.is_some() {
                if is_owner_conv || !enforce_attribution {
                    "fact"
                } else {
                    "inference"
                }
            } else {
                "inference"
            };
            if let Some(v) = &verified {
                if sources.is_empty() {
                    sources.push(EventSourceLink {
                        conversation: key.clone(),
                        message_seq: Some(v.position.1),
                        message_id: Some(v.id.clone()),
                        quote: Some(v.text.clone()),
                    });
                }
            }
            let out = if let Some(v) = verified {
                let message = VerifiedMessage {
                    id: &v.id,
                    text: &v.text,
                    author_id: &v.author_id,
                    position: v.position,
                };
                reader.write_message_with_policy(message, supersedes, enforce_attribution).map_err(write_failed)?
                    .ok_or((409, "该记忆无法由此消息更正".to_string()))?
            } else {
                reader.write(&NewMemory {
                    owner_type: &owner_type,
                    scope: scope.as_deref(),
                    kind: &kind,
                    subject: subject.as_deref(),
                    content: &content,
                    tags: tags.as_deref(),
                    source: &source,
                    importance,
                }).map_err(write_failed)?
            };
            let event_id = if kind == "event" {
                let occurred = occurred_at.as_deref().unwrap_or(&default_occurred_at);
                let saved_at = authority::now_ms();
                Some(
                    reader
                        .write_dated_event(&NewDatedEvent {
                            occurred_at: occurred,
                            saved_at: Some(saved_at),
                            participants: &participants,
                            summary: &content,
                            sources: &sources,
                            provenance: verified_provenance,
                            source_kind: "live_note",
                        })
                        .map_err(write_failed)?,
                )
            } else {
                None
            };
            use sha1::{Digest, Sha1};
            let hash = format!("{:x}", Sha1::digest(content.as_bytes()));
            let mut result = json!({
                "ok": true,
                "id": out.id,
                "deduped": out.deduped,
                "archived": out.archived,
                "hash": hash
            });
            if let Some(eid) = event_id {
                result["eventId"] = json!(eid);
            }
            Ok(result)
        }
        MemoryOpKind::History { key, id } => {
            store.for_reader(&key).correction_history(id)
                .map_err(|e| (500, crate::memory::search_error_message(&e)))?
                .ok_or((404, "没有找到已更正的记忆".to_string()))
        }
        MemoryOpKind::Search { key, query, kinds, limit } => {
            let hits = store.for_reader(&key).search(&query, &kinds, limit)
                .map_err(|e| (500, format!("检索失败：{}", crate::memory::search_error_message(&e))))?;
            Ok(json!({ "ok": true, "count": hits.len(), "memories": hits }))
        }
        MemoryOpKind::Forget { key, id } => {
            // 先按可见范围确认这条确实看得见，看不见就当无权删（不是"不存在"）
            match store.for_reader(&key).forget(id) {
                Ok(Some(ok)) => Ok(json!({ "ok": ok })),
                Ok(None) => Err((403, "无权操作该条目（不在当前授权范围）".to_string())),
                Err(ForgetError::Check(e)) => Err((500, format!("检索失败：{e}"))),
                Err(ForgetError::Delete(e)) => Err((500, format!("删除失败：{e}"))),
            }
        }
        MemoryOpKind::Preview { .. } => {
            Err((400, "preview action must run outside borrowed memory store".to_string()))
        }
        MemoryOpKind::Index { key } => {
            let (total, terms) = store.for_reader(&key).index(12).map_err(|e| (500, format!("生成索引失败：{e}")))?;
            Ok(json!({ "ok": true, "total": total, "terms": terms }))
        }
    }
}

fn open_store_under_gate(
    context: &RuntimeContext,
    cfg: &Value,
    restore_gate: Option<std::fs::File>,
) -> Result<MemoryStore, (u16, String)> {
    crate::memory::open_store_under_gate(context, cfg, restore_gate)
        .map_err(|e| (500, format!("打开记忆库失败：{e}")))
}

/// Admin-only console memory view & audited owner card actions (`/api/memory/people`,
/// `/api/memory/person`, `/api/memory/person/approve`, `/api/memory/person/correct`,
/// `/api/memory/person/affinity`, `/api/memory/migration`, `/api/memory/migration/run`).
pub(crate) fn handle_person_card_route(
    req: &Request,
    context: &RuntimeContext,
) -> Result<Value, (u16, String)> {
    if crate::restore::recovery_pending(context) {
        return Err((503, crate::restore::RECOVERY_REASON.into()));
    }
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/api/memory/migration") => {
            let _restore_gate =
                crate::restore::writer_gate_shared(context).map_err(|e| (503, e))?;
            if crate::restore::recovery_pending(context) {
                return Err((503, crate::restore::RECOVERY_REASON.into()));
            }
            let (db_exists, status) =
                crate::memory::migration_status(context).map_err(|e| (503, e))?;
            return Ok(json!({
                "ok": true,
                "dbExists": db_exists,
                "status": status,
            }));
        }
        ("POST", "/api/memory/migration/run") => {
            let max_steps = if req.body.trim().is_empty() {
                None
            } else {
                let body = crate::console::parse_object_body(&req.body)?;
                match body.get("maxSteps") {
                    None | Some(Value::Null) => None,
                    Some(v) => {
                        let steps = v
                            .as_u64()
                            .filter(|n| *n > 0)
                            .ok_or_else(|| (400, "maxSteps 必须为正整数".to_string()))?;
                        Some(steps as usize)
                    }
                }
            };
            let stop = AtomicBool::new(false);
            let status = crate::memory::run_migration_once(context, &stop, max_steps)
                .map_err(|e| (503, e))?;
            return Ok(json!({
                "ok": true,
                "status": status,
            }));
        }
        _ => {}
    }
    let restore_gate = crate::restore::writer_gate_shared(context).map_err(|e| (503, e))?;
    if crate::restore::recovery_pending(context) {
        return Err((503, crate::restore::RECOVERY_REASON.into()));
    }
    let _gate = crate::conversation_state::acquire(context)?;
    let cfg = context.load_config().map_err(|e| (503, e.to_string()))?;
    let store = open_store_under_gate(context, &cfg, restore_gate)?;
    let detail_json = |detail: crate::memory::PersonCardDetail| {
        json!({
            "ok": true,
            "readOnly": true,
            "card": detail.card,
            "active": detail.active,
            "pending": detail.pending,
            "versions": detail.versions,
            "affinity": detail.affinity,
        })
    };
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/api/memory/people") => {
            let scope = req
                .query
                .get("scope")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty());
            let people = store
                .admin()
                .list_people_cards(scope)
                .map_err(|e| (500, format!("读取人物印象卡列表失败：{e}")))?;
            Ok(json!({
                "ok": true,
                "readOnly": true,
                "people": people,
            }))
        }
        ("GET", "/api/memory/person") => {
            let person = req
                .query
                .get("person")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| (400, "person 不能为空".to_string()))?;
            let scope = req
                .query
                .get("scope")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| (400, "scope 不能为空".to_string()))?;
            let detail = store
                .admin()
                .person_card_detail(person, scope)
                .map_err(|e| (500, format!("读取人物印象卡详情失败：{e}")))?
                .ok_or_else(|| (404, "未找到对应的人物印象卡".to_string()))?;
            Ok(detail_json(detail))
        }
        ("POST", "/api/memory/person/approve") => {
            let body = crate::console::parse_object_body(&req.body)?;
            let person = body
                .get("person")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| (400, "person 不能为空".to_string()))?;
            let scope = body
                .get("scope")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| (400, "scope 不能为空".to_string()))?;
            let approve = body
                .get("approve")
                .and_then(Value::as_bool)
                .ok_or_else(|| (400, "approve 必须为布尔值".to_string()))?;
            let detail = store
                .admin()
                .approve_pending_card(person, scope, approve)
                .map_err(|e| (500, format!("审批印象卡失败：{e}")))?
                .ok_or_else(|| (404, "未找到待审批的印象卡版本".to_string()))?;
            Ok(detail_json(detail))
        }
        ("POST", "/api/memory/person/correct") => {
            let body = crate::console::parse_object_body(&req.body)?;
            let person = body
                .get("person")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| (400, "person 不能为空".to_string()))?;
            let scope = body
                .get("scope")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| (400, "scope 不能为空".to_string()))?;
            let old_line = body
                .get("oldLine")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let new_line = body
                .get("newLine")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| (400, "newLine 不能为空".to_string()))?;
            store
                .correct_card_line(person, scope, old_line, new_line, Some("owner:console"))
                .map_err(|e| (500, format!("纠正印象卡失败：{e}")))?;
            let detail = store
                .admin()
                .person_card_detail(person, scope)
                .map_err(|e| (500, format!("读取纠正后印象卡失败：{e}")))?
                .ok_or_else(|| (404, "未找到对应的人物印象卡".to_string()))?;
            Ok(detail_json(detail))
        }
        ("POST", "/api/memory/person/affinity") => {
            let body = crate::console::parse_object_body(&req.body)?;
            let person = body
                .get("person")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| (400, "person 不能为空".to_string()))?;
            let raw_scope = body
                .get("scope")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| (400, "scope 不能为空".to_string()))?;
            let scope = crate::social_state::canonical_key(raw_scope)
                .ok_or_else(|| (400, "scope 必须为 group:<id> 或 private:<id>".to_string()))?;
            let expected_version = match body.get("expectedVersion") {
                None | Some(Value::Null) => None,
                Some(v) => Some(
                    v.as_i64()
                        .filter(|n| *n >= 0)
                        .ok_or_else(|| (400, "expectedVersion 必须为非负整数".to_string()))?,
                ),
            };
            let action = match body.get("action").and_then(Value::as_str) {
                Some("set") => {
                    let score = body
                        .get("score")
                        .and_then(Value::as_i64)
                        .filter(|n| (0..=100).contains(n))
                        .ok_or_else(|| (400, "score 必须为 0 到 100 的整数".to_string()))?;
                    crate::memory::AffinityAdminAction::Set(score as i32)
                }
                Some("pin") => {
                    let pinned = body
                        .get("pinned")
                        .and_then(Value::as_bool)
                        .ok_or_else(|| (400, "pinned 必须为布尔值".to_string()))?;
                    crate::memory::AffinityAdminAction::Pin(pinned)
                }
                Some("reset") => crate::memory::AffinityAdminAction::Reset,
                _ => {
                    return Err((400, "action 必须为 set、pin 或 reset".to_string()));
                }
            };
            let updated = store
                .admin()
                .mutate_affinity(person, &scope, action, expected_version)
                .map_err(|e| (500, format!("更新亲密度失败：{e}")))?;
            match updated {
                Ok(affinity) => Ok(json!({
                    "ok": true,
                    "person": person,
                    "scope": scope,
                    "affinity": affinity,
                })),
                Err(conflict) => Err((
                    409,
                    format!(
                        "亲密度版本冲突（当前版本 v{}，请刷新后重试）",
                        conflict.current_version
                    ),
                )),
            }
        }
        _ => Err((404, format!("未知动作: {}", req.path))),
    }
}

/// Use plain incoming text so a quoted reply cannot acquire the quoting sender's authority.
fn verified_message<'a>(
    conversation: &'a Value, key: &str, id: &'a str, content: &str,
) -> Option<VerifiedMessage<'a>> {
    let message = conversation.get("recentMessages")?.as_array()?.iter().find(|message| {
        message["messageId"].as_str() == Some(id)
            && message["isSelf"] == false
            && message["textTruncated"] != true
    })?;
    let text = message["plain"].as_str()?.trim();
    let user = message["userId"].as_str().filter(|user| !user.is_empty())?;
    if text != content || key.strip_prefix("private:").is_some_and(|peer| peer != user) {
        return None;
    }
    let position = (message["time"].as_i64()?, message["seq"].as_i64().unwrap_or_default());
    Some(VerifiedMessage { id, text, author_id: user, position })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    #[derive(Clone, Debug)]
    struct FixedStartClock {
        booted: Arc<AtomicBool>,
        now_ns: Arc<AtomicU64>,
    }

    impl Clock for FixedStartClock {
        type Instant = ParityInstant;

        fn now(&self) -> Self::Instant {
            if !self.booted.swap(true, Ordering::AcqRel) {
                return ParityInstant(0);
            }
            ParityInstant(self.now_ns.load(Ordering::Acquire))
        }
    }

    #[test]
    fn parity_instant_saturating_sub_clamps_to_zero_and_enforces_cap_near_epoch_zero() {
        assert_eq!(
            ParityInstant(1_000).saturating_sub(Nanos::from(60_000_000_000)),
            ParityInstant(0)
        );

        let now_ns = Arc::new(AtomicU64::new(1_000 * 1_000_000));
        let clock = FixedStartClock {
            booted: Arc::new(AtomicBool::new(false)),
            now_ns: Arc::clone(&now_ns),
        };
        let limiter = RateLimiter::dashmap_with_clock(
            Quota::per_minute(CHAT_SETTINGS_MAX_WRITES_PER_MINUTE),
            clock,
        );
        let key = ("data".to_string(), "private:1".to_string());

        for attempt in 1..=6 {
            assert!(
                limiter.check_key(&key).is_ok(),
                "write {attempt} within 6/min burst must succeed when clock starts < 60_000 ms"
            );
        }
        assert!(
            limiter.check_key(&key).is_err(),
            "7th write within 60_000 ms must be rate-limited even when clock < 60_000 ms"
        );

        now_ns.store(11_000 * 1_000_000, Ordering::Release);
        assert!(
            limiter.check_key(&key).is_ok(),
            "10_000 ms advance (< 60_000 ms) must replenish 1 write slot"
        );
        assert!(
            limiter.check_key(&key).is_err(),
            "immediate follow-up write after 1-slot replenish must be rate-limited"
        );
    }

    #[test]
    fn preview_fails_closed_when_token_rotates_or_memory_disables_mid_recall() {
        let dir = crate::install_root::development_root(
            std::env::temp_dir().join(format!("her-preview-toctou-{}", std::process::id())),
        );
        let cfg = json!({
            "consoleToken": "cfg-tok",
            "memory": { "enabled": true },
            "socialV2": { "conversations": { "private:1": {} } }
        });
        let _fix = crate::runtime::tests::runtime_fixture(
            dir.clone(),
            &cfg,
            &json!({"model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}),
        );
        let context = RuntimeContext::from_root(&dir).unwrap();
        crate::conversation_state::update_raw(&context, |doc| {
            doc["conversations"]["private:1"] = json!({
                "agentToken": "tok-old",
                "recentMessages": []
            });
            Ok(())
        })
        .unwrap();

        let headers = HashMap::from([("x-agent-token".to_string(), "tok-old".to_string())]);
        let query = HashMap::from([("key".to_string(), "private:1".to_string())]);

        // 1) Token rotates while preview_recall_block runs outside locks -> must fail closed 403.
        let ctx_rot = context.clone();
        AFTER_PREVIEW_RECALL_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                crate::conversation_state::update_raw(&ctx_rot, |doc| {
                    doc["conversations"]["private:1"]["agentToken"] = json!("tok-rotated");
                    Ok(())
                })
                .unwrap();
            }));
        });
        let (status, err) = handle("preview", &headers, &query, "", &cfg, &context).unwrap_err();
        assert_eq!(status, 403, "{err}");

        // 2) memory.enabled becomes false while preview runs -> must fail closed 403.
        let headers2 = HashMap::from([("x-agent-token".to_string(), "tok-rotated".to_string())]);
        let ctx_dis = context.clone();
        AFTER_PREVIEW_RECALL_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                let disabled_cfg = json!({
                    "consoleToken": "cfg-tok",
                    "memory": { "enabled": false },
                    "socialV2": { "conversations": { "private:1": {} } }
                });
                std::fs::write(
                    ctx_dis.config_file(),
                    serde_json::to_vec_pretty(&disabled_cfg).unwrap(),
                )
                .unwrap();
            }));
        });
        let (status2, err2) =
            handle("preview", &headers2, &query, "", &cfg, &context).unwrap_err();
        assert_eq!(status2, 403, "{err2}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
