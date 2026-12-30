//! 入站持久化与断线补收（ticket 07）。
//!
//! 会产生工作的入站事件先写入 `inbound.db`（WAL + synchronous=FULL）再交给唤醒调度。
//! 阶段：
//! - `received`：已保存，尚未触发唤醒；重连或重启时按原顺序重放。
//! - `processing`：唤醒已触发，回合可能在途。重启时仍处于此阶段的事件状态未知，
//!   标为 `interrupted` 交管理员，不自动重提（对齐 agreement 5.3）。
//! - `handled`：回合已结束，或该事件不产生工作（不再重放）。
//! - `backfilled`：断线补收写回的历史消息，只留证据，不唤醒。
//!
//! 缺口（`inbound_gaps`）只有补收结果为 `recovered` 才关闭；重连成功本身不关闭缺口。

use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
#[cfg(test)]
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::runtime::{PathIntent, RuntimeArea, RuntimeContext};

const DB_NAME: &str = "inbound.db";
const DAY_MS: i64 = 86_400_000;
/// 保留策略（有界）：只清理已结束的数据，永不触碰未解决缺口以及 `received`/`processing` 事件。
/// - `handled`/`backfilled` 事件：1 天后清空原始报文（保留身份键用于去重），7 天后删除整行；
///   这两类合计最多保留 `RETAIN_MAX_FINISHED_ROWS` 行，超出部分从最旧的开始删。
/// - `interrupted` 事件（等待管理员查看）：30 天后删除。
/// - 已 `recovered` 的缺口：7 天后删除；其余状态的缺口永久保留。
/// - `voice_transcript_cache`：独立于 `RAW_RETAIN_MS`，保留 7 天且最多 1,000 条。
pub const RAW_RETAIN_MS: i64 = DAY_MS;
pub const FINISHED_RETAIN_MS: i64 = 7 * DAY_MS;
pub const INTERRUPTED_RETAIN_MS: i64 = 30 * DAY_MS;
pub const RECOVERED_GAP_RETAIN_MS: i64 = 7 * DAY_MS;
pub const RETAIN_MAX_FINISHED_ROWS: i64 = 50_000;
pub const VOICE_CACHE_RETAIN_MS: i64 = 7 * DAY_MS;
pub const VOICE_CACHE_MAX_ROWS: usize = 1_000;
/// 未解决缺口的重试策略：每次失败后等待 `60s * 2^(次数-1)`（上限 6 小时）才会再试，
/// 累计 `MAX_GAP_ATTEMPTS` 次后不再自动重试。缺口本身永不因此被清除或改为已恢复。
pub const GAP_BACKOFF_BASE_MS: i64 = 60_000;
pub const GAP_BACKOFF_MAX_MS: i64 = 6 * 3_600_000;
pub const MAX_GAP_ATTEMPTS: i64 = 8;

pub fn gap_backoff_ms(attempts: i64) -> i64 {
    let shift = (attempts - 1).clamp(0, 20) as u32;
    GAP_BACKOFF_BASE_MS.saturating_mul(1i64 << shift).min(GAP_BACKOFF_MAX_MS)
}
/// 补收最多翻页次数；超过则记为 unknown（无法确定是否已补齐）。
pub const MAX_HISTORY_PAGES: usize = 20;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS inbound_events (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    event_key TEXT NOT NULL UNIQUE,
    conversation TEXT NOT NULL,
    origin TEXT NOT NULL,
    stage TEXT NOT NULL,
    received_ms INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL,
    raw TEXT NOT NULL,
    transcript TEXT,
    emotion TEXT,
    events TEXT,
    admission_mode TEXT,
    admission_preset TEXT,
    admission_revision TEXT,
    admission_reset_epoch TEXT,
    admission_reset_count INTEGER,
    admission_learning_revision INTEGER,
    suppress_legacy_media INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS inbound_events_stage ON inbound_events(stage, seq);
CREATE TABLE IF NOT EXISTS inbound_gaps (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    conversation TEXT NOT NULL,
    from_ms INTEGER NOT NULL,
    to_ms INTEGER NOT NULL,
    status TEXT NOT NULL,
    reason TEXT NOT NULL,
    detail TEXT NOT NULL,
    recovered INTEGER NOT NULL DEFAULT 0,
    opened_ms INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    next_retry_ms INTEGER NOT NULL DEFAULT 0,
    notified_ms INTEGER NOT NULL DEFAULT 0,
    notice_state TEXT NOT NULL DEFAULT 'pending'
);
CREATE TABLE IF NOT EXISTS inbound_meta (
    key TEXT PRIMARY KEY,
    value INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS voice_transcript_cache (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    cache_key TEXT NOT NULL UNIQUE,
    transcript TEXT NOT NULL,
    updated_ms INTEGER NOT NULL,
    emotion TEXT,
    events TEXT
);
CREATE INDEX IF NOT EXISTS voice_transcript_cache_age ON voice_transcript_cache(updated_ms, seq);
";

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StoredVoiceTranscript {
    pub transcript: String,
    pub emotion: Option<String>,
    pub events: Vec<String>,
}

/// A new unbound event has no proven learning grant. Keep its admission
/// mode NULL for existing replay validation, but record an explicit deny
/// outside the nonnegative settings audit revision domain. Both NULL fields
/// are reserved for genuine pre-upgrade rows.
const UNBOUND_LEARNING_DENIED: i64 = -1;

/// Learning admission carried by a journal row. Older rows without an
/// admission retain their legacy semantics; admitted rows need their grant.
#[derive(Clone, Copy)]
pub(crate) enum JournalLearning {
    Legacy,
    Denied,
    Granted(i64),
}

pub(crate) struct ConversationEventWithVoice {
    pub(crate) seq: i64,
    pub(crate) stage: String,
    pub(crate) received_ms: i64,
    pub(crate) raw: String,
    pub(crate) voice: Option<StoredVoiceTranscript>,
    pub(crate) learning: JournalLearning,
}

pub(crate) const MAX_VOICE_EVENTS: usize = 6;

pub(crate) fn sanitize_voice_emotion(raw: Option<&str>) -> Option<String> {
    let raw = raw?.trim();
    let trimmed = raw
        .strip_prefix("<|")
        .and_then(|s| s.strip_suffix("|>"))
        .unwrap_or(raw)
        .trim();
    let canonical = if trimmed.eq_ignore_ascii_case("HAPPY") {
        "HAPPY"
    } else if trimmed.eq_ignore_ascii_case("SAD") {
        "SAD"
    } else if trimmed.eq_ignore_ascii_case("ANGRY") {
        "ANGRY"
    } else if trimmed.eq_ignore_ascii_case("NEUTRAL") {
        "NEUTRAL"
    } else if trimmed.eq_ignore_ascii_case("FEARFUL") {
        "FEARFUL"
    } else if trimmed.eq_ignore_ascii_case("DISGUSTED") {
        "DISGUSTED"
    } else if trimmed.eq_ignore_ascii_case("SURPRISED") {
        "SURPRISED"
    } else {
        return None;
    };
    Some(canonical.to_string())
}

pub(crate) fn sanitize_voice_event(raw: &str) -> Option<&'static str> {
    let raw = raw.trim();
    let trimmed = raw
        .strip_prefix("<|")
        .and_then(|s| s.strip_suffix("|>"))
        .unwrap_or(raw)
        .trim();
    if trimmed.eq_ignore_ascii_case("LAUGHTER") {
        Some("Laughter")
    } else if trimmed.eq_ignore_ascii_case("APPLAUSE") {
        Some("Applause")
    } else if trimmed.eq_ignore_ascii_case("CRY") || trimmed.eq_ignore_ascii_case("CRYING") {
        Some("Cry")
    } else if trimmed.eq_ignore_ascii_case("BGM") {
        Some("BGM")
    } else if trimmed.eq_ignore_ascii_case("COUGH") {
        Some("Cough")
    } else if trimmed.eq_ignore_ascii_case("SNEEZE") {
        Some("Sneeze")
    } else if trimmed.eq_ignore_ascii_case("BREATH") {
        Some("Breath")
    } else {
        None
    }
}

pub(crate) fn sanitize_voice_events(raw: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in raw {
        if out.len() >= MAX_VOICE_EVENTS {
            break;
        }
        if let Some(canonical) = sanitize_voice_event(item) {
            if !out.iter().any(|existing| existing == canonical) {
                out.push(canonical.to_string());
            }
        }
    }
    out
}

fn serialize_voice_events(events: &[String]) -> Option<String> {
    let clean = sanitize_voice_events(events);
    if clean.is_empty() {
        None
    } else {
        serde_json::to_string(&clean).ok()
    }
}

fn parse_voice_events(raw: Option<String>) -> Vec<String> {
    let Some(text) = raw else {
        return Vec::new();
    };
    let Ok(parsed) = serde_json::from_str::<Vec<String>>(&text) else {
        return Vec::new();
    };
    sanitize_voice_events(&parsed)
}

fn db_err(error: rusqlite::Error) -> String {
    format!("入站数据库错误：{error}")
}

#[derive(Debug, Clone)]
enum JournalError {
    Busy(String),
    Other(String),
}

impl JournalError {
    fn from_sqlite(error: rusqlite::Error) -> Self {
        let is_busy = matches!(
            error,
            rusqlite::Error::SqliteFailure(ref ffi, _)
                if matches!(
                    ffi.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                )
        );
        let msg = db_err(error);
        if is_busy {
            Self::Busy(msg)
        } else {
            Self::Other(msg)
        }
    }

    fn into_string(self) -> String {
        match self {
            Self::Busy(msg) | Self::Other(msg) => msg,
        }
    }
}

const DEFAULT_BUSY_TIMEOUT: Duration = Duration::from_millis(5_000);
pub(crate) const TOTAL_RETRY_BUDGET: Duration = Duration::from_millis(5_000);
const ATTEMPT_BUSY_CAP: Duration = Duration::from_millis(100);
const RETRY_BASE_DELAY_MS: u64 = 20;
const RETRY_MAX_DELAY_MS: u64 = 250;

/// 同一事件的稳定身份。OneBot 消息以 `message_id` 为准（补收与实时收到的同一条得到同一个键）；
/// 没有消息号的消息每次接收分配独立身份，重放沿用日志中的键。通知仍按原始报文去重。
pub fn event_key(conversation: &str, post_type: &str, message_id: Option<&str>, raw: &str) -> String {
    match (post_type, message_id) {
        ("message", Some(id)) if !id.trim().is_empty() => format!("{conversation}|message:{id}"),
        ("message", _) => format!(
            "{conversation}|admission:{}",
            crate::turn_ledger::mint_id("")
        ),
        _ => {
            let mut hasher = Sha256::new();
            hasher.update(raw.as_bytes());
            format!("{conversation}|{post_type}:{:x}", hasher.finalize())
        }
    }
}

const ATTEMPT_PENDING: u8 = 0;
const ATTEMPT_STARTED: u8 = 1;
const ATTEMPT_CANCELLED: u8 = 2;

struct CancelBeforeStartOnDrop(Arc<AtomicU8>);

impl Drop for CancelBeforeStartOnDrop {
    fn drop(&mut self) {
        let _ = self.0.compare_exchange(
            ATTEMPT_PENDING,
            ATTEMPT_CANCELLED,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }
}

struct SharedInner {
    journal: Mutex<Journal>,
    in_flight: AtomicUsize,
    drained: tokio::sync::Notify,
    #[cfg(test)]
    busy_retries: AtomicUsize,
    #[cfg(test)]
    busy_notified: tokio::sync::Notify,
    #[cfg(test)]
    fail_mark_handled: AtomicUsize,
}

struct InFlightGuard(Arc<SharedInner>);

impl InFlightGuard {
    fn enter(inner: &Arc<SharedInner>) -> Self {
        inner.in_flight.fetch_add(1, Ordering::AcqRel);
        Self(Arc::clone(inner))
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if self.0.in_flight.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.drained.notify_waiters();
        }
    }
}

struct BusyTimeoutReset<'a>(&'a Journal);

impl<'a> BusyTimeoutReset<'a> {
    fn new(journal: &'a Journal, attempt_timeout: Duration) -> Result<Self, JournalError> {
        journal
            .conn
            .busy_timeout(attempt_timeout)
            .map_err(JournalError::from_sqlite)?;
        Ok(Self(journal))
    }
}

impl Drop for BusyTimeoutReset<'_> {
    fn drop(&mut self) {
        let _ = self.0.conn.busy_timeout(DEFAULT_BUSY_TIMEOUT);
    }
}

fn retry_delay_for_attempt(attempt: u32, remaining: Duration) -> Duration {
    let shift = attempt.min(6);
    let base_ms = RETRY_BASE_DELAY_MS
        .saturating_mul(1u64 << shift)
        .min(RETRY_MAX_DELAY_MS);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    // Shortening-only jitter in [75%, 100%] of base delay.
    let pct = 75 + ((nanos ^ u64::from(attempt.wrapping_mul(31))) % 26);
    let jittered_ms = (base_ms.saturating_mul(pct) / 100).max(1);
    Duration::from_millis(jittered_ms).min(remaining)
}

/// 可跨线程共享的入站库句柄。所有 SQLite 操作（含 fsync 提交）都在阻塞线程池里执行，
/// 异步主循环只 `await`，不会因磁盘提交而卡住 WebSocket 读取。
#[derive(Clone)]
pub struct SharedJournal(Arc<SharedInner>);

impl SharedJournal {
    pub fn new(journal: Journal) -> Self {
        Self(Arc::new(SharedInner {
            journal: Mutex::new(journal),
            in_flight: AtomicUsize::new(0),
            drained: tokio::sync::Notify::new(),
            #[cfg(test)]
            busy_retries: AtomicUsize::new(0),
            #[cfg(test)]
            busy_notified: tokio::sync::Notify::new(),
            #[cfg(test)]
            fail_mark_handled: AtomicUsize::new(0),
        }))
    }

    pub async fn run<T, F>(&self, f: F) -> Result<T, String>
    where
        T: Send + 'static,
        F: FnOnce(&Journal) -> Result<T, String> + Send + 'static,
    {
        let inner = Arc::clone(&self.0);
        let in_flight = InFlightGuard::enter(&self.0);
        tokio::task::spawn_blocking(move || {
            let _in_flight = in_flight;
            let guard = inner.journal.lock().map_err(|_| "入站数据库锁已损坏".to_string())?;
            f(&guard)
        })
        .await
        .map_err(|e| format!("入站数据库任务失败：{e}"))?
    }

    /// Runs a retryable SQLite operation outside `SharedJournal::run`, dropping both the
    /// SQLite transaction and the `Mutex<Journal>` guard on `SQLITE_BUSY` / `SQLITE_LOCKED`
    /// before sleeping asynchronously under a single shared total deadline.
    async fn run_retryable_with_budget<T, F>(
        &self,
        total_budget: Duration,
        op: F,
    ) -> Result<T, String>
    where
        T: Send + 'static,
        F: Fn(&Journal) -> Result<T, JournalError> + Send + Sync + 'static,
    {
        let op = Arc::new(op);
        let deadline = Instant::now() + total_budget;
        let _retry_in_flight = InFlightGuard::enter(&self.0);
        let mut attempt: u32 = 0;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("入站数据库错误：database is locked".to_string());
            }
            let inner = Arc::clone(&self.0);
            let op_attempt = Arc::clone(&op);
            let in_flight = InFlightGuard::enter(&self.0);
            let attempt_state = Arc::new(AtomicU8::new(ATTEMPT_PENDING));
            let blocking_state = Arc::clone(&attempt_state);
            let cancel_on_drop = CancelBeforeStartOnDrop(Arc::clone(&attempt_state));
            let blocking = tokio::task::spawn_blocking(move || {
                let _in_flight = in_flight;
                if blocking_state.load(Ordering::Acquire) == ATTEMPT_CANCELLED {
                    return Err(JournalError::Busy(
                        "入站数据库错误：database is locked".to_string(),
                    ));
                }
                let guard = inner
                    .journal
                    .lock()
                    .map_err(|_| JournalError::Other("入站数据库锁已损坏".to_string()))?;
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(JournalError::Busy(
                        "入站数据库错误：database is locked".to_string(),
                    ));
                }
                let attempt_cap = remaining.min(ATTEMPT_BUSY_CAP);
                let _reset = BusyTimeoutReset::new(&guard, attempt_cap)?;
                if blocking_state
                    .compare_exchange(
                        ATTEMPT_PENDING,
                        ATTEMPT_STARTED,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_err()
                {
                    return Err(JournalError::Busy(
                        "入站数据库错误：database is locked".to_string(),
                    ));
                }
                op_attempt(&guard)
            });
            tokio::pin!(blocking);
            let deadline_sleep = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline));
            tokio::pin!(deadline_sleep);
            let outcome = tokio::select! {
                biased;
                joined = &mut blocking => {
                    drop(cancel_on_drop);
                    joined.map_err(|e| format!("入站数据库任务失败：{e}"))?
                }
                _ = &mut deadline_sleep => {
                    let already_started = attempt_state
                        .compare_exchange(
                            ATTEMPT_PENDING,
                            ATTEMPT_CANCELLED,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_err();
                    if already_started {
                        // Operation already started under the journal lock; await its true
                        // result so a commit crossing the deadline never reports locked.
                        let joined = (&mut blocking).await;
                        drop(cancel_on_drop);
                        joined.map_err(|e| format!("入站数据库任务失败：{e}"))?
                    } else {
                        drop(cancel_on_drop);
                        return Err("入站数据库错误：database is locked".to_string());
                    }
                }
            };

            match outcome {
                Ok(value) => return Ok(value),
                Err(JournalError::Other(msg)) => return Err(msg),
                Err(JournalError::Busy(msg)) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(msg);
                    }
                    #[cfg(test)]
                    {
                        self.0.busy_retries.fetch_add(1, Ordering::Release);
                        self.0.busy_notified.notify_waiters();
                    }
                    let delay = retry_delay_for_attempt(attempt, remaining);
                    tokio::time::sleep(delay).await;
                    if Instant::now() >= deadline {
                        return Err(msg);
                    }
                    attempt = attempt.saturating_add(1);
                }
            }
        }
    }

    async fn run_retryable<T, F>(&self, op: F) -> Result<T, String>
    where
        T: Send + 'static,
        F: Fn(&Journal) -> Result<T, JournalError> + Send + Sync + 'static,
    {
        self.run_retryable_with_budget(TOTAL_RETRY_BUDGET, op).await
    }

    /// Waits for all in-flight `spawn_blocking` journal tasks to drop their `Journal` lock/handle
    /// (ensuring clean SQLite close before Windows temp directory removal or shutdown).
    pub async fn drain(&self) {
        loop {
            let notified = self.0.drained.notified();
            if self.0.in_flight.load(Ordering::Acquire) == 0 {
                return;
            }
            notified.await;
        }
    }

    /// Test-only wakeup after at least `target` `SQLITE_BUSY` retry attempts have released the journal lock.
    #[cfg(test)]
    pub(crate) async fn wait_busy_retries(&self, target: usize) {
        loop {
            let notified = self.0.busy_notified.notified();
            if self.0.busy_retries.load(Ordering::Acquire) >= target {
                return;
            }
            notified.await;
        }
    }

    #[cfg(test)]
    pub async fn record_received(&self, event_key: String, conversation: String, raw: String, now: i64) -> Result<Receipt, String> {
        self.record_received_with_admission(event_key, conversation, raw, now, None)
            .await
    }

    #[cfg(test)]
    pub(crate) async fn record_received_with_admission(
        &self,
        event_key: String,
        conversation: String,
        raw: String,
        now: i64,
        admission: Option<crate::social_state::Admission>,
    ) -> Result<Receipt, String> {
        self.record_with_media_policy(event_key, conversation, raw, now, admission, false).await
    }

    /// The denial travels with the original receipt. A restart cannot recover a live grant.
    pub(crate) async fn record_with_media_policy(
        &self,
        event_key: String,
        conversation: String,
        raw: String,
        now: i64,
        admission: Option<crate::social_state::Admission>,
        suppress_legacy: bool,
    ) -> Result<Receipt, String> {
        self.run_retryable(move |j| {
            j.record_inner(
                &event_key,
                &conversation,
                "live",
                "received",
                &raw,
                now,
                now,
                admission.as_ref(),
                suppress_legacy,
            )
        })
        .await
    }

    pub(crate) async fn suppress_legacy_media(&self, event: String) -> Result<bool, String> {
        self.run_retryable(move |journal| {
            journal.conn.query_row(
                "SELECT suppress_legacy_media FROM inbound_events WHERE event_key=?1",
                [&event], |row| row.get(0),
            ).map_err(JournalError::from_sqlite)
        }).await
    }

    pub async fn mark_processing(&self, keys: Vec<String>, now: i64) -> Result<(), String> {
        self.run_retryable(move |j| j.transition_inner(&keys, now, "received", "processing"))
            .await
    }

    pub async fn requeue_unsubmitted(&self, keys: Vec<String>, now: i64) -> Result<(), String> {
        self.run_retryable(move |j| j.transition_inner(&keys, now, "processing", "received"))
            .await
    }

    #[cfg(test)]
    pub(crate) fn fail_next_mark_handled(&self, count: usize) {
        self.0.fail_mark_handled.store(count, Ordering::Release);
    }

    pub async fn mark_handled(&self, keys: Vec<String>, now: i64) -> Result<(), String> {
        #[cfg(test)]
        {
            let prev = self.0.fail_mark_handled.load(Ordering::Acquire);
            if prev > 0
                && self
                    .0
                    .fail_mark_handled
                    .compare_exchange(prev, prev - 1, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            {
                return Err("injected mark_handled failure".to_string());
            }
        }
        self.run_retryable(move |j| j.mark_handled_inner(&keys, now))
            .await
    }

    #[cfg(test)]
    pub async fn settle_events(&self, keys: Vec<String>, to: String, now: i64) -> Result<(), String> {
        self.run_retryable(move |j| j.settle_events_inner(&keys, &to, now))
            .await
    }

    pub async fn touch_seen(&self, now: i64) -> Result<(), String> {
        self.run_retryable(move |j| j.touch_seen_inner(now)).await
    }

    pub async fn recover_interrupted(&self, now: i64) -> Result<Vec<String>, String> {
        self.run_retryable(move |j| j.recover_interrupted_inner(now))
            .await
    }

    #[cfg(test)]
    pub async fn replayable_with_seq(&self) -> Result<Vec<(i64, Replayable)>, String> {
        self.run_retryable(|j| j.replayable_with_seq_inner()).await
    }

    pub(crate) async fn admitted_replayable_with_seq(
        &self,
    ) -> Result<Vec<(i64, AdmittedReplayable)>, String> {
        self.run_retryable(|j| j.admitted_replayable_with_seq_inner())
            .await
    }

    pub(crate) async fn admissions_for_keys(
        &self,
        keys: Vec<String>,
    ) -> Result<Vec<(String, i64, Option<crate::social_state::Admission>)>, String> {
        self.run_retryable(move |j| j.admissions_for_keys_inner(&keys))
            .await
    }

    /// A saved row may already have been settled or claimed after queue hydration.
    pub async fn replay_pending(&self, event_key: String) -> Result<bool, String> {
        self.run_retryable(move |j| {
            j.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM inbound_events
                 WHERE event_key = ?1 AND stage = 'received' AND origin = 'live')",
                params![event_key],
                |row| row.get(0),
            ).map_err(JournalError::from_sqlite)
        }).await
    }

    pub async fn retire_replay(&self, event_key: String, now: i64) -> Result<(), String> {
        self.run_retryable(move |j| {
            j.transition_inner(std::slice::from_ref(&event_key), now, "received", "handled")
        }).await
    }

    pub async fn set_voice_transcript(&self, event_key: String, transcript: String) -> Result<(), String> {
        self.run_retryable(move |j| {
            j.set_voice_transcript_record_inner(&event_key, &transcript, None, &[])
        })
        .await
    }

    pub async fn set_voice_transcript_record(
        &self,
        event_key: String,
        transcript: String,
        emotion: Option<String>,
        events: Vec<String>,
    ) -> Result<(), String> {
        self.run_retryable(move |j| {
            j.set_voice_transcript_record_inner(&event_key, &transcript, emotion.as_deref(), &events)
        })
        .await
    }

    pub(crate) async fn set_voice_transcript_record_with_budget(
        &self,
        event_key: String,
        record: StoredVoiceTranscript,
        total_budget: Duration,
    ) -> Result<(), String> {
        self.run_retryable_with_budget(total_budget, move |j| {
            j.set_voice_transcript_record_inner(
                &event_key,
                &record.transcript,
                record.emotion.as_deref(),
                &record.events,
            )
        })
        .await
    }

    pub(crate) async fn voice_transcript_record_with_budget(
        &self,
        event_key: String,
        total_budget: Duration,
    ) -> Result<Option<StoredVoiceTranscript>, String> {
        self.run_retryable_with_budget(total_budget, move |j| {
            j.voice_transcript_record_inner(&event_key)
        })
        .await
    }

    pub(crate) async fn cached_voice_transcript_record_with_budget(
        &self,
        cache_key: String,
        now: i64,
        total_budget: Duration,
    ) -> Result<Option<StoredVoiceTranscript>, String> {
        self.run_retryable_with_budget(total_budget, move |j| {
            j.cached_voice_transcript_record_inner(&cache_key, now)
        })
        .await
    }

    #[cfg(test)]
    pub(crate) async fn cache_voice_transcript_record_with_budget(
        &self,
        cache_key: String,
        record: StoredVoiceTranscript,
        now: i64,
        total_budget: Duration,
    ) -> Result<(), String> {
        self.run_retryable_with_budget(total_budget, move |j| {
            j.cache_voice_transcript_record_inner(
                &cache_key,
                &record.transcript,
                record.emotion.as_deref(),
                &record.events,
                now,
            )
        })
        .await
    }

    pub(crate) async fn store_voice_transcript_record_with_budget(
        &self,
        key: String,
        record: StoredVoiceTranscript,
        now: i64,
        total_budget: Duration,
    ) -> Result<(), String> {
        self.run_retryable_with_budget(total_budget, move |j| {
            j.store_voice_transcript_record_inner(
                &key,
                &record.transcript,
                record.emotion.as_deref(),
                &record.events,
                now,
            )
        })
        .await
    }

    #[cfg(test)]
    pub async fn cached_voice_transcript(&self, cache_key: String, now: i64) -> Result<Option<String>, String> {
        self.run_retryable(move |j| {
            Ok(j.cached_voice_transcript_record_inner(&cache_key, now)?
                .map(|r| r.transcript))
        })
        .await
    }

    #[cfg(test)]
    pub async fn cache_voice_transcript(&self, cache_key: String, transcript: String, now: i64) -> Result<(), String> {
        self.run_retryable(move |j| {
            j.cache_voice_transcript_record_inner(&cache_key, &transcript, None, &[], now)
        })
        .await
    }

    pub async fn open_reconnect_gaps(
        &self,
        groups: Vec<String>,
        privates: Vec<String>,
        now: i64,
    ) -> Result<usize, String> {
        self.run_retryable(move |j| open_reconnect_gaps_inner(j, &groups, &privates, now))
            .await
    }

    pub async fn prune(&self, now: i64) -> Result<(usize, usize, usize), String> {
        self.run_retryable(move |j| j.prune_inner(now)).await
    }
}

/// 仅含心跳等元事件、不需要去重或重放的帧。
pub fn is_meta_post_type(post_type: &str) -> bool {
    post_type == "meta_event"
}

/// 记录最近一帧的时刻。元事件（心跳）只更新内存，不落盘；断线时再补写一次，
/// 因此缺口起点仍是真实的最后存活时刻，却不必每 N 秒做一次 fsync 提交。
#[derive(Debug, Default)]
pub struct SeenTracker {
    latest_ms: Option<i64>,
    persisted_ms: Option<i64>,
}

impl SeenTracker {
    /// 返回需要立即落盘的时刻（非元事件帧）；元事件返回 `None`。
    pub fn observe(&mut self, now: i64, post_type: &str) -> Option<i64> {
        self.latest_ms = Some(now);
        if is_meta_post_type(post_type) {
            return None;
        }
        self.persisted_ms = Some(now);
        Some(now)
    }

    /// 断线时需要补写的时刻：只在内存里比已落盘的更新时才有值。
    pub fn pending(&self) -> Option<i64> {
        match (self.latest_ms, self.persisted_ms) {
            (Some(latest), Some(done)) if latest > done => Some(latest),
            (Some(latest), None) => Some(latest),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Receipt {
    New,
    Duplicate,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Replayable {
    pub event_key: String,
    pub conversation: String,
    pub raw: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AdmittedReplayable {
    pub(crate) item: Replayable,
    pub(crate) received_ms: i64,
    pub(crate) admission: Option<crate::social_state::Admission>,
}

fn decode_admission(
    mode: Option<String>,
    preset: Option<String>,
    revision: Option<String>,
    reset_epoch: Option<String>,
    reset_count: Option<i64>,
    learning_revision: Option<i64>,
) -> rusqlite::Result<Option<crate::social_state::Admission>> {
    let Some(mode_raw) = mode else {
        return Ok(None);
    };
    let parsed_mode = crate::config::Mode::parse(&mode_raw).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            5,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid admission_mode",
            )),
        )
    })?;
    let count = u64::try_from(reset_count.unwrap_or(0)).map_err(|_| {
        rusqlite::Error::InvalidColumnType(
            9,
            "admission_reset_count".into(),
            rusqlite::types::Type::Integer,
        )
    })?;
    Ok(Some(crate::social_state::Admission {
        mode: crate::social_state::ModeStamp::new(
            parsed_mode,
            preset.unwrap_or_default(),
            revision.unwrap_or_default(),
        ),
        reset_epoch: reset_epoch.unwrap_or_default(),
        reset_count: count,
        learning_revision,
    }))
}

/// Content-free metadata for the startup owner notice; raw event text never leaves the journal.
#[derive(Debug)]
pub struct InterruptedNotice {
    pub event_key: String,
    pub conversation: String,
    pub event_ms: i64,
    pub received_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GapStatus {
    /// 已创建、尚未有补收结果。
    Open,
    /// 窗口内的历史已全部确认补齐，唯一会关闭缺口的状态。
    Recovered,
    /// 无法确定是否补齐（请求失败、历史不完整、翻页上限等）。
    Unknown,
    /// 明确不能补收（网关不支持或拒绝、该会话没有已验证的历史能力）。
    Unrecovered,
}

impl GapStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            GapStatus::Open => "open",
            GapStatus::Recovered => "recovered",
            GapStatus::Unknown => "unknown",
            GapStatus::Unrecovered => "unrecovered",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gap {
    pub id: i64,
    pub conversation: String,
    pub from_ms: i64,
    pub to_ms: i64,
    pub status: String,
    pub reason: String,
    pub detail: String,
    pub recovered: i64,
    pub opened_ms: i64,
    pub updated_ms: i64,
    pub attempts: i64,
    pub next_retry_ms: i64,
    /// Confirmed owner delivery time; zero includes pending and unknown outcomes.
    pub notified_ms: i64,
    /// Durable owner notice state, independent of history recovery status.
    pub notice_state: String,
}

impl Gap {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "conversation": self.conversation,
            "fromMs": self.from_ms,
            "toMs": self.to_ms,
            "status": self.status,
            "reason": self.reason,
            "detail": self.detail,
            "recoveredCount": self.recovered,
            "openedMs": self.opened_ms,
            "updatedMs": self.updated_ms,
            "attempts": self.attempts,
            "nextRetryMs": self.next_retry_ms,
            "notifiedMs": self.notified_ms,
            "noticeState": self.notice_state,
        })
    }
}

fn table_columns(conn: &Connection, table: &str) -> Result<Vec<String>, String> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})")).map_err(db_err)?;
    let names = stmt.query_map([], |row| row.get::<_, String>(1)).map_err(db_err)?;
    names.collect::<Result<Vec<_>, _>>().map_err(db_err)
}

#[cfg(test)]
struct NotifyOnDrop(Arc<tokio::sync::Notify>);

#[cfg(test)]
impl Drop for NotifyOnDrop {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

pub struct Journal {
    conn: Connection,
    #[cfg(test)]
    _drop_notify: NotifyOnDrop,
}

fn boundary_connection(context: &RuntimeContext, flags: OpenFlags) -> Result<Option<Connection>, String> {
    const ERROR: &str = "inbound history boundary unavailable";
    let path = context
        .resolve_path(RuntimeArea::Data, DB_NAME, PathIntent::WriteFile)
        .map_err(|_| ERROR)?;
    if !path.try_exists().map_err(|_| ERROR)? {
        return Ok(None);
    }
    for name in ["inbound.db-wal", "inbound.db-shm", "inbound.db-journal"] {
        context
            .resolve_path(RuntimeArea::Data, name, PathIntent::WriteFile)
            .map_err(|_| ERROR)?;
    }
    let conn = Connection::open_with_flags(path, flags | OpenFlags::SQLITE_OPEN_NOFOLLOW)
        .map_err(|_| ERROR)?;
    conn.busy_timeout(Duration::ZERO).map_err(|_| ERROR)?;
    Ok(Some(conn))
}

fn journal_id(db: &Connection) -> Result<Option<String>, String> {
    // One snapshot also on ordinary opens racing initial migration.
    let fields: (Option<String>, Option<String>) = db.query_row(
        "SELECT (SELECT CAST(value AS TEXT) FROM inbound_meta WHERE key='journal_id_version'),
                (SELECT CAST(value AS TEXT) FROM inbound_meta WHERE key='journal_id')",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ).map_err(|_| INVALID_RESET)?;
    match fields {
        (None, None) => Ok(None),
        (Some(version), Some(id)) if version == "1"
            && id.strip_prefix("journal-").is_some_and(|hex| crate::console_auth::decode_digest::<12>(hex).is_some()) =>
        {
            Ok(Some(id))
        }
        _ => Err(INVALID_RESET.into()),
    }
}

// A byte-for-byte copy carries the same internal ID. Verify the single-link
// file separately, including when a legacy journal has no internal ID yet.
fn journal_file_id(path: &std::path::Path) -> Result<String, String> {
    #[cfg(unix)]
    let identity = {
        use std::os::unix::fs::MetadataExt;
        // Closing an extra descriptor can release this process's SQLite locks.
        let meta = std::fs::symlink_metadata(path).map_err(|_| INVALID_RESET)?;
        if !meta.is_file() || meta.nlink() != 1 {
            return Err(INVALID_RESET.into());
        }
        format!("unix:{}:{}", meta.dev(), meta.ino())
    };
    #[cfg(windows)]
    let identity = {
        let file = crate::guarded_fs::open_protected_file(path).map_err(|_| INVALID_RESET)?
            .ok_or(INVALID_RESET)?;
        let (volume, id) = crate::guarded_file::file_identity(&file).map_err(|_| INVALID_RESET)?;
        format!("win:{volume}:{id}")
    };
    Ok(format!("file-{:x}", Sha256::digest(identity)))
}

// A new database cannot inherit any sidecar. For an existing database,
// SQLite may use only ordinary single-link siblings inside the selected root.
fn reset_sidecars(path: &std::path::Path, existing: bool) -> Result<(), String> {
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        let sidecar = std::path::Path::new(&name);
        match std::fs::symlink_metadata(sidecar) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Ok(_) if existing => { journal_file_id(sidecar)?; }
            _ => return Err(INVALID_RESET.into()),
        }
    }
    Ok(())
}

pub(crate) fn global_reset_boundary(context: &RuntimeContext) -> Result<(i64, String, Option<String>), String> {
    let path = context.resolve_path(RuntimeArea::Data, DB_NAME, PathIntent::ReadOptionalFile)
        .map_err(|_| INVALID_RESET)?;
    if !path.try_exists().map_err(|_| INVALID_RESET)? {
        reset_sidecars(&path, false)?;
        return Ok((0, "absent".into(), None));
    }
    reset_sidecars(&path, true)?;
    let file = journal_file_id(&path)?;
    let conn = boundary_connection(context, OpenFlags::SQLITE_OPEN_READ_ONLY)?.ok_or(INVALID_RESET)?;
    let tx = conn.unchecked_transaction().map_err(|_| INVALID_RESET)?;
    let cutoff = receipt_sequence(&tx)?;
    let (id, _) = reset_metadata(&tx)?;
    if journal_file_id(&path)? != file {
        return Err(INVALID_RESET.into());
    }
    Ok(match id {
        Some(id) => (cutoff, id, Some(file)),
        None => (cutoff, file, None),
    })
}

#[cfg(test)]
pub(crate) fn global_reset_cutoff(context: &RuntimeContext) -> Result<i64, String> {
    global_reset_boundary(context).map(|(cutoff, _, _)| cutoff)
}

// Inspect SQLite's own metadata before permitting migration. A view with
// matching column names cannot provide the journal's allocation or dedup rules.
fn journal_table(db: &Connection, name: &str) -> Result<bool, String> {
    let regular = db.query_row(
        "SELECT type='table' AND rootpage>0 FROM main.sqlite_schema
         WHERE name=?1 COLLATE NOCASE AND type IN ('table','view')",
        [name],
        |row| row.get::<_, bool>(0),
    ).optional().map_err(|_| INVALID_RESET)?;
    match regular {
        Some(false) => Err(INVALID_RESET.into()),
        other => Ok(other.is_some()),
    }
}

fn journal_key(db: &Connection, table: &str, key: &str) -> Result<bool, String> {
    db.query_row(
        "SELECT EXISTS (
             SELECT 1 FROM pragma_index_list(?1) AS idx
             JOIN pragma_index_info(idx.name) AS col
             WHERE idx.[unique]=1 AND idx.partial=0
             GROUP BY idx.name HAVING COUNT(*)=1 AND MIN(col.name)=?2 COLLATE NOCASE
         )",
        params![table, key],
        |row| row.get(0),
    ).map_err(|_| INVALID_RESET.into())
}

fn check_event_table(db: &Connection) -> Result<(), String> {
    const TABLE: &str = "inbound_events";
    if !journal_table(db, TABLE)? || !journal_key(db, TABLE, "event_key")? {
        return Err(INVALID_RESET.into());
    }
    // Only the original eight columns are mandatory. Later media and
    // admission columns can be absent until ordinary schema migration.
    let required = [
        "seq", "event_key", "conversation", "origin", "stage", "received_ms", "updated_ms", "raw",
    ];
    for name in required {
        let (kind, _, non_null, primary, auto) = db.column_metadata(Some("main"), TABLE, name)
            .map_err(|_| INVALID_RESET)?;
        let expected = match name {
            "seq" | "received_ms" | "updated_ms" => "INTEGER",
            _ => "TEXT",
        };
        if !kind.is_some_and(|s| s.as_bytes().eq_ignore_ascii_case(expected.as_bytes()))
            || (name == "seq" && !(primary && auto))
            || (name != "seq" && !non_null)
        {
            return Err(INVALID_RESET.into());
        }
    }
    Ok(())
}

// Retention can remove the newest finished event. AUTOINCREMENT retains the
// last allocated sequence, even when there are no longer any visible rows.
fn receipt_sequence(db: &Connection) -> Result<i64, String> {
    check_event_table(db)?;
    let (count, allocated, retained, invalid): (i64, Option<i64>, i64, bool) = db
        .query_row(
            "SELECT COUNT(*), MAX(seq), (SELECT COALESCE(MAX(seq),0) FROM inbound_events),
                    EXISTS(SELECT 1 FROM inbound_events WHERE seq<=0)
             FROM sqlite_sequence WHERE name='inbound_events'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .map_err(|_| INVALID_RESET)?;
    if invalid {
        return Err(INVALID_RESET.into());
    }
    match (count, allocated) {
        (0, None) if retained == 0 => Ok(0),
        (1, Some(seq)) if seq >= retained && seq >= 0 => Ok(seq),
        _ => Err(INVALID_RESET.into()),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResetCutoff<'a> {
    Bound(i64, &'a str, Option<&'a str>),
    FirstUse(&'a str),
    Sequence(i64),
    ReceivedAt(i64),
}

impl ResetCutoff<'_> {
    fn receipt(self) -> ResetCutoff<'static> {
        match self {
            Self::Bound(n, ..) | Self::Sequence(n) => ResetCutoff::Sequence(n),
            Self::FirstUse(_) => ResetCutoff::Sequence(0),
            Self::ReceivedAt(at) => ResetCutoff::ReceivedAt(at),
        }
    }

    fn verify_path(self, path: &std::path::Path) -> Result<(), String> {
        let expected = match self {
            // Older tagged markers have only the internal ID. Keep checking
            // the link count even when there is no original file ID to compare.
            Self::Bound(_, id, file) => file.or_else(|| id.starts_with("file-").then_some(id)),
            _ => None,
        };
        let actual = journal_file_id(path)?;
        if expected.is_some_and(|file| file != actual) {
            return Err(INVALID_RESET.into());
        }
        reset_sidecars(path, true)
    }

    fn verify(self, db: &Connection) -> Result<Option<ResetReceipt>, String> {
        let path: String = db.query_row(
            "SELECT file FROM pragma_database_list WHERE name='main'", [], |row| row.get(0),
        ).map_err(|_| INVALID_RESET)?;
        self.verify_path(std::path::Path::new(&path))?;
        let (id, receipt) = reset_metadata(db)?;
        if let Self::Bound(_, expected, _) = self {
            if !expected.starts_with("file-") && id.as_deref() != Some(expected) {
                return Err(INVALID_RESET.into());
            }
        }
        // All formats require a coherent allocator. A legacy receipt time
        // supplies no sequence floor and still selects events by received_ms.
        let allocated = receipt_sequence(db)?;
        if matches!(self.receipt(), Self::Sequence(required) if required < 0 || allocated < required) {
            return Err(INVALID_RESET.into());
        }
        Ok(receipt)
    }

    fn verify_pending(self, db: &Connection, epoch: &str, seq: i64) -> Result<(), String> {
        if let Some(prior) = self.verify(db)? {
            if prior.seq > seq
                || (prior.seq == seq) != (prior.epoch == epoch)
                || (prior.seq == seq && prior.cutoff.is_some_and(|c| c != self.receipt()))
            {
                return Err(INVALID_RESET.into());
            }
        }
        Ok(())
    }

    fn verify_committed(self, db: &Connection, epoch: &str, seq: i64) -> Result<(), String> {
        match self.verify(db)? {
            Some(r) if r.seq == seq && r.epoch == epoch && r.cutoff == Some(self.receipt()) => Ok(()),
            _ => Err(INVALID_RESET.into()),
        }
    }
}

const RESET_SEQ: &str = "last_global_reset_seq";
const RESET_EPOCH: &str = "last_global_reset_epoch";
const RESET_THROUGH: &str = "last_global_reset_unstamped_through";
const RESET_AT: &str = "last_global_reset_unstamped_at";
const INVALID_RESET: &str = "inbound reset evidence unavailable";

#[cfg(test)]
thread_local! {
    pub(crate) static BEFORE_RESET_JOURNAL_CREATE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    pub(crate) static BEFORE_RESET_JOURNAL_COMMIT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

struct ResetReceipt {
    seq: i64,
    epoch: String,
    cutoff: Option<ResetCutoff<'static>>,
}

// A pre-upgrade journal can lack this table. A present table must support
// unambiguous keys, the identity pair and any previous reset receipt.
fn reset_metadata(db: &Connection) -> Result<(Option<String>, Option<ResetReceipt>), String> {
    const TABLE: &str = "inbound_meta";
    if !journal_table(db, TABLE)? {
        return Ok((None, None));
    }
    let (key, _, _, primary, _) = db.column_metadata(Some("main"), TABLE, "key")
        .map_err(|_| INVALID_RESET)?;
    let (value, _, non_null, _, _) = db.column_metadata(Some("main"), TABLE, "value")
        .map_err(|_| INVALID_RESET)?;
    if !primary || !non_null || !journal_key(db, TABLE, "key")?
        || !key.is_some_and(|s| s.as_bytes().eq_ignore_ascii_case(b"TEXT"))
        || !value.is_some_and(|s| s.as_bytes().eq_ignore_ascii_case(b"INTEGER")
            || s.as_bytes().eq_ignore_ascii_case(b"TEXT"))
    {
        return Err(INVALID_RESET.into());
    }
    Ok((journal_id(db)?, reset_receipt(db)?))
}

fn reset_receipt(db: &Connection) -> Result<Option<ResetReceipt>, String> {
    // Existing journals have INTEGER or TEXT affinity. Convert to text first
    // and parse strictly: SQLite's numeric casts accept malformed prefixes.
    let get = |key: &str| {
        db.query_row("SELECT CAST(value AS TEXT) FROM inbound_meta WHERE key=?1", [key], |row| {
            row.get::<_, String>(0)
        }).optional().map_err(|_| INVALID_RESET)
    };
    let number = |raw: String| {
        raw.parse::<i64>().ok().filter(|n| *n >= 0 && n.to_string() == raw).ok_or(INVALID_RESET)
    };
    let cutoff = match (get(RESET_THROUGH)?, get(RESET_AT)?) {
        (Some(seq), None) => Some(ResetCutoff::Sequence(number(seq)?)),
        (None, Some(at)) => Some(ResetCutoff::ReceivedAt(number(at)?)),
        (None, None) => None, // pre-cutoff journal
        _ => return Err(INVALID_RESET.into()),
    };
    match (get(RESET_SEQ)?, get(RESET_EPOCH)?) {
        (None, None) if cutoff.is_none() => Ok(None),
        (Some(seq), Some(epoch)) if !epoch.trim().is_empty() => {
            let seq = number(seq)?;
            if seq == 0 || cutoff == Some(ResetCutoff::ReceivedAt(0)) {
                return Err(INVALID_RESET.into());
            }
            Ok(Some(ResetReceipt { seq, epoch, cutoff }))
        }
        _ => Err(INVALID_RESET.into()),
    }
}

pub(crate) fn verify_reset_receipt(
    context: &RuntimeContext,
    epoch: &str,
    seq: i64,
    cutoff: ResetCutoff<'_>,
) -> Result<(), String> {
    let path = context.resolve_path(RuntimeArea::Data, DB_NAME, PathIntent::ReadFile)
        .map_err(|_| INVALID_RESET)?;
    cutoff.verify_path(&path)?;
    let db = boundary_connection(context, OpenFlags::SQLITE_OPEN_READ_ONLY)?.ok_or(INVALID_RESET)?;
    let tx = db.unchecked_transaction().map_err(|_| INVALID_RESET)?;
    cutoff.verify_committed(&tx, epoch, seq)
}

/// Snapshot the in-flight, live admissions at an explicit history cutover. Admission
/// takes the social gate after journaling, so any later arrival belongs to the new
/// generation. Do not mutate the journal or wait here for its normal writer.
pub(crate) fn pending_for_clear(
    context: &RuntimeContext,
    key: &str,
) -> Result<Vec<String>, String> {
    const ERROR: &str = "inbound history boundary unavailable";
    let Some(mut conn) = boundary_connection(context, OpenFlags::SQLITE_OPEN_READ_WRITE)? else {
        return Ok(Vec::new());
    };
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|_| ERROR)?;
    let mut stmt = tx
        .prepare(
            "SELECT event_key FROM inbound_events WHERE conversation=?1 AND origin='live'
         AND stage IN ('received','processing','interrupted')",
        )
        .map_err(|_| ERROR)?;
    let rows = stmt.query_map([key], |r| r.get(0)).map_err(|_| ERROR)?;
    rows.collect::<rusqlite::Result<_>>()
        .map_err(|_| ERROR.to_string())
}

impl Journal {
    /// 打开选定运行目录下的入站库。失败必须阻止启动：没有持久化就不能声称已确认接收。
    pub fn open(context: &RuntimeContext) -> Result<Self, String> {
        Self::open_with_timeout(context, DEFAULT_BUSY_TIMEOUT)
    }

    pub(crate) fn open_for_global_reset(
        context: &RuntimeContext,
        epoch: &str,
        seq: i64,
        cutoff: ResetCutoff<'_>,
    ) -> Result<Self, String> {
        let required = match cutoff {
            ResetCutoff::Bound(..) => true,
            ResetCutoff::Sequence(n) => n > 0,
            ResetCutoff::FirstUse(_) | ResetCutoff::ReceivedAt(_) => false,
        };
        let path = context.resolve_path(RuntimeArea::Data, DB_NAME, PathIntent::ReadOptionalFile)
            .map_err(|_| INVALID_RESET)?;
        let created = if !required && !path.try_exists().map_err(|_| INVALID_RESET)? {
            Some(Self::publish_reset_journal(context, &path)?)
        } else {
            None
        };
        cutoff.verify_path(&path)?;
        let conn = boundary_connection(context, OpenFlags::SQLITE_OPEN_READ_WRITE)?
            .ok_or(INVALID_RESET)?;
        // Check all the old evidence in a single snapshot on the selected
        // handle before initialization can install tables or a journal ID.
        {
            let tx = conn.unchecked_transaction().map_err(|_| INVALID_RESET)?;
            cutoff.verify_pending(&tx, epoch, seq)?;
            if let Some((file, id)) = created {
                if journal_file_id(&path)? != file || journal_id(&tx)? != Some(id) {
                    return Err(INVALID_RESET.into());
                }
            }
            tx.commit().map_err(|_| INVALID_RESET)?;
        }
        Self::init(conn, Duration::ZERO)
    }

    // Build a complete journal outside the destination. A crash before
    // publication leaves the destination absent, so recovery can retry without
    // ever adopting an empty or partially initialized file from another owner.
    fn publish_reset_journal(
        context: &RuntimeContext,
        path: &std::path::Path,
    ) -> Result<(String, String), String> {
        reset_sidecars(path, false)?;
        let stage = crate::guarded_file::stage_once(path, &mut std::io::empty())
            .map_err(|error| error.to_string())?;
        let file = journal_file_id(stage.temp())?;
        reset_sidecars(stage.temp(), false)?;
        let conn = Connection::open_with_flags(
            stage.temp(),
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        ).map_err(|_| INVALID_RESET)?;
        let journal = Self::init(conn, Duration::ZERO)?;
        let id = journal_id(&journal.conn)?.ok_or(INVALID_RESET)?;
        let checkpoint: (i64, i64, i64) = journal.conn.query_one(
            "PRAGMA wal_checkpoint(TRUNCATE)", [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).map_err(|_| INVALID_RESET)?;
        if checkpoint != (0, 0, 0) {
            return Err(INVALID_RESET.into());
        }
        journal.conn.close().map_err(|_| INVALID_RESET)?;
        #[cfg(test)]
        if let Some(hook) = BEFORE_RESET_JOURNAL_CREATE.take() {
            hook();
        }
        stage.publish_new_once(|candidate, target| {
            let selected = context.resolve_path(RuntimeArea::Data, DB_NAME, PathIntent::WriteFile)
                .map_err(|_| INVALID_RESET)?;
            if selected != target || journal_file_id(candidate)? != file {
                return Err(INVALID_RESET.into());
            }
            reset_sidecars(candidate, false)?;
            reset_sidecars(target, false)
        }).map_err(|error| error.to_string())?;
        Ok((file, id))
    }

    fn open_with_timeout(context: &RuntimeContext, timeout: Duration) -> Result<Self, String> {
        let path = context
            .resolve_path(RuntimeArea::Data, DB_NAME, PathIntent::WriteFile)
            .map_err(|e| format!("入站数据库路径不可用：{e}"))?;
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NOFOLLOW;
        let conn = Connection::open_with_flags(&path, flags)
            .map_err(|e| format!("打不开入站数据库：{e}"))?;
        Self::init(conn, timeout)
    }

    #[cfg(test)]
    pub fn open_at(path: &Path) -> Result<Self, String> {
        let conn = Connection::open(path).map_err(|e| format!("打不开入站数据库：{e}"))?;
        Self::init(conn, DEFAULT_BUSY_TIMEOUT)
    }

    fn init(conn: Connection, timeout: Duration) -> Result<Self, String> {
        conn.busy_timeout(timeout).map_err(db_err)?;
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;")
            .map_err(db_err)?;
        conn.execute_batch(SCHEMA).map_err(db_err)?;
        // A version without its ID (or vice versa) is damaged evidence.
        // Recheck under the writer so concurrent first opens mint only one ID.
        if journal_id(&conn)?.is_none() {
            let tx = rusqlite::Transaction::new_unchecked(&conn, rusqlite::TransactionBehavior::Immediate)
                .map_err(db_err)?;
            if journal_id(&tx)?.is_none() {
                tx.execute(
                    "INSERT INTO inbound_meta(key,value) VALUES('journal_id_version',1),('journal_id',?1)",
                    [crate::turn_ledger::mint_id("journal-")],
                ).map_err(db_err)?;
            }
            tx.commit().map_err(db_err)?;
        }
        let event_migrations = [
            ("transcript", "TEXT"),
            ("emotion", "TEXT"),
            ("events", "TEXT"),
            ("admission_mode", "TEXT"),
            ("admission_preset", "TEXT"),
            ("admission_revision", "TEXT"),
            ("admission_reset_epoch", "TEXT"),
            ("admission_reset_count", "INTEGER"),
            ("admission_learning_revision", "INTEGER"),
            ("suppress_legacy_media", "INTEGER NOT NULL DEFAULT 0"),
        ];
        let event_columns = table_columns(&conn, "inbound_events")?;
        if event_migrations
            .iter()
            .any(|(column, _)| !event_columns.iter().any(|name| name == column))
        {
            let tx = rusqlite::Transaction::new_unchecked(&conn, rusqlite::TransactionBehavior::Immediate).map_err(db_err)?;
            let event_columns = table_columns(&tx, "inbound_events")?;
            for (column, declaration) in event_migrations {
                if !event_columns.iter().any(|name| name == column) {
                    tx.execute_batch(&format!("ALTER TABLE inbound_events ADD COLUMN {column} {declaration};"))
                        .map_err(db_err)?;
                }
            }
            tx.commit().map_err(db_err)?;
        }
        let cache_migrations = [("emotion", "TEXT"), ("events", "TEXT")];
        let cache_columns = table_columns(&conn, "voice_transcript_cache")?;
        if cache_migrations
            .iter()
            .any(|(column, _)| !cache_columns.iter().any(|name| name == column))
        {
            let tx = rusqlite::Transaction::new_unchecked(&conn, rusqlite::TransactionBehavior::Immediate).map_err(db_err)?;
            let cache_columns = table_columns(&tx, "voice_transcript_cache")?;
            for (column, declaration) in cache_migrations {
                if !cache_columns.iter().any(|name| name == column) {
                    tx.execute_batch(&format!(
                        "ALTER TABLE voice_transcript_cache ADD COLUMN {column} {declaration};"
                    ))
                    .map_err(db_err)?;
                }
            }
            tx.commit().map_err(db_err)?;
        }
        let migrations = [
            ("attempts", "INTEGER NOT NULL DEFAULT 0"),
            ("next_retry_ms", "INTEGER NOT NULL DEFAULT 0"),
            ("notified_ms", "INTEGER NOT NULL DEFAULT 0"),
            ("notice_state", "TEXT NOT NULL DEFAULT 'pending'"),
        ];
        let private_gap_filter = "reason = 'private-history-unverified' AND status <> 'recovered'
                                  AND (status <> 'unrecovered' OR next_retry_ms <> 0)";
        // Ordinary console opens must remain readers once migration is complete.
        // Missing retry columns short-circuit the row check until they are added.
        let columns = table_columns(&conn, "inbound_gaps")?;
        if migrations.iter().any(|(column, _)| !columns.iter().any(|name| name == column))
            || conn.query_row(
                &format!("SELECT EXISTS(SELECT 1 FROM inbound_gaps WHERE {private_gap_filter})"),
                [], |row| row.get::<_, bool>(0),
            ).map_err(db_err)?
        {
            let tx = rusqlite::Transaction::new_unchecked(&conn, rusqlite::TransactionBehavior::Immediate).map_err(db_err)?;
            // Another opener may have migrated while we waited for the reservation.
            let columns = table_columns(&tx, "inbound_gaps")?;
            for (column, declaration) in migrations {
                if !columns.iter().any(|name| name == column) {
                    tx.execute_batch(&format!("ALTER TABLE inbound_gaps ADD COLUMN {column} {declaration};")).map_err(db_err)?;
                    // Historical windows have no new notice intent.
                    if column == "notice_state" {
                        tx.execute("UPDATE inbound_gaps SET notice_state = 'unknown'", []).map_err(db_err)?;
                    }
                }
            }
            // Preserve historical evidence/attempts while applying the terminal policy.
            tx.execute(
                &format!("UPDATE inbound_gaps SET status = 'unrecovered', next_retry_ms = 0 WHERE {private_gap_filter}"),
                [],
            ).map_err(db_err)?;
            tx.commit().map_err(db_err)?;
        }
        Ok(Self {
            conn,
            #[cfg(test)]
            _drop_notify: NotifyOnDrop(Arc::new(tokio::sync::Notify::new())),
        })
    }

    #[cfg(test)]
    pub fn drop_notify(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self._drop_notify.0)
    }

    fn record(
        &self,
        event_key: &str,
        conversation: &str,
        origin: &str,
        stage: &str,
        raw: &str,
        received_ms: i64,
        now: i64,
    ) -> Result<Receipt, String> {
        self.record_inner(
            event_key,
            conversation,
            origin,
            stage,
            raw,
            received_ms,
            now,
            None,
            false,
        )
        .map_err(JournalError::into_string)
    }

    fn record_inner(
        &self,
        event_key: &str,
        conversation: &str,
        origin: &str,
        stage: &str,
        raw: &str,
        received_ms: i64,
        now: i64,
        admission: Option<&crate::social_state::Admission>,
        suppress_legacy: bool,
    ) -> Result<Receipt, JournalError> {
        let tx = self.immediate_tx_inner()?;
        let (mode, preset, revision, reset_epoch, reset_count, learning_revision) = match admission {
            Some(adm) => (
                Some(adm.mode.mode.as_str()),
                Some(adm.mode.closed_agent_preset.as_str()),
                Some(adm.mode.revision()),
                Some(adm.reset_epoch.as_str()),
                Some(adm.reset_count as i64),
                adm.learning_revision,
            ),
            None => (None, None, None, None, None, Some(UNBOUND_LEARNING_DENIED)),
        };
        let changed = tx
            .execute(
                "INSERT OR IGNORE INTO inbound_events
                   (event_key, conversation, origin, stage, received_ms, updated_ms, raw,
                    admission_mode, admission_preset, admission_revision,
                    admission_reset_epoch, admission_reset_count, admission_learning_revision, suppress_legacy_media)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                params![
                    event_key,
                    conversation,
                    origin,
                    stage,
                    received_ms,
                    now,
                    raw,
                    mode,
                    preset,
                    revision,
                    reset_epoch,
                    reset_count,
                    learning_revision,
                    suppress_legacy,
                ],
            )
            .map_err(JournalError::from_sqlite)?;
        let receipt = if changed == 1 {
            Receipt::New
        } else {
            tx.execute(
                "INSERT INTO inbound_meta (key, value) VALUES (?1, 1)
                 ON CONFLICT(key) DO UPDATE SET value = value + 1",
                params!["duplicates"],
            )
            .map_err(JournalError::from_sqlite)?;
            Receipt::Duplicate
        };
        tx.commit().map_err(JournalError::from_sqlite)?;
        Ok(receipt)
    }

    /// 实时事件：保存为 `received`。调用方必须在保存成功后才进入唤醒。
    #[cfg(test)]
    pub fn record_received(
        &self,
        event_key: &str,
        conversation: &str,
        raw: &str,
        now: i64,
    ) -> Result<Receipt, String> {
        self.record(event_key, conversation, "live", "received", raw, now, now)
    }

    #[cfg(test)]
    pub(crate) fn record_received_with_admission_sync(
        &self,
        event_key: &str,
        conversation: &str,
        raw: &str,
        now: i64,
        admission: Option<&crate::social_state::Admission>,
    ) -> Result<Receipt, String> {
        self.record_inner(
            event_key,
            conversation,
            "live",
            "received",
            raw,
            now,
            now,
            admission,
            false,
        )
        .map_err(JournalError::into_string)
    }

    /// 补收的历史消息：保存为 `backfilled`，不唤醒。
    pub fn record_backfilled(
        &self,
        event_key: &str,
        conversation: &str,
        raw: &str,
        message_ms: i64,
        now: i64,
    ) -> Result<Receipt, String> {
        self.record(event_key, conversation, "backfill", "backfilled", raw, message_ms, now)
    }

    /// 唤醒已触发：`received` → `processing`。只推进仍在 `received` 的事件。
    #[cfg(test)]
    pub fn mark_processing(&self, keys: &[String], now: i64) -> Result<(), String> {
        self.transition(keys, now, "received", "processing")
    }

    /// A mode writer holds the social and transport gates. Reserve the inbox last,
    /// without waiting, before retiring any token. Later arrivals belong to the new mode.
    pub(crate) fn publish_mode_change(
        context: &RuntimeContext,
        now: i64,
        publish: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        let journal = Self::open_with_timeout(context, Duration::ZERO)?;
        let tx = journal.immediate_tx()?;
        tx.execute(
            "UPDATE inbound_events SET stage = 'handled', updated_ms = ?1
             WHERE stage = 'received' AND origin = 'live'",
            [now],
        )
        .map_err(db_err)?;
        publish()?;
        tx.commit().map_err(db_err)
    }

    /// 回合结束或事件不产生工作：`received`/`processing` → `handled`。
    #[cfg(test)]
    pub fn mark_handled(&self, keys: &[String], now: i64) -> Result<(), String> {
        self.mark_handled_inner(keys, now)
            .map_err(JournalError::into_string)
    }

    fn mark_handled_inner(&self, keys: &[String], now: i64) -> Result<(), JournalError> {
        let tx = self.immediate_tx_inner()?;
        for key in keys {
            tx.execute(
                "UPDATE inbound_events SET stage = 'handled', updated_ms = ?1
                 WHERE event_key = ?2 AND stage IN ('received', 'processing')",
                params![now, key],
            )
            .map_err(JournalError::from_sqlite)?;
        }
        tx.commit().map_err(JournalError::from_sqlite)
    }

    #[cfg(test)]
    fn transition(&self, keys: &[String], now: i64, from: &str, to: &str) -> Result<(), String> {
        self.transition_inner(keys, now, from, to)
            .map_err(JournalError::into_string)
    }

    fn transition_inner(
        &self,
        keys: &[String],
        now: i64,
        from: &str,
        to: &str,
    ) -> Result<(), JournalError> {
        let tx = self.immediate_tx_inner()?;
        for key in keys {
            tx.execute(
                "UPDATE inbound_events SET stage = ?1, updated_ms = ?2
                 WHERE event_key = ?3 AND stage = ?4",
                params![to, now, key, from],
            )
            .map_err(JournalError::from_sqlite)?;
        }
        tx.commit().map_err(JournalError::from_sqlite)
    }

    /// 仍需重放的实时事件（`received`），按保存顺序。
    #[cfg(test)]
    pub fn replayable(&self) -> Result<Vec<Replayable>, String> {
        self.replayable_with_seq()
            .map(|rows| rows.into_iter().map(|(_, item)| item).collect())
    }

    /// 仍需重放的实时事件及库内严格递增序号（`received`），按保存顺序。
    #[cfg(test)]
    pub fn replayable_with_seq(&self) -> Result<Vec<(i64, Replayable)>, String> {
        self.replayable_with_seq_inner()
            .map_err(JournalError::into_string)
    }

    #[cfg(test)]
    fn replayable_with_seq_inner(&self) -> Result<Vec<(i64, Replayable)>, JournalError> {
        Ok(self
            .admitted_replayable_with_seq_inner()?
            .into_iter()
            .map(|(seq, ev)| (seq, ev.item))
            .collect())
    }

    fn admitted_replayable_with_seq_inner(&self) -> Result<Vec<(i64, AdmittedReplayable)>, JournalError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT seq, event_key, conversation, raw, received_ms,
                        admission_mode, admission_preset, admission_revision,
                        admission_reset_epoch, admission_reset_count, admission_learning_revision
                 FROM inbound_events
                 WHERE stage = 'received' AND origin = 'live' ORDER BY seq",
            )
            .map_err(JournalError::from_sqlite)?;
        let rows = stmt
            .query_map([], |row| {
                let item = Replayable {
                    event_key: row.get(1)?,
                    conversation: row.get(2)?,
                    raw: row.get(3)?,
                };
                let received_ms: i64 = row.get(4)?;
                let admission = decode_admission(
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, Option<String>>(8)?,
                    row.get::<_, Option<i64>>(9)?,
                    row.get::<_, Option<i64>>(10)?,
                )?;
                Ok((row.get(0)?, AdmittedReplayable { item, received_ms, admission }))
            })
            .map_err(JournalError::from_sqlite)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(JournalError::from_sqlite)
    }

    /// 启动时调用：仍为 `processing` 的事件状态未知，改为 `interrupted` 并返回其键。
    /// 不会重新放入唤醒，避免整轮重提交。
    #[cfg(test)]
    pub fn recover_interrupted(&self, now: i64) -> Result<Vec<String>, String> {
        self.recover_interrupted_inner(now)
            .map_err(JournalError::into_string)
    }

    fn recover_interrupted_inner(&self, now: i64) -> Result<Vec<String>, JournalError> {
        // Reserve before reading so SQLite can wait for a competing writer.
        let tx = self.immediate_tx_inner()?;
        let keys = {
            let mut stmt = tx
                .prepare("SELECT event_key FROM inbound_events WHERE stage = 'processing' ORDER BY seq")
                .map_err(JournalError::from_sqlite)?;
            let rows = stmt
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(JournalError::from_sqlite)?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(JournalError::from_sqlite)?
        };
        tx.execute(
            "UPDATE inbound_events SET stage = 'interrupted', updated_ms = ?1 WHERE stage = 'processing'",
            params![now],
        )
        .map_err(JournalError::from_sqlite)?;
        tx.commit().map_err(JournalError::from_sqlite)?;
        Ok(keys)
    }

    /// 崩溃留下的 `interrupted` 事件（旧的在前）。回合恢复（ticket 10）据此核对，不在此重提。
    pub(crate) fn admitted_interrupted_events(&self) -> Result<Vec<AdmittedReplayable>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT event_key, conversation, raw, received_ms,
                        admission_mode, admission_preset, admission_revision,
                        admission_reset_epoch, admission_reset_count, admission_learning_revision
                 FROM inbound_events
                 WHERE stage = 'interrupted' ORDER BY seq",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| {
                let item = Replayable {
                    event_key: row.get(0)?,
                    conversation: row.get(1)?,
                    raw: row.get(2)?,
                };
                let received_ms: i64 = row.get(3)?;
                let admission = decode_admission(
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, Option<i64>>(8)?,
                    row.get::<_, Option<i64>>(9)?,
                )?;
                Ok(AdmittedReplayable { item, received_ms, admission })
            })
            .map_err(db_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(db_err)
    }

    pub fn interrupted_notice_details(
        &self,
        keys: &[String],
    ) -> Result<Vec<InterruptedNotice>, String> {
        let mut notices = Vec::new();
        let mut statement = self.conn.prepare(
            "SELECT conversation, received_ms, raw FROM inbound_events WHERE event_key = ?1 AND stage = 'interrupted'"
        ).map_err(db_err)?;
        for key in keys {
            let row = statement
                .query_row(params![key], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })
                .optional()
                .map_err(db_err)?;
            if let Some((conversation, received_ms, raw)) = row {
                let event_ms = serde_json::from_str::<Value>(&raw)
                    .ok()
                    .and_then(|event| event.get("time").and_then(Value::as_i64))
                    .filter(|seconds| *seconds > 0)
                    .and_then(|seconds| seconds.checked_mul(1000))
                    .unwrap_or(received_ms);
                notices.push(InterruptedNotice {
                    event_key: key.clone(),
                    conversation,
                    event_ms,
                    received_ms,
                });
            }
        }
        Ok(notices)
    }

    /// 事件最近一次改变阶段的时刻（毫秒）。
    pub fn updated_ms_of(&self, event_key: &str) -> Result<Option<i64>, String> {
        self.conn
            .query_row(
                "SELECT updated_ms FROM inbound_events WHERE event_key = ?1",
                params![event_key],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)
    }

    /// 按键取事件原文（回合恢复把暂缓的事件交回重处理时用）。
    pub fn events_by_keys(&self, keys: &[String]) -> Result<Vec<Replayable>, String> {
        let mut out = Vec::new();
        for key in keys {
            let found = self
                .conn
                .query_row(
                    "SELECT event_key, conversation, raw FROM inbound_events WHERE event_key = ?1",
                    params![key],
                    |row| Ok(Replayable { event_key: row.get(0)?, conversation: row.get(1)?, raw: row.get(2)? }),
                )
                .optional()
                .map_err(db_err)?;
            out.extend(found);
        }
        Ok(out)
    }

    /// 回合恢复核对完成后的去向：`handled`（已完成/取消/失效，不再处理）或 `received`
    /// （明确未执行且仍有效，交回重放）。只动 `interrupted`，以及被暂缓后已标 `handled` 的事件
    /// 交回时的 `handled`；其它阶段原样保留。
    pub fn settle_events(&self, keys: &[String], to: &str, now: i64) -> Result<(), String> {
        self.settle_events_inner(keys, to, now)
            .map_err(JournalError::into_string)
    }

    pub(crate) fn settle_for_global_reset(
        &self,
        epoch: &str,
        seq: i64,
        cutoff: ResetCutoff<'_>,
        now: i64,
    ) -> Result<(), String> {
        let tx = self.immediate_tx()?;
        cutoff.verify_pending(&tx, epoch, seq)?;
        let (key, value, obsolete, prior_epoch) = match cutoff {
            ResetCutoff::Bound(n, ..) | ResetCutoff::Sequence(n) => (RESET_THROUGH, n, RESET_AT, None),
            ResetCutoff::FirstUse(prior) => (RESET_THROUGH, 0, RESET_AT, Some(prior)),
            ResetCutoff::ReceivedAt(at) => (RESET_AT, at, RESET_THROUGH, None),
        };
        // decode_admission uses mode presence, even when the first epoch is "".
        // On first use only the previous root proves a delayed admission is
        // obsolete. An unstamped input has no such evidence at cutoff zero.
        tx.execute(
            "UPDATE inbound_events SET stage='handled', updated_ms=?1
             WHERE stage IN ('received','processing','interrupted') AND (
                 (admission_mode IS NOT NULL AND COALESCE(admission_reset_epoch,'') <> ?2
                  AND (?5 IS NULL OR COALESCE(admission_reset_epoch,'') = ?5))
                 OR (admission_mode IS NULL AND ?5 IS NULL AND (CASE WHEN ?3 THEN seq ELSE received_ms END) <= ?4)
             )",
            params![now, epoch, key == RESET_THROUGH, value, prior_epoch],
        ).map_err(db_err)?;
        tx.execute("DELETE FROM inbound_meta WHERE key=?1", [obsolete]).map_err(db_err)?;
        for (name, value) in [
            (RESET_SEQ, seq.to_string()),
            (RESET_EPOCH, epoch.to_owned()),
            (key, value.to_string()),
        ] {
            tx.execute(
                "INSERT INTO inbound_meta(key,value) VALUES(?1,?2)
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params![name, value],
            ).map_err(db_err)?;
        }
        #[cfg(test)]
        if let Some(hook) = BEFORE_RESET_JOURNAL_COMMIT.take() {
            hook();
        }
        cutoff.verify_committed(&tx, epoch, seq)?;
        tx.commit().map_err(db_err)
    }

    fn admissions_for_keys_inner(
        &self,
        keys: &[String],
    ) -> Result<Vec<(String, i64, Option<crate::social_state::Admission>)>, JournalError> {
        let mut out = Vec::with_capacity(keys.len());
        let mut stmt = self
            .conn
            .prepare(
                "SELECT received_ms, admission_mode, admission_preset, admission_revision,
                        admission_reset_epoch, admission_reset_count, admission_learning_revision
                 FROM inbound_events WHERE event_key = ?1",
            )
            .map_err(JournalError::from_sqlite)?;
        for key in keys {
            if let Some((received_ms, admission)) = stmt
                .query_row(params![key], |row| {
                    let received_ms: i64 = row.get(0)?;
                    let admission = decode_admission(
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, Option<i64>>(5)?,
                        row.get::<_, Option<i64>>(6)?,
                    )?;
                    Ok((received_ms, admission))
                })
                .optional()
                .map_err(JournalError::from_sqlite)?
            {
                out.push((key.clone(), received_ms, admission));
            }
        }
        Ok(out)
    }

    fn settle_events_inner(&self, keys: &[String], to: &str, now: i64) -> Result<(), JournalError> {
        let from = match to {
            "handled" => "('interrupted')",
            "received" => "('interrupted', 'handled')",
            other => return Err(JournalError::Other(format!("不支持的目标阶段：{other}"))),
        };
        let tx = self.immediate_tx_inner()?;
        for key in keys {
            tx.execute(
                &format!("UPDATE inbound_events SET stage = ?1, updated_ms = ?2 WHERE event_key = ?3 AND stage IN {from}"),
                params![to, now, key],
            )
            .map_err(JournalError::from_sqlite)?;
        }
        tx.commit().map_err(JournalError::from_sqlite)
    }

    pub fn stage_of(&self, event_key: &str) -> Result<Option<String>, String> {
        self.conn
            .query_row(
                "SELECT stage FROM inbound_events WHERE event_key = ?1",
                params![event_key],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)
    }

    #[cfg(test)]
    pub fn voice_transcript(&self, event_key: &str) -> Result<Option<String>, String> {
        self.conn
            .query_row(
                "SELECT transcript FROM inbound_events WHERE event_key = ?1",
                params![event_key],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()
            .map(Option::flatten)
            .map_err(db_err)
    }

    #[cfg(test)]
    pub fn voice_transcript_record(&self, event_key: &str) -> Result<Option<StoredVoiceTranscript>, String> {
        self.voice_transcript_record_inner(event_key)
            .map_err(JournalError::into_string)
    }

    fn voice_transcript_record_inner(&self, event_key: &str) -> Result<Option<StoredVoiceTranscript>, JournalError> {
        let row: Option<(Option<String>, Option<String>, Option<String>)> = self
            .conn
            .query_row(
                "SELECT transcript, emotion, events FROM inbound_events WHERE event_key = ?1",
                params![event_key],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(JournalError::from_sqlite)?;
        Ok(row.and_then(|(transcript, emotion, events)| {
            transcript.map(|transcript| StoredVoiceTranscript {
                transcript,
                emotion: sanitize_voice_emotion(emotion.as_deref()),
                events: parse_voice_events(events),
            })
        }))
    }

    #[cfg(test)]
    pub fn set_voice_transcript(&self, event_key: &str, transcript: &str) -> Result<(), String> {
        self.set_voice_transcript_record(event_key, transcript, None, &[])
    }

    #[cfg(test)]
    pub fn set_voice_transcript_record(
        &self,
        event_key: &str,
        transcript: &str,
        emotion: Option<&str>,
        events: &[String],
    ) -> Result<(), String> {
        self.set_voice_transcript_record_inner(event_key, transcript, emotion, events)
            .map_err(JournalError::into_string)
    }

    fn write_voice_transcript_event_tx(
        tx: &rusqlite::Transaction<'_>,
        event_key: &str,
        transcript: &str,
        clean_emotion: Option<&str>,
        clean_events: Option<&str>,
    ) -> Result<(), JournalError> {
        tx.execute(
            "UPDATE inbound_events SET transcript = ?1, emotion = ?2, events = ?3 WHERE event_key = ?4",
            params![transcript, clean_emotion, clean_events, event_key],
        )
        .map_err(JournalError::from_sqlite)?;
        Ok(())
    }

    fn write_voice_transcript_cache_tx(
        tx: &rusqlite::Transaction<'_>,
        cache_key: &str,
        transcript: &str,
        clean_emotion: Option<&str>,
        clean_events: Option<&str>,
        now: i64,
    ) -> Result<(), JournalError> {
        tx.execute(
            "INSERT OR REPLACE INTO voice_transcript_cache (cache_key, transcript, updated_ms, emotion, events)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![cache_key, transcript, now, clean_emotion, clean_events],
        )
        .map_err(JournalError::from_sqlite)?;
        tx.execute(
            "DELETE FROM voice_transcript_cache WHERE seq IN (
               SELECT seq FROM voice_transcript_cache
               ORDER BY updated_ms DESC, seq DESC LIMIT -1 OFFSET ?1)",
            params![VOICE_CACHE_MAX_ROWS as i64],
        )
        .map_err(JournalError::from_sqlite)?;
        Ok(())
    }

    fn set_voice_transcript_record_inner(
        &self,
        event_key: &str,
        transcript: &str,
        emotion: Option<&str>,
        events: &[String],
    ) -> Result<(), JournalError> {
        let clean_emotion = sanitize_voice_emotion(emotion);
        let clean_events = serialize_voice_events(events);
        let tx = self.immediate_tx_inner()?;
        Self::write_voice_transcript_event_tx(
            &tx,
            event_key,
            transcript,
            clean_emotion.as_deref(),
            clean_events.as_deref(),
        )?;
        tx.commit().map_err(JournalError::from_sqlite)?;
        Ok(())
    }

    fn store_voice_transcript_record_inner(
        &self,
        key: &str,
        transcript: &str,
        emotion: Option<&str>,
        events: &[String],
        now: i64,
    ) -> Result<(), JournalError> {
        let clean_emotion = sanitize_voice_emotion(emotion);
        let clean_events = serialize_voice_events(events);
        let tx = self.immediate_tx_inner()?;
        Self::write_voice_transcript_cache_tx(
            &tx,
            key,
            transcript,
            clean_emotion.as_deref(),
            clean_events.as_deref(),
            now,
        )?;
        Self::write_voice_transcript_event_tx(
            &tx,
            key,
            transcript,
            clean_emotion.as_deref(),
            clean_events.as_deref(),
        )?;
        tx.commit().map_err(JournalError::from_sqlite)?;
        Ok(())
    }

    #[cfg(test)]
    pub fn cached_voice_transcript(&self, cache_key: &str, now: i64) -> Result<Option<String>, String> {
        Ok(self
            .cached_voice_transcript_record(cache_key, now)?
            .map(|r| r.transcript))
    }

    #[cfg(test)]
    pub fn cached_voice_transcript_record(
        &self,
        cache_key: &str,
        now: i64,
    ) -> Result<Option<StoredVoiceTranscript>, String> {
        self.cached_voice_transcript_record_inner(cache_key, now)
            .map_err(JournalError::into_string)
    }

    fn cached_voice_transcript_record_inner(
        &self,
        cache_key: &str,
        now: i64,
    ) -> Result<Option<StoredVoiceTranscript>, JournalError> {
        let row: Option<(String, Option<String>, Option<String>, i64)> = self
            .conn
            .query_row(
                "SELECT transcript, emotion, events, updated_ms FROM voice_transcript_cache WHERE cache_key = ?1",
                params![cache_key],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()
            .map_err(JournalError::from_sqlite)?;
        Ok(row.and_then(|(transcript, emotion, events, updated_ms)| {
            (now.saturating_sub(updated_ms) < VOICE_CACHE_RETAIN_MS).then(|| StoredVoiceTranscript {
                transcript,
                emotion: sanitize_voice_emotion(emotion.as_deref()),
                events: parse_voice_events(events),
            })
        }))
    }

    #[cfg(test)]
    pub fn cache_voice_transcript(&self, cache_key: &str, transcript: &str, now: i64) -> Result<(), String> {
        self.cache_voice_transcript_record(cache_key, transcript, None, &[], now)
    }

    #[cfg(test)]
    pub fn cache_voice_transcript_record(
        &self,
        cache_key: &str,
        transcript: &str,
        emotion: Option<&str>,
        events: &[String],
        now: i64,
    ) -> Result<(), String> {
        self.cache_voice_transcript_record_inner(cache_key, transcript, emotion, events, now)
            .map_err(JournalError::into_string)
    }

    #[cfg(test)]
    fn cache_voice_transcript_record_inner(
        &self,
        cache_key: &str,
        transcript: &str,
        emotion: Option<&str>,
        events: &[String],
        now: i64,
    ) -> Result<(), JournalError> {
        let clean_emotion = sanitize_voice_emotion(emotion);
        let clean_events = serialize_voice_events(events);
        let tx = self.immediate_tx_inner()?;
        Self::write_voice_transcript_cache_tx(
            &tx,
            cache_key,
            transcript,
            clean_emotion.as_deref(),
            clean_events.as_deref(),
            now,
        )?;
        tx.commit().map_err(JournalError::from_sqlite)?;
        Ok(())
    }

    /// Digest uses journal positions only to advance this stream. Look up the
    /// persisted key to verify the original, including ID-less admissions.
    pub(crate) fn digest_positions(
        &self,
        key: &str,
        after: i64,
        limit: usize,
    ) -> Result<Vec<(i64, String, String, i64, String)>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT seq,event_key,stage,received_ms,raw FROM inbound_events
            WHERE conversation=?1 AND seq>?2 ORDER BY seq LIMIT ?3",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map(params![key, after, limit as i64], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            })
            .map_err(db_err)?;
        rows.collect::<rusqlite::Result<_>>().map_err(db_err)
    }

    /// Rows of one conversation after `after_seq`, including stored voice transcript and cues.
    pub(crate) fn conversation_events_with_voice(
        &self,
        conversation: &str,
        after_seq: i64,
        limit: usize,
    ) -> Result<Vec<ConversationEventWithVoice>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT seq, stage, received_ms, raw, transcript, emotion, events,
                        admission_mode IS NOT NULL, admission_learning_revision
                 FROM inbound_events
                 WHERE conversation = ?1 AND seq > ?2
                 ORDER BY seq
                 LIMIT ?3",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map(params![conversation, after_seq, limit as i64], |r| {
                let transcript: Option<String> = r.get(4)?;
                let emotion: Option<String> = r.get(5)?;
                let events: Option<String> = r.get(6)?;
                let voice = transcript.map(|transcript| StoredVoiceTranscript {
                    transcript,
                    emotion: sanitize_voice_emotion(emotion.as_deref()),
                    events: parse_voice_events(events),
                });
                let learning = match (r.get::<_, bool>(7)?, r.get::<_, Option<i64>>(8)?) {
                    (false, None) => JournalLearning::Legacy,
                    (true, Some(revision)) if revision >= 0 => JournalLearning::Granted(revision),
                    _ => JournalLearning::Denied,
                };
                Ok(ConversationEventWithVoice {
                    seq: r.get(0)?,
                    stage: r.get(1)?,
                    received_ms: r.get(2)?,
                    raw: r.get(3)?,
                    voice,
                    learning,
                })
            })
            .map_err(db_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(db_err)
    }

    /// Conversations with handled or backfilled rows.
    pub fn event_conversations(&self) -> Result<Vec<String>, String> {
        let mut stmt = self.conn.prepare("SELECT DISTINCT conversation FROM inbound_events
            WHERE stage IN ('handled','backfilled') ORDER BY conversation").map_err(db_err)?;
        let rows = stmt.query_map([], |r| r.get(0)).map_err(db_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(db_err)
    }

    /// Highest stored seq of one conversation; 0 when none.
    pub fn last_seq(&self, conversation: &str) -> Result<i64, String> {
        self.conn.query_row("SELECT COALESCE(MAX(seq), 0) FROM inbound_events WHERE conversation = ?1",
            params![conversation], |r| r.get(0)).map_err(db_err)
    }

    /// 连接存活的最后时刻（任何入站帧都会刷新）。断线后用它作为缺口的起点。
    #[cfg(test)]
    pub fn touch_seen(&self, now: i64) -> Result<(), String> {
        self.touch_seen_inner(now).map_err(JournalError::into_string)
    }

    fn touch_seen_inner(&self, now: i64) -> Result<(), JournalError> {
        let tx = self.immediate_tx_inner()?;
        tx.execute(
            "INSERT INTO inbound_meta (key, value) VALUES ('last_seen_ms', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![now],
        )
        .map_err(JournalError::from_sqlite)?;
        tx.commit().map_err(JournalError::from_sqlite)?;
        Ok(())
    }

    pub fn duplicates(&self) -> Result<i64, String> {
        Ok(self
            .conn
            .query_row(
                "SELECT value FROM inbound_meta WHERE key = 'duplicates'",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)?
            .unwrap_or(0))
    }

    #[cfg(test)]
    pub fn open_gap(&self, conversation: &str, from_ms: i64, to_ms: i64, now: i64) -> Result<i64, String> {
        self.open_gap_inner(conversation, from_ms, to_ms, now)
            .map_err(JournalError::into_string)
    }

    #[cfg(test)]
    fn open_gap_inner(
        &self,
        conversation: &str,
        from_ms: i64,
        to_ms: i64,
        now: i64,
    ) -> Result<i64, JournalError> {
        let tx = self.immediate_tx_inner()?;
        tx.execute(
            "INSERT INTO inbound_gaps
               (conversation, from_ms, to_ms, status, reason, detail, recovered, opened_ms, updated_ms)
             VALUES (?1, ?2, ?3, ?4, '', '', 0, ?5, ?5)",
            params![conversation, from_ms, to_ms, GapStatus::Open.as_str(), now],
        )
        .map_err(JournalError::from_sqlite)?;
        let id = tx.last_insert_rowid();
        tx.commit().map_err(JournalError::from_sqlite)?;
        Ok(id)
    }

    /// 写入补收结果。`recovered_add` 为本次新补入的条数（累加）。
    pub fn set_gap_result(
        &self,
        id: i64,
        status: GapStatus,
        reason: &str,
        detail: &str,
        recovered_add: i64,
        now: i64,
    ) -> Result<(), String> {
        self.set_gap_result_inner(id, status, reason, detail, recovered_add, now)
            .map_err(JournalError::into_string)
    }

    fn set_gap_result_inner(
        &self,
        id: i64,
        status: GapStatus,
        reason: &str,
        detail: &str,
        recovered_add: i64,
        now: i64,
    ) -> Result<(), JournalError> {
        let tx = self.immediate_tx_inner()?;
        let attempts: i64 = tx
            .query_row("SELECT attempts FROM inbound_gaps WHERE id = ?1", params![id], |row| row.get(0))
            .optional()
            .map_err(JournalError::from_sqlite)?
            .unwrap_or(0)
            + 1;
        tx.execute(
            "UPDATE inbound_gaps
             SET status = ?1, reason = ?2, detail = ?3, recovered = recovered + ?4, updated_ms = ?5,
                 attempts = ?7, next_retry_ms = ?8,
                 notified_ms = CASE WHEN ?1 = 'recovered' AND recovered + ?4 = 0 AND notified_ms = 0 AND notice_state = 'pending' THEN ?5 ELSE notified_ms END,
                 notice_state = CASE WHEN ?1 = 'recovered' AND recovered + ?4 = 0 AND notified_ms = 0 AND notice_state = 'pending' THEN 'sent' ELSE notice_state END
             WHERE id = ?6",
            params![
                status.as_str(),
                reason,
                detail,
                recovered_add,
                now,
                id,
                attempts,
                if reason == "private-history-unverified" {
                    0
                } else {
                    now + gap_backoff_ms(attempts)
                }
            ],
        )
        .map_err(JournalError::from_sqlite)?;
        tx.commit().map_err(JournalError::from_sqlite)?;
        Ok(())
    }

    fn read_gaps(&self, filter: &str) -> Result<Vec<Gap>, String> {
        let sql = format!(
            "SELECT id, conversation, from_ms, to_ms, status, reason, detail, recovered, opened_ms, updated_ms,
                    attempts, next_retry_ms, notified_ms, notice_state
             FROM inbound_gaps {filter} ORDER BY id"
        );
        let mut stmt = self.conn.prepare(&sql).map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| {
                Ok(Gap {
                    id: row.get(0)?,
                    conversation: row.get(1)?,
                    from_ms: row.get(2)?,
                    to_ms: row.get(3)?,
                    status: row.get(4)?,
                    reason: row.get(5)?,
                    detail: row.get(6)?,
                    recovered: row.get(7)?,
                    opened_ms: row.get(8)?,
                    updated_ms: row.get(9)?,
                    attempts: row.get(10)?,
                    next_retry_ms: row.get(11)?,
                    notified_ms: row.get(12)?,
                    notice_state: row.get(13)?,
                })
            })
            .map_err(db_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(db_err)
    }

    pub fn gaps(&self) -> Result<Vec<Gap>, String> {
        self.read_gaps("")
    }

    /// 未解决的缺口：状态不是 `recovered` 的全部。重连成功不会把它们移出。
    #[cfg(test)]
    pub fn unresolved_gaps(&self) -> Result<Vec<Gap>, String> {
        self.read_gaps("WHERE status <> 'recovered'")
    }

    /// Windows eligible for notice: a history result exists and no queued,
    /// unknown or confirmed send already represents the window. Zero-missed
    /// recovered group windows (`recovered = 0`) are settled silently.
    pub fn unnotified_gaps(&self) -> Result<Vec<Gap>, String> {
        self.read_gaps("WHERE (status IN ('unknown', 'unrecovered') OR (status = 'recovered' AND recovered > 0)) AND notified_ms = 0 AND notice_state = 'pending'")
    }

    /// Start an immediate SQLite write transaction so `PRAGMA busy_timeout` waits on competing writers.
    fn immediate_tx(&self) -> Result<rusqlite::Transaction<'_>, String> {
        self.immediate_tx_inner().map_err(JournalError::into_string)
    }

    fn immediate_tx_inner(&self) -> Result<rusqlite::Transaction<'_>, JournalError> {
        rusqlite::Transaction::new_unchecked(&self.conn, rusqlite::TransactionBehavior::Immediate)
            .map_err(JournalError::from_sqlite)
    }

    /// Called once by the exclusive live owner at startup, before any notice worker.
    /// A queued job has not reached network I/O; unknown attempts must never be reset.
    pub fn recover_queued_gap_notices(&self) -> Result<(), String> {
        let tx = self.immediate_tx()?;
        tx.execute(
            "UPDATE inbound_gaps SET notice_state = 'pending' WHERE notice_state = 'queued' AND notified_ms = 0",
            [],
        )
        .map_err(db_err)?;
        tx.commit().map_err(db_err)
    }

    /// All represented windows are claimed together or none are. Selection may race,
    /// but a stale selection cannot enqueue a second notice for any claimed window.
    pub fn claim_gap_notice(&self, ids: &[i64]) -> Result<bool, String> {
        self.transition_gap_notice(ids, "pending", "queued")
    }

    pub fn begin_gap_notice(&self, ids: &[i64]) -> Result<bool, String> {
        self.transition_gap_notice(ids, "queued", "unknown")
    }

    fn transition_gap_notice(&self, ids: &[i64], from: &str, to: &str) -> Result<bool, String> {
        if ids.is_empty() { return Ok(false); }
        let tx = self.immediate_tx()?;
        for id in ids {
            let changed = tx.execute("UPDATE inbound_gaps SET notice_state = ?1 WHERE id = ?2 AND notice_state = ?3 AND notified_ms = 0", params![to, id, from]).map_err(db_err)?;
            if changed != 1 { return Ok(false); } // rollback the entire claim
        }
        tx.commit().map_err(db_err)?;
        Ok(true)
    }

    pub fn release_gap_notice(&self, ids: &[i64], attempted: bool) -> Result<(), String> {
        self.transition_gap_notice(ids, if attempted { "unknown" } else { "queued" }, "pending")?;
        Ok(())
    }

    /// Record confirmed delivery atomically for every represented window.
    pub fn mark_gaps_notified(&self, ids: &[i64], now: i64) -> Result<(), String> {
        let tx = self.immediate_tx()?;
        for id in ids {
            tx
                .execute("UPDATE inbound_gaps SET notified_ms = ?1, notice_state = 'sent' WHERE id = ?2 AND notified_ms = 0", params![now, id])
                .map_err(db_err)?;
        }
        tx.commit().map_err(db_err)?;
        Ok(())
    }

    /// 按文件头部的保留策略清理，返回 (删除的事件行数, 清空的原始报文数, 删除的缺口行数)。
    pub fn prune(&self, now: i64) -> Result<(usize, usize, usize), String> {
        self.prune_inner(now).map_err(JournalError::into_string)
    }

    fn prune_inner(&self, now: i64) -> Result<(usize, usize, usize), JournalError> {
        let tx = self.immediate_tx_inner()?;
        let blanked = tx
            .execute(
                "UPDATE inbound_events SET raw = '', transcript = NULL, emotion = NULL, events = NULL
                 WHERE stage IN ('handled', 'backfilled')
                   AND (raw <> '' OR transcript IS NOT NULL OR emotion IS NOT NULL OR events IS NOT NULL)
                   AND updated_ms < ?1",
                params![now - RAW_RETAIN_MS],
            )
            .map_err(JournalError::from_sqlite)?;
        let mut events = tx
            .execute(
                "DELETE FROM inbound_events
                 WHERE (stage IN ('handled', 'backfilled') AND updated_ms < ?1)
                    OR (stage = 'interrupted' AND updated_ms < ?2)",
                params![now - FINISHED_RETAIN_MS, now - INTERRUPTED_RETAIN_MS],
            )
            .map_err(JournalError::from_sqlite)?;
        events += tx
            .execute(
                "DELETE FROM inbound_events WHERE seq IN (
                   SELECT seq FROM inbound_events WHERE stage IN ('handled', 'backfilled')
                   ORDER BY seq DESC LIMIT -1 OFFSET ?1)",
                params![RETAIN_MAX_FINISHED_ROWS],
            )
            .map_err(JournalError::from_sqlite)?;
        let gaps = tx
            .execute(
                "DELETE FROM inbound_gaps WHERE status = 'recovered' AND updated_ms < ?1",
                params![now - RECOVERED_GAP_RETAIN_MS],
            )
            .map_err(JournalError::from_sqlite)?;
        tx.execute(
            "DELETE FROM voice_transcript_cache WHERE updated_ms <= ?1",
            params![now - VOICE_CACHE_RETAIN_MS],
        )
        .map_err(JournalError::from_sqlite)?;
        tx.execute(
            "DELETE FROM voice_transcript_cache WHERE seq IN (
               SELECT seq FROM voice_transcript_cache
               ORDER BY updated_ms DESC, seq DESC LIMIT -1 OFFSET ?1)",
            params![VOICE_CACHE_MAX_ROWS as i64],
        )
        .map_err(JournalError::from_sqlite)?;
        tx.commit().map_err(JournalError::from_sqlite)?;
        Ok((events, blanked, gaps))
    }

    /// 管理员手动重试：清零某会话可重试缺口的重试次数与退避，使其在下一次重连补收时重新尝试。
    /// 不改变缺口状态，返回受影响的缺口数。
    pub fn reset_gap_retries(&self, conversation: &str) -> Result<usize, String> {
        self.conn
            .execute(
                "UPDATE inbound_gaps SET attempts = 0, next_retry_ms = 0
                 WHERE conversation = ?1 AND status <> 'recovered' AND reason <> 'private-history-unverified'",
                params![conversation],
            )
            .map_err(db_err)
    }

    /// 此刻应当重试的缺口：未解决、未超过重试上限、已过退避时间。
    pub fn retryable_gaps(&self, now: i64) -> Result<Vec<Gap>, String> {
        self.read_gaps(&format!(
            "WHERE status <> 'recovered' AND reason <> 'private-history-unverified' AND attempts < {MAX_GAP_ATTEMPTS} AND next_retry_ms <= {now}"
        ))
    }

    /// 管理端摘要：各阶段条数、重复事件数、中断事件键与缺口列表。
    pub fn admin_view(&self) -> Result<Value, String> {
        let mut stages = serde_json::Map::new();
        {
            let mut stmt = self
                .conn
                .prepare("SELECT stage, COUNT(*) FROM inbound_events GROUP BY stage")
                .map_err(db_err)?;
            let rows = stmt
                .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))
                .map_err(db_err)?;
            for row in rows {
                let (stage, count) = row.map_err(db_err)?;
                stages.insert(stage, json!(count));
            }
        }
        let interrupted = {
            let mut stmt = self
                .conn
                .prepare("SELECT event_key FROM inbound_events WHERE stage = 'interrupted' ORDER BY seq LIMIT 100")
                .map_err(db_err)?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0)).map_err(db_err)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(db_err)?
        };
        let gaps = self.gaps()?;
        let unresolved_gaps: Vec<Value> = gaps.iter().filter(|g| g.status != "recovered").map(Gap::to_json).collect();
        let unresolved = unresolved_gaps.len();
        Ok(json!({
            "stages": stages,
            "duplicates": self.duplicates()?,
            "interrupted": interrupted,
            "unresolvedGapCount": unresolved,
            "unresolvedGaps": unresolved_gaps,
            "gaps": gaps.iter().map(Gap::to_json).collect::<Vec<_>>(),
        }))
    }
}

/// 一条历史消息。`seq` 是网关的 `message_seq`，用作下一页游标。
#[derive(Debug, Clone, PartialEq)]
pub struct HistoryMessage {
    pub message_id: String,
    pub time_ms: i64,
    pub seq: Option<i64>,
    pub raw: Value,
}

/// 一页历史。`dropped` 是缺少 `message_id` 或 `time` 而无法使用的条目数；
/// 这些条目可能落在窗口内，因此只要有丢弃就不能证明窗口已补齐。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HistoryPage {
    pub messages: Vec<HistoryMessage>,
    pub dropped: usize,
}

impl From<Vec<HistoryMessage>> for HistoryPage {
    fn from(messages: Vec<HistoryMessage>) -> Self {
        Self { messages, dropped: 0 }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchError {
    /// 网关明确不支持或拒绝（404/405/501 或非零 retcode）。
    Rejected(String),
    /// 传输失败、超时或响应无法解析：结果未知。
    Transport(String),
    /// 网关明确报告了临时性执行错误（OneBot 11 的 1200/1300/15xx，OneBot 12 的 20002 与 3xxxx）：
    /// 重试可能成功，结果未知。
    Transient(String),
    /// 非零 retcode 但无法判断是永久还是临时：不声称不能提供，结果未知。
    Unclear(String),
}

/// 按 OneBot 约定对非零 `retcode` 分类。只有明确属于“请求本身不被接受”的才算永久拒绝。
pub fn classify_retcode(retcode: i64) -> FetchError {
    let detail = format!("retcode {retcode}");
    match retcode {
        100 | 1400 | 1401 | 1403 | 1404 | 10001..=10004 | 20001 => FetchError::Rejected(detail),
        1200 | 1300 | 1500..=1599 | 20002 | 31000..=36999 => FetchError::Transient(detail),
        _ => FetchError::Unclear(detail),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct BackfillOutcome {
    pub status: GapStatus,
    pub reason: String,
    pub detail: String,
    pub recovered: i64,
}

/// 按真实历史能力补收一个缺口窗口 `[from_ms, to_ms]`。
///
/// 从最新页开始向前翻页，直到某条消息的时间不晚于 `from_ms`（窗口已被完整覆盖）。
/// 只有覆盖证明成立才记为 `recovered`；其余情况按原因记为 `unknown` 或 `unrecovered`。
pub fn backfill_window(
    journal: &Journal,
    conversation: &str,
    from_ms: i64,
    to_ms: i64,
    now: i64,
    fetch: &mut dyn FnMut(Option<i64>) -> Result<HistoryPage, FetchError>,
) -> Result<BackfillOutcome, String> {
    let outcome = |status, reason: &str, detail: String, recovered| BackfillOutcome {
        status,
        reason: reason.to_string(),
        detail,
        recovered,
    };
    let mut cursor: Option<i64> = None;
    let mut seen_any = false;
    let mut recovered = 0i64;
    let mut dropped = 0usize;
    for _ in 0..MAX_HISTORY_PAGES {
        let page = match fetch(cursor) {
            Ok(page) => page,
            Err(FetchError::Rejected(detail)) => {
                return Ok(outcome(GapStatus::Unrecovered, "history-unsupported", detail, recovered))
            }
            Err(FetchError::Transport(detail)) => {
                return Ok(outcome(GapStatus::Unknown, "history-unreachable", detail, recovered))
            }
            Err(FetchError::Transient(detail)) => {
                return Ok(outcome(GapStatus::Unknown, "history-transient-retcode", detail, recovered))
            }
            Err(FetchError::Unclear(detail)) => {
                return Ok(outcome(GapStatus::Unknown, "history-retcode-unclear", detail, recovered))
            }
        };
        dropped += page.dropped;
        let page = page.messages;
        if page.is_empty() {
            if dropped > 0 {
                return Ok(outcome(
                    GapStatus::Unknown,
                    "history-incomplete",
                    format!("{dropped} history entries lacked message_id or time and were dropped"),
                    recovered,
                ));
            }
            let (reason, detail) = if seen_any {
                ("history-exhausted", "history ended before the window start".to_string())
            } else {
                ("history-empty", "gateway returned no messages".to_string())
            };
            return Ok(outcome(GapStatus::Unknown, reason, detail, recovered));
        }
        seen_any = true;
        for message in &page {
            if message.time_ms < from_ms || message.time_ms > to_ms {
                continue;
            }
            let key = event_key(conversation, "message", Some(&message.message_id), "");
            let raw = message.raw.to_string();
            if journal.record_backfilled(&key, conversation, &raw, message.time_ms, now)? == Receipt::New {
                recovered += 1;
            }
        }
        let oldest = page
            .iter()
            .min_by_key(|message| message.time_ms)
            .expect("page is non-empty");
        if oldest.time_ms <= from_ms {
            if dropped > 0 {
                return Ok(outcome(
                    GapStatus::Unknown,
                    "history-incomplete",
                    format!("{dropped} history entries lacked message_id or time and were dropped"),
                    recovered,
                ));
            }
            return Ok(outcome(GapStatus::Recovered, "covered", String::new(), recovered));
        }
        let Some(next) = oldest.seq else {
            return Ok(outcome(
                GapStatus::Unknown,
                "no-cursor",
                "history page carries no message_seq to continue from".to_string(),
                recovered,
            ));
        };
        if cursor == Some(next) {
            return Ok(outcome(
                GapStatus::Unknown,
                "no-progress",
                format!("history paging did not advance past seq {next}"),
                recovered,
            ));
        }
        cursor = Some(next);
    }
    Ok(outcome(
        GapStatus::Unknown,
        "page-limit",
        format!("stopped after {MAX_HISTORY_PAGES} pages before reaching the window start"),
        recovered,
    ))
}

/// 每次（重）连接后立即调用（快，仅写库）：以上次存活时刻为起点，为每个允许会话记录缺口。
/// 必须在读取新帧之前完成，否则 `last_seen_ms` 会被新帧刷新而丢掉缺口起点。
fn open_reconnect_gaps_inner(
    journal: &Journal,
    groups: &[String],
    privates: &[String],
    now: i64,
) -> Result<usize, JournalError> {
    let tx = journal.immediate_tx_inner()?;
    let last_seen: Option<i64> = tx
        .query_row(
            "SELECT value FROM inbound_meta WHERE key = 'last_seen_ms'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(JournalError::from_sqlite)?;
    let mut opened = 0;
    if let Some(last_seen) = last_seen {
        if last_seen < now {
            for group in groups {
                tx.execute(
                    "INSERT INTO inbound_gaps
                       (conversation, from_ms, to_ms, status, reason, detail, recovered, opened_ms, updated_ms)
                     VALUES (?1, ?2, ?3, ?4, '', '', 0, ?5, ?5)",
                    params![format!("group:{group}"), last_seen, now, GapStatus::Open.as_str(), now],
                )
                .map_err(JournalError::from_sqlite)?;
                opened += 1;
            }
            for private in privates {
                tx.execute(
                    "INSERT INTO inbound_gaps
                       (conversation, from_ms, to_ms, status, reason, detail, recovered, opened_ms, updated_ms, attempts, next_retry_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7, ?7, 1, 0)",
                    params![
                        format!("private:{private}"),
                        last_seen,
                        now,
                        GapStatus::Unrecovered.as_str(),
                        "private-history-unverified",
                        "no verified private-chat history capability in the gateway contract",
                        now,
                    ],
                )
                .map_err(JournalError::from_sqlite)?;
                opened += 1;
            }
        }
    }
    tx.commit().map_err(JournalError::from_sqlite)?;
    Ok(opened)
}

/// 补收到期的未解决缺口（含阻塞 HTTP）。必须在后台线程里运行，不能占用异步主循环。
pub fn retry_unresolved_gaps(
    journal: &Journal,
    fetch_for: &(dyn Fn(i64, Option<i64>) -> Result<HistoryPage, FetchError> + Sync),
    now: i64,
) -> Result<Vec<String>, String> {
    let mut report = Vec::new();
    for gap in journal.retryable_gaps(now)? {
        if let Some(group_id) = gap.conversation.strip_prefix("group:").and_then(|g| g.parse::<i64>().ok()) {
            let mut fetch = |seq: Option<i64>| fetch_for(group_id, seq);
            let outcome = backfill_window(journal, &gap.conversation, gap.from_ms, gap.to_ms, now, &mut fetch)?;
            journal.set_gap_result(gap.id, outcome.status, &outcome.reason, &outcome.detail, outcome.recovered, now)?;
            report.push(format!("{} {} {}", gap.conversation, outcome.status.as_str(), outcome.reason));
        } else {
            journal.set_gap_result(
                gap.id,
                GapStatus::Unrecovered,
                "private-history-unverified",
                "no verified private-chat history capability in the gateway contract",
                0,
                now,
            )?;
            report.push(format!("{} unrecovered private-history-unverified", gap.conversation));
        }
    }
    Ok(report)
}

/// 同一时刻只允许一个后台补收任务；已有任务在跑时新的重连只记缺口，缺口留待下一次。
static RECOVERY_RUNNING: AtomicBool = AtomicBool::new(false);

pub struct RecoveryGuard;

impl RecoveryGuard {
    pub fn try_acquire() -> Option<Self> {
        RECOVERY_RUNNING
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| RecoveryGuard)
    }
}

impl Drop for RecoveryGuard {
    fn drop(&mut self) {
        RECOVERY_RUNNING.store(false, Ordering::Release);
    }
}

/// 在阻塞线程池里后台补收：用自己的数据库连接，主循环不等待它。返回的句柄只供测试等待。
pub fn spawn_gap_recovery(
    open: impl FnOnce() -> Result<Journal, String> + Send + 'static,
    fetch_for: impl Fn(i64, Option<i64>) -> Result<HistoryPage, FetchError> + Send + Sync + 'static,
    now: i64,
    on_report: impl FnOnce(Result<Vec<String>, String>) + Send + 'static,
) -> Option<tokio::task::JoinHandle<()>> {
    let guard = RecoveryGuard::try_acquire()?;
    Some(tokio::task::spawn_blocking(move || {
        let _guard = guard;
        let result = open().and_then(|journal| {
            // 保留清理失败不影响补收，只在报告里体现。
            let pruned = journal.prune(now);
            let mut report = retry_unresolved_gaps(&journal, &fetch_for, now)?;
            if let Err(error) = pruned {
                report.push(format!("retention prune failed: {error}"));
            }
            Ok(report)
        });
        on_report(result);
    }))
}

const HISTORY_MAX_BYTES: usize = 16 * 1024 * 1024;

/// 调用网关的 OneBot HTTP 历史接口 `get_group_msg_history`。
pub fn fetch_group_history(
    ob: &crate::onebot::OneBot,
    group_id: i64,
    message_seq: Option<i64>,
) -> Result<HistoryPage, FetchError> {
    let mut body = json!({ "group_id": group_id });
    if let Some(seq) = message_seq {
        body["message_seq"] = json!(seq);
    }
    let reply = ob
        .post_raw(
            "/get_group_msg_history",
            &body.to_string(),
            crate::loopback_http::Deadlines::split(
                Duration::from_secs(5),
                Duration::from_secs(8),
                Duration::from_secs(8),
            ),
            crate::loopback_http::ResponseLimits::new(HISTORY_MAX_BYTES),
        )
        .map_err(|err| FetchError::Transport(err.detail))?;
    match reply.status {
        200 => {}
        404 | 405 | 501 => return Err(FetchError::Rejected(format!("HTTP {}", reply.status))),
        other => return Err(FetchError::Transport(format!("HTTP {other}"))),
    }
    let (value, _) = reply
        .parse_json::<Value>(crate::loopback_http::JsonSurrogates::ReplaceLoneWithFffd)
        .map_err(|e| FetchError::Transport(format!("history response is not JSON: {e}")))?;
    let Some(retcode) = value.get("retcode").and_then(Value::as_i64) else {
        return Err(FetchError::Unclear("history response has no retcode".to_string()));
    };
    if retcode != 0 {
        return Err(classify_retcode(retcode));
    }
    let messages = value
        .pointer("/data/messages")
        .and_then(Value::as_array)
        .ok_or_else(|| FetchError::Rejected("history response has no data.messages".to_string()))?;
    Ok(parse_history_page(messages))
}

fn parse_history_page(entries: &[Value]) -> HistoryPage {
    let mut page = HistoryPage::default();
    for entry in entries {
        match parse_history_message(entry) {
            Some(message) => page.messages.push(message),
            None => page.dropped += 1,
        }
    }
    page
}

fn parse_history_message(raw: &Value) -> Option<HistoryMessage> {
    let message_id = match raw.get("message_id")? {
        Value::String(id) if !id.is_empty() => id.clone(),
        Value::Number(id) => id.to_string(),
        _ => return None,
    };
    let time_ms = raw.get("time")?.as_i64()?.checked_mul(1000)?;
    Some(HistoryMessage {
        message_id,
        time_ms,
        seq: raw.get("message_seq").and_then(Value::as_i64),
        raw: raw.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::fs;

    struct TempDb(std::path::PathBuf);

    impl TempDb {
        fn new(name: &str) -> Self {
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos();
            let dir = crate::install_root::development_root(std::env::temp_dir().join(format!("her-inbound-{name}-{stamp}")));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
        fn db(&self) -> std::path::PathBuf {
            self.0.join("inbound.db")
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn msg(id: &str, time_s: i64, seq: Option<i64>) -> HistoryMessage {
        HistoryMessage {
            message_id: id.to_string(),
            time_ms: time_s * 1000,
            seq,
            raw: json!({"message_id": id, "time": time_s, "message_seq": seq}),
        }
    }

    #[test]
    fn hotfix127_manual_retry_cannot_revive_a_terminal_private_gap() {
        let dir = TempDb::new("terminal-private-retry");
        let journal = Journal::open_at(&dir.db()).unwrap();
        let private = journal.open_gap("private:1", 1, 2, 3).unwrap();
        journal.set_gap_result(private, GapStatus::Unrecovered, "private-history-unverified", "evidence", 0, 4).unwrap();
        assert_eq!(journal.reset_gap_retries("private:1").unwrap(), 0);
        let gap = &journal.gaps().unwrap()[0];
        assert_eq!((gap.attempts, gap.next_retry_ms, gap.updated_ms), (1, 0, 4));
        assert!(journal.retryable_gaps(i64::MAX).unwrap().is_empty());
        let group = journal.open_gap("group:1", 1, 2, 3).unwrap();
        journal.set_gap_result(group, GapStatus::Unknown, "history-empty", "evidence", 0, 4).unwrap();
        assert_eq!(journal.reset_gap_retries("group:1").unwrap(), 1);
        assert_eq!(journal.retryable_gaps(5).unwrap().iter().map(|g| g.id).collect::<Vec<_>>(), vec![group]);
    }

    #[test]
    fn hotfix127_fix3_migrated_open_reads_gaps_while_another_connection_writes() {
        let dir = TempDb::new("migrated-open-writer");
        let writer = Journal::open_at(&dir.db()).unwrap();
        let id = writer.open_gap("group:1", 1, 2, 3).unwrap();
        let tx = rusqlite::Transaction::new_unchecked(
            &writer.conn, rusqlite::TransactionBehavior::Immediate,
        ).unwrap();
        let path = dir.db();
        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let result = Journal::open_at(&path).and_then(|journal| journal.gaps());
            result_tx.send(result).unwrap();
        });
        // Keep the writer reserved until the console's real open/read finishes. The
        // bounded wait also releases it before open's five-second busy timeout on red.
        let result = result_rx.recv_timeout(Duration::from_secs(2));
        tx.commit().unwrap();
        reader.join().unwrap();
        let gaps = result.expect("an initialized console read must not wait for a writer").unwrap();
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0].id, id);
    }

    #[test]
    fn hotfix127_fix3_startup_recovery_waits_for_the_writer_before_reading() {
        use std::sync::mpsc::{channel, Receiver, Sender};
        // Observe SQLite's actual busy callback, rather than guessing when recovery
        // reached the lock with a sleep. Read-to-write promotion skips this callback.
        thread_local! {
            static BUSY_RELEASE: std::cell::RefCell<Option<(Sender<bool>, Receiver<()>)>> = const { std::cell::RefCell::new(None) };
        }
        fn wait_for_release(_: i32) -> bool {
            BUSY_RELEASE.with(|state| {
                let state = state.borrow();
                let (observed, release) = state.as_ref().unwrap();
                observed.send(true).unwrap();
                release.recv_timeout(Duration::from_secs(2)).is_ok()
            })
        }

        let dir = TempDb::new("recovery-writer");
        let mut startup = Journal::open_at(&dir.db()).unwrap();
        startup.record_received("before", "group:1", "raw", 1).unwrap();
        startup.record_received("during", "group:1", "raw", 2).unwrap();
        startup.mark_processing(&["before".into()], 3).unwrap();
        let writer = Journal::open_at(&dir.db()).unwrap();
        let tx = rusqlite::Transaction::new_unchecked(
            &writer.conn, rusqlite::TransactionBehavior::Immediate,
        ).unwrap();
        tx.execute("UPDATE inbound_events SET stage = 'processing' WHERE event_key = 'during'", []).unwrap();
        let (observed_tx, observed_rx) = channel();
        let (release_tx, release_rx) = channel();
        let recovery = std::thread::spawn(move || {
            BUSY_RELEASE.with(|state| *state.borrow_mut() = Some((observed_tx.clone(), release_rx)));
            startup.conn.busy_handler(Some(wait_for_release)).unwrap();
            let result = startup.recover_interrupted(4);
            // On red, signal completion instead of hanging while waiting for a busy
            // callback which SQLite never calls for the deferred promotion.
            observed_tx.send(false).unwrap();
            result
        });
        let waited = observed_rx.recv_timeout(Duration::from_secs(3));
        tx.commit().unwrap();
        let _ = release_tx.send(());
        let result = recovery.join().unwrap();
        assert!(waited.unwrap(), "recovery must wait, not fail immediately: {result:?}");
        assert_eq!(result.unwrap(), vec!["before", "during"], "read the committed writer state");
        assert_eq!(writer.stage_of("before").unwrap().as_deref(), Some("interrupted"));
        assert_eq!(writer.stage_of("during").unwrap().as_deref(), Some("interrupted"));
        assert!(writer.recover_interrupted(5).unwrap().is_empty(), "report each event only once");
    }

    #[test]
    fn duplicate_event_identity_is_rejected_and_counted() {
        let dir = TempDb::new("dup");
        let journal = Journal::open_at(&dir.db()).unwrap();
        let key = event_key("group:1", "message", Some("42"), "{}");
        assert_eq!(journal.record_received(&key, "group:1", "{}", 10).unwrap(), Receipt::New);
        assert_eq!(journal.record_received(&key, "group:1", "{}", 11).unwrap(), Receipt::Duplicate);
        assert_eq!(journal.duplicates().unwrap(), 1);
        assert_eq!(journal.stage_of(&key).unwrap().as_deref(), Some("received"));
    }

    #[test]
    fn message_identity_ignores_raw_text_but_notices_use_raw() {
        let by_id = event_key("group:1", "message", Some("7"), "a");
        assert_eq!(by_id, event_key("group:1", "message", Some("7"), "b"));
        let notice_a = event_key("group:1", "notice", None, "a");
        let notice_b = event_key("group:1", "notice", None, "b");
        assert_ne!(notice_a, notice_b);
        assert_ne!(by_id, event_key("private:1", "message", Some("7"), "a"));
    }

    #[test]
    fn saved_events_survive_reopen_and_replay_in_order() {
        let dir = TempDb::new("reopen");
        let first = event_key("group:1", "message", Some("1"), "");
        let second = event_key("group:1", "message", Some("2"), "");
        let third = event_key("group:1", "message", Some("3"), "");
        {
            let journal = Journal::open_at(&dir.db()).unwrap();
            journal.record_received(&first, "group:1", "r1", 1).unwrap();
            journal.record_received(&second, "group:1", "r2", 2).unwrap();
            journal.record_received(&third, "group:1", "r3", 3).unwrap();
            journal.mark_processing(std::slice::from_ref(&second), 4).unwrap();
            journal.mark_handled(std::slice::from_ref(&third), 5).unwrap();
        }
        let journal = Journal::open_at(&dir.db()).unwrap();
        let interrupted = journal.recover_interrupted(6).unwrap();
        assert_eq!(interrupted, vec![second.clone()]);
        assert_eq!(journal.stage_of(&second).unwrap().as_deref(), Some("interrupted"));
        let replay: Vec<String> = journal.replayable().unwrap().into_iter().map(|r| r.event_key).collect();
        assert_eq!(replay, vec![first]);
    }

    #[test]
    fn restart_after_save_before_processing_replays_without_duplicate_record() {
        let dir = TempDb::new("saved");
        let key = event_key("group:1", "message", Some("9"), "");
        Journal::open_at(&dir.db())
            .unwrap()
            .record_received(&key, "group:1", "raw", 1)
            .unwrap();
        let journal = Journal::open_at(&dir.db()).unwrap();
        assert_eq!(journal.replayable().unwrap().len(), 1);
        assert_eq!(journal.record_received(&key, "group:1", "raw", 2).unwrap(), Receipt::Duplicate);
        assert_eq!(journal.replayable().unwrap().len(), 1);
    }

    #[test]
    fn gap_stays_unresolved_until_recovered() {
        let dir = TempDb::new("gap");
        let journal = Journal::open_at(&dir.db()).unwrap();
        let id = journal.open_gap("group:1", 0, 100, 100).unwrap();
        journal
            .set_gap_result(id, GapStatus::Unknown, "history-empty", "none", 0, 110)
            .unwrap();
        assert_eq!(journal.unresolved_gaps().unwrap().len(), 1);
        journal.touch_seen(120).unwrap();
        assert_eq!(journal.unresolved_gaps().unwrap().len(), 1, "reconnect alone must not clear the gap");
        journal
            .set_gap_result(id, GapStatus::Recovered, "covered", "", 3, 130)
            .unwrap();
        assert!(journal.unresolved_gaps().unwrap().is_empty());
        let gap = &journal.gaps().unwrap()[0];
        assert_eq!(gap.recovered, 3);
        assert_eq!(gap.status, "recovered");
    }

    #[test]
    fn backfill_pages_back_to_window_start_and_dedups_live_copy() {
        let dir = TempDb::new("backfill");
        let journal = Journal::open_at(&dir.db()).unwrap();
        // 断线前实时收到过 message 103，补收时必须识别为重复。
        let live_103 = event_key("group:1", "message", Some("103"), "");
        journal.record_received(&live_103, "group:1", "live", 103_000).unwrap();
        journal.mark_handled(std::slice::from_ref(&live_103), 103_001).unwrap();
        let pages: RefCell<VecDeque<Vec<HistoryMessage>>> = RefCell::new(VecDeque::from(vec![
            vec![msg("104", 104, Some(40)), msg("103", 103, Some(39))],
            vec![msg("102", 102, Some(38)), msg("101", 101, Some(37))],
        ]));
        let cursors = RefCell::new(Vec::new());
        let mut fetch = |cursor: Option<i64>| -> Result<HistoryPage, FetchError> {
            cursors.borrow_mut().push(cursor);
            Ok(pages.borrow_mut().pop_front().unwrap_or_default().into())
        };
        // 窗口 [101.5s, 104.5s]：101 在窗口前（不计入），102/104 补入，103 重复。
        let outcome = backfill_window(&journal, "group:1", 101_500, 104_500, 200_000, &mut fetch).unwrap();
        assert_eq!(outcome.status, GapStatus::Recovered, "{outcome:?}");
        assert_eq!(outcome.reason, "covered");
        assert_eq!(outcome.recovered, 2);
        assert_eq!(cursors.borrow().as_slice(), &[None, Some(39)]);
        let stage = journal.stage_of(&event_key("group:1", "message", Some("102"), "")).unwrap();
        assert_eq!(stage.as_deref(), Some("backfilled"));
        assert!(journal.replayable().unwrap().is_empty(), "backfilled events must not be replayed as wakes");
        assert_eq!(journal.duplicates().unwrap(), 1);
    }

    #[test]
    fn backfill_reports_unsupported_gateway_as_unrecovered() {
        let dir = TempDb::new("unsupported");
        let journal = Journal::open_at(&dir.db()).unwrap();
        let mut fetch = |_: Option<i64>| -> Result<HistoryPage, FetchError> {
            Err(FetchError::Rejected("retcode 1404".into()))
        };
        let outcome = backfill_window(&journal, "group:1", 0, 10, 10, &mut fetch).unwrap();
        assert_eq!(outcome.status, GapStatus::Unrecovered);
        assert_eq!(outcome.reason, "history-unsupported");
    }

    #[test]
    fn backfill_reports_transport_failure_and_empty_history_as_unknown() {
        let dir = TempDb::new("unknown");
        let journal = Journal::open_at(&dir.db()).unwrap();
        let mut down = |_: Option<i64>| -> Result<HistoryPage, FetchError> {
            Err(FetchError::Transport("connection refused".into()))
        };
        let outcome = backfill_window(&journal, "group:1", 0, 10, 10, &mut down).unwrap();
        assert_eq!((outcome.status, outcome.reason.as_str()), (GapStatus::Unknown, "history-unreachable"));
        let mut empty = |_: Option<i64>| -> Result<HistoryPage, FetchError> { Ok(HistoryPage::default()) };
        let outcome = backfill_window(&journal, "group:1", 0, 10, 10, &mut empty).unwrap();
        assert_eq!((outcome.status, outcome.reason.as_str()), (GapStatus::Unknown, "history-empty"));
    }

    #[test]
    fn backfill_refuses_to_claim_coverage_when_paging_stalls() {
        let dir = TempDb::new("stall");
        let journal = Journal::open_at(&dir.db()).unwrap();
        let calls = Cell::new(0);
        let mut fetch = |_: Option<i64>| -> Result<HistoryPage, FetchError> {
            calls.set(calls.get() + 1);
            Ok(vec![msg("500", 500, Some(7))].into())
        };
        let outcome = backfill_window(&journal, "group:1", 0, 10_000_000, 10, &mut fetch).unwrap();
        assert_eq!(outcome.status, GapStatus::Unknown);
        assert_eq!(outcome.reason, "no-progress");
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn chunked_bodies_decode_and_history_items_parse() {
        use crate::loopback_http::test_support::{MemoryTransport, ScriptedStreamConfig, Step};
        use crate::loopback_http::{request, Deadlines, HttpRequest, LoopbackEndpoint, ResponseLimits};

        let transport = MemoryTransport::new(vec![
            Step::Stream(ScriptedStreamConfig::reply_bytes(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n".to_vec(),
            )),
            Step::Stream(ScriptedStreamConfig::reply_bytes(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\nabc\r\n0\r\n\r\n".to_vec(),
            )),
        ]);
        let ep = LoopbackEndpoint::localhost_v4(43103).unwrap();
        let req = HttpRequest {
            method: "POST",
            path: "/get_group_msg_history",
            headers: &[],
            body: Some(b"{}"),
        };
        let deadlines = Deadlines::split(
            Duration::from_secs(1),
            Duration::from_secs(1),
            Duration::from_secs(1),
        );
        let ok = request(&transport, &ep, &req, deadlines, ResponseLimits::new(1024)).unwrap();
        assert_eq!(ok.body, b"abc");
        assert!(request(&transport, &ep, &req, deadlines, ResponseLimits::new(1024)).is_err());

        let parsed = parse_history_message(&json!({"message_id": 5, "time": 9, "message_seq": 3})).unwrap();
        assert_eq!((parsed.message_id.as_str(), parsed.time_ms, parsed.seq), ("5", 9000, Some(3)));
    }

    #[test]
    fn heartbeat_frames_are_not_persisted_but_flush_on_disconnect() {
        let mut seen = SeenTracker::default();
        assert_eq!(seen.observe(100, "message"), Some(100));
        assert_eq!(seen.pending(), None);
        assert_eq!(seen.observe(200, "meta_event"), None, "heartbeat must not touch the database");
        assert_eq!(seen.observe(300, "meta_event"), None);
        assert_eq!(seen.pending(), Some(300), "the real last-alive time is written once at disconnect");
        assert_eq!(seen.observe(400, "notice"), Some(400));
        assert_eq!(seen.pending(), None);
        let mut only_meta = SeenTracker::default();
        assert_eq!(only_meta.observe(5, "meta_event"), None);
        assert_eq!(only_meta.pending(), Some(5));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn slow_history_call_does_not_stop_frame_handling() {
        let dir = TempDb::new("slow-history");
        let path = dir.db();
        let shared = SharedJournal::new(Journal::open_at(&path).unwrap());
        shared.run(|j| j.open_gap("group:1", 0, 100, 100)).await.unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (started_tx, release_rx) = (Mutex::new(started_tx), Mutex::new(release_rx));
        let open_path = path.clone();
        let handle = spawn_gap_recovery(
            move || Journal::open_at(&open_path),
            move |_, _| {
                let _ = started_tx.lock().unwrap().send(());
                let _ = release_rx.lock().unwrap().recv_timeout(Duration::from_secs(20));
                Ok(HistoryPage::default())
            },
            200,
            |_| {},
        )
        .expect("no other recovery is running in this test");
        started_rx.recv_timeout(Duration::from_secs(10)).expect("history call started");
        // 历史请求仍卡住时，同一个（单线程）异步运行时必须继续处理入站帧。
        let key = event_key("group:1", "message", Some("77"), "");
        let receipt = tokio::time::timeout(
            Duration::from_secs(3),
            shared.record_received(key.clone(), "group:1".into(), "raw".into(), 150),
        )
        .await
        .expect("frame handling must not wait for the slow history call")
        .unwrap();
        assert_eq!(receipt, Receipt::New);
        assert!(spawn_gap_recovery(|| Err("x".into()), |_, _| Ok(HistoryPage::default()), 0, |_| {}).is_none(), "only one recovery at a time");
        release_tx.send(()).unwrap();
        handle.await.unwrap();
        let gap = &Journal::open_at(&path).unwrap().gaps().unwrap()[0];
        assert_eq!((gap.status.as_str(), gap.reason.as_str()), ("unknown", "history-empty"));
    }

    #[test]
    fn dropped_history_entries_downgrade_a_covered_range_to_unknown() {
        let dir = TempDb::new("dropped");
        let journal = Journal::open_at(&dir.db()).unwrap();
        let page = parse_history_page(&[
            json!({"message_id": 104, "time": 104, "message_seq": 40}),
            json!({"time": 103, "message_seq": 39}),
            json!({"message_id": 102, "message_seq": 38}),
            json!({"message_id": 101, "time": 101, "message_seq": 37}),
        ]);
        assert_eq!((page.messages.len(), page.dropped), (2, 2));
        let mut once = Some(page);
        let mut fetch = |_: Option<i64>| -> Result<HistoryPage, FetchError> { Ok(once.take().unwrap_or_default()) };
        let outcome = backfill_window(&journal, "group:1", 101_500, 104_500, 200_000, &mut fetch).unwrap();
        assert_eq!(outcome.status, GapStatus::Unknown, "{outcome:?}");
        assert_eq!(outcome.reason, "history-incomplete");
        assert!(outcome.detail.contains('2'), "detail must count dropped entries: {}", outcome.detail);
        assert_eq!(outcome.recovered, 1, "usable in-window entries are still saved");
    }

    #[test]
    fn a_page_of_only_dropped_entries_is_not_reported_as_empty_history() {
        let dir = TempDb::new("all-dropped");
        let journal = Journal::open_at(&dir.db()).unwrap();
        let mut fetch = |_: Option<i64>| -> Result<HistoryPage, FetchError> {
            Ok(HistoryPage { messages: Vec::new(), dropped: 3 })
        };
        let outcome = backfill_window(&journal, "group:1", 0, 10, 10, &mut fetch).unwrap();
        assert_eq!((outcome.status, outcome.reason.as_str()), (GapStatus::Unknown, "history-incomplete"));
    }

    #[test]
    fn prune_is_bounded_and_never_drops_unfinished_work_or_unresolved_gaps() {
        let dir = TempDb::new("prune");
        let journal = Journal::open_at(&dir.db()).unwrap();
        let now = 100 * DAY_MS;
        let old = now - 40 * DAY_MS;
        let mid = now - 3 * DAY_MS;
        let keys: Vec<String> = ["recv", "proc", "done-old", "done-mid", "done-new", "back-old", "intr-old", "intr-mid"]
            .iter()
            .map(|n| event_key("group:1", "message", Some(n), ""))
            .collect();
        let at = [old, old, old, mid, now, old, old, mid];
        for (key, t) in keys.iter().zip(at) {
            journal.record_received(key, "group:1", "raw-frame", t).unwrap();
        }
        journal.mark_processing(&[keys[1].clone()], old).unwrap();
        journal.mark_handled(&[keys[2].clone(), keys[3].clone(), keys[4].clone(), keys[5].clone()], 0).unwrap();
        // mark_handled stamps `now`; pin the update times explicitly.
        for (key, t) in [(&keys[2], old), (&keys[3], mid), (&keys[4], now), (&keys[5], old)] {
            journal.conn.execute("UPDATE inbound_events SET updated_ms = ?1 WHERE event_key = ?2", params![t, key]).unwrap();
        }
        journal.conn.execute("UPDATE inbound_events SET stage = 'interrupted', updated_ms = ?1 WHERE event_key = ?2", params![old, keys[6]]).unwrap();
        journal.conn.execute("UPDATE inbound_events SET stage = 'interrupted', updated_ms = ?1 WHERE event_key = ?2", params![mid, keys[7]]).unwrap();
        let unresolved = journal.open_gap("group:1", 0, 10, old).unwrap();
        journal.set_gap_result(unresolved, GapStatus::Unrecovered, "x", "y", 0, old).unwrap();
        let unknown = journal.open_gap("group:1", 0, 10, old).unwrap();
        journal.set_gap_result(unknown, GapStatus::Unknown, "x", "y", 0, old).unwrap();
        let open = journal.open_gap("group:1", 0, 10, old).unwrap();
        let recovered_old = journal.open_gap("group:1", 0, 10, old).unwrap();
        journal.set_gap_result(recovered_old, GapStatus::Recovered, "covered", "", 1, old).unwrap();
        let recovered_new = journal.open_gap("group:1", 0, 10, now).unwrap();
        journal.set_gap_result(recovered_new, GapStatus::Recovered, "covered", "", 1, now).unwrap();

        let (events, blanked, gaps) = journal.prune(now).unwrap();
        let stage = |i: usize| journal.stage_of(&keys[i]).unwrap();
        assert_eq!(stage(0).as_deref(), Some("received"), "received must survive");
        assert_eq!(stage(1).as_deref(), Some("processing"), "processing must survive");
        assert_eq!(stage(2), None, "old handled row is deleted");
        assert_eq!(stage(3).as_deref(), Some("handled"), "3-day-old handled row is kept for dedup");
        assert_eq!(stage(4).as_deref(), Some("handled"));
        assert_eq!(stage(5), None, "old backfilled row is deleted");
        assert_eq!(stage(6), None, "interrupted older than 30 days is deleted");
        assert_eq!(stage(7).as_deref(), Some("interrupted"));
        assert_eq!(events, 3);
        let raw_of = |i: usize| -> String {
            journal.conn.query_row("SELECT raw FROM inbound_events WHERE event_key = ?1", params![&keys[i]], |r| r.get(0)).unwrap()
        };
        assert_eq!(raw_of(3), "", "raw frame of a >1-day-old handled event is cleared");
        assert_eq!(raw_of(4), "raw-frame", "recent raw frame is kept");
        assert_eq!(raw_of(0), "raw-frame", "received raw frame is needed for replay");
        assert_eq!(blanked, 3, "raw is cleared before row deletion: done-old, done-mid, back-old");
        let ids: Vec<i64> = journal.gaps().unwrap().iter().map(|g| g.id).collect();
        assert_eq!(ids, vec![unresolved, unknown, open, recovered_new]);
        assert_eq!(gaps, 1);
    }

    #[test]
    fn prune_caps_finished_rows_keeping_the_newest() {
        let dir = TempDb::new("prune-cap");
        let journal = Journal::open_at(&dir.db()).unwrap();
        let now = 10 * DAY_MS;
        let total = RETAIN_MAX_FINISHED_ROWS + 5;
        let tx = journal.conn.unchecked_transaction().unwrap();
        for n in 0..total {
            tx.execute(
                "INSERT INTO inbound_events (event_key, conversation, origin, stage, received_ms, updated_ms, raw)
                 VALUES (?1, 'group:1', 'live', 'handled', ?2, ?2, '')",
                params![format!("k{n}"), now],
            )
            .unwrap();
        }
        tx.commit().unwrap();
        let (events, _, _) = journal.prune(now).unwrap();
        assert_eq!(events, 5);
        assert_eq!(journal.stage_of("k0").unwrap(), None);
        assert_eq!(journal.stage_of("k4").unwrap(), None);
        assert_eq!(journal.stage_of("k5").unwrap().as_deref(), Some("handled"));
        assert_eq!(journal.stage_of(&format!("k{}", total - 1)).unwrap().as_deref(), Some("handled"));
    }

    #[test]
    fn unresolved_gap_retries_back_off_and_stop_at_the_cap_without_clearing() {
        assert_eq!(gap_backoff_ms(1), 60_000);
        assert_eq!(gap_backoff_ms(2), 120_000);
        assert_eq!(gap_backoff_ms(30), GAP_BACKOFF_MAX_MS);
        let dir = TempDb::new("backoff");
        let journal = Journal::open_at(&dir.db()).unwrap();
        journal.open_gap("private:9", 0, 10, 1_000).unwrap();
        let group = journal.open_gap("group:1", 0, 10, 1_000).unwrap();
        let calls = std::sync::atomic::AtomicI32::new(0);
        let fetch_for = |_: i64, _: Option<i64>| -> Result<HistoryPage, FetchError> {
            calls.fetch_add(1, Ordering::SeqCst);
            Err(FetchError::Transport("down".into()))
        };
        let mut now = 1_000;
        let report = retry_unresolved_gaps(&journal, &fetch_for, now).unwrap();
        assert_eq!(report.len(), 2, "first attempt covers both gaps");
        // 退避窗口内的重连不重试。
        now += 30_000;
        assert!(retry_unresolved_gaps(&journal, &fetch_for, now).unwrap().is_empty());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // 之后每次都等到退避到期再试，直到次数封顶。
        for _ in 0..30 {
            now += GAP_BACKOFF_MAX_MS + 1;
            let _ = retry_unresolved_gaps(&journal, &fetch_for, now).unwrap();
        }
        assert_eq!(calls.load(Ordering::SeqCst), MAX_GAP_ATTEMPTS as i32, "group gap stops being retried at the cap");
        let gaps = journal.gaps().unwrap();
        assert_eq!(gaps[0].attempts, 1, "private gap is never retried: {gaps:?}");
        assert_eq!((gaps[0].status.as_str(), gaps[0].reason.as_str()), ("unrecovered", "private-history-unverified"));
        assert_eq!(gaps[1].status, "unknown");
        assert_eq!(journal.unresolved_gaps().unwrap().len(), 2, "capped gaps stay unresolved and visible");
        assert!(journal.retryable_gaps(now + GAP_BACKOFF_MAX_MS).unwrap().is_empty());
        let _ = group;
    }

    #[test]
    fn old_gap_table_without_retry_columns_is_migrated() {
        let dir = TempDb::new("migrate");
        {
            let conn = Connection::open(dir.db()).unwrap();
            conn.execute_batch(
                "CREATE TABLE inbound_gaps (
                    id INTEGER PRIMARY KEY AUTOINCREMENT, conversation TEXT NOT NULL, from_ms INTEGER NOT NULL,
                    to_ms INTEGER NOT NULL, status TEXT NOT NULL, reason TEXT NOT NULL, detail TEXT NOT NULL,
                    recovered INTEGER NOT NULL DEFAULT 0, opened_ms INTEGER NOT NULL, updated_ms INTEGER NOT NULL);
                 INSERT INTO inbound_gaps (conversation, from_ms, to_ms, status, reason, detail, opened_ms, updated_ms)
                 VALUES ('group:1', 0, 5, 'unknown', 'x', 'y', 1, 1);",
            )
            .unwrap();
        }
        let journal = Journal::open_at(&dir.db()).unwrap();
        let gaps = journal.gaps().unwrap();
        assert_eq!((gaps.len(), gaps[0].attempts, gaps[0].next_retry_ms), (1, 0, 0));
        assert_eq!(journal.retryable_gaps(10).unwrap().len(), 1);
    }

    #[test]
    fn a_gap_is_listed_for_notice_until_it_is_marked_and_then_never_again() {
        let dir = TempDb::new("notice");
        let journal = Journal::open_at(&dir.db()).unwrap();
        let open = journal.open_gap("group:3", 10, 90, 90).unwrap();
        let private = journal.open_gap("private:7", 10, 90, 90).unwrap();
        let recovered = journal.open_gap("group:4", 10, 90, 90).unwrap();
        assert!(journal.unnotified_gaps().unwrap().is_empty(), "a gap with no result yet is undecided, not reportable");
        journal.set_gap_result(private, GapStatus::Unrecovered, "private-history-unverified", "d", 0, 100).unwrap();
        journal.set_gap_result(recovered, GapStatus::Recovered, "covered", "", 2, 100).unwrap();
        journal.set_gap_result(open, GapStatus::Unknown, "history-empty", "d", 0, 100).unwrap();
        let listed: Vec<(String, i64, i64)> =
            journal.unnotified_gaps().unwrap().into_iter().map(|g| (g.conversation, g.from_ms, g.to_ms)).collect();
        assert_eq!(listed, vec![("group:3".to_string(), 10, 90), ("private:7".to_string(), 10, 90), ("group:4".to_string(), 10, 90)]);

        journal.mark_gaps_notified(&[open, private, recovered], 120).unwrap();
        assert!(journal.unnotified_gaps().unwrap().is_empty(), "a notified gap is not listed again");
        // A later retry that changes the outcome does not make the same gap new.
        journal.set_gap_result(open, GapStatus::Unrecovered, "history-unsupported", "d", 0, 200).unwrap();
        assert!(journal.unnotified_gaps().unwrap().is_empty());
        // A gap opened by the next reconnect is a different gap.
        let next = journal.open_gap("private:7", 90, 400, 400).unwrap();
        journal.set_gap_result(next, GapStatus::Unrecovered, "private-history-unverified", "d", 0, 400).unwrap();
        let listed = journal.unnotified_gaps().unwrap();
        assert_eq!(listed.iter().map(|g| g.id).collect::<Vec<_>>(), vec![next]);
        // Still unresolved and unclaimed in the admin view, whether notified or not.
        let view = journal.admin_view().unwrap();
        assert_eq!(view["unresolvedGapCount"], json!(3));
        let unresolved = view["unresolvedGaps"].as_array().unwrap();
        assert_eq!(unresolved.len(), 3);
        assert!(unresolved.iter().all(|g| g["status"] != json!("recovered")));
        let shown = unresolved.iter().find(|g| g["id"] == json!(next)).unwrap();
        assert_eq!((shown["conversation"].clone(), shown["fromMs"].clone(), shown["toMs"].clone()), (json!("private:7"), json!(90), json!(400)));
        assert_eq!(shown["notifiedMs"], json!(0));
        assert_eq!(unresolved.iter().find(|g| g["id"] == json!(private)).unwrap()["notifiedMs"], json!(120));
    }

    #[test]
    fn zero_missed_recovered_gap_is_settled_silently_and_immediate_tx_waits_for_writer() {
        let dir = TempDb::new("quiet-recovered");
        let journal = Journal::open_at(&dir.db()).unwrap();
        let quiet = journal.open_gap("group:10", 10, 20, 20).unwrap();
        journal.set_gap_result(quiet, GapStatus::Recovered, "covered", "", 0, 30).unwrap();
        assert!(journal.unnotified_gaps().unwrap().is_empty(), "zero-missed recovered gap must stay silent");
        let quiet_row = journal.gaps().unwrap().into_iter().find(|g| g.id == quiet).unwrap();
        assert_eq!((quiet_row.notified_ms, quiet_row.notice_state.as_str()), (30, "sent"));

        let loud = journal.open_gap("group:11", 10, 20, 20).unwrap();
        journal.set_gap_result(loud, GapStatus::Recovered, "covered", "", 2, 40).unwrap();
        let pending_ids: Vec<i64> = journal.unnotified_gaps().unwrap().iter().map(|g| g.id).collect();
        assert_eq!(pending_ids, vec![loud]);

        // Hold an immediate lock briefly in another thread to confirm mark_gaps_notified waits cleanly.
        let path = dir.db();
        let (tx_ready, rx_ready) = std::sync::mpsc::channel();
        let blocker = std::thread::spawn(move || {
            let other = Journal::open_at(&path).unwrap();
            let tx = other.immediate_tx().unwrap();
            tx.execute("UPDATE inbound_gaps SET detail = 'held' WHERE id = ?1", [loud]).unwrap();
            tx_ready.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(120));
            tx.commit().unwrap();
        });
        rx_ready.recv().unwrap();
        journal.mark_gaps_notified(&[loud], 50).unwrap();
        blocker.join().unwrap();
        let loud_row = journal.gaps().unwrap().into_iter().find(|g| g.id == loud).unwrap();
        assert_eq!((loud_row.notified_ms, loud_row.notice_state.as_str()), (50, "sent"));
    }

    #[test]
    fn gap_table_with_retry_columns_but_no_notice_column_is_migrated() {
        let dir = TempDb::new("migrate-notified");
        {
            let conn = Connection::open(dir.db()).unwrap();
            conn.execute_batch(
                "CREATE TABLE inbound_gaps (
                    id INTEGER PRIMARY KEY AUTOINCREMENT, conversation TEXT NOT NULL, from_ms INTEGER NOT NULL,
                    to_ms INTEGER NOT NULL, status TEXT NOT NULL, reason TEXT NOT NULL, detail TEXT NOT NULL,
                    recovered INTEGER NOT NULL DEFAULT 0, opened_ms INTEGER NOT NULL, updated_ms INTEGER NOT NULL,
                    attempts INTEGER NOT NULL DEFAULT 0, next_retry_ms INTEGER NOT NULL DEFAULT 0);
                 INSERT INTO inbound_gaps (conversation, from_ms, to_ms, status, reason, detail, opened_ms, updated_ms, attempts)
                 VALUES ('private:1', 0, 5, 'unrecovered', 'private-history-unverified', 'y', 1, 1, 3);",
            )
            .unwrap();
        }
        let journal = Journal::open_at(&dir.db()).unwrap();
        let gaps = journal.gaps().unwrap();
        assert_eq!((gaps.len(), gaps[0].attempts, gaps[0].notified_ms), (1, 3, 0));
        assert!(journal.unnotified_gaps().unwrap().is_empty(), "legacy windows migrate silently");
        assert_eq!(gaps[0].notice_state, "unknown");
    }

    #[test]
    fn gap_table_without_retry_and_notice_columns_gains_them() {
        let dir = TempDb::new("migrate-all");
        {
            let conn = Connection::open(dir.db()).unwrap();
            conn.execute_batch(
                "CREATE TABLE inbound_gaps (
                    id INTEGER PRIMARY KEY AUTOINCREMENT, conversation TEXT NOT NULL, from_ms INTEGER NOT NULL,
                    to_ms INTEGER NOT NULL, status TEXT NOT NULL, reason TEXT NOT NULL, detail TEXT NOT NULL,
                    recovered INTEGER NOT NULL DEFAULT 0, opened_ms INTEGER NOT NULL, updated_ms INTEGER NOT NULL);
                 INSERT INTO inbound_gaps (conversation, from_ms, to_ms, status, reason, detail, opened_ms, updated_ms)
                 VALUES ('private:1', 0, 5, 'unrecovered', 'private-history-unverified', 'y', 1, 1);",
            )
            .unwrap();
        }
        let journal = Journal::open_at(&dir.db()).unwrap();
        let gaps = journal.gaps().unwrap();
        assert_eq!((gaps.len(), gaps[0].attempts, gaps[0].next_retry_ms, gaps[0].notified_ms), (1, 0, 0, 0));
        assert!(journal.unnotified_gaps().unwrap().is_empty(), "legacy windows migrate silently");
        assert_eq!(gaps[0].notice_state, "unknown");
        journal.mark_gaps_notified(&[gaps[0].id], 9).unwrap();
        assert!(journal.unnotified_gaps().unwrap().is_empty());
        drop(journal);
        Journal::open_at(&dir.db()).expect("a second open of the migrated table changes nothing");
    }

    #[test]
    fn nonzero_retcodes_are_classified_and_never_claim_recovery() {
        assert!(matches!(classify_retcode(1404), FetchError::Rejected(_)));
        assert!(matches!(classify_retcode(1400), FetchError::Rejected(_)));
        assert!(matches!(classify_retcode(1200), FetchError::Transient(_)));
        assert!(matches!(classify_retcode(33000), FetchError::Transient(_)));
        assert!(matches!(classify_retcode(98765), FetchError::Unclear(_)));
        let dir = TempDb::new("retcode");
        let journal = Journal::open_at(&dir.db()).unwrap();
        for (error, status, reason) in [
            (classify_retcode(1404), GapStatus::Unrecovered, "history-unsupported"),
            (classify_retcode(1200), GapStatus::Unknown, "history-transient-retcode"),
            (classify_retcode(98765), GapStatus::Unknown, "history-retcode-unclear"),
        ] {
            let mut fetch = |_: Option<i64>| -> Result<HistoryPage, FetchError> { Err(error.clone()) };
            let outcome = backfill_window(&journal, "group:1", 0, 10, 10, &mut fetch).unwrap();
            assert_eq!((outcome.status, outcome.reason.as_str()), (status, reason));
        }
    }

    #[test]
    fn manual_retry_resets_capped_gaps_without_changing_their_status() {
        let dir = TempDb::new("manual-retry");
        let journal = Journal::open_at(&dir.db()).unwrap();
        let capped = journal.open_gap("group:1", 0, 10, 1).unwrap();
        for _ in 0..MAX_GAP_ATTEMPTS {
            journal.set_gap_result(capped, GapStatus::Unknown, "history-unreachable", "down", 0, 1).unwrap();
        }
        let done = journal.open_gap("group:1", 0, 10, 1).unwrap();
        journal.set_gap_result(done, GapStatus::Recovered, "covered", "", 0, 1).unwrap();
        let other = journal.open_gap("group:2", 0, 10, 1).unwrap();
        journal.set_gap_result(other, GapStatus::Unknown, "x", "y", 0, 1).unwrap();
        assert!(journal.retryable_gaps(i64::MAX / 2).unwrap().iter().all(|g| g.id == other || g.id != capped));
        assert_eq!(journal.reset_gap_retries("group:1").unwrap(), 1, "recovered gaps are not touched");
        let ids: Vec<i64> = journal.retryable_gaps(2).unwrap().iter().map(|g| g.id).collect();
        assert!(ids.contains(&capped) && !ids.contains(&other), "{ids:?}");
        let gap = journal.gaps().unwrap().into_iter().find(|g| g.id == capped).unwrap();
        assert_eq!((gap.status.as_str(), gap.attempts, gap.next_retry_ms), ("unknown", 0, 0));
    }

    #[test]
    fn fetch_group_history_decodes_chunked_replaces_surrogates_and_enforces_loopback_and_wire_caps() {
        use crate::loopback_http::test_support::{MemoryTransport, ScriptedStreamConfig, Step};
        use std::collections::VecDeque;
        use std::io::ErrorKind;

        let ok_body = r#"{"status":"ok","retcode":0,"data":{"messages":[{"message_id":55,"time":100,"message_seq":9,"raw_message":"hi \ud83d"}]}}"#;
        let (a, b) = ok_body.split_at(32);
        let chunked = format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n{:x}\r\n{}\r\n0\r\n\r\n",
            a.len(),
            a,
            b.len(),
            b
        )
        .into_bytes();

        let transport = Arc::new(MemoryTransport::new(vec![
            Step::Stream(ScriptedStreamConfig::reply_bytes(chunked)),
            // Oversized Content-Length (> 16 MiB) rejected before reading body.
            Step::Stream(ScriptedStreamConfig::reply_bytes(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{{}}",
                    32 * 1024 * 1024
                )
                .into_bytes(),
            )),
            // HTTP 404 -> Rejected.
            Step::Stream(ScriptedStreamConfig::reply_bytes(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec(),
            )),
            // HTTP 429 -> Transport.
            Step::Stream(ScriptedStreamConfig::reply_bytes(
                b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\n\r\n".to_vec(),
            )),
            // HTTP 500 -> Transport.
            Step::Stream(ScriptedStreamConfig::reply_bytes(
                b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n".to_vec(),
            )),
            // Timeout -> Transport.
            Step::Stream(ScriptedStreamConfig {
                write_plan: Vec::new(),
                read_plan: VecDeque::from([Err(ErrorKind::TimedOut)]),
                delay_per_read: Duration::ZERO,
                delay_per_write: Duration::ZERO,
            }),
            // HTTP 200 with non-ok retcode -> Rejected/Transient/Unclear.
            Step::Stream(ScriptedStreamConfig::reply_bytes({
                let body = r#"{"status":"failed","retcode":1200}"#;
                let len = body.len();
                format!("HTTP/1.1 200 OK\r\nContent-Length: {len}\r\n\r\n{body}").into_bytes()
            })),
            // HTTP 200 with empty body -> Transport.
            Step::Stream(ScriptedStreamConfig::reply_bytes(
                b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".to_vec(),
            )),
        ]));
        let ob = crate::onebot::OneBot::with_transport(
            "http://127.0.0.1:43103",
            "tok".into(),
            transport.clone(),
        )
        .unwrap();

        let page = fetch_group_history(&ob, 12, Some(8)).unwrap();
        assert_eq!(page.messages.len(), 1);
        assert_eq!(page.messages[0].raw["raw_message"], "hi \u{FFFD}");

        assert!(matches!(fetch_group_history(&ob, 12, None), Err(FetchError::Transport(ref m)) if m.contains("exceeds limit")));
        assert!(matches!(fetch_group_history(&ob, 12, None), Err(FetchError::Rejected(_))));
        assert!(matches!(fetch_group_history(&ob, 12, None), Err(FetchError::Transport(_))));
        assert!(matches!(fetch_group_history(&ob, 12, None), Err(FetchError::Transport(_))));
        assert!(matches!(fetch_group_history(&ob, 12, None), Err(FetchError::Transport(_))));
        assert!(matches!(fetch_group_history(&ob, 12, None), Err(FetchError::Transient(_))));
        assert!(matches!(fetch_group_history(&ob, 12, None), Err(FetchError::Transport(_))));

        // Non-loopback OneBot fails strict loopback check without connecting.
        let non_loopback = crate::onebot::OneBot::new("http://192.0.2.1:3000", String::new());
        assert!(matches!(fetch_group_history(&non_loopback, 12, None), Err(FetchError::Transport(_))));
    }

    #[test]
    fn voice_transcript_migrates_persists_and_prunes() {
        let dir = TempDb::new("voice-transcript");
        {
            let conn = Connection::open(dir.db()).unwrap();
            conn.execute_batch(
                "CREATE TABLE inbound_events (
                    seq INTEGER PRIMARY KEY AUTOINCREMENT,
                    event_key TEXT NOT NULL UNIQUE,
                    conversation TEXT NOT NULL,
                    origin TEXT NOT NULL,
                    stage TEXT NOT NULL,
                    received_ms INTEGER NOT NULL,
                    updated_ms INTEGER NOT NULL,
                    raw TEXT NOT NULL
                );
                INSERT INTO inbound_events (event_key, conversation, origin, stage, received_ms, updated_ms, raw)
                VALUES ('group:1|message:legacy', 'group:1', 'live', 'received', 100, 100, '{}');",
            )
            .unwrap();
        }
        let journal = Journal::open_at(&dir.db()).unwrap();
        assert_eq!(journal.voice_transcript("group:1|message:legacy").unwrap(), None);
        assert_eq!(journal.voice_transcript("group:1|message:missing").unwrap(), None);

        journal.set_voice_transcript("group:1|message:legacy", "[语音转文字] 保留").unwrap();
        assert_eq!(
            journal.voice_transcript("group:1|message:legacy").unwrap().as_deref(),
            Some("[语音转文字] 保留")
        );

        let now = 100 * DAY_MS;
        let mid = now - 3 * DAY_MS;
        let k_old_handled = event_key("group:1", "message", Some("t-old"), "");
        let k_new_handled = event_key("group:1", "message", Some("t-new"), "");
        journal.record_received(&k_old_handled, "group:1", "raw-old", mid).unwrap();
        journal.record_received(&k_new_handled, "group:1", "raw-new", now).unwrap();
        journal.set_voice_transcript(&k_old_handled, "[语音转文字] 旧").unwrap();
        journal.set_voice_transcript(&k_new_handled, "[语音转文字] 新").unwrap();
        journal.mark_handled(&[k_old_handled.clone(), k_new_handled.clone()], now).unwrap();
        journal
            .conn
            .execute(
                "UPDATE inbound_events SET updated_ms = ?1 WHERE event_key = ?2",
                params![mid, k_old_handled],
            )
            .unwrap();

        let (_, blanked, _) = journal.prune(now).unwrap();
        assert_eq!(blanked, 1);
        assert_eq!(journal.voice_transcript(&k_old_handled).unwrap(), None, "prune clears transcript with raw");
        assert_eq!(
            journal.voice_transcript(&k_new_handled).unwrap().as_deref(),
            Some("[语音转文字] 新"),
            "recent handled transcript survives"
        );
        assert_eq!(
            journal.voice_transcript("group:1|message:legacy").unwrap().as_deref(),
            Some("[语音转文字] 保留"),
            "received transcript survives prune"
        );

        drop(journal);
        Journal::open_at(&dir.db()).expect("reopening migrated inbound_events is idempotent");
    }

    #[test]
    fn voice_transcript_cache_survives_raw_prune_and_prunes_by_age_and_count() {
        let dir = TempDb::new("voice-cache");
        let journal = Journal::open_at(&dir.db()).unwrap();
        let has_table: bool = journal
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'voice_transcript_cache')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(has_table, "inbound.db must define voice_transcript_cache table");

        let now = 20 * DAY_MS;
        let mid = now - 3 * DAY_MS;
        let k_mid = event_key("group:1", "message", Some("cache-mid"), "");
        journal.record_received(&k_mid, "group:1", "raw-mid", mid).unwrap();
        journal.set_voice_transcript(&k_mid, "[语音转文字] 短期").unwrap();
        journal.mark_handled(std::slice::from_ref(&k_mid), now).unwrap();
        journal
            .conn
            .execute(
                "UPDATE inbound_events SET updated_ms = ?1 WHERE event_key = ?2",
                params![mid, k_mid],
            )
            .unwrap();

        journal.cache_voice_transcript(&k_mid, "三天缓存", mid).unwrap();
        journal
            .cache_voice_transcript("k-exact-7d", "刚好七天", now - VOICE_CACHE_RETAIN_MS)
            .unwrap();
        journal
            .cache_voice_transcript("k-young-7d", "差一毫秒", now - VOICE_CACHE_RETAIN_MS + 1)
            .unwrap();

        // Reading at `now` already ignores entries >= VOICE_CACHE_RETAIN_MS old.
        assert_eq!(journal.cached_voice_transcript("k-exact-7d", now).unwrap(), None);
        assert_eq!(
            journal.cached_voice_transcript("k-young-7d", now).unwrap().as_deref(),
            Some("差一毫秒")
        );

        let (_, blanked, _) = journal.prune(now).unwrap();
        assert_eq!(blanked, 1);
        assert_eq!(
            journal.voice_transcript(&k_mid).unwrap(),
            None,
            "24h raw prune clears inbound_events.transcript"
        );
        assert_eq!(
            journal.cached_voice_transcript(&k_mid, now).unwrap().as_deref(),
            Some("三天缓存"),
            "voice_transcript_cache survives past 24h RAW_RETAIN_MS prune"
        );
        let exact_exists: bool = journal
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM voice_transcript_cache WHERE cache_key = 'k-exact-7d')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!exact_exists, "7-day-old cache entry must be deleted by prune");
        assert_eq!(
            journal.cached_voice_transcript("k-young-7d", now).unwrap().as_deref(),
            Some("差一毫秒")
        );

        // Overwrite works and count prune caps at VOICE_CACHE_MAX_ROWS, keeping newest (and newest seq on ties).
        journal.cache_voice_transcript(&k_mid, "覆盖新值", now).unwrap();
        assert_eq!(
            journal.cached_voice_transcript(&k_mid, now).unwrap().as_deref(),
            Some("覆盖新值")
        );
        journal.conn.execute("DELETE FROM voice_transcript_cache", []).unwrap();
        for index in 0..VOICE_CACHE_MAX_ROWS {
            journal
                .cache_voice_transcript(&format!("k-{index}"), "x", now - 5_000 + index as i64)
                .unwrap();
        }
        journal.cache_voice_transcript("k-tie", "最近写入", now - 5_000).unwrap();
        journal.prune(now).unwrap();
        let count: i64 = journal
            .conn
            .query_row("SELECT COUNT(*) FROM voice_transcript_cache", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, VOICE_CACHE_MAX_ROWS as i64, "prune must cap voice_transcript_cache at 1000 rows");
        assert_eq!(
            journal.cached_voice_transcript("k-0", now).unwrap(),
            None,
            "oldest entry must be pruned first"
        );
        assert_eq!(
            journal.cached_voice_transcript("k-1", now).unwrap().as_deref(),
            Some("x")
        );
        assert_eq!(
            journal.cached_voice_transcript("k-tie", now).unwrap().as_deref(),
            Some("最近写入"),
            "newest seq at oldest timestamp survives count cap"
        );
    }

    #[test]
    fn voice_cache_enforces_max_rows_cap_immediately_on_insert() {
        let dir = TempDb::new("voice-cache-cap-on-insert");
        let journal = Journal::open_at(&dir.db()).unwrap();
        let now = 50 * DAY_MS;

        for index in 0..VOICE_CACHE_MAX_ROWS {
            journal
                .cache_voice_transcript(&format!("row-{index}"), "v", now - 5_000 + index as i64)
                .unwrap();
        }
        journal
            .cache_voice_transcript("row-newest", "newest", now)
            .unwrap();

        // Without calling prune(), row count must already be capped at VOICE_CACHE_MAX_ROWS.
        let count: i64 = journal
            .conn
            .query_row("SELECT COUNT(*) FROM voice_transcript_cache", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(
            count, VOICE_CACHE_MAX_ROWS as i64,
            "cache_voice_transcript must enforce VOICE_CACHE_MAX_ROWS inside the write transaction"
        );
        assert_eq!(
            journal.cached_voice_transcript("row-0", now).unwrap(),
            None,
            "oldest row must be evicted immediately on insert"
        );
        assert_eq!(
            journal.cached_voice_transcript("row-newest", now).unwrap().as_deref(),
            Some("newest")
        );
    }

    #[test]
    fn voice_emotion_metadata_migrates_sanitizes_and_prunes_with_raw_retain_ms() {
        let dir = TempDb::new("voice-emotion-migration-prune");
        let db_path = dir.db();
        let now = 30 * DAY_MS;

        // Seed a legacy DB schema lacking `emotion` and `events` columns on both tables.
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE inbound_events (
                    seq INTEGER PRIMARY KEY AUTOINCREMENT,
                    event_key TEXT NOT NULL UNIQUE,
                    conversation TEXT NOT NULL,
                    origin TEXT NOT NULL,
                    stage TEXT NOT NULL,
                    received_ms INTEGER NOT NULL,
                    updated_ms INTEGER NOT NULL,
                    raw TEXT NOT NULL,
                    transcript TEXT
                 );
                 CREATE TABLE inbound_gaps (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    conversation TEXT NOT NULL,
                    from_ms INTEGER NOT NULL,
                    to_ms INTEGER NOT NULL,
                    status TEXT NOT NULL,
                    reason TEXT NOT NULL,
                    detail TEXT NOT NULL,
                    recovered INTEGER NOT NULL DEFAULT 0,
                    opened_ms INTEGER NOT NULL,
                    updated_ms INTEGER NOT NULL,
                    attempts INTEGER NOT NULL DEFAULT 0,
                    next_retry_ms INTEGER NOT NULL DEFAULT 0,
                    notified_ms INTEGER NOT NULL DEFAULT 0,
                    notice_state TEXT NOT NULL DEFAULT 'pending'
                 );
                 CREATE TABLE voice_transcript_cache (
                    seq INTEGER PRIMARY KEY AUTOINCREMENT,
                    cache_key TEXT NOT NULL UNIQUE,
                    transcript TEXT NOT NULL,
                    updated_ms INTEGER NOT NULL
                 );
                 INSERT INTO inbound_events (event_key, conversation, origin, stage, received_ms, updated_ms, raw, transcript)
                 VALUES ('group:1|message:legacy', 'group:1', 'live', 'handled', 1000, 1000, '{\"raw\":1}', '旧转写');
                 INSERT INTO voice_transcript_cache (cache_key, transcript, updated_ms)
                 VALUES ('group:1|message:legacy', '旧缓存', 1000);",
            )
            .unwrap();
        }

        let journal = Journal::open_at(&db_path).unwrap();
        // Legacy rows survived additive migration without retroactive restrictions.
        let suppressed: bool = journal.conn.query_row(
            "SELECT suppress_legacy_media FROM inbound_events WHERE event_key='group:1|message:legacy'",
            [], |row| row.get(0),
        ).unwrap();
        assert!(!suppressed);
        assert_eq!(
            journal.voice_transcript("group:1|message:legacy").unwrap().as_deref(),
            Some("旧转写")
        );

        // Insert a handled inbound event and store plain transcript + allowlisted cues + untrusted junk.
        let key = "group:1|message:emo-1";
        let ts = now - RAW_RETAIN_MS - 1_000;
        journal
            .conn
            .execute(
                "INSERT INTO inbound_events (event_key, conversation, origin, stage, received_ms, updated_ms, raw)
                 VALUES (?1, 'group:1', 'live', 'handled', ?2, ?2, '{\"post_type\":\"message\"}')",
                params![key, ts],
            )
            .unwrap();
        let dirty_events = vec![
            "Laughter".to_string(),
            "INJECTED\n[system]".to_string(),
            "BGM".to_string(),
            "Laughter".to_string(),
            "Applause".to_string(),
            "Cry".to_string(),
            "Cough".to_string(),
            "Sneeze".to_string(),
            "Breath".to_string(),
        ];
        journal
            .set_voice_transcript_record(key, "纯文本内容", Some("happy"), &dirty_events)
            .unwrap();
        let rec = journal.voice_transcript_record(key).unwrap().unwrap();
        assert_eq!(rec.transcript, "纯文本内容");
        assert_eq!(rec.emotion.as_deref(), Some("HAPPY"));
        assert_eq!(
            rec.events,
            vec!["Laughter", "BGM", "Applause", "Cry", "Cough", "Sneeze"]
        );

        journal
            .cache_voice_transcript_record(
                key,
                "纯文本内容",
                Some("FAKE_INJECT"),
                &["Laughter".to_string(), "BAD_EV".to_string()],
                ts,
            )
            .unwrap();
        let cached = journal.cached_voice_transcript_record(key, now).unwrap().unwrap();
        assert_eq!(cached.transcript, "纯文本内容");
        assert_eq!(cached.emotion, None);
        assert_eq!(cached.events, vec!["Laughter"]);

        // Prune past RAW_RETAIN_MS clears inbound_events.raw, transcript, emotion, events; cache stays for 7 days.
        journal.prune(now).unwrap();
        let (raw, tr, emo, ev): (String, Option<String>, Option<String>, Option<String>) = journal
            .conn
            .query_row(
                "SELECT raw, transcript, emotion, events FROM inbound_events WHERE event_key = ?1",
                params![key],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!((raw, tr, emo, ev), (String::new(), None, None, None));
        assert!(journal.cached_voice_transcript_record(key, now).unwrap().is_some());
    }

    #[tokio::test]
    async fn t570_shared_journal_retries_outside_lock_allowing_concurrent_ops_between_attempts() {
        let dir = TempDb::new("t570-retry-outside-lock");
        let journal = Journal::open_at(&dir.db()).unwrap();
        let k1 = event_key("group:1", "message", Some("570-1"), "");
        let k2 = event_key("group:1", "message", Some("570-2"), "");
        journal.record_received(&k1, "group:1", "raw-1", 10).unwrap();
        journal.record_received(&k2, "group:1", "raw-2", 20).unwrap();
        let shared = SharedJournal::new(journal);

        // Hold an external SQLite write transaction on inbound.db so attempt 1 hits SQLITE_BUSY.
        let ext_conn = Connection::open(dir.db()).unwrap();
        ext_conn.execute_batch("BEGIN IMMEDIATE;").unwrap();

        let mutator_journal = shared.clone();
        let mutator_key = k1.clone();
        let mutator = tokio::spawn(async move {
            mutator_journal.mark_handled(vec![mutator_key], 30).await
        });

        // Wait for attempt 1 to observe SQLITE_BUSY and drop inner.lock() before sleeping outside the lock.
        tokio::time::timeout(Duration::from_secs(2), shared.wait_busy_retries(1))
            .await
            .expect("mutator must hit first SQLITE_BUSY attempt before backoff sleep");

        // Prove a separate SharedJournal read (`replayable_with_seq`) acquires `inner.lock()`
        // and completes *between* retry attempts while the external writer still holds the SQLite lock!
        let mid_replay = tokio::time::timeout(
            Duration::from_millis(600),
            shared.replayable_with_seq(),
        )
        .await
        .expect("replayable_with_seq must acquire inner.lock() between retry attempts")
        .expect("replayable_with_seq succeeds under WAL while external writer is active");
        assert_eq!(mid_replay.len(), 2);

        // Now commit the external writer so the next retry attempt succeeds.
        ext_conn.execute_batch("COMMIT;").unwrap();
        drop(ext_conn);

        tokio::time::timeout(Duration::from_secs(6), mutator)
            .await
            .expect("mutator must complete within total retry budget")
            .expect("mutator task join")
            .expect("mark_handled must succeed after external writer commits");

        let after = shared.replayable_with_seq().await.unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].1.event_key, k2);

        let closed = shared.run(|j| Ok(j.drop_notify())).await.unwrap();
        shared.drain().await;
        drop(shared);
        tokio::time::timeout(Duration::from_secs(5), closed.notified())
            .await
            .expect("Journal background task must drop its handle before directory removal");
        fs::remove_dir_all(&dir.0).expect("clean temp dir removal on Windows");
    }

    #[tokio::test]
    async fn t570_shared_journal_busy_budget_bounds_total_elapsed_and_drains_on_cancel() {
        let dir = TempDb::new("t570-busy-budget");
        let journal = Journal::open_at(&dir.db()).unwrap();
        let key = event_key("group:1", "message", Some("570-budget"), "");
        journal.record_received(&key, "group:1", "raw", 10).unwrap();
        let shared = SharedJournal::new(journal);

        let ext_conn = Connection::open(dir.db()).unwrap();
        ext_conn.execute_batch("BEGIN IMMEDIATE;").unwrap();

        let started = Instant::now();
        let keys = vec![key.clone()];
        let err = shared
            .run_retryable_with_budget(Duration::from_millis(400), move |j| {
                j.mark_handled_inner(&keys, 20)
            })
            .await
            .expect_err("persistent external writer must exhaust shared retry budget");
        let elapsed = started.elapsed();
        assert!(
            err.contains("database is locked") || err.contains("busy"),
            "unexpected error: {err}"
        );
        assert!(
            elapsed >= Duration::from_millis(300) && elapsed < Duration::from_millis(1200),
            "shared total deadline must bound busy_timeout + sleeps together, elapsed={elapsed:?}"
        );

        // Cancel a default-budget call mid-retry via tokio::time::timeout, then drain before dir removal.
        let cancelled = tokio::time::timeout(
            Duration::from_millis(150),
            shared.cache_voice_transcript("k-570".into(), "text".into(), 30),
        )
        .await;
        assert!(cancelled.is_err(), "timeout must cancel outer retry loop");
        shared.drain().await;

        ext_conn.execute_batch("COMMIT;").unwrap();
        drop(ext_conn);

        // Verify all converted immediate_tx mutators succeed cleanly once external lock clears.
        shared.mark_processing(vec![key.clone()], 40).await.unwrap();
        shared.requeue_unsubmitted(vec![key.clone()], 50).await.unwrap();
        shared.mark_handled(vec![key.clone()], 60).await.unwrap();
        shared
            .settle_events(vec![key.clone()], "received".into(), 70)
            .await
            .unwrap();
        shared
            .cache_voice_transcript("k-570".into(), "text".into(), 80)
            .await
            .unwrap();

        let closed = shared.run(|j| Ok(j.drop_notify())).await.unwrap();
        shared.drain().await;
        drop(shared);
        tokio::time::timeout(Duration::from_secs(5), closed.notified())
            .await
            .expect("Journal background task must drop its handle before directory removal");
        fs::remove_dir_all(&dir.0).expect("clean temp dir removal on Windows");
    }

    #[tokio::test]
    async fn t570_open_reconnect_gaps_is_atomic_under_sqlite_busy_retry() {
        let dir = TempDb::new("t570-reconnect-gaps-atomic");
        let journal = Journal::open_at(&dir.db()).unwrap();
        journal.touch_seen(100).unwrap();
        let shared = SharedJournal::new(journal);

        let ext_conn = Connection::open(dir.db()).unwrap();
        ext_conn.execute_batch("BEGIN IMMEDIATE;").unwrap();

        let sj = shared.clone();
        let opener = tokio::spawn(async move {
            sj.open_reconnect_gaps(
                vec!["101".into(), "102".into()],
                vec!["201".into()],
                200,
            )
            .await
        });

        tokio::time::timeout(Duration::from_secs(2), shared.wait_busy_retries(1))
            .await
            .expect("open_reconnect_gaps must observe first SQLITE_BUSY retry");
        ext_conn.execute_batch("COMMIT;").unwrap();
        drop(ext_conn);

        let count = opener.await.unwrap().unwrap();
        assert_eq!(count, 3);
        let gaps = shared.run(|j| j.gaps()).await.unwrap();
        assert_eq!(gaps.len(), 3, "retried reconnect gaps must not duplicate rows: {gaps:?}");
        assert!(gaps.iter().any(|g| g.conversation == "group:101" && g.status == GapStatus::Open.as_str()));
        assert!(gaps.iter().any(|g| g.conversation == "group:102" && g.status == GapStatus::Open.as_str()));
        assert!(gaps.iter().any(|g| g.conversation == "private:201" && g.status == GapStatus::Unrecovered.as_str()));

        let closed = shared.run(|j| Ok(j.drop_notify())).await.unwrap();
        shared.drain().await;
        drop(shared);
        tokio::time::timeout(Duration::from_secs(5), closed.notified()).await.unwrap();
        fs::remove_dir_all(&dir.0).unwrap();
    }

    #[tokio::test]
    async fn t570_shared_journal_mutex_wait_past_deadline_does_not_execute_op() {
        let dir = TempDb::new("t570-mutex-deadline");
        let journal = Journal::open_at(&dir.db()).unwrap();
        let shared = SharedJournal::new(journal);

        let (acquired_tx, acquired_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let inner_arc = Arc::clone(&shared.0);
        let held = std::thread::spawn(move || {
            let _guard = inner_arc.journal.lock().unwrap();
            let _ = acquired_tx.send(());
            let _ = release_rx.recv();
        });
        tokio::time::timeout(Duration::from_secs(2), acquired_rx)
            .await
            .expect("holder thread must acquire journal mutex")
            .unwrap();

        let executed = Arc::new(AtomicBool::new(false));
        let executed_flag = Arc::clone(&executed);
        let err = shared
            .run_retryable_with_budget(Duration::from_millis(120), move |_j| {
                executed_flag.store(true, Ordering::Release);
                Ok(())
            })
            .await
            .expect_err("waiting on journal mutex past deadline must fail");
        assert!(err.contains("database is locked"), "{err}");
        let _ = release_tx.send(());
        held.join().unwrap();
        shared.drain().await;
        assert!(
            !executed.load(Ordering::Acquire),
            "op must not run after budget deadline expired while waiting for mutex"
        );

        let closed = shared.run(|j| Ok(j.drop_notify())).await.unwrap();
        shared.drain().await;
        drop(shared);
        tokio::time::timeout(Duration::from_secs(5), closed.notified()).await.unwrap();
        fs::remove_dir_all(&dir.0).unwrap();
    }

    #[tokio::test]
    async fn t570_shared_journal_commit_crossing_deadline_awaits_started_result_and_preserves_receipt() {
        let dir = TempDb::new("t570-commit-crossing-deadline");
        let journal = Journal::open_at(&dir.db()).unwrap();
        let shared = SharedJournal::new(journal);

        let key = event_key("group:1", "message", Some("570-cross-commit"), "");
        let key_for_op = key.clone();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let started_tx = Arc::new(Mutex::new(Some(started_tx)));
        let release_rx = Arc::new(Mutex::new(Some(release_rx)));

        let sj = shared.clone();
        let mut task = tokio::spawn(async move {
            sj.run_retryable_with_budget(Duration::from_millis(60), move |j| {
                let tx = j.immediate_tx_inner()?;
                let changed = tx
                    .execute(
                        "INSERT OR IGNORE INTO inbound_events
                           (event_key, conversation, origin, stage, received_ms, updated_ms, raw)
                         VALUES (?1, 'group:1', 'live', 'received', 100, 100, 'raw-cross')",
                        params![key_for_op],
                    )
                    .map_err(JournalError::from_sqlite)?;
                assert_eq!(changed, 1);
                if let Some(tx_sig) = started_tx.lock().unwrap().take() {
                    let _ = tx_sig.send(());
                }
                if let Some(rx) = release_rx.lock().unwrap().take() {
                    let _ = rx.recv();
                }
                tx.commit().map_err(JournalError::from_sqlite)?;
                Ok(Receipt::New)
            })
            .await
        });

        tokio::time::timeout(Duration::from_secs(2), started_rx)
            .await
            .expect("operation must acquire lock and start before deadline")
            .unwrap();

        // Cross the 60ms budget while the started transaction has not committed yet:
        // run_retryable_with_budget must keep awaiting the started task rather than
        // returning a false "database is locked" error.
        let early = tokio::time::timeout(Duration::from_millis(120), &mut task).await;
        assert!(
            early.is_err(),
            "already-started operation must not return locked while commit crosses deadline"
        );

        let _ = release_tx.send(());
        let receipt = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("started commit must resolve once released")
            .unwrap()
            .expect("started commit crossing deadline must return Receipt::New");
        assert_eq!(receipt, Receipt::New);

        assert_eq!(
            shared.run(move |j| j.stage_of(&key)).await.unwrap().as_deref(),
            Some("received")
        );
        assert_eq!(shared.run(|j| j.duplicates()).await.unwrap(), 0);

        // An already-started operation that crosses the deadline and returns Busy must fail
        // with the Busy error without retrying past the deadline.
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_op = Arc::clone(&calls);
        let (busy_started_tx, busy_started_rx) = tokio::sync::oneshot::channel();
        let (busy_release_tx, busy_release_rx) = std::sync::mpsc::channel();
        let busy_started_tx = Arc::new(Mutex::new(Some(busy_started_tx)));
        let busy_release_rx = Arc::new(Mutex::new(Some(busy_release_rx)));

        let sj = shared.clone();
        let mut busy_task = tokio::spawn(async move {
            sj.run_retryable_with_budget(Duration::from_millis(60), move |_j| -> Result<(), JournalError> {
                calls_for_op.fetch_add(1, Ordering::AcqRel);
                if let Some(tx_sig) = busy_started_tx.lock().unwrap().take() {
                    let _ = tx_sig.send(());
                }
                if let Some(rx) = busy_release_rx.lock().unwrap().take() {
                    let _ = rx.recv();
                }
                Err(JournalError::Busy("入站数据库错误：database is locked".to_string()))
            })
            .await
        });

        tokio::time::timeout(Duration::from_secs(2), busy_started_rx)
            .await
            .expect("busy operation must start")
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(120), &mut busy_task)
                .await
                .is_err(),
            "must await started operation across deadline"
        );
        let _ = busy_release_tx.send(());
        let busy_err = tokio::time::timeout(Duration::from_secs(2), busy_task)
            .await
            .unwrap()
            .unwrap()
            .expect_err("started op returning Busy after deadline must fail");
        assert!(busy_err.contains("database is locked"), "{busy_err}");
        assert_eq!(
            calls.load(Ordering::Acquire),
            1,
            "Busy after deadline must not trigger another retry attempt"
        );

        let closed = shared.run(|j| Ok(j.drop_notify())).await.unwrap();
        shared.drain().await;
        drop(shared);
        tokio::time::timeout(Duration::from_secs(5), closed.notified()).await.unwrap();
        fs::remove_dir_all(&dir.0).unwrap();
    }

    #[tokio::test]
    async fn t570_store_voice_transcript_record_is_atomic_and_allows_missing_event() {
        let dir = TempDb::new("t570-atomic-voice-store");
        let journal = Journal::open_at(&dir.db()).unwrap();
        let present_key = event_key("group:1", "message", Some("present"), "");
        let rollback_key = event_key("group:1", "message", Some("rollback"), "");
        let missing_key = event_key("group:1", "message", Some("missing"), "");
        journal
            .record_received(&present_key, "group:1", "raw-1", 100)
            .unwrap();
        journal
            .record_received(&rollback_key, "group:1", "raw-2", 200)
            .unwrap();
        let shared = SharedJournal::new(journal);

        // 1. Both cache and matching inbound_events row persist atomically.
        shared
            .store_voice_transcript_record_with_budget(
                present_key.clone(),
                StoredVoiceTranscript {
                    transcript: "原子写入".to_string(),
                    emotion: Some("HAPPY".to_string()),
                    events: vec!["Laughter".to_string()],
                },
                300,
                Duration::from_secs(1),
            )
            .await
            .unwrap();
        let cached = shared
            .cached_voice_transcript_record_with_budget(present_key.clone(), 300, Duration::from_secs(1))
            .await
            .unwrap()
            .expect("cache row must exist");
        assert_eq!(cached.transcript, "原子写入");
        let ev = shared
            .voice_transcript_record_with_budget(present_key.clone(), Duration::from_secs(1))
            .await
            .unwrap()
            .expect("event row must exist");
        assert_eq!(ev, cached);

        // 2. Failing inbound_events update rolls back BOTH cache and event tables.
        {
            let db = Connection::open(dir.db()).unwrap();
            db.execute_batch(
                "CREATE TRIGGER fail_voice_event_update
                 BEFORE UPDATE OF transcript ON inbound_events
                 WHEN NEW.event_key LIKE '%|message:rollback'
                 BEGIN
                   SELECT RAISE(ABORT, 'simulated event update failure');
                 END;",
            )
            .unwrap();
        }
        let err = shared
            .store_voice_transcript_record_with_budget(
                rollback_key.clone(),
                StoredVoiceTranscript {
                    transcript: "应当回滚".to_string(),
                    emotion: Some("SAD".to_string()),
                    events: vec!["Cry".to_string()],
                },
                400,
                Duration::from_secs(1),
            )
            .await
            .expect_err("trigger failure must fail combined transaction");
        assert!(err.contains("simulated event update failure"), "{err}");
        assert_eq!(
            shared
                .cached_voice_transcript_record_with_budget(rollback_key.clone(), 400, Duration::from_secs(1))
                .await
                .unwrap(),
            None,
            "failed event update must roll back voice_transcript_cache write"
        );
        assert_eq!(
            shared
                .voice_transcript_record_with_budget(rollback_key, Duration::from_secs(1))
                .await
                .unwrap(),
            None,
            "failed event update must leave inbound_events unchanged"
        );

        // 3. Legitimately missing inbound_events row still writes cache cleanly without error.
        shared
            .store_voice_transcript_record_with_budget(
                missing_key.clone(),
                StoredVoiceTranscript {
                    transcript: "无事件仅缓存".to_string(),
                    emotion: None,
                    events: Vec::new(),
                },
                500,
                Duration::from_secs(1),
            )
            .await
            .unwrap();
        let cached_missing = shared
            .cached_voice_transcript_record_with_budget(missing_key, 500, Duration::from_secs(1))
            .await
            .unwrap()
            .expect("missing event row must still allow cache persistence");
        assert_eq!(cached_missing.transcript, "无事件仅缓存");

        let closed = shared.run(|j| Ok(j.drop_notify())).await.unwrap();
        shared.drain().await;
        drop(shared);
        tokio::time::timeout(Duration::from_secs(5), closed.notified()).await.unwrap();
        fs::remove_dir_all(&dir.0).unwrap();
    }
}
