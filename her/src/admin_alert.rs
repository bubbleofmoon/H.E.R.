//! Administrator alert dedupe and rate limit (ticket 25, AC5).
//!
//! Live settings control deduplication and the sliding hourly limit. The notifier cuts bodies to 800 characters.
//! The limiter is a pure state machine over an injected time so the
//! windows are testable without waiting; it decides, the caller sends. Resident callers send in the background;
//! restore failure callers wait for bounded completion before exit. The notifier does not retry sends;
//! QQ login episodes explicitly own a durable, bounded retry policy above this layer.
//!
//! One process-wide limiter serves every alert the process raises (agent feedback, failover steps, turn errors,
//! crash notice, recovery notices). The console and the live bridge are separate processes, each with its own
//! limiter, as each is its own JS-style notifier.
#![allow(dead_code)]

use std::collections::HashMap;

/// Sliding hour duration.
const HOUR_MS: i64 = 3_600_000;
/// JS `truncateText(text, 800)`.
pub const BODY_MAX_CHARS: i64 = 800;
/// Distinct (scope, key) slots remembered; the oldest are dropped beyond this, which only ever allows a repeat sooner.
const MAX_SLOTS: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlertVerdict {
    /// Send it now (the slot and the hourly budget have been charged).
    Send,
    /// The same key is still inside its deduplication window.
    SkipKeyWindow,
    /// The current hourly budget has been spent.
    SkipHourlyCap,
    /// A retained fixture context cannot use the live notifier after its scenario ends.
    ScenarioEnded,
}

impl AlertVerdict {
    pub fn is_send(&self) -> bool {
        matches!(self, Self::Send)
    }
    /// The skip reason as the JS logs it, for the local record.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Send => "send",
            Self::SkipKeyWindow => "key-window",
            Self::SkipHourlyCap => "hourly-cap",
            Self::ScenarioEnded => "scenario-ended",
        }
    }
}

#[derive(Debug, Default)]
pub struct AlertLimiter {
    last: HashMap<(String, String), i64>,
    hour: Vec<i64>,
}

impl AlertLimiter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Decide for an alert with `key` in `scope` (the runtime scope; one process may host several) at `now_ms`.
    /// Only a `Send` verdict is recorded: a skipped alert neither refreshes the key window nor spends hourly budget.
    #[cfg(test)]
    pub fn check(&mut self, scope: &str, key: &str, now_ms: i64) -> AlertVerdict {
        self.check_with(scope, key, now_ms, Limits::read(&Value::Null))
    }

    #[cfg(test)]
    pub(crate) fn check_current(&mut self, context: &RuntimeContext, fallback: &Value, key: &str, now_ms: i64) -> AlertVerdict {
        self.check_with("fixture", key, now_ms, Limits::current(context, fallback))
    }

    fn check_with(&mut self, scope: &str, key: &str, now_ms: i64, limits: Limits) -> AlertVerdict {
        let slot = (scope.to_string(), key.to_string());
        if let Some(last) = self.last.get(&slot) {
            if now_ms - last < limits.window_secs * 1000 {
                return AlertVerdict::SkipKeyWindow;
            }
        }
        self.hour.retain(|t| now_ms - *t < HOUR_MS);
        if self.hour.len() >= limits.hourly_cap {
            return AlertVerdict::SkipHourlyCap;
        }
        if self.last.len() >= MAX_SLOTS && !self.last.contains_key(&slot) {
            if let Some(oldest) = self
                .last
                .iter()
                .min_by_key(|(_, t)| **t)
                .map(|(k, _)| k.clone())
            {
                self.last.remove(&oldest);
            }
        }
        self.last.insert(slot, now_ms);
        self.hour.push(now_ms);
        AlertVerdict::Send
    }

    /// Alerts charged to the current hour (diagnostics and tests).
    pub fn sent_in_last_hour(&self, now_ms: i64) -> usize {
        self.hour.iter().filter(|t| now_ms - **t < HOUR_MS).count()
    }
}

/// The alert body: redacted first (a secret must never be cut in half and so escape the redactor), then cut to 800.
pub fn prepare_body(text: &str, redact: impl Fn(&str) -> String) -> String {
    crate::text_util::truncate_text(&redact(text), BODY_MAX_CHARS)
}

// ---- the process-wide notifier -------------------------------------------------------------------

use crate::run_record::{Component, Outcome, Trigger};
use crate::runtime::RuntimeContext;
use crate::settings::{ALERT_HOURLY_CAP, ALERT_KEY_WINDOW};
use serde_json::Value;
use std::sync::{Mutex, OnceLock};

#[derive(Clone, Copy)]
struct Limits {
    window_secs: i64,
    hourly_cap: usize,
}

impl Limits {
    fn current(context: &RuntimeContext, fallback: &Value) -> Self {
        let fresh = context
            .load_config_document()
            .ok()
            .filter(Value::is_object);
        Self::read(fresh.as_ref().unwrap_or(fallback))
    }

    fn read(cfg: &Value) -> Self {
        Self {
            window_secs: ALERT_KEY_WINDOW.integer(cfg),
            hourly_cap: ALERT_HOURLY_CAP.integer(cfg) as usize,
        }
    }
}

/// Which rate budget an alert is charged to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Budget {
    /// Alerts the frozen JS texts (`notifyOwnerQQ`) and the administrator messages JS intends (`notifyAdmin`, accepted
    /// deviation 21): shared settings for deduplication and hourly spending.
    Js,
    /// Rust-only owner notices (accepted deviation 22): the same rule on a limiter of their own, so a flood of notices
    /// can never use up the budget of the alerts JS sends.
    Notice,
    /// Memory-layer alerts (an empty Identity or Relationship, `briefing.rs`): the same rule on a limiter of their
    /// own, so they never spend the notices' budget.
    Memory,
}

/// The limiter shared by every JS-texted alert of this process.
pub fn shared_limiter() -> &'static Mutex<AlertLimiter> {
    static L: OnceLock<Mutex<AlertLimiter>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(AlertLimiter::new()))
}

/// The limiter of the Rust-only notices.
pub fn notice_limiter() -> &'static Mutex<AlertLimiter> {
    static L: OnceLock<Mutex<AlertLimiter>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(AlertLimiter::new()))
}

/// The limiter of the memory-layer alerts.
pub fn memory_limiter() -> &'static Mutex<AlertLimiter> {
    static L: OnceLock<Mutex<AlertLimiter>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(AlertLimiter::new()))
}

/// Charge `key` to `budget` (pure over the three limiters, so the policy is testable).
#[cfg(test)]
fn admit(js: &mut AlertLimiter, notice: &mut AlertLimiter, memory: &mut AlertLimiter, budget: Budget, scope: &str, key: &str, now_ms: i64) -> AlertVerdict {
    match budget {
        Budget::Js => js.check(scope, key, now_ms),
        Budget::Notice => notice.check(scope, key, now_ms),
        Budget::Memory => memory.check(scope, key, now_ms),
    }
}

fn admit_with_limits(
    context: &RuntimeContext,
    budget: Budget,
    scope: &str,
    key: &str,
    now_ms: i64,
    limits: Limits,
) -> AlertVerdict {
    if let Some(binding) = &context.scenario {
        let Some(scenario) = binding
            .upgrade()
            .filter(|_| context.dependency_url("onebot").is_some())
        else {
            return AlertVerdict::ScenarioEnded;
        };
        return scenario.alerts.limits[budget as usize]
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .check_with(scope, key, now_ms, limits);
    }
    let mut limiter = match budget {
        Budget::Js => shared_limiter(),
        Budget::Notice => notice_limiter(),
        Budget::Memory => memory_limiter(),
    }
    .lock()
    .unwrap_or_else(|p| p.into_inner());
    limiter.check_with(scope, key, now_ms, limits)
}

pub(crate) fn admit_notice(
    context: &RuntimeContext,
    cfg: &Value,
    scope: &str,
    key: &str,
    now_ms: i64,
) -> AlertVerdict {
    let limits = Limits::current(context, cfg);
    admit_with_limits(context, Budget::Notice, scope, key, now_ms, limits)
}

/// The dedupe key of an administrator message kind (`turn-error`, `not-accepted`, `blocked-reply`). It never equals the
/// key of the failover step alert (`turn-error`), which shares the budget but is another message.
pub fn admin_key(kind: &str) -> String {
    format!("admin-{kind}")
}

fn scope_of(context: &RuntimeContext) -> String {
    context.runtime_root().to_string_lossy().to_string()
}

/// `ownerQQ` as a positive account id; `None` when it is not configured (JS: the alert is only logged).
pub fn owner_id(cfg: &Value) -> Option<i64> {
    crate::config::owner_id(cfg).map(crate::config::OwnerId::as_i64)
}

fn note(context: &RuntimeContext, key: &str, outcome: Outcome, reason: &str) {
    crate::recovery_log::record(context, Trigger::Turn, Component::Alert, &format!("owner-alert-{key}"), outcome, reason);
}

/// A bounded queue served by one long-lived thread: alerts are fire and forget, but a storm of them must not spawn a
/// thread (or a gateway connection) per message.
struct Outbox<T> {
    tx: std::sync::mpsc::SyncSender<T>,
    #[cfg(test)]
    pending: std::sync::Arc<(Mutex<usize>, std::sync::Condvar)>,
}

#[cfg(test)]
struct PendingDecrement(std::sync::Arc<(Mutex<usize>, std::sync::Condvar)>);

#[cfg(test)]
impl Drop for PendingDecrement {
    fn drop(&mut self) {
        let mut count = self.0 .0.lock().unwrap_or_else(|p| p.into_inner());
        *count = count.saturating_sub(1);
        self.0 .1.notify_all();
    }
}

impl<T: Send + 'static> Outbox<T> {
    fn start(capacity: usize, deliver: impl Fn(T) + Send + 'static) -> Self {
        let (tx, rx) = std::sync::mpsc::sync_channel::<T>(capacity);
        #[cfg(test)]
        let pending = std::sync::Arc::new((Mutex::new(0usize), std::sync::Condvar::new()));
        #[cfg(test)]
        let worker_pending = pending.clone();
        std::thread::Builder::new()
            .name("admin-alert".to_string())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    #[cfg(test)]
                    let _dec = PendingDecrement(worker_pending.clone());
                    deliver(job);
                }
            })
            .expect("the alert worker thread starts");
        Self {
            tx,
            #[cfg(test)]
            pending,
        }
    }

    /// `false` when the queue is full (the alert is dropped, never queued without bound).
    fn submit(&self, job: T) -> bool {
        #[cfg(test)]
        {
            let mut count = self.pending.0.lock().unwrap_or_else(|p| p.into_inner());
            *count += 1;
        }
        let ok = self.tx.try_send(job).is_ok();
        #[cfg(test)]
        if !ok {
            let mut count = self.pending.0.lock().unwrap_or_else(|p| p.into_inner());
            *count = count.saturating_sub(1);
            self.pending.1.notify_all();
        }
        ok
    }

    #[cfg(test)]
    fn wait_idle(&self, timeout: std::time::Duration) {
        let deadline = std::time::Instant::now() + timeout;
        let mut guard = self.pending.0.lock().unwrap_or_else(|p| p.into_inner());
        while *guard > 0 {
            let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
                break;
            };
            let (next, _) = self
                .pending
                .1
                .wait_timeout(guard, remaining)
                .unwrap_or_else(|p| p.into_inner());
            guard = next;
        }
    }
}

#[derive(Clone)]
enum AlertTarget {
    Plain,
    ReminderApproval(crate::schedule::ApprovalNotice),
    PersonaUndo { id: String, application: String },
    Gaps(Vec<i64>),
    RouteAlert { chain_hash: String, episode: u64 },
}

struct PrivateJob {
    context: RuntimeContext,
    owner: i64,
    body: String,
    key: String,
    target: AlertTarget,
}

fn release_route_alert(context: &RuntimeContext, key: &str, chain_hash: &str, episode: u64) {
    if let Err(error) = crate::harness::route_health::release_alert_delivery(
        context,
        chain_hash,
        episode,
    ) {
        note(
            context,
            key,
            Outcome::Failed,
            &format!("route alert release failed: {error}"),
        );
    }
}

fn deliver_private(job: PrivateJob) -> bool {
    let context = job.context.clone();
    deliver_private_with(job, |latest| crate::console::media_onebot(&context, latest))
}

fn release_stale_target(context: &RuntimeContext, key: &str, target: &AlertTarget, reason: &str) {
    match target {
        AlertTarget::Plain | AlertTarget::PersonaUndo { .. } | AlertTarget::ReminderApproval(_) => {
        }
        AlertTarget::Gaps(gap_ids) if !gap_ids.is_empty() => {
            if let Err(error) = crate::inbound::Journal::open(context)
                .and_then(|j| j.release_gap_notice(gap_ids, false))
            {
                note(
                    context,
                    key,
                    Outcome::Failed,
                    &format!("gap notice release failed: {error}"),
                );
            }
        }
        AlertTarget::Gaps(_) => {}
        AlertTarget::RouteAlert { chain_hash, episode } => {
            release_route_alert(context, key, chain_hash, *episode);
        }
    }
    crate::safe_println!("[notify] 跳过（{key}：{reason}）");
    note(context, key, Outcome::Skipped, reason);
}

/// Persist the gap notice delivery outcome (`sent` on `Ok`, `pending` on `NotCommitted`, untouched
/// `unknown` on `Unknown` to prevent duplicate alerts). Retries transient SQLite busy errors up to
/// 3 times on this synchronous alert worker thread so confirmed sends aren't left unmarked.
fn save_gap_notice_outcome(
    context: &RuntimeContext,
    gap_ids: &[i64],
    outcome: &Result<(), crate::onebot::SendError>,
) -> Result<(), String> {
    if matches!(outcome, Err(crate::onebot::SendError::Unknown(_))) {
        return Ok(());
    }
    let mut attempt = 0;
    loop {
        let saved = crate::inbound::Journal::open(context).and_then(|j| match outcome {
            Ok(()) => j.mark_gaps_notified(gap_ids, crate::parity_clock::now_ms()),
            Err(crate::onebot::SendError::NotCommitted(_)) => j.release_gap_notice(gap_ids, true),
            Err(crate::onebot::SendError::Unknown(_)) => Ok(()),
        });
        match saved {
            Ok(()) => return Ok(()),
            Err(err)
                if attempt < 3
                    && (err.contains("database is locked")
                        || err.contains("database table is locked")) =>
            {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(err) => return Err(err),
        }
    }
}

fn deliver_private_with(
    job: PrivateJob,
    build_onebot: impl FnOnce(&Value) -> Result<crate::onebot::OneBot, String>,
) -> bool {
    let PrivateJob {
        context,
        owner,
        body,
        key,
        target,
    } = job;
    // The library and ledger read can block. Check the recipient after it.
    if let AlertTarget::PersonaUndo { id, application } = &target {
        match crate::persona_suggestions::list(&context, None, Some("applied")) {
            Ok(page) if page["suggestions"].as_array().is_some_and(|items| {
                items.iter().any(|item| item["id"] == id.as_str()
                    && item["applicationId"] == application.as_str()
                    && item["undoState"] == "eligible")
            }) => {}
            Ok(_) => {
                note(&context, &key, Outcome::Skipped, "persona application is no longer eligible");
                return false;
            }
            Err(_) => {
                note(&context, &key, Outcome::Failed, "persona undo eligibility unavailable");
                return false;
            }
        }
    }
    let checked = if let AlertTarget::ReminderApproval(notice) = &target {
        match crate::schedule::ScheduleStore::new(&context).notice_config(notice) {
            Ok(Some(cfg)) => Ok(cfg),
            Ok(None) => {
                note(
                    &context,
                    &key,
                    Outcome::Skipped,
                    "reminder approval is no longer pending",
                );
                return false;
            }
            Err(_) => {
                note(
                    &context,
                    &key,
                    Outcome::Failed,
                    "reminder approval unavailable",
                );
                return false;
            }
        }
    } else {
        context.load_config()
    };
    // Recheck the effective administrator before checkpointing or touching OneBot so a
    // stale queued alert cannot reach a previous owner or fail-open on unreadable config.
    let latest = match checked {
        Ok(latest) if owner_id(&latest) == Some(owner) => latest,
        Ok(_) => {
            release_stale_target(
                &context,
                &key,
                &target,
                "administrator changed before alert delivery",
            );
            return false;
        }
        Err(error) => {
            release_stale_target(
                &context,
                &key,
                &target,
                &format!("administrator config unavailable before alert delivery: {error}"),
            );
            return false;
        }
    };
    // The queue admission is durable, but not a send attempt. Persist uncertainty
    // before touching the network, so a crash cannot automatically duplicate a send.
    match &target {
        AlertTarget::Plain | AlertTarget::PersonaUndo { .. } | AlertTarget::ReminderApproval(_) => {
        }
        AlertTarget::Gaps(gap_ids) if !gap_ids.is_empty() => {
            match crate::inbound::Journal::open(&context).and_then(|j| j.begin_gap_notice(gap_ids))
            {
                Ok(true) => {}
                Ok(false) => return false,
                Err(error) => {
                    note(
                        &context,
                        &key,
                        Outcome::Failed,
                        &format!("gap notice checkpoint failed: {error}"),
                    );
                    return false;
                }
            }
        }
        AlertTarget::Gaps(_) => {}
        AlertTarget::RouteAlert { chain_hash, episode } => {
            match crate::harness::route_health::begin_alert_delivery(
                &context, chain_hash, *episode,
            ) {
                Ok(true) => {}
                Ok(false) => return false,
                Err(error) => {
                    note(
                        &context,
                        &key,
                        Outcome::Failed,
                        &format!("route alert checkpoint failed: {error}"),
                    );
                    return false;
                }
            }
        }
    }
    let outcome = build_onebot(&latest)
        .map_err(crate::onebot::SendError::NotCommitted)
        .and_then(|ob| ob.send_one_outcome(&crate::onebot::Target::Private(owner), &body, None, None).map(|_| ()));
    match &target {
        AlertTarget::Plain | AlertTarget::PersonaUndo { .. } | AlertTarget::ReminderApproval(_) => {
        }
        AlertTarget::Gaps(gap_ids) if !gap_ids.is_empty() => {
            if let Err(error) = save_gap_notice_outcome(&context, gap_ids, &outcome) {
                note(
                    &context,
                    &key,
                    Outcome::Failed,
                    &format!("gap notice outcome checkpoint failed: {error}"),
                );
            }
        }
        AlertTarget::Gaps(_) => {}
        AlertTarget::RouteAlert { chain_hash, episode } => {
            if matches!(outcome, Err(crate::onebot::SendError::NotCommitted(_))) {
                release_route_alert(&context, &key, chain_hash, *episode);
            }
        }
    }
    match outcome {
        Ok(()) => {
            crate::safe_println!("[notify] 已私聊管理员：{}", crate::activity::slice(&crate::activity::redact(&context, &body), 80));
            note(&context, &key, Outcome::Ok, "sent to the administrator");
            true
        }
        Err(crate::onebot::SendError::NotCommitted(error) | crate::onebot::SendError::Unknown(error)) => {
            let error = crate::activity::redact(&context, &error);
            crate::safe_println!("[notify] 通知管理员失败：{error}");
            note(&context, &key, Outcome::Failed, &format!("sending to the administrator failed: {error}"));
            false
        }
    }
}

const ALERT_QUEUE_CAPACITY: usize = 32;

/// Only the evaluator owns the sender. Closing it drains accepted jobs while the
/// scenario is still available to the delivery worker.
pub(crate) struct ScenarioAlerts {
    // Leaf locks below the turn gates. Take only one, after reading the policy,
    // and release it before redaction, logging, queueing or delivery.
    limits: [Mutex<AlertLimiter>; 3],
    tx: tokio::sync::mpsc::WeakSender<PrivateJob>,
}

pub(crate) struct ScenarioOutbox {
    tx: tokio::sync::mpsc::Sender<PrivateJob>,
    worker: tokio::task::JoinHandle<Result<(), String>>,
}

impl ScenarioOutbox {
    pub(crate) fn start() -> (ScenarioAlerts, Self) {
        let (tx, mut rx) = tokio::sync::mpsc::channel(ALERT_QUEUE_CAPACITY);
        let alerts = ScenarioAlerts {
            limits: Default::default(),
            tx: tx.downgrade(),
        };
        let worker = tokio::spawn(async move {
            let mut result = Ok(());
            while let Some(job) = rx.recv().await {
                match tokio::task::spawn_blocking(move || deliver_private(job)).await {
                    Ok(true) => {}
                    Ok(false) => result = Err("scenario alert delivery failed".to_owned()),
                    Err(_) => result = Err("scenario alert delivery worker failed".to_owned()),
                }
            }
            result
        });
        (alerts, Self { tx, worker })
    }

    pub(crate) async fn drain(self) -> Result<(), String> {
        drop(self.tx);
        self.worker
            .await
            .map_err(|_| "scenario alert queue failed")?
    }
}

static OUTBOX: OnceLock<Outbox<PrivateJob>> = OnceLock::new();

#[cfg(test)]
pub(crate) fn flush_outbox_for_test() {
    if let Some(outbox) = OUTBOX.get() {
        outbox.wait_idle(std::time::Duration::from_secs(30));
    }
}

#[cfg(test)]
pub(crate) type HeldDelivery = Box<dyn FnOnce(crate::onebot::OneBot) -> bool>;
#[cfg(test)]
pub(crate) type PrivateSubmission = Box<dyn FnMut(&RuntimeContext, HeldDelivery)>;
#[cfg(test)]
thread_local! {
    pub(crate) static CAPTURE_PRIVATE_SUBMISSION: std::cell::Cell<Option<PrivateSubmission>> =
        const { std::cell::Cell::new(None) };
}

fn send_private_job(
    context: &RuntimeContext,
    owner: i64,
    body: String,
    key: String,
    target: AlertTarget,
) -> bool {
    let job = PrivateJob {
        context: context.clone(),
        owner,
        body,
        key: key.clone(),
        target,
    };
    #[cfg(test)]
    if let Some(mut hold) = CAPTURE_PRIVATE_SUBMISSION.take() {
        hold(
            context,
            Box::new(move |ob| deliver_private_with(job, |_| Ok(ob))),
        );
        CAPTURE_PRIVATE_SUBMISSION.set(Some(hold));
        return true;
    }
    let accepted = match &context.scenario {
        Some(binding) => {
            if context.dependency_url("onebot").is_none() {
                return false;
            }
            let Some(tx) = binding.upgrade().and_then(|s| s.alerts.tx.upgrade()) else {
                return false;
            };
            tx.try_send(job).is_ok()
        }
        None => OUTBOX
            .get_or_init(|| {
                Outbox::start(ALERT_QUEUE_CAPACITY, |job| {
                    deliver_private(job);
                })
            })
            .submit(job),
    };
    if !accepted {
        crate::safe_println!("[notify] 管理员通知队列已满，丢弃：{key}");
        note(context, &key, Outcome::Failed, "the alert queue is full; the message was dropped");
    }
    accepted
}

/// Decide, then send or record the skip. Background calls report admission; waiting calls report delivery.
fn notify_with(
    context: &RuntimeContext,
    cfg: &Value,
    budget: Budget,
    text: &str,
    dedupe_key: &str,
    wait: bool,
    target: AlertTarget,
) -> bool {
    let Some(owner) = owner_id(cfg) else {
        if context.shadow.is_none() {
            crate::safe_println!("[notify] 未配置 ownerQQ，只写日志：{}", crate::activity::slice(&crate::activity::redact(context, text), 160));
        }
        return false;
    };
    let now = crate::parity_clock::now_ms();
    let limits = Limits::current(context, cfg);
    let verdict = admit_with_limits(context, budget, &scope_of(context), dedupe_key, now, limits);
    if let Some(shadow) = &context.shadow {
        // Admission, including deduplication, is real. Count synchronously before queueing any job.
        if matches!(verdict, AlertVerdict::Send) {
            shadow.admitted_alert();
            return true;
        }
        return false;
    }
    match verdict {
        AlertVerdict::ScenarioEnded => return false,
        AlertVerdict::Send => {}
        AlertVerdict::SkipKeyWindow => {
            crate::safe_println!("[notify] 跳过（{dedupe_key} {} 秒内已发过）", limits.window_secs);
            note(context, dedupe_key, Outcome::Skipped, &format!("same key already sent within {} seconds", limits.window_secs));
            return false;
        }
        AlertVerdict::SkipHourlyCap => {
            crate::safe_println!("[notify] 跳过（每小时上限 {} 条）", limits.hourly_cap);
            note(context, dedupe_key, Outcome::Skipped, &format!("hourly cap of {} reached", limits.hourly_cap));
            return false;
        }
    }
    let body = prepare_body(text, |t| crate::activity::redact(context, t));
    if !wait {
        return send_private_job(
            context,
            owner,
            body,
            dedupe_key.to_string(),
            target,
        );
    }
    // A short-lived restore CLI must observe completion before process::exit. Bound the
    // whole attempt, including scheduling/connect/write/read, even if a peer trickles bytes.
    let job = PrivateJob {
        context: context.clone(),
        owner,
        body,
        key: dedupe_key.to_string(),
        target,
    };
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    if std::thread::Builder::new().name("restore-alert".into()).spawn(move || {
        let _ = tx.send(deliver_private(job));
    }).is_err() {
        note(context, dedupe_key, Outcome::Failed, "the alert delivery worker could not start");
        return false;
    }
    match rx.recv_timeout(std::time::Duration::from_secs(35)) {
        Ok(sent) => sent,
        Err(_) => {
            note(context, dedupe_key, Outcome::Failed, "alert completion timed out; delivery is unknown");
            false
        }
    }
}

/// JS `notifyOwnerQQ`: one private message to `ownerQQ`, at most one per `dedupe_key` per minute and ten per hour for
/// the whole process. The body is redacted and cut to 800 characters.
pub fn notify_owner(context: &RuntimeContext, cfg: &Value, text: &str, dedupe_key: &str) -> bool {
    notify_with(context, cfg, Budget::Js, text, dedupe_key, false, AlertTarget::Plain)
}

/// JS `notifyAdmin` as the source intends it (accepted deviation 21; JS crashes before sending): a private message to
/// `ownerQQ`, deduplicated per `kind` (one per minute) and counted in the same ten-per-hour budget as the other
/// JS-texted alerts. Without `ownerQQ` it is only logged.
pub fn notify_admin(context: &RuntimeContext, cfg: &Value, kind: &str, text: &str) -> bool {
    notify_with(context, cfg, Budget::Js, text, &admin_key(kind), false, AlertTarget::Plain)
}

/// A Rust-only owner notice (accepted deviation 22: DSH recovered, failed or queued chat turn, SnowLuma degraded or
/// recovered, interrupted events, inbound gaps, a turn resumed but never handed back). Same rule as the JS-texted alerts
/// (one per key per minute, ten per hour) on its own budget.
pub fn notify_notice(context: &RuntimeContext, cfg: &Value, text: &str, dedupe_key: &str) -> bool {
    notify_with(context, cfg, Budget::Notice, text, dedupe_key, false, AlertTarget::Plain)
}

pub(crate) fn notify_persona_undo(
    context: &RuntimeContext, cfg: &Value, text: &str, id: &str, application: &str,
) -> bool {
    let key = format!("persona-auto-edit:{id}:{application}");
    notify_with(
        context, cfg, Budget::Notice, text, &key, false,
        AlertTarget::PersonaUndo { id: id.into(), application: application.into() },
    )
}

#[cfg(test)]
pub(crate) fn attempt_persona_notice(
    context: &RuntimeContext, owner: i64, id: &str, application: &str,
    build: impl FnOnce(&Value) -> Result<crate::onebot::OneBot, String>,
) -> bool {
    deliver_private_with(PrivateJob {
        context: context.clone(),
        owner,
        body: format!("/persona undo {id}:{application}"),
        key: format!("persona-auto-edit:{id}:{application}"),
        target: AlertTarget::PersonaUndo { id: id.into(), application: application.into() },
    }, build)
}

/// A memory-layer alert (`briefing::alert_empty`): one per key per minute, ten per hour, on its own budget.
pub fn notify_memory(context: &RuntimeContext, cfg: &Value, text: &str, dedupe_key: &str) -> bool {
    notify_with(context, cfg, Budget::Memory, text, dedupe_key, false, AlertTarget::Plain)
}

/// Queue an already claimed gap notice. The worker checkpoints uncertainty before
/// I/O and records only confirmed delivery; known refusals become pending again.
/// Admission failures are released by the caller. Unknown sends are never retried.
pub fn notify_gap_notice(context: &RuntimeContext, cfg: &Value, text: &str, dedupe_key: &str, ids: &[i64]) -> bool {
    notify_with(
        context,
        cfg,
        Budget::Notice,
        text,
        dedupe_key,
        false,
        AlertTarget::Gaps(ids.to_vec()),
    )
}

/// Queue an already claimed all-routes-failed alert. The worker marks `alerted = true` only when
/// delivery reaches the network boundary (`begin_alert_delivery`) and releases it on `NotCommitted`
/// failures, so a crash before worker execution never loses the alert.
pub fn notify_route_alert(
    context: &RuntimeContext,
    cfg: &Value,
    text: &str,
    dedupe_key: &str,
    chain_hash: String,
    episode: u64,
) -> bool {
    notify_with(
        context,
        cfg,
        Budget::Notice,
        text,
        dedupe_key,
        false,
        AlertTarget::RouteAlert { chain_hash, episode },
    )
}

/// Wait at most 35 seconds for one notice delivery attempt. False includes limiter skips,
/// failures and unknown completion. The caller owns any persisted retry policy; restore
/// callers do not retry, while QQ login episodes remain pending until confirmed delivery.
pub fn notify_notice_wait(context: &RuntimeContext, cfg: &Value, text: &str, dedupe_key: &str) -> bool {
    notify_with(context, cfg, Budget::Notice, text, dedupe_key, true, AlertTarget::Plain)
}

/// Queue an interactive owner approval prompt (e.g. group reminder approval) without sharing
/// the error-alert hourly budget; redacts secrets and caps length via `prepare_body`.
pub(crate) fn send_owner_approval_notice(
    context: &RuntimeContext,
    cfg: &Value,
    text: &str,
    notice: crate::schedule::ApprovalNotice,
) -> bool {
    let Some(owner) = owner_id(cfg) else {
        crate::safe_println!(
            "[notify] 未配置 ownerQQ，只写日志：{}",
            crate::activity::slice(&crate::activity::redact(context, text), 160)
        );
        return false;
    };
    let body = prepare_body(text, |t| crate::activity::redact(context, t));
    send_private_job(
        context,
        owner,
        body,
        format!("group-reminder:{}", notice.id),
        AlertTarget::ReminderApproval(notice),
    )
}

#[cfg(test)]
pub(crate) fn reset_limiters_for_test() {
    *shared_limiter().lock().unwrap_or_else(|p| p.into_inner()) = AlertLimiter::new();
    *notice_limiter().lock().unwrap_or_else(|p| p.into_inner()) = AlertLimiter::new();
    *memory_limiter().lock().unwrap_or_else(|p| p.into_inner()) = AlertLimiter::new();
}

/// Resets process-global alert limiters for the duration of a test so shared-binary
/// unit runs under `--features parity-clock` cannot exhaust sibling tests' caps.
#[cfg(test)]
pub(crate) struct LimiterResetGuard;

#[cfg(test)]
impl LimiterResetGuard {
    pub(crate) fn new() -> Self {
        reset_limiters_for_test();
        Self
    }
}

#[cfg(test)]
impl Drop for LimiterResetGuard {
    fn drop(&mut self) {
        reset_limiters_for_test();
    }
}

#[cfg(test)]
#[path = "release_notice_tests.rs"]
mod release_notice_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_key_is_sent_once_per_minute_and_other_keys_are_independent() {
        let mut l = AlertLimiter::new();
        assert_eq!(l.check("s", "turn-error", 1_000_000), AlertVerdict::Send);
        assert_eq!(
            l.check("s", "turn-error", 1_059_999),
            AlertVerdict::SkipKeyWindow
        );
        assert_eq!(
            l.check("s", "crash", 1_030_000),
            AlertVerdict::Send,
            "another key has its own window"
        );
        assert_eq!(
            l.check("s", "turn-error", 1_060_000),
            AlertVerdict::Send,
            "exactly 60 s later is allowed (JS: now - last < 60000)"
        );
    }

    #[test]
    fn a_skipped_alert_does_not_extend_the_window() {
        let mut l = AlertLimiter::new();
        assert!(l.check("s", "k", 0).is_send());
        assert_eq!(l.check("s", "k", 59_000), AlertVerdict::SkipKeyWindow);
        assert!(
            l.check("s", "k", 60_000).is_send(),
            "the skip at 59 s must not have moved the window"
        );
    }

    #[test]
    fn scopes_do_not_share_key_windows_but_share_the_hourly_budget() {
        let mut l = AlertLimiter::new();
        assert!(l.check("a", "k", 100_000).is_send());
        assert!(l.check("b", "k", 100_001).is_send());
        assert_eq!(l.sent_in_last_hour(100_002), 2);
    }

    #[test]
    fn at_most_ten_per_sliding_hour() {
        let mut l = AlertLimiter::new();
        let t0 = 10_000_000i64;
        for i in 0..10 {
            assert!(
                l.check("s", &format!("k{i}"), t0 + i * 1000).is_send(),
                "alert {i}"
            );
        }
        assert_eq!(
            l.check("s", "k-extra", t0 + 11_000),
            AlertVerdict::SkipHourlyCap
        );
        assert_eq!(
            l.sent_in_last_hour(t0 + 11_000),
            10,
            "a skipped alert is not charged"
        );
        // The first one leaves the hour window.
        assert!(l.check("s", "k-extra", t0 + HOUR_MS).is_send());
        assert_eq!(
            l.check("s", "k-extra2", t0 + HOUR_MS + 1),
            AlertVerdict::SkipHourlyCap,
            "k1..k9 are still inside the hour"
        );
    }

    #[test]
    fn a_six_hour_outage_alerts_a_bounded_number_of_times() {
        let mut l = AlertLimiter::new();
        let mut sent = 0;
        let mut t = 0i64;
        while t < 6 * HOUR_MS {
            if l.check("s", "dsh-down", t).is_send() {
                sent += 1;
            }
            t += 5_000; // the health probe fails every 5 s, like JS checkDsh
        }
        assert!(sent <= 60, "10 per hour over 6 hours: {sent}");
        assert!(sent >= 6, "still at least one per hour: {sent}");
    }

    #[test]
    fn slot_memory_is_bounded() {
        let mut l = AlertLimiter::new();
        for i in 0..1000 {
            l.check("s", &format!("k{i}"), i * HOUR_MS); // far apart, so the hourly cap never triggers
        }
        assert!(l.last.len() <= MAX_SLOTS);
    }

    #[test]
    fn rust_only_notices_never_spend_the_budget_of_the_js_texted_alerts() {
        let (mut js, mut notice, mut memory) = (AlertLimiter::new(), AlertLimiter::new(), AlertLimiter::new());
        let t0 = 50_000_000i64;
        for i in 0..ALERT_HOURLY_CAP.integer(&Value::Null) {
            assert!(admit(&mut js, &mut notice, &mut memory, Budget::Notice, "s", &format!("n{i}"), t0 + i).is_send());
        }
        assert_eq!(
            admit(&mut js, &mut notice, &mut memory, Budget::Notice, "s", "n-extra", t0 + 100),
            AlertVerdict::SkipHourlyCap,
            "the notices have their own hourly cap"
        );
        assert!(
            admit(&mut js, &mut notice, &mut memory, Budget::Js, "s", "turn-error", t0 + 101).is_send(),
            "a JS-texted alert is still sent after ten notices"
        );
        assert_eq!(js.sent_in_last_hour(t0 + 102), 1, "only the JS-texted alert was charged to its budget");
    }

    #[test]
    fn a_js_texted_alert_never_spends_the_notice_budget_either() {
        let (mut js, mut notice, mut memory) = (AlertLimiter::new(), AlertLimiter::new(), AlertLimiter::new());
        for i in 0..ALERT_HOURLY_CAP.integer(&Value::Null) {
            assert!(admit(&mut js, &mut notice, &mut memory, Budget::Js, "s", &format!("j{i}"), 1_000 + i).is_send());
        }
        assert!(admit(&mut js, &mut notice, &mut memory, Budget::Notice, "s", "dsh-recovered", 2_000).is_send());
    }

    #[test]
    fn memory_alerts_are_refused_once_their_own_limiter_is_spent() {
        let (mut js, mut notice, mut memory) = (AlertLimiter::new(), AlertLimiter::new(), AlertLimiter::new());
        let t0 = 80_000_000i64;
        for i in 0..ALERT_HOURLY_CAP.integer(&Value::Null) {
            assert!(admit(&mut js, &mut notice, &mut memory, Budget::Memory, "s", &format!("m{i}"), t0 + i).is_send());
        }
        assert_eq!(
            admit(&mut js, &mut notice, &mut memory, Budget::Memory, "s", "m-extra", t0 + 100),
            AlertVerdict::SkipHourlyCap,
            "the memory-layer alerts have their own hourly cap"
        );
        assert!(
            admit(&mut js, &mut notice, &mut memory, Budget::Notice, "s", "dsh-recovered", t0 + 101).is_send(),
            "a spent memory budget does not block a notice"
        );
        assert_eq!(memory.sent_in_last_hour(t0 + 102), Limits::read(&Value::Null).hourly_cap, "only memory alerts were charged to the memory budget");
    }

    #[test]
    fn administrator_messages_are_deduplicated_per_kind_and_capped_per_hour() {
        let (mut js, mut notice, mut memory) = (AlertLimiter::new(), AlertLimiter::new(), AlertLimiter::new());
        let t0 = 70_000_000i64;
        assert!(admit(&mut js, &mut notice, &mut memory, Budget::Js, "s", &admin_key("turn-error"), t0).is_send());
        assert_eq!(
            admit(&mut js, &mut notice, &mut memory, Budget::Js, "s", &admin_key("turn-error"), t0 + 59_999),
            AlertVerdict::SkipKeyWindow,
            "the second message of a kind inside a minute is not sent"
        );
        assert!(
            admit(&mut js, &mut notice, &mut memory, Budget::Js, "s", &admin_key("not-accepted"), t0 + 1).is_send(),
            "another kind has its own window"
        );
        assert!(
            admit(&mut js, &mut notice, &mut memory, Budget::Js, "s", &admin_key("turn-error"), t0 + 60_000).is_send(),
            "a minute later the kind may be sent again"
        );
        assert_ne!(admin_key("turn-error"), "turn-error", "an administrator kind never shares a slot with the failover step alert");
    }

    #[test]
    fn one_worker_thread_delivers_every_alert_in_order() {
        use std::sync::{Arc, Mutex};
        let seen: Arc<Mutex<Vec<(usize, std::thread::ThreadId)>>> = Arc::default();
        let sink = seen.clone();
        let outbox = Outbox::start(64, move |n: usize| sink.lock().unwrap().push((n, std::thread::current().id())));
        for n in 0..40 {
            assert!(outbox.submit(n));
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while seen.lock().unwrap().len() < 40 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let seen = seen.lock().unwrap();
        assert_eq!(seen.iter().map(|(n, _)| *n).collect::<Vec<_>>(), (0..40).collect::<Vec<_>>());
        assert!(seen.iter().all(|(_, id)| *id == seen[0].1), "one thread served every message, not one per message");
        assert_ne!(seen[0].1, std::thread::current().id());
    }

    #[test]
    fn a_full_outbox_refuses_instead_of_growing() {
        let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
        let gate_rx = std::sync::Mutex::new(gate_rx);
        let outbox = Outbox::start(2, move |_: usize| {
            let _ = gate_rx.lock().unwrap().recv();
        });
        let accepted = (0..50).filter(|n| outbox.submit(*n)).count();
        assert!(accepted <= 4, "a bounded queue (+ the one in flight) accepted {accepted}");
        drop(gate_tx);
    }

    #[test]
    fn body_is_redacted_before_truncation_and_cut_to_800() {
        let long = format!("token=aaaaaaaaaaaa {}", "字".repeat(2000));
        let body = prepare_body(&long, |t| t.replace("token=aaaaaaaaaaaa", "***"));
        assert!(!body.contains("aaaaaaaaaaaa"));
        assert!(body.chars().count() <= 801, "{}", body.chars().count());
        assert!(body.starts_with("***"));
    }

    #[test]
    fn t75_owner_id_rejects_plus_prefix_and_unsafe_or_non_positive() {
        use serde_json::json;
        assert_eq!(owner_id(&json!({"ownerQQ": "+123"})), None);
        assert_eq!(owner_id(&json!({"ownerQQ": 1.5})), None);
        assert_eq!(owner_id(&json!({"ownerQQ": 0})), None);
        assert_eq!(owner_id(&json!({"ownerQQ": 9_007_199_254_740_992_u64})), None);
        assert_eq!(owner_id(&json!({"ownerQQ": " 424242 "})), Some(424242));
    }

    fn alert_test_context(tag: &str, cfg: &Value) -> (std::path::PathBuf, RuntimeContext) {
        let root = crate::install_root::development_root(
            std::env::temp_dir().join(format!("her-alert-{tag}-{}", crate::turn_ledger::mint_id(""))),
        );
        for dir in ["config", "data", "resources"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
        std::fs::write(root.join("data/social-v2.json"), "{}").unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            r#"{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#,
        )
        .unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        (root, context)
    }

    #[test]
    fn deliver_private_with_plain_alert_redacts_and_delivers_payload() {
        use crate::onebot::{MemoryOneBot, MemoryReply, OneBot};
        use serde_json::json;

        let cfg = json!({"consoleToken": "synthetic-console-token-73", "ownerQQ": 8808});
        let (root, context) = alert_test_context("plain", &cfg);
        let mem = MemoryOneBot::new();
        let body = prepare_body("alert failed token=synthetic-secret-xyz", |t| {
            crate::activity::redact(&context, t)
        });
        assert!(body.contains("***"));
        assert!(!body.contains("synthetic-secret-xyz"));

        let delivered = deliver_private_with(
            PrivateJob {
                context: context.clone(),
                owner: 8808,
                body: body.clone(),
                key: "plain-ok".into(),
                target: AlertTarget::Plain,
            },
            |_| Ok(OneBot::in_memory(mem.clone())),
        );
        assert!(delivered);
        let calls = mem.calls_for("send_private_msg");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["user_id"], 8808);
        assert_eq!(calls[0]["message"][0]["data"]["text"], body);

        mem.push_reply(
            "send_private_msg",
            MemoryReply::NotCommitted("token=leaked-gateway-secret".into()),
        );
        let failed = deliver_private_with(
            PrivateJob {
                context: context.clone(),
                owner: 8808,
                body: "retry".into(),
                key: "plain-err".into(),
                target: AlertTarget::Plain,
            },
            |_| Ok(OneBot::in_memory(mem.clone())),
        );
        assert!(!failed);
        let records = crate::recovery_log::page(&context, &crate::run_record::Query::default())
            .unwrap()
            .records;
        let err_record = records
            .iter()
            .find(|r| r.event == "owner-alert-plain-err")
            .unwrap();
        assert!(!err_record.reason.contains("leaked-gateway-secret"));
        assert!(err_record.reason.contains("***"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn deliver_private_with_gap_notice_tracks_ok_not_committed_and_unknown() {
        use crate::inbound::{GapStatus, Journal};
        use crate::onebot::{MemoryOneBot, MemoryReply, OneBot};
        use serde_json::json;

        let cfg = json!({"consoleToken": "synthetic-console-token-73", "ownerQQ": 8808});
        let (root, context) = alert_test_context("gaps", &cfg);
        let journal = Journal::open(&context).unwrap();
        let make_claimed_gap = |from_ms: i64| -> i64 {
            let id = journal.open_gap("group:1", from_ms, from_ms + 100, from_ms + 100).unwrap();
            journal
                .set_gap_result(id, GapStatus::Unrecovered, "test", "d", 0, from_ms + 100)
                .unwrap();
            assert!(journal.claim_gap_notice(&[id]).unwrap());
            id
        };
        let gap_ok = make_claimed_gap(1_000);
        let gap_not_committed = make_claimed_gap(2_000);
        let gap_unknown = make_claimed_gap(3_000);

        let mem = MemoryOneBot::new();
        assert!(deliver_private_with(
            PrivateJob {
                context: context.clone(),
                owner: 8808,
                body: "gap ok".into(),
                key: "gap-ok".into(),
                target: AlertTarget::Gaps(vec![gap_ok]),
            },
            |_| Ok(OneBot::in_memory(mem.clone())),
        ));

        mem.push_reply(
            "send_private_msg",
            MemoryReply::NotCommitted("connect refused".into()),
        );
        assert!(!deliver_private_with(
            PrivateJob {
                context: context.clone(),
                owner: 8808,
                body: "gap refused".into(),
                key: "gap-refused".into(),
                target: AlertTarget::Gaps(vec![gap_not_committed]),
            },
            |_| Ok(OneBot::in_memory(mem.clone())),
        ));

        mem.push_reply(
            "send_private_msg",
            MemoryReply::TimeoutUnknown("read timed out".into()),
        );
        assert!(!deliver_private_with(
            PrivateJob {
                context: context.clone(),
                owner: 8808,
                body: "gap unknown".into(),
                key: "gap-unknown".into(),
                target: AlertTarget::Gaps(vec![gap_unknown]),
            },
            |_| Ok(OneBot::in_memory(mem.clone())),
        ));

        let gaps = journal.gaps().unwrap();
        let by_id = |id: i64| gaps.iter().find(|g| g.id == id).unwrap();
        assert_eq!(by_id(gap_ok).notice_state, "sent");
        assert!(by_id(gap_ok).notified_ms > 0);
        assert_eq!(by_id(gap_not_committed).notice_state, "pending");
        assert_eq!(by_id(gap_not_committed).notified_ms, 0);
        assert_eq!(by_id(gap_unknown).notice_state, "unknown");
        assert_eq!(by_id(gap_unknown).notified_ms, 0);
        let pending_ids: Vec<i64> = journal.unnotified_gaps().unwrap().into_iter().map(|g| g.id).collect();
        assert_eq!(pending_ids, vec![gap_not_committed]);
        assert_eq!(mem.count("send_private_msg"), 3);
        drop(journal);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn deliver_private_with_route_alert_releases_not_committed_and_retains_unknown() {
        use crate::harness::route_health;
        use crate::harness::routes;
        use crate::onebot::{MemoryOneBot, MemoryReply, OneBot};
        use serde_json::json;

        let cfg = json!({
            "consoleToken": "synthetic-console-token-73",
            "ownerQQ": 8808,
            "harness": { "routes": [{ "id": "primary-route", "model": "fixture-gpt-primary" }] }
        });
        let (root, context) = alert_test_context("route-alert", &cfg);
        let chain = routes::chain(&cfg).unwrap();
        route_health::observe(
            &context,
            &chain,
            0,
            route_health::Seen::Failed { class: "quota" },
        );
        let state_path = root.join("data").join(route_health::FILE);
        let stored: Value = serde_json::from_str(&std::fs::read_to_string(&state_path).unwrap()).unwrap();
        let chain_hash = stored["chain"].as_str().unwrap().to_string();
        let episode = stored["allFailed"]["n"].as_u64().unwrap();

        let mem = MemoryOneBot::new();
        mem.push_reply(
            "send_private_msg",
            MemoryReply::NotCommitted("connect refused".into()),
        );
        assert!(!deliver_private_with(
            PrivateJob {
                context: context.clone(),
                owner: 8808,
                body: "routes down".into(),
                key: "route-refused".into(),
                target: AlertTarget::RouteAlert {
                    chain_hash: chain_hash.clone(),
                    episode,
                },
            },
            |_| Ok(OneBot::in_memory(mem.clone())),
        ));
        let after_refused: Value =
            serde_json::from_str(&std::fs::read_to_string(&state_path).unwrap()).unwrap();
        assert_eq!(after_refused["allFailed"]["alerted"], false);
        assert!(after_refused["allFailed"].get("claim").is_none());

        mem.push_reply(
            "send_private_msg",
            MemoryReply::Unknown("socket closed".into()),
        );
        assert!(!deliver_private_with(
            PrivateJob {
                context: context.clone(),
                owner: 8808,
                body: "routes down".into(),
                key: "route-unknown".into(),
                target: AlertTarget::RouteAlert {
                    chain_hash: chain_hash.clone(),
                    episode,
                },
            },
            |_| Ok(OneBot::in_memory(mem.clone())),
        ));
        let after_unknown: Value =
            serde_json::from_str(&std::fs::read_to_string(&state_path).unwrap()).unwrap();
        assert_eq!(after_unknown["allFailed"]["alerted"], true);
        assert!(!route_health::begin_alert_delivery(&context, &chain_hash, episode).unwrap());
        assert_eq!(mem.count("send_private_msg"), 2);
        std::fs::remove_dir_all(root).unwrap();
    }

    fn assert_skipped(context: &RuntimeContext, key: &str) {
        let records = crate::recovery_log::page(context, &crate::run_record::Query::default())
            .unwrap()
            .records;
        let expected_event = format!("owner-alert-{key}");
        let skipped = records
            .iter()
            .find(|r| r.event == expected_event)
            .unwrap();
        assert_eq!(skipped.outcome, Outcome::Skipped);
    }

    fn plain_job(context: &RuntimeContext, owner: i64, key: &str) -> PrivateJob {
        PrivateJob {
            context: context.clone(),
            owner,
            body: format!("stale {key}"),
            key: key.into(),
            target: AlertTarget::Plain,
        }
    }

    #[test]
    fn deliver_private_with_suppresses_plain_alert_when_owner_changes() {
        use crate::onebot::{MemoryOneBot, OneBot};
        use serde_json::json;

        let cfg = json!({"consoleToken": "synthetic-console-token-73", "ownerQQ": 8808});
        let (root, context) = alert_test_context("owner-changed", &cfg);
        std::fs::write(
            root.join("config/config.json"),
            json!({"consoleToken": "synthetic-console-token-73", "ownerQQ": 9909}).to_string(),
        )
        .unwrap();

        let mem = MemoryOneBot::new();
        let mut builder_called = false;
        let delivered = deliver_private_with(plain_job(&context, 8808, "owner-changed"), |_| {
            builder_called = true;
            Ok(OneBot::in_memory(mem.clone()))
        });
        assert!(!delivered);
        assert!(!builder_called, "OneBot builder must not run when ownerQQ changed");
        assert_eq!(mem.count("send_private_msg"), 0);
        assert_skipped(&context, "owner-changed");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn deliver_private_with_passes_latest_reloaded_config_to_onebot_builder() {
        use crate::onebot::{MemoryOneBot, OneBot};
        use serde_json::json;

        let cfg = json!({"consoleToken": "synthetic-console-token-73", "ownerQQ": 8808});
        let (root, context) = alert_test_context("reload-latest", &cfg);
        std::fs::write(
            root.join("config/config.json"),
            json!({
                "consoleToken": "synthetic-console-token-73",
                "ownerQQ": 8808,
                "snowluma": {"httpUrl": "http://127.0.0.1:4321"}
            })
            .to_string(),
        )
        .unwrap();

        let mem = MemoryOneBot::new();
        let mut seen_url = None;
        let delivered = deliver_private_with(plain_job(&context, 8808, "reload-latest"), |latest| {
            seen_url = latest
                .pointer("/snowluma/httpUrl")
                .and_then(Value::as_str)
                .map(str::to_string);
            Ok(OneBot::in_memory(mem.clone()))
        });
        assert!(delivered);
        assert_eq!(seen_url.as_deref(), Some("http://127.0.0.1:4321"));
        assert_eq!(mem.count("send_private_msg"), 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn deliver_private_with_suppresses_alert_when_owner_cleared_or_overridden() {
        use crate::onebot::{MemoryOneBot, OneBot};
        use serde_json::json;

        let cfg = json!({"consoleToken": "synthetic-console-token-73", "ownerQQ": 8808});
        let (root, context) = alert_test_context("owner-cleared", &cfg);
        std::fs::write(
            root.join("config/config.json"),
            json!({"consoleToken": "synthetic-console-token-73"}).to_string(),
        )
        .unwrap();

        let mem = MemoryOneBot::new();
        let delivered_cleared =
            deliver_private_with(plain_job(&context, 8808, "owner-cleared"), |_| {
                Ok(OneBot::in_memory(mem.clone()))
            });
        assert!(!delivered_cleared);
        assert_eq!(mem.count("send_private_msg"), 0);
        assert_skipped(&context, "owner-cleared");

        std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
        let (status, reply) = crate::console::admin_request(
            &context,
            "POST",
            "/api/settings/set",
            Some(&json!({"setting": "ownerQQ", "value": 9909, "confirm": true})),
        );
        assert_eq!(status, 200, "{reply}");
        let delivered_overridden =
            deliver_private_with(plain_job(&context, 8808, "owner-overridden"), |_| {
                Ok(OneBot::in_memory(mem.clone()))
            });
        assert!(!delivered_overridden);
        assert_eq!(mem.count("send_private_msg"), 0);
        assert_skipped(&context, "owner-overridden");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn deliver_private_with_releases_gap_notice_when_owner_changes() {
        use crate::inbound::{GapStatus, Journal};
        use crate::onebot::{MemoryOneBot, OneBot};
        use serde_json::json;

        let cfg = json!({"consoleToken": "synthetic-console-token-73", "ownerQQ": 8808});
        let (root, context) = alert_test_context("gap-owner-changed", &cfg);
        let journal = Journal::open(&context).unwrap();
        let gap_id = journal.open_gap("group:1", 1_000, 1_100, 1_100).unwrap();
        journal
            .set_gap_result(gap_id, GapStatus::Unrecovered, "test", "d", 0, 1_100)
            .unwrap();
        assert!(journal.claim_gap_notice(&[gap_id]).unwrap());

        std::fs::write(
            root.join("config/config.json"),
            json!({"consoleToken": "synthetic-console-token-73", "ownerQQ": 9909}).to_string(),
        )
        .unwrap();

        let mem = MemoryOneBot::new();
        let delivered = deliver_private_with(
            PrivateJob {
                context: context.clone(),
                owner: 8808,
                body: "gap stale".into(),
                key: "gap-owner-changed".into(),
                target: AlertTarget::Gaps(vec![gap_id]),
            },
            |_| Ok(OneBot::in_memory(mem.clone())),
        );
        assert!(!delivered);
        assert_eq!(mem.count("send_private_msg"), 0);
        let gaps = journal.gaps().unwrap();
        let gap = gaps.iter().find(|g| g.id == gap_id).unwrap();
        assert_eq!(gap.notice_state, "pending");
        assert_eq!(gap.notified_ms, 0);
        let pending_ids: Vec<i64> = journal
            .unnotified_gaps()
            .unwrap()
            .into_iter()
            .map(|g| g.id)
            .collect();
        assert_eq!(pending_ids, vec![gap_id]);
        assert_skipped(&context, "gap-owner-changed");
        drop(journal);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn deliver_private_with_releases_route_alert_when_owner_changes() {
        use crate::harness::route_health;
        use crate::harness::routes;
        use crate::onebot::{MemoryOneBot, OneBot};
        use serde_json::json;

        let cfg = json!({
            "consoleToken": "synthetic-console-token-73",
            "ownerQQ": 8808,
            "harness": { "routes": [{ "id": "primary-route", "model": "fixture-gpt-primary" }] }
        });
        let (root, context) = alert_test_context("route-owner-changed", &cfg);
        let chain = routes::chain(&cfg).unwrap();
        route_health::observe(
            &context,
            &chain,
            0,
            route_health::Seen::Failed { class: "quota" },
        );
        let state_path = root.join("data").join(route_health::FILE);
        let mut stored: Value =
            serde_json::from_str(&std::fs::read_to_string(&state_path).unwrap()).unwrap();
        stored["allFailed"]["claim"] = json!({"at": crate::parity_clock::now_ms()});
        std::fs::write(&state_path, stored.to_string()).unwrap();
        let chain_hash = stored["chain"].as_str().unwrap().to_string();
        let episode = stored["allFailed"]["n"].as_u64().unwrap();

        std::fs::write(
            root.join("config/config.json"),
            json!({
                "consoleToken": "synthetic-console-token-73",
                "ownerQQ": 9909,
                "harness": { "routes": [{ "id": "primary-route", "model": "fixture-gpt-primary" }] }
            })
            .to_string(),
        )
        .unwrap();

        let mem = MemoryOneBot::new();
        let delivered = deliver_private_with(
            PrivateJob {
                context: context.clone(),
                owner: 8808,
                body: "routes down".into(),
                key: "route-owner-changed".into(),
                target: AlertTarget::RouteAlert {
                    chain_hash: chain_hash.clone(),
                    episode,
                },
            },
            |_| Ok(OneBot::in_memory(mem.clone())),
        );
        assert!(!delivered);
        assert_eq!(mem.count("send_private_msg"), 0);
        let after: Value =
            serde_json::from_str(&std::fs::read_to_string(&state_path).unwrap()).unwrap();
        assert_eq!(after["allFailed"]["alerted"], false);
        assert!(after["allFailed"].get("claim").is_none());
        assert_skipped(&context, "route-owner-changed");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn deliver_private_with_suppresses_alert_when_config_is_invalid() {
        use crate::onebot::{MemoryOneBot, OneBot};
        use serde_json::json;

        let cfg = json!({"consoleToken": "synthetic-console-token-73", "ownerQQ": 8808});
        let (root, context) = alert_test_context("invalid-cfg", &cfg);
        std::fs::write(root.join("config/config.json"), "{not-valid-json").unwrap();

        let mem = MemoryOneBot::new();
        let delivered = deliver_private_with(plain_job(&context, 8808, "invalid-cfg"), |_| {
            Ok(OneBot::in_memory(mem.clone()))
        });
        assert!(!delivered);
        assert_eq!(mem.count("send_private_msg"), 0);
        assert_skipped(&context, "invalid-cfg");
        std::fs::remove_dir_all(root).unwrap();
    }
}
