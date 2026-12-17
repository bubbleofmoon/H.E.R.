//! Selected-runtime backup creation and verification.

use crate::runtime::{PathIntent, RuntimeArea, RuntimeContext};
use crate::task_runs::{Finish, LogStream, RunHandle};
use crate::tasks::{TaskDef, TaskId};
use rusqlite::{
    backup::{Backup, StepResult},
    Connection, OpenFlags,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use zip::{write::SimpleFileOptions, ZipArchive, ZipWriter};

pub(crate) const MAX_MANIFEST_BYTES: u64 = 4 * 1024 * 1024;
pub(crate) const MAX_CONFIG_BYTES: u64 = 4 * 1024 * 1024;
pub(crate) const MAX_ARCHIVE_ENTRIES: usize = 8_192;
pub(crate) const MAX_TOTAL_ARCHIVE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

#[derive(Clone, Copy)]
struct ArchiveLimits {
    max_manifest_bytes: u64,
    max_config_bytes: u64,
    max_entries: usize,
    max_total_bytes: u64,
}

impl ArchiveLimits {
    const DEFAULT: Self = Self {
        max_manifest_bytes: MAX_MANIFEST_BYTES,
        max_config_bytes: MAX_CONFIG_BYTES,
        max_entries: MAX_ARCHIVE_ENTRIES,
        max_total_bytes: MAX_TOTAL_ARCHIVE_BYTES,
    };
}

type Check<'a> = &'a dyn Fn() -> Result<(), String>;

#[derive(Clone, Copy)]
enum Verification {
    FullBackup,
    MemoryBackup,
    AnyArchive,
    Restore { memory_only: bool },
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileDigest {
    pub size: u64,
    pub sha256: String,
}

/// Version 1 maps archive-relative payload paths to size and lowercase SHA-256.
/// The manifest itself is excluded from its file map.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub version: u32,
    pub files: BTreeMap<String, FileDigest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    memory_fingerprint: Option<MemoryFingerprint>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MemoryFingerprint {
    schema_sha256: String,
    table_rows: BTreeMap<String, i64>,
}

fn memory_fingerprint(db: &Connection, check: Check<'_>) -> Result<MemoryFingerprint, String> {
    let version: i64 = db
        .query_row("PRAGMA main.user_version", [], |row| row.get(0))
        .map_err(|e| e.to_string())?;
    let mut statement = db
        .prepare("SELECT type, name, tbl_name, sql FROM main.sqlite_schema ORDER BY type, name")
        .map_err(|e| e.to_string())?;
    let entries = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })
        .map_err(|e| e.to_string())?;
    let mut schema = Sha256::new();
    schema.update(version.to_le_bytes());
    let mut table_rows = BTreeMap::new();
    for entry in entries {
        check()?;
        let entry = entry.map_err(|e| e.to_string())?;
        schema.update(serde_json::to_vec(&entry).map_err(|e| e.to_string())?);
        schema.update(b"\n");
        let (kind, name, _, _) = entry;
        if kind == "table" {
            let quoted = name.replace('"', "\"\"");
            let count = db
                .query_row(&format!("SELECT COUNT(*) FROM main.\"{quoted}\""), [], |row| {
                    row.get(0)
                })
                .map_err(|e| e.to_string())?;
            table_rows.insert(name, count);
        }
    }
    check()?;
    Ok(MemoryFingerprint {
        schema_sha256: format!("{:x}", schema.finalize()),
        table_rows,
    })
}

/// Backup policy read afresh for each run.
pub struct Settings {
    pub destination: PathBuf,
    pub keep_days: u64,
    pub include_state: bool,
    pub dir: Option<String>,
    pub time: String,
}

impl Settings {
    pub fn from_config(runtime: &Path, config: &serde_json::Value) -> Result<Self, String> {
        let backup = crate::config::backup_config(config)?;
        let configured = match &backup["dir"] {
            serde_json::Value::Null => PathBuf::from("backups"),
            serde_json::Value::String(value) => PathBuf::from(value),
            _ => return Err("backup.dir must be a path string".into()),
        };
        let destination = crate::install_root::InstallRoot::configured()?
            .backup_destination(runtime, &configured)?;
        Ok(Self {
            destination,
            keep_days: backup["keepDays"]
                .as_u64()
                .expect("validated retention days"),
            include_state: backup["includeState"]
                .as_bool()
                .expect("validated state setting"),
            dir: backup["dir"].as_str().map(str::to_owned),
            time: backup["time"]
                .as_str()
                .expect("validated daily time")
                .to_owned(),
        })
    }

    /// Settings for a console save or a backup run: the lexical checks of `from_config`
    /// plus resolution of existing local aliases of the destination.
    pub fn from_config_resolved(runtime: &Path, config: &serde_json::Value) -> Result<Self, String> {
        let settings = Self::from_config(runtime, config)?;
        crate::install_root::InstallRoot::configured()?
            .check_resolved_backup_destination(&settings.destination)?;
        Ok(settings)
    }

    pub fn view(&self) -> Result<serde_json::Value, String> {
        Ok(serde_json::json!({
            "dir": self.dir.as_deref(), "keepDays": self.keep_days,
            "time": self.time, "includeState": self.include_state,
            "resolvedDir": crate::subprocess::external_path(&self.destination)?,
        }))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(default)]
struct NoticeState {
    version: u32,
    schedule: Option<String>,
    active_since: i64,
    checked_through: Option<i64>,
    seen: BTreeMap<String, i64>,
}

impl Default for NoticeState {
    fn default() -> Self {
        Self {
            version: 1,
            schedule: None,
            active_since: 0,
            checked_through: None,
            seen: BTreeMap::new(),
        }
    }
}

const NOTICE_STATE: &str = "backup-notices.json";

type Notice = (String, String);

#[derive(Default)]
struct TaskNotices {
    failures: Vec<Notice>,
    missed: Vec<Notice>,
}

fn claim_notice(
    state: &mut NoticeState,
    now: i64,
    key: String,
    text: String,
    out: &mut Vec<Notice>,
) {
    if !state.seen.contains_key(&key) {
        state.seen.insert(key.clone(), now);
        out.push((key, text));
    }
}

/// Claims are synced before sending; unknown send outcomes are never retried.
fn update_notices<T>(
    context: &RuntimeContext,
    state_file: &str,
    update: impl FnOnce(&mut NoticeState) -> Result<T, String>,
) -> Result<T, String> {
    let started = Instant::now();
    let _gate = loop {
        match context.open_locked_file(RuntimeArea::Data, "locks/backup-notices.lock") {
            Ok(file) => break file,
            Err(error)
                if error == "runtime file is already locked"
                    && started.elapsed() < Duration::from_secs(1) =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return Err(error),
        }
    };
    let mut state: NoticeState = match context
        .read_optional_text(RuntimeArea::Data, state_file)
        .map_err(str::to_owned)?
    {
        None => NoticeState::default(),
        Some(text) => {
            serde_json::from_str(&text).map_err(|e| format!("backup notices invalid: {e}"))?
        }
    };
    if state.version != 1 {
        return Err("backup notices version unsupported".into());
    }
    let notices = update(&mut state)?;
    context.write_atomic(
        RuntimeArea::Data,
        state_file,
        &serde_json::to_vec(&state).map_err(|e| e.to_string())?,
    )?;
    Ok(notices)
}

fn send_notices(
    context: &RuntimeContext,
    config: &serde_json::Value,
    notices: Result<Vec<Notice>, String>,
) {
    match notices {
        Ok(notices) => {
            for (key, text) in notices {
                crate::admin_alert::notify_notice(context, config, &text, &key);
            }
        }
        Err(error) => crate::safe_eprintln!("[backup] administrator notice unavailable: {error}"),
    }
}

pub fn notify_failure(
    context: &RuntimeContext,
    config: &serde_json::Value,
    run_id: &str,
    reason: &str,
) {
    let now = crate::parity_clock::now_ms();
    let notices = update_notices(context, NOTICE_STATE, |state| {
        let mut notices = Vec::new();
        claim_notice(
            state,
            now,
            format!("backup-failed-{run_id}"),
            format!("Backup failed ({run_id}): {reason}"),
            &mut notices,
        );
        Ok(notices)
    });
    send_notices(context, config, notices);
}

/// Observe retained full backup failures and elapsed backup slots without catch-up execution.
/// A minute's grace allows the scheduler to claim a due slot before it is called missed.
pub fn monitor_notices(
    context: &RuntimeContext,
    config: &serde_json::Value,
    store: &crate::task_runs::TaskStore,
    now: i64,
) -> Result<(), String> {
    monitor_notices_with(context, config, store, now, |key, text| {
        crate::admin_alert::notify_notice(context, config, text, key);
    })
}

fn monitor_notices_with(
    context: &RuntimeContext,
    config: &serde_json::Value,
    store: &crate::task_runs::TaskStore,
    now: i64,
    mut send: impl FnMut(&str, &str),
) -> Result<(), String> {
    // An unreadable pause store is not an observed schedule change.
    let paused = crate::schedule::ScheduleStore::new(context).paused_jobs();
    let paused = paused.map_err(|error| error.message())?;
    let mut result = Ok(());
    let mut missed = Vec::new();
    let mut failures = Vec::new();
    for task in [
        TaskId::Backup,
        TaskId::MemoryBackup,
        TaskId::MemoryRestoreTest,
    ] {
        match monitor_task_notices(context, config, store, now, task, &paused) {
            Ok(notices) => {
                if !notices.missed.is_empty() {
                    missed.push(notices.missed);
                }
                failures.extend(notices.failures);
            }
            Err(error) => result = Err(error),
        }
    }
    send_missed_notices(&missed, &mut send);
    for (key, text) in failures {
        send(&key, &text);
    }
    result
}

fn send_missed_notices(missed: &[Vec<Notice>], send: &mut impl FnMut(&str, &str)) {
    let [first_group, rest @ ..] = missed else {
        return;
    };
    if let ([(key, text)], []) = (first_group.as_slice(), rest) {
        send(key, text);
        return;
    }

    // Summarize each job within one alert so a long outage cannot spend the
    // notice budget on one job before any of the other jobs are mentioned.
    let mut key = String::from("backup-missed-slots");
    let mut body = Vec::new();
    for group in missed {
        let (_, first) = &group[0];
        let (last_key, last) = &group[group.len() - 1];
        key.push('-');
        key.push_str(last_key);
        if group.len() == 1 {
            body.push(first.clone());
        } else {
            body.push(format!(
                "{} missed slots. First: {first} Last: {last}",
                group.len()
            ));
        }
    }
    send(&key, &body.join("\n"));
}

fn monitor_task_notices(
    context: &RuntimeContext,
    config: &serde_json::Value,
    store: &crate::task_runs::TaskStore,
    now: i64,
    task: TaskId,
    paused: &[String],
) -> Result<TaskNotices, String> {
    use crate::task_runs::{RunQuery, RunSource, RunState, SlotObservation};
    use crate::tasks::{self, Due, Schedule};

    let name = task.as_str();
    let def = tasks::task_def(task);
    let full = task == TaskId::Backup;
    let schedule = tasks::configured_schedule(def, config);
    let on = crate::supervisor::enabled(config, def) && !paused.iter().any(|job| job == name);
    let (time, cadence) = match schedule {
        Schedule::Daily { hour, minute } => (format!("{hour:02}:{minute:02}"), "daily"),
        Schedule::Monthly { hour, minute } => (format!("{hour:02}:{minute:02}"), "monthly"),
        _ => return Err(format!("unexpected backup schedule for {name}")),
    };
    let zone = crate::local_time::configured_zone(config);
    let zone_name = crate::local_time::stable_zone_name(&zone);
    let signature = format!("\"{time}\":{on}:{zone_name}");
    let state_file = format!("{name}-notices.json");
    update_notices(context, &state_file, |state| {
        // The first observation and every time/enabled change start now: neither older
        // history nor slots before this moment (e.g. a time already past) are alerted.
        if state.schedule.as_deref() != Some(signature.as_str()) {
            state.schedule = Some(signature);
            state.active_since = now;
            state.checked_through = Some(now);
        }
        let mut notices = TaskNotices::default();
        let mut runs = Vec::new();
        // The other jobs report ordinary execution failures through the task executor.
        if full {
            // Read history inside the notice gate: pruning a stale snapshot must
            // never erase a failure claim concurrently saved by another process.
            let mut before = None;
            loop {
                let page = store.list(&RunQuery {
                    task: Some("backup".into()),
                    before,
                    limit: Some(200),
                })?;
                before = page.next_before;
                runs.extend(page.runs);
                if before.is_none() {
                    break;
                }
            }
            let retained: BTreeSet<_> = runs
                .iter()
                .map(|run| format!("backup-failed-{}", run.run_id))
                .collect();
            // Failed-run keys need live only as long as their retained task history.
            state
                .seen
                .retain(|key, _| !key.starts_with("backup-failed-") || retained.contains(key));
            for run in &runs {
                if run.ended_at.unwrap_or(run.queued_at) < state.active_since {
                    continue;
                }
                if matches!(run.state, RunState::Failed | RunState::Unknown)
                    || (run.source == RunSource::Scheduled && run.state == RunState::Cancelled)
                {
                    claim_notice(
                        state,
                        now,
                        format!("backup-failed-{}", run.run_id),
                        format!(
                            "Backup failed ({}): {}",
                            run.run_id,
                            run.reason.as_deref().unwrap_or("result unknown")
                        ),
                        &mut notices.failures,
                    );
                }
            }
        }
        let title = match task {
            TaskId::MemoryBackup => "Memory backup",
            TaskId::MemoryRestoreTest => "Memory restore test",
            _ => "Backup",
        };
        if on {
            let mut after = state
                .checked_through
                .unwrap_or(state.active_since.saturating_sub(1));
            while let Some(slot) = tasks::next_due(schedule, after, &zone)
                .filter(|slot| *slot <= now.saturating_sub(60_000))
            {
                let missed = if full {
                    let next_slot = tasks::next_due(schedule, slot, &zone);
                    !runs.iter().any(|run| {
                        run.source == RunSource::Scheduled
                            && run.queued_at >= slot
                            && next_slot.is_none_or(|next| run.queued_at < next)
                    })
                } else {
                    match store.record_missed(Due { task, slot })? {
                        SlotObservation::AwaitingStart => break,
                        SlotObservation::Covered => false,
                        SlotObservation::Missed => true,
                    }
                };
                if missed {
                    claim_notice(
                        state,
                        now,
                        format!("{name}-missed-{slot}"),
                        format!(
                            "{title} missed its {cadence} slot at {} UTC (local {} {}).",
                            archive_stem(slot).trim_start_matches("qqbot-"),
                            time,
                            crate::local_time::label(&crate::local_time::at(slot, &zone)),
                        ),
                        &mut notices.missed,
                    );
                }
                state.checked_through = Some(slot);
                after = slot;
            }
        }
        Ok(notices)
    })
}

fn ensure_destination(path: &Path) -> Result<(), String> {
    inspect_destination(path, true).map(|_| ())
}

fn inspect_destination(path: &Path, create: bool) -> Result<bool, String> {
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component.as_os_str());
        // A verbatim drive prefix (\\?\C:) is not an openable directory until its root separator.
        if matches!(component, std::path::Component::Prefix(_)) || !current.has_root() {
            continue;
        }
        match fs::symlink_metadata(&current) {
            Ok(metadata) if !crate::guarded_file::is_link(&metadata) && metadata.is_dir() => {}
            Ok(_) => return Err("backup destination is redirected or is not a directory".into()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if !create {
                    return Ok(false);
                }
                match fs::create_dir(&current) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(error) => {
                        return Err(format!("backup destination unavailable: {}", error.kind()))
                    }
                }
                let metadata = fs::symlink_metadata(&current).map_err(|e| e.to_string())?;
                if crate::guarded_file::is_link(&metadata) || !metadata.is_dir() {
                    return Err("backup destination is redirected".into());
                }
            }
            Err(error) => return Err(format!("backup destination unavailable: {}", error.kind())),
        }
    }
    Ok(true)
}

const DESTINATION_LOCK: &str = ".her-backup.lock";

/// Keep this inode in place: unlinking a stale lock can split simultaneous waiters
/// across different files. The OS lock is authoritative, including after a crash.
/// The identity marker detects dead/reused owners without using file age.
struct DestinationLock(File);
impl DestinationLock {
    fn acquire(destination: &Path, check: Check<'_>) -> Result<Self, String> {
        use crate::lifecycle::{check_identity, current_identity, Liveness, ProcessIdentity};
        let path = destination.join(DESTINATION_LOCK);
        let identity = current_identity()?;
        let started = Instant::now();
        loop {
            check()?;
            if started.elapsed() >= Duration::from_secs(30) {
                return Err("backup destination lock timed out".into());
            }
            ensure_destination(destination)?;
            let mut file = crate::guarded_file::open_gate(&path, crate::guarded_file::Gate::Create).map_err(|error| match error {
                crate::guarded_file::GateError::Open(error) => format!("backup lock unavailable: {}", error.kind()),
                _ => "backup destination lock is redirected or invalid".to_string(),
            })?;
            match file.try_lock() {
                Err(std::fs::TryLockError::WouldBlock) => {
                    std::thread::sleep(Duration::from_millis(20));
                    continue;
                }
                Err(error) => return Err(format!("backup destination lock failed: {error}")),
                Ok(()) => {}
            }
            if crate::guarded_file::file_link_count(&file).ok() != Some(1) {
                return Err("backup destination lock is redirected or invalid".to_string());
            }
            let mut marker = Vec::new();
            (&mut file)
                .take(4097)
                .read_to_end(&mut marker)
                .map_err(|e| e.to_string())?;
            if let Ok(owner) = serde_json::from_slice::<ProcessIdentity>(&marker) {
                match check_identity(&owner) {
                    Liveness::Matches => {
                        // A still-live marker is never displaced merely because it is old.
                        drop(file);
                        std::thread::sleep(Duration::from_millis(20));
                        continue;
                    }
                    Liveness::Unknown(_) => {
                        return Err("backup lock owner identity unavailable".into())
                    }
                    Liveness::Gone | Liveness::Mismatch(_) => {}
                }
            }
            // Empty/partial markers can remain after a crash during publication. It is
            // safe to repair them only while holding this same persistent OS lock.
            let mut guard = Self(file);
            guard.0.set_len(0).map_err(|e| e.to_string())?;
            guard
                .0
                .seek(SeekFrom::Start(0))
                .map_err(|e| e.to_string())?;
            serde_json::to_writer(&mut guard.0, &identity).map_err(|e| e.to_string())?;
            guard.0.sync_all().map_err(|e| e.to_string())?;
            return Ok(guard);
        }
    }
}
impl Drop for DestinationLock {
    fn drop(&mut self) {
        // Clear the marker while still locked; close releases the OS lock.
        let _ = self.0.set_len(0);
        let _ = self.0.sync_all();
    }
}

fn publish(candidate: &Path, destination: &Path, check: Check<'_>) -> Result<PathBuf, String> {
    let stem = archive_stem(crate::parity_clock::now_ms());
    for collision in 0u64.. {
        check()?;
        let name = if collision == 0 {
            format!("{stem}.zip")
        } else {
            format!("{stem}-{collision}.zip")
        };
        let target = destination.join(name);
        let mut output = match crate::guarded_fs::create_protected_file(
            &target,
            crate::guarded_fs::AclPolicy::OwnerOnly,
        ) {
            Ok(file) => file,
            Err(error)
                if error.kind() == std::io::ErrorKind::AlreadyExists
                    || fs::symlink_metadata(&target).is_ok() =>
            {
                continue
            }
            Err(error) => return Err(format!("backup publication failed: {}", error.kind())),
        };
        // create_new is supported on SMB too; a check-then-rename can overwrite on Unix.
        let result = (|| {
            let mut input = File::open(candidate).map_err(|e| e.to_string())?;
            let mut buffer = [0u8; 64 * 1024];
            loop {
                check()?;
                let count = input.read(&mut buffer).map_err(|e| e.to_string())?;
                if count == 0 {
                    break;
                }
                output
                    .write_all(&buffer[..count])
                    .map_err(|e| e.to_string())?;
            }
            output.sync_all().map_err(|e| e.to_string())
        })();
        drop(output);
        if let Err(error) = result {
            let _ = fs::remove_file(&target);
            return Err(error);
        }
        return Ok(target);
    }
    Err("backup archive names exhausted".into())
}

fn unix_ms(at: std::time::SystemTime) -> i64 {
    match at.duration_since(std::time::UNIX_EPOCH) {
        Ok(age) => age.as_millis().min(i64::MAX as u128) as i64,
        Err(age) => -(age.duration().as_millis().min(i64::MAX as u128) as i64),
    }
}

fn archive_files(
    destination: &Path,
    check: Check<'_>,
) -> Result<Vec<(std::time::SystemTime, PathBuf, u64)>, String> {
    let pattern = regex::Regex::new(
        r"^qqbot-[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}-[0-9]{2}-[0-9]{2}(?:-[0-9]+)?\.zip$",
    )
    .expect("fixed backup name pattern");
    let mut archives = Vec::new();
    for entry in fs::read_dir(destination).map_err(|e| e.to_string())? {
        check()?;
        let entry = entry.map_err(|e| e.to_string())?;
        if !pattern.is_match(&entry.file_name().to_string_lossy()) {
            continue;
        }
        let metadata = fs::symlink_metadata(entry.path()).map_err(|e| e.to_string())?;
        if !metadata.is_file() || crate::guarded_file::is_link(&metadata) {
            continue;
        }
        archives.push((
            metadata.modified().map_err(|e| e.to_string())?,
            entry.path(),
            metadata.len(),
        ));
    }
    archives.sort_by(|a, b| b.cmp(a));
    Ok(archives)
}

#[derive(Serialize)]
pub struct ArchiveView {
    name: String,
    time: i64,
    size: u64,
    result: &'static str,
}

/// Published regular HER archives with their verification result. Results are cached for
/// the process per unchanged archive, and a list stays within `LIST_BUDGET`.
pub fn list(destination: &Path, check: Check<'_>) -> Result<Vec<ArchiveView>, String> {
    list_with(destination, check, LIST_BUDGET, &verify_file)
}

/// A list stops starting verifications after this; the rest are reported "pending".
const LIST_BUDGET: Duration = Duration::from_secs(3);
const LIST_DEADLINE: &str = "backup list deadline reached";
type Verifier<'a> = &'a dyn Fn(File, Check<'_>) -> Result<Manifest, String>;
/// Destination, file name, size and modification time of an archive whose result is known.
type ListKey = (PathBuf, String, u64, i64);

fn list_cache() -> &'static std::sync::Mutex<std::collections::HashMap<ListKey, &'static str>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<ListKey, &'static str>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn list_with(
    destination: &Path,
    check: Check<'_>,
    budget: Duration,
    verify: Verifier<'_>,
) -> Result<Vec<ArchiveView>, String> {
    if !inspect_destination(destination, false)? {
        return Ok(Vec::new());
    }
    let started = Instant::now();
    let bounded = || {
        check()?;
        if started.elapsed() >= budget {
            return Err(LIST_DEADLINE.to_string());
        }
        Ok(())
    };
    // A destination still busy at the deadline is listed without its lock; archives that
    // were not verified before are then reported pending.
    let candidates = match DestinationLock::acquire(destination, &bounded) {
        Ok(lock) => {
            let files = archive_files(destination, check);
            drop(lock);
            files?
        }
        Err(error) if error == LIST_DEADLINE => archive_files(destination, check)?,
        Err(error) => return Err(error),
    };
    let mut listed = BTreeSet::new();
    let mut result = Vec::new();
    for (modified, path, size) in candidates {
        check()?;
        let name = path
            .file_name()
            .expect("archive filename")
            .to_string_lossy()
            .into_owned();
        let key: ListKey = (destination.to_path_buf(), name, size, unix_ms(modified));
        let cached = list_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&key)
            .copied();
        let (key, status) = match cached {
            Some(status) => (key, status),
            None if started.elapsed() >= budget => (key, "pending"),
            None => match verify_listed(destination, &path, key.1.clone(), &bounded, check, verify)? {
                None => continue,
                Some((key, status)) if status == "pending" => (key, status),
                Some((key, status)) => {
                    list_cache()
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .insert(key.clone(), status);
                    (key, status)
                }
            },
        };
        result.push(ArchiveView {
            name: key.1.clone(),
            time: key.3,
            size: key.2,
            result: status,
        });
        listed.insert(key);
    }
    list_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .retain(|key, _| key.0 != destination || listed.contains(key));
    Ok(result)
}

/// Open one published archive under the publication lock and verify it from the open handle,
/// so hashing does not block the next backup. None: it vanished or is no longer a regular file.
fn verify_listed(
    destination: &Path,
    path: &Path,
    name: String,
    bounded: Check<'_>,
    check: Check<'_>,
    verify: Verifier<'_>,
) -> Result<Option<(ListKey, &'static str)>, String> {
    let (file, metadata) = {
        let _lock = match DestinationLock::acquire(destination, bounded) {
            Ok(lock) => lock,
            Err(error) if error == LIST_DEADLINE => {
                let metadata = match fs::symlink_metadata(path) {
                    Ok(metadata) if metadata.is_file() && !crate::guarded_file::is_link(&metadata) => metadata,
                    Ok(_) => return Ok(None),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                    Err(error) => return Err(error.to_string()),
                };
                let modified = unix_ms(metadata.modified().map_err(|e| e.to_string())?);
                let key = (destination.to_path_buf(), name, metadata.len(), modified);
                return Ok(Some((key, "pending")));
            }
            Err(error) => return Err(error),
        };
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.to_string()),
        };
        if !metadata.is_file() || crate::guarded_file::is_link(&metadata) {
            return Ok(None);
        }
        (File::open(path).map_err(|e| e.to_string())?, metadata)
    };
    let modified = unix_ms(metadata.modified().map_err(|e| e.to_string())?);
    let key = (destination.to_path_buf(), name, metadata.len(), modified);
    let status = match verify(file, bounded) {
        Ok(_) => "verified",
        Err(error) if error == LIST_DEADLINE => "pending",
        Err(error) if error == "backup manifest missing" => "unverified",
        Err(_) => {
            check()?;
            "failed"
        }
    };
    Ok(Some((key, status)))
}

fn prune(
    destination: &Path,
    latest: &Path,
    keep_days: u64,
    check: Check<'_>,
) -> Result<(), String> {
    let archives = archive_files(destination, check)?;
    let age = keep_days.saturating_mul(86_400_000).min(i64::MAX as u64) as i64;
    let cutoff = crate::parity_clock::now_ms().saturating_sub(age);
    for (_, path, _) in archives
        .into_iter()
        .filter(|(modified, path, _)| path != latest && unix_ms(*modified) < cutoff)
    {
        check()?;
        ensure_destination(destination)?;
        let metadata = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
        if !metadata.is_file() || crate::guarded_file::is_link(&metadata) {
            return Err("backup archive changed before pruning".into());
        }
        let pin_path = path.with_extension("zip.restore-until");
        let pinned = match fs::symlink_metadata(&pin_path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => return Err(format!("restore retention pin unavailable: {e}")),
            Ok(meta) if meta.is_file() && !crate::guarded_file::is_link(&meta) => {
                let until: i64 = fs::read_to_string(&pin_path).map_err(|e| e.to_string())?.trim().parse().map_err(|_| "restore retention pin invalid")?;
                until > crate::parity_clock::now_ms()
            }
            _ => return Err("restore retention pin redirected or invalid".into()),
        };
        if pinned { continue; }
        fs::remove_file(path).map_err(|e| format!("backup retention failed: {}", e.kind()))?;
        if pin_path.exists() { fs::remove_file(pin_path).map_err(|e| e.to_string())?; }
    }
    Ok(())
}

const SCRATCH_PREFIX: &str = ".her-backup-";
const SCRATCH_LOCK: &str = ".scratch.lock";

struct Scratch(PathBuf, Option<File>);
impl Scratch {
    fn new(parent: &Path) -> Result<Self, String> {
        let mut random = [0u8; 16];
        getrandom::getrandom(&mut random).map_err(|_| "backup randomness unavailable")?;
        let name = random
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        let dir = parent.join(format!("{SCRATCH_PREFIX}{name}"));
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)] { use std::os::unix::fs::DirBuilderExt; builder.mode(0o700); }
        builder.create(&dir).map_err(|e| format!("backup staging unavailable: {}", e.kind()))?;
        let mut scratch = Self(dir, None);
        crate::guarded_fs::restrict_path(&scratch.0, crate::guarded_fs::AclPolicy::OwnerOnly)
            .map_err(|_| "backup staging permissions unavailable".to_string())?;
        let lock_path = scratch.0.join(SCRATCH_LOCK);
        let lock_file = crate::guarded_file::open_gate(&lock_path, crate::guarded_file::Gate::Create)
            .map_err(|_| "backup staging lock unavailable".to_string())?;
        lock_file
            .try_lock()
            .map_err(|_| "backup staging lock unavailable".to_string())?;
        scratch.1 = Some(lock_file);
        Ok(scratch)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        self.1.take();
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn scratch_is_idle(dir: &Path) -> bool {
    let lock_path = dir.join(SCRATCH_LOCK);
    match fs::symlink_metadata(&lock_path) {
        Ok(meta) => {
            if !meta.is_file() || crate::guarded_file::is_link(&meta) {
                return false;
            }
            let Ok(file) = crate::guarded_file::open_gate(&lock_path, crate::guarded_file::Gate::Existing) else {
                return false;
            };
            if crate::guarded_file::file_link_count(&file).ok() != Some(1) {
                return false;
            }
            file.try_lock().is_ok()
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

fn remove_plain_dir_all(dir: &Path) -> std::io::Result<()> {
    let meta = fs::symlink_metadata(dir)?;
    if crate::guarded_file::is_link(&meta) || !meta.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "backup scratch entry is redirected or not a directory",
        ));
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let child_meta = fs::symlink_metadata(&path)?;
        if crate::guarded_file::is_link(&child_meta) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "backup scratch contains a link",
            ));
        }
        if child_meta.is_dir() {
            remove_plain_dir_all(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
    }
    fs::remove_dir(dir)
}

fn is_network_destination(path: &Path) -> bool {
    #[cfg(windows)]
    {
        matches!(
            path.components().next(),
            Some(std::path::Component::Prefix(prefix))
                if matches!(
                    prefix.kind(),
                    std::path::Prefix::UNC(..) | std::path::Prefix::VerbatimUNC(..)
                )
        )
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

/// Remove orphaned `.her-backup-*` scratch directories inside `destination` using plain-directory
/// and link checks without touching live holders, unrelated entries, or missing destinations.
pub(crate) fn sweep_stale_scratch_in(destination: &Path) -> usize {
    if !matches!(inspect_destination(destination, false), Ok(true)) {
        return 0;
    }
    let Ok(entries) = fs::read_dir(destination) else {
        return 0;
    };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let Some(suffix) = name.strip_prefix(SCRATCH_PREFIX) else {
            continue;
        };
        if suffix.is_empty() {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_dir() || crate::guarded_file::is_link(&meta) {
            continue;
        }
        if !scratch_is_idle(&path) {
            continue;
        }
        if remove_plain_dir_all(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Sweep orphaned `.her-backup-*` scratch directories across this runtime's memory-backup and
/// full-backup destinations without creating missing directories or contacting network shares.
pub(crate) fn sweep_stale_scratch(context: &RuntimeContext, cfg: &serde_json::Value) -> usize {
    let mut destinations = Vec::new();
    if let Ok(memory_dest) = memory_destination(context) {
        destinations.push(memory_dest);
    }
    if let Ok(settings) = Settings::from_config_resolved(context.runtime_root(), cfg) {
        if !is_network_destination(&settings.destination)
            && !destinations.iter().any(|existing| existing == &settings.destination)
        {
            destinations.push(settings.destination);
        }
    }
    let mut removed = 0usize;
    for destination in destinations {
        removed += sweep_stale_scratch_in(&destination);
    }
    removed
}

pub fn run(
    context: &RuntimeContext,
    task: &TaskDef,
    run: &mut RunHandle,
    cancel: &AtomicBool,
) -> Finish {
    let started = Instant::now();
    let check = || {
        if cancel.load(Ordering::SeqCst) {
            return Err("backup cancelled".into());
        }
        if started.elapsed() >= task.timeout {
            return Err("backup timed out".into());
        }
        if !matches!(crate::supervisor::desired(context), crate::lifecycle::Effective::Act { wants, .. } if wants.jobs)
        {
            return Err("background jobs are held".into());
        }
        Ok(())
    };
    let (result, message) = match task.id {
        TaskId::MemoryBackup => (
            create_memory_snapshot(context, run.view().queued_at, &check, run),
            "memory backup verified",
        ),
        TaskId::MemoryRestoreTest => (restore_test(context, &check), "memory restore verified"),
        _ => (create(context, &check), "backup verified"),
    };
    match result {
        Ok(path) => {
            run.log(
                LogStream::Meta,
                &format!(
                    "{message}: {}",
                    path.file_name().unwrap_or_default().to_string_lossy()
                ),
            );
            Finish::Succeeded
        }
        Err(reason) if cancel.load(Ordering::SeqCst) || reason == "background jobs are held" => {
            Finish::Cancelled { reason }
        }
        Err(reason) => Finish::Failed {
            exit_code: Some(1),
            reason,
        },
    }
}

const MEMORY_COPIES: usize = 14;

fn memory_destination(context: &RuntimeContext) -> Result<PathBuf, String> {
    let runtime = context.runtime_root();
    let destination = crate::install_root::InstallRoot::configured()?
        .backup_destination(runtime, Path::new("backups/memory"))?;
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;

        const DRIVE_FIXED: u32 = 3;
        let Some(Component::Prefix(prefix)) = destination.components().next() else {
            return Err("memory backups require a local fixed drive".into());
        };
        let (Prefix::Disk(drive) | Prefix::VerbatimDisk(drive)) = prefix.kind() else {
            return Err("memory backups require a local fixed drive".into());
        };
        let root = [u16::from(drive), u16::from(b':'), u16::from(b'\\'), 0];
        // SAFETY: root is a NUL-terminated drive root.
        if unsafe { GetDriveTypeW(root.as_ptr()) } != DRIVE_FIXED {
            return Err("memory backups require a local fixed drive".into());
        }
    }
    Ok(destination)
}

fn create_memory_snapshot(
    context: &RuntimeContext,
    at: i64,
    check: Check<'_>,
    run: &mut RunHandle,
) -> Result<PathBuf, String> {
    create_memory_snapshot_with(context, at, check, None, |warning| {
        run.log(LogStream::Meta, warning);
    })
}

/// Create a verified memory-only backup ZIP before running first-time memory migration.
pub(crate) fn create_pre_migration_memory_backup(
    context: &RuntimeContext,
    source: &crate::memory::InitialStoreIdentity,
    check: Check<'_>,
) -> Result<PathBuf, String> {
    create_memory_snapshot_with(
        context,
        crate::parity_clock::now_ms(),
        check,
        Some(source),
        |warning| {
            crate::safe_eprintln!("[backup] {warning}");
        },
    )
}

fn create_memory_snapshot_with(
    context: &RuntimeContext,
    at: i64,
    check: Check<'_>,
    migration_source: Option<&crate::memory::InitialStoreIdentity>,
    mut on_prune_warn: impl FnMut(&str),
) -> Result<PathBuf, String> {
    check()?;
    let destination = memory_destination(context)?;
    ensure_destination(&destination)?;
    let _ = sweep_stale_scratch_in(&destination);
    let scratch = Scratch::new(&destination)?;
    let database = scratch.0.join("memory.db");
    snapshot_memory_database(context, &database, migration_source, check)?;
    let snapshot_conn = Connection::open_with_flags(
        &database,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|e| e.to_string())?;
    if let Some(identity) = migration_source {
        identity.verify_backup_copy(&snapshot_conn)?;
    }
    let fingerprint = memory_fingerprint(&snapshot_conn, check)?;
    snapshot_conn.close().map_err(|(_, e)| e.to_string())?;
    let candidate = scratch.0.join("archive.zip");
    let file = crate::guarded_fs::create_protected_file(
        &candidate,
        crate::guarded_fs::AclPolicy::OwnerOnly,
    )
    .map_err(|e| e.to_string())?;
    let mut archive = ZipWriter::new(file);
    let mut manifest = Manifest {
        version: 1,
        files: BTreeMap::new(),
        memory_fingerprint: Some(fingerprint),
    };
    add(
        &mut archive,
        &mut manifest,
        "memory.db",
        File::open(database).map_err(|e| e.to_string())?,
        check,
    )?;
    finish_archive(archive, &manifest)?;
    let verification = Scratch::new(&scratch.0)?;
    verify_payload(
        File::open(&candidate).map_err(|e| e.to_string())?,
        check,
        Verification::MemoryBackup,
        &verification.0,
    )?;

    let _lock = DestinationLock::acquire(&destination, check)?;
    let target = publish_memory(
        &candidate,
        &destination,
        at,
        check,
        migration_source.map(|identity| (context, identity)),
    )?;
    if let Err(error) = prune_memory(&destination, &target, check) {
        let name = target.file_name().unwrap_or_default().to_string_lossy();
        on_prune_warn(&format!(
            "warning: memory backup {name} succeeded; retention could not finish: {error}"
        ));
    }
    Ok(target)
}

fn prune_memory(destination: &Path, target: &Path, check: Check<'_>) -> Result<(), String> {
    for (_, path, _) in archive_files(destination, check)?
        .into_iter()
        .filter(|(_, path, _)| path != target)
        .skip(MEMORY_COPIES - 1)
    {
        check()?;
        fs::remove_file(path).map_err(|e| e.kind().to_string())?;
    }
    Ok(())
}

fn publish_memory(
    candidate: &Path,
    destination: &Path,
    at: i64,
    check: Check<'_>,
    migration: Option<(&RuntimeContext, &crate::memory::InitialStoreIdentity)>,
) -> Result<PathBuf, String> {
    let stem = archive_stem(at);
    for collision in 0u64.. {
        check()?;
        let name = if collision == 0 {
            format!("{stem}.zip")
        } else {
            format!("{stem}-{collision}.zip")
        };
        let target = destination.join(name);
        let _restore = migration
            .map(|(context, identity)| identity.backup_publication_guard(context))
            .transpose()?;
        // Publish the synced file without exposing a partially copied archive or replacing a collision.
        match fs::hard_link(candidate, &target) {
            Ok(()) => return Ok(target),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(format!("memory backup publication failed: {}", error.kind())),
        }
    }
    Err("memory backup archive names exhausted".into())
}

fn restore_test(context: &RuntimeContext, check: Check<'_>) -> Result<PathBuf, String> {
    check()?;
    let destination = memory_destination(context)?;
    if !inspect_destination(&destination, false)? {
        return Err("no local memory backup to restore".into());
    }
    let _ = sweep_stale_scratch_in(&destination);
    let _lock = DestinationLock::acquire(&destination, check)?;
    let archive = archive_files(&destination, check)?
        .into_iter()
        .filter_map(|(_, path, _)| {
            let name = path.file_stem()?.to_str()?;
            // archive_files already checked the fixed-width ASCII timestamp and suffix shape.
            let (stamp, suffix) = name.split_at("qqbot-YYYY-MM-DDTHH-mm-ss".len());
            let collision = match suffix.strip_prefix('-') {
                Some(number) => number.parse::<u64>().ok()?,
                None => 0,
            };
            Some(((stamp.to_owned(), collision), path))
        })
        .max_by(|(a, _), (b, _)| a.cmp(b))
        .map(|(_, path)| path)
        .ok_or("no local memory backup to restore")?;
    let scratch = Scratch::new(&destination)?;
    for directory in ["config", "data", "resources"] {
        fs::create_dir(scratch.0.join(directory)).map_err(|e| e.to_string())?;
    }
    for (path, contents) in [
        ("config/config.json", r#"{"consoleToken":"memory-restore-test"}"#),
        ("data/social-v2.json", "{}"),
        ("dependencies.json", r#"{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#),
    ] {
        fs::write(scratch.0.join(path), contents).map_err(|e| e.to_string())?;
    }
    let runtime = RuntimeContext::from_root(&scratch.0)?;
    let file = File::open(&archive).map_err(|e| e.to_string())?;
    let verified = verify_payload(file, check, Verification::MemoryBackup, runtime.data_dir())?;
    let expected = verified
        .manifest
        .memory_fingerprint
        .ok_or("memory backup fingerprint missing")?;
    // Compare the restored bytes before the normal application open can migrate them.
    let restored = crate::memory::open_read_only_for_runtime(&runtime)?;
    if memory_fingerprint(&restored, check)? != expected {
        return Err("restored memory fingerprint mismatch".into());
    }
    drop(restored);
    let db = crate::memory::open_ready_for_runtime(&runtime)?;
    db.query_row("SELECT EXISTS(SELECT 1 FROM memory)", [], |row| {
        row.get::<_, bool>(0)
    })
    .map_err(|e| format!("restored memory is unreadable: {e}"))?;
    check()?;
    Ok(archive)
}

/// One selected-runtime snapshot, verified before publication and retention.
pub fn create(context: &RuntimeContext, check: Check<'_>) -> Result<PathBuf, String> {
    create_snapshot(context, check, None)
}

/// A complete rollback snapshot, protected from ordinary retention for seven days.
#[cfg(test)]
pub fn create_pre_restore(context: &RuntimeContext, check: Check<'_>) -> Result<PathBuf, String> {
    create_pre_restore_scoped(context, false, check)
}

/// A restore-scoped rollback snapshot (`memory.db`-only or full runtime), protected for seven days.
pub(crate) fn create_pre_restore_scoped(
    context: &RuntimeContext,
    memory_only: bool,
    check: Check<'_>,
) -> Result<PathBuf, String> {
    let scope = if memory_only {
        ArchiveScope::MemoryOnly
    } else {
        ArchiveScope::Full {
            include_state: true,
        }
    };
    create_snapshot(context, check, Some(scope))
}

/// Validate the pre-restore destination path before stopping owners without opening databases.
pub(crate) fn check_pre_restore_destination(context: &RuntimeContext, memory_only: bool) -> Result<(), String> {
    let root = context.runtime_root();
    let (_, raw) = snapshot_for_scope(context, memory_only)?;
    let settings = Settings::from_config_resolved(root, &raw)?;
    ensure_destination(&settings.destination)
}

/// Renew seven full days after restored health (or rollback restart), under the pruning gate.
pub fn protect_pre_restore(path: &Path, check: Check<'_>) -> Result<(), String> {
    let destination = path.parent().ok_or("pre-restore backup parent unavailable")?;
    ensure_destination(destination)?;
    let _lock = DestinationLock::acquire(destination, check)?;
    if !archive_files(destination, check)?.iter().any(|(_, candidate, _)| candidate == path) {
        return Err("pre-restore backup is no longer a regular HER archive".into());
    }
    let pin_path = path.with_extension("zip.restore-until");
    let metadata = fs::symlink_metadata(&pin_path).map_err(|e| e.to_string())?;
    if !metadata.is_file() || crate::guarded_file::is_link(&metadata) { return Err("restore retention pin redirected or invalid".into()); }
    let mut options = OpenOptions::new();
    options.write(true).truncate(true);
    #[cfg(unix)] { use std::os::unix::fs::OpenOptionsExt; options.custom_flags(libc::O_NOFOLLOW); }
    let mut pin = options.open(pin_path).map_err(|e| e.to_string())?;
    let until = crate::parity_clock::now_ms().saturating_add(7 * 86_400_000);
    pin.write_all(until.to_string().as_bytes()).and_then(|_| pin.sync_all()).map_err(|e| e.to_string())
}

fn optional_sqlite_path(
    context: &RuntimeContext,
    name: &str,
    unavailable_msg: &str,
) -> Result<PathBuf, String> {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let candidate = context
            .resolve_path(
                RuntimeArea::Data,
                &format!("{name}{suffix}"),
                PathIntent::ReadOptionalFile,
            )
            .map_err(|_| unavailable_msg)?;
        check_optional_single_link(&candidate, unavailable_msg)?;
    }
    context
        .resolve_path(RuntimeArea::Data, name, PathIntent::ReadOptionalFile)
        .map_err(str::to_owned)
}

/// Validate the optional conversation database and every sidecar SQLite may open.
/// ReadOptionalFile preserves runtimes that have never opened the harness.
pub(crate) fn conversation_db_path(context: &RuntimeContext) -> Result<PathBuf, String> {
    crate::harness::store::database_path(context, PathIntent::ReadOptionalFile)
        .map_err(|_| "selected conversation database is unavailable".to_owned())
}

fn check_optional_single_link(path: &Path, unavailable_msg: &str) -> Result<(), String> {
    match crate::guarded_file::open_no_follow_regular(path, true) {
        Ok(_) => Ok(()),
        Err(_) => Err(unavailable_msg.to_string()),
    }
}

/// Validate the optional evolution database and every sidecar SQLite may open,
/// including single-link checks matching `evolution_store::validate_db_and_sidecars`.
/// ReadOptionalFile preserves runtimes that have never created evolution state.
pub(crate) fn evolution_db_path(context: &RuntimeContext) -> Result<PathBuf, String> {
    optional_sqlite_path(
        context,
        "evolution.db",
        "selected evolution database is unavailable",
    )
}

fn is_transient_snapshot_error(error: &rusqlite::Error) -> bool {
    matches!(
        error.sqlite_error_code(),
        Some(
            rusqlite::ErrorCode::DatabaseBusy
                | rusqlite::ErrorCode::DatabaseLocked
                | rusqlite::ErrorCode::FileLockingProtocolFailed
        )
    )
}

const ONLINE_SNAPSHOT_DEADLINE: Duration = Duration::from_secs(30);
const ONLINE_SNAPSHOT_BUSY_TIMEOUT: Duration = Duration::from_millis(50);
const ONLINE_SNAPSHOT_PAGES_PER_STEP: i32 = 128;
const ONLINE_SNAPSHOT_INTER_STEP_YIELD: Duration = Duration::from_millis(2);
const ONLINE_SNAPSHOT_MAX_CONSECUTIVE_BUSY: u32 = 48;
const ONLINE_SNAPSHOT_BUSY_BASE_MS: u64 = 10;
const ONLINE_SNAPSHOT_BUSY_MAX_MS: u64 = 100;

fn online_snapshot_backoff(consecutive_busy: u32, remaining: Duration) -> Duration {
    let shift = consecutive_busy.saturating_sub(1).min(4);
    let ms = ONLINE_SNAPSHOT_BUSY_BASE_MS
        .saturating_mul(1u64 << shift)
        .min(ONLINE_SNAPSHOT_BUSY_MAX_MS);
    Duration::from_millis(ms).min(remaining)
}

#[cfg(test)]
thread_local! {
    static DURING_MEMORY_COPY: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn observe_memory_copy() {
    if let Some(action) = DURING_MEMORY_COPY.take() {
        action();
    }
}

/// Capture an offline input without letting SQLite recover, create or update sidecars there.
pub(crate) fn freeze_memory_source(root: &Path, target: &Path) -> Result<(), String> {
    let Some(files) = crate::memory::sqlite_files(root, "data", "memory.db")? else {
        return Ok(());
    };
    if files.rollback {
        return Err("shadow memory source has a pending rollback journal".into());
    }
    if !copy_verified_memory(root, &files, target, "shadow-memory", None, &|| Ok(()))? {
        return Err("shadow memory changed during capture".into());
    }
    Ok(())
}

/// Only the owner-private scratch copy may rebuild a settings WAL index.
/// The source tree is never opened by SQLite, even with a live writer.
pub(crate) fn with_offline_settings<T>(
    root: &Path,
    read: impl FnOnce(Option<&Connection>) -> Result<T, String>,
) -> Result<T, String> {
    let Some(files) = crate::memory::sqlite_files(root, "data", "settings.db")? else {
        return read(None);
    };
    if files.rollback {
        return Err("offline settings source has a pending rollback journal".into());
    }
    let temp = fs::canonicalize(std::env::temp_dir()).map_err(|_| "offline staging unavailable")?;
    crate::install_root::check_development_path(&temp)?;
    let source = fs::canonicalize(root).map_err(|_| "offline source unavailable")?;
    if temp.starts_with(source) {
        return Err("offline staging overlaps the source".into());
    }
    let scratch = Scratch::new(&temp)?;
    let private_db = stage_verified_sqlite(root, &files, &scratch, &|| Ok(()))?
        .ok_or("offline settings changed during capture")?;
    let db = Connection::open_with_flags(
        private_db,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| "cannot open offline settings copy")?;
    db.pragma_update(None, "query_only", true)
        .map_err(|_| "cannot protect offline settings copy")?;
    read(Some(&db))
}

/// A normal SQLite reader can create sidecars on a closed WAL database. Copy that
/// source as verified bytes instead. Existing live journals use SQLite's locking
/// and online backup protocol, including concurrent writer restart detection.
fn snapshot_memory_database(
    context: &RuntimeContext,
    target: &Path,
    migration: Option<&crate::memory::InitialStoreIdentity>,
    check: Check<'_>,
) -> Result<(), String> {
    let root = context.runtime_root();
    let started = Instant::now();
    let check = || {
        check()?;
        if started.elapsed() >= ONLINE_SNAPSHOT_DEADLINE {
            return Err("memory online backup timed out".into());
        }
        Ok(())
    };
    for attempt in 0..2 {
        if attempt != 0 {
            check()?;
            if let Some(identity) = migration {
                drop(identity.backup_publication_guard(context)?);
            }
        }
        let files = crate::memory::sqlite_files(root, "data", "memory.db")?
            .ok_or("missing memory database")?;
        let legacy = match migration {
            Some(crate::memory::InitialStoreIdentity::UntaggedLegacy { digest, .. }) => {
                Some(digest)
            }
            _ => None,
        };
        if files.rollback && migration.is_some() {
            return Err("migration source has a pending rollback journal".into());
        }
        // Migration must never reopen a replacement for SQLite recovery once
        // the admission lease has been released. Rebuild its WAL only on a copy.
        if migration.is_none() && (files.wal.is_some() || files.rollback) {
            return online_snapshot(
                crate::memory::open_read_only_for_runtime(context)?,
                target,
                "memory",
                &check,
            );
        }
        if copy_verified_memory(root, &files, target, "memory", legacy, &check)? {
            return Ok(());
        }
    }
    Err("memory database changed during snapshot".into())
}

fn copy_verified_memory(
    root: &Path,
    files: &crate::memory::SqliteFiles,
    target: &Path,
    label: &str,
    legacy: Option<&[u8; 32]>,
    check: Check<'_>,
) -> Result<bool, String> {
    let scratch = Scratch::new(target.parent().ok_or("missing snapshot directory")?)?;
    let Some(private_db) = stage_verified_sqlite(root, files, &scratch, check)? else {
        return Ok(false);
    };
    if let Some(expected) = legacy {
        if crate::memory::db_file_fingerprint_at(&private_db)? != *expected {
            return Err("memory database incarnation changed during migration".into());
        }
    }
    let staged = Connection::open_with_flags(
        private_db,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| "cannot open private SQLite snapshot")?;
    online_snapshot(staged, target, label, check)?;
    Ok(true)
}

/// Verify main and WAL bytes on both sides of the copy. Only the disposable
/// replica may rebuild its WAL index. A moving source invalidates the attempt.
fn stage_verified_sqlite(
    root: &Path,
    files: &crate::memory::SqliteFiles,
    scratch: &Scratch,
    check: Check<'_>,
) -> Result<Option<PathBuf>, String> {
    let name = files
        .main
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("invalid SQLite source")?;
    let sources = || std::iter::once(&files.main).chain(files.wal.iter());
    let open = |path: &Path| {
        crate::guarded_file::open_no_follow_regular(path, true)
            .map_err(|_| "cannot read SQLite source")?
            .ok_or("SQLite source disappeared")
    };
    let hash = || {
        sources()
            .map(|path| copy_digest(open(path)?, std::io::sink(), check))
            .collect::<Result<Vec<_>, String>>()
    };
    let before = hash()?;
    for (path, expected) in sources().zip(&before) {
        let to = scratch
            .0
            .join(path.file_name().ok_or("invalid SQLite source")?);
        let output = File::create_new(&to).map_err(|_| "cannot stage SQLite source")?;
        #[cfg(test)]
        let first = std::cell::Cell::new(true);
        #[cfg(test)]
        let writing: Check<'_> = &|| {
            if !first.replace(false) {
                observe_memory_copy();
            }
            check()
        };
        #[cfg(not(test))]
        let writing = check;
        if &copy_digest(open(path)?, output, writing)? != expected {
            return Ok(None);
        }
    }
    if hash()? != before
        || crate::memory::sqlite_files(root, "data", name)?.as_ref() != Some(files)
    {
        return Ok(None);
    }
    Ok(Some(scratch.0.join(name)))
}

pub(crate) fn online_snapshot(
    db: Connection,
    snapshot: &Path,
    label: &str,
    check: Check<'_>,
) -> Result<(), String> {
    db.busy_timeout(ONLINE_SNAPSHOT_BUSY_TIMEOUT)
        .map_err(|e| e.to_string())?;
    db.set_db_config(
        rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
        true,
    )
    .map_err(|e| e.to_string())?;
    let mut copy = Connection::open(snapshot).map_err(|e| e.to_string())?;
    {
        let started = Instant::now();
        let mut consecutive_busy: u32 = 0;
        loop {
            check()?;
            let Some(remaining) = ONLINE_SNAPSHOT_DEADLINE.checked_sub(started.elapsed()) else {
                return Err(format!("{label} online backup timed out"));
            };
            if remaining.is_zero() {
                return Err(format!("{label} online backup timed out"));
            }
            match Backup::new(&db, &mut copy) {
                Ok(backup) => {
                    consecutive_busy = 0;
                    loop {
                        check()?;
                        // A live writer may keep restarting a stepped backup, even without a
                        // BUSY result. Bound the whole snapshot, including successful partial steps.
                        let Some(remaining) =
                            ONLINE_SNAPSHOT_DEADLINE.checked_sub(started.elapsed())
                        else {
                            return Err(format!("{label} online backup timed out"));
                        };
                        if remaining.is_zero() {
                            return Err(format!("{label} online backup timed out"));
                        }
                        let step = match backup.step(ONLINE_SNAPSHOT_PAGES_PER_STEP) {
                            Ok(step) => step,
                            Err(error) if is_transient_snapshot_error(&error) => StepResult::Busy,
                            Err(error) => return Err(format!("{label} online backup: {error}")),
                        };
                        match step {
                            StepResult::Done => break,
                            StepResult::Busy | StepResult::Locked => {
                                consecutive_busy = consecutive_busy.saturating_add(1);
                                if consecutive_busy >= ONLINE_SNAPSHOT_MAX_CONSECUTIVE_BUSY {
                                    return Err(format!("{label} online backup timed out"));
                                }
                                std::thread::sleep(online_snapshot_backoff(
                                    consecutive_busy,
                                    remaining,
                                ));
                            }
                            _ => {
                                consecutive_busy = 0;
                                #[cfg(test)]
                                if label == "memory" {
                                    observe_memory_copy();
                                }
                                std::thread::sleep(ONLINE_SNAPSHOT_INTER_STEP_YIELD.min(remaining));
                            }
                        }
                    }
                    break;
                }
                Err(error) if is_transient_snapshot_error(&error) => {
                    consecutive_busy = consecutive_busy.saturating_add(1);
                    if consecutive_busy >= ONLINE_SNAPSHOT_MAX_CONSECUTIVE_BUSY {
                        return Err(format!("{label} online backup timed out"));
                    }
                    std::thread::sleep(online_snapshot_backoff(consecutive_busy, remaining));
                }
                Err(error) => return Err(format!("{label} online backup: {error}")),
            }
        }
    }
    copy.close().map_err(|(_, e)| e.to_string())?;
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ArchiveScope {
    MemoryOnly,
    Full { include_state: bool },
}

impl ArchiveScope {
    pub(crate) fn for_restore(memory_only: bool) -> Self {
        if memory_only {
            Self::MemoryOnly
        } else {
            Self::Full {
                include_state: true,
            }
        }
    }

    pub(crate) fn is_memory_only(self) -> bool {
        matches!(self, Self::MemoryOnly)
    }

    pub(crate) fn databases(self) -> &'static [&'static str] {
        if self.is_memory_only() {
            &["memory.db"]
        } else {
            &["memory.db", "conversations.db", "settings.db", "evolution.db"]
        }
    }
}

/// Map a payload path inside a backup ZIP to its confined runtime area and relative path.
pub(crate) fn archive_location(name: &str) -> Result<(RuntimeArea, String), String> {
    let simple = |s: &str| !s.is_empty() && !s.contains(['/', '\\', ':']) && s != "." && s != "..";
    match name {
        "memory.db" | "conversations.db" | "settings.db" | "evolution.db" => {
            Ok((RuntimeArea::Data, name.into()))
        }
        crate::settings::POLICY_BINDING => Ok((RuntimeArea::Data, name.into())),
        "config.json" => Ok((RuntimeArea::Config, "config.json".into())),
        crate::console_auth::RESTORE_GENERATION_FILE => {
            Err("cannot restore a destination console generation".into())
        }
        "说明.md" => Ok((RuntimeArea::Resources, name.into())),
        _ if name.starts_with("state/") => {
            let relative = &name[6..];
            if !simple(relative) || !relative.ends_with(".json") {
                return Err("unsupported restore state path".into());
            }
            Ok((RuntimeArea::Data, relative.into()))
        }
        _ if name.starts_with("roles/")
            || name.starts_with("patches/")
            || name.starts_with("docs/") =>
        {
            if !name.split('/').all(simple)
                || (name.starts_with("roles/") && name.split('/').count() != 2)
            {
                return Err("unsupported restore resource path".into());
            }
            Ok((RuntimeArea::Resources, name.into()))
        }
        _ => Err(format!("unsupported restore payload: {name}")),
    }
}

/// Shared runtime archive file inventory used by both backup creation and restore planning.
pub(crate) fn runtime_inventory(
    context: &RuntimeContext,
    scope: ArchiveScope,
    check: Check<'_>,
) -> Result<BTreeMap<String, (RuntimeArea, String)>, String> {
    check()?;
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let candidate = context
            .resolve_path(
                RuntimeArea::Memory,
                &format!("memory.db{suffix}"),
                PathIntent::ReadOptionalFile,
            )
            .map_err(|_| "selected memory database is unavailable")?;
        check_optional_single_link(&candidate, "selected memory database is unavailable")?;
    }
    let mut files = BTreeMap::from([("memory.db".into(), archive_location("memory.db")?)]);
    let ArchiveScope::Full { include_state } = scope else {
        return Ok(files);
    };
    let conversations = conversation_db_path(context)?;
    if conversations.try_exists().map_err(|e| e.to_string())? {
        files.insert(
            "conversations.db".into(),
            archive_location("conversations.db")?,
        );
    }
    if crate::settings::store_path(context)?
        .try_exists()
        .map_err(|e| e.to_string())?
    {
        files.insert("settings.db".into(), archive_location("settings.db")?);
    }
    let binding = crate::settings::POLICY_BINDING;
    let path = context.resolve_path(RuntimeArea::Data, binding, PathIntent::ReadOptionalFile)?;
    check_optional_single_link(&path, "settings store binding is unavailable")?;
    if path.try_exists().map_err(|e| e.to_string())? {
        files.insert(binding.into(), archive_location(binding)?);
    }
    if evolution_db_path(context)?
        .try_exists()
        .map_err(|e| e.to_string())?
    {
        files.insert("evolution.db".into(), archive_location("evolution.db")?);
    }
    let config_path = context.resolve_path(
        RuntimeArea::Config,
        "config.json",
        PathIntent::ReadOptionalFile,
    )?;
    check_optional_single_link(&config_path, "selected config is unavailable")?;
    files.insert("config.json".into(), archive_location("config.json")?);
    if include_state {
        let data = context.resolve_path(RuntimeArea::Data, "", PathIntent::ReadDirectory)?;
        for entry in fs::read_dir(data).map_err(|e| e.to_string())? {
            check()?;
            let entry = entry.map_err(|e| e.to_string())?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| "state filename is not UTF-8")?;
            if name.ends_with(".json") {
                let path = context.resolve_path(RuntimeArea::Data, &name, PathIntent::ReadFile)?;
                if crate::guarded_file::open_no_follow_regular(&path, true)
                    .map_err(|_| "selected state file is unavailable".to_string())?
                    .is_none()
                {
                    return Err("selected state file is unavailable".into());
                }
                files.insert(format!("state/{name}"), (RuntimeArea::Data, name));
            }
        }
    }
    fn tree(
        context: &RuntimeContext,
        relative: &str,
        recursive: bool,
        out: &mut BTreeMap<String, (RuntimeArea, String)>,
        check: Check<'_>,
    ) -> Result<(), String> {
        check()?;
        let base = context.resolve_path(RuntimeArea::Resources, "", PathIntent::ReadDirectory)?;
        match fs::symlink_metadata(base.join(relative)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.to_string()),
            Ok(_) => {}
        }
        let path =
            context.resolve_path(RuntimeArea::Resources, relative, PathIntent::ReadDirectory)?;
        for entry in fs::read_dir(path).map_err(|e| e.to_string())? {
            check()?;
            let entry = entry.map_err(|e| e.to_string())?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| "resource filename is not UTF-8")?;
            let child = format!("{relative}/{name}");
            if entry.file_type().map_err(|e| e.to_string())?.is_dir() {
                // Resolve even skipped role subdirectories so redirected descendants never get followed.
                context.resolve_path(RuntimeArea::Resources, &child, PathIntent::ReadDirectory)?;
                if recursive {
                    tree(context, &child, true, out, check)?;
                }
            } else {
                let path =
                    context.resolve_path(RuntimeArea::Resources, &child, PathIntent::ReadFile)?;
                if crate::guarded_file::open_no_follow_regular(&path, true)
                    .map_err(|_| "selected resource file is unavailable".to_string())?
                    .is_none()
                {
                    return Err("selected resource file is unavailable".into());
                }
                out.insert(child.clone(), (RuntimeArea::Resources, child));
            }
        }
        Ok(())
    }
    for (name, recursive) in [("patches", true), ("docs", true)] {
        tree(context, name, recursive, &mut files, check)?;
    }
    let readme = context.resolve_path(
        RuntimeArea::Resources,
        "说明.md",
        PathIntent::ReadOptionalFile,
    )?;
    if crate::guarded_file::open_no_follow_regular(&readme, true)
        .map_err(|_| "selected resource file is unavailable".to_string())?
        .is_some()
    {
        files.insert("说明.md".into(), archive_location("说明.md")?);
    }
    Ok(files)
}

/// Parse raw `config.json` bytes (accepting a leading UTF-8 BOM).
pub(crate) fn parse_archive_config(bytes: &[u8]) -> Result<serde_json::Value, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "backup config is not UTF-8")?;
    serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .map_err(|e| format!("backup config is invalid: {e}"))
}

/// Overlay `settings_overlay` onto parsed `config.json` and validate canonical and backup settings.
pub(crate) fn validate_archive_config(
    runtime: &Path,
    mut raw: serde_json::Value,
    settings_overlay: &[(&'static crate::settings::Setting, serde_json::Value)],
) -> Result<(serde_json::Value, Settings), String> {
    crate::settings::overlay_policy_checked(&mut raw, settings_overlay)?;
    let (config, _) = crate::config::canonical_config(&raw)?;
    let settings = Settings::from_config_resolved(runtime, &config)?;
    Ok((config, settings))
}

/// The stored `config.json` bytes the archive keeps, and the configuration the snapshot's settings come from: the
/// same bytes parsed, with the settings overlay applied as for every configuration reader.
pub(crate) fn snapshot_config(context: &RuntimeContext) -> Result<(Vec<u8>, serde_json::Value), String> {
    let config = context.read_file(RuntimeArea::Config, "config.json")?;
    let raw = parse_archive_config(&config)?;
    let effective = context.overlay_config_checked(raw)
        .map_err(|error| format!("settings backup: {error}"))?;
    Ok((config, effective))
}

// A memory-only recovery must work even with a damaged settings store. Its archive uses
// only the bootstrap destination, never the schedule, and contains no configuration.
fn snapshot_for_scope(context: &RuntimeContext, memory_only: bool) -> Result<(Vec<u8>, serde_json::Value), String> {
    if !memory_only {
        return snapshot_config(context);
    }
    let config = context.read_file(RuntimeArea::Config, "config.json")?;
    let mut raw = parse_archive_config(&config)?;
    if let Some(backup) = raw.get_mut("backup").and_then(serde_json::Value::as_object_mut) {
        backup.remove("time");
    }
    Ok((config, raw))
}

const PERSONA_LIBRARY: &str = "state/personas.json";
const APPROVAL_DRIFT: &str = "persona or evolution state changed during backup, please retry";

fn persona_digest(
    context: &RuntimeContext,
    check: Check<'_>,
) -> Result<Option<FileDigest>, String> {
    let path = context.resolve_path(
        RuntimeArea::Data,
        crate::persona::FILE,
        PathIntent::ReadOptionalFile,
    )?;
    crate::guarded_file::open_no_follow_regular(&path, true)
        .map_err(|e| e.to_string())?
        .map(|input| copy_digest(input, std::io::sink(), check))
        .transpose()
}

fn create_snapshot(
    context: &RuntimeContext,
    check: Check<'_>,
    rollback: Option<ArchiveScope>,
) -> Result<PathBuf, String> {
    check()?;
    let root = context.runtime_root();
    let pre_restore = rollback.is_some();
    let (config, raw) =
        snapshot_for_scope(context, rollback.is_some_and(ArchiveScope::is_memory_only))?;
    let settings = Settings::from_config_resolved(root, &raw)?;
    let scope = rollback.unwrap_or(ArchiveScope::Full {
        include_state: settings.include_state,
    });
    let destination = settings.destination;
    ensure_destination(&destination)?;
    let _ = sweep_stale_scratch_in(&destination);
    let scratch = Scratch::new(&destination)?;
    let history_boundary = || {
        crate::harness::store::verbatim::restore::clear_epochs(context)
            .map_err(|e| format!("selected conversation database is unavailable: {e}"))
    };
    let before = (!scope.is_memory_only())
        .then(history_boundary)
        .transpose()?;
    let mut inventory = runtime_inventory(context, scope, check)?;
    let candidate = scratch.0.join("archive.zip");
    let mut archive = ZipWriter::new(File::create(&candidate).map_err(|e| e.to_string())?);
    let mut manifest = Manifest {
        version: 1,
        files: BTreeMap::new(),
        memory_fingerprint: None,
    };
    let source = |name: &str, area: RuntimeArea, relative: &str| -> Result<File, String> {
        let path = context.resolve_path(area, relative, PathIntent::ReadFile)?;
        crate::guarded_file::open_no_follow_regular(&path, true)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("backup source missing: {name}"))
    };
    // The importer commits memory.db before atomically replacing social state. Capturing
    // the guarded JSON first ensures a full archive always has the source or the SQL commit.
    let social = "state/social-v2.json";
    if let Some((area, relative)) = inventory.remove(social) {
        let mut projection = source(social, area, &relative)?;
        #[derive(Deserialize)]
        struct Header {
            #[serde(rename = "pendingHistoryClear")]
            pending: Option<serde::de::IgnoredAny>,
            #[serde(rename = "pendingGlobalReset")]
            pending_global_reset: Option<serde::de::IgnoredAny>,
        }
        let header: Header = serde_json::from_reader(std::io::BufReader::new(&projection))
            .map_err(|_| "invalid social projection")?;
        if header.pending.is_some() {
            return Err("history clear is in progress, retry backup".into());
        }
        if header.pending_global_reset.is_some() {
            return Err("global reset is in progress, retry backup".into());
        }
        projection.rewind().map_err(|e| e.to_string())?;
        add(&mut archive, &mut manifest, social, projection, check)?;
    }
    snapshot_memory_database(context, &scratch.0.join("memory.db"), None, check)?;
    let mut databases = vec!["memory.db"];
    let mut library = None;
    let include_library = matches!(
        scope,
        ArchiveScope::Full {
            include_state: true
        }
    );
    if !scope.is_memory_only() {
        if inventory.contains_key("conversations.db") {
            let conversations = conversation_db_path(context)?;
            let db = Connection::open_with_flags(
                conversations,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )
            .map_err(|_| "cannot open conversation backup source")?;
            online_snapshot(
                db,
                &scratch.0.join("conversations.db"),
                "conversation",
                check,
            )?;
            databases.push("conversations.db");
        }
        if before != Some(history_boundary()?) {
            return Err("history changed during backup, retry backup".into());
        }
        // The settings store is optional too. One that cannot be read safely fails the backup, as a damaged conversation
        // database does, so no archive silently lacks it.
        if let Some(db) = crate::settings::backup_source(context)
            .map_err(|error| format!("settings backup: {error}"))?
        {
            let snapshot = scratch.0.join("settings.db");
            online_snapshot(db, &snapshot, "settings", check)?;
            crate::console_auth::scrub_auth_snapshot(&snapshot, check)
                .map_err(|error| format!("settings backup: {error}"))?;
            databases.push("settings.db");
        }
        // Bracket the SQLite copy with the digest of the live library and
        // the bytes actually archived. No writer gate spans a stepped backup.
        if include_library {
            library = persona_digest(context, check)?;
            if library.is_some() != inventory.contains_key(PERSONA_LIBRARY) {
                return Err(APPROVAL_DRIFT.into());
            }
        }
        let evolution = evolution_db_path(context)?;
        let present = evolution.try_exists().map_err(|e| e.to_string())?;
        if present != inventory.contains_key("evolution.db") {
            return Err(APPROVAL_DRIFT.into());
        }
        if present {
            let db = Connection::open_with_flags(
                evolution,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )
            .map_err(|_| "cannot open evolution backup source")?;
            online_snapshot(db, &scratch.0.join("evolution.db"), "evolution", check)?;
            databases.push("evolution.db");
        }
    }
    for name in databases {
        add(
            &mut archive,
            &mut manifest,
            name,
            File::open(scratch.0.join(name)).map_err(|e| e.to_string())?,
            check,
        )?;
    }
    if !scope.is_memory_only() {
        add(
            &mut archive,
            &mut manifest,
            "config.json",
            config.as_slice(),
            check,
        )?;
    }
    for (name, (area, relative)) in &inventory {
        if matches!(
            name.as_str(),
            "memory.db" | "conversations.db" | "settings.db" | "evolution.db" | "config.json"
        ) {
            continue;
        }
        let file = source(name, *area, relative)?;
        add(&mut archive, &mut manifest, name, file, check)?;
    }
    if include_library {
        // A late first publication has no inventory entry to compare.
        if library.as_ref() != manifest.files.get(PERSONA_LIBRARY)
            || (library.is_none() && persona_digest(context, check)?.is_some())
        {
            return Err(APPROVAL_DRIFT.into());
        }
    }
    if !scope.is_memory_only()
        && !inventory.contains_key("evolution.db")
        && evolution_db_path(context)?
            .try_exists()
            .map_err(|e| e.to_string())?
    {
        return Err(APPROVAL_DRIFT.into());
    }
    finish_archive(archive, &manifest)?;
    verify_file_inner(
        File::open(&candidate).map_err(|e| e.to_string())?,
        check,
        if scope.is_memory_only() {
            Verification::MemoryBackup
        } else {
            Verification::FullBackup
        },
    )?;
    check()?;
    let _lock = DestinationLock::acquire(&destination, check)?;
    let target = publish(&candidate, &destination, check)?;
    if pre_restore {
        let until = crate::parity_clock::now_ms().saturating_add(7 * 86_400_000);
        let mut pin = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(target.with_extension("zip.restore-until"))
            .map_err(|e| format!("pre-restore retention pin failed: {e}"))?;
        pin.write_all(until.to_string().as_bytes())
            .and_then(|_| pin.sync_all())
            .map_err(|e| e.to_string())?;
        // A restore must never prune its selected input before it has completed.
        return Ok(target);
    }
    prune(&destination, &target, settings.keep_days, check)?;
    Ok(target)
}

fn finish_archive(mut archive: ZipWriter<File>, manifest: &Manifest) -> Result<(), String> {
    archive
        .start_file("manifest.json", SimpleFileOptions::default())
        .map_err(|e| e.to_string())?;
    serde_json::to_writer(&mut archive, manifest).map_err(|e| e.to_string())?;
    archive
        .finish()
        .map_err(|e| e.to_string())?
        .sync_all()
        .map_err(|e| e.to_string())
}

fn add(
    archive: &mut ZipWriter<File>,
    manifest: &mut Manifest,
    name: &str,
    input: impl Read,
    check: Check<'_>,
) -> Result<(), String> {
    archive
        .start_file(name, SimpleFileOptions::default().large_file(true))
        .map_err(|e| e.to_string())?;
    let digest = copy_digest(input, archive, check)?;
    manifest.files.insert(name.to_string(), digest);
    Ok(())
}

fn copy_digest(
    mut input: impl Read,
    mut output: impl Write,
    check: Check<'_>,
) -> Result<FileDigest, String> {
    let mut digest = Sha256::new();
    let mut size = 0;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        check()?;
        let count = input.read(&mut buffer).map_err(|e| e.to_string())?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
        output
            .write_all(&buffer[..count])
            .map_err(|e| e.to_string())?;
        size += count as u64;
    }
    Ok(FileDigest {
        size,
        sha256: format!("{:x}", digest.finalize()),
    })
}

pub(crate) struct VerifiedArchive {
    pub manifest: Manifest,
    pub history_epochs: BTreeMap<String, String>,
    pub has_publication: bool,
    pub credentials: crate::console_auth::ArchivedCredentials,
    pub archive_model_endpoint: Option<crate::settings::StoredEndpointOverride>,
    pub archive_secrets: Vec<String>,
    pub archive_scrubbed_hashes: Vec<String>,
    pub settings_overlay: Vec<(&'static crate::settings::Setting, serde_json::Value)>,
}

/// Reopen, hash every payload and integrity-check the extracted database. Never extracts archive paths.
#[cfg(test)]
pub fn verify_archive(path: &Path, check: Check<'_>) -> Result<Manifest, String> {
    check()?;
    verify_file(File::open(path).map_err(|e| e.to_string())?, check)
}

pub(crate) fn verify_archive_for_restore(
    path: &Path,
    full_scope: bool,
) -> Result<VerifiedArchive, String> {
    verify_file_inner(
        File::open(path).map_err(|e| e.to_string())?,
        &|| Ok(()),
        Verification::Restore {
            memory_only: !full_scope,
        },
    )
}

fn verify_file(file: File, check: Check<'_>) -> Result<Manifest, String> {
    verify_file_inner(file, check, Verification::AnyArchive).map(|verified| verified.manifest)
}

fn verify_file_inner(
    file: File,
    check: Check<'_>,
    verification: Verification,
) -> Result<VerifiedArchive, String> {
    let scratch = Scratch::new(&std::env::temp_dir())?;
    verify_payload(file, check, verification, &scratch.0)
}

/// Read a small ZIP entry into memory with strict symlink/dir and byte caps.
pub(crate) fn read_bounded_zip_entry(
    file: zip::read::ZipFile<'_, File>,
    max_bytes: u64,
    label: &str,
) -> Result<Vec<u8>, String> {
    if file.is_symlink() || file.is_dir() {
        return Err("backup contains unsafe or duplicate paths".into());
    }
    if file.size() > max_bytes {
        return Err(format!("{label} exceeds size limit"));
    }
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| format!("{label} invalid: {e}"))?;
    if bytes.len() as u64 > max_bytes {
        return Err(format!("{label} exceeds size limit"));
    }
    Ok(bytes)
}

/// Stream a ZIP entry in chunks, aborting immediately if actual decompressed bytes exceed
/// either the entry's declared `expected_size` or the remaining archive total byte budget.
pub(crate) fn stream_bounded_zip_entry(
    mut file: zip::read::ZipFile<'_, File>,
    expected_size: u64,
    total_remaining: u64,
    label: &str,
    check: Check<'_>,
    mut on_chunk: impl FnMut(&[u8]) -> Result<(), String>,
) -> Result<u64, String> {
    if file.is_symlink() || file.is_dir() {
        return Err("backup contains unsafe or duplicate paths".into());
    }
    let allowed = expected_size.min(total_remaining);
    let mut size = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        check()?;
        let remaining = allowed.saturating_sub(size);
        let to_read = remaining.saturating_add(1).min(buffer.len() as u64) as usize;
        let count = file
            .read(&mut buffer[..to_read])
            .map_err(|e| format!("backup ZIP read failed: {e}"))?;
        if count == 0 {
            break;
        }
        let next = size.saturating_add(count as u64);
        if next > expected_size {
            return Err(format!("backup entry exceeds declared size: {label}"));
        }
        if next > total_remaining {
            return Err("backup archive exceeds total size limit".into());
        }
        on_chunk(&buffer[..count])?;
        size = next;
    }
    Ok(size)
}

fn verify_payload(
    file: File,
    check: Check<'_>,
    verification: Verification,
    restored: &Path,
) -> Result<VerifiedArchive, String> {
    verify_payload_with_limits(file, check, verification, restored, ArchiveLimits::DEFAULT)
}

fn verify_payload_with_limits(
    file: File,
    check: Check<'_>,
    verification: Verification,
    restored: &Path,
    limits: ArchiveLimits,
) -> Result<VerifiedArchive, String> {
    let mut archive = ZipArchive::new(file).map_err(|e| e.to_string())?;
    if archive.has_duplicate_names() {
        return Err("backup contains unsafe or duplicate paths".into());
    }
    if archive.len() > limits.max_entries {
        return Err("backup archive has too many entries".into());
    }
    let (manifest, manifest_bytes_len): (Manifest, u64) = {
        let file = archive
            .by_name("manifest.json")
            .map_err(|_| "backup manifest missing")?;
        let bytes = read_bounded_zip_entry(file, limits.max_manifest_bytes, "backup manifest")?;
        let len = bytes.len() as u64;
        let parsed =
            serde_json::from_slice(&bytes).map_err(|e| format!("backup manifest invalid: {e}"))?;
        (parsed, len)
    };
    let has_config = manifest.files.contains_key("config.json");
    let memory_only_manifest =
        manifest.files.len() == 1 && manifest.files.contains_key("memory.db");
    let valid_scope = match verification {
        Verification::FullBackup | Verification::Restore { memory_only: false } => has_config,
        Verification::MemoryBackup => memory_only_manifest,
        Verification::AnyArchive | Verification::Restore { memory_only: true } => {
            has_config || memory_only_manifest
        }
    };
    if manifest.version != 1 || !manifest.files.contains_key("memory.db") || !valid_scope {
        return Err("backup manifest incomplete or unsupported".into());
    }
    let mut total_declared = manifest_bytes_len;
    for (name, expected) in &manifest.files {
        if name == "config.json" && expected.size > limits.max_config_bytes {
            return Err("backup config exceeds size limit".into());
        }
        total_declared = total_declared
            .checked_add(expected.size)
            .filter(|&sum| sum <= limits.max_total_bytes)
            .ok_or_else(|| "backup archive exceeds total size limit".to_string())?;
    }
    let mut total_decompressed = manifest_bytes_len;
    let verify_settings = has_config && !matches!(verification, Verification::Restore { memory_only: true });
    let mut config_bytes = Vec::new();
    let mut binding = Vec::new();
    let mut seen = BTreeSet::new();
    for index in 0..archive.len() {
        check()?;
        let file = archive.by_index(index).map_err(|e| e.to_string())?;
        if file.is_symlink() || file.is_dir() {
            return Err("backup contains unsafe or duplicate paths".into());
        }
        let name = file.name().map_err(|e| e.to_string())?.into_owned();
        if !safe_name(&name) || !seen.insert(name.clone()) {
            return Err("backup contains unsafe or duplicate paths".into());
        }
        let auth_path = name.to_ascii_lowercase();
        let auth_path = auth_path.strip_prefix("state/").or_else(|| auth_path.strip_prefix("data/")).unwrap_or(&auth_path);
        if matches!(
            auth_path,
            crate::console_auth::RESTORE_GENERATION_FILE
                | crate::console_auth::TOKEN_FILE
                | crate::console_auth::ROTATION_FILE
                | crate::console_auth::DESKTOP_GRANTS_FILE
                | crate::restore::RECOVERY_DIR
        ) || auth_path.starts_with("console-restore-recovery/")
        {
            return Err("backup contains destination console authentication state".into());
        }
        if name == "manifest.json" {
            continue;
        }
        let expected = manifest
            .files
            .get(&name)
            .ok_or("backup file is not in manifest")?;
        if name == "config.json" && expected.size > limits.max_config_bytes {
            return Err("backup config exceeds size limit".into());
        }
        if file.size() != expected.size {
            return Err(format!("backup size mismatch: {name}"));
        }
        let full_dbs = ArchiveScope::for_restore(false).databases();
        let mut db = if full_dbs.contains(&name.as_str()) {
            Some(File::create(restored.join(&name)).map_err(|e| e.to_string())?)
        } else {
            None
        };
        let remaining_total = limits.max_total_bytes.saturating_sub(total_decompressed);
        let mut hash = Sha256::new();
        let size = stream_bounded_zip_entry(
            file,
            expected.size,
            remaining_total,
            &name,
            check,
            |chunk| {
                hash.update(chunk);
                if verify_settings && name == "config.json" {
                    config_bytes.extend_from_slice(chunk);
                }
                if verify_settings && name == crate::settings::POLICY_BINDING {
                    if binding.len() + chunk.len() > 64 {
                        return Err("invalid settings store binding".into());
                    }
                    binding.extend_from_slice(chunk);
                }
                if let Some(db) = &mut db {
                    db.write_all(chunk).map_err(|e| e.to_string())?;
                }
                Ok(())
            },
        )?;
        total_decompressed = total_decompressed.saturating_add(size);
        if size != expected.size || format!("{:x}", hash.finalize()) != expected.sha256 {
            return Err(format!("backup hash mismatch: {name}"));
        }
    }
    if seen.len() != manifest.files.len() + 1 {
        return Err("backup files missing from ZIP".into());
    }
    let config = verify_settings.then(|| parse_archive_config(&config_bytes)).transpose()?;
    let binding = manifest.files.contains_key(crate::settings::POLICY_BINDING).then_some(binding.as_slice());
    if let Some(raw) = config.as_ref().filter(|_| !manifest.files.contains_key("settings.db")) {
        crate::settings::verify_archive_store(raw, binding, None)?;
    }
    let mut credentials = crate::console_auth::ArchivedCredentials::default();
    let mut archive_model_endpoint = None;
    let mut archive_secrets = Vec::new();
    let mut archive_scrubbed_hashes = Vec::new();
    let mut has_publication = false;
    let mut settings_overlay = Vec::new();
    let mut history_epochs = BTreeMap::new();
    for &name in ArchiveScope::for_restore(false).databases() {
        if !manifest.files.contains_key(name) {
            continue;
        }
        let db = Connection::open_with_flags(
            restored.join(name),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|e| format!("backup integrity check ({name}): {e}"))?;
        let mut statement = db
            .prepare("PRAGMA integrity_check")
            .map_err(|e| format!("backup integrity check ({name}): {e}"))?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| format!("backup integrity check ({name}): {e}"))?;
        let mut ok = false;
        for result in rows {
            check()?;
            if result.map_err(|e| format!("backup integrity check ({name}): {e}"))? != "ok" {
                return Err("backup database integrity check failed".into());
            }
            ok = true;
        }
        if !ok {
            return Err("backup database integrity check returned no result".into());
        }
        if matches!(verification, Verification::Restore { memory_only: false })
            && name == "conversations.db"
        {
            history_epochs = crate::harness::store::verbatim::restore::archived_epochs(&db)?;
        }
        if name == "evolution.db"
            && !matches!(verification, Verification::Restore { memory_only: true })
        {
            if let Some((token, previous)) =
                crate::evolution_store::snapshot_publication_receipts(&db)?
            {
                has_publication = true;
                if !manifest.files.contains_key(PERSONA_LIBRARY) {
                    return Err("unfinished persona approval needs its library, resolve the approval before backing up without state".into());
                }
                let library_entry = archive
                    .by_name(PERSONA_LIBRARY)
                    .map_err(|e| format!("backup persona library verification: {e}"))?;
                let library_bytes = read_bounded_zip_entry(
                    library_entry,
                    limits.max_total_bytes,
                    "backup persona library",
                )?;
                let library_doc: serde_json::Value = serde_json::from_slice(&library_bytes)
                    .map_err(|_| "backup persona library is not valid JSON".to_string())?;
                let receipt = library_doc
                    .get("lastManualApproval")
                    .and_then(serde_json::Value::as_str);
                if receipt != Some(token.as_str()) && receipt != Some(previous.as_str()) {
                    return Err("unfinished persona approval does not match the archived library receipt".into());
                }
            }
        }
        if let Some(raw) = config.as_ref().filter(|_| name == "settings.db") {
            crate::settings::verify_archive_store(raw, binding, Some(&db))?;
        }
        if matches!(verification, Verification::Restore { memory_only: false })
            && name == "settings.db"
        {
            credentials = crate::console_auth::archive_credentials(&db)
                .map_err(|error| format!("backup settings verification: {error}"))?;
            archive_model_endpoint = crate::settings::archive_model_endpoint_override(&db)
                .map_err(|error| format!("backup settings verification: {error}"))?;
            archive_secrets = crate::settings::read_archive_secrets(&db)
                .map_err(|error| format!("backup settings verification: {error}"))?;
            archive_scrubbed_hashes = crate::settings::read_archive_scrubbed_hashes(&db)
                .map_err(|error| format!("backup settings verification: {error}"))?;
            settings_overlay = crate::settings::read_archive_values(&db)
                .map_err(|error| format!("backup settings overlay: {error}"))?;
        }
    }
    check()?;
    Ok(VerifiedArchive {
        manifest,
        history_epochs,
        has_publication,
        credentials,
        archive_model_endpoint,
        archive_secrets,
        archive_scrubbed_hashes,
        settings_overlay,
    })
}

fn safe_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains(['\\', ':'])
        && name
            .split('/')
            .all(|p| !p.is_empty() && p != "." && p != "..")
}

fn archive_stem(ms: i64) -> String {
    let utc = crate::local_time::at(ms, &jiff::tz::TimeZone::UTC);
    format!("qqbot-{}", utc.strftime("%Y-%m-%dT%H-%M-%S"))
}

#[cfg(test)]
mod tests {
    use crate::runtime::RuntimeContext;
    use crate::task_runs::RunState;
    use crate::tasks::{TaskId, Trigger};
    use rusqlite::Connection;
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use std::{
        fs,
        io::Write,
        path::PathBuf,
        time::{Duration, Instant},
    };

    struct Fixture(PathBuf);
    #[test]
    fn r6_offline_settings_rejects_source_changes_during_capture() {
        let fixture = Fixture::new("offline-settings");
        let root = crate::eval::validate_eval_root(&fixture.0).unwrap();
        crate::settings::create_store(&fixture.context()).unwrap();
        let probe = crate::settings::StoreProbe::at(&fixture.0);
        probe.insert_value("memory.inject.relatedTopK", "2");
        super::DURING_MEMORY_COPY.set(Some(Box::new(move || {
            probe.set_value("memory.inject.relatedTopK", "4");
        })));
        let result = crate::eval::load_effective_config_readonly(&root);
        let observed = super::DURING_MEMORY_COPY.take().is_none();
        assert!(
            observed && result.is_err_and(|e| e.contains("settings changed during capture")),
            "offline settings did not verify the copied bytes against the source"
        );
    }

    #[test]
    fn nightly_memory_backup_keeps_fourteen_copies() {
        let fixture = Fixture::new("nightly-memory");
        let context = fixture.context();
        let db = Connection::open(fixture.0.join("data/memory.db")).unwrap();
        db.execute_batch(
            "PRAGMA journal_mode=WAL; CREATE TABLE fixture (value TEXT);
             INSERT INTO fixture VALUES ('recent memory');",
        ).unwrap();

        let root = fixture.0.join("backups/memory");
        fs::create_dir_all(&root).unwrap();
        let unrelated = root.join("keep.txt");
        fs::write(&unrelated, "unrelated").unwrap();
        let config_path = fixture.0.join("config/config.json");
        let mut config = context.load_config().unwrap();
        config["backup"]["dir"] = json!("elsewhere");
        fs::write(config_path, config.to_string()).unwrap();

        let run_nightly = |day: u8| {
            let now = timestamp(&format!("2026-01-{day:02}T04:00:00Z"));
            let done = run_scheduled(&fixture, TaskId::MemoryBackup, now);
            assert_eq!(done.state, RunState::Succeeded, "{done:?}");
        };
        run_nightly(1);
        let first = root.join("qqbot-2026-01-01T04-00-00.zip");
        assert!(first.is_file(), "nightly copies stay in the local backup set");
        for day in 1..14 {
            let path = root.join(format!("qqbot-2026-01-{day:02}T04-00-00.zip"));
            if day > 1 {
                fs::copy(&first, &path).unwrap();
            }
            let modified = std::time::UNIX_EPOCH + Duration::from_secs(86_400 * day);
            fs::OpenOptions::new().write(true).open(path).unwrap().set_modified(modified).unwrap();
        }
        run_nightly(14);
        assert!(first.exists(), "the fourteenth slot keeps the oldest copy");

        run_nightly(15);
        let copies = super::archive_files(&root, &|| Ok(())).unwrap();
        assert_eq!(copies.len(), 14, "the fifteenth copy prunes exactly one backup");
        assert!(!first.exists());
        assert!(unrelated.is_file());
        assert!(!fixture.0.join("elsewhere").exists());

        let latest = root.join("qqbot-2026-01-15T04-00-00.zip");
        let preview = crate::restore::preview(&context, &latest, true).unwrap();
        assert_eq!(preview["replaces"], json!(["data/memory.db"]));
        assert!(crate::restore::preview(&context, &latest, false).is_err());
        let mut zip = zip::ZipArchive::new(fs::File::open(latest).unwrap()).unwrap();
        assert_eq!(zip.len(), 2, "the archive holds only memory and its manifest");
        let restored = fixture.0.join("restored.db");
        std::io::copy(
            &mut zip.by_name("memory.db").unwrap(),
            &mut fs::File::create(&restored).unwrap(),
        ).unwrap();
        let restored = Connection::open(restored).unwrap();
        let value: String = restored.query_row("SELECT value FROM fixture", [], |row| row.get(0)).unwrap();
        assert_eq!(value, "recent memory", "committed WAL content was recovered");
    }

    #[test]
    fn monthly_memory_restore_drill_runs_from_the_fake_clock() {
        let fixture = Fixture::new("monthly-memory");
        let root = fixture.0.join("backups/memory");
        let context = fixture.context();
        let db = crate::memory::open_ready_for_runtime(&context).unwrap();
        let january = timestamp("2026-01-31T04:00:00Z");
        let february = timestamp("2026-02-01T05:30:00Z");
        let march = timestamp("2026-03-01T05:30:00Z");
        let task = TaskId::MemoryRestoreTest;
        let nightly = run_scheduled(&fixture, TaskId::MemoryBackup, january);
        assert_eq!(nightly.state, RunState::Succeeded, "{nightly:?}");
        let archive = root.join("qqbot-2026-01-31T04-00-00.zip");

        let before = fs::read(&archive).unwrap();
        let older = root.join("qqbot-2026-01-30T04-00-00.zip");
        fs::copy(&archive, &older).unwrap();
        fs::OpenOptions::new().write(true).open(older).unwrap().set_modified(
            std::time::UNIX_EPOCH + Duration::from_secs(86_400),
        ).unwrap();
        db.execute_batch("CREATE TABLE live_only (value TEXT);").unwrap();
        let completed = run_scheduled(&fixture, task, february);
        assert_eq!(completed.state, RunState::Succeeded, "{completed:?}");
        assert_eq!(fs::read(&archive).unwrap(), before, "the drill preserves its input");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 3, "the throwaway runtime was removed");
        let live = Connection::open(fixture.0.join("data/memory.db")).unwrap();
        assert!(live.prepare("SELECT value FROM live_only").is_ok(), "the live memory stays in place");

        fs::write(&archive, "broken ZIP").unwrap();
        let failed = run_scheduled(&fixture, task, march);
        assert_eq!(failed.state, RunState::Failed, "the drill must fail when restoration fails");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 3, "the failed drill also removes its runtime");
    }

    #[test]
    fn monthly_drill_checks_the_fingerprint_of_the_newest_named_archive() {
        let fixture = Fixture::new("monthly-fingerprint");
        let context = fixture.context();
        let db = crate::memory::open_ready_for_runtime(&context).unwrap();
        db.execute_batch(r#"CREATE TABLE "quoted""table" (value TEXT);
                            INSERT INTO "quoted""table" VALUES ('fixture');"#).unwrap();
        let nightly = run_scheduled(
            &fixture, TaskId::MemoryBackup, timestamp("2026-01-31T04:00:00Z"),
        );
        assert_eq!(nightly.state, RunState::Succeeded, "{nightly:?}");

        let root = fixture.0.join("backups/memory");
        let latest = root.join("qqbot-2026-01-31T04-00-00.zip");
        fs::write(root.join("qqbot-2026-01-30T04-00-00.zip"), "broken older ZIP").unwrap();
        fs::File::options().write(true).open(&latest).unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(86_400)).unwrap();
        db.execute_batch(r#"INSERT INTO "quoted""table" VALUES ('after backup');"#).unwrap();
        let completed = run_scheduled(
            &fixture, TaskId::MemoryRestoreTest, timestamp("2026-02-01T05:30:00Z"),
        );
        assert_eq!(completed.state, RunState::Succeeded, "the filename timestamp selects the archive: {completed:?}");

        // Keep the ZIP and the database file hash valid while altering the expected fingerprint.
        use std::io::{Read, Write};
        let mut archive = zip::ZipArchive::new(fs::File::open(&latest).unwrap()).unwrap();
        let mut database = Vec::new();
        archive.by_name("memory.db").unwrap().read_to_end(&mut database).unwrap();
        let manifest: serde_json::Value = serde_json::from_reader(
            archive.by_name("manifest.json").unwrap(),
        ).unwrap();
        drop(archive);
        for (date, field) in [
            ("2026-03-01T05:30:00Z", "table_rows"),
            ("2026-04-01T05:30:00Z", "schema_sha256"),
        ] {
            let mut manifest = manifest.clone();
            let fingerprint = &mut manifest["memory_fingerprint"];
            assert_eq!(fingerprint["table_rows"]["quoted\"table"], json!(1));
            match field {
                "table_rows" => fingerprint[field]["quoted\"table"] = json!(2),
                _ => fingerprint[field] = json!("different schema digest"),
            }
            let mut writer = zip::ZipWriter::new(fs::File::create(&latest).unwrap());
            writer.start_file("memory.db", zip::write::SimpleFileOptions::default()).unwrap();
            writer.write_all(&database).unwrap();
            writer.start_file("manifest.json", zip::write::SimpleFileOptions::default()).unwrap();
            serde_json::to_writer(&mut writer, &manifest).unwrap();
            writer.finish().unwrap();
            let failed = run_scheduled(&fixture, TaskId::MemoryRestoreTest, timestamp(date));
            assert_eq!(failed.reason.as_deref(), Some("restored memory fingerprint mismatch"),
                "the drill must reject a mismatched {field}: {failed:?}");
            assert_eq!(failed.state, RunState::Failed);
        }
    }

    fn timestamp(utc: &str) -> i64 {
        utc.parse::<jiff::Timestamp>().unwrap().as_millisecond()
    }

    fn run_scheduled(fixture: &Fixture, task: TaskId, at: i64) -> crate::task_runs::RunView {
        use crate::tasks::Clock;
        use std::sync::Arc;

        let lead_hours = if task == TaskId::MemoryRestoreTest { 96 } else { 18 };
        let start = at - lead_hours * 60 * 60 * 1_000;
        let clock = Arc::new(crate::dependency::ManualClock::new(start));
        let context = fixture.context();
        let cfg = context.load_config().unwrap();
        let api = crate::supervisor::task_api_with_clock(&context, &cfg, clock.clone()).unwrap();
        let due = {
            let mut scheduler = api.scheduler.lock().unwrap();
            // Test against explicit UTC slots regardless of the host's configured zone.
            scheduler.set_zone(jiff::tz::TimeZone::UTC, start);
            assert_eq!(scheduler.next_run(task), Some(at), "the next calendar slot must match");
            clock.set(at - 1);
            assert!(!scheduler.tick(clock.now_ms()).iter().any(|slot| slot.task == task));
            clock.set(at);
            let due = scheduler.tick(clock.now_ms()).into_iter().find(|slot| slot.task == task).unwrap();
            assert!(!scheduler.tick(clock.now_ms()).iter().any(|slot| slot.task == task));
            due
        };
        let Trigger::Started(run) = api.dispatcher.on_due(due, &crate::supervisor::desired(&context)) else {
            panic!("scheduled job did not start");
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let view = api.dispatcher.store().get(&run.run_id).unwrap().unwrap();
            if view.state.is_terminal() {
                return view;
            }
            assert!(Instant::now() < deadline, "scheduled job did not finish");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn backup_daily_schedule_refresh_preserves_due_slots_and_applies_changed_time() {
        use crate::tasks::{Schedule, Scheduler};
        let mut scheduler = Scheduler::new(|def| def.id == TaskId::Backup, jiff::tz::TimeZone::UTC, 0);
        let config = json!({"backup":{"time":"06:30"}});
        scheduler.refresh_schedules(&config, 0);
        assert_eq!(
            scheduler.schedule(TaskId::Backup),
            Some(Schedule::Daily {
                hour: 6,
                minute: 30
            })
        );
        assert_eq!(scheduler.next_run(TaskId::Backup), Some(23_400_000));
        scheduler.refresh_schedules(&config, 23_400_000);
        let due = scheduler.tick(23_400_000);
        assert_eq!(
            due.len(),
            1,
            "an unchanged refresh must not consume a due slot"
        );
        assert_eq!(due[0].task, TaskId::Backup);
        assert_eq!(due[0].slot, 23_400_000);
        assert!(scheduler.tick(23_400_000).is_empty());
        scheduler.refresh_schedules(&json!({"backup":{"time":"07:00"}}), 23_400_001);
        assert_eq!(scheduler.next_run(TaskId::Backup), Some(25_200_000));
        scheduler.set_enabled(TaskId::Backup, false, 23_400_002);
        scheduler.refresh_schedules(&json!({"backup":{"time":"08:00"}}), 23_400_002);
        assert_eq!(scheduler.next_run(TaskId::Backup), None);
        scheduler.set_enabled(TaskId::Backup, true, 23_400_003);
        assert_eq!(scheduler.next_run(TaskId::Backup), Some(28_800_000));
    }

    #[test]
    fn scheduled_backup_is_refused_at_admission_while_paused_or_the_schedule_store_is_unreadable() {
        let fixture = Fixture::new("schedule-admission");
        let context = fixture.context();
        let api = crate::supervisor::task_api(&context, &context.load_config().unwrap()).unwrap();
        let def = crate::tasks::task_def(TaskId::Backup);
        let scheduled = |slot: &str| {
            let Trigger::Started(run) = api.dispatcher.start(def, crate::task_runs::RunSource::Scheduled, None, Some(slot), "scheduler") else {
                panic!("scheduled backup was not started")
            };
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                let view = api.dispatcher.store().get(&run.run_id).unwrap().unwrap();
                if view.state.is_terminal() {
                    return view;
                }
                assert!(Instant::now() < deadline, "scheduled backup did not finish");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        // Paused after the scheduler last refreshed: admission reads the pause afresh.
        crate::schedule::ScheduleStore::new(&context).set_system_paused("backup", true).unwrap();
        let paused = scheduled("scheduled:backup:1");
        assert_eq!(paused.state, crate::task_runs::RunState::Cancelled, "{paused:?}");
        assert!(paused.reason.as_deref().unwrap_or("").contains("paused"), "{paused:?}");

        fs::write(fixture.0.join("data/schedule.json"), "not json").unwrap();
        let unreadable = scheduled("scheduled:backup:2");
        assert_eq!(unreadable.state, crate::task_runs::RunState::Cancelled, "{unreadable:?}");
        assert!(unreadable.reason.as_deref().unwrap_or("").contains("schedule store unavailable"), "{unreadable:?}");
    }


    impl Fixture {
        fn new(name: &str) -> Self {
            let root = crate::install_root::development_root(std::env::temp_dir().join(format!(
                "her-backup-{name}-{}-{}",
                std::process::id(),
                crate::parity_clock::now_ms()
            )));
            for path in [
                "config",
                "data",
                "resources/roles",
                "resources/patches/nested",
                "resources/docs",
            ] {
                fs::create_dir_all(root.join(path)).unwrap();
            }
            fs::write(root.join("config/config.json"), serde_json::to_vec(&json!({"consoleToken":"backup-fixture", "backup":{}, "tasks":{"nodePath":root.join("missing-node"),"installRoot":root}})).unwrap()).unwrap();
            fs::write(root.join("data/social-v2.json"), "{}").unwrap();
            fs::write(root.join("dependencies.json"), r#"{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#).unwrap();
            Self(root)
        }
        fn context(&self) -> RuntimeContext {
            RuntimeContext::from_root(&self.0).unwrap()
        }
        fn run(&self, request: &str) -> crate::task_runs::RunView {
            self.run_task(crate::tasks::task_def(TaskId::Backup), request)
        }
        fn run_task(
            &self,
            def: &'static crate::tasks::TaskDef,
            request: &str,
        ) -> crate::task_runs::RunView {
            let context = self.context();
            let api =
                crate::supervisor::task_api(&context, &context.load_config().unwrap()).unwrap();
            let Trigger::Started(run) = api.dispatcher.start(
                def,
                crate::task_runs::RunSource::Manual,
                Some(request),
                None,
                "fixture",
            ) else {
                panic!("backup refused")
            };
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                let view = api.dispatcher.store().get(&run.run_id).unwrap().unwrap();
                if view.state.is_terminal() {
                    return view;
                }
                assert!(Instant::now() < deadline, "backup did not finish");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn backup_retention_keeps_all_recent_archives_and_preserves_an_aged_verified_backup_on_failure()
    {
        let fixture = Fixture::new("age-retention");
        Connection::open(fixture.0.join("data/memory.db"))
            .unwrap()
            .execute_batch("CREATE TABLE memory(content TEXT);")
            .unwrap();
        let destination = fixture.0.join("backups");
        fs::create_dir(&destination).unwrap();
        let now = std::time::UNIX_EPOCH
            + Duration::from_millis(crate::parity_clock::now_ms().max(0) as u64);
        let mut recent = Vec::new();
        for day in 1..=11 {
            let path = destination.join(format!("qqbot-2026-01-{day:02}T04-00-00.zip"));
            let file = fs::File::create(&path).unwrap();
            file.set_modified(now - Duration::from_secs(6 * 86_400))
                .unwrap();
            recent.push(path);
        }
        let expired = destination.join("qqbot-2020-01-01T04-00-00.zip");
        fs::File::create(&expired)
            .unwrap()
            .set_modified(now - Duration::from_secs(8 * 86_400))
            .unwrap();
        let unrelated = destination.join("personal.zip");
        let mut personal = fs::File::create(&unrelated).unwrap();
        use std::io::Write;
        personal.write_all(b"unrelated archive").unwrap();
        personal
            .set_modified(now - Duration::from_secs(8 * 86_400))
            .unwrap();
        drop(personal);
        let context = fixture.context();
        let newest = super::create(&context, &|| Ok(())).unwrap();
        assert!(
            recent.iter().all(|path| path.is_file()),
            "retention is by age, not an archive count"
        );
        assert!(!expired.exists());
        assert_eq!(fs::read(&unrelated).unwrap(), b"unrelated archive");
        fs::OpenOptions::new()
            .write(true)
            .open(&newest)
            .unwrap()
            .set_modified(now - Duration::from_secs(8 * 86_400))
            .unwrap();
        fs::write(fixture.0.join("data/memory.db"), b"corrupt database").unwrap();
        assert!(super::create(&context, &|| Ok(())).is_err());
        super::verify_archive(&newest, &|| Ok(()))
            .expect("failed backup must preserve even an aged verified archive");
    }

    #[test]
    fn concurrent_backups_share_destination_and_keep_recent_verified_archives() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            mpsc,
        };
        let fixture = Fixture::new("concurrent");
        Connection::open(fixture.0.join("data/memory.db"))
            .unwrap()
            .execute_batch("CREATE TABLE memory(content TEXT);")
            .unwrap();
        let config_path = fixture.0.join("config/config.json");
        let mut config: serde_json::Value =
            serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
        config["backup"] = json!({"keepDays":1});
        fs::write(config_path, serde_json::to_vec(&config).unwrap()).unwrap();
        let destination = fixture.0.join("backups");
        fs::create_dir(&destination).unwrap();
        let other = Fixture::new("concurrent-other-runtime");
        Connection::open(other.0.join("data/memory.db"))
            .unwrap()
            .execute_batch("CREATE TABLE memory(content TEXT);")
            .unwrap();
        let other_config = other.0.join("config/config.json");
        let mut config: serde_json::Value =
            serde_json::from_slice(&fs::read(&other_config).unwrap()).unwrap();
        config["backup"] = json!({"dir":destination, "keepDays":1});
        fs::write(other_config, serde_json::to_vec(&config).unwrap()).unwrap();
        fs::write(destination.join("qqbot-2020-01-01T00-00-00.zip"), "old").unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(destination.join("qqbot-2020-01-01T00-00-00.zip"))
            .unwrap()
            .set_modified(
                std::time::UNIX_EPOCH
                    + Duration::from_millis(crate::parity_clock::now_ms().max(0) as u64)
                    - Duration::from_secs(8 * 86_400),
            )
            .unwrap();
        fs::write(destination.join("personal.zip"), "unrelated").unwrap();
        let (published_tx, published_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (second_tx, second_rx) = mpsc::channel();
        std::thread::scope(|scope| {
            let first_context = fixture.context();
            let first_destination = &destination;
            let first = scope.spawn(move || {
                let paused = AtomicBool::new(false);
                super::create(&first_context, &|| {
                    let archives = fs::read_dir(first_destination)
                        .unwrap()
                        .filter_map(Result::ok)
                        .filter(|e| e.file_name().to_string_lossy().starts_with("qqbot-"))
                        .count();
                    if archives >= 2 && !paused.swap(true, Ordering::SeqCst) {
                        published_tx.send(()).unwrap();
                        release_rx.recv_timeout(Duration::from_secs(10)).unwrap();
                    }
                    Ok(())
                })
            });
            published_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            let second = scope.spawn(|| {
                second_tx
                    .send(super::create(&other.context(), &|| Ok(())))
                    .unwrap();
            });
            let early = second_rx.recv_timeout(Duration::from_millis(500)).ok();
            release_tx.send(()).unwrap();
            let first = first.join().unwrap();
            second.join().unwrap();
            let second = early.unwrap_or_else(|| second_rx.recv().unwrap());
            assert!(first.is_ok(), "first backup: {first:?}");
            assert!(second.is_ok(), "second backup: {second:?}");
        });
        let archives: Vec<_> = fs::read_dir(&destination)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("qqbot-")
            })
            .collect();
        assert_eq!(
            archives.len(),
            2,
            "concurrent retention must keep both recent archives"
        );
        for archive in &archives {
            super::verify_archive(archive, &|| Ok(())).unwrap();
        }
        assert_eq!(
            fs::read_to_string(destination.join("personal.zip")).unwrap(),
            "unrelated"
        );
    }

    #[test]
    fn backup_refuses_redirected_sqlite_sidecars() {
        let fixture = Fixture::new("redirected-sidecars");
        let outside = Fixture::new("sidecar-outside");
        let sentinel = outside.0.join("sentinel");
        fs::write(&sentinel, b"outside must remain unchanged").unwrap();
        Connection::open(fixture.0.join("data/memory.db"))
            .unwrap()
            .execute_batch("CREATE TABLE memory(content TEXT);")
            .unwrap();
        Connection::open(fixture.0.join("data/conversations.db"))
            .unwrap()
            .execute_batch("CREATE TABLE turns(content TEXT);")
            .unwrap();
        for database in ["memory.db", "conversations.db"] {
            for suffix in ["-wal", "-shm", "-journal"] {
                let sidecar = fixture.0.join(format!("data/{database}{suffix}"));
                #[cfg(windows)]
                {
                    let output = crate::subprocess::command_without_console("cmd.exe")
                        .args(["/d", "/c", "mklink", "/J"])
                        .arg(sidecar.to_str().unwrap().replace('/', "\\"))
                        .arg(outside.0.to_str().unwrap().replace('/', "\\"))
                        .output()
                        .expect("junction helper must start and be reaped");
                    if !output.status.success() {
                        eprintln!(
                            "SKIP: cannot create unelevated sidecar junction {suffix}: {}",
                            String::from_utf8_lossy(&output.stderr)
                        );
                        return;
                    }
                }
                #[cfg(unix)]
                if let Err(error) = std::os::unix::fs::symlink(&sentinel, &sidecar) {
                    eprintln!("SKIP: cannot create sidecar symlink {suffix}: {error}");
                    return;
                }
                let result = super::create(&fixture.context(), &|| Ok(()));
                #[cfg(windows)]
                fs::remove_dir(&sidecar).unwrap();
                #[cfg(unix)]
                fs::remove_file(&sidecar).unwrap();
                let error = result.expect_err("backup must refuse redirected SQLite sidecars");
                assert!(
                    error.contains(if database == "memory.db" {
                        "selected memory database is unavailable"
                    } else {
                        "selected conversation database is unavailable"
                    }),
                    "{suffix}: {error}"
                );
                assert_eq!(
                    fs::read(&sentinel).unwrap(),
                    b"outside must remain unchanged"
                );
                eprintln!("redirected sidecar refused: {suffix}");
            }
        }
    }

    #[test]
    fn backup_retries_a_concurrent_writer_and_bounds_snapshot_time() {
        use std::{cell::Cell, sync::mpsc};
        let fixture = Fixture::new("concurrent-writer");
        let writer = Connection::open(fixture.0.join("data/memory.db")).unwrap();
        writer.busy_timeout(Duration::from_secs(5)).unwrap();
        writer.execute_batch("CREATE TABLE memory(content TEXT); INSERT INTO memory VALUES('before'); BEGIN EXCLUSIVE; INSERT INTO memory VALUES('writer commit');").unwrap();
        let (attempt_tx, attempt_rx) = mpsc::channel();
        let writer = std::thread::spawn(move || {
            attempt_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            std::thread::sleep(Duration::from_millis(300));
            writer.execute_batch("COMMIT;").unwrap();
            writer
        });
        let checks = Cell::new(0);
        let path = super::create(&fixture.context(), &|| {
            checks.set(checks.get() + 1);
            if checks.get() == 2 {
                attempt_tx.send(()).unwrap();
            }
            Ok(())
        });
        let writer = writer.join().unwrap();
        let path = path.expect("backup must recover after the concurrent writer commits");
        super::verify_archive(&path, &|| Ok(())).unwrap();
        let mut archive = zip::ZipArchive::new(fs::File::open(path).unwrap()).unwrap();
        let snapshot = fixture.0.join("writer-snapshot.db");
        std::io::copy(
            &mut archive.by_name("memory.db").unwrap(),
            &mut fs::File::create(&snapshot).unwrap(),
        )
        .unwrap();
        let copy = Connection::open(snapshot).unwrap();
        assert_eq!(
            copy.query_row(
                "SELECT count(*) FROM memory WHERE content='writer commit'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
        drop((copy, archive));

        // Direct callers may have no cancellation deadline. A writer that never lets
        // readers in must still produce a bounded failure, preserving the good archive.
        writer
            .execute_batch("BEGIN EXCLUSIVE; INSERT INTO memory VALUES('never committed');")
            .unwrap();
        let (release_tx, release_rx) = mpsc::channel();
        let blocked_writer = std::thread::spawn(move || {
            let _ = release_rx.recv_timeout(Duration::from_secs(32));
            writer.execute_batch("ROLLBACK;").unwrap();
        });
        let started = Instant::now();
        let result = super::create(&fixture.context(), &|| Ok(()));
        let elapsed = started.elapsed();
        let _ = release_tx.send(());
        blocked_writer.join().unwrap();
        let error = result.expect_err("an indefinitely busy source must time out");
        assert!(error.contains("memory online backup timed out"), "{error}");
        assert!(
            elapsed < Duration::from_secs(32),
            "snapshot deadline was not enforced: {elapsed:?}"
        );
        assert_eq!(
            fs::read_dir(fixture.0.join("backups"))
                .unwrap()
                .filter(|e| e.as_ref().unwrap().file_name() != super::DESTINATION_LOCK)
                .count(),
            1
        );
    }

    #[test]
    fn backup_job_archives_selected_runtime_and_committed_wal_without_node() {
        let fixture = Fixture::new("selected's-runtime");
        let db = Connection::open(fixture.0.join("data/memory.db")).unwrap();
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; CREATE TABLE memory(content TEXT); INSERT INTO memory VALUES('committed in WAL');").unwrap();
        let conversations = Connection::open(fixture.0.join("data/conversations.db")).unwrap();
        conversations.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA wal_autocheckpoint=0; CREATE TABLE turns(content TEXT); INSERT INTO turns VALUES('conversation committed in WAL');").unwrap();
        assert!(
            fs::metadata(fixture.0.join("data/conversations.db-wal"))
                .unwrap()
                .len()
                > 0
        );
        fs::write(fixture.0.join("resources/roles/main.md"), "selected role").unwrap();
        fs::write(fixture.0.join("resources/patches/nested/fix.txt"), "patch").unwrap();
        fs::write(fixture.0.join("resources/docs/guide.md"), "guide").unwrap();
        fs::write(fixture.0.join("resources/说明.md"), "readme").unwrap();
        fs::write(fixture.0.join("data/ignored.jsonl"), "not state").unwrap();
        let done = fixture.run("backup-selected-01");
        assert_eq!(done.state, RunState::Succeeded, "{done:?}");
        assert!(done.pid.is_none(), "backup is an in-process Rust action");
        let archives: Vec<_> = fs::read_dir(fixture.0.join("backups"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.file_name().unwrap() != super::DESTINATION_LOCK)
            .collect();
        assert_eq!(archives.len(), 1);
        let mut archive = zip::ZipArchive::new(fs::File::open(&archives[0]).unwrap()).unwrap();
        let mut names: Vec<_> = archive.file_names().map(|n| n.unwrap().into_owned()).collect();
        names.sort();
        assert_eq!(
            names,
            [
                "config.json",
                "conversations.db",
                "docs/guide.md",
                "manifest.json",
                "memory.db",
                "patches/nested/fix.txt",
                "state/social-v2.json",
                "说明.md"
            ]
        );
        let snapshot = fixture.0.join("snapshot.db");
        std::io::copy(
            &mut archive.by_name("memory.db").unwrap(),
            &mut fs::File::create(&snapshot).unwrap(),
        )
        .unwrap();
        let copy = Connection::open(snapshot).unwrap();
        assert_eq!(
            copy.query_row("SELECT content FROM memory", [], |r| r.get::<_, String>(0))
                .unwrap(),
            "committed in WAL"
        );
        assert_eq!(
            copy.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))
                .unwrap(),
            "ok"
        );
        let snapshot = fixture.0.join("conversation-snapshot.db");
        std::io::copy(
            &mut archive.by_name("conversations.db").unwrap(),
            &mut fs::File::create(&snapshot).unwrap(),
        )
        .unwrap();
        let copy = Connection::open(snapshot).unwrap();
        assert_eq!(
            copy.query_row("SELECT content FROM turns", [], |r| r.get::<_, String>(0))
                .unwrap(),
            "conversation committed in WAL"
        );
        assert!(super::verify_archive(&archives[0], &|| Ok(()))
            .unwrap()
            .files
            .contains_key("conversations.db"));
    }

    #[test]
    fn backup_settings_select_destination_state_and_prune_only_legacy_archives() {
        let fixture = Fixture::new("settings");
        Connection::open(fixture.0.join("data/memory.db"))
            .unwrap()
            .execute_batch("CREATE TABLE memory(content TEXT);")
            .unwrap();
        let destination = fixture.0.join("backup's destination");
        fs::create_dir(&destination).unwrap();
        let old = [
            "qqbot-2026-01-01T04-00-00.zip",
            "qqbot-2026-01-02T04-00-00.zip",
            "qqbot-2026-01-03T04-00-00.zip",
        ];
        let now = std::time::UNIX_EPOCH
            + Duration::from_millis(crate::parity_clock::now_ms().max(0) as u64);
        for (i, name) in old.iter().enumerate() {
            let file = fs::File::create(destination.join(name)).unwrap();
            file.set_modified(now - Duration::from_secs([8, 3, 1][i] * 86_400))
                .unwrap();
        }
        fs::write(destination.join("qqbot-personal.zip"), "unrelated").unwrap();
        fs::create_dir(destination.join("qqbot-2026-01-04T04-00-00.zip")).unwrap();
        let config_path = fixture.0.join("config/config.json");
        let mut config: serde_json::Value =
            serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
        config["backup"] =
            json!({"dir":"backup's destination", "keepDays":2, "includeState":false});
        fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
        let done = fixture.run("backup-settings-01");
        assert_eq!(done.state, RunState::Succeeded, "{done:?}");
        assert!(
            !destination.join(old[0]).exists(),
            "configured destination must be pruned"
        );
        assert!(!destination.join(old[1]).exists());
        assert!(
            destination.join(old[2]).is_file(),
            "the retained legacy archive keeps its name"
        );
        assert!(destination.join("qqbot-personal.zip").exists());
        assert!(destination.join("qqbot-2026-01-04T04-00-00.zip").is_dir());
        let new = fs::read_dir(&destination)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| {
                p.is_file()
                    && p.file_name().unwrap() != old[2]
                    && p.file_name().unwrap() != "qqbot-personal.zip"
                    && p.file_name().unwrap() != super::DESTINATION_LOCK
            })
            .unwrap();
        let archive = zip::ZipArchive::new(fs::File::open(new).unwrap()).unwrap();
        assert!(!archive.file_names().any(|name| name.unwrap().starts_with("state/")));
        assert!(
            !fixture.0.join("backups").exists(),
            "no write to the default destination"
        );
        drop(archive);

        let absolute = fixture.0.join("absolute destination");
        config["backup"] = json!({"dir":absolute, "keepDays":1});
        fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
        assert_eq!(fixture.run("backup-settings-02").state, RunState::Succeeded);
        assert_eq!(
            fs::read_dir(absolute)
                .unwrap()
                .filter(|e| e.as_ref().unwrap().file_name() != super::DESTINATION_LOCK)
                .count(),
            1
        );
    }

    #[test]
    fn verification_rejects_hash_mismatch_missing_extra_duplicate_and_corrupt_database() {
        use super::verify_archive;
        use sha2::{Digest, Sha256};
        use std::io::{Read, Write};
        let fixture = Fixture::new("verification");
        Connection::open(fixture.0.join("data/memory.db"))
            .unwrap()
            .execute_batch("CREATE TABLE memory(content TEXT);")
            .unwrap();
        Connection::open(fixture.0.join("data/conversations.db"))
            .unwrap()
            .execute_batch("CREATE TABLE turns(content TEXT);")
            .unwrap();
        let path = super::create(&fixture.context(), &|| Ok(())).unwrap();
        let manifest = verify_archive(&path, &|| Ok(())).unwrap();
        assert_eq!(manifest.version, 1);
        assert_eq!(
            manifest.files["state/social-v2.json"].sha256,
            "44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a"
        );
        let mut archive = zip::ZipArchive::new(fs::File::open(&path).unwrap()).unwrap();
        let original: Vec<_> = (0..archive.len())
            .map(|i| {
                let mut file = archive.by_index(i).unwrap();
                let name = file.name().unwrap().into_owned();
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes).unwrap();
                (name, bytes)
            })
            .collect();
        drop(archive);
        for case in [
            "hash",
            "missing",
            "extra",
            "duplicate",
            "database",
            "conversation-database",
            "manifest",
            "traversal",
        ] {
            let mut files = original.clone();
            match case {
                "hash" => {
                    files
                        .iter_mut()
                        .find(|(n, _)| n == "config.json")
                        .unwrap()
                        .1[0] ^= 1
                }
                "missing" => files.retain(|(n, _)| n != "config.json"),
                "extra" => files.push(("extra.txt".into(), b"unexpected".to_vec())),
                "duplicate" => {
                    let dup_bytes = files
                        .iter()
                        .find(|(n, _)| n == "config.json")
                        .unwrap()
                        .1
                        .clone();
                    files.push(("xconfig.txt".into(), dup_bytes));
                }
                "database" | "conversation-database" => {
                    let name = if case == "database" {
                        "memory.db"
                    } else {
                        "conversations.db"
                    };
                    let bytes = b"not a SQLite database".to_vec();
                    files.iter_mut().find(|(n, _)| n == name).unwrap().1 = bytes.clone();
                    let (_, raw) = files
                        .iter_mut()
                        .find(|(n, _)| n == "manifest.json")
                        .unwrap();
                    let mut value: serde_json::Value = serde_json::from_slice(raw).unwrap();
                    value["files"][name] =
                        json!({"size":bytes.len(), "sha256":format!("{:x}", Sha256::digest(&bytes))});
                    *raw = serde_json::to_vec(&value).unwrap();
                }
                "manifest" => files.retain(|(n, _)| n != "manifest.json"),
                "traversal" => files.push(("../escaped.txt".into(), b"unsafe".to_vec())),
                _ => unreachable!(),
            }
            let damaged = fixture.0.join(format!("damaged-{case}.zip"));
            let mut writer = zip::ZipWriter::new(fs::File::create(&damaged).unwrap());
            for (name, bytes) in files {
                writer
                    .start_file(name, zip::write::SimpleFileOptions::default())
                    .unwrap();
                writer.write_all(&bytes).unwrap();
            }
            writer.finish().unwrap();
            if case == "duplicate" {
                let mut raw = fs::read(&damaged).unwrap();
                let mut replaced = 0usize;
                for pos in 0..=raw.len().saturating_sub(b"xconfig.txt".len()) {
                    if &raw[pos..pos + b"xconfig.txt".len()] == b"xconfig.txt" {
                        raw[pos..pos + b"xconfig.txt".len()].copy_from_slice(b"config.json");
                        replaced += 1;
                    }
                }
                assert_eq!(replaced, 2, "expected local and central directory headers");
                fs::write(&damaged, raw).unwrap();
            }
            let error = verify_archive(&damaged, &|| Ok(())).expect_err(case);
            if case == "duplicate" {
                assert!(error.contains("duplicate"), "{error}");
            }
            if case == "hash" {
                assert!(error.contains("hash mismatch"), "{error}");
            }
            if case == "database" || case == "conversation-database" {
                assert!(error.contains("integrity check"), "{error}");
            }
        }
        assert!(!fixture.0.join("escaped.txt").exists());
    }

    #[test]
    fn failed_or_cancelled_backup_keeps_existing_archives_and_cleans_staging() {
        let fixture = Fixture::new("failure");
        fs::create_dir(fixture.0.join("backups")).unwrap();
        let previous = fixture.0.join("backups/qqbot-2026-01-01T04-00-00.zip");
        fs::write(&previous, "previous successful archive sentinel").unwrap();
        fs::write(fixture.0.join("data/memory.db"), "corrupt database").unwrap();
        let done = fixture.run("backup-corrupt-01");
        assert_eq!(
            (done.state, done.exit_code),
            (RunState::Failed, Some(1)),
            "{done:?}"
        );
        assert!(
            done.reason
                .as_deref()
                .unwrap()
                .contains("memory online backup"),
            "{done:?}"
        );
        assert_eq!(
            fs::read_to_string(previous).unwrap(),
            "previous successful archive sentinel"
        );
        assert_eq!(fs::read_dir(fixture.0.join("backups")).unwrap().count(), 1);
        assert!(
            super::create(&fixture.context(), &|| Err("cancelled by caller".into()))
                .unwrap_err()
                .contains("cancelled")
        );
        assert_eq!(fs::read_dir(fixture.0.join("backups")).unwrap().count(), 1);
    }

    #[test]
    fn backup_preserves_utf16_readme_bytes() {
        use std::io::Read;
        let fixture = Fixture::new("utf16-readme");
        Connection::open(fixture.0.join("data/memory.db"))
            .unwrap()
            .execute_batch("CREATE TABLE memory(content TEXT);")
            .unwrap();
        let bytes = [0xff, 0xfe, b'R', 0, b'\r', 0, b'\n', 0];
        fs::write(fixture.0.join("resources/说明.md"), bytes).unwrap();
        let path = super::create(&fixture.context(), &|| Ok(())).unwrap();
        let mut archive = zip::ZipArchive::new(fs::File::open(path).unwrap()).unwrap();
        let mut restored = Vec::new();
        archive
            .by_name("说明.md")
            .unwrap()
            .read_to_end(&mut restored)
            .unwrap();
        assert_eq!(restored, bytes);
    }

    #[test]
    fn backup_job_timeout_is_recorded_without_publishing_an_archive() {
        static EXPIRED: crate::tasks::TaskDef = crate::tasks::TaskDef {
            timeout: Duration::ZERO,
            ..crate::tasks::REGISTRY[3]
        };
        let fixture = Fixture::new("timeout");
        assert_eq!(EXPIRED.id, TaskId::Backup);
        let done = fixture.run_task(&EXPIRED, "backup-timeout-01");
        assert_eq!((done.state, done.exit_code), (RunState::Failed, Some(1)));
        assert!(done.reason.unwrap().contains("timed out"));
        assert!(!fixture.0.join("backups").exists());
    }

    fn claimed_notices(fixture: &Fixture) -> std::collections::BTreeSet<String> {
        match fs::read(fixture.0.join("data/backup-notices.json")) {
            Ok(bytes) => serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["seen"]
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Default::default(),
            Err(error) => panic!("notice state unreadable: {error}"),
        }
    }

    fn record_run(
        store: &crate::task_runs::TaskStore,
        source: crate::task_runs::RunSource,
        request: &str,
        at: i64,
        finish: crate::task_runs::Finish,
    ) -> String {
        let crate::task_runs::Claim::Started(run) =
            store.claim("backup", source, Some(request), None, "fixture", at)
        else {
            panic!("fixture run refused")
        };
        let id = run.run_id().to_owned();
        run.finish(finish, at + 1).unwrap();
        id
    }

    #[test]
    fn missed_memory_slots_are_recorded_and_alerted_once_after_restart() {
        use crate::task_runs::{RunQuery, RunSource};
        use crate::tasks::Clock;

        let fixture = Fixture::new("missed-memory-slots");
        let context = fixture.context();
        let mut config = context.load_config().unwrap();
        config["time"] = json!({"zone":"UTC"});
        let start = timestamp("2026-02-01T03:59:00Z");
        let clock = std::sync::Arc::new(crate::dependency::ManualClock::new(start));
        let task_api = || crate::supervisor::task_api_with_clock(&context, &config, clock.clone()).unwrap();
        let observe = |api: &crate::console_schedule::TasksApi| {
            super::monitor_notices(&context, &config, api.dispatcher.store(), clock.now_ms())
                .unwrap();
        };
        observe(&task_api());
        // No scheduler ran while either calendar slot elapsed.
        clock.set(timestamp("2026-02-01T05:30:59Z"));
        let api = task_api();
        observe(&api);
        assert!(api.dispatcher.store().list(&RunQuery {
            task: Some(TaskId::MemoryRestoreTest.as_str().into()),
            before: None,
            limit: None,
        }).unwrap().runs.is_empty(), "the drill still has its minute of grace");
        drop(api);

        clock.set(timestamp("2026-02-01T05:31:00Z"));
        let api = task_api();
        observe(&api);
        observe(&api);
        for (task, slot) in [
            (TaskId::MemoryBackup, timestamp("2026-02-01T04:00:00Z")),
            (TaskId::MemoryRestoreTest, timestamp("2026-02-01T05:30:00Z")),
        ] {
            let name = task.as_str();
            let runs = api.dispatcher.store().list(&RunQuery {
                task: Some(name.into()),
                before: None,
                limit: None,
            }).unwrap().runs;
            assert_eq!(runs.len(), 1, "one history entry for each missed memory slot: {name}");
            let run = &runs[0];
            assert_eq!((run.source, run.state, run.queued_at), (RunSource::Scheduled, RunState::Cancelled, slot));
            assert!(run.started_at.is_none());
            assert!(run.reason.as_deref().unwrap().contains("missed"));
            let notices = context.read_optional_text(
                crate::runtime::RuntimeArea::Data,
                &format!("{name}-notices.json"),
            ).unwrap().unwrap();
            let notices: serde_json::Value = serde_json::from_str(&notices).unwrap();
            assert_eq!(notices["seen"].as_object().unwrap().keys().collect::<Vec<_>>(),
                [&format!("{name}-missed-{slot}")]);
        }
    }

    #[test]
    fn ten_missed_nights_deliver_memory_recovery_notices() {
        let fixture = Fixture::new("ten-missed-nights");
        let context = fixture.context();
        let mut config = context.load_config().unwrap();
        config["time"] = json!({"zone":"UTC"});
        let api = crate::supervisor::task_api(&context, &config).unwrap();
        let store = api.dispatcher.store();
        let start = timestamp("2026-01-31T06:00:00Z");
        let restart = timestamp("2026-02-10T06:00:00Z");
        let mut limiter = crate::admin_alert::AlertLimiter::new();
        let mut delivered = Vec::new();
        let record_delivery = |key: &str, body: &str| {
            if limiter.check("backup-fixture", key, restart).is_send() {
                delivered.push(crate::admin_alert::prepare_body(body, str::to_owned));
            }
        };

        super::monitor_notices_with(&context, &config, store, start, |_, _| {
            panic!("first observation must stay quiet");
        })
        .unwrap();
        super::monitor_notices_with(&context, &config, store, restart, record_delivery).unwrap();
        assert!(
            delivered.iter().any(|body| body.contains("Memory backup missed")),
            "ten full-backup misses must leave room for the memory backup notice"
        );
        assert!(
            delivered.iter().any(|body| body.contains("Memory restore test missed")),
            "ten full-backup misses must leave room for the restore test notice"
        );
        assert_eq!(delivered.len(), 1, "one missed-slots notice per pass");
        assert_eq!(delivered[0].matches("10 missed slots.").count(), 2);
        super::monitor_notices_with(&context, &config, store, restart, |_, _| {
            panic!("already reported slots must stay quiet");
        })
        .unwrap();
    }

    #[test]
    fn queued_memory_run_recovered_as_unknown_alerts_once() {
        use crate::task_runs::{Claim, RunSource};
        use crate::tasks::Due;

        let fixture = Fixture::new("queued-memory-run");
        let context = fixture.context();
        let mut config = context.load_config().unwrap();
        config["time"] = json!({"zone":"UTC"});
        config["tasks"]["backup"] = json!({"enabled":false});
        let start = timestamp("2026-02-01T03:59:00Z");
        let clock = std::sync::Arc::new(crate::dependency::ManualClock::new(start));
        let task_api = || {
            crate::supervisor::task_api_with_clock(&context, &config, clock.clone()).unwrap()
        };
        let api = task_api();
        let store = api.dispatcher.store();
        let no_notice = |_: &str, _: &str| {
            panic!("expected no backup notice");
        };
        super::monitor_notices_with(&context, &config, store, start, no_notice).unwrap();

        let claim = |due: Due| {
            let Claim::Started(run) = store.claim(
                due.task.as_str(),
                RunSource::Scheduled,
                None,
                Some(&due.dedup_key()),
                "scheduler",
                due.slot,
            ) else {
                panic!("fixture slot claim failed");
            };
            run
        };
        let queued_slot = timestamp("2026-02-01T04:00:00Z");
        let queued = claim(Due {
            task: TaskId::MemoryBackup,
            slot: queued_slot,
        });
        let queued_id = queued.run_id().to_owned();
        super::monitor_notices_with(&context, &config, store, queued_slot + 60_000, no_notice)
            .unwrap();

        let drill_slot = timestamp("2026-02-01T05:30:00Z");
        let mut drill = claim(Due {
            task: TaskId::MemoryRestoreTest,
            slot: drill_slot,
        });
        drill.mark_running(None, drill_slot).unwrap();
        let drill_id = drill.run_id().to_owned();
        queued.simulate_crash();
        drill.simulate_crash();
        drop(api);

        let restart = drill_slot + 60_000;
        clock.set(restart);
        let api = task_api();
        let store = api.dispatcher.store();
        for (id, started_at) in [(&queued_id, None), (&drill_id, Some(drill_slot))] {
            let recovered = store.get(id).unwrap().unwrap();
            assert_eq!(
                (recovered.state, recovered.started_at),
                (RunState::Unknown, started_at)
            );
        }

        let mut notices = Vec::new();
        super::monitor_notices_with(&context, &config, store, restart, |key, _| {
            notices.push(key.to_owned());
        })
        .unwrap();
        assert_eq!(
            notices,
            [format!("memory-backup-missed-{queued_slot}")],
            "only the recovered run that never started must alert"
        );
        assert_eq!(store.list(&Default::default()).unwrap().runs.len(), 2);
        super::monitor_notices_with(&context, &config, store, restart + 60_000, no_notice).unwrap();
    }

    #[test]
    fn unreadable_schedule_preserves_missed_memory_slots_across_restart() {
        use crate::runtime::RuntimeArea;

        let fixture = Fixture::new("unreadable-schedule");
        let context = fixture.context();
        let mut config = context.load_config().unwrap();
        config["time"] = json!({"zone":"UTC"});
        crate::schedule::ScheduleStore::new(&context)
            .set_system_paused("backup", true)
            .unwrap();
        let schedule_path = fixture.0.join("data/schedule.json");
        let readable_schedule = fs::read(&schedule_path).unwrap();
        let start = timestamp("2026-02-01T03:59:00Z");
        let restart = timestamp("2026-02-01T05:31:00Z");
        let no_notice = |_: &str, _: &str| {
            panic!("expected no backup notice");
        };
        let api = crate::supervisor::task_api(&context, &config).unwrap();
        super::monitor_notices_with(&context, &config, api.dispatcher.store(), start, no_notice)
            .unwrap();
        drop(api);
        let saved_state = || {
            [
                "backup-notices.json",
                "memory-backup-notices.json",
                "memory-restore-test-notices.json",
            ]
            .map(|file| {
                context
                    .read_optional_text(RuntimeArea::Data, file)
                    .unwrap()
                    .unwrap()
            })
        };
        let before = saved_state();
        fs::write(&schedule_path, b"not json").unwrap();
        let api = crate::supervisor::task_api(&context, &config).unwrap();
        let store = api.dispatcher.store();
        let unreadable = super::monitor_notices_with(&context, &config, store, restart, no_notice);
        assert_eq!(
            saved_state(),
            before,
            "an unreadable schedule must preserve the notice cursors and signatures"
        );
        assert!(unreadable.is_err());

        fs::write(&schedule_path, readable_schedule).unwrap();
        let mut notices = Vec::new();
        super::monitor_notices_with(&context, &config, store, restart + 60_000, |_, body| {
            notices.push(body.to_owned());
        })
        .unwrap();
        assert_eq!(notices.len(), 1);
        assert!(notices[0].contains("Memory backup missed"));
        assert!(notices[0].contains("Memory restore test missed"));
        assert_eq!(store.list(&Default::default()).unwrap().runs.len(), 2);
        super::monitor_notices_with(&context, &config, store, restart + 120_000, no_notice)
            .unwrap();
    }

    struct NoticeFixture {
        fixture: Fixture,
        config_path: PathBuf,
        context: RuntimeContext,
        config: serde_json::Value,
        schedule: crate::tasks::Schedule,
        zone: jiff::tz::TimeZone,
    }

    fn notice_fixture(name: &str) -> NoticeFixture {
        let fixture = Fixture::new(name);
        let config_path = fixture.0.join("config/config.json");
        let mut config: serde_json::Value =
            serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
        config["backup"] = json!({"time":"04:00"});
        config["tasks"]["backup"] = json!({"enabled":true});
        fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
        let context = fixture.context();
        let config = context.load_config().unwrap();
        let zone = crate::local_time::configured_zone(&config);
        let schedule =
            crate::tasks::configured_schedule(crate::tasks::task_def(TaskId::Backup), &config);
        NoticeFixture {
            fixture,
            config_path,
            context,
            config,
            schedule,
            zone,
        }
    }

    #[test]
    fn backup_notice_first_observation_starts_now_and_later_occurrences_alert_once() {
        use crate::task_runs::{Finish, RunSource};
        let NoticeFixture {
            fixture,
            config_path,
            context,
            config,
            schedule,
            zone,
        } = notice_fixture("first-observation");
        let first_slot =
            crate::tasks::next_due(schedule, crate::parity_clock::now_ms(), &zone).unwrap();
        // Anchor 10 minutes past a scheduled slot so `now..=now + 180_000` always has
        // >22 hours of headroom before the next daily slot across timezones and DST.
        let now = first_slot + 600_000;
        let days = |n: u64| Duration::from_secs(n * 86_400);
        let wall = std::time::UNIX_EPOCH + Duration::from_millis(now as u64);
        fs::File::options()
            .write(true)
            .open(&config_path)
            .unwrap()
            .set_modified(wall - days(9))
            .unwrap();
        let api = crate::supervisor::task_api(&context, &config).unwrap();
        let store = api.dispatcher.store();
        let failed = |reason: &str| Finish::Failed {
            exit_code: Some(1),
            reason: reason.into(),
        };
        // History from before this supervisor ever observed notices (older build, lost state).
        record_run(store, RunSource::Manual, "old-failed-01", now - 3 * 86_400_000, failed("old"));
        record_run(store, RunSource::Manual, "old-unknown-02", now - 2 * 86_400_000,
            Finish::Unknown { reason: "old".into() });
        record_run(store, RunSource::Scheduled, "old-cancel-03", now - 86_400_000,
            Finish::Cancelled { reason: "old".into() });

        super::monitor_notices(&context, &config, store, now).unwrap();
        assert!(
            claimed_notices(&fixture).is_empty(),
            "first observation must not alert old failures or slots since config mtime: {:?}",
            claimed_notices(&fixture)
        );
        super::monitor_notices(&context, &config, store, now + 30_000).unwrap();
        assert!(claimed_notices(&fixture).is_empty());

        let later = record_run(store, RunSource::Recovery, "later-unknown-04", now + 60_000,
            Finish::Unknown { reason: "lost process".into() });
        super::monitor_notices(&context, &config, store, now + 120_000).unwrap();
        let expected: std::collections::BTreeSet<_> = [format!("backup-failed-{later}")].into();
        assert_eq!(claimed_notices(&fixture), expected, "a later failure alerts once");
        super::monitor_notices(&context, &config, store, now + 180_000).unwrap();
        assert_eq!(claimed_notices(&fixture), expected, "and only once");

        let slot = crate::tasks::next_due(schedule, now + 180_000, &zone).unwrap();
        super::monitor_notices(&context, &config, store, slot + 61_000).unwrap();
        let mut expected = expected;
        expected.insert(format!("backup-missed-{slot}"));
        assert_eq!(claimed_notices(&fixture), expected, "a later missed slot alerts once");
        super::monitor_notices(&context, &config, store, slot + 3_600_000).unwrap();
        assert_eq!(claimed_notices(&fixture), expected, "and only once");
    }

    #[test]
    fn backup_notice_first_observation_near_slot_boundary_alerts_once_when_slot_passes() {
        let NoticeFixture {
            fixture,
            context,
            config,
            schedule,
            zone,
            ..
        } = notice_fixture("near-slot-boundary");
        let first_slot =
            crate::tasks::next_due(schedule, crate::parity_clock::now_ms(), &zone).unwrap();
        let now = first_slot - 60_000;
        let api = crate::supervisor::task_api(&context, &config).unwrap();
        let store = api.dispatcher.store();

        super::monitor_notices(&context, &config, store, now).unwrap();
        assert!(claimed_notices(&fixture).is_empty());

        super::monitor_notices(&context, &config, store, first_slot + 61_000).unwrap();
        let expected: std::collections::BTreeSet<_> =
            [format!("backup-missed-{first_slot}")].into();
        assert_eq!(
            claimed_notices(&fixture),
            expected,
            "missed slot alerts once when crossed"
        );

        super::monitor_notices(&context, &config, store, first_slot + 180_000).unwrap();
        assert_eq!(claimed_notices(&fixture), expected, "and only once");
    }

    #[test]
    fn backup_notice_signature_uses_stable_iana_name_instead_of_debug() {
        let fixture = Fixture::new("notice-signature-iana");
        let config_path = fixture.0.join("config/config.json");
        let mut config: serde_json::Value =
            serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
        config["backup"] = json!({"time":"04:00"});
        config["tasks"]["backup"] = json!({"enabled":true});
        config["time"] = json!({"zone":"America/New_York"});
        fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
        let context = fixture.context();
        let config = context.load_config().unwrap();
        let api = crate::supervisor::task_api(&context, &config).unwrap();
        let store = api.dispatcher.store();
        let now = "2026-01-05T10:00:00Z".parse::<jiff::Timestamp>().unwrap().as_millisecond();

        super::monitor_notices(&context, &config, store, now).unwrap();
        let state: serde_json::Value = serde_json::from_slice(
            &fs::read(fixture.0.join("data/backup-notices.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            state["schedule"],
            json!("\"04:00\":true:America/New_York"),
            "notice signature must use stable IANA name, not Debug output: {state}"
        );
        assert_eq!(
            crate::local_time::stable_zone_name(&jiff::tz::TimeZone::unknown()),
            "UTC"
        );
        let fixed = jiff::tz::Offset::from_hours(8).unwrap().to_time_zone();
        assert_eq!(crate::local_time::stable_zone_name(&fixed), "UTC+08");
    }

    #[test]
    fn backup_list_caches_verification_and_reports_unverified_archives_after_its_deadline() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let fixture = Fixture::new("list-cache");
        Connection::open(fixture.0.join("data/memory.db"))
            .unwrap()
            .execute_batch("CREATE TABLE memory(content TEXT);")
            .unwrap();
        let context = fixture.context();
        let first = super::create(&context, &|| Ok(())).unwrap();
        let second = super::create(&context, &|| Ok(())).unwrap();
        let destination = fixture.0.join("backups");
        let verified = AtomicUsize::new(0);
        let counting = |file: fs::File, check: super::Check<'_>| {
            verified.fetch_add(1, Ordering::SeqCst);
            super::verify_file(file, check)
        };
        let results = |views: &[super::ArchiveView]| {
            views
                .iter()
                .map(|view| (view.name.clone(), view.result))
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        let name = |path: &std::path::Path| path.file_name().unwrap().to_str().unwrap().to_owned();
        let budget = Duration::from_secs(20);
        let listed = super::list_with(&destination, &|| Ok(()), budget, &counting).unwrap();
        let all_verified: std::collections::BTreeMap<_, _> =
            [(name(&first), "verified"), (name(&second), "verified")].into();
        assert_eq!(results(&listed), all_verified);
        assert_eq!(verified.load(Ordering::SeqCst), 2);
        let listed = super::list_with(&destination, &|| Ok(()), budget, &counting).unwrap();
        assert_eq!(results(&listed), all_verified);
        assert_eq!(
            verified.load(Ordering::SeqCst),
            2,
            "unchanged archives are not verified again"
        );
        let modified = fs::metadata(&second).unwrap().modified().unwrap();
        fs::File::options()
            .write(true)
            .open(&second)
            .unwrap()
            .set_modified(modified - Duration::from_secs(60))
            .unwrap();
        super::list_with(&destination, &|| Ok(()), budget, &counting).unwrap();
        assert_eq!(verified.load(Ordering::SeqCst), 3, "a changed archive is verified again");

        let third = super::create(&context, &|| Ok(())).unwrap();
        let fourth = super::create(&context, &|| Ok(())).unwrap();
        let slow = |_: fs::File, check: super::Check<'_>| -> Result<super::Manifest, String> {
            verified.fetch_add(1, Ordering::SeqCst);
            loop {
                check()?;
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        let started = Instant::now();
        let listed =
            super::list_with(&destination, &|| Ok(()), Duration::from_millis(200), &slow).unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "listing must return at its deadline: {:?}",
            started.elapsed()
        );
        let mut expected = all_verified.clone();
        expected.insert(name(&third), "pending");
        expected.insert(name(&fourth), "pending");
        assert_eq!(results(&listed), expected, "cached results stay, the rest are not verified yet");
        assert_eq!(verified.load(Ordering::SeqCst), 4, "no verification starts after the deadline");
        let listed = super::list_with(&destination, &|| Ok(()), budget, &counting).unwrap();
        expected.insert(name(&third), "verified");
        expected.insert(name(&fourth), "verified");
        assert_eq!(results(&listed), expected, "an interrupted verification is not cached");
    }

    #[cfg(windows)]
    #[test]
    fn backup_settings_preserve_unc_destination_without_contacting_a_share() {
        let fixture = Fixture::new("unc-settings");
        let unc = PathBuf::from(r"\\backup-fixture.invalid\share\HER backups");
        let settings =
            super::Settings::from_config(&fixture.0, &json!({"backup":{"dir":unc}})).unwrap();
        assert_eq!(settings.destination, unc);
        assert_eq!(settings.keep_days, 7);
        assert!(settings.include_state);
    }

    #[test]
    fn online_snapshot_error_classification_retries_protocol_and_keeps_corruption_fatal() {
        for code in [
            rusqlite::ErrorCode::DatabaseBusy,
            rusqlite::ErrorCode::DatabaseLocked,
            rusqlite::ErrorCode::FileLockingProtocolFailed,
        ] {
            let error = rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error {
                    code,
                    extended_code: 0,
                },
                None,
            );
            assert!(super::is_transient_snapshot_error(&error), "{code:?}");
        }
        for (code, extended_code) in [
            (rusqlite::ErrorCode::NotADatabase, 0),
            (rusqlite::ErrorCode::DatabaseCorrupt, 0),
            (
                rusqlite::ErrorCode::ReadOnly,
                rusqlite::ffi::SQLITE_READONLY_ROLLBACK,
            ),
        ] {
            let error = rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error {
                    code,
                    extended_code,
                },
                None,
            );
            assert!(!super::is_transient_snapshot_error(&error), "{code:?}");
        }
    }

    #[test]
    fn destination_lock_refuses_hard_linked_lock() {
        let fixture = Fixture::new("hard-link-lock");
        let destination = fixture.0.join("dest");
        fs::create_dir_all(&destination).unwrap();
        let victim = destination.join("victim.db");
        fs::write(&victim, b"important-backup-victim").unwrap();
        let lock = destination.join(super::DESTINATION_LOCK);
        fs::hard_link(&victim, &lock).unwrap();

        let started = Instant::now();
        let err = match super::DestinationLock::acquire(&destination, &|| Ok(())) {
            Ok(_) => panic!("hard-linked destination lock must fail"),
            Err(err) => err,
        };
        assert_eq!(err, "backup destination lock is redirected or invalid");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "hard-linked destination lock must fail immediately without retry: {:?}",
            started.elapsed()
        );

        assert_eq!(fs::read(&victim).unwrap(), b"important-backup-victim");
        let probe = fs::File::open(&victim).unwrap();
        assert!(probe.try_lock().is_ok());
    }

    fn approval_fixture(label: &str, include_state: bool) -> Fixture {
        let fixture = Fixture::new(label);
        fs::write(
            fixture.0.join("config/config.json"),
            json!({
                "consoleToken":"backup-fixture", "backup":{"includeState":include_state}
            })
            .to_string(),
        )
        .unwrap();
        Connection::open(fixture.0.join("data/memory.db"))
            .unwrap()
            .execute_batch("CREATE TABLE memory(content TEXT);")
            .unwrap();
        fixture
    }

    fn approval_store(fixture: &Fixture, status: &str) {
        let db = Connection::open(fixture.0.join("data/evolution.db")).unwrap();
        db.execute(
            "CREATE TABLE persona_suggestions(status TEXT, payload_json TEXT)",
            [],
        )
        .unwrap();
        let payload = json!({
            "publication": {
                "token": "fixture-approval",
                "previous": "fixture-base"
            }
        })
        .to_string();
        db.execute(
            "INSERT INTO persona_suggestions VALUES(?1, ?2)",
            rusqlite::params![status, payload],
        )
        .unwrap();
    }

    #[test]
    fn approval_snapshot_refuses_library_drift_and_a_new_evolution_store() {
        for change in ["replace", "create", "database"] {
            let f = approval_fixture(change, true);
            let library = f.0.join("data/personas.json");
            if change != "create" {
                fs::write(&library, r#"{"active":1,"lastManualApproval":"fixture-approval"}"#)
                    .unwrap();
            }
            let scratch_name = if change == "database" {
                "memory.db"
            } else {
                approval_store(&f, "pending");
                "evolution.db"
            };
            let ran = std::cell::Cell::new(false);
            let backups = f.0.join("backups");
            let result = super::create(&f.context(), &|| {
                if !ran.get()
                    && backups.exists()
                    && fs::read_dir(&backups).unwrap().any(|entry| {
                        let entry = entry.unwrap();
                        entry
                            .file_name()
                            .to_string_lossy()
                            .starts_with(super::SCRATCH_PREFIX)
                            && entry.path().join(scratch_name).is_file()
                    })
                {
                    ran.set(true);
                    if change == "database" {
                        approval_store(&f, "publishing");
                    } else {
                        fs::write(
                            &library,
                            r#"{"active":2,"lastManualApproval":"fixture-approval"}"#,
                        )
                        .unwrap();
                    }
                }
                Ok(())
            });
            assert!(ran.get(), "fixture did not run during {change}");
            assert!(
                result.is_err(),
                "published inconsistent snapshot after {change}"
            );
            assert!(!fs::read_dir(&backups).unwrap().any(|e| e
                .unwrap()
                .path()
                .extension()
                .is_some_and(|ext| ext == "zip")));
            super::create(&f.context(), &|| Ok(())).unwrap();
        }
    }

    #[test]
    fn approval_snapshot_requires_the_library_for_a_publication() {
        for include_state in [false, true] {
            let f = approval_fixture("required", include_state);
            approval_store(&f, "publishing");
            if !include_state {
                fs::write(f.0.join("data/personas.json"), "{}").unwrap();
            }
            let ctx = f.context();
            assert!(
                super::create(&ctx, &|| Ok(())).is_err(),
                "snapshot omitted a reserved decision's library"
            );
            super::create_pre_restore_scoped(&ctx, true, &|| Ok(())).unwrap();
            Connection::open(f.0.join("data/evolution.db"))
                .unwrap()
                .execute("UPDATE persona_suggestions SET status='approved'", [])
                .unwrap();
            super::create(&ctx, &|| Ok(())).unwrap();
        }
    }

    #[test]
    fn approval_snapshot_refuses_unrelated_or_missing_library_receipt() {
        for receipt in ["", "unrelated-receipt"] {
            let f = approval_fixture("receipt-mismatch", true);
            approval_store(&f, "publishing");
            let doc = if receipt.is_empty() {
                json!({"active": 1})
            } else {
                json!({"active": 1, "lastManualApproval": receipt})
            };
            fs::write(f.0.join("data/personas.json"), doc.to_string()).unwrap();
            let ctx = f.context();
            let err = super::create(&ctx, &|| Ok(())).unwrap_err();
            assert!(err.contains("archived library receipt"), "{err}");
            super::create_pre_restore_scoped(&ctx, true, &|| Ok(())).unwrap();
        }
        for valid in ["fixture-base", "fixture-approval"] {
            let f = approval_fixture("receipt-valid", true);
            approval_store(&f, "publishing");
            fs::write(
                f.0.join("data/personas.json"),
                json!({"active": 1, "lastManualApproval": valid}).to_string(),
            )
            .unwrap();
            let archive = super::create(&f.context(), &|| Ok(())).unwrap();
            assert!(
                super::verify_archive_for_restore(&archive, true)
                    .unwrap()
                    .has_publication
            );
        }
    }

    #[test]
    fn approval_snapshot_uses_one_config_for_state_selection_and_restore() {
        let f = approval_fixture("scope", false);
        let ran = std::cell::Cell::new(false);
        let archive = super::create(&f.context(), &|| {
            if !ran.replace(true) {
                fs::write(
                    f.0.join("config/config.json"),
                    json!({
                        "consoleToken":"backup-fixture","backup":{"includeState":true}
                    })
                    .to_string(),
                )
                .unwrap();
            }
            Ok(())
        })
        .unwrap();
        let manifest = super::verify_archive(&archive, &|| Ok(())).unwrap();
        assert!(manifest.files.contains_key("state/social-v2.json"));
    }

    #[test]
    fn full_backup_snapshots_evolution_db_online() {
        let fixture = Fixture::new("evolution-online");
        Connection::open(fixture.0.join("data/memory.db"))
            .unwrap()
            .execute_batch("CREATE TABLE memory(content TEXT);")
            .unwrap();
        let evo = Connection::open(fixture.0.join("data/evolution.db")).unwrap();
        evo.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=FULL;
             PRAGMA wal_autocheckpoint=0;
             CREATE TABLE ledger_entries (id TEXT PRIMARY KEY, target_id TEXT NOT NULL);
             INSERT INTO ledger_entries VALUES ('el1', 'p1');",
        )
        .unwrap();
        assert!(
            fs::metadata(fixture.0.join("data/evolution.db-wal"))
                .unwrap()
                .len()
                > 0
        );

        let path = super::create(&fixture.context(), &|| Ok(())).unwrap();
        let manifest = super::verify_archive(&path, &|| Ok(())).unwrap();
        assert!(
            manifest.files.contains_key("evolution.db"),
            "full backup manifest must include evolution.db online snapshot: {:?}",
            manifest.files.keys().collect::<Vec<_>>()
        );

        let mut archive = zip::ZipArchive::new(fs::File::open(&path).unwrap()).unwrap();
        let snapshot = fixture.0.join("evolution-snapshot.db");
        std::io::copy(
            &mut archive.by_name("evolution.db").unwrap(),
            &mut fs::File::create(&snapshot).unwrap(),
        )
        .unwrap();
        let copy = Connection::open(snapshot).unwrap();
        assert_eq!(
            copy.query_row(
                "SELECT target_id FROM ledger_entries WHERE id='el1'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "p1"
        );
    }

    #[test]
    fn evolution_db_path_refuses_hard_linked_db_and_sidecar() {
        // 1. Hard-linked evolution.db must be refused by backup/restore preflight.
        let fixture = Fixture::new("evolution-hardlink-db");
        let victim = fixture.0.join("victim.db");
        fs::write(&victim, b"not-for-backup").unwrap();
        let db_path = fixture.0.join("data/evolution.db");
        fs::hard_link(&victim, &db_path).unwrap();
        let err = super::evolution_db_path(&fixture.context()).unwrap_err();
        assert_eq!(err, "selected evolution database is unavailable");

        // 2. Hard-linked evolution.db-wal sidecar must also be refused.
        let fixture_wal = Fixture::new("evolution-hardlink-wal");
        Connection::open(fixture_wal.0.join("data/evolution.db")).unwrap();
        let wal_victim = fixture_wal.0.join("wal-victim.bin");
        fs::write(&wal_victim, b"sidecar-victim").unwrap();
        let wal_path = fixture_wal.0.join("data/evolution.db-wal");
        fs::hard_link(&wal_victim, &wal_path).unwrap();
        let err_wal = super::evolution_db_path(&fixture_wal.context()).unwrap_err();
        assert_eq!(err_wal, "selected evolution database is unavailable");
    }

    #[test]
    fn stale_scratch_dirs_are_swept_in_memory_and_full_backup_destinations() {
        let fixture = Fixture::new("sweep-stale-scratch");
        let outside = Fixture::new("sweep-outside");
        let sentinel = outside.0.join("sentinel.txt");
        fs::write(&sentinel, b"outside-must-remain").unwrap();

        let context = fixture.context();
        Connection::open(fixture.0.join("data/memory.db"))
            .unwrap()
            .execute_batch("CREATE TABLE memory(content TEXT); INSERT INTO memory VALUES('ok');")
            .unwrap();

        let full_dest = fixture.0.join("custom-backups");
        let memory_dest = fixture.0.join("backups/memory");
        fs::create_dir_all(&full_dest).unwrap();
        fs::create_dir_all(&memory_dest).unwrap();

        let config_path = fixture.0.join("config/config.json");
        let mut config = context.load_config().unwrap();
        config["backup"]["dir"] = json!("custom-backups");
        fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();

        let stale_full = full_dest.join(".her-backup-deadbeefdeadbeefdeadbeefdeadbeef");
        let stale_mem = memory_dest.join(".her-backup-cafebabecafebabecafebabecafebabe");
        for dir in [&stale_full, &stale_mem] {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join("memory.db"), b"abandoned-copy").unwrap();
        }

        let unrelated_file = full_dest.join(".her-backup-not-a-dir");
        fs::write(&unrelated_file, b"keep-file").unwrap();
        let unrelated_dir = memory_dest.join("other-dir");
        fs::create_dir_all(&unrelated_dir).unwrap();
        fs::write(unrelated_dir.join("keep.txt"), b"keep-dir-file").unwrap();

        let linked_scratch = full_dest.join(".her-backup-link");
        #[cfg(windows)]
        let link_created = crate::subprocess::command_without_console("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(linked_scratch.to_str().unwrap().replace('/', "\\"))
            .arg(outside.0.to_str().unwrap().replace('/', "\\"))
            .output()
            .is_ok_and(|o| o.status.success());
        #[cfg(unix)]
        let link_created = std::os::unix::fs::symlink(&outside.0, &linked_scratch).is_ok();

        let full_archive = super::create(&context, &|| Ok(())).unwrap();
        assert!(full_archive.is_file());
        let mem_run = run_scheduled(
            &fixture,
            TaskId::MemoryBackup,
            timestamp("2026-02-01T04:00:00Z"),
        );
        assert_eq!(mem_run.state, RunState::Succeeded, "{mem_run:?}");

        assert!(!stale_full.exists(), "stale full-backup scratch dir must be swept");
        assert!(!stale_mem.exists(), "stale memory-backup scratch dir must be swept");
        assert_eq!(fs::read(&unrelated_file).unwrap(), b"keep-file");
        assert_eq!(fs::read(unrelated_dir.join("keep.txt")).unwrap(), b"keep-dir-file");
        assert_eq!(fs::read(&sentinel).unwrap(), b"outside-must-remain");
        if link_created {
            assert!(fs::symlink_metadata(&linked_scratch).is_ok(), "link itself must not be swept");
            #[cfg(windows)]
            let _ = fs::remove_dir(&linked_scratch);
            #[cfg(unix)]
            let _ = fs::remove_file(&linked_scratch);
        }
    }

    #[test]
    fn sweep_stale_scratch_preserves_live_holders_inner_links_and_empty_or_unc_destinations() {
        let fixture = Fixture::new("sweep-guards");
        let context = fixture.context();

        // 1. Missing destinations remain uncreated (no-op on empty/unconfigured runtimes).
        let cfg = context.load_config().unwrap();
        assert_eq!(super::sweep_stale_scratch(&context, &cfg), 0);
        assert!(!fixture.0.join("backups").exists());

        // 2. Empty existing destinations stay completely empty (no .her-backup.lock created).
        let full_dest = fixture.0.join("backups");
        let mem_dest = fixture.0.join("backups/memory");
        fs::create_dir_all(&mem_dest).unwrap();
        assert_eq!(super::sweep_stale_scratch(&context, &cfg), 0);
        assert_eq!(fs::read_dir(&full_dest).unwrap().count(), 1); // only `memory`
        assert_eq!(fs::read_dir(&mem_dest).unwrap().count(), 0);

        // 3. Active Scratch holder (.scratch.lock held) is preserved while stale sibling is swept.
        let active = super::Scratch::new(&full_dest).unwrap();
        let active_dir = active.0.clone();
        fs::write(active_dir.join("in-progress.db"), b"live").unwrap();

        let stale = full_dest.join(".her-backup-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        fs::create_dir_all(&stale).unwrap();
        fs::write(stale.join("abandoned.db"), b"dead").unwrap();
        let unlocked = crate::guarded_file::open_gate(
            &stale.join(super::SCRATCH_LOCK),
            crate::guarded_file::Gate::Create,
        )
        .unwrap();
        drop(unlocked);

        // 4. Inner symlink/junction inside a scratch-named directory must refuse removal.
        let outside = Fixture::new("sweep-inner-outside");
        let sentinel = outside.0.join("sentinel.txt");
        fs::write(&sentinel, b"must-stay").unwrap();
        let poisoned = mem_dest.join(".her-backup-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        fs::create_dir_all(&poisoned).unwrap();
        let inner_link = poisoned.join("nested-link");
        #[cfg(windows)]
        let inner_created = crate::subprocess::command_without_console("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(inner_link.to_str().unwrap().replace('/', "\\"))
            .arg(outside.0.to_str().unwrap().replace('/', "\\"))
            .output()
            .is_ok_and(|o| o.status.success());
        #[cfg(unix)]
        let inner_created = std::os::unix::fs::symlink(&outside.0, &inner_link).is_ok();

        let swept = super::sweep_stale_scratch(&context, &cfg);
        assert_eq!(swept, 1, "only the unlocked plain stale scratch dir should be swept");
        assert!(!stale.exists());
        assert!(active_dir.is_dir(), "live Scratch holder must not be swept");
        assert_eq!(fs::read(active_dir.join("in-progress.db")).unwrap(), b"live");
        assert_eq!(fs::read(&sentinel).unwrap(), b"must-stay");
        if inner_created {
            assert!(poisoned.is_dir(), "scratch dir containing a link must be left untouched");
            #[cfg(windows)]
            let _ = fs::remove_dir(&inner_link);
            #[cfg(unix)]
            let _ = fs::remove_file(&inner_link);
            let _ = fs::remove_dir(&poisoned);
        }
        drop(active);
        assert!(!active_dir.exists(), "Scratch::drop must clean up after lock release");

        // 5. UNC destinations are skipped by startup sweep without contacting the share.
        #[cfg(windows)]
        {
            let unc_cfg = json!({"consoleToken":"backup-fixture","backup":{"dir":r"\\backup-fixture.invalid\share\HER backups"}});
            assert_eq!(super::sweep_stale_scratch(&context, &unc_cfg), 0);
        }
    }

    fn read_archive_entries(path: &std::path::Path) -> Vec<(String, Vec<u8>)> {
        let mut source = zip::ZipArchive::new(fs::File::open(path).unwrap()).unwrap();
        let mut entries = Vec::new();
        for i in 0..source.len() {
            let mut entry = source.by_index(i).unwrap();
            let name = entry.name().unwrap().to_string();
            let mut data = Vec::new();
            std::io::Read::read_to_end(&mut entry, &mut data).unwrap();
            entries.push((name, data));
        }
        entries
    }

    fn write_archive_entries(path: &std::path::Path, entries: &[(String, Vec<u8>)]) {
        let mut writer = zip::ZipWriter::new(fs::File::create(path).unwrap());
        for (name, data) in entries {
            writer
                .start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(data).unwrap();
        }
        writer.finish().unwrap();
    }

    #[test]
    fn verify_payload_rejects_oversized_manifest_and_config_and_entry_count() {
        let fixture = Fixture::new("zip-bounds");
        let context = fixture.context();
        Connection::open(fixture.0.join("data/memory.db"))
            .unwrap()
            .execute_batch("CREATE TABLE memory(content TEXT); INSERT INTO memory VALUES('ok');")
            .unwrap();
        let valid_zip = super::create(&context, &|| Ok(())).unwrap();
        let base_entries = read_archive_entries(&valid_zip);

        // 1. Oversized manifest.json (> 4 MiB, compressed small via trailing JSON whitespace) must fail with size limit.
        let mut oversized_manifest = base_entries.clone();
        let (_, mraw) = oversized_manifest
            .iter_mut()
            .find(|(n, _)| n == "manifest.json")
            .unwrap();
        mraw.resize(4 * 1024 * 1024 + 1, b' ');
        let manifest_zip = fixture.0.join("oversized-manifest.zip");
        write_archive_entries(&manifest_zip, &oversized_manifest);
        let err = super::verify_archive(&manifest_zip, &|| Ok(())).unwrap_err();
        assert!(err.contains("size limit"), "expected size limit error, got: {err}");

        // 2. Oversized config.json (> 4 MiB) must fail with size limit even with matching manifest digest.
        let mut oversized_config = base_entries.clone();
        let mut big_cfg = fs::read(fixture.0.join("config/config.json")).unwrap();
        big_cfg.resize(4 * 1024 * 1024 + 1, b' ');
        oversized_config
            .iter_mut()
            .find(|(n, _)| n == "config.json")
            .unwrap()
            .1 = big_cfg.clone();
        let (_, mraw) = oversized_config
            .iter_mut()
            .find(|(n, _)| n == "manifest.json")
            .unwrap();
        let mut mval: serde_json::Value = serde_json::from_slice(mraw).unwrap();
        mval["files"]["config.json"] = json!({
            "size": big_cfg.len(),
            "sha256": format!("{:x}", Sha256::digest(&big_cfg)),
        });
        *mraw = serde_json::to_vec(&mval).unwrap();
        let config_zip = fixture.0.join("oversized-config.zip");
        write_archive_entries(&config_zip, &oversized_config);
        let err_cfg = super::verify_archive(&config_zip, &|| Ok(())).unwrap_err();
        assert!(err_cfg.contains("size limit"), "expected config size limit error, got: {err_cfg}");

        // 3. Excessive entry count (> 8192 entries) must fail before scanning every entry.
        let mut many_entries: Vec<(String, Vec<u8>)> = base_entries
            .iter()
            .filter(|(n, _)| n != "manifest.json")
            .cloned()
            .collect();
        let m_orig = base_entries
            .iter()
            .find(|(n, _)| n == "manifest.json")
            .unwrap()
            .1
            .clone();
        let mut mval_many: serde_json::Value = serde_json::from_slice(&m_orig).unwrap();
        let empty_sha = format!("{:x}", Sha256::digest(b"{}"));
        for i in 0..8200usize {
            let name = format!("state/extra-{i}.json");
            many_entries.push((name.clone(), b"{}".to_vec()));
            mval_many["files"][name] = json!({"size": 2, "sha256": empty_sha});
        }
        many_entries.push(("manifest.json".into(), serde_json::to_vec(&mval_many).unwrap()));
        let many_zip = fixture.0.join("many-entries.zip");
        write_archive_entries(&many_zip, &many_entries);
        let err_many = super::verify_archive(&many_zip, &|| Ok(())).unwrap_err();
        assert!(err_many.contains("too many entries"), "expected entry count error, got: {err_many}");
    }

    #[test]
    fn backup_refuses_hard_linked_conversations_and_inventory_files() {
        // 1. Hard-linked conversations.db must be refused.
        let f_conv = Fixture::new("hardlink-conv");
        let victim = f_conv.0.join("victim.db");
        fs::write(&victim, b"victim-conv").unwrap();
        fs::hard_link(&victim, f_conv.0.join("data/conversations.db")).unwrap();
        let err_conv = super::conversation_db_path(&f_conv.context()).unwrap_err();
        assert_eq!(err_conv, "selected conversation database is unavailable");

        // 2. Hard-linked conversations.db-wal sidecar must be refused.
        let f_conv_wal = Fixture::new("hardlink-conv-wal");
        Connection::open(f_conv_wal.0.join("data/conversations.db")).unwrap();
        let wal_victim = f_conv_wal.0.join("wal-victim.bin");
        fs::write(&wal_victim, b"wal-victim").unwrap();
        fs::hard_link(&wal_victim, f_conv_wal.0.join("data/conversations.db-wal")).unwrap();
        let err_conv_wal = super::conversation_db_path(&f_conv_wal.context()).unwrap_err();
        assert_eq!(err_conv_wal, "selected conversation database is unavailable");

        // 3. Hard-linked state/*.json and resources/patches/* inventory files must be refused.
        let f_inv = Fixture::new("hardlink-inventory");
        Connection::open(f_inv.0.join("data/memory.db"))
            .unwrap()
            .execute_batch("CREATE TABLE memory(content TEXT);")
            .unwrap();
        let state_victim = f_inv.0.join("outside-state.txt");
        fs::write(&state_victim, br#"{"secret":"do-not-backup"}"#).unwrap();
        fs::hard_link(&state_victim, f_inv.0.join("data/leaked.json")).unwrap();
        assert!(
            super::runtime_inventory(
                &f_inv.context(),
                super::ArchiveScope::Full { include_state: true },
                &|| Ok(()),
            )
            .is_err(),
            "runtime_inventory must refuse hard-linked state JSON file"
        );
        assert!(
            super::create(&f_inv.context(), &|| Ok(())).is_err(),
            "backup create must refuse hard-linked state JSON file"
        );
        fs::remove_file(f_inv.0.join("data/leaked.json")).unwrap();

        let res_dir = f_inv.0.join("resources/patches");
        fs::create_dir_all(&res_dir).unwrap();
        let res_victim = f_inv.0.join("outside-patch.txt");
        fs::write(&res_victim, b"secret-patch").unwrap();
        fs::hard_link(&res_victim, res_dir.join("leaked.txt")).unwrap();
        assert!(
            super::runtime_inventory(
                &f_inv.context(),
                super::ArchiveScope::Full { include_state: true },
                &|| Ok(()),
            )
            .is_err(),
            "runtime_inventory must refuse hard-linked resource file"
        );
    }

    #[test]
    fn verify_payload_rejects_zip_symlink_and_directory_entries() {
        let fixture = Fixture::new("zip-symlink");
        let context = fixture.context();
        Connection::open(fixture.0.join("data/memory.db"))
            .unwrap()
            .execute_batch("CREATE TABLE memory(content TEXT); INSERT INTO memory VALUES('ok');")
            .unwrap();
        let valid_zip = super::create(&context, &|| Ok(())).unwrap();
        let base_entries = read_archive_entries(&valid_zip);

        // Add a symlink entry under resources/docs/link.md with a matching manifest digest.
        let link_target = b"../outside/secret.txt";
        let symlink_zip = fixture.0.join("symlink-entry.zip");
        let mut writer = zip::ZipWriter::new(fs::File::create(&symlink_zip).unwrap());
        let mut mval: serde_json::Value = serde_json::from_slice(
            &base_entries
                .iter()
                .find(|(n, _)| n == "manifest.json")
                .unwrap()
                .1,
        )
        .unwrap();
        for (name, data) in &base_entries {
            if name == "manifest.json" {
                continue;
            }
            writer
                .start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(data).unwrap();
        }
        writer
            .add_symlink(
                "resources/docs/link.md",
                "../outside/secret.txt",
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
        mval["files"]["resources/docs/link.md"] = json!({
            "size": link_target.len(),
            "sha256": format!("{:x}", Sha256::digest(link_target)),
        });
        writer
            .start_file("manifest.json", zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(&serde_json::to_vec(&mval).unwrap()).unwrap();
        writer.finish().unwrap();

        let err = super::verify_archive(&symlink_zip, &|| Ok(())).unwrap_err();
        assert!(
            err.contains("unsafe"),
            "ZIP symlink entry must be refused as unsafe, got: {err}"
        );

        // Directory entry (even without trailing slash, marked with Unix dir mode) must be refused.
        let dir_zip = fixture.0.join("dir-entry.zip");
        let mut dir_writer = zip::ZipWriter::new(fs::File::create(&dir_zip).unwrap());
        let mut mval_dir: serde_json::Value = serde_json::from_slice(
            &base_entries
                .iter()
                .find(|(n, _)| n == "manifest.json")
                .unwrap()
                .1,
        )
        .unwrap();
        for (name, data) in &base_entries {
            if name == "manifest.json" {
                continue;
            }
            dir_writer
                .start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            dir_writer.write_all(data).unwrap();
        }
        dir_writer
            .add_directory("resources/docs/dir_entry", zip::write::SimpleFileOptions::default())
            .unwrap();
        mval_dir["files"]["resources/docs/dir_entry"] = json!({
            "size": 0,
            "sha256": format!("{:x}", Sha256::digest(b"")),
        });
        dir_writer
            .start_file("manifest.json", zip::write::SimpleFileOptions::default())
            .unwrap();
        dir_writer
            .write_all(&serde_json::to_vec(&mval_dir).unwrap())
            .unwrap();
        dir_writer.finish().unwrap();

        let err_dir = super::verify_archive(&dir_zip, &|| Ok(())).unwrap_err();
        assert!(
            err_dir.contains("unsafe"),
            "ZIP directory entry must be refused as unsafe, got: {err_dir}"
        );
    }

    #[test]
    fn verify_payload_enforces_streaming_entry_and_total_byte_limits() {
        let fixture = Fixture::new("zip-streaming-bounds");
        let context = fixture.context();
        Connection::open(fixture.0.join("data/memory.db"))
            .unwrap()
            .execute_batch("CREATE TABLE memory(content TEXT); INSERT INTO memory VALUES('ok');")
            .unwrap();
        let valid_zip = super::create(&context, &|| Ok(())).unwrap();
        let base_entries = read_archive_entries(&valid_zip);

        // 1. Declared total size exceeding max_total_bytes fails before decompressing payloads.
        let mut total_exceeded = base_entries.clone();
        let big_payload = vec![b'a'; 16 * 1024];
        total_exceeded.push(("state/big.json".into(), big_payload.clone()));
        let (_, mraw) = total_exceeded
            .iter_mut()
            .find(|(n, _)| n == "manifest.json")
            .unwrap();
        let mut mval: serde_json::Value = serde_json::from_slice(mraw).unwrap();
        mval["files"]["state/big.json"] = json!({
            "size": big_payload.len(),
            "sha256": format!("{:x}", Sha256::digest(&big_payload)),
        });
        *mraw = serde_json::to_vec(&mval).unwrap();
        let total_zip = fixture.0.join("total-limit.zip");
        write_archive_entries(&total_zip, &total_exceeded);

        let tight_limits = super::ArchiveLimits {
            max_total_bytes: 16 * 1024,
            ..super::ArchiveLimits::DEFAULT
        };
        let scratch = super::Scratch::new(&fixture.0).unwrap();
        let checks = std::cell::Cell::new(0usize);
        let err_total = super::verify_payload_with_limits(
            fs::File::open(&total_zip).unwrap(),
            &|| {
                checks.set(checks.get() + 1);
                Ok(())
            },
            super::Verification::FullBackup,
            &scratch.0,
            tight_limits,
        )
        .err()
        .expect("archive exceeding total size limit must fail");
        assert!(
            err_total.contains("total size limit"),
            "expected total size limit error, got: {err_total}"
        );
        assert_eq!(checks.get(), 0, "total size pre-check must abort before entry loop");

        // 2. Streaming reader aborts immediately if a ZIP stream emits more bytes than expected.size.
        let mut bomb_entries_manifest = base_entries;
        let fake_bytes = b"{}";
        bomb_entries_manifest.push(("state/bomb.json".into(), vec![0u8; 512 * 1024]));
        let (_, mraw2) = bomb_entries_manifest
            .iter_mut()
            .find(|(n, _)| n == "manifest.json")
            .unwrap();
        let mut mval2: serde_json::Value = serde_json::from_slice(mraw2).unwrap();
        mval2["files"]["state/bomb.json"] = json!({
            "size": 16,
            "sha256": format!("{:x}", Sha256::digest(fake_bytes)),
        });
        *mraw2 = serde_json::to_vec(&mval2).unwrap();
        let bomb_zip2 = fixture.0.join("bomb2.zip");
        write_archive_entries(&bomb_zip2, &bomb_entries_manifest);
        let real_len = (512 * 1024u32).to_le_bytes();
        let claimed_len = 16u32.to_le_bytes();
        let mut raw2 = fs::read(&bomb_zip2).unwrap();
        let mut patched2 = 0usize;
        for pos in 0..raw2.len().saturating_sub(4) {
            if raw2[pos..pos + 4] == real_len
                && ((pos >= 22 && &raw2[pos - 22..pos - 18] == b"PK\x03\x04")
                    || (pos >= 24 && &raw2[pos - 24..pos - 20] == b"PK\x01\x02"))
            {
                raw2[pos..pos + 4].copy_from_slice(&claimed_len);
                patched2 += 1;
            }
        }
        assert_eq!(patched2, 2, "expected local and central uncompressed_size fields");
        fs::write(&bomb_zip2, raw2).unwrap();

        let bomb_file = fs::File::open(&bomb_zip2).unwrap();
        let mut zip_reader = zip::ZipArchive::new(bomb_file).unwrap();
        let entry = zip_reader.by_name("state/bomb.json").unwrap();
        let stream_checks = std::cell::Cell::new(0usize);
        let mut streamed_bytes = 0usize;
        let err_stream = super::stream_bounded_zip_entry(
            entry,
            16,
            1024 * 1024,
            "state/bomb.json",
            &|| {
                stream_checks.set(stream_checks.get() + 1);
                Ok(())
            },
            |chunk| {
                streamed_bytes += chunk.len();
                Ok(())
            },
        )
        .unwrap_err();
        assert!(
            err_stream.contains("exceeds declared size")
                || err_stream.contains("larger than its declared uncompressed size"),
            "streaming bounded reader must abort on declared-size overflow, got: {err_stream}"
        );
        assert_eq!(stream_checks.get(), 1, "must abort on the very first read chunk");
        assert_eq!(streamed_bytes, 0, "must abort before emitting oversized chunk");

        // 3. stream_bounded_zip_entry aborts when entry exceeds expected_size or total_remaining
        // even when ZIP header size matches the actual stream.
        let mut normal_entries = read_archive_entries(&valid_zip);
        normal_entries.push(("state/oversized.json".into(), vec![b'z'; 4096]));
        let oversized_entry_zip = fixture.0.join("oversized-entry.zip");
        write_archive_entries(&oversized_entry_zip, &normal_entries);

        let mut zip_r1 = zip::ZipArchive::new(fs::File::open(&oversized_entry_zip).unwrap()).unwrap();
        let entry1 = zip_r1.by_name("state/oversized.json").unwrap();
        let checks1 = std::cell::Cell::new(0usize);
        let mut bytes1 = 0usize;
        let err1 = super::stream_bounded_zip_entry(
            entry1,
            10,
            4096,
            "state/oversized.json",
            &|| {
                checks1.set(checks1.get() + 1);
                Ok(())
            },
            |c| {
                bytes1 += c.len();
                Ok(())
            },
        )
        .unwrap_err();
        assert!(err1.contains("exceeds declared size"), "{err1}");
        assert_eq!(checks1.get(), 1);
        assert_eq!(bytes1, 0);

        let mut zip_r2 = zip::ZipArchive::new(fs::File::open(&oversized_entry_zip).unwrap()).unwrap();
        let entry2 = zip_r2.by_name("state/oversized.json").unwrap();
        let checks2 = std::cell::Cell::new(0usize);
        let mut bytes2 = 0usize;
        let err2 = super::stream_bounded_zip_entry(
            entry2,
            4096,
            100,
            "state/oversized.json",
            &|| {
                checks2.set(checks2.get() + 1);
                Ok(())
            },
            |c| {
                bytes2 += c.len();
                Ok(())
            },
        )
        .unwrap_err();
        assert!(err2.contains("total size limit"), "{err2}");
        assert_eq!(checks2.get(), 1);
        assert_eq!(bytes2, 0);
    }

    fn storage_files(path: &std::path::Path) -> Vec<(String, Vec<u8>)> {
        let mut files: Vec<_> = fs::read_dir(path)
            .unwrap()
            .map(Result::unwrap)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with("memory.db"))
            .map(|entry| {
                (
                    entry.file_name().to_string_lossy().into_owned(),
                    fs::read(entry.path()).unwrap(),
                )
            })
            .collect();
        files.sort_by(|a, b| a.0.cmp(&b.0));
        files
    }

    fn cold_wal_fixture(tag: &str) -> (Fixture, RuntimeContext) {
        let fixture = Fixture::new(tag);
        let context = fixture.context();
        let db = crate::memory::open_ready_for_runtime(&context).unwrap();
        db.execute_batch(
            "INSERT INTO memory(owner_type,owner_id,scope,kind,content,source,created_at)
             VALUES('session','group:7','group','fact','fixture','test',1);
             CREATE TABLE copy_epoch(id INTEGER PRIMARY KEY, revision INTEGER, padding BLOB);
             WITH RECURSIVE series(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM series WHERE n<640)
             INSERT INTO copy_epoch SELECT n,10,zeroblob(3000) FROM series;",
        )
        .unwrap();
        db.close().unwrap();
        let files = storage_files(context.data_dir());
        assert_eq!(files.len(), 1);
        assert_eq!(
            &files[0].1[18..20],
            &[2, 2],
            "fixture needs a closed WAL database"
        );
        (fixture, context)
    }

    #[test]
    fn r6_storage_nightly_backup_preserves_closed_wal_inventory() {
        let (_fixture, context) = cold_wal_fixture("closed-nightly");
        let before = storage_files(context.data_dir());
        let archive =
            super::create_memory_snapshot_with(&context, 17, &|| Ok(()), None, |_| {}).unwrap();
        assert!(archive.is_file());
        assert!(
            storage_files(context.data_dir()) == before,
            "nightly backup changed closed WAL files"
        );
    }

    #[test]
    fn r6_storage_full_backup_preserves_closed_wal_inventory() {
        let (_fixture, context) = cold_wal_fixture("closed-full");
        let before = storage_files(context.data_dir());
        let archive = super::create(&context, &|| Ok(())).unwrap();
        super::verify_archive(&archive, &|| Ok(())).unwrap();
        assert!(
            storage_files(context.data_dir()) == before,
            "full backup changed closed WAL files"
        );
    }

    fn checkpoint_during_migration_copy(replace: bool) {
        use std::sync::atomic::AtomicBool;
        use std::{cell::Cell, rc::Rc};

        let (fixture, context) = cold_wal_fixture(if replace {
            "replace-copy"
        } else {
            "writer-copy"
        });
        let observed = Rc::new(Cell::new(false));
        let ran = Rc::clone(&observed);
        let live = context.clone();
        super::DURING_MEMORY_COPY.set(Some(Box::new(move || {
            let gate = live
                .open_locked_file(
                    crate::runtime::RuntimeArea::Data,
                    "locks/restore-writers.lock",
                )
                .expect("backup held restore exclusion across a slow copy");
            drop(gate);
            let writer = crate::memory::open_for_runtime(&live).unwrap();
            writer.busy_timeout(Duration::ZERO).unwrap();
            if replace {
                her_memory::rotate_incarnation(&writer).unwrap();
            }
            assert_eq!(
                writer
                    .execute("UPDATE copy_epoch SET revision=20", [])
                    .unwrap(),
                640
            );
            let busy: i64 = writer
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))
                .unwrap();
            assert_eq!(
                busy, 0,
                "writer must be able to checkpoint between copy chunks"
            );
            writer.close().unwrap();
            ran.set(true);
        })));
        let result = crate::memory::run_migration_once(&context, &AtomicBool::new(false), Some(0));
        drop(super::DURING_MEMORY_COPY.take());
        assert!(
            observed.get(),
            "the writer must actually checkpoint during a multi-page copy"
        );
        let files = storage_files(context.data_dir());
        let source = crate::memory::open_read_only_at_root(context.runtime_root())
            .unwrap()
            .unwrap();
        let committed: i64 = source
            .query_row(
                "SELECT count(*) FROM copy_epoch WHERE revision=20",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(committed, 640);
        drop(source);
        if replace {
            assert!(result.is_err(), "the old job adopted a replacement");
            let archives = fs::read_dir(fixture.0.join("backups/memory"))
                .unwrap()
                .map(Result::unwrap)
                .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "zip"))
                .count();
            assert_eq!(
                archives, 0,
                "a changed incarnation reached backup publication"
            );
            assert_eq!(files.len(), 1, "obsolete migration created sidecars");
            return;
        }
        let status = result.expect("a stable retry must still yield a usable backup");
        let mut zip =
            zip::ZipArchive::new(fs::File::open(status.backup_path.unwrap()).unwrap()).unwrap();
        let copy = fixture.0.join("inspect.db");
        std::io::copy(
            &mut zip.by_name("memory.db").unwrap(),
            &mut fs::File::create(&copy).unwrap(),
        )
        .unwrap();
        let db = Connection::open(copy).unwrap();
        let (min, max, count): (i64, i64, i64) = db
            .query_row(
                "SELECT min(revision), max(revision), count(*) FROM copy_epoch",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(count, 640);
        assert_eq!(
            min, max,
            "a single committed update was split across backup pages"
        );
        assert!(matches!(min, 10 | 20));
        let integrity: String = db
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(integrity, "ok");
    }

    #[test]
    fn r6_storage_migration_copy_never_mixes_two_committed_revisions() {
        checkpoint_during_migration_copy(false);
    }

    #[test]
    fn r6_storage_migration_copy_refuses_replaced_identity_before_publication() {
        checkpoint_during_migration_copy(true);
    }

    #[test]
    fn t570_memory_snapshot_does_not_pin_long_read_tx_across_online_snapshot() {
        let fixture = Fixture::new("t570-no-pinned-read-tx");
        let mem = Connection::open(fixture.0.join("data/memory.db")).unwrap();
        mem.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=FULL;
             CREATE TABLE memory(id INTEGER PRIMARY KEY, content TEXT);
             INSERT INTO memory(content) VALUES('seed');",
        )
        .unwrap();
        let db_path = fixture.0.join("data/memory.db");
        let checks = std::cell::Cell::new(0usize);
        let target = super::create_memory_snapshot_with(
            &fixture.context(),
            1_700_000_000_000,
            &|| {
                let n = checks.get() + 1;
                checks.set(n);
                // Check #2 runs inside `online_snapshot` right before `Backup::new`:
                // `source` must NOT hold an open read transaction from `memory_fingerprint`
                // that blocks WAL truncation by writers.
                if n == 2 {
                    let probe = Connection::open(&db_path).unwrap();
                    probe
                        .execute("INSERT INTO memory(content) VALUES('during-check')", [])
                        .unwrap();
                    let (busy, _log, _ckpt): (i64, i64, i64) = probe
                        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
                            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                        })
                        .unwrap();
                    assert_eq!(
                        busy, 0,
                        "source connection must not pin a long read tx across online_snapshot"
                    );
                }
                Ok(())
            },
            None,
            |_| {},
        )
        .unwrap();
        let verify_dir = fixture.0.join("verify-scratch");
        fs::create_dir_all(&verify_dir).unwrap();
        let manifest = super::verify_payload(
            fs::File::open(&target).unwrap(),
            &|| Ok(()),
            super::Verification::MemoryBackup,
            &verify_dir,
        )
        .unwrap();
        assert!(manifest.manifest.memory_fingerprint.is_some());
    }

    #[test]
    fn t570_online_snapshot_bounds_contention_without_starving_concurrent_writers() {
        let fixture = Fixture::new("t570-snapshot-contention");
        let mem_path = fixture.0.join("data/memory.db");
        let conv_path = fixture.0.join("data/conversations.db");

        // 1. Persistent exclusive lock must hit the bounded busy retry cap quickly (< 10s, not 30s).
        {
            let writer = Connection::open(&conv_path).unwrap();
            writer
                .execute_batch(
                    "CREATE TABLE conversation_messages(id INTEGER PRIMARY KEY, body TEXT);
                     INSERT INTO conversation_messages(body) VALUES('a');
                     BEGIN EXCLUSIVE;
                     INSERT INTO conversation_messages(body) VALUES('uncommitted');",
                )
                .unwrap();
            let ro = Connection::open_with_flags(
                &conv_path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )
            .unwrap();
            let snap = fixture.0.join("busy-snap.db");
            let started = Instant::now();
            let err = super::online_snapshot(ro, &snap, "conversation", &|| Ok(())).unwrap_err();
            let elapsed = started.elapsed();
            assert!(err.contains("conversation online backup timed out"), "{err}");
            assert!(
                elapsed < Duration::from_secs(12),
                "bounded consecutive busy retry must fail well before 30s deadline, elapsed={elapsed:?}"
            );
            writer.execute_batch("ROLLBACK;").unwrap();
        }

        // 2. Multi-page memory.db & conversations.db with active concurrent writers must both
        // complete full backup cleanly and never starve live writes.
        {
            let mem = Connection::open(&mem_path).unwrap();
            mem.execute_batch(
                "PRAGMA journal_mode=WAL;
                 PRAGMA synchronous=FULL;
                 CREATE TABLE memory(id INTEGER PRIMARY KEY, content TEXT);
                 BEGIN IMMEDIATE;",
            )
            .unwrap();
            let payload = "m".repeat(1500);
            for _ in 0..1200 {
                mem.execute("INSERT INTO memory(content) VALUES(?1)", [&payload])
                    .unwrap();
            }
            mem.execute_batch("COMMIT;").unwrap();

            let conv = Connection::open(&conv_path).unwrap();
            conv.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; BEGIN IMMEDIATE;")
                .unwrap();
            let c_payload = "c".repeat(1500);
            for _ in 0..1200 {
                conv.execute(
                    "INSERT INTO conversation_messages(body) VALUES(?1)",
                    [&c_payload],
                )
                .unwrap();
            }
            conv.execute_batch("COMMIT;").unwrap();
        }

        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mem_writes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let conv_writes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let spawn_writer = |path: PathBuf,
                            table: &'static str,
                            col: &'static str,
                            stop_flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
                            counter: std::sync::Arc<std::sync::atomic::AtomicUsize>| {
            std::thread::spawn(move || {
                let conn = Connection::open(&path).unwrap();
                conn.busy_timeout(Duration::from_millis(500)).unwrap();
                while !stop_flag.load(std::sync::atomic::Ordering::Acquire) {
                    conn.execute_batch("BEGIN IMMEDIATE;").unwrap();
                    conn.execute(
                        &format!("INSERT INTO {table}({col}) VALUES('live-write')"),
                        [],
                    )
                    .unwrap();
                    conn.execute_batch("COMMIT;").unwrap();
                    counter.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                    // SQLite resets sqlite3_backup_step to page 1 on every commit, so leave
                    // enough headroom between writes for a stepped pass to complete on fast runners.
                    std::thread::sleep(Duration::from_millis(60));
                }
            })
        };

        let w1 = spawn_writer(
            mem_path.clone(),
            "memory",
            "content",
            stop.clone(),
            mem_writes.clone(),
        );
        let w2 = spawn_writer(
            conv_path.clone(),
            "conversation_messages",
            "body",
            stop.clone(),
            conv_writes.clone(),
        );

        let step_checks = std::cell::Cell::new(0usize);
        let archive_path = super::create(&fixture.context(), &|| {
            step_checks.set(step_checks.get() + 1);
            Ok(())
        })
        .expect("full backup must succeed alongside active concurrent writers");

        stop.store(true, std::sync::atomic::Ordering::Release);
        w1.join().unwrap();
        w2.join().unwrap();

        assert!(
            step_checks.get() >= 6,
            "multi-page online_snapshot must yield across multiple stepped batches: {}",
            step_checks.get()
        );
        assert!(
            mem_writes.load(std::sync::atomic::Ordering::Acquire) > 0,
            "memory.db concurrent writer must not starve"
        );
        assert!(
            conv_writes.load(std::sync::atomic::Ordering::Acquire) > 0,
            "conversations.db concurrent writer must not starve"
        );
        let manifest = super::verify_archive(&archive_path, &|| Ok(())).unwrap();
        assert!(manifest.files.contains_key("memory.db"));
        assert!(manifest.files.contains_key("conversations.db"));
    }
}
