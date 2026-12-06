//! Ticket 27: the Rust-internal scheduler and the fixed registry of background tasks.
//!
//! Windows starts Rust once (one hidden start task); everything that used to be a separate scheduled task is a timer
//! here. The registry is a closed list: the web page and the CLI can trigger only these ids, and each id maps to a fixed
//! program and arguments resolved under the installation root (phase B supplies the resolver). There is no route that
//! runs an arbitrary command or path.
//!
//! Time is injected ([`Clock`]); schedules use the runtime's civil clock. A
//! missed slot (the process was down) is not caught up; a late tick runs the slot once. Every trigger goes through
//! [`crate::task_runs::TaskStore::claim`], so a schedule slot runs once and a running task is never started twice.
#![allow(dead_code)]

use crate::lifecycle::Effective;
use crate::task_runs::{Claim, Finish, RunHandle, RunSource, RunView, TaskStore};
use jiff::{tz::{AmbiguousTimestamp, TimeZone}, Timestamp};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The bridge clock shared with ticket 25's retry policy (`parity_clock::now_ms` in production, injected in tests).
pub use crate::dependency::{Clock, SystemClock};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Schedule {
    /// Every `minutes` (a divisor of a day), at `offset` minutes past local midnight and every period after.
    Every { minutes: u32, offset: u32 },
    Daily { hour: u32, minute: u32 },
    /// The first day of each month at the given local hour and minute.
    Monthly { hour: u32, minute: u32 },
    /// Only by hand.
    Manual,
}

impl Schedule {
    pub fn describe(self) -> String {
        match self {
            Schedule::Every { minutes, offset } if minutes % 60 == 0 => {
                format!("每 {} 小时（第 {} 分）", minutes / 60, offset % 60)
            }
            Schedule::Every { minutes, offset } => format!("每 {minutes} 分钟（偏移 {offset} 分）"),
            Schedule::Daily { hour, minute } => format!("每天 {hour:02}:{minute:02}"),
            Schedule::Monthly { hour, minute } => format!("每月 1 日 {hour:02}:{minute:02}"),
            Schedule::Manual => "仅手动".to_string(),
        }
    }
}

/// Resolves a civil wall-clock time to its UTC instant: a fold uses its first occurrence and a DST gap
/// shifts forward to the post-gap valid time (`compatible()`).
fn resolve_civil_slot(slot: AmbiguousTimestamp) -> Option<Timestamp> {
    slot.compatible().ok()
}

/// The first slot strictly after `after_ms` (`stamp > after_ms`), using the offset in force at the slot.
///
/// Daily and monthly schedules resolve DST gaps (`AmbiguousOffset::Gap`) to the shifted post-gap valid time
/// and folds to their first occurrence.
pub fn next_due(schedule: Schedule, after_ms: i64, zone: &TimeZone) -> Option<i64> {
    let after = Timestamp::from_millisecond(after_ms).ok()?;
    match schedule {
        Schedule::Manual => None,
        Schedule::Daily { hour, minute } | Schedule::Monthly { hour, minute }
            if hour < 24 && minute < 60 =>
        {
            let mut date = after.to_zoned(zone.clone()).date();
            loop {
                let is_scheduled_day = !matches!(schedule, Schedule::Monthly { .. }) || date.day() == 1;
                if is_scheduled_day {
                    let civil = date.at(hour as i8, minute as i8, 0, 0);
                    let slot = zone.to_ambiguous_timestamp(civil);
                    let stamp = resolve_civil_slot(slot)?;
                    if stamp > after {
                        return Some(stamp.as_millisecond());
                    }
                }
                date = date.tomorrow().ok()?;
            }
        }
        Schedule::Daily { .. } | Schedule::Monthly { .. } => None,
        Schedule::Every { minutes, offset } => {
            let period = i64::from(minutes) * 60_000;
            if period == 0 || 86_400_000 % period != 0 {
                return None;
            }
            let shift = (i64::from(offset) * 60_000) % period;
            let mut lower = after_ms;
            let mut segment = after;
            loop {
                let offset_ms = i64::from(zone.to_offset(segment).seconds()) * 1_000;
                let slot = lower + period - (lower + offset_ms - shift).rem_euclid(period);
                let stamp = Timestamp::from_millisecond(slot).ok()?;
                match zone.following(segment).next().filter(|transition| transition.timestamp() <= stamp) {
                    Some(transition) => {
                        segment = transition.timestamp();
                        // The first instant of the new segment can itself be a slot.
                        lower = segment.as_millisecond() - 1;
                    }
                    None => return Some(slot),
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TaskId {
    Watchdog,
    ConsoleRestart,
    MemoryDigest,
    MemoryDigestCheck,
    Backup,
    MemoryBackup,
    MemoryRestoreTest,
}

impl TaskId {
    pub fn as_str(self) -> &'static str {
        match self {
            TaskId::Watchdog => "watchdog",
            TaskId::ConsoleRestart => "console-restart",
            TaskId::MemoryDigest => "memory-digest",
            TaskId::MemoryDigestCheck => "memory-digest-check",
            TaskId::Backup => "backup",
            TaskId::MemoryBackup => "memory-backup",
            TaskId::MemoryRestoreTest => "memory-restore-test",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        REGISTRY.iter().map(|t| t.id).find(|id| id.as_str() == text)
    }
}

/// What a task runs. Every registered task executes as a Rust job inside this binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskAction {
    /// A Rust job inside this binary.
    Internal,
}

#[derive(Debug, Clone, Copy)]
pub struct TaskDef {
    pub id: TaskId,
    pub title: &'static str,
    /// What running it does, shown before a manual trigger.
    pub effect: &'static str,
    pub schedule: Schedule,
    pub action: TaskAction,
    pub enabled_by_default: bool,
    /// Runs while the desired state holds jobs (stopped, maintenance): the watchdog enforces the hold itself.
    pub runs_when_held: bool,
    /// Either output stream can carry chat text; both streams are withheld from the run log.
    pub chat_output: bool,
    pub timeout: Duration,
    /// The Windows scheduled task it replaces.
    pub replaces: Option<&'static str>,
}

pub const REGISTRY: &[TaskDef] = &[
    TaskDef {
        id: TaskId::Watchdog,
        title: "看门狗",
        effect: "按期望状态检查控制台与 live 处理权；只启动缺失实例，只停止身份已核实的实例",
        schedule: Schedule::Every { minutes: 2, offset: 0 },
        action: TaskAction::Internal,
        enabled_by_default: true,
        runs_when_held: true,
        chat_output: false,
        timeout: Duration::from_secs(90),
        replaces: Some("QQBot-GrayWatchdog"),
    },
    TaskDef {
        id: TaskId::MemoryDigest,
        title: "记忆整理",
        effect: "整理过去一天活跃会话的长期记忆",
        schedule: Schedule::Daily { hour: crate::settings::DIGEST_CLOCK.hour, minute: crate::settings::DIGEST_CLOCK.minute },
        action: TaskAction::Internal,
        enabled_by_default: true,
        runs_when_held: false,
        chat_output: true,
        timeout: Duration::from_secs(2 * 3600),
        replaces: Some("QQBot-MemoryDigest"),
    },
    TaskDef {
        id: TaskId::MemoryDigestCheck,
        title: "记忆整理检查",
        effect: "整理上下文超过阈值且继续增长的会话记忆",
        schedule: Schedule::Every { minutes: 30, offset: crate::settings::DIGEST_CHECK_PHASE },
        action: TaskAction::Internal,
        enabled_by_default: true,
        runs_when_held: false,
        chat_output: true,
        timeout: Duration::from_secs(30 * 60),
        replaces: Some("QQBot-MemoryDigestCheck"),
    },
    TaskDef {
        id: TaskId::Backup,
        title: "备份",
        effect: "备份配置、状态与记忆库，并校验备份完整性",
        schedule: Schedule::Daily { hour: crate::settings::BACKUP_CLOCK.hour, minute: crate::settings::BACKUP_CLOCK.minute },
        action: TaskAction::Internal,
        enabled_by_default: true,
        runs_when_held: false,
        chat_output: false,
        timeout: Duration::from_secs(3600),
        replaces: Some("QQBot-Backup"),
    },
    TaskDef {
        id: TaskId::ConsoleRestart,
        title: "重启控制台",
        effect: "由监督进程核验所有者后重启控制台",
        schedule: Schedule::Manual,
        action: TaskAction::Internal,
        enabled_by_default: true,
        runs_when_held: false,
        chat_output: false,
        timeout: Duration::from_secs(60),
        replaces: None,
    },
    TaskDef {
        id: TaskId::MemoryBackup,
        title: "记忆备份",
        effect: "在本地创建记忆库快照，保留最近 14 份",
        schedule: Schedule::Daily { hour: 4, minute: 0 },
        action: TaskAction::Internal,
        enabled_by_default: true,
        runs_when_held: false,
        chat_output: false,
        timeout: Duration::from_secs(3600),
        replaces: None,
    },
    TaskDef {
        id: TaskId::MemoryRestoreTest,
        title: "记忆恢复测试",
        effect: "在临时运行目录中恢复并验证最近的记忆备份",
        schedule: Schedule::Monthly { hour: 5, minute: 30 },
        action: TaskAction::Internal,
        enabled_by_default: true,
        runs_when_held: false,
        chat_output: false,
        timeout: Duration::from_secs(3600),
        replaces: None,
    },
];

pub fn task_def(id: TaskId) -> &'static TaskDef {
    REGISTRY.iter().find(|t| t.id == id).expect("every TaskId is registered")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
    Migrated,
    Retired,
}

/// The ten Windows scheduled tasks found on 2026-10-23 (`ops-investigation.md`) and what replaces them.
#[derive(Debug, Clone, Copy)]
pub struct LegacyTask {
    pub name: &'static str,
    pub disposition: Disposition,
    pub replacement: Option<&'static str>,
    pub note: &'static str,
}

pub const LEGACY_TASKS: &[LegacyTask] = &[
    LegacyTask { name: "QQBot", disposition: Disposition::Retired, replacement: None, note: "每 15 分钟启动旧 JS bridge，会与 Rust 唯一处理权冲突" },
    LegacyTask { name: "QQBot-ABReport", disposition: Disposition::Retired, replacement: None, note: "影子 A/B 与日报执行入口已退役" },
    LegacyTask { name: "QQBot-Backup", disposition: Disposition::Migrated, replacement: Some("backup"), note: "" },
    LegacyTask { name: "QQBot-GrayWatchdog", disposition: Disposition::Migrated, replacement: Some("watchdog"), note: "Node 看门狗由 Rust 看门狗取代" },
    LegacyTask { name: "QQBot-MemoryDigest", disposition: Disposition::Migrated, replacement: Some("memory-digest"), note: "" },
    LegacyTask { name: "QQBot-MemoryDigestCheck", disposition: Disposition::Migrated, replacement: Some("memory-digest-check"), note: "" },
    LegacyTask { name: "QQBot-RBridgeShadow", disposition: Disposition::Retired, replacement: None, note: "影子 A/B 已退役（2026-10-27 重复发言事故后停用），不得重新启用" },
    LegacyTask { name: "QQBot-RestartDsh", disposition: Disposition::Retired, replacement: None, note: "2026-10-23 已删除，不得恢复；DSH 重启改由生命周期入口处理" },
    LegacyTask { name: "QQBot-StartAll", disposition: Disposition::Retired, replacement: None, note: "依赖由监督进程直接管理" },
    LegacyTask { name: "QQBot-UpstreamCheck", disposition: Disposition::Retired, replacement: None, note: "旧上游检查脚本已退役" },
];

/// The schedule the current configuration assigns this task.
pub(crate) fn configured_schedule(def: &TaskDef, cfg: &serde_json::Value) -> Schedule {
    use crate::settings::{self, BACKUP_TIME, DIGEST_CHECK_MINUTE, DIGEST_TIME};
    let setting = match def.id {
        TaskId::MemoryDigest => &DIGEST_TIME,
        TaskId::Backup => &BACKUP_TIME,
        TaskId::MemoryDigestCheck => return Schedule::Every { minutes: 30, offset: DIGEST_CHECK_MINUTE.integer(cfg) as u32 },
        _ => return def.schedule,
    };
    let (hour, minute) = settings::daily(setting, cfg);
    Schedule::Daily { hour, minute }
}

// ---- scheduler -------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Due {
    pub task: TaskId,
    pub slot: i64,
}

impl Due {
    /// The de-duplication key of this slot: one run per task and slot, however often it is triggered.
    pub fn dedup_key(&self) -> String {
        format!("scheduled:{}:{}", self.task.as_str(), self.slot)
    }
}

#[derive(Debug)]
struct Entry {
    task: TaskId,
    schedule: Schedule,
    enabled: bool,
    next: Option<i64>,
}

#[derive(Debug)]
pub struct Scheduler {
    entries: Vec<Entry>,
    zone: TimeZone,
}

impl Scheduler {
    /// Schedule every registered task from `now`; slots before `now` are not caught up.
    pub fn new(enabled: impl Fn(&TaskDef) -> bool, zone: TimeZone, now: i64) -> Self {
        let entries = REGISTRY
            .iter()
            .map(|def| {
                let on = enabled(def);
                Entry { task: def.id, schedule: def.schedule, enabled: on, next: on.then(|| next_due(def.schedule, now, &zone)).flatten() }
            })
            .collect();
        Self { entries, zone }
    }

    /// Slots that are due at `now`, each task at most once however late the tick is.
    pub fn tick(&mut self, now: i64) -> Vec<Due> {
        let mut due = Vec::new();
        for entry in self.entries.iter_mut().filter(|e| e.enabled) {
            if let Some(slot) = entry.next.filter(|slot| *slot <= now) {
                due.push(Due { task: entry.task, slot });
                entry.next = next_due(entry.schedule, now, &self.zone);
            }
        }
        due
    }

    pub fn next_run(&self, task: TaskId) -> Option<i64> {
        self.entries.iter().find(|e| e.task == task).and_then(|e| e.next)
    }

    pub fn enabled(&self, task: TaskId) -> bool {
        self.entries.iter().any(|e| e.task == task && e.enabled)
    }

    pub fn schedule(&self, task: TaskId) -> Option<Schedule> {
        self.entries.iter().find(|e| e.task == task).map(|e| e.schedule)
    }

    /// Changes the civil time zone and recomputes each enabled entry strictly after `now` (`stamp > now`).
    /// A slot due at or before `now` (including the exact update second) is not caught up.
    pub(crate) fn set_zone(&mut self, zone: TimeZone, now: i64) {
        if self.zone == zone {
            return;
        }
        self.zone = zone;
        for entry in &mut self.entries {
            entry.next = if entry.enabled { next_due(entry.schedule, now, &self.zone) } else { None };
        }
    }

    pub(crate) fn refresh_schedules(&mut self, cfg: &serde_json::Value, now: i64) {
        for def in REGISTRY {
            self.set_schedule(def.id, configured_schedule(def, cfg), now);
        }
    }

    /// Unchanged refreshes preserve pending slots, including when already due. When `schedule` changes,
    /// the next slot is recomputed strictly after `now` (`stamp > now`), so a slot at or before `now` is dropped.
    pub fn set_schedule(&mut self, task: TaskId, schedule: Schedule, now: i64) {
        if let Some(entry) = self.entries.iter_mut().find(|e| e.task == task && e.schedule != schedule) {
            entry.schedule = schedule;
            entry.next = if entry.enabled { next_due(schedule, now, &self.zone) } else { None };
        }
    }

    pub fn set_enabled(&mut self, task: TaskId, on: bool, now: i64) {
        if let Some(entry) = self.entries.iter_mut().find(|e| e.task == task) {
            entry.enabled = on;
            entry.next = if on { next_due(entry.schedule, now, &self.zone) } else { None };
        }
    }
}

// ---- dispatcher ------------------------------------------------------------------------------

/// Runs one task to its end. It receives the run (for logging) and a cancel flag it must honour.
pub trait Executor: Send + Sync {
    fn execute(&self, task: &TaskDef, run: &mut RunHandle, cancel: &AtomicBool) -> Finish;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trigger {
    /// A new run was created; its result is in the store when it ends (never reported as done here).
    Started(RunView),
    Duplicate(RunView),
    AlreadyRunning(Option<RunView>),
    /// The desired state holds jobs (stopped, maintenance) or cannot be read.
    Held(String),
    Refused(String),
    Unavailable(String),
}

pub struct Dispatcher {
    store: Arc<TaskStore>,
    executor: Arc<dyn Executor>,
    clock: Arc<dyn Clock>,
    cancels: Mutex<HashMap<String, Arc<AtomicBool>>>,
}

impl Dispatcher {
    pub fn new(store: Arc<TaskStore>, executor: Arc<dyn Executor>, clock: Arc<dyn Clock>) -> Arc<Self> {
        Arc::new(Self { store, executor, clock, cancels: Mutex::new(HashMap::new()) })
    }

    pub fn store(&self) -> &Arc<TaskStore> {
        &self.store
    }

    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.clock
    }

    /// A scheduled slot. Jobs are held by a stopped/maintenance or unreadable desired state (the watchdog still runs and
    /// enforces the hold itself).
    pub fn on_due(self: &Arc<Self>, due: Due, desired: &Effective) -> Trigger {
        let def = task_def(due.task);
        if !def.runs_when_held {
            match desired {
                Effective::Unknown(reason) => return Trigger::Held(format!("desired state is unknown: {reason}")),
                Effective::Act { wants, state } if !wants.jobs => {
                    return Trigger::Held(format!("background jobs are held while {}", state.as_str()))
                }
                Effective::Act { .. } => {}
            }
        }
        self.start(def, RunSource::Scheduled, None, Some(&due.dedup_key()), "scheduler")
    }

    /// A manual trigger. `request_id` is the client's idempotency key: repeating it returns the first run.
    pub fn manual(self: &Arc<Self>, task: TaskId, request_id: &str, by: &str) -> Trigger {
        self.start(task_def(task), RunSource::Manual, Some(request_id), None, by)
    }

    pub fn start(
        self: &Arc<Self>,
        def: &'static TaskDef,
        source: RunSource,
        request_id: Option<&str>,
        dedup_key: Option<&str>,
        by: &str,
    ) -> Trigger {
        let now = self.clock.now_ms();
        let handle = match self.store.claim(def.id.as_str(), source, request_id, dedup_key, by, now) {
            Claim::Started(handle) => handle,
            Claim::Duplicate(run) => return Trigger::Duplicate(run),
            Claim::AlreadyRunning(run) => return Trigger::AlreadyRunning(run),
            Claim::Conflict(reason) => return Trigger::Refused(reason),
            Claim::Unavailable(reason) => return Trigger::Unavailable(reason),
        };
        let view = handle.view().clone();
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancels.lock().unwrap_or_else(|p| p.into_inner()).insert(view.run_id.clone(), cancel.clone());
        let this = self.clone();
        std::thread::spawn(move || {
            let mut handle = handle;
            let finish = this.executor.execute(def, &mut handle, &cancel);
            let run_id = handle.run_id().to_string();
            // Publishing the terminal state and retiring cancellation are one operation to callers:
            // a cancellation that observes a completed run must not still be accepted.
            let mut cancels = this.cancels.lock().unwrap_or_else(|p| p.into_inner());
            if let Err(error) = handle.finish(finish, this.clock.now_ms()) {
                crate::safe_println!("[tasks] run {run_id} result could not be recorded: {error}");
            }
            cancels.remove(&run_id);
        });
        Trigger::Started(view)
    }

    /// Ask a run of this process to stop. `false` when it is not running here.
    pub fn cancel(&self, run_id: &str) -> bool {
        match self.cancels.lock().unwrap_or_else(|p| p.into_inner()).get(run_id) {
            Some(flag) => {
                flag.store(true, Ordering::SeqCst);
                true
            }
            None => false,
        }
    }
}

/// Drive `scheduler` until `stop`: every `period`, hand due slots to the dispatcher with the current desired state.
pub fn run_scheduler(
    scheduler: Arc<Mutex<Scheduler>>,
    dispatcher: Arc<Dispatcher>,
    desired: impl Fn(i64) -> Effective,
    sleep: impl Fn(Duration),
    period: Duration,
    stop: &AtomicBool,
) {
    while !stop.load(Ordering::SeqCst) {
        let now = dispatcher.clock().now_ms();
        let due = scheduler.lock().unwrap_or_else(|p| p.into_inner()).tick(now);
        if !due.is_empty() {
            let effective = desired(now);
            for slot in due {
                match dispatcher.on_due(slot, &effective) {
                    Trigger::Started(_) | Trigger::Duplicate(_) => {}
                    other => crate::safe_println!("[tasks] {} slot {} not run: {other:?}", slot.task.as_str(), slot.slot),
                }
            }
        }
        sleep(period);
    }
}

// ---- command executor ------------------------------------------------------------------------

pub type InternalJob = Box<dyn Fn(&TaskDef, &mut RunHandle, &AtomicBool) -> Finish + Send + Sync>;

pub struct CommandExecutor {
    internal: InternalJob,
    clock: Arc<dyn Clock>,
    admission: Option<Admission>,
}

pub struct AdmissionGuard(#[allow(dead_code)] AdmissionLock);

enum AdmissionLock {
    Scheduled(std::fs::File),
    Manual(crate::conversation_state::Gate),
}

impl AdmissionGuard {
    pub(crate) fn scheduled(lock: std::fs::File) -> Self {
        Self(AdmissionLock::Scheduled(lock))
    }

    pub(crate) fn manual(gate: crate::conversation_state::Gate) -> Self {
        Self(AdmissionLock::Manual(gate))
    }
}

pub type Admission = Box<dyn Fn(&TaskDef, &RunHandle) -> Result<Option<AdmissionGuard>, String> + Send + Sync>;

impl CommandExecutor {
    pub fn new(internal: InternalJob, clock: Arc<dyn Clock>) -> Self {
        Self { internal, clock, admission: None }
    }

    pub fn with_admission(mut self, admission: Admission) -> Self {
        self.admission = Some(admission);
        self
    }
}

impl Executor for CommandExecutor {
    fn execute(&self, def: &TaskDef, run: &mut RunHandle, cancel: &AtomicBool) -> Finish {
        let admission = match &self.admission {
            Some(check) => match check(def, run) {
                Ok(guard) => guard,
                Err(reason) => return Finish::Cancelled { reason },
            },
            None => None,
        };
        if let Err(error) = run.mark_running(None, self.clock.now_ms()) {
            return Finish::Unknown { reason: error };
        }
        // Long internal jobs recheck desired state themselves; release the configuration gate
        // before waiting for dependencies, queuing memory_write work or streaming a backup.
        if matches!(
            def.id,
            TaskId::MemoryDigest | TaskId::MemoryDigestCheck | TaskId::Backup
                | TaskId::MemoryBackup | TaskId::MemoryRestoreTest
        ) {
            drop(admission);
        }
        (self.internal)(def, run, cancel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use crate::dependency::ManualClock;
    use crate::lifecycle::{DesiredState, Wants};
    use crate::task_runs::{credential_redactor, LogStream, RunQuery, RunState, StoreLimits};

    const H: i64 = 3_600_000;
    const M: i64 = 60_000;
    /// 2026-10-30 00:00 at UTC+8, as UTC ms.
    const MIDNIGHT: i64 = 1_793_289_600_000;

    fn running() -> Effective {
        Effective::Act { state: DesiredState::Running, wants: Wants { live: true, console: true, jobs: true } }
    }

    #[test]
    fn next_due_follows_local_wall_clock() {
        let tz = &crate::local_time::beijing_tariff_zone();
        let daily3 = Schedule::Daily { hour: 3, minute: 0 };
        assert_eq!(next_due(daily3, MIDNIGHT, tz), Some(MIDNIGHT + 3 * H));
        assert_eq!(next_due(daily3, MIDNIGHT + 3 * H, tz), Some(MIDNIGHT + 27 * H), "strictly after");
        assert_eq!(next_due(daily3, MIDNIGHT + 3 * H - 1, tz), Some(MIDNIGHT + 3 * H));
        let check = Schedule::Every { minutes: 30, offset: 21 };
        assert_eq!(next_due(check, MIDNIGHT, tz), Some(MIDNIGHT + 21 * M));
        assert_eq!(next_due(check, MIDNIGHT + 21 * M, tz), Some(MIDNIGHT + 51 * M));
        assert_eq!(next_due(check, MIDNIGHT + 23 * H + 52 * M, tz), Some(MIDNIGHT + 24 * H + 21 * M), "wraps to the next day");
        let hourly33 = Schedule::Every { minutes: 60, offset: 33 };
        assert_eq!(next_due(hourly33, MIDNIGHT + 10 * H + 40 * M, tz), Some(MIDNIGHT + 11 * H + 33 * M));
        assert_eq!(next_due(Schedule::Every { minutes: 2, offset: 0 }, MIDNIGHT + 61_000, tz), Some(MIDNIGHT + 2 * M));
        assert_eq!(next_due(Schedule::Manual, MIDNIGHT, tz), None);
        assert_eq!(next_due(Schedule::Every { minutes: 7, offset: 0 }, MIDNIGHT, tz), None, "must divide a day");
        // UTC zone: 03:00 UTC is 11:00 at UTC+8
        assert_eq!(next_due(daily3, MIDNIGHT, &TimeZone::UTC), Some(MIDNIGHT + 11 * H));
    }

    #[test]
    fn next_due_monthly_crosses_the_year_boundary() {
        let schedule = Schedule::Monthly { hour: 5, minute: 30 };
        let ms = |utc: &str| utc.parse::<Timestamp>().unwrap().as_millisecond();
        let before = ms("2026-12-31T23:59:59Z");
        let january = ms("2027-01-01T05:30:00Z");
        let february = ms("2027-02-01T05:30:00Z");

        assert_eq!(next_due(schedule, before, &TimeZone::UTC), Some(january));
        assert_eq!(next_due(schedule, january, &TimeZone::UTC), Some(february));
    }

    #[test]
    fn next_due_monthly_follows_dst_and_uses_the_first_folded_time() {
        let schedule = Schedule::Monthly { hour: 1, minute: 30 };
        let zone = TimeZone::get("America/New_York").unwrap();
        let ms = |utc: &str| utc.parse::<Timestamp>().unwrap().as_millisecond();
        let october = ms("2026-10-01T05:30:00Z");
        let november = ms("2026-11-01T05:30:00Z");
        let december = ms("2026-12-01T06:30:00Z");

        assert_eq!(next_due(schedule, october, &zone), Some(november));
        assert_eq!(next_due(schedule, november, &zone), Some(december));
    }

    #[test]
    fn next_due_monthly_shifts_dst_gap_to_valid_time_on_the_first() {
        let zone = TimeZone::posix("PST8PDT,M3.1.0/05:00:00,M11.1.0/02:00:00").unwrap();
        let ms = |utc: &str| utc.parse::<Timestamp>().unwrap().as_millisecond();
        let schedule = task_def(TaskId::MemoryRestoreTest).schedule;
        assert_eq!(schedule, Schedule::Monthly { hour: 5, minute: 30 });

        // 2026-03-01 is the first Sunday of March: 05:00-08:00 jumps to 06:00-07:00.
        // 05:30 falls in the gap and must run at 06:30-07:00 (13:30Z), not skip to April.
        let before = ms("2026-03-01T12:00:00Z");
        let mid_gap_after_jump = ms("2026-03-01T13:15:00Z");
        let shifted = ms("2026-03-01T13:30:00Z");
        let april = ms("2026-04-01T12:30:00Z");

        assert_eq!(next_due(schedule, before, &zone), Some(shifted));
        assert_eq!(next_due(schedule, mid_gap_after_jump, &zone), Some(shifted));
        assert_eq!(next_due(schedule, shifted, &zone), Some(april));
    }

    #[test]
    fn registry_is_closed_and_every_schedule_is_valid() {
        for def in REGISTRY {
            assert_eq!(TaskId::parse(def.id.as_str()), Some(def.id));
            assert!(crate::task_runs::valid_run_id(def.id.as_str()));
            if def.schedule != Schedule::Manual {
                assert!(next_due(def.schedule, MIDNIGHT, &crate::local_time::beijing_tariff_zone()).is_some(), "{}", def.id.as_str());
            }
        }
        assert_eq!(TaskId::parse("rm -rf"), None);
        assert_eq!(TaskId::parse("../backup"), None);
        assert_eq!(LEGACY_TASKS.len(), 10);
        for legacy in LEGACY_TASKS {
            if let Some(id) = legacy.replacement {
                assert!(TaskId::parse(id).is_some(), "{}", legacy.name);
            }
        }
    }

    #[test]
    fn scheduler_runs_each_slot_once_and_does_not_catch_up() {
        let mut s = Scheduler::new(|d| d.enabled_by_default, crate::local_time::beijing_tariff_zone(), MIDNIGHT + 2 * H + 59 * M);
        assert_eq!(s.next_run(TaskId::MemoryDigest), Some(MIDNIGHT + 3 * H));
        assert_eq!(TaskId::parse("ab-report"), None, "retired tasks cannot be enabled or dispatched");
        assert_eq!(TaskId::parse("upstream-check"), None, "retired upstream-check cannot be enabled or dispatched");
        assert!(s.tick(MIDNIGHT + 2 * H + 59 * M + 30_000).is_empty());
        let due = s.tick(MIDNIGHT + 3 * H + 500);
        assert!(due.contains(&Due { task: TaskId::MemoryDigest, slot: MIDNIGHT + 3 * H }));
        assert!(due.contains(&Due { task: TaskId::Watchdog, slot: MIDNIGHT + 3 * H }));
        assert!(!s.tick(MIDNIGHT + 3 * H + 600).iter().any(|d| d.task == TaskId::MemoryDigest), "a slot is given once");
        // The process slept for five hours: each task is due once, with its first missed slot.
        let late = s.tick(MIDNIGHT + 8 * H);
        assert_eq!(late.iter().filter(|d| d.task == TaskId::Watchdog).count(), 1);
        assert!(late.contains(&Due { task: TaskId::Backup, slot: MIDNIGHT + 4 * H }));
        assert_eq!(s.next_run(TaskId::Backup), Some(MIDNIGHT + 28 * H));
        s.set_enabled(TaskId::MemoryDigestCheck, false, MIDNIGHT + 8 * H);
        s.set_enabled(TaskId::MemoryDigestCheck, true, MIDNIGHT + 8 * H);
        assert_eq!(s.next_run(TaskId::MemoryDigestCheck), Some(MIDNIGHT + 8 * H + 21 * M));
        s.set_enabled(TaskId::Backup, false, MIDNIGHT + 8 * H);
        assert!(!s.tick(MIDNIGHT + 30 * H).iter().any(|d| d.task == TaskId::Backup));
    }

    fn temp_dir(name: &str) -> tempfile::TempDir {
        let base = crate::install_root::development_root(std::env::temp_dir());
        tempfile::Builder::new()
            .prefix(&format!("her-tasks-{name}-"))
            .tempdir_in(base)
            .unwrap()
    }

    fn wait_terminal(store: &TaskStore, run_id: &str) -> crate::task_runs::RunView {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let view = store.get(run_id).unwrap().unwrap();
            if view.state.is_terminal() {
                return view;
            }
            assert!(Instant::now() < deadline, "run did not end: {view:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn internal_tasks_report_outcomes_redact_logs_and_support_cancellation() {
        let _dir = temp_dir("internal-exec");
        let dir = _dir.path();
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let store = Arc::new(
            TaskStore::open(dir.join("store"), StoreLimits::default(), credential_redactor(vec![])).unwrap(),
        );
        let started_flag = Arc::new(AtomicBool::new(false));
        let started_inner = started_flag.clone();
        let executor = CommandExecutor::new(
            Box::new(move |def, run, cancel| {
                match def.id {
                    TaskId::Backup => {
                        run.log(LogStream::Out, "starting");
                        run.log(LogStream::Err, "token=hunter2hunter2");
                        Finish::Succeeded
                    }
                    TaskId::MemoryDigest => Finish::Failed {
                        exit_code: Some(7),
                        reason: "exit code 7".into(),
                    },
                    TaskId::MemoryDigestCheck => {
                        started_inner.store(true, Ordering::SeqCst);
                        while !cancel.load(Ordering::SeqCst) {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Finish::Cancelled {
                            reason: "cancelled".into(),
                        }
                    }
                    _ => {
                        run.log(LogStream::Out, "internal tick");
                        Finish::Succeeded
                    }
                }
            }),
            clock.clone(),
        );
        let dispatcher = Dispatcher::new(store.clone(), Arc::new(executor), clock);

        let Trigger::Started(run) = dispatcher.manual(TaskId::Backup, "req-exec-0001", "console") else {
            panic!()
        };
        assert_eq!(run.state, RunState::Queued);
        let done = wait_terminal(&store, &run.run_id);
        assert_eq!(done.state, RunState::Succeeded);
        let log = store.read_log(&run.run_id, None, None).unwrap().unwrap();
        let lines: Vec<(LogStream, &str)> = log.lines.iter().map(|l| (l.s, l.t.as_str())).collect();
        assert!(lines.contains(&(LogStream::Out, "starting")), "{lines:?}");
        assert!(lines.iter().any(|(s, t)| *s == LogStream::Err && !t.contains("hunter2")), "{lines:?}");

        let Trigger::Started(run) = dispatcher.manual(TaskId::MemoryDigest, "req-exec-0002", "console") else {
            panic!()
        };
        let done = wait_terminal(&store, &run.run_id);
        assert_eq!(
            (done.state, done.exit_code, done.reason.as_deref()),
            (RunState::Failed, Some(7), Some("exit code 7"))
        );

        let Trigger::Started(run) = dispatcher.manual(TaskId::MemoryDigestCheck, "req-exec-0003", "console") else {
            panic!()
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while !started_flag.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "internal job did not start");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(matches!(
            dispatcher.manual(TaskId::MemoryDigestCheck, "req-exec-0004", "console"),
            Trigger::AlreadyRunning(Some(r)) if r.run_id == run.run_id
        ));
        assert!(dispatcher.cancel(&run.run_id));
        let done = wait_terminal(&store, &run.run_id);
        assert_eq!(done.state, RunState::Cancelled);
        assert!(!dispatcher.cancel(&run.run_id), "a finished run is no longer cancellable");

        let Trigger::Started(run) = dispatcher.manual(TaskId::Watchdog, "req-exec-0005", "console") else {
            panic!()
        };
        assert_eq!(wait_terminal(&store, &run.run_id).state, RunState::Succeeded);
    }

    #[test]
    fn a_terminal_run_cannot_still_accept_cancellation() {
        struct Fast;
        impl Executor for Fast {
            fn execute(&self, _: &TaskDef, run: &mut RunHandle, _: &AtomicBool) -> Finish {
                run.mark_running(None, 0).unwrap();
                Finish::Succeeded
            }
        }
        let _dir = temp_dir("cancel-terminal-race");
        let dir = _dir.path();
        let store = Arc::new(TaskStore::open(dir.join("store"), StoreLimits::default(), credential_redactor(vec![])).unwrap());
        let dispatcher = Dispatcher::new(store.clone(), Arc::new(Fast), Arc::new(SystemClock));
        for i in 0..500 {
            let request = format!("race-request-{i:04}");
            let deadline = Instant::now() + Duration::from_secs(5);
            let run = loop {
                match dispatcher.manual(TaskId::Watchdog, &request, "test") {
                    Trigger::Started(run) => break run,
                    Trigger::AlreadyRunning(_) if Instant::now() < deadline => std::thread::yield_now(),
                    other => panic!("task did not start: {other:?}"),
                }
            };
            loop {
                if store.get(&run.run_id).unwrap().unwrap().state.is_terminal() { break; }
                assert!(Instant::now() < deadline, "task did not finish");
                std::thread::yield_now();
            }
            assert!(!dispatcher.cancel(&run.run_id), "a terminal run accepted cancellation");
        }
    }

    struct Gate(Mutex<bool>, std::sync::Condvar);

    struct BlockingExecutor(Arc<Gate>);

    impl Executor for BlockingExecutor {
        fn execute(&self, _: &TaskDef, run: &mut RunHandle, _: &AtomicBool) -> Finish {
            run.mark_running(None, 0).unwrap();
            let mut open = self.0 .0.lock().unwrap();
            while !*open {
                open = self.0 .1.wait(open).unwrap();
            }
            Finish::Succeeded
        }
    }

    #[test]
    fn scheduled_slots_are_deduplicated_and_held_by_the_desired_state() {
        let _dir = temp_dir("dispatch");
        let dir = _dir.path();
        let clock = Arc::new(ManualClock::new(MIDNIGHT + 3 * H));
        let store = Arc::new(TaskStore::open(dir, StoreLimits::default(), credential_redactor(vec![])).unwrap());
        let gate = Arc::new(Gate(Mutex::new(true), std::sync::Condvar::new()));
        let dispatcher = Dispatcher::new(store.clone(), Arc::new(BlockingExecutor(gate)), clock.clone());
        let slot = Due { task: TaskId::Backup, slot: MIDNIGHT + 4 * H };
        let Trigger::Started(run) = dispatcher.on_due(slot, &running()) else { panic!() };
        wait_terminal(&store, &run.run_id);
        // the same slot again (a second tick, a restart within the slot) is the same run
        assert!(matches!(dispatcher.on_due(slot, &running()), Trigger::Duplicate(r) if r.run_id == run.run_id));
        let stopped = Effective::Act { state: DesiredState::Stopped, wants: Wants { live: false, console: false, jobs: false } };
        let next = Due { task: TaskId::Backup, slot: MIDNIGHT + 28 * H };
        assert!(matches!(dispatcher.on_due(next, &stopped), Trigger::Held(_)));
        assert!(matches!(dispatcher.on_due(next, &Effective::Unknown("corrupt".into())), Trigger::Held(_)));
        // the watchdog runs while held: it is what keeps a stopped bot stopped
        let wd = Due { task: TaskId::Watchdog, slot: MIDNIGHT + 28 * H };
        assert!(matches!(dispatcher.on_due(wd, &stopped), Trigger::Started(_)));
        assert_eq!(store.list(&RunQuery::default()).unwrap().runs.iter().filter(|r| r.task_id == "backup").count(), 1);
    }

    #[test]
    fn the_scheduler_loop_triggers_due_slots_with_an_injected_clock() {
        let _dir = temp_dir("loop");
        let dir = _dir.path();
        let clock = Arc::new(ManualClock::new(MIDNIGHT + 3 * H + 59 * M));
        let store = Arc::new(TaskStore::open(dir, StoreLimits::default(), credential_redactor(vec![])).unwrap());
        let gate = Arc::new(Gate(Mutex::new(true), std::sync::Condvar::new()));
        let dispatcher = Dispatcher::new(store.clone(), Arc::new(BlockingExecutor(gate)), clock.clone());
        let scheduler = Arc::new(Mutex::new(Scheduler::new(|d| d.id == TaskId::Backup, crate::local_time::beijing_tariff_zone(), clock.now_ms())));
        let stop = AtomicBool::new(false);
        let ticks = std::cell::Cell::new(0);
        run_scheduler(
            scheduler.clone(),
            dispatcher,
            |_| running(),
            |_| {
                ticks.set(ticks.get() + 1);
                clock.advance(30_000);
                if ticks.get() == 6 {
                    stop.store(true, Ordering::SeqCst);
                }
            },
            Duration::from_secs(30),
            &stop,
        );
        std::thread::sleep(Duration::from_millis(200));
        let runs = store.list(&RunQuery::default()).unwrap().runs;
        assert_eq!(runs.len(), 1, "{runs:?}");
        assert_eq!((runs[0].task_id.as_str(), runs[0].source), ("backup", RunSource::Scheduled));
        assert_eq!(scheduler.lock().unwrap().next_run(TaskId::Backup), Some(MIDNIGHT + 28 * H));
    }

    #[test]
    fn t45_f40_upstream_check_is_retired_from_registry_and_legacy() {
        assert_eq!(TaskId::parse("upstream-check"), None);
        assert!(!REGISTRY.iter().any(|d| d.id.as_str() == "upstream-check"));
        let legacy = LEGACY_TASKS
            .iter()
            .find(|t| t.name == "QQBot-UpstreamCheck")
            .expect("QQBot-UpstreamCheck legacy entry");
        assert_eq!(legacy.disposition, Disposition::Retired);
        assert_eq!(legacy.replacement, None);
    }
}
