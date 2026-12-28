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

fn action_config(
    context: &RuntimeContext,
    action: &str,
    mode: crate::config::Mode,
    deadline: std::time::Instant,
) -> Result<Value, (u16, String)> {
    let cfg = context
        .load_config_document_within(deadline)
        .map_err(|error| match error {
            crate::runtime::ConfigReadError::Invalid => "runtime config is invalid",
            crate::runtime::ConfigReadError::Unavailable(reason) => reason,
        })
        .and_then(|raw| context.normalized_in_mode(&raw, Some(mode)));
    cfg.map_err(|error| match (action, error) {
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

impl PreparedMemoryOp {
    pub(crate) fn is_lookup(&self) -> bool {
        matches!(self.0, MemoryOpKind::Search { .. } | MemoryOpKind::Index { .. } | MemoryOpKind::History { .. })
    }
}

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
    Index {
        key: String,
    },
}

pub(crate) struct AuthorizedToolAction {
    pub op: PreparedMemoryOp,
    pub cfg: Value,
    pub restore: Option<std::fs::File>,
    pub deadline: std::time::Instant,
}

struct ScopedLearning {
    key: String,
    allowed: Result<bool, String>,
}

/// A journal-bound interaction keeps the original learning decision.
#[derive(Clone, Copy)]
pub(crate) enum WriteLearning {
    Current,
    Original(Option<i64>),
}

impl WriteLearning {
    pub(crate) fn permits_revision(self, revision: Option<i64>) -> bool {
        revision.is_some()
            && match self {
                Self::Current => true,
                Self::Original(original) => original == revision,
            }
    }

    pub(crate) fn allowed_within(
        self,
        context: &RuntimeContext,
        cfg: &Value,
        key: &str,
        deadline: std::time::Instant,
    ) -> Result<bool, String> {
        match self {
            Self::Current => crate::settings::learning_allowed_now(context, cfg, key, deadline),
            Self::Original(None) => Ok(false),
            Self::Original(Some(_)) => crate::social_state::learning_revision_within(
                context, cfg, key, deadline,
            )
            .map(|revision| self.permits_revision(revision)),
        }
    }
}

struct ActionSnapshot {
    restore: Option<std::fs::File>,
    gate: crate::conversation_state::Gate,
    cfg: Value,
    mode: crate::config::Mode,
    learning: Option<ScopedLearning>,
}

/// Read checked policy with neither gate held. Restore exclusion precedes
/// social publication, and a writer between them forces a fresh snapshot.
fn admit_action(
    context: &RuntimeContext,
    deadline: std::time::Instant,
    learning_key: Option<&str>,
    write_learning: WriteLearning,
    read: impl Fn(crate::config::Mode) -> Result<Value, (u16, String)>,
) -> Result<ActionSnapshot, (u16, String)> {
    let unavailable = |reason: &str| (503, reason.to_string());
    loop {
        if std::time::Instant::now() >= deadline {
            return Err(unavailable("memory tool authorization timed out"));
        }
        if crate::restore::recovery_pending(context) {
            return Err(unavailable(crate::restore::RECOVERY_REASON));
        }
        let mode = authority::mode_stamp_now(context).map_err(|e| (503, e.to_string()))?;
        let mut learning = None;
        let (policy, cfg) = crate::conversation_state::PolicyRead::begin(context, deadline, || {
            let cfg = read(mode.mode)?;
            learning = learning_key.map(|key| {
                let allowed = write_learning.allowed_within(context, &cfg, key, deadline);
                #[cfg(test)]
                if let Some(publish) = AFTER_SCOPED_LEARNING_READ.take() {
                    publish();
                }
                ScopedLearning { key: key.to_owned(), allowed }
            });
            Ok(cfg)
        })?;
        let restore =
            crate::restore::writer_gate_shared_within(context, deadline).map_err(|e| (503, e))?;
        if crate::restore::recovery_pending(context) {
            return Err(unavailable(crate::restore::RECOVERY_REASON));
        }
        if std::time::Instant::now() >= deadline {
            return Err(unavailable("memory tool authorization timed out"));
        }
        if let Some(gate) = policy.try_finish(context)? {
            if authority::mode_stamp_now(context).map_err(|e| (503, e.to_string()))? == mode {
                return Ok(ActionSnapshot {
                    restore,
                    gate,
                    cfg,
                    mode: mode.mode,
                    learning,
                });
            }
        }
    }
}

/// Release the social gate after authorization. Carry the same restore lease
/// and owner configuration into the short-lived store used for execution.
pub(crate) fn prepare_tool_action(
    context: &RuntimeContext,
    action: &str,
    args: &Value,
    write_learning: WriteLearning,
    verify: impl FnOnce(&RuntimeContext, &Value, crate::config::Mode) -> Result<(), (u16, String)>,
) -> Result<AuthorizedToolAction, (u16, String)> {
    let context = &context.without_read_retries();
    let deadline = std::time::Instant::now() + crate::conversation_state::SOCIAL_STATE_GATE_WAIT;
    let unavailable = |reason: &str| (503, reason.to_string());
    let (body, headers) = normalize_tool_call(action, args);
    let parameters = action_parameters(&HashMap::new(), &body)?;
    let capability = ConsoleCapability::Conversation;
    let learning_key = scoped_learning_key(action, &parameters, &capability, &headers);
    let ActionSnapshot {
        restore,
        gate,
        cfg,
        mode,
        learning,
    } = admit_action(context, deadline, learning_key.as_deref(), write_learning, |mode| {
        let raw = context
            .load_config_document_now(deadline, None)
            .map_err(|error| match error {
                crate::runtime::ConfigReadError::Unavailable(reason) => unavailable(reason),
                crate::runtime::ConfigReadError::Invalid => unavailable("runtime config is invalid"),
            })?;
        context.normalized_in_mode(&raw, Some(mode)).map_err(unavailable)
    })?;
    verify(context, &cfg, mode)?;
    match parse_and_authorize(
        action,
        &headers,
        &parameters,
        &cfg,
        context,
        &capability,
        None,
        &mut None,
        Some(&gate),
        learning,
    )? {
        Ok(_) => Err((404, format!("未知动作: {action}"))),
        Err(op) => Ok(AuthorizedToolAction {
            op,
            cfg,
            restore,
            deadline,
        }),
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

/// Do not initialize the database from any lookup. Only an explicit text
/// search on a current, tagged database can contribute hit counters.
/// None means the path or writer could not be acquired before any effect.
pub(crate) fn execute_checked_lookup(
    context: &RuntimeContext,
    cfg: &Value,
    restore: Option<std::fs::File>,
    deadline: std::time::Instant,
    op: PreparedMemoryOp,
) -> Result<Option<Value>, (u16, String)> {
    let requested_hits = match &op.0 {
        MemoryOpKind::Search { .. } => true,
        MemoryOpKind::Index { .. } | MemoryOpKind::History { .. } => false,
        _ => return Err((500, "invalid memory lookup".into())),
    };
    use crate::memory::LookupStore;
    let (store, count_hits) = match crate::memory::open_lookup_under_gate(
        context,
        cfg,
        restore,
        deadline,
        requested_hits,
    )
    .map_err(|e| (500, format!("打开记忆库失败：{e}")))?
    {
        LookupStore::Ready(store, count_hits) => (store, count_hits),
        LookupStore::Retry => return Ok(None),
        LookupStore::Missing => {
            return match op.0 {
                MemoryOpKind::Index { .. } => Ok(Some(json!({"ok":true,"total":0,"terms":[]}))),
                MemoryOpKind::History { .. } => Err((404, "没有找到已更正的记忆".into())),
                _ => Ok(Some(json!({"ok":true,"count":0,"memories":[]}))),
            }
        }
    };

    // The response and all hit updates must succeed together. Disarm the
    // deadline before commit so it cannot discard an acknowledged success.
    let failure = |e: rusqlite::Error| {
        (
            500,
            format!("检索失败：{}", crate::memory::search_error_message(&e)),
        )
    };
    let behavior = if count_hits {
        rusqlite::TransactionBehavior::Immediate
    } else {
        rusqlite::TransactionBehavior::Deferred
    };
    let tx = match rusqlite::Transaction::new_unchecked(store.conn(), behavior) {
        Ok(tx) => tx,
        Err(e) if e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy) => {
            return Ok(None)
        }
        Err(e) => return Err(failure(e)),
    };
    let result = her_memory::run_sql_within(store.conn(), deadline, || match op.0 {
        MemoryOpKind::Search {
            key,
            query,
            kinds,
            limit,
        } => explicit_search(&store, &key, &query, &kinds, limit, count_hits),
        _ => execute_memory_op(&store, op),
    })
    .map_err(|e| (503, e.to_string()))??;
    tx.commit().map_err(failure)?;
    Ok(Some(result))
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

/// Only a freshly rendered, verified block may leave the scoped read.
enum PreviewValidity {
    Current(String),
    Invalidated(u16, &'static str),
    Unknown(&'static str),
}

// A hit's score and usage counters may differ between ranking and the scoped ID read.
// Compare the original source even when two excerpts look alike after masking or clipping.
fn same_preview_source(selected: &her_memory::Hit, current: &her_memory::Hit) -> bool {
    selected.id == current.id
        && selected.owner_id == current.owner_id
        && selected.owner_type == current.owner_type
        && selected.scope == current.scope
        && selected.kind == current.kind
        && selected.subject == current.subject
        && selected.content == current.content
        && selected.tags == current.tags
        && selected.source == current.source
        && selected.created_at == current.created_at
        && selected.expires_at == current.expires_at
        && selected.provenance_label() == current.provenance_label()
        && selected.message_id == current.message_id
        && selected.attributed_to == current.attributed_to
}

/// The caller owns the restore lease. All retryable reads have finished.
fn classify_preview_validity(
    context: &RuntimeContext,
    key: &str,
    view: &Value,
    preview: &crate::briefing::PreviewRecallResult,
    credentials: Option<&crate::harness::store::verbatim::Credentials>,
    deadline: std::time::Instant,
) -> PreviewValidity {
    use PreviewValidity::{Current, Invalidated, Unknown};

    if !preview.ok
        || matches!(
            preview.recall_path,
            her_memory::RecallPath::SparseTimeout | her_memory::RecallPath::SparseUnavailable
        )
        || std::time::Instant::now() >= deadline
    {
        return Unknown("记忆预览未能核验当前库状态，请重试");
    }
    let empty =
        preview.block.is_empty() && preview.recalled.is_empty() && preview.selected.is_empty();
    let exists = match crate::memory::db_exists_for_runtime(context) {
        Ok(exists) => exists,
        Err(_) => return Unknown("无法核验记忆库状态，请重试"),
    };
    let Some(expected) = preview
        .memory_incarnation
        .as_deref()
        .filter(|id| !id.is_empty())
    else {
        return if empty && (!exists || view.pointer("/memory/enabled") == Some(&Value::Bool(false)))
        {
            Current(String::new())
        } else {
            Unknown("缺少预览库版本标识，无法核验当前性")
        };
    };
    if !exists {
        return Invalidated(409, "记忆库已在预览期间移除，请重试");
    }
    let Some(credentials) = credentials else {
        return Unknown("无法核验记忆预览凭据，请重试");
    };
    let Ok(store) = crate::memory::open_preview_under_gate(context, view, deadline) else {
        return Unknown("无法只读核验记忆库，请重试");
    };
    // Incarnation, grant membership, sources and directory must describe one SQLite snapshot.
    let checked = crate::memory::run_sql_within(store.conn(), deadline, || {
        let tx = store.conn().unchecked_transaction()?;
        let reader = store.for_reader(key);
        let incarnation = store.incarnation()?;
        let now = crate::prompt::now_ms();
        let rows = reader.visible_hits_by_ids_within(&preview.recalled, now, Some(deadline))?;
        let hint = crate::memory::index_hint_within(&reader, &[], 8, now, Some(deadline))?;
        tx.rollback()?;
        Ok::<_, rusqlite::Error>((incarnation, rows, hint))
    });
    drop(store);
    let Ok(Ok((incarnation, rows, hint))) = checked else {
        return Unknown("核验预览来源或索引失败，请重试");
    };
    if incarnation != expected {
        return Invalidated(409, "记忆库已在预览期间更换，请重试");
    }
    if rows.len() != preview.selected.len()
        || !preview
            .selected
            .iter()
            .zip(&rows)
            .all(|(a, b)| same_preview_source(a, b))
    {
        return Invalidated(409, "预览中的记忆来源或可见范围已变更，请重试");
    }
    let rendered = preview
        .material_fit
        .render_masked(&rows, (hint.0, &hint.1), view, |text| {
            credentials.mask_for_view(text, view)
        });
    if rendered.recalled != preview.recalled || rendered.block != preview.block {
        return Invalidated(409, "预览中的记忆内容或索引已变更，请重试");
    }
    Current(rendered.block)
}

#[cfg(test)]
std::thread_local! {
    static BEFORE_PREVIEW_SELECTION: std::cell::Cell<Option<Box<dyn FnOnce() + Send>>> =
        const { std::cell::Cell::new(None) };
    static AFTER_PREVIEW_RECALL_HOOK: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        const { std::cell::RefCell::new(None) };
    pub(crate) static AFTER_LOOKUP_BUSY: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
    pub(crate) static AFTER_SCOPED_LEARNING_READ: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };

    static BEFORE_PREVIEW_READER: std::cell::Cell<Option<Box<dyn FnOnce(std::time::Instant)>>> =
        const { std::cell::Cell::new(None) };
    static AFTER_PREVIEW_READER: std::cell::Cell<Option<Box<dyn FnOnce(std::time::Instant)>>> =
        const { std::cell::Cell::new(None) };
    static BEFORE_PREVIEW_PUBLICATION: std::cell::Cell<Option<Box<dyn FnOnce(
        std::time::Instant, &Result<crate::briefing::PreviewRecallResult, (u16, String)>,
    )>>> =
        const { std::cell::Cell::new(None) };
}

fn action_parameters(query: &HashMap<String, String>, body: &str) -> Result<Value, (u16, String)> {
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
    Ok(Value::Object(merged))
}

fn action_key(parameters: &Value) -> &str {
    parameters["key"].as_str().unwrap_or("").trim()
}

fn scoped_learning_key(
    action: &str,
    parameters: &Value,
    capability: &ConsoleCapability,
    headers: &HashMap<String, String>,
) -> Option<String> {
    if action != "write" || (!matches!(capability, ConsoleCapability::Conversation)
        && !headers.contains_key("x-agent-call"))
    {
        return None;
    }
    crate::settings::canonical_conversation(action_key(parameters))
}

fn check_capability(
    action: &str,
    context: &RuntimeContext,
    cfg: &Value,
    capability: &ConsoleCapability,
) -> Result<bool, (u16, String)> {
    Ok(match capability {
        ConsoleCapability::Conversation => {
            action == "archive"
                && matches!(
                    context.console_authority,
                    Some(ConsoleAuthority::Browser { .. })
                )
        }
        ConsoleCapability::Configured(digest) => {
            let expected = cfg["consoleToken"].as_str().unwrap_or("").trim();
            if expected.is_empty() || !digests_equal(digest, &credential_digest(expected)) {
                return Err((401, "console credential was revoked".into()));
            }
            true
        }
        ConsoleCapability::Desktop(proof) => {
            proof.recheck(context, cfg)?;
            true
        }
    })
}

fn preview_view(
    context: &RuntimeContext,
    key: &str,
    deadline: std::time::Instant,
) -> Result<(authority::ModeStamp, Value), (u16, String)> {
    let unavailable = || (503, "无法核验记忆预览配置，请重试".to_string());
    if std::time::Instant::now() >= deadline || crate::restore::recovery_pending(context) {
        return Err(unavailable());
    }
    let raw = context
        .load_config_document_within(deadline)
        .map_err(|_| unavailable())?;
    let mode = authority::mode_stamp_now(context).map_err(|_| unavailable())?;
    if !mode.mode.is_companion() {
        return Err((403, "当前模式不支持记忆预览".into()));
    }
    let cfg = context
        .normalized_in_mode(&raw, Some(mode.mode))
        .map_err(|_| unavailable())?;
    if !authority::scope_admitted(&cfg, mode.mode, key) {
        return Err((403, "当前会话无权预览记忆".into()));
    }
    let view =
        crate::model_view::with_blacklist_checked(context, &cfg).map_err(|_| unavailable())?;
    Ok((mode, view))
}

// A filesystem open can outlast SQLite's deadline. Isolate only the
// optional selection. Publication remains on the request thread and still
// revalidates the live reader. Neither side waits while holding a store.
static PREVIEW_READS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

fn select_preview(
    context: &RuntimeContext,
    view: &Value,
    conv: &Value,
    key: &str,
    started: std::time::Instant,
) -> Result<crate::briefing::PreviewRecallResult, (u16, String)> {
    use std::time::{Duration, Instant};
    let deadline = started + crate::briefing::WAKE_RECALL_BUDGET - Duration::from_millis(25);
    let unavailable = || (503, "记忆预览暂时不可用，请重试".to_owned());
    if Instant::now() >= deadline {
        return Err(unavailable());
    }
    let permit = PREVIEW_READS.try_acquire().map_err(|_| unavailable())?;
    let (context, view, conv, key) = (context.clone(), view.clone(), conv.clone(), key.to_owned());
    let (send, receive) = std::sync::mpsc::sync_channel(1);
    #[cfg(test)]
    let before = BEFORE_PREVIEW_SELECTION.take();
    std::thread::Builder::new()
        .name("memory-preview".into())
        .spawn(move || {
            let _permit = permit;
            #[cfg(test)]
            if let Some(select) = before {
                select();
            }
            if Instant::now() >= deadline {
                return;
            }
            let selected = crate::briefing::preview_recall(&context, &view, &conv, &key, started);
            // The one-shot receiver may have gone away at its deadline.
            let _ = send.send(selected);
        })
        .map_err(|_| unavailable())?;
    receive_preview(receive, deadline).ok_or_else(unavailable)
}

fn receive_preview(
    receive: std::sync::mpsc::Receiver<crate::briefing::PreviewRecallResult>,
    deadline: std::time::Instant,
) -> Option<crate::briefing::PreviewRecallResult> {
    use std::time::Instant;
    let preview = receive.recv_timeout(deadline.saturating_duration_since(Instant::now())).ok()?;
    // A ready message wins even with a zero timeout. A delayed caller
    // may publish only a selection it received before the same cutoff.
    (Instant::now() < deadline).then_some(preview)
}

fn handle_preview(
    context: &RuntimeContext,
    headers: &HashMap<String, String>,
    query: &HashMap<String, String>,
    body: &str,
    capability: &ConsoleCapability,
) -> Result<Value, (u16, String)> {
    let started = std::time::Instant::now();
    let context = &context.without_read_retries();
    let return_deadline = started + crate::briefing::WAKE_RECALL_BUDGET;
    // Leave time on the original clock to close readers and publish a response or failure.
    let deadline = return_deadline - std::time::Duration::from_millis(10);
    let args = action_parameters(query, body)?;
    let key = args["key"].as_str().unwrap_or_default().trim();
    if key.is_empty() {
        return Err((400, "key 不能为空".into()));
    }
    let denied = || {
        (
            403,
            "会话令牌校验失败（须附上该对话的专属 token）".to_string(),
        )
    };
    let token = headers
        .get("x-agent-token")
        .filter(|s| !s.is_empty())
        .ok_or_else(denied)?;
    let expired = || (503, "记忆预览超时，请重试".to_string());
    let read_conversation = |view: &Value, social_deadline| {
        if std::time::Instant::now() >= deadline {
            return Err(expired());
        }
        check_capability("preview", context, view, capability)?;
        let (conv, restore) = crate::conversation_state::ConversationState::for_runtime(context)
            .read_preview(key, view, social_deadline)
            .map_err(|(status, message)| (if status == 500 { 503 } else { status }, message))?;
        let conv = conv
            .filter(|conv| conv.matches_token(token))
            .ok_or_else(denied)?;
        Ok((conv.to_value(), restore))
    };

    let (mode, view) = preview_view(context, key, deadline)?;
    let (conv, restore) = read_conversation(&view, deadline)?;
    let memory_enabled = view.pointer("/memory/enabled") != Some(&Value::Bool(false));
    let database_exists = || {
        crate::memory::db_exists_for_runtime(context)
            .map_err(|_| (503, "无法核验记忆库状态，请重试".to_string()))
    };
    let initially_absent = memory_enabled && !database_exists()?;
    drop(restore);
    let preview = select_preview(context, &view, &conv, key, started);
    #[cfg(test)]
    AFTER_PREVIEW_RECALL_HOOK.with(|slot| {
        if let Some(mut hook) = slot.borrow_mut().take() {
            let before = started.elapsed();
            hook();
            eprintln!(
                "preview mutation completed, path={:?}, selected={}, tagged={}, before={before:?}, after={:?}",
                preview.as_ref().ok().map(|v| &v.recall_path),
                preview.as_ref().map_or(0, |v| v.recalled.len()),
                preview.as_ref().is_ok_and(|v| v.memory_incarnation.is_some()),
                started.elapsed(),
            );
        }
    });

    #[cfg(test)]
    if let Some(before_publication) = BEFORE_PREVIEW_PUBLICATION.take() {
        before_publication(deadline, &preview);
    }
    let (current, restore) = read_conversation(&view, deadline)?;
    if current != conv {
        return Err((409, "预览中的会话内容已变更，请重试".into()));
    }
    drop(restore);

    let preview = preview?;
    // Resolve sidecar and reader contention before the final settings and plan
    // checks. Release the reader's restore lease before any settings wait.
    let credentials = if preview.memory_incarnation.is_some() && database_exists()? {
        #[cfg(test)]
        if let Some(before_open) = BEFORE_PREVIEW_READER.take() {
            before_open(deadline);
        }
        let ready = crate::memory::open_read_only_for_wake(context, &view, deadline)
            .map_err(|_| (503, "无法只读核验记忆库，请重试".to_string()))?;
        drop(ready);
        #[cfg(test)]
        if let Some(after_close) = AFTER_PREVIEW_READER.take() {
            after_close(deadline);
        }
        Some(
            crate::harness::store::verbatim::Credentials::load_within(context, deadline, None)
                .map_err(|_| (503, "无法核验记忆预览凭据，请重试".to_string()))?,
        )
    } else {
        None
    };
    let (current_mode, current_view) = preview_view(context, key, deadline)?;
    if current_mode != mode {
        return Err((403, "会话模式已变更，请重试".into()));
    }
    if current_view.pointer("/memory/enabled") == Some(&Value::Bool(false))
        && view.pointer("/memory/enabled") != Some(&Value::Bool(false))
    {
        return Err((403, "记忆模块已禁用".into()));
    }
    if current_view != view {
        return Err((409, "预览中的可见视图已变更，请重试".into()));
    }
    // A completed Wake can change the held IDs without changing the conversation.
    if !preview.recalled.is_empty() {
        let (record, mut plan, _) =
            crate::briefing::preview_plan_within(context, key, token, deadline)
                .map_err(|_| (503, "无法核验当前简报，请重试".to_string()))?;
        crate::briefing_delivery::filter_held_for_incarnation(
            &record,
            &mut plan.held,
            preview.memory_incarnation.as_deref(),
        );
        if plan.generation != preview.generation
            || preview.recalled.iter().any(|id| plan.held.contains(id))
        {
            return Err((409, "预览期间会话简报已更新，请重试".into()));
        }
    }
    // A settings read can outlast a source correction. Reopen and verify the
    // complete scoped snapshot only after all waits, under the final restore lease.
    let (current, _restore) = read_conversation(&current_view, std::time::Instant::now())?;
    if current != conv {
        return Err((409, "预览中的会话内容已变更，请重试".into()));
    }
    if initially_absent && preview.memory_incarnation.is_none() && database_exists()? {
        return Err((409, "记忆库已在预览期间更换，请重试".into()));
    }
    let validity = classify_preview_validity(
        context,
        key,
        &current_view,
        &preview,
        credentials.as_ref(),
        deadline,
    );
    let block = match validity {
        PreviewValidity::Current(block) => {
            crate::model_view::strip_from_model_text(&block, &current_view)
        }
        PreviewValidity::Invalidated(status, reason) => {
            #[cfg(test)]
            eprintln!(
                "preview invalidated, status={status}, reason={reason}, elapsed={:?}",
                started.elapsed()
            );
            return Err((status, reason.into()));
        }
        PreviewValidity::Unknown(reason) => {
            #[cfg(test)]
            eprintln!(
                "preview unknown, reason={reason}, elapsed={:?}",
                started.elapsed()
            );
            return Err((503, reason.into()));
        }
    };
    let result = json!({"ok": true, "chars": block.encode_utf16().count(), "block": block});
    if std::time::Instant::now() >= return_deadline {
        return Err(expired());
    }
    Ok(result)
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
    if action == "preview" {
        return handle_preview(context, headers, query, body, &capability);
    }
    let context = &context.without_read_retries();
    let deadline = std::time::Instant::now() + crate::conversation_state::SOCIAL_STATE_GATE_WAIT;
    let parameters = if browser_acl.is_some() {
        Value::Null
    } else {
        action_parameters(query, body)?
    };
    let learning_key = scoped_learning_key(action, &parameters, &capability, headers);
    let mut browser_acl = browser_acl;
    let mut retries = 3;
    loop {
        {
            let ActionSnapshot {
                restore,
                gate,
                cfg,
                learning,
                ..
            } = admit_action(
                context, deadline, learning_key.as_deref(), WriteLearning::Current,
                |mode| action_config(context, action, mode, deadline),
            )?;
            let op = match parse_and_authorize(
                action,
                headers,
                &parameters,
                &cfg,
                context,
                &capability,
                browser_acl.take(),
                config_diff,
                Some(&gate),
                learning,
            )? {
                Ok(value) => return Ok(value),
                Err(op) => op,
            };
            if !op.is_lookup() {
                let store = open_store_under_gate(context, &cfg, restore)?;
                return execute_memory_op(&store, op);
            }
            if let Some(result) = execute_checked_lookup(context, &cfg, restore, deadline, op)? {
                return Ok(result);
            }
        }
        // No statement took effect. Release both guards, and admit the
        // original request again with the same deadline and live credentials.
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() || retries == 0 {
            return Err((503, "memory lookup busy".into()));
        }
        retries -= 1;
        #[cfg(test)]
        if let Some(after_busy) = AFTER_LOOKUP_BUSY.take() {
            after_busy();
        }
        std::thread::sleep(remaining.min(std::time::Duration::from_millis(10)));
    }
}

#[allow(clippy::too_many_arguments)]
fn parse_and_authorize(
    action: &str,
    headers: &HashMap<String, String>,
    b: &Value,
    cfg: &Value,
    context: &RuntimeContext,
    capability: &ConsoleCapability,
    browser_acl: Option<BrowserAcl>,
    config_diff: &mut Option<crate::config_tx::ConfigDiff>,
    gate: Option<&crate::conversation_state::Gate>,
    learning: Option<ScopedLearning>,
) -> Result<Result<Value, PreparedMemoryOp>, (u16, String)> {
    if let Some(browser_acl) = browser_acl {
        let (action, fields) = match browser_acl {
            BrowserAcl::List => (None, Value::Null),
            BrowserAcl::Write(action, fields) => (Some(action), fields),
        };
        return Ok(Err(parse_acl_op(action, &fields)));
    }
    let console_ok = check_capability(action, context, cfg, capability)?;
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
        return Ok(Err(parse_acl_op(sub, b)));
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
            b,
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
    let key = action_key(b).to_string();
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
            // Recheck at the common write boundary. A model-supplied source
            // label or a valid session token cannot grant manual maintenance.
            if !console_ok || headers.contains_key("x-agent-call") {
                let canonical = crate::settings::canonical_conversation(&key);
                let allowed = match learning {
                    Some(grant) if canonical.as_deref() == Some(grant.key.as_str()) => {
                        grant.allowed.map_err(unavailable)?
                    }
                    _ => false,
                };
                if !allowed {
                    return Err((403, "此会话已停用长期记忆写入".into()));
                }
            }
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
            explicit_search(store, &key, &query, &kinds, limit, true)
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
        MemoryOpKind::Index { key } => {
            let (total, terms) = store.for_reader(&key).index(12).map_err(|e| (500, format!("生成索引失败：{e}")))?;
            Ok(json!({ "ok": true, "total": total, "terms": terms }))
        }
    }
}

fn explicit_search(
    store: &MemoryStore,
    key: &str,
    query: &str,
    kinds: &[String],
    limit: usize,
    count_hits: bool,
) -> Result<Value, (u16, String)> {
    let reader = store.for_reader(key);
    let hits = if count_hits {
        reader.search(query, kinds, limit)
    } else {
        reader.search_read_only(query, kinds, limit)
    }
    .map_err(|e| (500, format!("检索失败：{}", crate::memory::search_error_message(&e))))?;
    Ok(json!({ "ok": true, "count": hits.len(), "memories": hits }))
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
            "allow": { "private": [1] },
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
        let mut rotated = context.read_social_state().unwrap();
        rotated["conversations"]["private:1"]["agentToken"] = json!("tok-rotated");
        stage_preview_file(
            &context,
            crate::runtime::RuntimeArea::Data,
            crate::conversation_state::FILE,
            rotated.to_string().as_bytes(),
        );
        let (status, err) = handle("preview", &headers, &query, "", &cfg, &context).unwrap_err();
        assert_eq!(status, 403, "{err}");

        // 2) memory.enabled becomes false while preview runs -> must fail closed 403.
        let headers2 = HashMap::from([("x-agent-token".to_string(), "tok-rotated".to_string())]);
        let mut disabled = cfg.clone();
        disabled["memory"]["enabled"] = json!(false);
        stage_preview_file(
            &context,
            crate::runtime::RuntimeArea::Config,
            "config.json",
            disabled.to_string().as_bytes(),
        );
        let (status2, err2) = handle("preview", &headers2, &query, "", &cfg, &context).unwrap_err();
        assert_eq!(status2, 403, "{err2}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    const PREVIEW_KEY: &str = "group:777";

    fn preview_fixture() -> (crate::runtime::tests::FixtureRoot, RuntimeContext) {
        let fixture = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(format!("her-preview-{}", crate::turn_ledger::mint_id(""))),
            &json!({
                "consoleToken": "preview-config",
                "memory": { "enabled": true },
                "allow": { "groups": [777] },
                "socialV2": { "conversations": { "group:777": {} } }
            }),
            &json!({"model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}),
        );
        let context = RuntimeContext::from_root(&fixture.0).unwrap();
        crate::conversation_state::update_raw(&context, |doc| {
            doc["conversations"][PREVIEW_KEY] = json!({
                "agentToken": "preview-token",
                "unread": [{ "seq": 1, "sender": "林", "userId": "12", "text": "抹茶拿铁配方", "isSelf": false }]
            });
            Ok(())
        })
        .unwrap();
        (fixture, context)
    }

    fn request_preview(context: &RuntimeContext) -> Result<Value, (u16, String)> {
        handle(
            "preview",
            &HashMap::from([("x-agent-token".to_string(), "preview-token".to_string())]),
            &HashMap::from([("key".to_string(), PREVIEW_KEY.to_string())]),
            "",
            &Value::Null,
            context,
        )
    }

    fn preview_fact(store: &MemoryStore, key: &str, subject: &str, content: &str) -> i64 {
        store
            .for_reader(key)
            .write(&NewMemory {
                owner_type: "session",
                scope: Some("group"),
                kind: "fact",
                subject: Some(subject),
                content,
                tags: None,
                source: "fixture",
                importance: 0.9,
            })
            .unwrap()
            .id
    }

    fn seeded_preview() -> (crate::runtime::tests::FixtureRoot, RuntimeContext) {
        let (fixture, context) = preview_fixture();
        let store = crate::memory::open_store(&context, &context.load_config().unwrap()).unwrap();
        preview_fact(&store, PREVIEW_KEY, "茶", "抹茶拿铁配方使用燕麦奶");
        (fixture, context)
    }

    // Initialize SQLite before starting the request. Retain the writer until the response
    // so the timed hook includes the real write but neither schema setup nor last close.
    fn preview_writer(context: &RuntimeContext) -> std::rc::Rc<MemoryStore> {
        let writer = crate::memory::open_ready_for_runtime(context)
            .unwrap_or_else(|_| panic!("preview SQL writer unavailable"));
        writer
            .busy_timeout(std::time::Duration::ZERO)
            .unwrap_or_else(|_| panic!("preview SQL writer configuration failed"));
        std::rc::Rc::new(MemoryStore::from_prepared_connection(writer, None))
    }

    fn stage_preview_sql(
        context: &RuntimeContext,
        change: impl Fn(&MemoryStore) + 'static,
    ) -> std::rc::Rc<MemoryStore> {
        let started = std::time::Instant::now();
        let writer = preview_writer(context);
        let commit = std::rc::Rc::clone(&writer);
        eprintln!("preview SQL setup={:?}", started.elapsed());
        after_preview(context, move |_| {
            let started = std::time::Instant::now();
            change(&commit);
            assert!(commit.conn().is_autocommit());
            eprintln!("preview SQL write and commit={:?}", started.elapsed());
        });
        writer
    }

    fn stage_preview_file(
        context: &RuntimeContext,
        area: crate::runtime::RuntimeArea,
        name: &'static str,
        mut bytes: &[u8],
    ) {
        let (target, staged) = context.stage_atomic_from(area, name, &mut bytes).unwrap();
        let mut staged = Some(staged);
        after_preview(context, move |ctx| {
            let _social = crate::conversation_state::try_acquire(ctx).unwrap();
            let _authority = ctx
                .open_locked_file(crate::runtime::RuntimeArea::Data, "locks/authority.lock")
                .unwrap();
            staged
                .take()
                .unwrap()
                .commit(&mut || ctx.revalidate_atomic_target(area, name, &target))
                .unwrap();
        });
    }

    fn after_preview(context: &RuntimeContext, mut change: impl FnMut(&RuntimeContext) + 'static) {
        let context = context.clone();
        AFTER_PREVIEW_RECALL_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || change(&context)));
        });
    }

    #[test]
    fn preview_rejects_a_queued_reply_when_the_caller_resumes_at_the_cutoff() {
        use std::time::Instant;
        let queued = || {
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            tx.send(crate::briefing::PreviewRecallResult {
                block: String::new(),
                generation: 0,
                recalled: Vec::new(),
                selected: Vec::new(),
                material_fit: Default::default(),
                memory_incarnation: None,
                recall_path: her_memory::RecallPath::VerifiedEmpty,
                ok: true,
            }).unwrap();
            rx
        };
        let ready = queued();
        assert!(receive_preview(ready, Instant::now() + crate::briefing::WAKE_RECALL_BUDGET).is_some());
        let late = queued();
        assert!(receive_preview(late, Instant::now()).is_none());
    }

    #[test]
    fn preview_caller_does_not_join_a_stalled_optional_reader_or_reuse_its_result() {
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        let (_fixture, context) = seeded_preview();
        let reserve = PREVIEW_READS.try_acquire().unwrap();
        let (send, hold) = mpsc::channel();
        let (retired, finished) = mpsc::channel();
        BEFORE_PREVIEW_SELECTION.set(Some(Box::new(move || {
            let released = hold.recv_timeout(Duration::from_secs(2)).is_ok();
            retired.send(released).unwrap();
        })));
        let start = Instant::now();
        let result = request_preview(&context);
        let elapsed = start.elapsed();
        let saturated = PREVIEW_READS.available_permits() == 0;
        let second = request_preview(&context);
        let _ = send.send(());
        let released = finished.recv_timeout(Duration::from_secs(2)).unwrap();
        drop(reserve);
        assert!(saturated && matches!(second, Err((503, _))),
            "an unfinished worker released its permit or created a backlog");
        eprintln!("preview expired at {elapsed:?}, saturated={saturated}");
        assert!(matches!(result, Err((503, _))));
        assert!(released && elapsed <= crate::briefing::WAKE_RECALL_BUDGET,
            "preview waited for the stalled reader for {elapsed:?}");
        let fresh = request_preview(&context).unwrap();
        assert!(fresh["block"].as_str().unwrap().contains("燕麦奶"));
    }

    #[test]
    fn preview_retries_one_observed_wal_close_on_its_original_deadline() {
        preview_with_transient_reader_contention(true);
    }

    #[test]
    fn preview_retries_one_observed_sqlite_busy_on_its_original_deadline() {
        preview_with_transient_reader_contention(false);
    }

    fn preview_with_transient_reader_contention(wal_close: bool) {
        use crate::memory::{AFTER_WAKE_OPEN, AFTER_WAL_STAT};
        use crate::runtime::RuntimeArea;
        use std::{
            cell::RefCell,
            rc::Rc,
            time::{Duration, Instant},
        };

        let (_fixture, context) = seeded_preview();
        let expected = request_preview(&context).unwrap();
        assert!(expected["block"]
            .as_str()
            .is_some_and(|block| !block.is_empty()));
        let attempts = Rc::new(RefCell::new(Vec::new()));
        let observations = Rc::clone(&attempts);
        let setup = Instant::now();
        let writer = crate::memory::open_ready_for_runtime(&context).unwrap();
        writer.busy_timeout(Duration::ZERO).unwrap();
        if wal_close {
            writer
                .pragma_update(None, "user_version", her_memory::SCHEMA_VERSION)
                .unwrap();
        } else {
            let mode: String = writer
                .query_row("PRAGMA journal_mode=DELETE", [], |r| r.get(0))
                .unwrap();
            assert_eq!(mode, "delete");
        }
        assert!(writer.is_autocommit());
        let mut prepared = Some(writer);
        let held = (!wal_close).then(|| Rc::new(prepared.take().unwrap()));
        let rollback = held.clone();
        eprintln!(
            "transient writer setup wal_close={wal_close} elapsed={:?}",
            setup.elapsed()
        );
        after_preview(&context, move |ctx| {
            let mut blocker = if wal_close {
                let writer = prepared.take().unwrap();
                let wal = ctx.data_dir().join("memory.db-wal");
                let shm = ctx.data_dir().join("memory.db-shm");
                assert!(writer.is_autocommit() && wal.is_file() && shm.is_file());
                AFTER_WAL_STAT.set(Some(Box::new(move |present| {
                    assert!(present && writer.is_autocommit());
                    let close = Instant::now();
                    writer.close().unwrap();
                    eprintln!("last WAL close={:?}", close.elapsed());
                    assert!(
                        !wal.try_exists().unwrap() && !shm.try_exists().unwrap(),
                        "SQLite did not retire both sidecars on last close"
                    );
                })));
                None
            } else {
                let writer = Rc::clone(rollback.as_ref().unwrap());
                writer.execute_batch("BEGIN EXCLUSIVE;").unwrap();
                assert!(!writer.is_autocommit());
                Some(writer)
            };

            let observed = Rc::clone(&observations);
            let probe = ctx.clone();
            AFTER_WAKE_OPEN.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move |deadline, error| {
                    let mut records = observed.borrow_mut();
                    if records.is_empty() {
                        assert_eq!(
                            error,
                            Some(if wal_close {
                                "cannot open selected memory database"
                            } else {
                                "database is locked"
                            }),
                            "the actual first open must encounter the intended conflict"
                        );
                        assert!(
                            Instant::now() < deadline,
                            "the original budget was exhausted"
                        );
                        // Both locks must be obtainable before releasing the real contention.
                        drop(
                            probe
                                .open_locked_file(RuntimeArea::Data, "locks/restore-writers.lock")
                                .expect("failed open retained the shared restore lease"),
                        );
                        drop(
                            crate::conversation_state::try_acquire(&probe)
                                .expect("failed open retained social authority"),
                        );
                        if let Some(writer) = blocker.take() {
                            let release = Instant::now();
                            writer.execute_batch("ROLLBACK").unwrap();
                            assert!(writer.is_autocommit());
                            eprintln!("temporary rollback release={:?}", release.elapsed());
                        }
                    }
                    records.push((deadline, error.is_none()));
                }));
            });
        });
        let started = Instant::now();
        let actual = request_preview(&context);
        let elapsed = started.elapsed();
        AFTER_WAKE_OPEN.with(|slot| drop(slot.borrow_mut().take()));
        drop(AFTER_WAL_STAT.take());
        drop(held);
        let records = attempts.borrow();
        assert_eq!(records.first().map(|(_, ok)| *ok), Some(false));
        assert!(records
            .iter()
            .all(|(deadline, _)| *deadline == records[0].0));
        let status = actual.as_ref().map_or_else(|(status, _)| *status, |_| 200);
        eprintln!("transient preview wal_close={wal_close} attempts={} status={status} elapsed={elapsed:?}", records.len());
        assert_eq!(
            request_preview(&context).unwrap(),
            expected,
            "fixture failed to recover"
        );
        assert!(
            actual.as_ref().is_ok_and(|value| value == &expected),
            "preview discarded a recoverable read while the original deadline was live"
        );
        assert_eq!(records.last().map(|(_, ok)| *ok), Some(true));
        assert!(elapsed <= Duration::from_millis(250));
    }

    #[cfg(windows)]
    #[test]
    fn preview_generated_credential_contention_obeys_the_original_deadline() {
        use crate::runtime::RuntimeArea;
        use std::os::windows::fs::OpenOptionsExt;
        use std::{
            cell::RefCell,
            rc::Rc,
            time::{Duration, Instant},
        };

        let (_fixture, mut context) = seeded_preview();
        let mut cfg = context.load_config_document().unwrap();
        cfg["consoleToken"] = json!("");
        context
            .write_atomic(
                RuntimeArea::Config,
                "config.json",
                cfg.to_string().as_bytes(),
            )
            .unwrap();
        context
            .write_atomic(RuntimeArea::Data, "console-token", b"generated-preview")
            .unwrap();
        context.console_authority = Some(ConsoleAuthority::Machine {
            token_digest: credential_digest("generated-preview"),
        });
        assert!(request_preview(&context).is_ok());
        let lock = Rc::new(RefCell::new(None));
        let hold = Rc::clone(&lock);
        after_preview(&context, move |ctx| {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(ctx.data_dir().join("console-token"))
                .unwrap();
            *hold.borrow_mut() = Some(file);
        });
        let started = Instant::now();
        let result = request_preview(&context);
        let elapsed = started.elapsed();
        drop(lock.borrow_mut().take().expect("credential file was held"));
        assert!(
            matches!(result, Err((401, _))),
            "a blocked proof must still deny the request"
        );
        assert!(
            elapsed <= Duration::from_millis(250),
            "preview waited beyond its original deadline for a generated credential: {elapsed:?}"
        );
        assert!(request_preview(&context).is_ok());
    }

    fn during_preview_open(context: &RuntimeContext, change: impl FnOnce() + 'static) {
        let mut change = Some(change);
        after_preview(context, move |_| {
            let mut change = change.take();
            crate::memory::AFTER_WAKE_OPEN.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move |_, _| {
                    if let Some(change) = change.take() {
                        change();
                    }
                }));
            });
        });
    }

    #[test]
    fn preview_rechecks_mode_after_memory_open() {
        let (_fixture, context) = seeded_preview();
        let ctx = context.clone();
        during_preview_open(&context, move || {
            ctx.write_atomic(
                crate::runtime::RuntimeArea::Data,
                "mode.json",
                br#"{"mode":"closed-agent"}"#,
            )
            .unwrap();
        });
        let result = request_preview(&context);
        crate::memory::AFTER_WAKE_OPEN.with(|slot| drop(slot.borrow_mut().take()));
        assert!(
            matches!(result, Err((403, _))),
            "Admin cannot inherit a companion preview"
        );
    }

    #[test]
    fn preview_rechecks_blacklist_after_memory_open() {
        let (_fixture, context) = seeded_preview();
        let ctx = context.clone();
        during_preview_open(&context, move || {
            ctx.write_atomic(
                crate::runtime::RuntimeArea::Config,
                "model-text-blacklist.json",
                json!({"strip": ["燕麦奶"]}).to_string().as_bytes(),
            )
            .unwrap();
        });
        let result = request_preview(&context);
        crate::memory::AFTER_WAKE_OPEN.with(|slot| drop(slot.borrow_mut().take()));
        assert!(
            matches!(result, Err((409, _))),
            "late blacklist did not withdraw preview"
        );
        assert!(!request_preview(&context).unwrap()["block"]
            .as_str()
            .unwrap()
            .contains("燕麦奶"));
    }

    struct PreviewHooks;

    impl Drop for PreviewHooks {
        fn drop(&mut self) {
            drop(BEFORE_PREVIEW_PUBLICATION.take());
            drop(BEFORE_PREVIEW_READER.take());
            drop(AFTER_PREVIEW_READER.take());
            crate::settings::OVERLAY_SNAPSHOT_SQL_HOOK.with(|slot| drop(slot.borrow_mut().take()));
            AFTER_PREVIEW_RECALL_HOOK.with(|slot| drop(slot.borrow_mut().take()));
            crate::memory::AFTER_WAKE_OPEN.with(|slot| drop(slot.borrow_mut().take()));
        }
    }

    #[derive(Clone, Copy)]
    enum PreviewPhase {
        Initial,
        AfterSelection,
        ReaderOpen,
        FollowUp,
    }

    impl PreviewPhase {
        fn code(self) -> &'static str {
            match self {
                Self::Initial => "initial",
                Self::AfterSelection => "after-selection",
                Self::ReaderOpen => "reader-open",
                Self::FollowUp => "follow-up",
            }
        }
    }

    type PreviewResponse = Result<Value, (u16, String)>;

    fn preview_outcome(result: &PreviewResponse) -> &'static str {
        match result {
            Ok(_) => "success",
            Err((503, text)) if text == "记忆预览超时，请重试" => "timeout",
            Err((503, text)) if text == "无法核验记忆预览凭据，请重试" => {
                "credentials"
            }
            Err((503, text)) if text == "无法核验记忆预览配置，请重试" => {
                "verification"
            }
            Err((409, text)) if text == "预览中的记忆来源或可见范围已变更，请重试" => {
                "source"
            }
            Err((409, text)) if text == "预览期间会话简报已更新，请重试" => {
                "briefing"
            }
            Err((409, text)) if text == "预览中的记忆内容或索引已变更，请重试" => {
                "index"
            }
            Err(_) => "refusal",
        }
    }

    fn preview_report(result: &PreviewResponse) -> String {
        let (status, block) = match result {
            Err((status, _)) => (*status, "none"),
            Ok(body) => (
                200,
                match body["block"].as_str() {
                    Some("") => "empty",
                    Some(_) => "present",
                    None => "invalid",
                },
            ),
        };
        format!(
            "status={status} outcome={} block={block}",
            preview_outcome(result)
        )
    }

    fn preview_check(
        result: &Result<Value, (u16, String)>,
        phase: PreviewPhase,
        expected: u16,
        valid: impl FnOnce(&str) -> bool,
    ) -> Result<(), String> {
        let matches = match result {
            Err((status, _)) => expected != 200 && *status == expected,
            Ok(body) => expected == 200 && body["block"].as_str().is_some_and(valid),
        };
        matches
            .then_some(())
            .ok_or_else(|| format!("preview phase={} {}", phase.code(), preview_report(result)))
    }

    #[test]
    fn preview_diagnostics_classify_response_without_exposing_material() {
        let (_fixture, context) = seeded_preview();
        let held = PREVIEW_READS.try_acquire_many(2).unwrap();
        let busy = request_preview(&context);
        drop(held);
        let visible = request_preview(&context);
        let _hooks = PreviewHooks;
        after_preview(&context, |ctx| {
            ctx.write_atomic(
                crate::runtime::RuntimeArea::Config,
                "model-text-blacklist.json",
                json!({"strip": ["燕麦奶"]}).to_string().as_bytes(),
            )
            .unwrap();
        });
        let changed = request_preview(&context);
        for (result, phase, expected, message) in [
            (
                Ok(json!({"block":""})),
                PreviewPhase::Initial,
                409,
                "preview phase=initial status=200 outcome=success block=empty",
            ),
            (
                Err((503, "记忆预览超时，请重试".into())),
                PreviewPhase::Initial,
                409,
                "preview phase=initial status=503 outcome=timeout block=none",
            ),
            (
                Err((409, "预览中的记忆来源或可见范围已变更，请重试".into())),
                PreviewPhase::Initial,
                200,
                "preview phase=initial status=409 outcome=source block=none",
            ),
            (
                Err((503, "无法核验记忆预览配置，请重试".into())),
                PreviewPhase::Initial,
                409,
                "preview phase=initial status=503 outcome=verification block=none",
            ),
            (
                Err((409, "预览期间会话简报已更新，请重试".into())),
                PreviewPhase::Initial,
                200,
                "preview phase=initial status=409 outcome=briefing block=none",
            ),
            (
                Err((409, "预览中的记忆内容或索引已变更，请重试".into())),
                PreviewPhase::Initial,
                200,
                "preview phase=initial status=409 outcome=index block=none",
            ),
            (
                busy,
                PreviewPhase::ReaderOpen,
                409,
                "preview phase=reader-open status=503 outcome=refusal block=none",
            ),
            (
                visible,
                PreviewPhase::FollowUp,
                200,
                "preview phase=follow-up status=200 outcome=success block=present",
            ),
            (
                changed,
                PreviewPhase::AfterSelection,
                200,
                "preview phase=after-selection status=409 outcome=refusal block=none",
            ),
            (
                Err((200, "private reason".into())),
                PreviewPhase::Initial,
                200,
                "preview phase=initial status=200 outcome=refusal block=none",
            ),
            (
                Ok(json!({"block": ["private"]})),
                PreviewPhase::FollowUp,
                200,
                "preview phase=follow-up status=200 outcome=success block=invalid",
            ),
        ] {
            let check = preview_check(&result, phase, expected, str::is_empty);
            assert!(
                check.as_ref().map_err(String::as_str) == Err(message),
                "missing safe preview diagnostic expected=[{message}] actual=[{}]",
                preview_report(&result)
            );
        }
    }

    #[test]
    fn preview_rejects_an_item_confirmed_by_an_intervening_wake() {
        for during_open in [false, true] {
            verify_intervening_wake(during_open);
        }
    }

    fn prepared_intervening_wake(
        context: &RuntimeContext,
    ) -> (crate::prompt::TestWake, rusqlite::Connection) {
        let wake = crate::prompt::prepare_test_wake(
            context,
            &context
                .load_config()
                .unwrap_or_else(|_| panic!("preview configuration unavailable")),
            PREVIEW_KEY,
            "preview-session",
            "preview-token",
            "atMention",
            "intervening-wake",
            "",
        )
        .unwrap_or_else(|_| panic!("preview Wake setup failed"));
        assert!(wake.recalled.len() == 1, "preview Wake setup check=ids");
        preview_check(
            &request_preview(context),
            PreviewPhase::Initial,
            200,
            |block| block.contains("燕麦奶"),
        )
        .unwrap_or_else(|safe| panic!("{safe}"));
        let setup = std::time::Instant::now();
        let db = crate::harness::store::open_write_connection(context)
            .unwrap_or_else(|_| panic!("preview writer unavailable"));
        db.busy_timeout(std::time::Duration::ZERO)
            .unwrap_or_else(|_| panic!("preview writer configuration failed"));
        eprintln!("preview briefing setup={:?}", setup.elapsed());
        (wake, db)
    }

    #[test]
    fn preview_selection_failures_identify_the_unsignalled_arm() {
        let (_fixture, context) = seeded_preview();
        let (mut wake, _db) = prepared_intervening_wake(&context);
        let hooks = PreviewHooks;
        let selection = std::rc::Rc::new(std::cell::RefCell::new(None));
        let captured = selection.clone();
        BEFORE_PREVIEW_PUBLICATION.set(Some(Box::new(move |_, result| {
            captured.replace(Some(result.clone()));
        })));
        assert!(
            request_preview(&context).is_ok(),
            "selection fixture failed"
        );
        drop(hooks);
        let Some(Ok(prepared)) = selection.take() else {
            panic!("no prepared selection")
        };
        for failure in [
            "unavailable",
            "outcome",
            "ids",
            "row-count",
            "row-id",
            "missing-store",
            "empty-store",
            "store",
            "render",
            "marker",
        ] {
            let mut candidate = prepared.clone();
            match failure {
                "outcome" => candidate.ok = false,
                "ids" => candidate.recalled.clear(),
                "row-count" => candidate.selected.clear(),
                "row-id" => candidate.selected.first_mut().expect("missing test row").id += 1,
                "missing-store" => candidate.memory_incarnation = None,
                "empty-store" => candidate.memory_incarnation = Some(String::new()),
                "store" => candidate.memory_incarnation = Some("private".into()),
                "render" => candidate.block.push('!'),
                "marker" => {
                    candidate.block = "private".into();
                    wake.recall_block.clone_from(&candidate.block);
                }
                _ => {}
            }
            let result = if failure == "unavailable" {
                Err((503, "private".into()))
            } else {
                Ok(candidate)
            };
            let error = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                require_selected_wake(&wake, &result, "reader-open");
            }))
            .err()
            .expect("accepted invalid selection");
            let expected = format!("preview arm=reader-open phase=selection confirmed=false block=no_response_yet check={failure}");
            assert!(
                error.downcast_ref::<String>() == Some(&expected),
                "unsafe selection diagnostic check={failure}"
            );
        }
    }

    fn require_selected_wake<'a>(
        wake: &crate::prompt::TestWake,
        result: &'a Result<crate::briefing::PreviewRecallResult, (u16, String)>,
        arm: &'static str,
    ) -> &'a crate::briefing::PreviewRecallResult {
        let fail = |check: &str| -> ! {
            panic!("preview arm={arm} phase=selection confirmed=false block=no_response_yet check={check}")
        };
        let Ok(selected) = result else {
            fail("unavailable")
        };
        if !selected.ok {
            fail("outcome")
        }
        if selected.recalled != wake.recalled {
            fail("ids")
        }
        let [row] = selected.selected.as_slice() else {
            fail("row-count")
        };
        if wake.recalled != [row.id] {
            fail("row-id")
        }
        match selected.memory_incarnation.as_deref() {
            None => fail("missing-store"),
            Some("") => fail("empty-store"),
            tag if tag != wake.memory_incarnation.as_deref() => fail("store"),
            _ => {}
        }
        if selected.block != wake.recall_block {
            fail("render")
        }
        if !selected.block.contains("燕麦奶") {
            fail("marker")
        }
        selected
    }

    fn check_wake_publication(
        context: &RuntimeContext,
        arm: &str,
        phase: &str,
        confirmed: bool,
        result: &PreviewResponse,
        expected: &str,
    ) {
        let follow_up = request_preview(context);
        assert!(
            confirmed
                && preview_outcome(result) == expected
                && preview_check(&follow_up, PreviewPhase::FollowUp, 200, str::is_empty).is_ok(),
            "preview arm={arm} phase={phase} confirmed={confirmed} {} follow-up {}",
            preview_report(result),
            preview_report(&follow_up),
        );
    }

    #[test]
    fn preview_publication_expires_after_confirming_the_selected_wake() {
        use std::time::Instant;

        let (_fixture, context) = seeded_preview();
        let (wake, mut db) = prepared_intervening_wake(&context);
        let ctx = context.clone();
        let ran = std::rc::Rc::new(std::cell::Cell::new(false));
        let witness = ran.clone();
        let hooks = PreviewHooks;
        BEFORE_PREVIEW_PUBLICATION.set(Some(Box::new(move |deadline, result| {
            let selected = require_selected_wake(&wake, result, "expiry");

            crate::prompt::deliver_test_wake_on(&mut db, &wake, 1);
            assert!(Instant::now() < deadline,
                "preview arm=expiry phase=delivered confirmed=false block=no_response_yet check=deadline");
            drop(db);
            let (record, mut plan, _) = crate::briefing::preview_plan_within(
                &ctx, PREVIEW_KEY, "preview-token", deadline,
            ).unwrap_or_else(|_| panic!("preview arm=expiry phase=delivered confirmed=false block=no_response_yet check=plan"));
            crate::briefing_delivery::filter_held_for_incarnation(
                &record, &mut plan.held, selected.memory_incarnation.as_deref(),
            );
            assert!(plan.held == selected.recalled && plan.generation == selected.generation,
                "preview arm=expiry phase=delivered confirmed=false block=no_response_yet check=held");
            assert!(Instant::now() < deadline, "preview arm=expiry phase=verified confirmed=false block=no_response_yet check=deadline");
            // The writer is closed, the plan read has returned, and no lease is held.
            while Instant::now() < deadline {
                std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
            }
            witness.set(true);
        })));
        let result = request_preview(&context);
        drop(hooks);
        check_wake_publication(
            &context,
            "expiry",
            if ran.get() { "expired" } else { "request" },
            ran.get(),
            &result,
            "timeout",
        );
    }

    fn verify_intervening_wake(during_open: bool) {
        use std::{
            sync::{mpsc, Arc},
            time::Instant,
        };

        let (_fixture, context) = seeded_preview();
        let (wake, mut db) = prepared_intervening_wake(&context);
        let wake = Arc::new(wake);
        let arm = if during_open {
            "reader-open"
        } else {
            "after-selection"
        };
        let phase = std::rc::Rc::new(std::cell::Cell::new("request"));
        let reached = phase.clone();
        let completed = std::rc::Rc::new(std::cell::Cell::new(false));
        let confirmed = completed.clone();
        let result = std::thread::scope(|scope| {
            // Drop any unconsumed signal before joining the worker, including on unwind.
            let hooks = PreviewHooks;
            let (ready, waiting) = mpsc::sync_channel(0);
            let (signal, start) = mpsc::sync_channel(1);
            let (sent, committed) = mpsc::channel();
            let writer = &mut db;
            let delivery = wake.clone();
            scope.spawn(move || {
                ready.send(()).unwrap();
                if start.recv().is_ok() {
                    crate::prompt::deliver_test_wake_on(writer, &delivery, 1);
                    // The caller may have failed before reaching its observation point.
                    let _ = sent.send(Instant::now());
                }
            });
            waiting.recv().unwrap();
            BEFORE_PREVIEW_PUBLICATION.set(Some(Box::new(move |_, selection| {
                require_selected_wake(&wake, selection, arm);
                reached.set("selected");
                if !during_open {
                    assert!(signal.try_send(()).is_ok(),
                        "preview arm={arm} phase=selected confirmed=false block=no_response_yet check=signal");
                    reached.set("signalled");
                    return;
                }
                let mut trigger = Some(signal);
                crate::memory::AFTER_WAKE_OPEN.with(|slot| {
                    *slot.borrow_mut() = Some(Box::new(move |_, error| {
                        if error.is_some() {
                            return;
                        }
                        if let Some(tx) = trigger.take() {
                            assert!(tx.try_send(()).is_ok(),
                                "preview arm={arm} phase=reader-open confirmed=false block=no_response_yet check=signal");
                            reached.set("signalled");
                        }
                    }));
                });
            })));
            // The successful open hook owns a reader and restore lease. Neither
            // acknowledgement point holds either, or a social or credential gate.
            let barrier = if during_open {
                &AFTER_PREVIEW_READER
            } else {
                &BEFORE_PREVIEW_READER
            };
            barrier.set(Some(Box::new(move |deadline| {
                confirmed.set(
                    committed
                        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                        .is_ok_and(|at| at < deadline),
                );
            })));
            let result = request_preview(&context);
            drop(hooks);
            result
        });
        drop(db);
        check_wake_publication(
            &context,
            arm,
            if completed.get() {
                "acknowledged"
            } else {
                phase.get()
            },
            completed.get(),
            &result,
            "briefing",
        );
    }

    #[test]
    fn preview_publication_preserves_a_stable_multiline_fact() {
        let (_fixture, context) = preview_fixture();
        let store = crate::memory::open_store(&context, &context.load_config().unwrap()).unwrap();
        let content = "抹茶拿铁配方\n先过筛再加奶";
        preview_fact(&store, PREVIEW_KEY, "茶", content);
        drop(store);
        let result = request_preview(&context).expect("a multiline item is one memory");
        let block = result["block"].as_str().unwrap();
        assert!(block.contains(content));
        assert_eq!(result["chars"], block.encode_utf16().count());
    }

    // Install a mutation only once the request has actually selected the fixture.
    fn preview_with_change(
        context: &RuntimeContext,
        arm: &'static str,
        change: impl FnOnce(&crate::briefing::PreviewRecallResult) + 'static,
    ) -> PreviewResponse {
        let hooks = PreviewHooks;
        BEFORE_PREVIEW_PUBLICATION.set(Some(Box::new(move |_, result| {
            let Ok(selection) = result else {
                panic!("preview arm={arm} phase=selection block=no_response_yet check=unavailable")
            };
            assert!(
                selection.ok
                    && !selection.recalled.is_empty()
                    && selection.block.contains("燕麦奶"),
                "preview arm={arm} phase=selection block=no_response_yet check=fixture"
            );
            change(selection);
        })));
        let result = request_preview(context);
        let entered = BEFORE_PREVIEW_PUBLICATION.take().is_none();
        drop(hooks);
        assert!(
            entered,
            "preview arm={arm} phase=request {}",
            preview_report(&result)
        );
        result
    }

    #[test]
    fn preview_publication_rejects_two_rows_becoming_identical() {
        let (_fixture, context) = seeded_preview();
        let store = crate::memory::open_store(&context, &context.load_config().unwrap()).unwrap();
        let id = preview_fact(&store, PREVIEW_KEY, "茶", "抹茶拿铁配方使用豆奶");
        drop(store);
        preview_check(
            &request_preview(&context),
            PreviewPhase::Initial,
            200,
            |block| block.contains("燕麦奶") && block.contains("豆奶"),
        )
        .unwrap_or_else(|safe| panic!("{safe}"));

        let writer = preview_writer(&context);
        let commit = writer.clone();
        let result = preview_with_change(&context, "identical", move |selected| {
            assert!(
                selected.recalled.contains(&id) && selected.block.contains("豆奶"),
                "preview arm=identical phase=selection check=changed-row"
            );
            assert!(
                matches!(
                    commit.conn().execute(
                        "UPDATE memory SET content='抹茶拿铁配方使用燕麦奶' WHERE id=?1",
                        [id]
                    ),
                    Ok(1)
                ),
                "preview arm=identical phase=write check=row-count"
            );
        });
        assert!(
            writer.conn().is_autocommit()
                && matches!(
                    writer.conn().query_row(
                        "SELECT count(*) FROM memory WHERE content='抹茶拿铁配方使用燕麦奶'",
                        [],
                        |row| row.get::<_, i64>(0)
                    ),
                    Ok(2)
                ),
            "preview arm=identical phase=readback {}",
            preview_report(&result)
        );
        assert!(
            preview_outcome(&result) == "source",
            "preview arm=identical phase=committed {}",
            preview_report(&result)
        );
    }

    #[test]
    fn preview_publication_checks_source_beyond_the_visible_excerpt() {
        let (_fixture, context) = preview_fixture();
        let store = crate::memory::open_store(&context, &context.load_config().unwrap()).unwrap();
        let text = format!("抹茶拿铁配方{}旧版", "茶".repeat(125));
        let id = preview_fact(&store, PREVIEW_KEY, "茶", &text);
        drop(store);
        let stable = request_preview(&context).unwrap();
        let block = stable["block"].as_str().unwrap();
        assert!(block.contains("抹茶拿铁配方") && !block.contains("旧版"));
        let _writer = stage_preview_sql(&context, move |store| {
            assert_eq!(
                store
                    .conn()
                    .execute(
                        "UPDATE memory SET content=replace(content,'旧版','新版') WHERE id=?1",
                        [id]
                    )
                    .unwrap(),
                1
            );
        });
        assert!(
            matches!(request_preview(&context), Err((409, _))),
            "a clipped excerpt cannot certify its original source"
        );
    }

    #[test]
    fn preview_publication_requires_an_active_grant_even_with_a_live_token() {
        let (_fixture, context) = seeded_preview();
        assert!(request_preview(&context).is_ok());
        let mut cfg = context.load_config_document().unwrap();
        cfg["allow"]["groups"] = json!([]);
        stage_preview_file(
            &context,
            crate::runtime::RuntimeArea::Config,
            "config.json",
            cfg.to_string().as_bytes(),
        );
        assert!(
            matches!(request_preview(&context), Err((403, _))),
            "a token cannot preserve withdrawn conversation access"
        );
        assert!(matches!(request_preview(&context), Err((403, _))));
    }

    #[test]
    fn preview_publication_withholds_an_unverifiable_model_view() {
        let (_fixture, context) = seeded_preview();
        stage_preview_file(
            &context,
            crate::runtime::RuntimeArea::Config,
            "model-text-blacklist.json",
            b"{",
        );
        assert!(
            matches!(request_preview(&context), Err((503, _))),
            "a broken blacklist cannot certify a preview"
        );
    }

    #[test]
    fn preview_publication_never_initializes_an_absent_store() {
        let (_fixture, context) = preview_fixture();
        let path = crate::memory::db_path_for_runtime(&context).unwrap();
        assert!(!path.exists());
        let result = request_preview(&context).unwrap();
        assert_eq!(result, json!({"ok": true, "chars": 0, "block": ""}));
        assert!(
            !path.exists(),
            "preview must not create an absent memory database"
        );
    }

    #[test]
    fn preview_publication_never_upgrades_an_untagged_legacy_store() {
        let (_fixture, context) = preview_fixture();
        let path = crate::memory::db_path_for_runtime(&context).unwrap();
        let conn = crate::memory::open_for_runtime(&context).unwrap();
        conn.execute_batch(include_str!("../../her-memory/spec/memory-schema.sql"))
            .unwrap();
        conn.pragma_update(None, "user_version", 1).unwrap();
        drop(conn);
        let before = std::fs::read(&path).unwrap();
        let result = request_preview(&context);
        assert!(
            before == std::fs::read(&path).unwrap(),
            "preview migrated the legacy store"
        );
        assert!(matches!(result, Err((503, _))), "no verifiable incarnation");
    }

    #[test]
    fn preview_publication_leaves_an_idle_wal_database_and_sidecars_untouched() {
        let (_fixture, context) = seeded_preview();
        let path = crate::memory::db_path_for_runtime(&context).unwrap();
        let before = std::fs::read(&path).unwrap();
        let sidecars_absent = || {
            ["memory.db-wal", "memory.db-shm", "memory.db-journal"]
                .iter()
                .all(|name| !path.with_file_name(name).exists())
        };
        assert!(sidecars_absent());
        let result = request_preview(&context).unwrap();
        assert!(result["block"].as_str().unwrap().contains("燕麦奶"));
        assert!(sidecars_absent(), "preview created memory WAL sidecars");
        assert!(
            before == std::fs::read(&path).unwrap(),
            "preview changed the memory store"
        );
    }

    #[test]
    fn r6_restore_preview_rejects_a_completed_restore_before_publication() {
        for present in [true, false] {
            let (_fixture, mut context) = if present {
                seeded_preview()
            } else {
                preview_fixture()
            };
            context.console_authority = Some(ConsoleAuthority::Machine {
                token_digest: credential_digest("preview-config"),
            });
            let (_other, replacement) = seeded_preview();
            let source = crate::memory::db_path_for_runtime(&replacement).unwrap();
            let before = std::fs::read(&source).unwrap();
            let target = crate::memory::db_path_for_runtime(&context).unwrap();
            let destination = target.clone();
            let ctx = context.clone();
            BEFORE_PREVIEW_PUBLICATION.set(Some(Box::new(move |_, _| {
                let _credential = crate::console_auth::credential_mutation_gate(&ctx).unwrap();
                let _restore = ctx
                    .open_locked_file(
                        crate::runtime::RuntimeArea::Data,
                        "locks/restore-writers.lock",
                    )
                    .expect("validation still held the restore gate");
                std::fs::rename(source, destination).unwrap();
            })));
            let result = request_preview(&context);
            assert!(BEFORE_PREVIEW_PUBLICATION.take().is_none());
            assert!(
                matches!(result, Err((409, _))),
                "preview accepted a completed restore after validating its source"
            );
            assert!(before == std::fs::read(&target).unwrap());
            assert_eq!(request_preview(&context).unwrap()["ok"], true);
        }
    }

    #[test]
    fn r6_restore_preview_checks_credentials_before_opening_the_restore_gate() {
        let (_fixture, mut context) = preview_fixture();
        context.console_authority = Some(ConsoleAuthority::Machine {
            token_digest: credential_digest("preview-config"),
        });
        let restore = context.data_dir().join("locks/restore-writers.lock");
        assert!(!restore.try_exists().unwrap());
        let credential = crate::console_auth::credential_mutation_gate(&context).unwrap();
        assert!(matches!(request_preview(&context), Err((503, _))));
        assert!(
            !restore.try_exists().unwrap(),
            "preview entered the restore gate while the credential gate was unavailable"
        );
        drop(credential);
        assert_eq!(request_preview(&context).unwrap()["ok"], true);
        assert!(restore.try_exists().unwrap());
    }

    #[test]
    fn preview_rechecks_source_and_policy_after_publication_contention() {
        for change_policy in [false, true] {
            let (_fixture, context) = seeded_preview();
            let ctx = context.clone();
            BEFORE_PREVIEW_PUBLICATION.set(Some(Box::new(move |_, _| {
                let social = crate::conversation_state::try_acquire(&ctx).unwrap();
                crate::conversation_state::on_gate_contention(move || {
                    if change_policy {
                        let mut cfg = ctx.load_config_document().unwrap();
                        cfg["allow"]["groups"] = json!([]);
                        ctx.write_atomic(
                            crate::runtime::RuntimeArea::Config,
                            "config.json",
                            cfg.to_string().as_bytes(),
                        )
                        .unwrap();
                    } else {
                        let db = crate::memory::open_for_runtime(&ctx).unwrap();
                        assert_eq!(db.execute("UPDATE memory SET archived=1", []).unwrap(), 1);
                    }
                    drop(social);
                });
            })));
            let expected = if change_policy { 403 } else { 409 };
            let result = request_preview(&context);
            assert_eq!(result.err().map(|(code, _)| code), Some(expected));
        }
    }

    #[test]
    fn r6_restore_preview_retries_transient_social_contention_before_publication() {
        let (_fixture, mut context) = seeded_preview();
        context.console_authority = Some(ConsoleAuthority::Machine {
            token_digest: credential_digest("preview-config"),
        });
        after_preview(&context, |ctx| {
            let social = crate::conversation_state::try_acquire(ctx).unwrap();
            crate::conversation_state::on_gate_contention(move || drop(social));
        });
        let result = request_preview(&context).expect("temporary social contention lost preview");
        assert!(result["block"].as_str().unwrap().contains("燕麦奶"));
    }

    #[test]
    fn preview_publication_reads_settings_outside_the_social_gate() {
        let (_fixture, mut context) = seeded_preview();
        crate::settings::apply(
            &context,
            "memory.inject.relatedTopK",
            &json!(1),
            "fixture",
            "console",
        )
        .unwrap();
        let probe = context.clone();
        context.console_authority = Some(ConsoleAuthority::Machine {
            token_digest: credential_digest("preview-config"),
        });
        let held = Arc::new(AtomicBool::new(false));
        let busy = Arc::clone(&held);
        let reads = Arc::new(AtomicU64::new(0));
        let observed = Arc::clone(&reads);
        crate::settings::OVERLAY_SNAPSHOT_SQL_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |_| {
                observed.fetch_add(1, Ordering::Relaxed);
                if crate::conversation_state::try_acquire(&probe).is_err() {
                    busy.store(true, Ordering::Relaxed);
                }
                Ok(())
            }));
        });
        let result = request_preview(&context);
        crate::settings::OVERLAY_SNAPSHOT_SQL_HOOK.with(|slot| *slot.borrow_mut() = None);
        assert!(result.is_ok());
        assert!(reads.load(Ordering::Relaxed) >= 2);
        assert!(
            !held.load(Ordering::Relaxed),
            "preview held the social gate across settings SQL"
        );
    }

    fn preview_during_settings(
        context: &RuntimeContext,
        change: impl FnOnce() -> rusqlite::Result<()> + 'static,
    ) -> PreviewResponse {
        crate::settings::apply(
            context,
            "memory.inject.relatedTopK",
            &json!(1),
            "fixture",
            "console",
        )
        .unwrap_or_else(|_| panic!("preview settings setup failed"));
        let fired = std::rc::Rc::new(std::cell::Cell::new(false));
        let witness = fired.clone();
        let result = preview_with_change(context, "settings", move |_| {
            let mut change = Some(change);
            crate::settings::OVERLAY_SNAPSHOT_SQL_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move |_| {
                    witness.set(true);
                    if let Some(change) = change.take() {
                        change()?;
                    }
                    Ok(())
                }));
            });
        });
        assert!(
            fired.get(),
            "preview arm=settings phase=selected {}",
            preview_report(&result)
        );
        result
    }

    #[test]
    fn preview_publication_rechecks_sources_after_the_settings_snapshot() {
        let (_fixture, context) = seeded_preview();
        let writer = preview_writer(&context);
        let commit = writer.clone();
        let result = preview_during_settings(&context, move || {
            assert!(
                matches!(
                    commit.conn().execute("UPDATE memory SET archived=1", []),
                    Ok(1)
                ),
                "preview arm=settings phase=write check=row-count"
            );
            Ok(())
        });
        assert!(
            writer.conn().is_autocommit()
                && matches!(
                    writer
                        .conn()
                        .query_row("SELECT archived FROM memory", [], |row| row
                            .get::<_, i64>(0)),
                    Ok(1)
                ),
            "preview arm=settings phase=readback {}",
            preview_report(&result)
        );
        assert!(
            preview_outcome(&result) == "source",
            "preview arm=settings phase=committed {}",
            preview_report(&result)
        );
    }

    #[test]
    fn preview_publication_refuses_unavailable_settings_verification() {
        let (_fixture, context) = seeded_preview();
        let result = preview_during_settings(&context, || Err(rusqlite::Error::InvalidQuery));
        assert!(
            // Credentials load the settings overlay before the final view check.
            preview_outcome(&result) == "credentials",
            "preview arm=settings phase=verification {}",
            preview_report(&result)
        );
    }

    #[test]
    fn preview_verification_failure_clears_overlay_hook_on_unwind() {
        let failed = std::panic::catch_unwind(|| {
            let _hooks = PreviewHooks;
            crate::settings::OVERLAY_SNAPSHOT_SQL_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(|_| Ok(())));
            });
            panic!("controlled verification failure");
        });
        assert!(failed.is_err());
        assert!(
            crate::settings::OVERLAY_SNAPSHOT_SQL_HOOK
                .with(|slot| slot.borrow_mut().take().is_none()),
            "preview verification hook survived unwind"
        );
    }

    #[test]
    fn preview_publication_interrupts_slow_post_recall_settings_sql() {
        let (_fixture, context) = seeded_preview();
        crate::settings::apply(
            &context,
            "memory.inject.relatedTopK",
            &json!(1),
            "fixture",
            "console",
        )
        .unwrap();
        let interrupted = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&interrupted);
        after_preview(&context, move |_| {
            let seen = Arc::clone(&seen);
            crate::settings::OVERLAY_SNAPSHOT_SQL_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move |tx| {
                    let result = tx.query_row(
                        "WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<20*1000*1000) SELECT count(*) FROM n",
                        [],
                        |row| row.get::<_, i64>(0),
                    );
                    if matches!(&result, Err(rusqlite::Error::SqliteFailure(code, _))
                        if code.code == rusqlite::ErrorCode::OperationInterrupted)
                    {
                        seen.store(true, Ordering::Relaxed);
                    }
                    result.map(|_| ())
                }));
            });
        });
        let result = request_preview(&context);
        crate::settings::OVERLAY_SNAPSHOT_SQL_HOOK.with(|slot| *slot.borrow_mut() = None);
        assert!(
            interrupted.load(Ordering::Relaxed),
            "publication did not interrupt an active settings query"
        );
        assert!(matches!(result, Err((503, _))));
    }

    #[test]
    fn preview_withholds_an_index_only_topic_when_its_grant_is_revoked() {
        let (_fixture, context) = preview_fixture();
        let cfg = context.load_config().unwrap();
        let store = crate::memory::open_store(&context, &cfg).unwrap();
        preview_fact(&store, PREVIEW_KEY, "抹茶拿铁", "抹茶拿铁配方使用燕麦奶");
        preview_fact(&store, "group:888", "风筝", "周末去公园");
        let original_acl = store
            .admin()
            .acl()
            .unwrap_or_else(|_| panic!("preview arm=index phase=setup check=acl"));
        store
            .admin()
            .grant(
                "session",
                PREVIEW_KEY,
                "session",
                "group:888",
                "read",
                "fixture",
            )
            .unwrap();
        drop(store);

        let has_topic = |block: &str| {
            block.contains("抹茶拿铁配方使用燕麦奶")
                && block.contains("【记忆索引】")
                && block.contains("风筝")
                && !block.contains("周末去公园")
        };
        preview_check(
            &request_preview(&context),
            PreviewPhase::Initial,
            200,
            has_topic,
        )
        .unwrap_or_else(|safe| panic!("{safe}"));
        let writer = preview_writer(&context);
        let commit = writer.clone();
        let result = preview_with_change(&context, "index", move |selected| {
            assert!(
                has_topic(&selected.block),
                "preview arm=index phase=selection check=topic"
            );
            assert!(
                matches!(
                    commit.admin().revoke(
                        "session",
                        PREVIEW_KEY,
                        "session",
                        "group:888",
                        "fixture"
                    ),
                    Ok(true)
                ),
                "preview arm=index phase=revoke check=grant"
            );
        });
        assert!(
            writer.conn().is_autocommit()
                && writer.admin().acl().is_ok_and(|acl| acl == original_acl),
            "preview arm=index phase=readback {}",
            preview_report(&result)
        );
        assert!(
            preview_outcome(&result) == "index",
            "preview arm=index phase=committed {}",
            preview_report(&result)
        );
        preview_check(
            &request_preview(&context),
            PreviewPhase::FollowUp,
            200,
            |block| block.contains("抹茶拿铁配方使用燕麦奶") && !block.contains("风筝"),
        )
        .unwrap_or_else(|safe| panic!("{safe}"));
    }

    #[test]
    fn r5_04_preview_reconciles_acl_revocation_store_replacement_and_read_only_accounting() {
        let dir = crate::install_root::development_root(std::env::temp_dir().join(format!(
            "her-preview-r5-04-{}",
            crate::turn_ledger::mint_id("")
        )));
        let cfg = json!({
            "consoleToken": "cfg-tok-r5-04",
            "ownerQQ": 8808,
            "memory": { "enabled": true },
            "allow": { "groups": [777], "private": [8808] },
            "socialV2": { "conversations": { "group:777": {} } }
        });
        let _fix = crate::runtime::tests::runtime_fixture(
            dir.clone(),
            &cfg,
            &json!({"model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}),
        );
        let context = RuntimeContext::from_root(&dir).unwrap();
        let key = "group:777";
        crate::conversation_state::update_raw(&context, |doc| {
            doc["conversations"][key] = json!({
                "agentToken": "tok-r5-04",
                "unread": [
                    { "seq": 1, "sender": "小王", "userId": "2001", "text": "抹茶拿铁配方记得吗", "isSelf": false }
                ],
                "recentMessages": []
            });
            Ok(())
        })
        .unwrap();

        let store = crate::memory::open_store(&context, &cfg).unwrap();
        let mem_id = store
            .for_reader(key)
            .write(&crate::memory::NewMemory {
                owner_type: "session",
                scope: Some("group"),
                kind: "fact",
                subject: Some("抹茶拿铁"),
                content: "抹茶拿铁配方是燕麦奶加双份浓缩",
                tags: None,
                source: "fixture",
                importance: 0.9,
            })
            .unwrap()
            .id;
        drop(store);

        let headers = HashMap::from([("x-agent-token".to_string(), "tok-r5-04".to_string())]);
        let query = HashMap::from([("key".to_string(), key.to_string())]);

        // 1) Stable preview succeeds and remains strictly read-only (0 hit counts, no briefing installed).
        let stable = handle("preview", &headers, &query, "", &cfg, &context).unwrap();
        assert_eq!(stable["ok"], true);
        assert!(
            stable["block"]
                .as_str()
                .is_some_and(|b| b.contains("抹茶拿铁配方是燕麦奶加双份浓缩")),
            "stable preview must return current recalled memory: {stable}"
        );
        let hit_count: i64 = crate::memory::open_ready_for_runtime(&context)
            .unwrap()
            .query_row("SELECT hits FROM memory WHERE id = ?1", [mem_id], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(
            hit_count, 0,
            "preview must never increment recall hit_count"
        );
        assert!(
            !crate::harness::has_briefing(&context, key, "tok-r5-04").unwrap_or(false),
            "preview must never install a wake briefing"
        );

        // 2) Intervening store replacement (incarnation rotates even while same row ID exists) -> rejected!
        let writer = stage_preview_sql(&context, |store| {
            her_memory::rotate_incarnation(store.conn()).unwrap();
        });
        let replace_res = handle("preview", &headers, &query, "", &cfg, &context);
        drop(writer);
        assert!(
            replace_res.is_err(),
            "preview after intervening memory store replacement must be invalidated, got: {replace_res:?}"
        );
        assert_eq!(replace_res.unwrap_err().0, 409);

        // 3) Intervening visibility withdrawal (archiving recalled row while locks dropped) -> rejected!
        let writer = stage_preview_sql(&context, move |store| {
            assert_eq!(
                store
                    .conn()
                    .execute("UPDATE memory SET archived = 1 WHERE id = ?1", [mem_id])
                    .unwrap(),
                1
            );
        });
        let revoke_res = handle("preview", &headers, &query, "", &cfg, &context);
        drop(writer);
        assert!(
            revoke_res.is_err(),
            "preview after intervening row revocation must be invalidated, got: {revoke_res:?}"
        );
        assert_eq!(revoke_res.unwrap_err().0, 409);

        // Unarchive so we can test in-place content edit invalidation.
        let conn = crate::memory::open_ready_for_runtime(&context).unwrap();
        conn.execute("UPDATE memory SET archived = 0 WHERE id = ?1", [mem_id])
            .unwrap();
        drop(conn);

        // 4) Intervening in-place content edit -> rejected!
        let writer = stage_preview_sql(&context, move |store| {
            assert_eq!(
                store
                    .conn()
                    .execute(
                        "UPDATE memory SET content = '抹茶拿铁配方已改为全脂牛奶' WHERE id = ?1",
                        [mem_id]
                    )
                    .unwrap(),
                1
            );
        });
        let edit_res = handle("preview", &headers, &query, "", &cfg, &context);
        drop(writer);
        assert!(
            edit_res.is_err(),
            "preview after intervening content edit must be invalidated, got: {edit_res:?}"
        );
        assert_eq!(edit_res.unwrap_err().0, 409);

        // 5) Unverifiable store at publication (exclusive lock held on memory.db) -> Unknown (503, no stale payload)!
        let conn = std::rc::Rc::new(crate::memory::open_for_runtime(&context).unwrap());
        conn.busy_timeout(std::time::Duration::ZERO).unwrap();
        let mode: String = conn
            .query_row("PRAGMA journal_mode=DELETE", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "delete");
        let blocker = std::rc::Rc::clone(&conn);
        after_preview(&context, move |_| {
            blocker
                .execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE;")
                .unwrap();
        });
        let unknown_res = handle("preview", &headers, &query, "", &cfg, &context);
        assert!(
            !conn.is_autocommit(),
            "the exclusive lock must span the read"
        );
        conn.execute_batch("ROLLBACK").unwrap();
        drop(conn);
        assert!(
            unknown_res.is_err(),
            "preview when store cannot be verified at publication must return Unknown error, got: {unknown_res:?}"
        );
        assert_eq!(unknown_res.unwrap_err().0, 503);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
