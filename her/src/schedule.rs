//! Ticket 33: the one store and interface for timed items: system jobs (config and pause), owner and HER
//! reminders, and HER's sleep, reply-check and reach-out timers. The store lives in `data/schedule.json`
//! (guarded by `locks/schedule.lock`); the live hub publishes its in-memory timers to `data/schedule-timers.json`.
//! System jobs keep the `tasks.rs` scheduler; this module only adds the owner pause, read through `supervisor::enabled_in`.
#![allow(dead_code)]

use crate::runtime::{RuntimeArea, RuntimeContext};
use crate::settings::{
    REMINDER_CONVERSATION_CAP, REMINDER_HORIZON, REMINDER_REPEAT_FLOOR, REMINDER_TOTAL_CAP,
};
use crate::social_state::ModeStamp;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::time::{Duration, Instant};

pub(crate) const STORE_FILE: &str = "schedule.json";
const TIMERS_FILE: &str = "schedule-timers.json";
// Lock ordering: always load config / enter `config_gate` before taking `locks/schedule.lock`;
// never call `load_config_requiring_settings` or touch `settings.db` inside `self.update`.
const LOCK_FILE: &str = "locks/schedule.lock";
pub const REMINDER_REASON: &str = "reminder:";
const MINUTE_MS: i64 = 60_000;
const LATE_GRACE_MS: i64 = MINUTE_MS;
const DAY_MS: i64 = 24 * 60 * MINUTE_MS;
pub(crate) const MAX_AHEAD_DAYS: i64 = 366;
const MAX_AHEAD_MS: i64 = MAX_AHEAD_DAYS * DAY_MS;
const HISTORY_CAP: usize = 500;
const FINISHED_ITEM_CAP: usize = 200;
const TIMER_CANCEL_TTL_MS: i64 = 120_000;
const TIMERS_REFRESH_MS: i64 = 60_000;
const MAX_TEXT_CHARS: usize = 500;
/// Finished items this recent are never compacted away: a queued reminder's text stays until its wake has run.
const RECENT_FINISH_MS: i64 = 24 * 3_600_000;
/// HER's timer snapshot older than this is shown as stale and cannot be cancelled against (the hub is not running).
const STALE_TIMERS_MS: i64 = 2 * TIMERS_REFRESH_MS;
/// The shortest repeat the store accepts, for the owner and for HER.
pub(crate) const MIN_REPEAT_MINUTES: u32 = 15;
/// The model-facing note for a reminder that was cancelled or deleted before its wake ran.
pub const REMINDER_GONE: &str = "【提醒内容】这条提醒已被取消或删除。\n\n";
/// Set once an unreadable store has been logged; cleared by the next good read, so a new failure logs again.
static PAUSE_READ_FAILURE_LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
pub const PAUSABLE_JOBS: &[&str] = &[
    "memory-digest",
    "memory-digest-check",
    "backup",
    "memory-backup",
    "memory-restore-test",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Creator {
    System,
    Owner,
    Her,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Repeat {
    Once,
    Every { minutes: u32 },
    Daily { hour: u32, minute: u32 },
}

impl Repeat {
    pub fn describe(self) -> String {
        match self {
            Repeat::Once => "一次".to_string(),
            Repeat::Every { minutes } if minutes % 60 == 0 => format!("每 {} 小时", minutes / 60),
            Repeat::Every { minutes } => format!("每 {minutes} 分钟"),
            Repeat::Daily { hour, minute } => format!("每天 {hour:02}:{minute:02}"),
        }
    }

    pub fn validate(self) -> Result<(), StoreError> {
        match self {
            Repeat::Once => Ok(()),
            Repeat::Every { minutes } if minutes < MIN_REPEAT_MINUTES => {
                Err(StoreError::Invalid(format!("重复间隔至少 {MIN_REPEAT_MINUTES} 分钟")))
            }
            Repeat::Every { .. } => Ok(()),
            Repeat::Daily { hour, minute } => {
                if hour > 23 || minute > 59 {
                    Err(StoreError::Invalid("重复时间无效".into()))
                } else {
                    Ok(())
                }
            }
        }
    }

    /// The next slot after `now` for a repeat whose last slot was `at`; `None` for one-off items.
    pub fn next_after(self, at: i64, now: i64, zone: &jiff::tz::TimeZone) -> Option<i64> {
        match self {
            Repeat::Once => None,
            Repeat::Every { minutes } => {
                let period = i64::from(minutes) * MINUTE_MS;
                if period <= 0 {
                    None
                } else if at > now {
                    Some(at)
                } else {
                    Some(at + ((now - at) / period + 1) * period)
                }
            }
            Repeat::Daily { hour, minute } => crate::tasks::next_due(
                crate::tasks::Schedule::Daily { hour, minute },
                now,
                zone,
            ),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ItemStatus {
    Active,
    Paused,
    Done,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunResult {
    pub at: i64,
    pub summary: String,
    pub late: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Item {
    pub id: String,
    pub creator: Creator,
    pub conversation: String,
    pub text: String,
    pub next_at: i64,
    pub repeat: Repeat,
    pub status: ItemStatus,
    pub created_at: i64,
    #[serde(default)]
    pub run_now: bool,
    #[serde(default)]
    pub last_result: Option<RunResult>,
    /// When the item became Done or Cancelled; compaction keeps the most recently finished items.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_user_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_name: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub paused_by_mode: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone)]
pub struct NewItem {
    pub creator: Creator,
    pub conversation: String,
    pub text: String,
    pub at: i64,
    pub repeat: Repeat,
    pub target_user_id: Option<String>,
    pub target_name: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ItemChange {
    pub text: Option<String>,
    pub at: Option<i64>,
    pub repeat: Option<Repeat>,
    pub target_user_id: Option<Option<String>>,
    pub target_name: Option<Option<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TimerKind {
    Sleep,
    ReplyCheck,
    ReachOut,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimerView {
    pub conversation: String,
    pub kind: TimerKind,
    pub at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimerCancel {
    pub conversation: String,
    pub kind: TimerKind,
    /// When the owner asked (the request expires `TIMER_CANCEL_TTL_MS` later).
    pub at: i64,
    /// The timer's time as the owner saw it; the hub cancels only a timer still armed for exactly this time.
    #[serde(default)]
    pub timer_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryRecord {
    pub at: i64,
    pub id: String,
    pub conversation: String,
    pub summary: String,
    pub late: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ApprovalKind {
    Create,
    Change,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingApproval {
    pub id: String,
    pub kind: ApprovalKind,
    pub conversation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeat: Option<Repeat>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_user_id: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub clear_target_user_id: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_name: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub clear_target_name: bool,
    pub created_at: i64,
}

/// Bind a queued notice to the exact request without keeping another copy of its raw text.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ApprovalNotice {
    pub(crate) id: String,
    digest: [u8; 32],
}

impl PendingApproval {
    pub(crate) fn notice(&self, selection: &ModeStamp) -> Result<ApprovalNotice, StoreError> {
        use sha2::{Digest, Sha256};

        let bytes = serde_json::to_vec(&(&selection.reminder_retirement, self))
            .map_err(|_| StoreError::Unavailable("reminder approval unavailable".into()))?;
        Ok(ApprovalNotice {
            id: self.id.clone(),
            digest: Sha256::digest(bytes).into(),
        })
    }
}

#[derive(Debug, Clone)]
pub enum PendingApprovalRequest {
    Create(NewItem),
    Change {
        conversation: String,
        item_id: String,
        change: ItemChange,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Document {
    version: u32,
    #[serde(default)]
    items: Vec<Item>,
    #[serde(default)]
    system_paused: Vec<String>,
    #[serde(default)]
    timer_cancels: Vec<TimerCancel>,
    #[serde(default)]
    history: Vec<HistoryRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending_approvals: Vec<PendingApproval>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "read_retirement")]
    reminder_retirement: Option<String>,
}

// Only an absent field denotes a legacy queue. Damaged evidence must never
// become permission to display an approval or discard it during repair.
fn read_retirement<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<String>, D::Error> {
    let value = String::deserialize(input)?;
    if value.trim().is_empty() {
        return Err(serde::de::Error::custom("invalid reminder retirement"));
    }
    Ok(Some(value))
}

impl Document {
    fn empty() -> Self {
        Self {
            version: 1,
            items: Vec::new(),
            system_paused: Vec::new(),
            timer_cancels: Vec::new(),
            history: Vec::new(),
            pending_approvals: Vec::new(),
            reminder_retirement: None,
        }
    }

    // A single queue belongs to the last retirement seen by its writer. Older
    // installations have neither marker, even when mode.json has a revision.
    fn current_queue(&self, selection: &ModeStamp) -> Result<bool, StoreError> {
        if self.reminder_retirement.is_some() && selection.reminder_retirement.is_none() {
            return Err(StoreError::Unavailable("reminder retirement is unavailable".into()));
        }
        Ok(self.reminder_retirement == selection.reminder_retirement)
    }

    fn apply_retirement(&mut self, selection: &ModeStamp) -> Result<bool, StoreError> {
        if self.current_queue(selection)? {
            return Ok(false);
        }
        self.pending_approvals.clear();
        if !selection.mode.supports_reminders() {
            self.set_mode_pause(true);
        }
        self.reminder_retirement.clone_from(&selection.reminder_retirement);
        Ok(true)
    }

    fn set_mode_pause(&mut self, pause: bool) -> usize {
        let mut count = 0;
        for item in &mut self.items {
            if pause && item.status == ItemStatus::Active {
                item.status = ItemStatus::Paused;
            } else if !pause && item.status == ItemStatus::Paused && item.paused_by_mode {
                item.status = ItemStatus::Active;
            } else {
                continue;
            }
            item.paused_by_mode = pause;
            count += 1;
        }
        count
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TimersDocument {
    published_at: i64,
    timers: Vec<TimerView>,
}

/// One system job as the Schedule page sees it (built by the console from the supervisor's task API).
#[derive(Debug, Clone)]
pub struct SystemJob {
    pub id: &'static str,
    pub effect: &'static str,
    pub repeat: String,
    pub next_at: Option<i64>,
    pub enabled_by_config: bool,
    pub running: bool,
    pub last_result: Option<RunResult>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    id: String,
    kind: &'static str,
    creator: Creator,
    conversation: Option<String>,
    next_run_at: Option<i64>,
    repeat: String,
    action: String,
    status: &'static str,
    created_at: Option<i64>,
    last_result: Option<RunResult>,
    actions: Vec<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    observed_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    target_user_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    target_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    NotFound,
    Invalid(String),
    Conflict(String),
    Unavailable(String),
}

impl StoreError {
    pub fn status(&self) -> u16 {
        match self {
            StoreError::NotFound => 404,
            StoreError::Invalid(_) => 400,
            StoreError::Conflict(_) => 409,
            StoreError::Unavailable(_) => 503,
        }
    }

    pub fn message(&self) -> String {
        match self {
            StoreError::NotFound => "未找到该日程项".to_string(),
            StoreError::Invalid(message) | StoreError::Conflict(message) | StoreError::Unavailable(message) => message.clone(),
        }
    }
}

impl From<String> for StoreError {
    fn from(message: String) -> Self {
        StoreError::Unavailable(message)
    }
}

fn finished_conflict() -> StoreError {
    StoreError::Conflict("已结束".into())
}

fn is_finished(status: ItemStatus) -> bool {
    matches!(status, ItemStatus::Done | ItemStatus::Cancelled)
}

fn her_reminder_in(item: &Item, conversation: &str) -> bool {
    item.creator == Creator::Her && item.conversation == conversation
}

fn find_mut<'a>(
    doc: &'a mut Document,
    id: &str,
    her_origin: Option<&str>,
) -> Result<&'a mut Item, StoreError> {
    doc.items
        .iter_mut()
        .find(|item| {
            item.id == id
                && her_origin.is_none_or(|conversation| her_reminder_in(item, conversation))
        })
        .ok_or(StoreError::NotFound)
}

fn valid_conversation(key: &str) -> bool {
    match key.strip_prefix("group:").or_else(|| key.strip_prefix("private:")) {
        Some(digits) => {
            !digits.is_empty()
                && digits.len() <= 20
                && digits.bytes().all(|b| b.is_ascii_digit())
                && !digits.starts_with('0')
        }
        None => false,
    }
}

fn clean_text(text: &str) -> Result<String, StoreError> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(StoreError::Invalid("提醒内容不能为空".into()));
    }
    if trimmed.chars().count() > MAX_TEXT_CHARS {
        return Err(StoreError::Invalid(format!("提醒内容不能超过 {MAX_TEXT_CHARS} 个字符")));
    }
    Ok(trimmed.to_string())
}

const MAX_TARGET_NAME_CHARS: usize = 64;

fn clean_target_user_id(conversation: &str, raw: Option<&str>) -> Result<Option<String>, StoreError> {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if !conversation.starts_with("group:") {
        return Err(StoreError::Invalid("私聊提醒不需要指定群成员 targetUserId".into()));
    }
    if trimmed.len() > 20 || !trimmed.bytes().all(|b| b.is_ascii_digit()) || trimmed.starts_with('0') {
        return Err(StoreError::Invalid("targetUserId 须为正整数账号".into()));
    }
    Ok(Some(trimmed.to_string()))
}

fn clean_target_name(raw: Option<&str>) -> Result<Option<String>, StoreError> {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if trimmed.chars().count() > MAX_TARGET_NAME_CHARS {
        return Err(StoreError::Invalid(format!("提醒对象名称不能超过 {MAX_TARGET_NAME_CHARS} 个字符")));
    }
    Ok(Some(trimmed.to_string()))
}

fn check_at(at: i64, now: i64) -> Result<(), StoreError> {
    if at >= now - LATE_GRACE_MS && at <= now + MAX_AHEAD_MS {
        Ok(())
    } else {
        Err(StoreError::Invalid("提醒时间必须在现在起一年之内".into()))
    }
}

/// The console and harness accept the same UTC instant or local wall-clock minute.
pub(crate) fn optional_time(
    fields: &Map<String, Value>,
    cfg: &Value,
) -> Result<Option<i64>, StoreError> {
    let invalid = || StoreError::Invalid("提醒时间无效".into());
    let at = fields.get("at").filter(|value| !value.is_null());
    let local = fields.get("localAt").filter(|value| !value.is_null());
    match (at, local) {
        (None, None) => Ok(None),
        (Some(at), None) => at.as_i64().map(Some).ok_or_else(invalid),
        (None, Some(local)) => local
            .as_str()
            .and_then(|text| {
                crate::local_time::parse_wall_minute(text, &crate::local_time::configured_zone(cfg))
            })
            .map(Some)
            .ok_or_else(invalid),
        (Some(_), Some(_)) => Err(invalid()),
    }
}

fn check_her_capacity(
    config: &Value,
    items: &[Item],
    pending_approvals: &[PendingApproval],
    conversation: &str,
) -> Result<(), StoreError> {
    let (mut in_conversation, mut total) = (0, 0);
    for item in items
        .iter()
        .filter(|item| item.creator == Creator::Her && !is_finished(item.status))
    {
        total += 1;
        if item.conversation == conversation {
            in_conversation += 1;
        }
    }
    for pending in pending_approvals
        .iter()
        .filter(|pending| pending.kind == ApprovalKind::Create)
    {
        total += 1;
        if pending.conversation == conversation {
            in_conversation += 1;
        }
    }
    let conversation_cap = REMINDER_CONVERSATION_CAP.integer(config);
    if in_conversation >= conversation_cap {
        return Err(StoreError::Conflict(format!(
            "本会话的提醒已达上限（{conversation_cap} 条）"
        )));
    }
    let total_cap = REMINDER_TOTAL_CAP.integer(config);
    if total >= total_cap {
        return Err(StoreError::Conflict(format!(
            "提醒总数已达上限（{total_cap} 条）"
        )));
    }
    Ok(())
}

fn check_her_timing(
    config: &Value,
    at: Option<i64>,
    repeat: Option<Repeat>,
    now: i64,
) -> Result<(), StoreError> {
    let horizon_days = REMINDER_HORIZON.integer(config);
    if at.is_some_and(|at| at > now + horizon_days * DAY_MS) {
        return Err(StoreError::Invalid(format!(
            "提醒时间不能超过未来 {horizon_days} 天"
        )));
    }
    let floor = REMINDER_REPEAT_FLOOR.integer(config);
    if let Some(Repeat::Every { minutes }) = repeat {
        let minutes = i64::from(minutes);
        if minutes < floor {
            return Err(StoreError::Invalid(format!("重复间隔至少 {floor} 分钟")));
        }
        if minutes * MINUTE_MS > horizon_days * DAY_MS {
            return Err(StoreError::Invalid(format!(
                "重复间隔不能超过 {horizon_days} 天"
            )));
        }
    }
    Ok(())
}

/// Keeps the newest history records and the most recently finished items. Items finished in the last day, and any
/// item finished by the current update, are never dropped, so a queued reminder keeps its text; the cap may be
/// exceeded while they are kept.
fn compact(doc: &mut Document, finished_before: &[String], now: i64) {
    let excess = doc.history.len().saturating_sub(HISTORY_CAP);
    if excess > 0 {
        doc.history.drain(..excess);
    }
    let finished = doc.items.iter().filter(|item| is_finished(item.status)).count();
    if finished <= FINISHED_ITEM_CAP {
        return;
    }
    let mut droppable: Vec<(i64, String)> = doc
        .items
        .iter()
        .filter(|item| is_finished(item.status) && finished_before.contains(&item.id) && finish_key(item) < now - RECENT_FINISH_MS)
        .map(|item| (finish_key(item), item.id.clone()))
        .collect();
    droppable.sort();
    let drop: Vec<String> = droppable.into_iter().take(finished - FINISHED_ITEM_CAP).map(|(_, id)| id).collect();
    doc.items.retain(|item| !drop.contains(&item.id));
}

fn finish_key(item: &Item) -> i64 {
    item.finished_at.or(item.last_result.as_ref().map(|result| result.at)).unwrap_or(item.created_at)
}

fn timer_name(kind: TimerKind) -> &'static str {
    match kind {
        TimerKind::Sleep => "sleep",
        TimerKind::ReplyCheck => "replyCheck",
        TimerKind::ReachOut => "reachOut",
    }
}

pub struct ScheduleStore {
    context: RuntimeContext,
}

/// Resolve owner overrides and reminder limits against the same mode selection
/// already checked by the caller under the social gate.
pub(crate) fn reminder_config(context: &RuntimeContext, selection: &ModeStamp) -> Result<Value, StoreError> {
    let scoped = context.without_read_retries();
    let deadline = Instant::now() + crate::conversation_state::SOCIAL_STATE_GATE_WAIT;
    let raw = scoped.load_config_document_now(deadline, None)
        .map_err(|_| StoreError::Unavailable("reminder configuration unavailable".into()))?;
    scoped.normalized_in_mode(&raw, Some(selection.mode))
        .map_err(|error| StoreError::Unavailable(error.into()))
}

impl ScheduleStore {
    pub fn new(context: &RuntimeContext) -> Self {
        Self { context: context.clone() }
    }

    fn selection(&self) -> Result<ModeStamp, StoreError> {
        crate::social_state::mode_stamp_now(&self.context)
            .map_err(|_| StoreError::Unavailable("reminder mode unavailable".into()))
    }

    fn read(&self) -> Result<Document, StoreError> {
        Self::read_document(&self.context)
    }

    fn read_once(&self) -> Result<Document, StoreError> {
        Self::read_document(&self.context.without_read_retries())
    }

    fn read_document(context: &RuntimeContext) -> Result<Document, StoreError> {
        match context.read_optional_text(RuntimeArea::Data, STORE_FILE) {
            Err(error) => Err(StoreError::Unavailable(error.to_string())),
            Ok(None) => Ok(Document::empty()),
            Ok(Some(text)) => {
                let mut doc: Document = serde_json::from_str(&text)
                    .map_err(|error| StoreError::Unavailable(format!("schedule store invalid: {error}")))?;
                if doc.version != 1 {
                    return Err(StoreError::Unavailable("schedule store version unsupported".into()));
                }
                // A hand-edited or legacy pause of a job that cannot pause (watchdog, manual tasks) is ignored.
                doc.system_paused.retain(|job| PAUSABLE_JOBS.contains(&job.as_str()));
                Ok(doc)
            }
        }
    }

    fn update<T>(&self, change: impl FnOnce(&mut Document) -> Result<T, StoreError>) -> Result<T, StoreError> {
        self.update_locked(self.lock()?, None, change)
    }

    fn try_lock(&self) -> Result<std::fs::File, StoreError> {
        self.context.open_locked_file(RuntimeArea::Data, LOCK_FILE)
            .map_err(StoreError::Unavailable)
    }

    // Reminder writers already hold social authority. Consume an outstanding
    // retirement before the new intent, in the very same schedule replacement.
    fn update_reminder<T>(
        &self,
        selection: &ModeStamp,
        change: impl FnOnce(&mut Document) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        self.update_locked(self.try_lock()?, Some(selection), change)
    }

    fn update_locked<T>(
        &self,
        _gate: std::fs::File,
        selection: Option<&ModeStamp>,
        change: impl FnOnce(&mut Document) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let mut doc = if selection.is_some() { self.read_once()? } else { self.read()? };
        let before = serde_json::to_string(&doc).map_err(|error| StoreError::Unavailable(error.to_string()))?;
        if let Some(selection) = selection {
            doc.apply_retirement(selection)?;
        }
        let finished_before: Vec<String> =
            doc.items.iter().filter(|item| is_finished(item.status)).map(|item| item.id.clone()).collect();
        let value = change(&mut doc)?;
        compact(&mut doc, &finished_before, crate::parity_clock::now_ms() as i64);
        let after = serde_json::to_string(&doc).map_err(|error| StoreError::Unavailable(error.to_string()))?;
        if after != before {
            let bytes = serde_json::to_vec_pretty(&doc).map_err(|error| StoreError::Unavailable(error.to_string()))?;
            if selection.is_some() {
                self.context.write_schedule_once(&bytes)?;
            } else {
                self.context.write_atomic(RuntimeArea::Data, STORE_FILE, &bytes)?;
            }
        }
        Ok(value)
    }

    /// The caller holds the interaction lock through selection and settlement.
    /// Only the outstanding retirement can pause items. A later owner resume wins.
    pub(crate) fn settle_mode(&self, selection: &ModeStamp) -> Result<(), StoreError> {
        if !Self::exists(&self.context)? {
            return Ok(());
        }
        let scoped = self.context.without_read_retries();
        let resume = selection.mode.supports_reminders()
            && !crate::conversation_state::ConversationState::for_runtime(&scoped)
                .read_optional_document()
                .and_then(|doc| doc.verified_pause())
                .map_err(|(_, error)| StoreError::Unavailable(error))?;
        let _gate = self.try_lock()?;
        let mut doc = self.read_once()?;
        if doc.items.is_empty() && doc.pending_approvals.is_empty() {
            return Ok(());
        }
        let retired = doc.apply_retirement(selection)?;
        let resumed = resume && doc.set_mode_pause(false) > 0;
        if retired || resumed {
            let bytes = serde_json::to_vec_pretty(&doc).map_err(|e| StoreError::Unavailable(e.to_string()))?;
            scoped.write_schedule_once(&bytes)?;
        }
        Ok(())
    }

    pub(crate) fn exists(context: &RuntimeContext) -> Result<bool, StoreError> {
        context.resolve_path(RuntimeArea::Data, STORE_FILE, crate::runtime::PathIntent::ReadOptionalFile)
            .map_err(|error| StoreError::Unavailable(error.into()))?
            .try_exists()
            .map_err(|_| StoreError::Unavailable("schedule unavailable".into()))
    }

    /// The store lock (`locks/schedule.lock`), retried for up to 2 s.
    fn lock(&self) -> Result<std::fs::File, StoreError> {
        let started = Instant::now();
        loop {
            match self.context.open_locked_file(RuntimeArea::Data, LOCK_FILE) {
                Ok(file) => return Ok(file),
                Err(error) if error == "runtime file is already locked" && started.elapsed() < Duration::from_secs(2) => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => return Err(StoreError::Unavailable(error)),
            }
        }
    }

    #[cfg(test)]
    pub fn create(&self, new: NewItem, now: i64) -> Result<Item, StoreError> {
        let selection = self.selection()?;
        let cfg = reminder_config(&self.context, &selection)?;
        self.create_in(&selection, &cfg, new, now)
    }

    pub(crate) fn create_in(
        &self,
        selection: &ModeStamp,
        cfg: &Value,
        new: NewItem,
        now: i64,
    ) -> Result<Item, StoreError> {
        if new.creator == Creator::System {
            return Err(StoreError::Invalid("系统任务不能创建提醒".into()));
        }
        if !valid_conversation(&new.conversation) {
            return Err(StoreError::Invalid("会话标识无效".into()));
        }
        let text = clean_text(&new.text)?;
        let target_user_id = clean_target_user_id(&new.conversation, new.target_user_id.as_deref())?;
        let target_name = clean_target_name(new.target_name.as_deref())?;
        check_at(new.at, now)?;
        new.repeat.validate()?;
        let item = Item {
            id: crate::turn_ledger::mint_id("rem-"),
            creator: new.creator,
            conversation: new.conversation,
            text,
            next_at: new.at,
            repeat: new.repeat,
            status: ItemStatus::Active,
            created_at: now,
            run_now: false,
            last_result: None,
            finished_at: None,
            target_user_id,
            target_name,
            paused_by_mode: false,
        };
        let stored = item.clone();
        self.update_reminder(selection, |doc| {
            if item.creator == Creator::Her {
                check_her_capacity(cfg, &doc.items, &doc.pending_approvals, &item.conversation)?;
                check_her_timing(cfg, Some(item.next_at), Some(item.repeat), now)?;
            }
            doc.items.push(item);
            Ok(stored)
        })
    }

    pub fn items(&self) -> Result<Vec<Item>, StoreError> {
        Ok(self.read()?.items)
    }

    pub fn item(&self, id: &str) -> Result<Option<Item>, StoreError> {
        Ok(self.read()?.items.into_iter().find(|item| item.id == id))
    }

    pub(crate) fn list_her(&self, conversation: &str) -> Result<Vec<Item>, StoreError> {
        let _gate = self.try_lock()?;
        Ok(self
            .read_once()?
            .items
            .into_iter()
            .filter(|item| her_reminder_in(item, conversation) && !is_finished(item.status))
            .collect())
    }

    #[cfg(test)]
    pub fn update_item(&self, id: &str, change: ItemChange, now: i64) -> Result<Item, StoreError> {
        self.update_item_for(&self.selection()?, id, change, now, None)
    }

    #[cfg(test)]
    pub(crate) fn change_her(
        &self,
        conversation: &str,
        id: &str,
        change: ItemChange,
        now: i64,
    ) -> Result<Item, StoreError> {
        let selection = self.selection()?;
        let cfg = reminder_config(&self.context, &selection)?;
        self.update_item_for(&selection, id, change, now, Some((conversation, &cfg)))
    }

    pub(crate) fn update_item_for(
        &self,
        selection: &ModeStamp,
        id: &str,
        change: ItemChange,
        now: i64,
        her_origin: Option<(&str, &Value)>,
    ) -> Result<Item, StoreError> {
        self.update_reminder(selection, |doc| {
            let item = find_mut(doc, id, her_origin.map(|(conversation, _)| conversation))?;
            if is_finished(item.status) {
                return Err(finished_conflict());
            }
            let text = change.text.as_deref().map(clean_text).transpose()?;
            let target_user_id = match &change.target_user_id {
                None => None,
                Some(raw) => Some(clean_target_user_id(&item.conversation, raw.as_deref())?),
            };
            let target_name = match &change.target_name {
                None => None,
                Some(raw) => Some(clean_target_name(raw.as_deref())?),
            };
            if let Some(at) = change.at {
                check_at(at, now)?;
            }
            if let Some(repeat) = change.repeat {
                repeat.validate()?;
            }
            if let Some((_, cfg)) = her_origin {
                check_her_timing(cfg, change.at, change.repeat, now)?;
            }
            if let Some(text) = text {
                item.text = text;
            }
            if let Some(at) = change.at {
                item.next_at = at;
            }
            if let Some(repeat) = change.repeat {
                item.repeat = repeat;
            }
            if let Some(target_user_id) = target_user_id {
                item.target_user_id = target_user_id;
            }
            if let Some(target_name) = target_name {
                item.target_name = target_name;
            }
            Ok(item.clone())
        })
    }

    #[cfg(test)]
    pub fn set_item_paused(&self, id: &str, paused: bool) -> Result<Item, StoreError> {
        self.set_item_paused_in(&self.selection()?, id, paused)
    }

    pub(crate) fn set_item_paused_in(
        &self,
        selection: &ModeStamp,
        id: &str,
        paused: bool,
    ) -> Result<Item, StoreError> {
        self.update_reminder(selection, |doc| {
            let item = find_mut(doc, id, None)?;
            match item.status {
                ItemStatus::Done | ItemStatus::Cancelled => return Err(finished_conflict()),
                ItemStatus::Active if paused => {
                    item.status = ItemStatus::Paused;
                    item.paused_by_mode = false;
                }
                ItemStatus::Paused if !paused => {
                    item.status = ItemStatus::Active;
                    item.paused_by_mode = false;
                }
                ItemStatus::Paused if paused => {
                    item.paused_by_mode = false;
                }
                _ => {}
            }
            Ok(item.clone())
        })
    }

    /// Pause every active reminder on a mode exit or global pause, preserving owner-paused items.
    pub fn pause_active_by_mode(&self) -> Result<usize, StoreError> {
        if self
            .context
            .read_optional_text(RuntimeArea::Data, STORE_FILE)
            .map_err(|e| StoreError::Unavailable(e.to_string()))?
            .is_none()
        {
            return Ok(0);
        }
        self.update(|doc| Ok(doc.set_mode_pause(true)))
    }

    /// Resume reminders that were paused by a mode switch or global pause, leaving owner-paused items paused.
    pub fn resume_mode_paused(&self) -> Result<usize, StoreError> {
        if self
            .context
            .read_optional_text(RuntimeArea::Data, STORE_FILE)
            .map_err(|e| StoreError::Unavailable(e.to_string()))?
            .is_none()
        {
            return Ok(0);
        }
        self.update(|doc| Ok(doc.set_mode_pause(false)))
    }

    // Filter projections without modifying the stored queue. With an empty
    // queue the reminder source is known even if mode selection is unavailable.
    fn visible_document(&self) -> Result<(Document, Option<crate::config::Mode>), StoreError> {
        let mut doc = self.read()?;
        if doc.pending_approvals.is_empty() {
            return Ok((doc, None));
        }
        let selection = self.selection()?;
        if !doc.current_queue(&selection)? {
            doc.pending_approvals.clear();
        }
        Ok((doc, Some(selection.mode)))
    }

    pub(crate) fn visible_approvals(&self) -> Result<(Vec<PendingApproval>, Option<crate::config::Mode>), StoreError> {
        let (doc, mode) = self.visible_document()?;
        Ok((doc.pending_approvals, mode))
    }

    /// Verify the recipient configuration and pending request together. The
    /// shared alert worker must release both gates before logging or sending.
    pub(crate) fn notice_config(
        &self,
        notice: &ApprovalNotice,
    ) -> Result<Option<Value>, StoreError> {
        let _gate = crate::conversation_state::try_acquire(&self.context)
            .map_err(|_| StoreError::Unavailable("reminder authority unavailable".into()))?;
        let current = self.selection()?;
        let cfg = reminder_config(&self.context, &current)?;
        let _schedule = self.try_lock()?;
        let doc = self.read_once()?;
        if !doc.current_queue(&current)? {
            return Ok(None);
        }
        let mut matches = doc
            .pending_approvals
            .iter()
            .filter(|row| row.id == notice.id);
        let Some(request) = matches.next() else {
            return Ok(None);
        };
        Ok((matches.next().is_none() && request.notice(&current)? == *notice).then_some(cfg))
    }

    fn approvals_in(&self, selection: &ModeStamp) -> Result<Vec<PendingApproval>, StoreError> {
        let doc = self.read_once()?;
        if doc.current_queue(selection)? {
            Ok(doc.pending_approvals)
        } else {
            Ok(Vec::new())
        }
    }

    #[cfg(test)]
    pub fn pending_approvals(&self) -> Result<Vec<PendingApproval>, StoreError> {
        Ok(self.read()?.pending_approvals)
    }

    #[cfg(test)]
    pub fn pending_approval(&self, id: &str) -> Result<Option<PendingApproval>, StoreError> {
        Ok(self
            .read()?
            .pending_approvals
            .into_iter()
            .find(|entry| entry.id == id))
    }

    #[cfg(test)]
    pub(crate) fn request_group_approval(
        &self,
        req: PendingApprovalRequest,
        now: i64,
    ) -> Result<PendingApproval, StoreError> {
        let selection = self.selection()?;
        let cfg = reminder_config(&self.context, &selection)?;
        self.request_group_approval_in(&selection, &cfg, req, now)
    }

    pub(crate) fn request_group_approval_in(
        &self,
        selection: &ModeStamp,
        her_cfg: &Value,
        req: PendingApprovalRequest,
        now: i64,
    ) -> Result<PendingApproval, StoreError> {
        match req {
            PendingApprovalRequest::Create(new) => {
                if new.creator != Creator::Her {
                    return Err(StoreError::Invalid("仅支持为 HER 的群聊提醒发起审批".into()));
                }
                if !new.conversation.starts_with("group:") || !valid_conversation(&new.conversation) {
                    return Err(StoreError::Invalid("会话标识无效".into()));
                }
                let text = clean_text(&new.text)?;
                let target_user_id =
                    clean_target_user_id(&new.conversation, new.target_user_id.as_deref())?;
                let target_name = clean_target_name(new.target_name.as_deref())?;
                check_at(new.at, now)?;
                new.repeat.validate()?;
                check_her_timing(her_cfg, Some(new.at), Some(new.repeat), now)?;
                let approval = PendingApproval {
                    id: crate::turn_ledger::mint_id("remapp-"),
                    kind: ApprovalKind::Create,
                    conversation: new.conversation,
                    item_id: None,
                    text: Some(text),
                    at: Some(new.at),
                    repeat: Some(new.repeat),
                    target_user_id,
                    clear_target_user_id: false,
                    target_name,
                    clear_target_name: false,
                    created_at: now,
                };
                self.update_reminder(selection, |doc| {
                    check_her_capacity(
                        her_cfg,
                        &doc.items,
                        &doc.pending_approvals,
                        &approval.conversation,
                    )?;
                    doc.pending_approvals.push(approval.clone());
                    Ok(approval)
                })
            }
            PendingApprovalRequest::Change {
                conversation,
                item_id,
                change,
            } => {
                if !conversation.starts_with("group:") || !valid_conversation(&conversation) {
                    return Err(StoreError::Invalid("会话标识无效".into()));
                }
                let text = change.text.as_deref().map(clean_text).transpose()?;
                let (target_user_id, clear_target_user_id) = match &change.target_user_id {
                    None => (None, false),
                    Some(raw) => match clean_target_user_id(&conversation, raw.as_deref())? {
                        Some(uid) => (Some(uid), false),
                        None => (None, true),
                    },
                };
                let (target_name, clear_target_name) = match &change.target_name {
                    None => (None, false),
                    Some(raw) => match clean_target_name(raw.as_deref())? {
                        Some(name) => (Some(name), false),
                        None => (None, true),
                    },
                };
                if let Some(at) = change.at {
                    check_at(at, now)?;
                }
                if let Some(repeat) = change.repeat {
                    repeat.validate()?;
                }
                if change.at.is_some() || change.repeat.is_some() {
                    check_her_timing(her_cfg, change.at, change.repeat, now)?;
                }
                let approval = PendingApproval {
                    id: crate::turn_ledger::mint_id("remapp-"),
                    kind: ApprovalKind::Change,
                    conversation: conversation.clone(),
                    item_id: Some(item_id.clone()),
                    text,
                    at: change.at,
                    repeat: change.repeat,
                    target_user_id,
                    clear_target_user_id,
                    target_name,
                    clear_target_name,
                    created_at: now,
                };
                self.update_reminder(selection, |doc| {
                    let item = find_mut(doc, &item_id, Some(&conversation))?;
                    if is_finished(item.status) {
                        return Err(finished_conflict());
                    }
                    doc.pending_approvals.push(approval.clone());
                    Ok(approval)
                })
            }
        }
    }

    pub fn approve_group_approval(
        &self,
        id: &str,
        selection: &ModeStamp,
        her_cfg: &Value,
        now: i64,
    ) -> Result<(PendingApproval, Item), StoreError> {
        let paused_by_mode = !selection.mode.supports_reminders()
            || crate::conversation_state::ConversationState::for_runtime(&self.context.without_read_retries())
                .read_optional_document()
                .and_then(|doc| doc.verified_pause())
                .map_err(|(_, message)| StoreError::Unavailable(message))?;
        self.update_reminder(selection, |doc| {
            let pos = doc
                .pending_approvals
                .iter()
                .position(|entry| entry.id == id)
                .ok_or(StoreError::NotFound)?;
            let approval = doc.pending_approvals.remove(pos);
            if approval.at.is_some_and(|at| at > now + MAX_AHEAD_MS) {
                return Err(StoreError::Invalid("提醒时间必须在现在起一年之内".into()));
            }
            if let Some(repeat) = approval.repeat {
                repeat.validate()?;
            }
            check_her_timing(her_cfg, approval.at, approval.repeat, now)?;
            let item = match approval.kind {
                ApprovalKind::Create => {
                    check_her_capacity(
                        her_cfg,
                        &doc.items,
                        &doc.pending_approvals,
                        &approval.conversation,
                    )?;
                    let text = approval
                        .text
                        .as_deref()
                        .ok_or_else(|| StoreError::Invalid("提醒内容不能为空".into()))?;
                    let at = approval
                        .at
                        .ok_or_else(|| StoreError::Invalid("请提供提醒时间".into()))?;
                    let item = Item {
                        id: crate::turn_ledger::mint_id("rem-"),
                        creator: Creator::Her,
                        conversation: approval.conversation.clone(),
                        text: clean_text(text)?,
                        next_at: at,
                        repeat: approval.repeat.unwrap_or(Repeat::Once),
                        status: if paused_by_mode {
                            ItemStatus::Paused
                        } else {
                            ItemStatus::Active
                        },
                        created_at: now,
                        run_now: false,
                        last_result: None,
                        finished_at: None,
                        target_user_id: approval.target_user_id.clone(),
                        target_name: approval.target_name.clone(),
                        paused_by_mode,
                    };
                    doc.items.push(item.clone());
                    item
                }
                ApprovalKind::Change => {
                    let item_id = approval
                        .item_id
                        .as_deref()
                        .ok_or(StoreError::NotFound)?;
                    let item = find_mut(doc, item_id, Some(&approval.conversation))?;
                    if is_finished(item.status) {
                        return Err(finished_conflict());
                    }
                    if let Some(text) = &approval.text {
                        item.text = clean_text(text)?;
                    }
                    if let Some(at) = approval.at {
                        item.next_at = at;
                    }
                    if let Some(repeat) = approval.repeat {
                        item.repeat = repeat;
                    }
                    if approval.clear_target_user_id {
                        item.target_user_id = None;
                    } else if let Some(uid) = &approval.target_user_id {
                        item.target_user_id = Some(uid.clone());
                    }
                    if approval.clear_target_name {
                        item.target_name = None;
                    } else if let Some(name) = &approval.target_name {
                        item.target_name = Some(name.clone());
                    }
                    item.clone()
                }
            };
            Ok((approval, item))
        })
    }

    pub fn deny_group_approval(&self, id: &str, selection: &ModeStamp, now: i64) -> Result<PendingApproval, StoreError> {
        self.update_reminder(selection, |doc| {
            let pos = doc
                .pending_approvals
                .iter()
                .position(|entry| entry.id == id)
                .ok_or(StoreError::NotFound)?;
            let approval = doc.pending_approvals.remove(pos);
            doc.history.push(HistoryRecord {
                at: now,
                id: approval.id.clone(),
                conversation: approval.conversation.clone(),
                summary: "已拒绝群聊提醒审批".into(),
                late: false,
            });
            Ok(approval)
        })
    }

    #[cfg(test)]
    pub fn cancel(&self, id: &str, now: i64) -> Result<Item, StoreError> {
        self.cancel_for(&self.selection()?, id, now, None)
    }

    #[cfg(test)]
    pub(crate) fn cancel_her(
        &self,
        conversation: &str,
        id: &str,
        now: i64,
    ) -> Result<Item, StoreError> {
        self.cancel_for(&self.selection()?, id, now, Some(conversation))
    }

    pub(crate) fn cancel_for(&self, selection: &ModeStamp, id: &str, now: i64, her_origin: Option<&str>) -> Result<Item, StoreError> {
        self.update_reminder(selection, |doc| {
            let item = find_mut(doc, id, her_origin)?;
            if is_finished(item.status) {
                return Err(finished_conflict());
            }
            item.status = ItemStatus::Cancelled;
            item.finished_at = Some(now);
            let record = HistoryRecord {
                at: now,
                id: item.id.clone(),
                conversation: item.conversation.clone(),
                summary: "已取消".into(),
                late: false,
            };
            let stored = item.clone();
            doc.history.push(record);
            Ok(stored)
        })
    }

    #[cfg(test)]
    pub fn run_now(&self, id: &str) -> Result<Item, StoreError> {
        self.run_now_in(&self.selection()?, id)
    }

    pub(crate) fn run_now_in(&self, selection: &ModeStamp, id: &str) -> Result<Item, StoreError> {
        self.update_reminder(selection, |doc| {
            let item = find_mut(doc, id, None)?;
            if is_finished(item.status) {
                return Err(finished_conflict());
            }
            item.run_now = true;
            Ok(item.clone())
        })
    }

    /// Items due at `now`, at most one per conversation, earliest first. Each claimed item is marked
    /// as run before it is returned, so a crash after the claim loses the run rather than repeating it.
    #[cfg(test)]
    pub fn claim_due(&self, now: i64, zone: &jiff::tz::TimeZone, deliverable: impl Fn(&str) -> bool) -> Result<Vec<Item>, StoreError> {
        self.claim_due_with(
            now,
            zone,
            || {
                crate::social_state::mode_stamp(&self.context)
                    .ok()
                    .map(|stamp| ((), stamp))
            },
            |_, key| deliverable(key),
        )
    }

    /// Prepare authority only if something is due. Keep it across the locked
    /// reread and publication, applying any pending mode retirement first
    /// under the same nonblocking schedule lock.
    pub(crate) fn claim_due_with<G>(
        &self,
        now: i64,
        zone: &jiff::tz::TimeZone,
        prepare: impl FnOnce() -> Option<(G, ModeStamp)>,
        deliverable: impl Fn(&G, &str) -> bool,
    ) -> Result<Vec<Item>, StoreError> {
        let is_due = |item: &Item| {
            (item.run_now && matches!(item.status, ItemStatus::Active | ItemStatus::Paused))
                || (item.status == ItemStatus::Active && item.next_at <= now)
        };
        if !self.read()?.items.iter().any(is_due) {
            return Ok(Vec::new());
        }
        let Some((authority, selection)) = prepare() else {
            return Ok(Vec::new());
        };
        self.update_reminder(&selection, |doc| {
            let mut order: Vec<usize> = (0..doc.items.len()).collect();
            order.sort_by_key(|&index| doc.items[index].next_at);
            let mut seen: Vec<String> = Vec::new();
            let mut claimed = Vec::new();
            let mut history = Vec::new();
            for index in order {
                let item = &mut doc.items[index];
                if !is_due(item) || seen.contains(&item.conversation) || !deliverable(&authority, &item.conversation) {
                    continue;
                }
                seen.push(item.conversation.clone());
                let manual = item.run_now;
                let late = !manual && now - item.next_at > LATE_GRACE_MS;
                let summary = if manual {
                    "立即运行".to_string()
                } else if late {
                    format!("迟到 {} 分钟后运行一次", (now - item.next_at) / 60_000)
                } else {
                    "按时运行".to_string()
                };
                item.run_now = false;
                if item.repeat == Repeat::Once {
                    item.status = ItemStatus::Done;
                    item.finished_at = Some(now);
                } else if item.next_at <= now {
                    item.next_at = item.repeat.next_after(item.next_at, now, zone).unwrap_or(item.next_at + 60_000);
                }
                item.last_result = Some(RunResult { at: now, summary: summary.clone(), late });
                history.push(HistoryRecord {
                    at: now,
                    id: item.id.clone(),
                    conversation: item.conversation.clone(),
                    summary,
                    late,
                });
                claimed.push(item.clone());
            }
            doc.history.extend(history);
            Ok(claimed)
        })
    }

    /// Whether the owner paused this system job; see [`system_job_paused`].
    pub fn system_paused(&self, job: &str) -> bool {
        system_job_paused(&self.context, job)
    }

    /// The owner pause as stored (pausable jobs only). Errors when the store cannot be read.
    pub fn paused_jobs(&self) -> Result<Vec<String>, StoreError> {
        Ok(self.read()?.system_paused)
    }

    /// Scheduled admission of a pausable system job. Reads the owner pause afresh under the store lock and returns
    /// the lock, which the task executor holds until the run is marked running: a pause that has answered cannot be
    /// overtaken by a due slot. An unreadable store refuses the start, so an owner pause is never dropped.
    pub fn admit_scheduled(&self, job: &str) -> Result<std::fs::File, String> {
        let gate = self.lock().map_err(|error| error.message())?;
        match self.read() {
            Ok(doc) if doc.system_paused.iter().any(|paused| paused == job) => Err("paused on the Schedule page".to_string()),
            Ok(_) => Ok(gate),
            Err(error) => Err(format!("schedule store unavailable; scheduled start refused: {}", error.message())),
        }
    }

    pub fn set_system_paused(&self, job: &str, paused: bool) -> Result<(), StoreError> {
        if !PAUSABLE_JOBS.contains(&job) {
            return Err(StoreError::Conflict("看门狗和手动任务不能暂停".into()));
        }
        self.update(|doc| {
            doc.system_paused.retain(|name| name != job);
            if paused {
                doc.system_paused.push(job.to_string());
            }
            Ok(())
        })
    }

    /// Queue a console cancel of one of HER's reply-check or reach-out timers. `timer_at` is the timer's time as the
    /// page showed it; the cancel is refused unless the hub's fresh snapshot still lists exactly that timer.
    pub fn request_timer_cancel(&self, conversation: &str, kind: TimerKind, timer_at: i64, now: i64) -> Result<(), StoreError> {
        if kind == TimerKind::Sleep {
            return Err(StoreError::Invalid("睡眠由唤醒配置管理，不能用取消队列".into()));
        }
        if !valid_conversation(conversation) {
            return Err(StoreError::Invalid("会话标识无效".into()));
        }
        let (published_at, timers) = self.timers();
        let seen = now - published_at <= STALE_TIMERS_MS
            && timers.iter().any(|timer| timer.conversation == conversation && timer.kind == kind && timer.at == timer_at);
        if !seen {
            return Err(StoreError::Conflict("该计时器已变化，或 HER 当前没有在运行；请刷新后再试".into()));
        }
        self.update(|doc| {
            doc.timer_cancels.retain(|cancel| now - cancel.at <= TIMER_CANCEL_TTL_MS);
            doc.timer_cancels.push(TimerCancel { conversation: conversation.to_string(), kind, at: now, timer_at });
            Ok(())
        })
    }

    /// Cancel requests the hub has not yet taken and that have not expired.
    pub fn take_timer_cancels(&self, now: i64) -> Result<Vec<TimerCancel>, StoreError> {
        if self.read()?.timer_cancels.is_empty() {
            return Ok(Vec::new());
        }
        self.update(|doc| {
            let taken = std::mem::take(&mut doc.timer_cancels);
            Ok(taken.into_iter().filter(|cancel| now - cancel.at <= TIMER_CANCEL_TTL_MS).collect())
        })
    }

    /// Write the hub's timer snapshot. Unchanged timers are rewritten only once a refresh period has passed.
    pub fn publish_timers(&self, mut timers: Vec<TimerView>, now: i64) -> Result<(), StoreError> {
        timers.sort_by(|a, b| (a.conversation.as_str(), a.kind).cmp(&(b.conversation.as_str(), b.kind)));
        let (published_at, current) = self.timers();
        if current == timers && now - published_at < TIMERS_REFRESH_MS {
            return Ok(());
        }
        let bytes = serde_json::to_vec(&TimersDocument { published_at: now, timers })
            .map_err(|error| StoreError::Unavailable(error.to_string()))?;
        self.context.write_atomic(RuntimeArea::Data, TIMERS_FILE, &bytes)?;
        Ok(())
    }

    fn timers(&self) -> (i64, Vec<TimerView>) {
        self.context
            .read_optional_text(RuntimeArea::Data, TIMERS_FILE)
            .ok()
            .flatten()
            .and_then(|text| serde_json::from_str::<TimersDocument>(&text).ok())
            .map(|doc| (doc.published_at, doc.timers))
            .unwrap_or((0, Vec::new()))
    }

    #[cfg(test)]
    pub fn entries(&self, jobs: &[SystemJob], now: i64) -> Result<Vec<Entry>, StoreError> {
        self.entries_and_approvals(jobs, now).map(|(entries, _)| entries)
    }

    /// Both Schedule projections must use the same queue and mode selection.
    pub(crate) fn entries_and_approvals(
        &self,
        jobs: &[SystemJob],
        now: i64,
    ) -> Result<(Vec<Entry>, Vec<PendingApproval>), StoreError> {
        let (doc, _) = self.visible_document()?;
        let mut entries = Vec::new();
        for job in jobs {
            let paused = doc.system_paused.iter().any(|name| name == job.id);
            let status = if job.running {
                "running"
            } else if paused {
                "paused"
            } else if !job.enabled_by_config {
                "disabled"
            } else {
                "active"
            };
            let mut actions = Vec::new();
            if PAUSABLE_JOBS.contains(&job.id) {
                actions.push(if paused { "resume" } else { "pause" });
            }
            actions.push("run");
            entries.push(Entry {
                id: format!("system:{}", job.id),
                kind: "job",
                creator: Creator::System,
                conversation: None,
                next_run_at: if paused { None } else { job.next_at },
                repeat: job.repeat.clone(),
                action: job.effect.to_string(),
                status,
                created_at: None,
                last_result: job.last_result.clone(),
                actions,
                observed_at: None,
                target_user_id: None,
                target_name: None,
            });
        }
        for item in doc.items.iter().filter(|item| matches!(item.status, ItemStatus::Active | ItemStatus::Paused)) {
            let paused = item.status == ItemStatus::Paused;
            let status = if paused {
                "paused"
            } else if now - item.next_at > LATE_GRACE_MS {
                "overdue"
            } else {
                "active"
            };
            entries.push(Entry {
                id: format!("item:{}", item.id),
                kind: "reminder",
                creator: item.creator,
                conversation: Some(item.conversation.clone()),
                next_run_at: Some(item.next_at),
                repeat: item.repeat.describe(),
                action: item.text.clone(),
                status,
                created_at: Some(item.created_at),
                last_result: item.last_result.clone(),
                actions: vec![if paused { "resume" } else { "pause" }, "edit", "cancel", "run"],
                observed_at: None,
                target_user_id: item.target_user_id.clone(),
                target_name: item.target_name.clone(),
            });
        }
        for approval in &doc.pending_approvals {
            let action = match approval.kind {
                ApprovalKind::Create => approval.text.clone().unwrap_or_default(),
                ApprovalKind::Change => {
                    let target = approval.item_id.as_deref().unwrap_or("");
                    let text = approval.text.as_deref().unwrap_or("（修改时间/重复/对象）");
                    format!("修改 {target}：{text}")
                }
            };
            entries.push(Entry {
                id: format!("approval:{}", approval.id),
                kind: "reminderApproval",
                creator: Creator::Her,
                conversation: Some(approval.conversation.clone()),
                next_run_at: approval.at,
                repeat: approval
                    .repeat
                    .map(|r| r.describe())
                    .unwrap_or_else(|| "不变".to_string()),
                action,
                status: "pending",
                created_at: Some(approval.created_at),
                last_result: None,
                actions: vec!["approve", "deny"],
                observed_at: None,
                target_user_id: approval.target_user_id.clone(),
                target_name: approval.target_name.clone(),
            });
        }
        let (published_at, timers) = self.timers();
        // A snapshot the hub stopped refreshing is shown as stale with no actions: the hub may not be running.
        let stale = now - published_at > STALE_TIMERS_MS;
        for timer in timers {
            let (action, mut actions): (&str, Vec<&'static str>) = match timer.kind {
                TimerKind::Sleep => ("潜水结束后唤醒", vec!["edit", "cancel", "run"]),
                TimerKind::ReplyCheck => ("确认对方是否已接话", vec!["cancel", "run"]),
                TimerKind::ReachOut => ("主动冒泡机会", vec!["cancel", "run"]),
            };
            if stale {
                actions.clear();
            }
            entries.push(Entry {
                id: format!("{}:{}", timer_name(timer.kind), timer.conversation),
                kind: timer_name(timer.kind),
                creator: Creator::Her,
                conversation: Some(timer.conversation),
                next_run_at: Some(timer.at),
                repeat: Repeat::Once.describe(),
                action: action.to_string(),
                status: if stale { "stale" } else { "active" },
                created_at: None,
                last_result: None,
                actions,
                observed_at: Some(published_at),
                target_user_id: None,
                target_name: None,
            });
        }
        entries.sort_by_key(|entry| (entry.next_run_at.is_none(), entry.next_run_at));
        Ok((entries, doc.pending_approvals))
    }

    /// Past runs and cancellations, newest first.
    pub fn history(&self, limit: usize) -> Result<Vec<HistoryRecord>, StoreError> {
        Ok(self.read()?.history.into_iter().rev().take(limit).collect())
    }
}

/// Whether a system job is paused on the Schedule page. Only pausable jobs can be paused. An unreadable store keeps
/// every pausable job paused (fail closed: an owner pause is never dropped by a bad file) and is logged once until the
/// store reads again; the watchdog and manual tasks never depend on the store.
pub fn system_job_paused(context: &RuntimeContext, job: &str) -> bool {
    use std::sync::atomic::Ordering;
    if !PAUSABLE_JOBS.contains(&job) {
        return false;
    }
    match ScheduleStore::new(context).paused_jobs() {
        Ok(paused) => {
            PAUSE_READ_FAILURE_LOGGED.store(false, Ordering::Relaxed);
            paused.iter().any(|name| name == job)
        }
        Err(error) => {
            if !PAUSE_READ_FAILURE_LOGGED.swap(true, Ordering::Relaxed) {
                crate::safe_eprintln!("[schedule] store unreadable; pausable system jobs stay paused until it is fixed: {}", error.message());
            }
            true
        }
    }
}

fn reminder_prompt_text(text: &str) -> String {
    text.replace("\r\n", " ")
        .replace(['\n', '\r', '\u{000b}', '\u{000c}', '\u{0085}', '\u{2028}', '\u{2029}'], " ")
        .replace('【', "〔")
        .replace('】', "〕")
}

pub(crate) fn format_pending_approval_summary(
    cfg: &Value,
    approval: &PendingApproval,
) -> String {
    let zone = crate::local_time::configured_zone(cfg);
    let mut lines = Vec::new();
    match approval.kind {
        ApprovalKind::Create => {
            lines.push(format!("🔔 请求在 {} 创建群聊提醒：", approval.conversation));
        }
        ApprovalKind::Change => {
            lines.push(format!(
                "🔔 请求修改 {} 的群聊提醒（{}）：",
                approval.conversation,
                approval.item_id.as_deref().unwrap_or("")
            ));
        }
    }
    if let Some(at) = approval.at {
        let local = crate::local_time::at(at, &zone);
        lines.push(format!(
            "时间：{}（{}）",
            crate::local_time::display(&local),
            crate::local_time::label(&local)
        ));
    }
    if let Some(repeat) = approval.repeat {
        lines.push(format!("重复：{}", repeat.describe()));
    }
    match (
        approval.target_name.as_deref(),
        approval.target_user_id.as_deref(),
    ) {
        (Some(name), Some(uid)) => lines.push(format!("对象：{name}（QQ {uid}）")),
        (Some(name), None) => lines.push(format!("对象：{name}")),
        (None, Some(uid)) => lines.push(format!("对象：QQ {uid}")),
        (None, None) => {}
    }
    if let Some(text) = approval.text.as_deref() {
        lines.push(format!("内容：{text}"));
    }
    lines.join("\n")
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum OwnerApprovalOutcome {
    NotCommand,
    Reply(String),
    Pending(String),
    DeferToClosedAgent,
}

pub(crate) fn is_approval_command(plain: &str) -> bool {
    plain
        .split_whitespace()
        .next()
        .is_some_and(|w| w.eq_ignore_ascii_case("/approve") || w.eq_ignore_ascii_case("/deny"))
}

/// Resolve an owner-private `/approve <id>` or `/deny <id>` command against pending group
/// reminder approvals across all modes, deferring to `ClosedAgent` mailbox when no group
/// reminder matches in `closed-agent` mode.
pub(crate) fn resolve_owner_approval_command(
    context: &RuntimeContext,
    cfg: &Value,
    admitted: &crate::social_state::ModeStamp,
    key: &str,
    sender: &str,
    plain: &str,
) -> OwnerApprovalOutcome {
    if !crate::config::owner_id(cfg)
        .is_some_and(|id| id.matches_conversation(key) && id.matches_sender(sender))
    {
        return OwnerApprovalOutcome::NotCommand;
    }
    let mut words = plain.split_whitespace();
    let approve = match words.next() {
        Some(w) if w.eq_ignore_ascii_case("/approve") => true,
        Some(w) if w.eq_ignore_ascii_case("/deny") => false,
        _ => return OwnerApprovalOutcome::NotCommand,
    };
    // Listing requests and forwarding to the Admin mailbox require the same
    // fresh owner and selection as a decision on a named request.
    let Ok(_gate) = crate::social_state::acquire_config_gate(context) else {
        return OwnerApprovalOutcome::Reply("⚠️ 系统繁忙，请稍后再试。".to_string());
    };
    let current = match crate::social_state::mode_stamp_now(context) {
        Ok(current) => current,
        Err(crate::social_state::SocialError::Unavailable(_)) => {
            return OwnerApprovalOutcome::Pending("owner mode is unavailable".to_string());
        }
        Err(crate::social_state::SocialError::Storage(ref msg))
            if msg.contains("unavailable") =>
        {
            return OwnerApprovalOutcome::Pending("owner mode is unavailable".to_string());
        }
        Err(_) => return OwnerApprovalOutcome::NotCommand,
    };
    if &current != admitted {
        return OwnerApprovalOutcome::NotCommand;
    }
    let Ok(latest) = reminder_config(context, &current) else {
        return OwnerApprovalOutcome::Pending("owner configuration is unavailable".to_string());
    };
    if !crate::config::owner_id(&latest)
        .is_some_and(|owner| owner.matches_conversation(key) && owner.matches_sender(sender))
    {
        return OwnerApprovalOutcome::NotCommand;
    }
    let store = ScheduleStore::new(context);
    let Some(id) = words.next().filter(|_| words.next().is_none()) else {
        if current.mode == crate::config::Mode::ClosedAgent {
            return OwnerApprovalOutcome::DeferToClosedAgent;
        }
        return match store.approvals_in(&current) {
            Ok(list) if list.len() == 1 => OwnerApprovalOutcome::Reply(format!(
                "回复 /approve {} 或 /deny {}",
                list[0].id, list[0].id
            )),
            Ok(list) if !list.is_empty() => {
                let ids = list
                    .iter()
                    .map(|a| a.id.as_str())
                    .collect::<Vec<_>>()
                    .join("、");
                OwnerApprovalOutcome::Reply(format!(
                    "待审批群聊提醒：{ids}\n回复 /approve <编号> 或 /deny <编号>"
                ))
            }
            Ok(_) => OwnerApprovalOutcome::Reply("没有待处理的请求。".to_string()),
            Err(_) => OwnerApprovalOutcome::Reply("暂时无法读取待审批列表。".to_string()),
        };
    };
    match store.approvals_in(&current) {
        Ok(entries) if entries.iter().any(|entry| entry.id == id) => {
            let now = crate::parity_clock::now_ms();
            if approve {
                match store.approve_group_approval(id, &current, &latest, now) {
                    Ok((approval, item)) => OwnerApprovalOutcome::Reply(format!(
                        "已批准群聊提醒（{}）：{}「{}」",
                        approval.id, item.conversation, item.text
                    )),
                    Err(err) => OwnerApprovalOutcome::Reply(format!("批准失败：{}", err.message())),
                }
            } else {
                match store.deny_group_approval(id, &current, now) {
                    Ok(approval) => OwnerApprovalOutcome::Reply(format!(
                        "已拒绝群聊提醒申请（{}）：{}",
                        approval.id, approval.conversation
                    )),
                    Err(err) => OwnerApprovalOutcome::Reply(format!("拒绝失败：{}", err.message())),
                }
            }
        }
        Ok(_) => {
            if admitted.mode == crate::config::Mode::ClosedAgent {
                OwnerApprovalOutcome::DeferToClosedAgent
            } else {
                OwnerApprovalOutcome::Reply("没有待处理的请求。".to_string())
            }
        }
        Err(err) => OwnerApprovalOutcome::Reply(format!("暂时无法读取待审批列表：{}", err.message())),
    }
}

/// The model-facing line for a reminder wake: the reminder text, or a note that it was cancelled or deleted.
/// Empty for other reasons and when the store cannot be read.
#[cfg(test)]
pub fn reminder_line(context: &RuntimeContext, reason: &str) -> String {
    reminder_line_for_model(context, reason, &serde_json::Value::Null)
}

pub(crate) fn reminder_line_for_model(context: &RuntimeContext, reason: &str, view: &serde_json::Value) -> String {
    let Some(id) = reason.strip_prefix(REMINDER_REASON) else {
        return String::new();
    };
    match ScheduleStore::new(context).item(id) {
        Ok(Some(item)) if item.status != ItemStatus::Cancelled => {
            let (label, text) = match item.creator {
                Creator::Owner => ("管理员", item.text),
                Creator::Her => ("你自己", reminder_prompt_text(&item.text)),
                Creator::System => ("系统", item.text),
            };
            let target = match (
                item.target_name.as_deref().map(str::trim).filter(|s| !s.is_empty()),
                item.target_user_id.as_deref().map(str::trim).filter(|s| !s.is_empty()),
            ) {
                (Some(name), Some(uid)) => {
                    let safe_name = crate::model_view::strip_from_model_text(&reminder_prompt_text(name), view);
                    format!("\n提醒对象：{safe_name}（atUserId={uid}）")
                }
                (Some(name), None) => {
                    let safe_name = crate::model_view::strip_from_model_text(&reminder_prompt_text(name), view);
                    format!("\n提醒对象：{safe_name}")
                }
                (None, Some(uid)) => format!("\n提醒对象：atUserId={uid}"),
                (None, None) => String::new(),
            };
            format!(
                "【提醒内容】{}{target}\n（由{label}设置）\n\n",
                crate::model_view::strip_from_model_text(&text, view)
            )
        }
        Ok(_) => REMINDER_GONE.to_string(),
        Err(_) => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000_000;
    const DAY: i64 = 86_400_000;

    struct Fixture(std::path::PathBuf);
    impl Fixture {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let root = crate::install_root::development_root(std::env::temp_dir().join(format!(
                "her-schedule-{}-{}-{}",
                std::process::id(),
                crate::parity_clock::now_ms(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            )));
            for name in ["config", "data", "resources"] {
                std::fs::create_dir_all(root.join(name)).unwrap();
            }
            std::fs::write(root.join("config/config.json"), r#"{"consoleToken":"synthetic-schedule"}"#).unwrap();
            std::fs::write(root.join("data/social-v2.json"), "{}").unwrap();
            std::fs::write(
                root.join("dependencies.json"),
                r#"{"dsh":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1","model":"http://127.0.0.1:1"}"#,
            )
            .unwrap();
            Self(root)
        }
        fn context(&self) -> RuntimeContext {
            RuntimeContext::from_root(&self.0).unwrap()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn owner(conversation: &str, text: &str, at: i64, repeat: Repeat) -> NewItem {
        NewItem {
            creator: Creator::Owner,
            conversation: conversation.into(),
            text: text.into(),
            at,
            repeat,
            target_user_id: None,
            target_name: None,
        }
    }

    fn her_reminder(conversation: &str) -> NewItem {
        NewItem {
            creator: Creator::Her,
            ..owner(conversation, "喝水", NOW + DAY, Repeat::Once)
        }
    }

    fn with_limits(fixture: &Fixture, limits: serde_json::Value) -> ScheduleStore {
        let path = fixture.0.join("config/config.json");
        let mut config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        config["reminders"] = limits;
        std::fs::write(path, config.to_string()).unwrap();
        ScheduleStore::new(&fixture.context())
    }

    #[test]
    fn her_reminder_conversation_cap() {
        let fixture = Fixture::new();
        let store = with_limits(&fixture, serde_json::json!({"maxPerConversation": 2}));
        let key = "private:31";
        store
            .create(owner(key, "管理员提醒", NOW + DAY, Repeat::Once), NOW)
            .unwrap();
        let first = store.create(her_reminder(key), NOW).unwrap();
        store.set_item_paused(&first.id, true).unwrap();
        store.create(her_reminder(key), NOW).unwrap();
        assert_eq!(
            store.create(her_reminder(key), NOW).map(|_| ()),
            Err(StoreError::Conflict("本会话的提醒已达上限（2 条）".into())),
            "conversation cap counts paused HER reminders",
        );
        store.create(her_reminder("private:32"), NOW).unwrap();
        store.cancel_her(key, &first.id, NOW).unwrap();
        store.create(her_reminder(key), NOW).unwrap();
    }

    #[test]
    fn her_reminder_total_cap() {
        let fixture = Fixture::new();
        let store = with_limits(&fixture, serde_json::json!({"maxTotal": 2}));
        store
            .create(
                owner("private:33", "管理员提醒", NOW + DAY, Repeat::Once),
                NOW,
            )
            .unwrap();
        let first = store.create(her_reminder("private:31"), NOW).unwrap();
        store.set_item_paused(&first.id, true).unwrap();
        store.create(her_reminder("private:32"), NOW).unwrap();
        assert_eq!(
            store.create(her_reminder("private:33"), NOW).map(|_| ()),
            Err(StoreError::Conflict("提醒总数已达上限（2 条）".into())),
            "total cap counts paused HER reminders across conversations",
        );
        store.cancel_her("private:31", &first.id, NOW).unwrap();
        store.create(her_reminder("private:33"), NOW).unwrap();
    }

    #[test]
    fn her_reminder_repeat_floor() {
        let fixture = Fixture::new();
        let store = ScheduleStore::new(&fixture.context());
        let key = "private:31";
        let item = |minutes| NewItem {
            repeat: Repeat::Every { minutes },
            ..her_reminder(key)
        };
        assert_eq!(
            store.create(item(59), NOW).map(|_| ()),
            Err(StoreError::Invalid("重复间隔至少 60 分钟".into())),
            "a 59-minute HER repeat is refused",
        );
        let at_floor = store.create(item(60), NOW).unwrap();
        let edit = |minutes| ItemChange {
            repeat: Some(Repeat::Every { minutes }),
            ..ItemChange::default()
        };
        assert_eq!(
            store.change_her(key, &at_floor.id, edit(59), NOW).map(|_| ()),
            Err(StoreError::Invalid("重复间隔至少 60 分钟".into()))
        );
        assert_eq!(
            store
                .change_her(key, &at_floor.id, edit(60), NOW)
                .unwrap()
                .repeat,
            item(60).repeat
        );
        store
            .create(
                owner(key, "管理员提醒", NOW + DAY, Repeat::Every { minutes: 15 }),
                NOW,
            )
            .unwrap();
    }

    #[test]
    fn her_reminder_horizon() {
        let fixture = Fixture::new();
        let store = ScheduleStore::new(&fixture.context());
        let key = "private:31";
        let horizon = NOW + 365 * DAY;
        let item = |at| NewItem {
            at,
            ..her_reminder(key)
        };
        let at_limit = store.create(item(horizon), NOW).unwrap();
        assert_eq!(
            store.create(item(horizon + 1), NOW).map(|_| ()),
            Err(StoreError::Invalid("提醒时间不能超过未来 365 天".into())),
            "one millisecond beyond the HER horizon is refused",
        );
        let edit = |at| ItemChange {
            at: Some(at),
            ..ItemChange::default()
        };
        assert_eq!(
            store
                .change_her(key, &at_limit.id, edit(horizon + 1), NOW)
                .map(|_| ()),
            Err(StoreError::Invalid("提醒时间不能超过未来 365 天".into()))
        );
        assert_eq!(
            store
                .change_her(key, &at_limit.id, edit(horizon), NOW)
                .unwrap()
                .next_at,
            horizon
        );
        store
            .create(owner(key, "管理员提醒", NOW + 366 * DAY, Repeat::Once), NOW)
            .unwrap();
    }

    #[test]
    fn her_reminder_repeat_horizon() {
        let fixture = Fixture::new();
        let store = with_limits(&fixture, serde_json::json!({"maxAheadDays": 2}));
        let key = "private:31";
        let item = |minutes| NewItem {
            repeat: Repeat::Every { minutes },
            ..her_reminder(key)
        };
        let at_limit = store.create(item(2_880), NOW).unwrap();
        let edit = |minutes| ItemChange {
            repeat: Some(Repeat::Every { minutes }),
            ..ItemChange::default()
        };
        assert_eq!(
            store.create(item(2_881), NOW).map(|_| ()),
            Err(StoreError::Invalid("重复间隔不能超过 2 天".into())),
            "an interval one minute beyond the HER horizon is refused on create"
        );
        assert_eq!(
            store
                .change_her(key, &at_limit.id, edit(2_881), NOW)
                .map(|_| ()),
            Err(StoreError::Invalid("重复间隔不能超过 2 天".into())),
            "an interval one minute beyond the HER horizon is refused on a repeat-only change"
        );
        assert_eq!(
            store
                .change_her(key, &at_limit.id, edit(2_880), NOW)
                .unwrap()
                .repeat,
            Repeat::Every { minutes: 2_880 }
        );
    }

    fn assert_hidden(store: &ScheduleStore, key: &str, hidden: &Item, rule: &str) {
        let visible = store.create(her_reminder(key), NOW).unwrap();
        let listed = store.list_her(key).unwrap();
        let edit = ItemChange {
            text: Some("换一个提醒".into()),
            ..ItemChange::default()
        };
        let changed = store.change_her(key, &hidden.id, edit, NOW);
        let cancelled = store.cancel_her(key, &hidden.id, NOW);
        assert_eq!(
            (listed, changed, cancelled),
            (
                vec![visible],
                Err(StoreError::NotFound),
                Err(StoreError::NotFound)
            ),
            "{rule}",
        );
        assert_eq!(store.item(&hidden.id).unwrap().as_ref(), Some(hidden));
    }

    #[test]
    fn her_reminders_hide_owner_items() {
        let fixture = Fixture::new();
        let store = ScheduleStore::new(&fixture.context());
        let key = "private:31";
        let hidden = store
            .create(owner(key, "管理员提醒", NOW + DAY, Repeat::Once), NOW)
            .unwrap();
        assert_hidden(
            &store,
            key,
            &hidden,
            "owner reminder must stay hidden even in the same conversation",
        );
    }

    #[test]
    fn her_reminders_hide_other_conversations() {
        let fixture = Fixture::new();
        let store = ScheduleStore::new(&fixture.context());
        let hidden = store.create(her_reminder("private:32"), NOW).unwrap();
        assert_hidden(
            &store,
            "private:31",
            &hidden,
            "another conversation's HER reminder must stay hidden",
        );
    }

    #[test]
    fn overdue_repeat_runs_once_after_restart_and_never_catches_up() {
        let fixture = Fixture::new();
        let item = ScheduleStore::new(&fixture.context())
            .create(owner("group:420042", "喝水", NOW + 60_000, Repeat::Every { minutes: 60 }), NOW)
            .unwrap();

        // A new store over the same file stands in for the restart.
        let later = NOW + 3 * DAY;
        let claimed = ScheduleStore::new(&fixture.context()).claim_due(later, &jiff::tz::TimeZone::UTC, |_| true).unwrap();
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].id, item.id);
        assert!(claimed[0].last_result.as_ref().unwrap().late);
        assert!(claimed[0].next_at > later, "a missed repeat jumps to the next slot after now");

        let again = ScheduleStore::new(&fixture.context()).claim_due(later + 1_000, &jiff::tz::TimeZone::UTC, |_| true).unwrap();
        assert!(again.is_empty());

        // The slot boundary: a last slot strictly after now is kept; one at or before now moves forward.
        let every = Repeat::Every { minutes: 60 };
        assert_eq!(every.next_after(NOW + 1, NOW, &jiff::tz::TimeZone::UTC), Some(NOW + 1));
        assert_eq!(every.next_after(NOW, NOW, &jiff::tz::TimeZone::UTC), Some(NOW + 3_600_000));
    }

    #[test]
    fn overdue_once_item_runs_late_once_then_is_done() {
        let fixture = Fixture::new();
        let store = ScheduleStore::new(&fixture.context());
        let at = NOW + 60_000;
        let on_time = store.create(owner("group:1", "甲", at, Repeat::Once), NOW).unwrap();
        let late = store.create(owner("group:2", "乙", at, Repeat::Once), NOW).unwrap();

        // Exactly the grace period after the slot is still on time.
        let on_grace = store.claim_due(at + LATE_GRACE_MS, &jiff::tz::TimeZone::UTC, |key| key == "group:1").unwrap();
        assert_eq!(on_grace.len(), 1);
        assert_eq!(on_grace[0].id, on_time.id);
        let result = on_grace[0].last_result.clone().unwrap();
        assert!(!result.late);
        assert_eq!(result.summary, "按时运行");
        assert_eq!(on_grace[0].status, ItemStatus::Done);

        // One millisecond more is late.
        let over = store.claim_due(at + LATE_GRACE_MS + 1, &jiff::tz::TimeZone::UTC, |_| true).unwrap();
        assert_eq!(over.len(), 1);
        assert_eq!(over[0].id, late.id);
        let result = over[0].last_result.clone().unwrap();
        assert!(result.late);
        assert_eq!(result.summary, "迟到 1 分钟后运行一次");
        assert_eq!(over[0].status, ItemStatus::Done);
        assert!(store.claim_due(at + 10 * 60_000, &jiff::tz::TimeZone::UTC, |_| true).unwrap().is_empty());
    }

    #[test]
    fn paused_items_wait_and_run_now_fires_once() {
        let fixture = Fixture::new();
        let store = ScheduleStore::new(&fixture.context());
        let item = store
            .create(
                NewItem {
                    creator: Creator::Her,
                    conversation: "private:7001".into(),
                    text: "记得回".into(),
                    at: NOW + 60_000,
                    repeat: Repeat::Once,
                    target_user_id: None,
                    target_name: None,
                },
                NOW,
            )
            .unwrap();
        let paused = store.set_item_paused(&item.id, true).unwrap();
        assert_eq!(paused.status, ItemStatus::Paused);
        assert!(store.claim_due(NOW + 3 * DAY, &jiff::tz::TimeZone::UTC, |_| true).unwrap().is_empty(), "a paused reminder waits");

        store.run_now(&item.id).unwrap();
        let claimed = store.claim_due(NOW + 3 * DAY + 1, &jiff::tz::TimeZone::UTC, |_| true).unwrap();
        assert_eq!(claimed.len(), 1);
        let result = claimed[0].last_result.clone().unwrap();
        assert_eq!(result.summary, "立即运行");
        assert!(!result.late);
        assert_eq!(claimed[0].status, ItemStatus::Done);
        assert!(store.claim_due(NOW + 3 * DAY + 2, &jiff::tz::TimeZone::UTC, |_| true).unwrap().is_empty(), "a run now fires once");
    }

    #[test]
    fn one_reminder_per_conversation_per_claim_and_undeliverable_items_stay_due() {
        let fixture = Fixture::new();
        let store = ScheduleStore::new(&fixture.context());
        let at = NOW + 60_000;
        let first = store.create(owner("group:1", "一", at, Repeat::Once), NOW).unwrap();
        let second = store.create(owner("group:1", "二", at + 1_000, Repeat::Once), NOW).unwrap();
        let other = store.create(owner("group:2", "三", at + 2_000, Repeat::Once), NOW).unwrap();

        let later = at + 10_000;
        let claimed = store.claim_due(later, &jiff::tz::TimeZone::UTC, |key| key != "group:2").unwrap();
        let ids: Vec<&str> = claimed.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, vec![first.id.as_str()]);

        let next = store.claim_due(later, &jiff::tz::TimeZone::UTC, |_| true).unwrap();
        let ids: Vec<&str> = next.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, vec![second.id.as_str(), other.id.as_str()]);
    }

    #[test]
    fn create_edit_cancel_validate() {
        let fixture = Fixture::new();
        let store = ScheduleStore::new(&fixture.context());
        let at = NOW + 60_000;

        assert!(matches!(store.create(owner("group:1", "   ", at, Repeat::Once), NOW), Err(StoreError::Invalid(_))));
        let long = "字".repeat(501);
        assert!(matches!(store.create(owner("group:1", &long, at, Repeat::Once), NOW), Err(StoreError::Invalid(_))));
        let max = "字".repeat(500);
        assert!(store.create(owner("group:1", &max, at, Repeat::Once), NOW).is_ok());

        assert!(matches!(store.create(owner("group:1", "x", NOW - LATE_GRACE_MS - 1, Repeat::Once), NOW), Err(StoreError::Invalid(_))));
        assert!(store.create(owner("group:1", "x", NOW - LATE_GRACE_MS, Repeat::Once), NOW).is_ok());
        assert!(matches!(store.create(owner("group:1", "x", NOW + MAX_AHEAD_MS + 1, Repeat::Once), NOW), Err(StoreError::Invalid(_))));
        assert!(store.create(owner("group:1", "x", NOW + MAX_AHEAD_MS, Repeat::Once), NOW).is_ok());

        let system = NewItem { creator: Creator::System, ..owner("group:1", "x", at, Repeat::Once) };
        assert!(matches!(store.create(system, NOW), Err(StoreError::Invalid(_))));
        let too_long = format!("private:{}", "1".repeat(21));
        for bad in ["group:01", "group:", "group:12a", too_long.as_str()] {
            assert!(matches!(store.create(owner(bad, "x", at, Repeat::Once), NOW), Err(StoreError::Invalid(_))), "{bad}");
        }
        assert!(store.create(owner(&format!("group:{}", "1".repeat(20)), "x", at, Repeat::Once), NOW).is_ok());
        assert!(store.create(owner(&format!("private:{}", "1".repeat(19)), "x", at, Repeat::Once), NOW).is_ok());

        assert!(matches!(store.create(owner("group:1", "x", at, Repeat::Every { minutes: 0 }), NOW), Err(StoreError::Invalid(_))));
        assert!(matches!(store.create(owner("group:1", "x", at, Repeat::Every { minutes: 14 }), NOW), Err(StoreError::Invalid(_))));
        assert!(store.create(owner("group:1", "x", at, Repeat::Every { minutes: 15 }), NOW).is_ok());
        assert!(matches!(store.create(owner("group:1", "x", at, Repeat::Daily { hour: 24, minute: 0 }), NOW), Err(StoreError::Invalid(_))));
        assert!(matches!(store.create(owner("group:1", "x", at, Repeat::Daily { hour: 0, minute: 60 }), NOW), Err(StoreError::Invalid(_))));
        assert!(store.create(owner("group:1", "x", at, Repeat::Daily { hour: 23, minute: 59 }), NOW).is_ok());

        let item = store.create(owner("group:9", "喝水", at, Repeat::Every { minutes: 60 }), NOW).unwrap();
        assert!(matches!(store.update_item("rem-missing", ItemChange::default(), NOW), Err(StoreError::NotFound)));
        let edited = store
            .update_item(&item.id, ItemChange { text: Some("  多喝水 ".into()), at: Some(at + 60_000), ..ItemChange::default() }, NOW)
            .unwrap();
        assert_eq!(edited.text, "多喝水");
        assert_eq!(edited.next_at, at + 60_000);
        let refused = store.update_item(&item.id, ItemChange { text: Some("改".into()), at: Some(NOW + MAX_AHEAD_MS + 1), ..ItemChange::default() }, NOW);
        assert!(matches!(refused, Err(StoreError::Invalid(_))));
        assert_eq!(store.item(&item.id).unwrap().unwrap().text, "多喝水", "a refused edit changes nothing");

        let cancelled = store.cancel(&item.id, NOW).unwrap();
        assert_eq!(cancelled.status, ItemStatus::Cancelled);
        assert_eq!(store.history(10).unwrap()[0].summary, "已取消");
        assert!(matches!(store.update_item(&item.id, ItemChange::default(), NOW), Err(StoreError::Conflict(_))));
        assert!(matches!(store.cancel(&item.id, NOW), Err(StoreError::Conflict(_))));
        assert!(matches!(store.run_now(&item.id), Err(StoreError::Conflict(_))));
        assert!(store.claim_due(NOW + 3 * DAY, &jiff::tz::TimeZone::UTC, |_| true).unwrap().iter().all(|claimed| claimed.id != item.id));
    }

    #[test]
    fn system_pause_is_limited_to_pausable_jobs() {
        let fixture = Fixture::new();
        let store = ScheduleStore::new(&fixture.context());
        assert!(matches!(store.set_system_paused("watchdog", true), Err(StoreError::Conflict(_))));
        assert!(matches!(store.set_system_paused("console-restart", true), Err(StoreError::Conflict(_))));

        store.set_system_paused("backup", true).unwrap();
        assert!(store.system_paused("backup"));
        assert!(!store.system_paused("memory-digest"));

        let job = SystemJob {
            id: "backup",
            effect: "备份配置",
            repeat: "每天 04:00".into(),
            next_at: Some(NOW + 3_600_000),
            enabled_by_config: true,
            running: false,
            last_result: None,
        };
        let entries = store.entries(std::slice::from_ref(&job), NOW).unwrap();
        let value = serde_json::to_value(&entries[0]).unwrap();
        assert_eq!(value["id"], "system:backup");
        assert_eq!(value["status"], "paused");
        assert!(value["nextRunAt"].is_null());
        assert_eq!(value["actions"], serde_json::json!(["resume", "run"]));
        let mut keys: Vec<String> = value.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(
            keys,
            vec!["action", "actions", "conversation", "createdAt", "creator", "id", "kind", "lastResult", "nextRunAt", "repeat", "status"]
        );

        store.set_system_paused("backup", false).unwrap();
        assert!(!store.system_paused("backup"));
        let value = serde_json::to_value(&store.entries(&[job], NOW).unwrap()[0]).unwrap();
        assert_eq!(value["status"], "active");
        assert_eq!(value["nextRunAt"], NOW + 3_600_000);
    }

    #[test]
    fn timers_snapshot_lists_her_timers_and_cancels_expire() {
        let fixture = Fixture::new();
        let store = ScheduleStore::new(&fixture.context());
        let at = NOW + 3_600_000;
        let snapshot = || {
            vec![
                TimerView { conversation: "private:7001".into(), kind: TimerKind::ReachOut, at: at + 2 },
                TimerView { conversation: "private:7001".into(), kind: TimerKind::ReplyCheck, at: at + 1 },
                TimerView { conversation: "private:7001".into(), kind: TimerKind::Sleep, at },
            ]
        };
        store.publish_timers(snapshot(), NOW).unwrap();
        let (published, timers) = store.timers();
        assert_eq!(published, NOW);
        let kinds: Vec<TimerKind> = timers.iter().map(|timer| timer.kind).collect();
        assert_eq!(kinds, vec![TimerKind::Sleep, TimerKind::ReplyCheck, TimerKind::ReachOut]);

        // An unchanged snapshot is rewritten only once the refresh period has passed.
        store.publish_timers(snapshot(), NOW + TIMERS_REFRESH_MS - 1).unwrap();
        assert_eq!(store.timers().0, NOW);
        store.publish_timers(snapshot(), NOW + TIMERS_REFRESH_MS).unwrap();
        let published = NOW + TIMERS_REFRESH_MS;
        assert_eq!(store.timers().0, published);

        let value = serde_json::to_value(&store.entries(&[], published).unwrap()[0]).unwrap();
        assert_eq!(value["id"], "sleep:private:7001");
        assert_eq!(value["kind"], "sleep");
        assert_eq!(value["status"], "active");
        assert_eq!(value["actions"], serde_json::json!(["edit", "cancel", "run"]));
        assert_eq!(value["observedAt"], published);

        // A cancel names the timer the owner saw; a changed or unknown timer is refused.
        assert!(matches!(store.request_timer_cancel("private:7001", TimerKind::Sleep, at, published), Err(StoreError::Invalid(_))));
        assert!(matches!(store.request_timer_cancel("private:7001", TimerKind::ReachOut, at + 3, published), Err(StoreError::Conflict(_))));
        store.request_timer_cancel("private:7001", TimerKind::ReachOut, at + 2, published).unwrap();
        let taken = store.take_timer_cancels(published).unwrap();
        assert_eq!(taken.len(), 1);
        assert_eq!((taken[0].kind, taken[0].timer_at), (TimerKind::ReachOut, at + 2));
        assert!(store.take_timer_cancels(published).unwrap().is_empty());

        // A cancel request is honoured at exactly the TTL and expires one millisecond later.
        store.request_timer_cancel("private:7001", TimerKind::ReplyCheck, at + 1, published).unwrap();
        assert_eq!(store.take_timer_cancels(published + TIMER_CANCEL_TTL_MS).unwrap().len(), 1);
        store.request_timer_cancel("private:7001", TimerKind::ReplyCheck, at + 1, published).unwrap();
        assert!(store.take_timer_cancels(published + TIMER_CANCEL_TTL_MS + 1).unwrap().is_empty());

        // A snapshot the hub stopped refreshing is stale: no actions, and nothing can be cancelled against it.
        let edge = published + STALE_TIMERS_MS;
        assert_eq!(serde_json::to_value(&store.entries(&[], edge).unwrap()[0]).unwrap()["status"], "active");
        let late = edge + 1;
        let value = serde_json::to_value(&store.entries(&[], late).unwrap()[0]).unwrap();
        assert_eq!(value["status"], "stale");
        assert_eq!(value["actions"], serde_json::json!([]));
        assert!(matches!(store.request_timer_cancel("private:7001", TimerKind::ReplyCheck, at + 1, late), Err(StoreError::Conflict(_))));
    }

    #[test]
    fn unreadable_store_keeps_pausable_jobs_paused_and_ignores_unpausable_entries() {
        let fixture = Fixture::new();
        let store = ScheduleStore::new(&fixture.context());
        let path = fixture.0.join("data/schedule.json");
        store.set_system_paused("backup", true).unwrap();
        std::fs::write(&path, "not json").unwrap();
        assert!(store.system_paused("backup"), "an unreadable store keeps the owner's pause");
        assert!(store.system_paused("memory-digest"), "and holds every pausable job until it reads again");
        assert!(!store.system_paused("watchdog"), "the watchdog never depends on the store");
        assert!(store.admit_scheduled("backup").is_err(), "a scheduled start is refused while the store is unreadable");

        // A hand-edited or legacy pause of a job that cannot pause is ignored on read.
        std::fs::write(&path, r#"{"version":1,"systemPaused":["watchdog","backup"]}"#).unwrap();
        assert!(!store.system_paused("watchdog"));
        assert!(store.system_paused("backup"));
        assert!(!store.system_paused("memory-digest"), "a readable store releases the jobs it does not pause");
        let watchdog = SystemJob { id: "watchdog", effect: "看门狗", repeat: "每 1 分钟".into(), next_at: Some(NOW + 60_000), enabled_by_config: true, running: false, last_result: None };
        let value = serde_json::to_value(&store.entries(&[watchdog], NOW).unwrap()[0]).unwrap();
        assert_eq!(value["status"], "active");
        assert_eq!(value["actions"], serde_json::json!(["run"]));
    }

    #[test]
    fn scheduled_admission_holds_the_store_lock_so_a_pause_cannot_slip_past() {
        let fixture = Fixture::new();
        let store = ScheduleStore::new(&fixture.context());
        let gate = store.admit_scheduled("backup").expect("an unpaused job is admitted");
        let context = fixture.context();
        let pausing = std::thread::spawn(move || ScheduleStore::new(&context).set_system_paused("backup", true));
        std::thread::sleep(Duration::from_millis(300));
        assert!(!pausing.is_finished(), "a pause waits while a scheduled start is being admitted");
        drop(gate);
        pausing.join().unwrap().unwrap();
        let refused = store.admit_scheduled("backup").unwrap_err();
        assert!(refused.contains("paused"), "{refused}");
    }

    fn finished_item(id: &str, created_at: i64, finished_at: i64) -> Item {
        Item { id: id.into(), creator: Creator::Owner, conversation: "group:2".into(), text: "旧".into(), next_at: created_at,
            repeat: Repeat::Once, status: ItemStatus::Cancelled, created_at, run_now: false, last_result: None, finished_at: Some(finished_at),
            target_user_id: None, target_name: None, paused_by_mode: false }
    }

    #[test]
    fn compaction_by_finish_time_keeps_the_reminder_finished_in_the_claiming_write() {
        let fixture = Fixture::new();
        let context = fixture.context();
        let mut doc = Document::empty();
        // The oldest item by creation: a reminder set far ahead. More than the cap of newer items finish before it fires.
        doc.items.push(Item { id: "rem-ahead".into(), creator: Creator::Owner, conversation: "group:1".into(), text: "半年后的提醒".into(),
            next_at: NOW + 180 * DAY, repeat: Repeat::Once, status: ItemStatus::Active, created_at: NOW, run_now: false, last_result: None, finished_at: None,
            target_user_id: None, target_name: None, paused_by_mode: false });
        // Finished more than a day ago on the real clock, so they are droppable; the earliest finish is rem-f0.
        let real = crate::parity_clock::now_ms() as i64;
        for index in 0..FINISHED_ITEM_CAP + 5 {
            let offset = index as i64;
            // Created in the reverse of their finish order, so creation time and finish time disagree.
            doc.items.push(finished_item(&format!("rem-f{index}"), NOW + 1_000 - offset, real - 2 * DAY + offset));
        }
        std::fs::write(fixture.0.join("data/schedule.json"), serde_json::to_vec(&doc).unwrap()).unwrap();

        let store = ScheduleStore::new(&context);
        let claimed = store.claim_due(NOW + 180 * DAY, &jiff::tz::TimeZone::UTC, |_| true).unwrap();
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].id, "rem-ahead");
        let kept = store.item("rem-ahead").unwrap().expect("the claiming write keeps the reminder it dispatches");
        assert_eq!(kept.status, ItemStatus::Done);
        assert_eq!(kept.finished_at, Some(NOW + 180 * DAY));
        assert_eq!(reminder_line(&context, "reminder:rem-ahead"), "【提醒内容】半年后的提醒\n（由管理员设置）\n\n");

        // The earliest finished items are dropped (by finish time, not creation time), down to the cap.
        let items = store.items().unwrap();
        assert_eq!(items.iter().filter(|item| is_finished(item.status)).count(), FINISHED_ITEM_CAP);
        for gone in 0..6 {
            assert!(items.iter().all(|item| item.id != format!("rem-f{gone}")), "rem-f{gone} finished earliest");
        }
        assert!(items.iter().any(|item| item.id == "rem-f6"));
        assert!(items.iter().any(|item| item.id == format!("rem-f{}", FINISHED_ITEM_CAP + 4)));
    }

    #[test]
    fn recently_finished_items_survive_later_writes_and_older_ones_compact_to_the_cap() {
        let real = crate::parity_clock::now_ms() as i64;
        let later_at = real + 3_600_000;

        // Scenario A: more than the cap finished within the last day. An unrelated write keeps every one of them,
        // and drops the older items that finished more than a day ago.
        let fixture = Fixture::new();
        let mut doc = Document::empty();
        for index in 0..FINISHED_ITEM_CAP + 1 {
            doc.items.push(finished_item(&format!("rem-r{index}"), real - 2 * DAY, real - 60_000 - index as i64));
        }
        for index in 0..60 {
            doc.items.push(finished_item(&format!("rem-o{index}"), real - 4 * DAY, real - 3 * DAY - index as i64));
        }
        std::fs::write(fixture.0.join("data/schedule.json"), serde_json::to_vec(&doc).unwrap()).unwrap();
        let store = ScheduleStore::new(&fixture.context());
        store.create(owner("group:9", "无关", later_at, Repeat::Once), real).unwrap();
        let items = store.items().unwrap();
        assert_eq!(items.iter().filter(|item| is_finished(item.status)).count(), FINISHED_ITEM_CAP + 1, "every recent finish is kept");
        for index in 0..FINISHED_ITEM_CAP + 1 {
            assert!(items.iter().any(|item| item.id == format!("rem-r{index}")), "rem-r{index} is recent and kept");
        }
        assert!(items.iter().all(|item| !item.id.starts_with("rem-o")), "items finished more than a day ago are dropped");

        // Scenario B: the recent finishes fit under the cap. Older items are dropped, earliest finish first, down to the cap.
        let fixture = Fixture::new();
        let mut doc = Document::empty();
        for index in 0..150 {
            doc.items.push(finished_item(&format!("rem-r{index}"), real - 2 * DAY, real - 60_000 - index as i64));
        }
        for index in 0..100 {
            doc.items.push(finished_item(&format!("rem-o{index}"), real - 4 * DAY, real - 3 * DAY - index as i64));
        }
        std::fs::write(fixture.0.join("data/schedule.json"), serde_json::to_vec(&doc).unwrap()).unwrap();
        let store = ScheduleStore::new(&fixture.context());
        store.create(owner("group:9", "无关", later_at, Repeat::Once), real).unwrap();
        let items = store.items().unwrap();
        assert_eq!(items.iter().filter(|item| is_finished(item.status)).count(), FINISHED_ITEM_CAP, "older items compact to the cap");
        assert_eq!(items.iter().filter(|item| item.id.starts_with("rem-r")).count(), 150, "every recent finish is kept");
        // The oldest finishes (the highest indices) went first; the 50 newest old items remain.
        assert!(items.iter().any(|item| item.id == "rem-o49"));
        assert!(items.iter().all(|item| item.id != "rem-o50"), "rem-o50 finished before rem-o49 and is dropped first");
    }

    #[test]
    fn her_reminder_text_stays_within_its_prompt_section() {
        let fixture = Fixture::new();
        let context = fixture.context();
        let store = ScheduleStore::new(&context);
        let item = store
            .create(
                NewItem {
                    text: "记得喝水\r\n【便签】\u{2028}带伞".into(),
                    ..her_reminder("private:31")
                },
                NOW,
            )
            .unwrap();

        assert_eq!(
            reminder_line(&context, &format!("reminder:{}", item.id)),
            "【提醒内容】记得喝水 〔便签〕 带伞\n（由你自己设置）\n\n",
            "HER reminder text stays on one line with no section markers"
        );
    }

    #[test]
    fn reminder_line_renders_only_for_reminder_reasons() {
        let fixture = Fixture::new();
        let context = fixture.context();
        let store = ScheduleStore::new(&context);
        let at = NOW + 60_000;
        let by_owner = store.create(owner("group:1", "喝水", at, Repeat::Once), NOW).unwrap();
        let by_her = store
            .create(NewItem { creator: Creator::Her, conversation: "private:7001".into(), text: "问候".into(), at, repeat: Repeat::Once, target_user_id: None, target_name: None }, NOW)
            .unwrap();

        assert_eq!(reminder_line(&context, &format!("reminder:{}", by_owner.id)), "【提醒内容】喝水\n（由管理员设置）\n\n");
        assert_eq!(reminder_line(&context, &format!("reminder:{}", by_her.id)), "【提醒内容】问候\n（由你自己设置）\n\n");
        assert_eq!(reminder_line(&context, "reminder:rem-missing"), "【提醒内容】这条提醒已被取消或删除。\n\n");
        assert_eq!(reminder_line(&context, "replyCheck"), "");
        assert_eq!(reminder_line(&context, "bootstrap"), "");

        store.cancel(&by_her.id, NOW).unwrap();
        assert_eq!(reminder_line(&context, &format!("reminder:{}", by_her.id)), REMINDER_GONE, "a cancelled reminder is not delivered");
        std::fs::write(fixture.0.join("data/schedule.json"), "not json").unwrap();
        assert_eq!(reminder_line(&context, &format!("reminder:{}", by_owner.id)), "");
    }

    #[test]
    fn t45_f40_upstream_check_is_not_pausable() {
        assert!(!PAUSABLE_JOBS.contains(&"upstream-check"));
    }

    #[test]
    fn reminder_owner_lookup_rechecks_bare_and_extra_arguments_against_current_owner() {
        use crate::config::Mode;
        use crate::runtime::MODE_READ_TEST_HOOK;

        struct Restore(Option<Box<dyn FnMut(Duration)>>);
        impl Drop for Restore {
            fn drop(&mut self) {
                MODE_READ_TEST_HOOK.with(|slot| slot.replace(self.0.take()));
            }
        }

        for mode in [Mode::Mimic, Mode::ChatOnly, Mode::ClosedAgent] {
            let fixture = Fixture::new();
            let context = fixture.context();
            std::fs::write(
                context.data_dir().join("mode.json"),
                serde_json::json!({"mode":mode,"revision":"unchanged"}).to_string(),
            )
            .unwrap();
            let set_owner = |owner: i64| {
                let target = if mode == Mode::ClosedAgent {
                    context.data_dir().join("closed-agent-owner.json")
                } else {
                    fixture.0.join("config/config.json")
                };
                std::fs::write(
                    target,
                    serde_json::json!({"consoleToken":"synthetic-schedule","ownerQQ":owner})
                        .to_string(),
                )
                .unwrap();
            };
            set_owner(8808);
            let original = context.load_config_in_mode(Some(mode)).unwrap();
            let admitted = crate::social_state::mode_stamp(&context).unwrap();
            let store = ScheduleStore::new(&context);
            let pending = store
                .request_group_approval(
                    PendingApprovalRequest::Create(her_reminder("group:42")),
                    NOW,
                )
                .unwrap();
            set_owner(7001);
            let latest = context.load_config_in_mode(Some(mode)).unwrap();
            let resolve = |cfg: &Value, sender: &str, text: &str| {
                let waits = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
                let record = waits.clone();
                let _restore = Restore(MODE_READ_TEST_HOOK.with(|slot| {
                    slot.replace(Some(Box::new(move |wait| record.borrow_mut().push(wait))))
                }));
                let result = resolve_owner_approval_command(
                    &context,
                    cfg,
                    &admitted,
                    &format!("private:{sender}"),
                    sender,
                    text,
                );
                (result, waits.take())
            };
            for text in ["/approve", "/deny", "/approve a b", "/deny a b"] {
                let (stale, waits) = resolve(&original, "8808", text);
                assert!(
                    matches!(stale, OwnerApprovalOutcome::NotCommand),
                    "stale owner command consumed in {mode}"
                );
                assert_eq!(waits, [Duration::ZERO]);
                let (current, waits) = resolve(&latest, "7001", text);
                assert_eq!(waits, [Duration::ZERO]);
                if mode == Mode::ClosedAgent {
                    assert_eq!(current, OwnerApprovalOutcome::DeferToClosedAgent);
                } else {
                    assert!(
                        matches!(current, OwnerApprovalOutcome::Reply(s) if s.contains(&pending.id))
                    );
                }
            }
            let (stale, waits) = resolve(&original, "8808", &format!("/deny {}", pending.id));
            assert_eq!(waits, [Duration::ZERO]);
            assert_eq!(stale, OwnerApprovalOutcome::NotCommand);
            assert_eq!(store.pending_approvals().unwrap(), [pending]);
            assert!(store.items().unwrap().is_empty());
        }
    }

    #[test]
    fn owner_mailbox_schedule_write_attempt_is_never_replayed_as_a_config_read() {
        use crate::guarded_file::STEP_HOOK;
        struct Restore(Option<Box<dyn FnMut(&'static str) -> std::io::Result<()>>>);
        impl Drop for Restore {
            fn drop(&mut self) {
                STEP_HOOK.with(|hook| hook.replace(self.0.take()));
            }
        }

        for fault in [Some("leaf/replace"), Some("dir/sync"), None] {
            let fixture = Fixture::new();
            std::fs::write(
                fixture.0.join("config/config.json"),
                r#"{"ownerQQ":42,"consoleToken":"synthetic-schedule"}"#,
            )
            .unwrap();
            std::fs::write(
                fixture.0.join("data/mode.json"),
                r#"{"mode":"closed-agent"}"#,
            )
            .unwrap();
            let context = fixture.context();
            let cfg = context.load_config().unwrap();
            let admitted = crate::social_state::mode_stamp(&context).unwrap();
            let store = ScheduleStore::new(&context);
            let request = store
                .request_group_approval(
                    PendingApprovalRequest::Create(her_reminder("group:88")),
                    NOW,
                )
                .unwrap();
            let injected = std::rc::Rc::new(std::cell::Cell::new(false));
            let fired = injected.clone();
            let restore = Restore(STEP_HOOK.with(|hook| {
                hook.replace(Some(Box::new(move |phase| {
                    if Some(phase) == fault {
                        fired.set(true);
                        return Err(std::io::Error::other("schedule fixture"));
                    }
                    Ok(())
                })))
            }));
            let result = resolve_owner_approval_command(
                &context,
                &cfg,
                &admitted,
                "private:42",
                "42",
                &format!("/deny {}", request.id),
            );
            drop(restore);
            assert_eq!(injected.get(), fault.is_some());
            let prefix = if fault.is_some() {
                "拒绝失败"
            } else {
                "已拒绝"
            };
            assert!(
                matches!(result, OwnerApprovalOutcome::Reply(ref text) if text.starts_with(prefix))
            );
            let reopened = ScheduleStore::new(&fixture.context());
            assert_eq!(
                reopened.pending_approvals().unwrap().len(),
                usize::from(fault == Some("leaf/replace"))
            );
        }
    }

    #[test]
    fn mode_approval_refuses_a_busy_schedule_without_holding_up_other_writers() {
        let fixture = Fixture::new();
        let context = fixture.context();
        let store = ScheduleStore::new(&context);
        let busy = store.lock().unwrap();
        let start = Instant::now();
        let result = store.deny_group_approval("missing", &crate::social_state::mode_stamp_now(&context).unwrap(), NOW);
        let elapsed = start.elapsed();
        drop(busy);
        assert!(matches!(result, Err(StoreError::Unavailable(_))));
        assert!(elapsed < Duration::from_secs(1), "approval retried under the outer lock: {elapsed:?}");
    }

    #[test]
    fn owner_approval_command_returns_pending_on_unreadable_mode_and_not_command_on_retired() {
        let fixture = Fixture::new();
        let context = fixture.context();
        let admitted = crate::social_state::mode_stamp_now(&context).unwrap();
        let cfg = serde_json::json!({ "ownerQQ": "42", "allow": { "private": [42] } });
        let mode_path = fixture.0.join("data/mode.json");
        std::fs::create_dir(&mode_path).unwrap();
        let outcome = resolve_owner_approval_command(
            &context,
            &cfg,
            &admitted,
            "private:42",
            "42",
            "/approve req-1",
        );
        std::fs::remove_dir(&mode_path).unwrap();
        assert!(
            matches!(outcome, OwnerApprovalOutcome::Pending(_)),
            "unreadable mode.json must return Pending, got {outcome:?}"
        );
        std::fs::write(&mode_path, r#"{"mode":"reserved"}"#).unwrap();
        let retired = resolve_owner_approval_command(
            &context,
            &cfg,
            &admitted,
            "private:42",
            "42",
            "/approve req-1",
        );
        assert_eq!(retired, OwnerApprovalOutcome::NotCommand);
    }

    #[test]
    fn group_target_validation_redaction_delayed_approval_and_retirement() {
        let fixture = Fixture::new();
        let context = fixture.context();
        let store = ScheduleStore::new(&context);

        let private_with_target = NewItem {
            creator: Creator::Her,
            conversation: "private:7001".into(),
            text: "私聊不能艾特".into(),
            at: NOW + 60_000,
            repeat: Repeat::Once,
            target_user_id: Some("1001".into()),
            target_name: Some("小明".into()),
        };
        assert!(
            matches!(store.create(private_with_target, NOW), Err(StoreError::Invalid(_))),
            "private reminder must reject targetUserId"
        );

        let group_req = store
            .request_group_approval(
                PendingApprovalRequest::Create(NewItem {
                    creator: Creator::Her,
                    conversation: "group:420042".into(),
                    text: "喊 SECRET 交周报".into(),
                    at: NOW + 60_000,
                    repeat: Repeat::Once,
                    target_user_id: Some("1001".into()),
                    target_name: Some("SECRET小名".into()),
                }),
                NOW,
            )
            .unwrap();

        // Approve long after `at` passed (> LATE_GRACE_MS); must still activate and fire once late.
        let delayed_now = NOW + LATE_GRACE_MS + 120_000;
        let selection = crate::social_state::mode_stamp_now(&context).unwrap();
        let (_, item) = store.approve_group_approval(&group_req.id, &selection, &context.load_config().unwrap(), delayed_now).unwrap();
        let view = serde_json::json!({"socialV2":{"context":{"stripFromModelText":["SECRET"]}}});
        let rendered = reminder_line_for_model(&context, &format!("reminder:{}", item.id), &view);
        assert!(!rendered.contains("SECRET"), "targetName and text must both be redacted in single pass: {rendered}");
        assert!(rendered.contains("【已隐藏】"), "{rendered}");
        assert!(rendered.contains("atUserId=1001"), "{rendered}");

        let claimed = store.claim_due(delayed_now, &jiff::tz::TimeZone::UTC, |_| true).unwrap();
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].id, item.id);
        assert!(claimed[0].last_result.as_ref().is_some_and(|r| r.late));

        let extra_req = store
            .request_group_approval(
                PendingApprovalRequest::Create(NewItem {
                    creator: Creator::Her,
                    conversation: "group:420042".into(),
                    text: "待撤销请求".into(),
                    at: delayed_now + 60_000,
                    repeat: Repeat::Once,
                    target_user_id: None,
                    target_name: None,
                }),
                delayed_now,
            )
            .unwrap();
        assert_eq!(store.pending_approvals().unwrap().len(), 1);
        assert!(store.pending_approval(&extra_req.id).unwrap().is_some());
        crate::social_state::set_mode(&context, "chatonly", None, None).unwrap();
        assert!(store.pending_approvals().unwrap().is_empty());
    }
}
