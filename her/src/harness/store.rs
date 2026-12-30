//! Selected-runtime conversation facts. Only route labels are persisted.
mod usage_evidence;
pub(crate) use usage_evidence::{request_evidence_links, unadopted_preparations, RequestEvidenceLink};

use super::{Event, Status, TurnRequest};
use crate::runtime::{PathIntent, RuntimeArea, RuntimeContext};
use genai::chat::{ChatMessage, ContentPart, ToolCall};
use rusqlite::{
    params, Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior,
};
use serde_json::{json, Value};
use std::sync::Mutex;
use std::time::Duration;

pub(crate) const DB: &str = "conversations.db";
pub(crate) mod extraction;
pub(crate) mod preparation;
mod replay;
pub(crate) mod verbatim;

pub(crate) const LEDGER_VERSION: i64 = 3;
pub(crate) const SCHEMA_VERSION: i64 = 4;
const BUSY_WAIT: Duration = Duration::from_secs(5);
/// Short bounded wait for read-only checks under `locks/social-v2.lock` and Windows sidecar
/// unlink transients: rides out last-connection WAL auto-checkpoint/unlink without queuing 5s.
const TRY_READ_WAIT: Duration = Duration::from_millis(250);
const STORAGE_ERROR: &str = "harness conversation storage is unavailable";
const UNSUPPORTED_VERSION_ERROR: &str = "unsupported harness conversation database version";

/// SQLite contention and Windows sidecar replacement have independent wait policies.
struct ReadWait {
    busy: Duration,
    path: Duration,
}

impl ReadWait {
    const ONCE: Self = Self {
        busy: Duration::ZERO,
        path: Duration::ZERO,
    };

    fn ordinary(busy: Duration) -> Self {
        Self {
            busy,
            path: busy.max(TRY_READ_WAIT),
        }
    }
}

/// One completed turn's replayed facts, in order, and the event sequence of its last fact.
#[derive(Clone, Debug)]
pub(crate) struct Round {
    pub through: i64,
    pub confirmed: bool,
    pub tracked_material: bool,
    pub confirmed_recalled: Vec<i64>,
    pub confirmed_incarnation: Option<String>,
    pub messages: Vec<ChatMessage>,
    pub positions: Vec<i64>,
    /// Typed receipts parallel to the message facts. A reassembly replaces both.
    pub pieces: Vec<Vec<super::history::anchor::Piece>>,
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct AdmissionTiming {
    pub history: Duration,
    pub verify: Duration,
    pub writer_wait: Duration,
}

/// What an admission replays (`Store::admit`): the newest checkpoint's summary and the completed turns after it.
#[derive(Clone, Debug)]
pub(crate) struct History {
    pub session: String,
    pub through: i64,
    pub adopted: bool,
    /// The foreground window can omit old rounds without committing a Checkpoint.
    pub gap: bool,
    pub(super) timing: AdmissionTiming,
    /// The summary the session's newest checkpoint carries (`None`: no checkpoint, or one without a summary).
    pub summary: Option<String>,
    pub anchors: Vec<verbatim::read::Anchor>,
    /// The completed turns after that checkpoint, oldest first.
    pub rounds: Vec<Round>,
    /// Turns whose briefing was durably confirmed (`(turn_id, expected_incarnation, recalled_ids)`) without recorded `wake_briefing_hits_applied`.
    pub unapplied_hit_turns: Vec<(String, Option<String>, Vec<i64>)>,
    /// Only the initial background snapshot needs the completed turn and its idle start.
    pub activity: Option<(String, Option<i64>)>,
}

impl History {
    /// The replayed messages: the summary (`handover::summary_message`), then each round's facts.
    pub(crate) fn messages(&self) -> Vec<ChatMessage> {
        let mut messages: Vec<ChatMessage> =
            self.summary.as_deref().map(super::handover::summary_message).into_iter().collect();
        for round in &self.rounds {
            messages.extend(round.messages.iter().cloned());
        }
        messages
    }
}

pub(crate) struct Store {
    context: RuntimeContext,
    conn: Mutex<Connection>,
}

#[cfg(test)]
pub(crate) fn seed_session(context: &RuntimeContext, key: &str, id: &str, token: &str) {
    let store = Store::open(context).unwrap();
    let conn = store.conn.lock().unwrap();
    conn.execute(
        "INSERT INTO sessions(id, conversation, generation) VALUES(?1, ?2, ?3)",
        params![id, key, crate::social_state::generation(token)],
    ).unwrap();
}

/// Persist a synthetic completed wake using the same SQLite generation and append-only
/// event format as Harness admission. Pending and failed assemblies never enter history.
#[cfg(test)]
pub(crate) fn seed_completed_briefing(context: &RuntimeContext, record: &Value) {
    let mut conn = open_write_connection(context).unwrap();
    seed_completed_briefing_on(&mut conn, record);
}

#[cfg(test)]
pub(crate) fn seed_completed_briefing_on(conn: &mut Connection, record: &Value) {
    let key = record["sid"].as_str().unwrap();
    let generation = record["epoch"].as_str().unwrap();
    let tx = conn.transaction().unwrap();
    tx.execute(
        "INSERT OR IGNORE INTO sessions(id, conversation, generation) VALUES(?1, ?2, ?3)",
        params![crate::turn_ledger::mint_id("fixture-"), key, generation],
    ).unwrap();
    let session: String = tx.query_row(
        "SELECT id FROM sessions WHERE conversation=?1 AND generation=?2",
        params![key, generation], |r| r.get(0),
    ).unwrap();
    let turn = crate::turn_ledger::mint_id("wake-");
    tx.execute(
        "INSERT INTO turns(id,session_id,conversation,profile,state,begun_ms,ended_ms) VALUES(?1,?2,?3,'reserved2','completed',1,2)",
        params![turn,session,key],
    ).unwrap();
    append(&[], &tx, &session, &turn, None, "wake_briefing", record.clone()).unwrap();
    let commit = std::time::Instant::now();
    tx.commit().unwrap();
    eprintln!("completed briefing SQL commit={:?}", commit.elapsed());
}

/// Return the pre-upgrade version so import can distinguish a genuine
/// older conversation store from a newly created database.
pub(crate) fn ensure_schema_in_tx(tx: &Transaction<'_>) -> Result<i64, String> {
    let version: i64 = tx
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(|_| STORAGE_ERROR)?;
    if !(0..=SCHEMA_VERSION).contains(&version) {
        return Err(UNSUPPORTED_VERSION_ERROR.into());
    }
    if version == 0 {
        tx.execute_batch("
            CREATE TABLE IF NOT EXISTS sessions (
                id TEXT PRIMARY KEY, conversation TEXT NOT NULL, generation TEXT NOT NULL,
                UNIQUE(conversation,generation));
            CREATE TABLE IF NOT EXISTS turns (
                id TEXT PRIMARY KEY, session_id TEXT NOT NULL REFERENCES sessions(id),
                conversation TEXT NOT NULL, profile TEXT NOT NULL, state TEXT NOT NULL,
                begun_ms INTEGER NOT NULL, ended_ms INTEGER, result TEXT NOT NULL DEFAULT '');
            CREATE UNIQUE INDEX IF NOT EXISTS one_active_turn ON turns(conversation) WHERE state='running';
            CREATE TABLE IF NOT EXISTS model_attempts (
                id TEXT PRIMARY KEY, turn_id TEXT NOT NULL REFERENCES turns(id),
                model TEXT NOT NULL, endpoint TEXT NOT NULL, state TEXT NOT NULL,
                begun_ms INTEGER NOT NULL, ended_ms INTEGER, response TEXT);
            CREATE TABLE IF NOT EXISTS events (
                seq INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL REFERENCES sessions(id),
                turn_id TEXT NOT NULL REFERENCES turns(id), attempt_id TEXT REFERENCES model_attempts(id),
                kind TEXT NOT NULL, payload TEXT NOT NULL, created_ms INTEGER NOT NULL);
            CREATE INDEX IF NOT EXISTS session_events ON events(session_id,seq);
            CREATE TRIGGER IF NOT EXISTS events_no_update BEFORE UPDATE ON events BEGIN SELECT RAISE(ABORT,'events are append only'); END;
            CREATE TRIGGER IF NOT EXISTS events_no_delete BEFORE DELETE ON events BEGIN SELECT RAISE(ABORT,'events are append only'); END;
            PRAGMA user_version=1;").map_err(|_| STORAGE_ERROR)?;
    }
    if version <= 1 {
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS tool_runs (
            id TEXT PRIMARY KEY, turn_id TEXT NOT NULL REFERENCES turns(id),
            attempt_id TEXT NOT NULL REFERENCES model_attempts(id), call_id TEXT NOT NULL,
            name TEXT NOT NULL, arguments TEXT NOT NULL, state TEXT NOT NULL,
            begun_ms INTEGER NOT NULL, ended_ms INTEGER, result TEXT,
            UNIQUE(attempt_id,call_id)); PRAGMA user_version=2;",
        )
        .map_err(|_| STORAGE_ERROR)?;
    }
    if version <= 2 {
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS turn_ledger_turns (
                id TEXT PRIMARY KEY,
                begun_order INTEGER NOT NULL,
                key TEXT NOT NULL,
                backend TEXT NOT NULL,
                reserved2 INTEGER NOT NULL DEFAULT 0,
                reason TEXT NOT NULL DEFAULT '',
                wake_claim TEXT,
                budget TEXT,
                epoch TEXT NOT NULL DEFAULT '',
                epochs TEXT NOT NULL DEFAULT '[]',
                session_id TEXT NOT NULL DEFAULT '',
                inbound TEXT NOT NULL DEFAULT '[]',
                begun_at INTEGER NOT NULL,
                started_at INTEGER,
                resumed_from TEXT,
                tools TEXT NOT NULL DEFAULT '[]',
                state TEXT NOT NULL,
                outcome_reason TEXT NOT NULL DEFAULT '',
                pause_reason TEXT NOT NULL DEFAULT '',
                pause_detail TEXT NOT NULL DEFAULT '',
                paused_at INTEGER,
                last_pause_reason TEXT NOT NULL DEFAULT '',
                pause_notified INTEGER NOT NULL DEFAULT 0,
                resolution_notified INTEGER NOT NULL DEFAULT 0,
                notification_intent INTEGER NOT NULL DEFAULT 0,
                resolution TEXT,
                resolution_by TEXT NOT NULL DEFAULT '',
                resolution_applied INTEGER NOT NULL DEFAULT 0,
                ended_at INTEGER,
                reattaching INTEGER NOT NULL DEFAULT 0
            );
            CREATE INDEX IF NOT EXISTS turn_ledger_turns_order ON turn_ledger_turns(begun_order);
            CREATE INDEX IF NOT EXISTS turn_ledger_turns_key_order ON turn_ledger_turns(key, begun_order);
            CREATE INDEX IF NOT EXISTS turn_ledger_turns_state ON turn_ledger_turns(state);
            CREATE TABLE IF NOT EXISTS turn_ledger_attempts (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                turn_id TEXT NOT NULL REFERENCES turn_ledger_turns(id) ON DELETE CASCADE,
                rpc_id TEXT NOT NULL,
                session_id TEXT NOT NULL DEFAULT '',
                at INTEGER NOT NULL,
                accepted INTEGER NOT NULL DEFAULT 0,
                dsh_turn INTEGER,
                layers TEXT
            );
            CREATE INDEX IF NOT EXISTS turn_ledger_attempts_turn ON turn_ledger_attempts(turn_id, id);
            CREATE TABLE IF NOT EXISTS turn_ledger_notes (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                turn_id TEXT NOT NULL REFERENCES turn_ledger_turns(id) ON DELETE CASCADE,
                at INTEGER NOT NULL,
                verdict TEXT NOT NULL,
                detail TEXT NOT NULL DEFAULT '',
                rpc_id TEXT,
                outcome TEXT
            );
            CREATE INDEX IF NOT EXISTS turn_ledger_notes_turn ON turn_ledger_notes(turn_id, id);
            CREATE TABLE IF NOT EXISTS turn_ledger_replacements (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                key TEXT NOT NULL,
                old_session TEXT NOT NULL,
                new_session TEXT NOT NULL,
                reason TEXT NOT NULL DEFAULT '',
                at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS turn_ledger_resets (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                seq INTEGER NOT NULL,
                at INTEGER NOT NULL,
                key TEXT NOT NULL,
                why TEXT,
                policy TEXT,
                mode TEXT
            );
            CREATE INDEX IF NOT EXISTS turn_ledger_resets_seq ON turn_ledger_resets(seq);
            CREATE INDEX IF NOT EXISTS turn_ledger_resets_key ON turn_ledger_resets(key, seq);
            CREATE TABLE IF NOT EXISTS turn_ledger_held (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                conversation TEXT NOT NULL,
                event_key TEXT NOT NULL,
                at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS turn_ledger_held_conv ON turn_ledger_held(conversation, id);
            CREATE TABLE IF NOT EXISTS turn_ledger_ended_holds (
                conversation TEXT NOT NULL,
                event_key TEXT NOT NULL,
                at INTEGER NOT NULL,
                PRIMARY KEY (conversation, event_key)
            );
            CREATE TABLE IF NOT EXISTS recovery_reported (
                event_key TEXT PRIMARY KEY,
                reported_ms INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS turn_ledger_meta (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );
            PRAGMA user_version=3;",
        )
        .map_err(|_| STORAGE_ERROR)?;
    }
    if version < 4 {
        verbatim::create_schema(tx).map_err(|_| STORAGE_ERROR)?;
    }
    tx.execute_batch(
        "CREATE INDEX IF NOT EXISTS checkpoint_by_session ON events(session_id,seq) WHERE kind='checkpoint';
         CREATE INDEX IF NOT EXISTS by_turn ON events(turn_id,seq);
         CREATE INDEX IF NOT EXISTS completed_by_conversation ON turns(conversation) WHERE state='completed';
         CREATE INDEX IF NOT EXISTS unfinished_by_conversation ON turns(conversation) WHERE state IN ('running','paused');
         CREATE INDEX IF NOT EXISTS completed_by_session ON turns(session_id) WHERE state='completed';",
    ).map_err(|_| STORAGE_ERROR)?;
    Ok(version)
}

/// Write-capable connection to `data/conversations.db` (WAL, `synchronous=FULL`, `foreign_keys=ON`,
/// `busy_timeout=5000`, `SQLITE_OPEN_NOFOLLOW`). Upgrades schema to v4 inside `BEGIN IMMEDIATE`,
/// imports legacy `turn-ledger.jsonl` / `recovery-reported.json` once if not yet migrated, and
/// retires those legacy files post-commit.
pub(crate) fn open_write_connection(context: &RuntimeContext) -> Result<Connection, String> {
    open_write_with_wait(context, BUSY_WAIT)
}

/// Reset fences run under the social gate. Never queue on a concurrent SQLite writer.
pub(crate) fn try_open_write_connection(context: &RuntimeContext) -> Result<Connection, String> {
    open_write_with_wait(context, Duration::ZERO)
}

/// Validate the database and all names SQLite can access before the first open.
/// Backups, inspectors and writers must reject the same redirected files.
pub(crate) fn database_path(
    context: &RuntimeContext,
    intent: PathIntent,
) -> Result<std::path::PathBuf, String> {
    database_path_with_wait(context, intent, BUSY_WAIT)
}

fn database_path_with_wait(
    context: &RuntimeContext,
    intent: PathIntent,
    wait: Duration,
) -> Result<std::path::PathBuf, String> {
    checked_database(context, intent, wait).map(|(path, _)| path)
}

/// Reuse the confinement checks to distinguish missing, zero-length and
/// populated files without another filesystem read on each ledger write.
fn checked_database(
    context: &RuntimeContext,
    intent: PathIntent,
    #[cfg_attr(not(windows), allow(unused_variables))] wait: Duration,
) -> Result<(std::path::PathBuf, Option<u64>), String> {
    #[cfg(test)]
    INSPECT_PATH_WAIT_OBSERVER.with(|cell| {
        if let Some(observer) = cell.borrow_mut().as_mut() {
            observer(wait);
        }
    });
    #[cfg(unix)]
    let checked = |name: &str, _sidecar: bool| -> Result<_, String> {
        let path = context
            .resolve_path(RuntimeArea::Data, name, intent)
            .map_err(|_| STORAGE_ERROR)?;
        // Opening and closing an extra descriptor can release this process's
        // SQLite byte-range locks. Inspect the directory entry instead.
        use std::os::unix::fs::MetadataExt;
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() && meta.nlink() == 1 => Ok((path, Some(meta.len()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok((path, None)),
            _ => Err(STORAGE_ERROR.into()),
        }
    };
    #[cfg(windows)]
    let checked = |name: &str, sidecar: bool| -> Result<_, bool> {
        use crate::runtime::PathResolutionError::{Canonicalize, LeafMetadata};
        use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;

        let path = context
            .resolve_path_checked(RuntimeArea::Data, name, intent)
            .map_err(|error| {
                // Windows may report the same unlink at either leaf inspection.
                // Repeat all validation, never treat denial as proof of absence.
                sidecar
                    && match error {
                        Canonicalize(io) => {
                            io.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32)
                                || crate::guarded_file::transient(&io)
                        }
                        LeafMetadata(io) => crate::guarded_file::transient(&io),
                        _ => false,
                    }
            })?;
        let file = match crate::guarded_file::open_no_follow_regular(&path, false) {
            Ok(Some(file)) => file,
            Ok(None) => return Ok((path, None)),
            Err(err) => return Err(crate::guarded_file::transient(&err)),
        };
        match crate::guarded_file::file_links_and_size(&file) {
            Ok((1, size)) => Ok((path, Some(size))),
            Ok((0, _)) => Err(sidecar),
            Err(err) => Err(crate::guarded_file::transient(&err)),
            Ok(_) => Err(false),
        }
    };
    #[cfg(windows)]
    let deadline = std::time::Instant::now() + wait.min(Duration::from_millis(500));
    for (name, sidecar) in [
        ("conversations.db-wal", true),
        ("conversations.db-shm", true),
        ("conversations.db-journal", true),
        (DB, false),
    ] {
        #[cfg(unix)]
        {
            let path = checked(name, sidecar)?;
            if name == DB {
                return Ok(path);
            }
        }
        #[cfg(windows)]
        {
            // Windows can report access denied, delete pending or zero links
            // while the last SQLite handle unlinks a sidecar. Revalidate the
            // entire path on each transient retry; refuse security failures immediately.
            let path = loop {
                match checked(name, sidecar) {
                    Ok(path) => break path,
                    Err(true) if !wait.is_zero() => {
                        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                        std::thread::sleep(remaining.min(Duration::from_millis(5)));
                        if std::time::Instant::now() >= deadline {
                            return Err(STORAGE_ERROR.into());
                        }
                    }
                    Err(_) => return Err(STORAGE_ERROR.into()),
                }
            };
            if name == DB {
                return Ok(path);
            }
        }
    }
    unreachable!("checked loop always returns on DB")
}

fn check_legacy_schema(conn: &Connection, version: i64) -> Result<(), String> {
    // A version number alone cannot establish that a returned file is a
    // pre-ledger conversation store. Validate the columns without reading rows.
    for (table, query) in [
        ("sessions", "SELECT id,conversation,generation FROM sessions"),
        ("turns", "SELECT id,session_id,conversation,profile,state,begun_ms,ended_ms,result FROM turns"),
        ("model_attempts", "SELECT id,turn_id,model,endpoint,state,begun_ms,ended_ms,response FROM model_attempts"),
        ("events", "SELECT seq,session_id,turn_id,attempt_id,kind,payload,created_ms FROM events"),
        ("tool_runs", "SELECT id,turn_id,attempt_id,call_id,name,arguments,state,begun_ms,ended_ms,result FROM tool_runs"),
    ] {
        if table == "tool_runs" && version == 1 {
            continue;
        }
        if !conn.table_exists(Some("main"), table).map_err(|_| STORAGE_ERROR)? {
            return Err(STORAGE_ERROR.into());
        }
        let _statement = conn.prepare(query).map_err(|_| STORAGE_ERROR)?;
    }
    Ok(())
}

fn open_write_with_wait(context: &RuntimeContext, wait: Duration) -> Result<Connection, String> {
    // Existing zero-busy writers still tolerate transient sidecar removal;
    // bound access/global writers use try_open_existing_ledger_writer instead.
    let path_wait = if wait.is_zero() { TRY_READ_WAIT } else { wait };
    let (path, size) = checked_database(context, PathIntent::WriteFile, path_wait)?;
    let mut flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    if size.unwrap_or_default() == 0 {
        crate::turn_ledger::check_cold_ledger(context, 0).map_err(|_| STORAGE_ERROR)?;
        if size.is_none() {
            flags |= OpenFlags::SQLITE_OPEN_CREATE;
        }
    }
    let mut conn = Connection::open_with_flags(path, flags).map_err(|_| STORAGE_ERROR)?;
    // Refusing an empty schema must not convert a DELETE-mode probe to
    // WAL. Keep this inspection and WAL selection on one wait budget.
    let started = std::time::Instant::now();
    if size.is_some_and(|len| len > 0) {
        conn.busy_timeout(wait).map_err(|_| STORAGE_ERROR)?;
        let inspection = conn.unchecked_transaction().map_err(|_| STORAGE_ERROR)?;
        let version: i64 = inspection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(|_| STORAGE_ERROR)?;
        if !(0..=SCHEMA_VERSION).contains(&version) {
            return Err(UNSUPPORTED_VERSION_ERROR.into());
        }
        let migrated = version >= LEDGER_VERSION && ledger_migrated(&inspection)?;
        if (1..LEDGER_VERSION).contains(&version) {
            check_legacy_schema(&inspection, version)?;
        }
        inspection.commit().map_err(|_| STORAGE_ERROR)?;
        if !migrated {
            crate::turn_ledger::check_cold_ledger(context, version).map_err(|_| STORAGE_ERROR)?;
        }
    }
    enable_wal(&conn, wait.saturating_sub(started.elapsed()))?;
    conn.busy_timeout(wait).map_err(|_| STORAGE_ERROR)?;
    #[cfg(test)]
    observe_writer_timeout(&conn);
    #[cfg(test)]
    AFTER_WAL_BEFORE_SCHEMA.with(|hook| {
        if let Some(run) = hook.take() {
            run();
        }
    });
    conn.execute_batch("PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;")
        .map_err(|_| STORAGE_ERROR)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| STORAGE_ERROR)?;
    let version = ensure_schema_in_tx(&tx)?;
    let _migrated = crate::turn_ledger::migrate_legacy_in_tx(context, &tx, version)?;
    tx.commit().map_err(|_| STORAGE_ERROR)?;
    crate::turn_ledger::retire_legacy_files(context);
    Ok(conn)
}

#[cfg(test)]
fn observe_writer_timeout(conn: &Connection) {
    OBSERVED_WRITER_TIMEOUTS.with_borrow_mut(|observed| {
        if let Some(timeouts) = observed {
            timeouts.push(conn.query_row("PRAGMA busy_timeout", [], |row| row.get(0)).unwrap_or(-1));
        }
    });
}

/// An existing decision can only be checked on a migrated ledger. Keep the
/// selected handle throughout. A missing file or busy sidecar defers recovery.
fn try_existing_ledger(context: &RuntimeContext, intent: PathIntent) -> Result<Connection, String> {
    let path = database_path_with_wait(&context.without_read_retries(), intent, Duration::ZERO)?;
    let flags = if matches!(intent, PathIntent::WriteFile) {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    };
    let conn = Connection::open_with_flags(path, flags | OpenFlags::SQLITE_OPEN_NOFOLLOW)
        .map_err(|_| STORAGE_ERROR)?;
    conn.busy_timeout(Duration::ZERO).map_err(|_| STORAGE_ERROR)?;
    #[cfg(test)]
    INSPECT_BUSY_TIMEOUT_OBSERVER.with(|cell| {
        if let Some(observer) = cell.borrow_mut().as_mut() {
            observer(0);
        }
    });
    let version: i64 = conn.query_one("PRAGMA user_version", [], |row| row.get(0)).map_err(|_| STORAGE_ERROR)?;
    let mode: String = conn.query_one("PRAGMA journal_mode", [], |row| row.get(0)).map_err(|_| STORAGE_ERROR)?;
    if !(LEDGER_VERSION..=SCHEMA_VERSION).contains(&version)
        || !mode.eq_ignore_ascii_case("wal")
        || !ledger_migrated(&conn)?
    {
        return Err(STORAGE_ERROR.into());
    }
    Ok(conn)
}

pub(crate) fn try_open_existing_ledger_reader(context: &RuntimeContext) -> Result<Connection, String> {
    try_existing_ledger(context, PathIntent::ReadOptionalFile)
}

pub(crate) fn try_open_existing_ledger_writer(context: &RuntimeContext) -> Result<Connection, String> {
    let conn = try_existing_ledger(context, PathIntent::WriteFile)?;
    conn.execute_batch("PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;")
        .map_err(|_| STORAGE_ERROR)?;
    #[cfg(test)]
    observe_writer_timeout(&conn);
    Ok(conn)
}

// A journal-mode upgrade can report SQLITE_BUSY immediately even with a
// busy handler. Retry the upgrade only, before schema or ledger work starts.
fn enable_wal(conn: &Connection, wait: Duration) -> Result<(), String> {
    enable_wal_with(
        conn,
        wait,
        query_wal_mode,
        std::time::Instant::now,
        std::thread::sleep,
    )
}

fn query_wal_mode(conn: &Connection) -> rusqlite::Result<String> {
    // Step through completion so a late failure cannot authorize migration.
    conn.query_one("PRAGMA journal_mode=WAL", [], |row| row.get(0))
}

fn enable_wal_with(
    conn: &Connection,
    wait: Duration,
    mut query: impl FnMut(&Connection) -> rusqlite::Result<String>,
    now: impl Fn() -> std::time::Instant,
    mut sleep: impl FnMut(Duration),
) -> Result<(), String> {
    conn.busy_timeout(Duration::ZERO)
        .map_err(|_| STORAGE_ERROR)?;
    let deadline = now() + wait;
    loop {
        match query(conn) {
            Ok(mode) if mode.eq_ignore_ascii_case("wal") => break,
            Ok(_) => {}
            Err(rusqlite::Error::SqliteFailure(e, _))
                if matches!(
                    e.code,
                    rusqlite::ErrorCode::DatabaseBusy
                        | rusqlite::ErrorCode::DatabaseLocked
                        | rusqlite::ErrorCode::FileLockingProtocolFailed
                ) => {}
            Err(_) => return Err(STORAGE_ERROR.into()),
        }
        let remaining = deadline.saturating_duration_since(now());
        if remaining.is_zero() {
            return Err(STORAGE_ERROR.into());
        }
        sleep(remaining.min(Duration::from_millis(5)));
    }
    conn.busy_timeout(wait).map_err(|_| STORAGE_ERROR.into())
}

pub(crate) fn open_read_only_if_migrated(
    context: &RuntimeContext,
) -> Result<Option<Connection>, String> {
    open_read_only_if_migrated_with_wait(context, ReadWait::ordinary(BUSY_WAIT), false)
}

pub(crate) fn try_open_read_only_if_migrated(
    context: &RuntimeContext,
) -> Result<Option<Connection>, String> {
    open_read_only_if_migrated_with_wait(context, ReadWait::ordinary(TRY_READ_WAIT), false)
}

/// A revocation already owns the restore gate and can retain the work for retry.
pub(crate) fn open_revocation_ledger(
    context: &RuntimeContext,
) -> Result<Option<Connection>, String> {
    open_read_only_if_migrated_with_wait(context, ReadWait::ordinary(Duration::ZERO), false)
}

/// Inspect the live file before a restore which keeps pending access
/// policies. An existing pre-ledger database must still be recognizable.
pub(crate) fn open_retained_ledger(
    context: &RuntimeContext,
    required: bool,
) -> Result<Option<Connection>, String> {
    open_read_only_if_migrated_with_wait(context, ReadWait::ordinary(Duration::ZERO), required)
}

/// Wake publication holds the social gate. Neither SQLite nor a transient
/// Windows sidecar may hold that gate across a retry.
pub(crate) fn open_wake_ledger_once(
    context: &RuntimeContext,
) -> Result<Option<Connection>, String> {
    open_read_only_if_migrated_with_wait(context, ReadWait::ONCE, false)
}

fn open_read_only_if_migrated_with_wait(
    context: &RuntimeContext,
    wait: ReadWait,
    require_existing: bool,
) -> Result<Option<Connection>, String> {
    // Before migration the retained ledger is authoritative, including during restore
    // of a database without the Harness schema. Do not initialize it during inspection.
    let Some((conn, version)) = Store::inspect_read_only_with_deadline(context, wait, None)? else {
        if require_existing {
            return Err("existing access ledger required".into());
        }
        return Ok(None);
    };
    if version < LEDGER_VERSION || !ledger_migrated(&conn)? {
        if require_existing {
            if !(1..LEDGER_VERSION).contains(&version) {
                return Err("existing access ledger required".into());
            }
            check_legacy_schema(&conn, version)?;
        }
        return Ok(None);
    }
    Ok(Some(conn))
}

fn ledger_migrated(conn: &Connection) -> Result<bool, String> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='turn_ledger_meta')
         AND EXISTS(SELECT 1 FROM turn_ledger_meta WHERE key='legacy_migrated' AND value='1')",
        [],
        |r| r.get(0),
    )
    .map_err(|_| STORAGE_ERROR.to_string())
}

#[cfg(test)]
std::thread_local! {
    static AFTER_WAL_BEFORE_SCHEMA: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    static AFTER_EMPTY_VERSION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    pub(crate) static INSPECT_BUSY_TIMEOUT_OBSERVER: std::cell::RefCell<Option<Box<dyn FnMut(i64)>>> =
        const { std::cell::RefCell::new(None) };
    pub(crate) static OBSERVED_WRITER_TIMEOUTS: std::cell::RefCell<Option<Vec<i64>>> =
        const { std::cell::RefCell::new(None) };
    pub(crate) static INSPECT_PATH_WAIT_OBSERVER: std::cell::RefCell<Option<Box<dyn FnMut(Duration)>>> =
        const { std::cell::RefCell::new(None) };
}

/// A single delivery's inspected conversations.db handle. No transaction spans
/// these separate reads, and a new delivery must acquire a fresh handle.
pub(crate) struct WakeHistory(Option<(Connection, i64)>);

impl WakeHistory {
    pub(crate) fn inspect(
        context: &RuntimeContext,
        deadline: Option<std::time::Instant>,
    ) -> Result<Self, String> {
        let wait = match deadline {
            // A progress hook cannot interrupt SQLite's per-statement busy sleep.
            Some(end) => ReadWait {
                busy: Duration::ZERO,
                path: end
                    .checked_duration_since(std::time::Instant::now())
                    .filter(|d| !d.is_zero())
                    .ok_or("wake briefing read budget expired")?,
            },
            None => ReadWait::ordinary(Duration::ZERO),
        };
        let db = Store::inspect_read_only_with_deadline(context, wait, deadline)?;
        Ok(Self(db.filter(|(_, version)| *version > 0)))
    }

    /// Session metadata is available on older databases. Verbatim selectors still require v4.
    fn verbatim(&self) -> Option<&Connection> {
        self.0.as_ref().and_then(|(conn, version)| (*version >= 4).then_some(conn))
    }

    pub(crate) fn with_plan(
        context: &RuntimeContext,
        key: &str,
        generation: &str,
        deadline: std::time::Instant,
    ) -> Result<(Self, Option<Value>), String> {
        let history = Self::inspect(context, Some(deadline))?;
        let prior = match (&history.0, generation.is_empty()) {
            (Some((conn,_)), false) => Some(
                her_memory::run_sql_within(conn, deadline, || {
                    Store::read_wake_briefing_within(conn, key, generation, Some(deadline))
                }).map_err(|_| "wake briefing read budget expired")??,
            ),
            _ => None,
        };
        Ok((history, prior))
    }
}

/// A legacy Wake can turn into a gap without a Checkpoint. Only a new
/// tracked full body can restore its base. Deltas carry that proof forward.
fn note_replayable_projection(record: &mut Value, user: &ChatMessage) {
    if record["chatOnly"] == true || !record["pending"].is_object() {
        return;
    }
    let tracked = matches!(
        user.content.iter().last(),
        Some(ContentPart::Custom(meta))
            if meta.typ() == Some(super::PROMPT_SOURCE_TYPE)
                && matches!(
                    serde_json::from_value::<super::PromptSource>(meta.data["source"].clone()),
                    Ok(super::PromptSource::Rendered { briefing: true, material_tracked: true, .. })
                )
    );
    let base = record["pending"]["full"] == true
        || (record["installed"]["replayable"] == true
            && record["installed"]["generation"] == record["generation"]);
    record["pending"]["replayable"] = json!(tracked && base);
}

// Materialize applied IDs once. Even empty confirmations can otherwise
// rescan all events while a turn admission holds the writer.
const PENDING_HITS_SQL: &str = "SELECT e.turn_id, e.payload FROM events e
    JOIN sessions s ON s.id=e.session_id
    WHERE s.conversation=?1 AND e.turn_id<>?2 AND e.kind='wake_briefing_confirmed'
      AND e.turn_id NOT IN (
          SELECT a.turn_id FROM events a JOIN sessions t ON t.id=a.session_id
          WHERE t.conversation=?1 AND a.kind='wake_briefing_hits_applied'
      )";

impl Store {
    pub fn open(context: &RuntimeContext) -> Result<Self, String> {
        let conn = open_write_connection(context)?;
        Ok(Self {
            context: context.clone(),
            conn: Mutex::new(conn),
        })
    }

    /// Metadata needed to reconcile a stopped, restored snapshot with the retained ledger.
    pub fn unfinished(&self) -> Result<Vec<(String, String, String, i64)>, String> {
        let conn = self.conn.lock().map_err(|_| STORAGE_ERROR)?;
        let mut stmt = conn
            .prepare(
                "SELECT t.id,t.conversation,s.generation,t.begun_ms FROM turns t
            JOIN sessions s ON s.id=t.session_id WHERE t.state='running'",
            )
            .map_err(|_| STORAGE_ERROR)?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .map_err(|_| STORAGE_ERROR)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| STORAGE_ERROR)?;
        Ok(rows)
    }

    fn inspect_read_only(context: &RuntimeContext, wait: Duration) -> Result<Option<(Connection, i64)>, String> {
        Self::inspect_read_only_with_deadline(context, ReadWait::ordinary(wait), None)
    }

    fn inspect_read_only_with_deadline(
        context: &RuntimeContext,
        wait: ReadWait,
        deadline: Option<std::time::Instant>,
    ) -> Result<Option<(Connection, i64)>, String> {
        let path = database_path_with_wait(context, PathIntent::ReadOptionalFile, wait.path)?;
        if !path.try_exists().map_err(|_| STORAGE_ERROR)? {
            return Ok(None);
        }
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|_| STORAGE_ERROR.to_string())?;
        conn.busy_timeout(wait.busy)
            .map_err(|_| STORAGE_ERROR.to_string())?;
        #[cfg(test)]
        INSPECT_BUSY_TIMEOUT_OBSERVER.with(|cell| {
            if let Some(observer) = cell.borrow_mut().as_mut() {
                let timeout_ms: i64 = conn
                    .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
                    .unwrap_or(-1);
                observer(timeout_ms);
            }
        });
        let deadline_guard = match deadline {
            Some(dl) => Some(
                her_memory::SqlDeadlineGuard::arm(&conn, dl)
                    .map_err(|_| "wake briefing read budget expired".to_string())?,
            ),
            None => None,
        };
        // A cold writer can commit between two independent reads. Classify
        // version zero and an empty schema in one snapshot, then release it.
        let inspected = (|| -> Result<Option<i64>, String> {
            let tx = conn.unchecked_transaction().map_err(|_| STORAGE_ERROR)?;
            let version: i64 = tx
                .query_row("PRAGMA user_version", [], |r| r.get(0))
                .map_err(|_| STORAGE_ERROR)?;
            if !(0..=SCHEMA_VERSION).contains(&version) {
                return Err(UNSUPPORTED_VERSION_ERROR.into());
            }
            #[cfg(test)]
            if version == 0 {
                AFTER_EMPTY_VERSION.with(|hook| {
                    if let Some(run) = hook.take() {
                        run();
                    }
                });
            }
            let empty = version == 0
                && tx
                    .query_row(
                        "SELECT NOT EXISTS(SELECT 1 FROM sqlite_schema)",
                        [],
                        |row| row.get::<_, bool>(0),
                    )
                    .map_err(|_| STORAGE_ERROR)?;
            tx.commit().map_err(|_| STORAGE_ERROR)?;
            Ok((!empty).then_some(version))
        })();
        if deadline_guard.is_some_and(her_memory::SqlDeadlineGuard::finish) {
            return Err("wake briefing read budget expired".into());
        }
        let Some(version) = inspected? else {
            return Ok(None);
        };
        if version == 0 && deadline.is_some() {
            return Err(UNSUPPORTED_VERSION_ERROR.into());
        }
        Ok(Some((conn, version)))
    }

    fn open_read_only(
        context: &RuntimeContext,
        wait: Duration,
    ) -> Result<Option<Connection>, String> {
        Self::open_read_only_with_wait(context, ReadWait::ordinary(wait))
    }

    fn open_read_only_with_wait(
        context: &RuntimeContext,
        wait: ReadWait,
    ) -> Result<Option<Connection>, String> {
        let Some((conn, version)) = Self::inspect_read_only_with_deadline(context, wait, None)? else {
            return Ok(None);
        };
        if version == 0 {
            return Err(UNSUPPORTED_VERSION_ERROR.into());
        }
        Ok(Some(conn))
    }

    /// A previously present file can still belong to the first writer.
    /// Defer if it disappeared, is version zero or a lock hides its version.
    /// Other errors keep the original presence requirement and permit
    /// emergency revocation even when the existing ledger is damaged.
    pub(crate) fn unfinished_for_access(context: &RuntimeContext) -> bool {
        let Ok((path, size)) = checked_database(context, PathIntent::ReadOptionalFile, Duration::ZERO) else {
            return false;
        };
        if size.is_none_or(|bytes| bytes == 0) {
            return true;
        }
        let version = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        ).and_then(|conn| {
            conn.busy_timeout(Duration::ZERO)?;
            conn.query_one("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
        });
        match version {
            Ok(version) => version == 0,
            Err(error) => matches!(error.sqlite_error_code(), Some(
                rusqlite::ErrorCode::DatabaseBusy
                    | rusqlite::ErrorCode::DatabaseLocked
                    | rusqlite::ErrorCode::FileLockingProtocolFailed
            )),
        }
    }

    /// Resolve only the session belonging to each currently authorized token generation.
    /// Runs outside `locks/social-v2.lock`, so allow `BUSY_WAIT` for concurrent WAL recovery.
    pub(crate) fn live_sessions(
        context: &RuntimeContext,
        generations: std::collections::BTreeMap<String, String>,
    ) -> Result<std::collections::BTreeMap<String, String>, String> {
        Self::read_sessions(context, &generations, ReadWait::ordinary(BUSY_WAIT))
    }

    /// Stopped-runtime inspection tolerates a brief WAL checkpoint or sidecar unlink.
    pub(crate) fn try_live_sessions(
        context: &RuntimeContext,
        generations: std::collections::BTreeMap<String, String>,
    ) -> Result<std::collections::BTreeMap<String, String>, String> {
        Self::read_sessions(context, &generations, ReadWait::ordinary(TRY_READ_WAIT))
    }

    /// Publication holds the social gate. Release it before retrying any conflict.
    pub(crate) fn live_sessions_once(
        context: &RuntimeContext,
        generations: std::collections::BTreeMap<String, String>,
    ) -> Result<std::collections::BTreeMap<String, String>, String> {
        Self::read_sessions(context, &generations, ReadWait::ONCE)
    }

    pub(crate) fn revocation_sessions(
        context: &RuntimeContext,
        generations: &std::collections::BTreeMap<String, String>,
    ) -> Result<std::collections::BTreeMap<String, String>, String> {
        Self::read_sessions(context, generations, ReadWait::ordinary(Duration::ZERO))
    }

    fn read_sessions(
        context: &RuntimeContext,
        generations: &std::collections::BTreeMap<String, String>,
        wait: ReadWait,
    ) -> Result<std::collections::BTreeMap<String, String>, String> {
        let Some(conn) = Self::open_read_only_with_wait(context, wait)? else {
            return Ok(std::collections::BTreeMap::new());
        };
        Self::sessions_on(&conn, generations)
    }

    /// Resolve session identities on the caller's existing read snapshot.
    pub(crate) fn sessions_on(
        conn: &Connection,
        generations: &std::collections::BTreeMap<String, String>,
    ) -> Result<std::collections::BTreeMap<String, String>, String> {
        let mut sessions = std::collections::BTreeMap::new();
        let mut query = conn
            .prepare("SELECT id FROM sessions WHERE conversation=?1 AND generation=?2")
            .map_err(|_| STORAGE_ERROR)?;
        for (key, generation) in generations {
            let mut rows = query.query(params![key, generation]).map_err(|_| STORAGE_ERROR)?;
            if let Some(row) = rows.next().map_err(|_| STORAGE_ERROR)? {
                let id: String = row.get(0).map_err(|_| STORAGE_ERROR)?;
                if id.is_empty() || rows.next().map_err(|_| STORAGE_ERROR)?.is_some() {
                    return Err(STORAGE_ERROR.into());
                }
                sessions.insert(key.clone(), id);
            }
        }
        Ok(sessions)
    }

    /// Return the newest checkpoint's summary and anchors for `(conversation, generation)` without
    /// creating `conversations.db`, optionally bounded by an absolute `deadline`.
    fn latest_checkpoint_summary_within(
        history: &WakeHistory,
        conversation: &str,
        generation: &str,
        deadline: Option<std::time::Instant>,
    ) -> Result<Option<(String, Vec<verbatim::read::Anchor>)>, String> {
        if conversation.is_empty() || generation.is_empty() {
            return Ok(None);
        }
        let Some((conn,_)) = &history.0 else { return Ok(None) };
        let guard = match deadline {
            Some(dl) => Some(
                her_memory::SqlDeadlineGuard::arm(conn, dl)
                    .map_err(|_| "wake briefing read budget expired".to_string())?,
            ),
            None => None,
        };
        let res = (|| -> Result<Option<(String, Vec<verbatim::read::Anchor>)>, String> {
            let mut rows = conn
                .prepare("SELECT id FROM sessions WHERE conversation=?1 AND generation=?2")
                .map_err(|_| STORAGE_ERROR)?
                .query_map(params![conversation, generation], |r| r.get::<_, String>(0))
                .map_err(|_| STORAGE_ERROR)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| STORAGE_ERROR)?;
            if rows.len() > 1 {
                return Err(STORAGE_ERROR.into());
            }
            if deadline.is_some_and(|dl| std::time::Instant::now() >= dl) {
                return Err("wake briefing read budget expired".into());
            }
            let Some(session) = rows.pop() else {
                return Ok(None);
            };
            let (_through, summary, anchors) = latest_checkpoint(conn, &session)?;
            Ok(summary.map(|text| (text, anchors)))
        })();
        if guard.is_some_and(her_memory::SqlDeadlineGuard::finish)
            || deadline.is_some_and(|dl| std::time::Instant::now() >= dl)
        {
            return Err("wake briefing read budget expired".into());
        }
        res
    }

    /// Whether the active `(conversation, generation)` already recorded a confirmed full-mode wake briefing.
    pub fn has_briefing(
        context: &RuntimeContext,
        conversation: &str,
        generation: &str,
    ) -> Result<bool, String> {
        let Some(conn) = Self::open_read_only(context, TRY_READ_WAIT)? else {
            return Ok(false);
        };
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM events e JOIN turns t ON e.turn_id=t.id
             JOIN sessions s ON s.id=e.session_id
             WHERE s.conversation=?1 AND s.generation=?2 AND e.kind='wake_briefing'
               AND COALESCE(json_extract(e.payload,'$.chatOnly'),0)<>1
               AND t.state='completed'
               AND json_extract(e.payload,'$.installed') IS NOT NULL
               AND (
                   EXISTS(SELECT 1 FROM events c WHERE c.session_id=e.session_id AND c.turn_id=e.turn_id AND c.kind='wake_briefing_confirmed')
                   OR NOT (
                       EXISTS(SELECT 1 FROM events te WHERE te.session_id=e.session_id AND te.turn_id=e.turn_id AND te.kind='turn_ended' AND json_extract(te.payload,'$.reason')='observationSleep')
                       AND NOT EXISTS(SELECT 1 FROM events a WHERE a.session_id=e.session_id AND a.turn_id=e.turn_id AND a.kind='assistant')
                   )
               ))",
            params![conversation, generation],
            |r| r.get(0),
        )
        .map_err(|_| STORAGE_ERROR.to_string())
    }

    /// A restored intent without a definite outcome still needs administrator confirmation.
    pub fn has_unsettled_tools(&self, turn: &str) -> Result<bool, String> {
        let conn = self.conn.lock().map_err(|_| STORAGE_ERROR)?;
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM tool_runs WHERE turn_id=?1 AND state IN ('running','uncertain'))
             OR EXISTS(SELECT 1 FROM events s WHERE s.turn_id=?1 AND
                 (s.kind='search_uncertain' OR (s.kind='search_granted' AND NOT EXISTS
                    (SELECT 1 FROM events r WHERE r.attempt_id=s.attempt_id AND r.kind IN ('search','model_not_submitted')))))",
            [turn],
            |r| r.get(0),
        )
        .map_err(|_| STORAGE_ERROR.into())
    }

    /// A billed or potentially billed provider action also prevents unexecuted-wake recovery.
    pub fn has_tool_runs(&self, turn: &str) -> Result<bool, String> {
        let conn = self.conn.lock().map_err(|_| STORAGE_ERROR)?;
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM tool_runs WHERE turn_id=?1)
             OR EXISTS(SELECT 1 FROM events WHERE turn_id=?1 AND
                 kind IN ('search_observed','search_uncertain','search_possible_charge'))",
            [turn],
            |r| r.get(0),
        )
        .map_err(|_| STORAGE_ERROR.into())
    }

    pub(super) fn hosted_search_observed(&self, turn: &str) -> Result<bool, String> {
        let conn = self.conn.lock().map_err(|_| STORAGE_ERROR)?;
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM events WHERE turn_id=?1 AND kind='search_observed')",
            [turn], |row| row.get(0),
        ).map_err(|_| STORAGE_ERROR.into())
    }

    pub fn status(&self, turn: &str) -> Result<Option<Status>, String> {
        let conn = self.conn.lock().map_err(|_| STORAGE_ERROR)?;
        // Restore can reconcile a completed turn whose final text was absent from the snapshot.
        let row: Option<(String, String, bool)> = conn
            .query_row(
                "SELECT t.state,t.result,
                    CASE WHEN t.state='completed' AND t.result='' THEN EXISTS(
                        SELECT 1 FROM events e WHERE e.session_id=t.session_id
                        AND e.turn_id=t.id AND e.kind='turn_ended'
                        AND json_extract(e.payload,'$.reason')='observationSleep'
                    ) ELSE 0 END
                 FROM turns t WHERE t.id=?1",
                [turn],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(|_| STORAGE_ERROR)?;
        row.map(|(state, result, observation_sleep)| match state.as_str() {
            "running" => Ok(Status::Running),
            "completed" if observation_sleep => Ok(Status::ObservationSleep),
            "completed" => Ok(Status::Completed(result)),
            "failed" => Ok(Status::Failed(result)),
            "cancelled" => Ok(Status::Cancelled),
            "paused" => {
                let pause: Value = serde_json::from_str(&result).map_err(|_| STORAGE_ERROR)?;
                Ok(Status::Paused {
                    reason: pause["reason"].as_str().ok_or(STORAGE_ERROR)?.into(),
                    detail: pause["detail"].as_str().ok_or(STORAGE_ERROR)?.into(),
                })
            }
            _ => Err(STORAGE_ERROR.into()),
        })
        .transpose()
    }

    /// The latest completed canonical wake, including observation sleep, is eligible for replay.
    /// If a checkpoint covers its full briefing, the next wake supplies a fresh base.
    pub(crate) fn wake_briefing(&self, conversation: &str, generation: &str) -> Result<Value, String> {
        let conn = self.conn.lock().map_err(|_| STORAGE_ERROR)?;
        Self::read_wake_briefing(&conn, conversation, generation)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn wake_briefing_if_present(
        context: &RuntimeContext,
        conversation: &str,
        generation: &str,
    ) -> Result<Option<Value>, String> {
        Self::open_read_only(context, BUSY_WAIT)?
            .map(|conn| Self::read_wake_briefing(&conn, conversation, generation))
            .transpose()
    }

    /// Reads the durable `recalled` list confirmed directly on `turn`, before cumulative session merge.
    pub(crate) fn turn_confirmed_recalled(
        context: &RuntimeContext,
        turn: &str,
    ) -> Result<Option<Vec<i64>>, String> {
        let Some(conn) = Self::open_read_only(context, BUSY_WAIT)? else {
            return Ok(None);
        };
        let payload: Option<String> = conn
            .query_row(
                "SELECT payload FROM events WHERE turn_id=?1 AND kind='wake_briefing_confirmed' ORDER BY seq DESC LIMIT 1",
                [turn],
                |r| r.get(0),
            )
            .optional()
            .map_err(|_| STORAGE_ERROR)?;
        let Some(payload) = payload else {
            return Ok(None);
        };
        let val: Value = serde_json::from_str(&payload).map_err(|_| STORAGE_ERROR)?;
        let ids = val["recalled"]
            .as_array()
            .map(|arr| arr.iter().filter_map(Value::as_i64).collect())
            .unwrap_or_default();
        Ok(Some(ids))
    }

    fn read_wake_briefing(
        conn: &Connection,
        conversation: &str,
        generation: &str,
    ) -> Result<Value, String> {
        Self::read_wake_briefing_within(conn, conversation, generation, None)
    }

    fn read_wake_briefing_within(
        conn: &Connection,
        conversation: &str,
        generation: &str,
        deadline: Option<std::time::Instant>,
    ) -> Result<Value, String> {
        use std::collections::{BTreeMap, HashSet};

        let check = || {
            if deadline.is_some_and(|dl| std::time::Instant::now() >= dl) {
                Err("wake briefing read budget expired")
            } else {
                Ok(())
            }
        };
        // All event sets belong to one session and one read snapshot. A correlated
        // lookup by turn would rescan session_events for every historical receipt.
        check()?;
        let tx = conn.unchecked_transaction().map_err(|_| STORAGE_ERROR)?;
        check()?;
        let session: Option<String> = tx
            .query_row(
                "SELECT id FROM sessions WHERE conversation=?1 AND generation=?2",
                params![conversation, generation],
                |row| row.get(0),
            )
            .optional()
            .map_err(|_| STORAGE_ERROR)?;
        let Some(session) = session else {
            return Ok(crate::briefing_delivery::fresh(conversation, generation));
        };

        // Only decode terminal reasons for eligible unconfirmed turns. An unrelated
        // legacy event with malformed JSON must not invalidate a confirmed receipt.
        const INSTALLED: &str = "FROM events e JOIN turns t ON e.turn_id=t.id
             WHERE e.session_id=?1 AND e.kind='wake_briefing'
               AND COALESCE(json_extract(e.payload,'$.chatOnly'),0)<>1
               AND t.state='completed'
               AND json_extract(e.payload,'$.installed') IS NOT NULL";
        const CONFIRMED: &str =
            "(SELECT turn_id FROM events WHERE session_id=?1 AND kind='wake_briefing_confirmed')";
        const LEGACY_DELIVERED: &str = "NOT (
            e.turn_id IN (
                SELECT z.turn_id FROM events z
                WHERE z.session_id=?1 AND z.kind='turn_ended'
                  AND CASE WHEN z.turn_id IN (
                      SELECT b.turn_id FROM events b JOIN turns bt ON bt.id=b.turn_id
                      WHERE b.session_id=?1 AND b.kind='wake_briefing' AND bt.state='completed'
                        AND COALESCE(json_extract(b.payload,'$.chatOnly'),0)<>1
                        AND json_extract(b.payload,'$.installed') IS NOT NULL
                        AND b.turn_id NOT IN (SELECT turn_id FROM events WHERE session_id=?1 AND kind='wake_briefing_confirmed')
                  ) THEN json_extract(z.payload,'$.reason')='observationSleep' END
            )
            AND e.turn_id NOT IN (SELECT turn_id FROM events WHERE session_id=?1 AND kind='assistant')
        )";
        // events.turn_id is NOT NULL. Membership and anti-membership therefore
        // match confirmation, sleep and assistant existence without a NULL trap.
        check()?;
        let current: Option<(i64, String, String)> = tx
            .query_row(
                &format!(
                    "SELECT e.seq,e.session_id,e.payload {INSTALLED}
             AND (e.turn_id IN {CONFIRMED} OR {LEGACY_DELIVERED})
             ORDER BY e.seq DESC LIMIT 1"
                ),
                [&session],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(|_| STORAGE_ERROR)?;
        let (mimic_seq, mut record) = match current {
            Some((seq, session, payload)) => {
                let mut record: Value =
                    serde_json::from_str(&payload).map_err(|_| STORAGE_ERROR)?;
                check()?;
                let through = latest_checkpoint(&tx, &session)?.0;
                let full_seq = record["fullSeq"].as_i64().unwrap_or(0);
                if full_seq > 0 && through >= full_seq {
                    crate::briefing_delivery::history_gap(&mut record, through);
                }
                if record["installed"]["replayable"] != true {
                    record["needsBriefing"] = json!(true);
                    record["pending"] = Value::Null;
                }
                (seq, record)
            }
            None => (0, crate::briefing_delivery::fresh(conversation, generation)),
        };
        check()?;
        // A successful tool call confirms this generation even if the turn
        // later fails. Its messages cannot supply a full replay base.
        let latest_confirmed: Option<String> = tx
            .query_row(
                "SELECT e.payload FROM events e
                 JOIN turns t ON e.turn_id=t.id
                 WHERE e.session_id=?1 AND e.kind='wake_briefing'
                   AND e.seq>?2
                   AND (t.state<>'completed' OR COALESCE(json_extract(e.payload,'$.chatOnly'),0)=1)
                   AND e.turn_id IN (SELECT turn_id FROM events WHERE session_id=?1 AND kind='wake_briefing_confirmed')
                 ORDER BY e.seq DESC LIMIT 1",
                params![session, mimic_seq],
                |row| row.get(0),
            )
            .optional()
            .map_err(|_| STORAGE_ERROR)?;
        if let Some(payload) = latest_confirmed {
            if let Ok(val) = serde_json::from_str::<Value>(&payload) {
                let current_gen = record["generation"].as_u64().unwrap_or(0);
                let confirmed_gen = val["generation"].as_u64().unwrap_or(0);
                if (mimic_seq == 0 && current_gen == 0 && confirmed_gen == 0) || confirmed_gen > current_gen {
                    if confirmed_gen > current_gen {
                        record["generation"] = serde_json::json!(confirmed_gen);
                        if let Some(fields) = record.as_object_mut() {
                            fields.remove("confirmedIncarnations");
                        }
                        record["pending"] = Value::Null;
                        record["needsBriefing"] = json!(true);
                    }
                    record["persona"] = val["persona"].clone();
                }
            }
        }
        let record_gen = record["generation"].as_u64().unwrap_or(0);
        let mut confirmed = false;
        let mut seen = HashSet::new();
        let mut recalled = Vec::new();
        let mut by_inc = BTreeMap::<String, (HashSet<i64>, Vec<Value>)>::new();
        let mut keep = |receipt: &Value| -> Result<(), String> {
            let incarnation = receipt["memoryIncarnation"]
                .as_str()
                .filter(|s| !s.is_empty());
            if let Some(ids) = receipt["recalled"].as_array() {
                for value in ids {
                    check()?;
                    let Some(id) = value.as_i64() else { continue };
                    if seen.insert(id) {
                        recalled.push(Value::from(id));
                    }
                    if let Some(inc) = incarnation {
                        let (seen, ordered) = by_inc.entry(inc.to_owned()).or_default();
                        if seen.insert(id) {
                            ordered.push(Value::from(id));
                        }
                    }
                }
            }
            Ok(())
        };

        // A missing or non-u64 generation falls back to this turn's last
        // Briefing. Read its payload into Rust only when that fallback is needed.
        {
            check()?;
            let mut stmt = tx
                .prepare(
                    "WITH latest AS MATERIALIZED (
                     SELECT turn_id,MAX(seq) AS seq FROM events
                     WHERE session_id=?1 AND kind='wake_briefing'
                     GROUP BY turn_id
                 )
                 SELECT e.payload,w.payload FROM events e
                 LEFT JOIN latest b ON b.turn_id=e.turn_id
                 LEFT JOIN events w ON w.seq=b.seq
                 WHERE e.session_id=?1 AND e.kind='wake_briefing_confirmed'
                 ORDER BY e.seq ASC",
                )
                .map_err(|_| STORAGE_ERROR)?;
            check()?;
            let mut rows = stmt.query([&session]).map_err(|_| STORAGE_ERROR)?;
            loop {
                check()?;
                let Some(row) = rows.next().map_err(|_| STORAGE_ERROR)? else {
                    break;
                };
                let raw: String = row.get(0).map_err(|_| STORAGE_ERROR)?;
                let Ok(receipt) = serde_json::from_str::<Value>(&raw) else {
                    continue;
                };
                let receipt_gen = match receipt["generation"].as_u64() {
                    Some(generation) => generation,
                    None => {
                        let fallback: Option<String> = row.get(1).map_err(|_| STORAGE_ERROR)?;
                        fallback
                            .as_deref()
                            .and_then(|v| serde_json::from_str::<Value>(v).ok())
                            .and_then(|wb| {
                                wb.pointer("/installed/generation")
                                    .and_then(Value::as_u64)
                                    .or_else(|| wb["generation"].as_u64())
                            })
                            .unwrap_or(0)
                    }
                };
                if receipt_gen == record_gen {
                    confirmed = true;
                    keep(&receipt)?;
                }
            }
        }
        // Confirmed IDs precede any qualifying legacy installations, each
        // in ascending event order. Sleep-only legacy turns did not deliver.
        {
            check()?;
            let mut stmt = tx
                .prepare(&format!(
                    "SELECT e.payload {INSTALLED}
                 AND e.turn_id NOT IN {CONFIRMED} AND {LEGACY_DELIVERED}
                 ORDER BY e.seq ASC"
                ))
                .map_err(|_| STORAGE_ERROR)?;
            check()?;
            let mut rows = stmt.query([&session]).map_err(|_| STORAGE_ERROR)?;
            loop {
                check()?;
                let Some(row) = rows.next().map_err(|_| STORAGE_ERROR)? else {
                    break;
                };
                let raw: String = row.get(0).map_err(|_| STORAGE_ERROR)?;
                let Ok(wb) = serde_json::from_str::<Value>(&raw) else {
                    continue;
                };
                if wb.pointer("/installed/generation").and_then(Value::as_u64) == Some(record_gen) {
                    keep(&wb["installed"])?;
                }
            }
        }
        if confirmed || !recalled.is_empty() {
            record["confirmedGeneration"] = json!(record_gen);
            record["confirmedRecalled"] = Value::Array(recalled);
            if !by_inc.is_empty() {
                let mut incarnations = serde_json::Map::new();
                for (inc, (_, ids)) in by_inc {
                    check()?;
                    incarnations.insert(inc, Value::Array(ids));
                }
                record["confirmedIncarnations"] = Value::Object(incarnations);
            }
        }
        check()?;
        Ok(record)
    }

    /// Whether the session `(conversation, generation)` already has a `budget` or `rotation` checkpoint.
    pub(super) fn has_compaction_checkpoint(
        &self,
        conversation: &str,
        generation: &str,
    ) -> Result<bool, String> {
        let conn = self.conn.lock().map_err(|_| STORAGE_ERROR)?;
        conn.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM events e JOIN sessions s ON s.id=e.session_id
                WHERE s.conversation=?1 AND s.generation=?2 AND e.kind='checkpoint'
                  AND json_extract(e.payload,'$.purpose') IN ('budget','rotation')
            )",
            params![conversation, generation],
            |r| r.get(0),
        )
        .map_err(|_| STORAGE_ERROR.into())
    }

    /// Install and persist the reassembled `wake_briefing` and user message for `turn` so
    /// `needsBriefing`, `fullSeq`, `generation`, rule watermarks, and the reassembled prompt
    /// survive into subsequent wakes and history replays.
    pub(super) fn commit_reassembled_wake_briefing(
        &self,
        turn: &str,
        record: &mut Value,
        reassembled_text: &str,
        reassembled_user: &ChatMessage,
    ) -> Result<(), String> {
        let known = record_credentials(&self.context)?;
        let mut conn = self.conn.lock().map_err(|_| STORAGE_ERROR)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| STORAGE_ERROR)?;
        let session = running_session(&tx, turn)?;
        let user_seq: i64 = tx
            .query_row(
                "SELECT seq FROM events WHERE session_id=?1 AND turn_id=?2 AND kind='user' ORDER BY seq DESC LIMIT 1",
                params![session, turn],
                |r| r.get(0),
            )
            .map_err(|_| STORAGE_ERROR)?;
        if record["pending"]["full"] == true {
            record["pendingFullSeq"] = json!(user_seq);
        }
        note_replayable_projection(record, reassembled_user);
        record["pendingUserSeq"] = json!(user_seq);
        append(&known, &tx, &session, turn, None, "wake_briefing", record.clone())?;
        append(
            &known,
            &tx,
            &session,
            turn,
            None,
            "user_reassembled",
            json!({"text": reassembled_text, "message": reassembled_user}),
        )?;
        tx.commit().map_err(|_| STORAGE_ERROR)?;
        Ok(())
    }

    #[cfg(test)]
    pub fn admit(&self, request: &TurnRequest) -> Result<History, String> {
        let history = self.admit_with_briefing(request, &mut request.user_message(), None, None)?;
        self.start_test_attempt(request)?;
        Ok(history)
    }

    #[cfg(test)]
    pub(crate) fn start_test_attempt(&self, request: &TurnRequest) -> Result<String, String> {
        self.next_attempt(request, request.route.start, Default::default(), "fixture", Default::default())
    }

    pub(crate) fn history_for_extraction(
        context: &RuntimeContext,
        key: &str,
        generation: &str,
    ) -> Result<Option<History>, String> {
        let Some(conn) = Self::open_read_only(context, BUSY_WAIT)? else {
            return Ok(None);
        };
        let initial = crate::turn_engine::handover_summary(context, key, generation)?;
        let tx = conn.unchecked_transaction().map_err(|_| STORAGE_ERROR)?;
        let session = tx.query_row("SELECT id FROM sessions WHERE conversation=?1 AND generation=?2
            AND NOT EXISTS(SELECT 1 FROM turns WHERE conversation=?1 AND state IN ('running','paused'))",
            params![key,generation], |row| row.get(0)).optional().map_err(|_| STORAGE_ERROR)?;
        session
            .map(|session| Self::load_history(&tx, session, initial, replay::Window::Extraction { after: 0 }, None))
            .transpose()
    }

    pub(super) fn later_rounds(
        context: &RuntimeContext,
        session: &str,
        after: i64,
    ) -> Result<History, String> {
        let conn = Self::open_read_only(context, Duration::ZERO)?.ok_or(STORAGE_ERROR)?;
        let tx = conn.unchecked_transaction().map_err(|_| STORAGE_ERROR)?;
        Self::load_history(
            &tx,
            session.to_owned(),
            None,
            replay::Window::Extraction { after },
            None,
        )
    }

    fn load_history(
        tx: &Connection,
        session: String,
        initial: Option<String>,
        window: replay::Window,
        briefing: Option<&Value>,
    ) -> Result<History, String> {
        let (through, summary, anchors) = latest_checkpoint(tx, &session)?;
        let summary = if through == 0 {
            summary.or(initial)
        } else {
            summary
        };
        let activity = if matches!(window, replay::Window::Extraction { after: 0 }) {
            preparation::latest(tx, &session)?
        } else {
            None
        };
        let history = {
            let (facts, gap) = window
                .facts(tx, &session, through)
                .map_err(|_| STORAGE_ERROR)?;
            // Only the retained turns can contribute metadata to this replay.
            // Pending hit recovery has its own independent scan.
            let retained = serde_json::to_string(
                &facts.iter().map(|fact| &fact.1).collect::<std::collections::BTreeSet<_>>(),
            ).map_err(|_| STORAGE_ERROR)?;
            let mut confirmed_stmt = tx
                .prepare("SELECT turn_id, payload FROM json_each(?2) AS page CROSS JOIN events
                    WHERE turn_id=page.value AND session_id=?1 AND kind='wake_briefing_confirmed' ORDER BY seq")
                .map_err(|_| STORAGE_ERROR)?;
            let mut confirmed_turns: std::collections::HashMap<String, (Vec<i64>, Option<String>)> =
                std::collections::HashMap::new();
            for row in confirmed_stmt
                .query_map(params![session, retained], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .map_err(|_| STORAGE_ERROR)?
            {
                let (t_id, p_str) = row.map_err(|_| STORAGE_ERROR)?;
                let p_val: Value = serde_json::from_str(&p_str).map_err(|_| STORAGE_ERROR)?;
                let ids: Vec<i64> = p_val["recalled"]
                    .as_array()
                    .map(|arr| arr.iter().filter_map(Value::as_i64).collect())
                    .unwrap_or_default();
                let inc = p_val["memoryIncarnation"].as_str().map(str::to_string);
                confirmed_turns.insert(t_id, (ids, inc));
            }
            drop(confirmed_stmt);
            let sections = briefing
                .and_then(|record| record.pointer("/pending/sections"));
            // Old rendered wakes lack Relationship offsets. Their admission
            // receipt still identifies which sections this full view or delta
            // actually carried. The final installation also lists unchanged
            // sections, so prefer the pending receipt when both are present.
            let mut wb_stmt = tx
                .prepare("SELECT turn_id,json_extract(payload,'$.pending.full'),
                    json_extract(payload,'$.pending.sections.impressions'),
                    json_extract(payload,'$.pending.sections.shared_history'),
                    json_extract(payload,'$.installed.sections.impressions'),
                    json_extract(payload,'$.installed.sections.shared_history')
                    FROM json_each(?3) AS page CROSS JOIN events
                    WHERE turn_id=page.value AND session_id=?1 AND seq>?2 AND kind='wake_briefing' ORDER BY seq")
                .map_err(|_| STORAGE_ERROR)?;
            let mut wb_turns = std::collections::HashMap::new();
            let receipts = wb_stmt
                .query_map(params![session, through, retained], |r| {
                    let revisions = |i| -> rusqlite::Result<[Option<String>; 2]> {
                        Ok([r.get(i)?, r.get(i + 1)?])
                    };
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<bool>>(1)?,
                        revisions(2usize)?,
                        revisions(4usize)?,
                    ))
                })
                .map_err(|_| STORAGE_ERROR)?;
            for receipt in receipts {
                let (turn, full, pending, installed) = receipt.map_err(|_| STORAGE_ERROR)?;
                if full.is_none() && wb_turns.contains_key(&turn) {
                    continue;
                }
                let offered = if full.is_some() { &pending } else { &installed };
                let stale = ["impressions", "shared_history"]
                    .into_iter()
                    .enumerate()
                    .any(|(i, name)| {
                        offered[i].as_deref().is_some_and(|revision| {
                            (full != Some(false) || installed[i].as_deref() != Some(revision))
                                && sections.and_then(|s| s[name].as_str()) != Some(revision)
                        })
                    });
                wb_turns.insert(turn, stale);
            }
            drop(wb_stmt);
            let mut legacy_stmt = tx
                .prepare("SELECT DISTINCT turn_id FROM json_each(?2) AS page CROSS JOIN events
                    WHERE turn_id=page.value AND session_id=?1 AND kind='assistant'")
                .map_err(|_| STORAGE_ERROR)?;
            let legacy_confirmed: std::collections::HashSet<String> = legacy_stmt
                .query_map(params![session, retained], |r| r.get::<_, String>(0))
                .map_err(|_| STORAGE_ERROR)?
                .collect::<Result<_, _>>()
                .map_err(|_| STORAGE_ERROR)?;
            drop(legacy_stmt);

            // Facts are grouped by turn: one round each, in event order.
            let mut rounds: Vec<(String, Round)> = Vec::new();
            for (seq, turn, kind, payload) in facts {
                let payload: Value = serde_json::from_str(&payload).map_err(|_| STORAGE_ERROR)?;
                let mut message: ChatMessage = match payload.get("message") {
                    Some(message) => serde_json::from_value(message.clone()).map_err(|_| STORAGE_ERROR)?,
                    // Version 1 events predate tools. Preserve their append-only bytes.
                    None => {
                        let text = payload["text"].as_str().ok_or(STORAGE_ERROR)?.to_string();
                        if kind == "user" || kind == "user_reassembled" {
                            ChatMessage::user(text)
                        } else {
                            ChatMessage::assistant(text).with_reasoning_content(
                                payload["raw"]["captured_reasoning_content"]
                                    .as_str()
                                    .map(str::to_string),
                            )
                        }
                    }
                };
                if matches!(kind.as_str(), "user" | "user_reassembled") {
                    super::project_relationships(
                        &mut message,
                        sections,
                        wb_turns.get(&turn) == Some(&true),
                    )?;
                }
                let pieces = payload.get("historyPieces").map(|v|serde_json::from_value(v.clone()))
                    .transpose().map_err(|_|STORAGE_ERROR)?.unwrap_or_default();
                let (confirmed_recalled, confirmed_incarnation) = confirmed_turns
                    .get(&turn)
                    .map(|(ids, inc)| (ids.clone(), inc.clone()))
                    .unwrap_or_default();
                let confirmed = confirmed_turns.contains_key(&turn) || legacy_confirmed.contains(&turn);
                let tracked_material = confirmed_turns.contains_key(&turn) || wb_turns.contains_key(&turn);
                match rounds.last_mut() {
                    Some((last, round)) if *last == turn => {
                        round.through = seq;
                        if kind == "user_reassembled" && !round.messages.is_empty() {
                            round.messages[0] = message;
                            round.positions[0] = seq;
                            round.pieces[0] = pieces;
                        } else {
                            round.messages.push(message);
                            round.positions.push(seq);
                            round.pieces.push(pieces);
                        }
                    }
                    _ => rounds.push((
                        turn,
                        Round {
                            through: seq,
                            confirmed,
                            tracked_material,
                            confirmed_recalled,
                            confirmed_incarnation,
                            messages: vec![message],
                            positions: vec![seq],
                            pieces: vec![pieces],
                        },
                    )),
                }
            }
            History {
                session: session.clone(),
                through,
                adopted: false,
                gap,
                timing: AdmissionTiming::default(),
                summary,
                anchors,
                rounds: rounds.into_iter().map(|(_, round)| round).collect(),
                unapplied_hit_turns: Vec::new(),
                activity,
            }
        };
        Ok(history)
    }

    fn unapplied_hits(
        tx: &Connection,
        request: &TurnRequest,
    ) -> Result<Vec<(String, Option<String>, Vec<i64>)>, String> {
        let mut conv_confirmed_stmt = tx
            .prepare(
                PENDING_HITS_SQL,
            )
            .map_err(|_| STORAGE_ERROR)?;
        let mut unapplied_hit_turns: Vec<(String, Option<String>, Vec<i64>)> =
            Vec::new();
        for row in conv_confirmed_stmt
            .query_map(params![&request.conversation, &request.id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(|_| STORAGE_ERROR)?
        {
            let (t_id, p_str) = row.map_err(|_| STORAGE_ERROR)?;
            let p_val: Value = serde_json::from_str(&p_str).map_err(|_| STORAGE_ERROR)?;
            let ids: Vec<i64> = p_val["recalled"]
                .as_array()
                .map(|arr| arr.iter().filter_map(Value::as_i64).collect())
                .unwrap_or_default();
            if ids.is_empty() {
                continue;
            }
            let inc = p_val["memoryIncarnation"].as_str().map(str::to_string);
            unapplied_hit_turns.push((t_id, inc, ids));
        }
        drop(conv_confirmed_stmt);
        unapplied_hit_turns.sort_by(|a, b| a.0.cmp(&b.0));

        Ok(unapplied_hit_turns)
    }

    /// Atomic admission before preparing a request. Returns what the turn
    /// replays: the session's newest checkpoint summary and a bounded tail of completed turns.
    pub(crate) fn admit_with_briefing(
        &self,
        request: &TurnRequest,
        user: &mut ChatMessage,
        mut briefing: Option<Value>,
        delivery: Option<&super::TurnDelivery>,
    ) -> Result<History, String> {
        let now = crate::parity_clock::now_ms();
        let known = record_credentials(&self.context)?;
        let admitted_mode = request.tools.admitted_mode();
        let reply_revision = admitted_mode
            .filter(|mode| *mode != crate::config::Mode::Mimic)
            .and_then(|mode| reply_learning_revision(&self.context, &request.conversation, mode))
            .filter(|revision| delivery.is_none_or(|d| {
                d.recorder.is_none() || d.inbound_learning_revision == Some(*revision)
            }));
        let checking = std::time::Instant::now();
        let candidate = self.candidate(request).unwrap_or_else(|_| {
            crate::safe_eprintln!("[extraction] checkpoint inspection failed");
            extraction::Admission::Skip("unavailable")
        });
        #[cfg(test)]
        extraction::before_commit();
        let verify = checking.elapsed();
        let initial = crate::turn_engine::handover_summary(
            &self.context,
            &request.conversation,
            &request.generation,
        )?
        .map(|summary| safe_text(&known, &summary));
        let waiting = std::time::Instant::now();
        let mut conn = self.conn.lock().map_err(|_| STORAGE_ERROR)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| STORAGE_ERROR)?;
        let writer_wait = waiting.elapsed();
        let active: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM turns WHERE conversation=?1 AND state IN ('running','paused'))",
                [&request.conversation],
                |r| r.get(0),
            )
            .map_err(|_| STORAGE_ERROR)?;
        if active {
            return Err("harness conversation has an unfinished turn".into());
        }
        tx.execute("INSERT INTO sessions(id,conversation,generation) VALUES(?1,?2,?3) ON CONFLICT(conversation,generation) DO NOTHING",
            params![crate::turn_ledger::mint_id("harness-"), request.conversation, request.generation]).map_err(|_| STORAGE_ERROR)?;
        let session: String = tx
            .query_row(
                "SELECT id FROM sessions WHERE conversation=?1 AND generation=?2",
                params![request.conversation, request.generation],
                |r| r.get(0),
            )
            .map_err(|_| STORAGE_ERROR)?;
        tx.execute("INSERT INTO turns(id,session_id,conversation,profile,state,begun_ms) VALUES(?1,?2,?3,?4,'running',?5)",
            params![request.id, session, request.conversation, request.profile, now]).map_err(|_| STORAGE_ERROR)?;
        let reply_revision = reply_revision.filter(|_| match reply_sources_permitted(&tx, request) {
            Ok(allowed) => allowed,
            Err(_) => {
                crate::safe_eprintln!("[digest] reply source permission unavailable");
                false
            }
        });
        let deadline = now.saturating_add(i64::try_from(request.deadline.as_millis()).unwrap_or(i64::MAX));
        append(
            &known,
            &tx,
            &session,
            &request.id,
            None,
            "turn_admitted",
            json!({"generation":request.generation,"profile":request.profile,"tools":request.tools.definitions(),
                "admittedMimic":admitted_mode.map(|mode| mode == crate::config::Mode::Mimic),
                "replyLearningRevision":reply_revision,
                "limits":{"imageInput":request.limits.image_input,"toolResultChars":request.limits.tool_result_chars,
                    "deadlineMs":deadline}}),
        )?;
        let (outcome, _approval) = extraction::adopt(
            &self.context,
            &tx,
            &known,
            &request.conversation,
            &session,
            &request.id,
            candidate,
        )?;
        let adopted = outcome == "adopted";
        let reading = std::time::Instant::now();
        let mut history =
            Self::load_history(
                &tx,
                session.clone(),
                initial,
                replay::Window::Admission,
                briefing.as_ref(),
            )?;
        history.unapplied_hit_turns = Self::unapplied_hits(&tx, request)?;
        history.adopted = adopted;
        history.timing = AdmissionTiming {
            history: reading.elapsed(),
            verify,
            writer_wait,
        };
        if history.through > 0 || history.gap || !history.rounds.is_empty() {
            let facts: usize = history.rounds.iter().map(|r| r.positions.len()).sum();
            append(
                &known,
                &tx,
                &session,
                &request.id,
                None,
                "history_window",
                json!({
                    "candidate": outcome, "verifyUs":verify.as_micros(), "writerWaitUs":writer_wait.as_micros(),
                    "through": history.through, "gap": history.gap, "facts": facts,
                    "historyUs": history.timing.history.as_micros()
                }),
            )?;
        }
        let mut prompt = request.prompt.as_str();
        if adopted || history.gap {
            if let Some((full, message)) = delivery.and_then(|d| d.admission_user(request)) {
                prompt = full;
                *user = message;
                if let Some(record) = briefing.as_mut() {
                    record["pending"]["full"] = json!(true);
                }
            }
        }
        append(
            &known,
            &tx,
            &session,
            &request.id,
            None,
            "user",
            json!({"text":prompt,"message":user}),
        )?;
        if let Some(mut record) = briefing {
            // The preceding insert is the canonical user fact. Store the pending briefing receipt
            // durably without prematurely marking it delivered/installed until model confirmation.
            let seq = tx.last_insert_rowid();
            if record["pending"]["full"] == true {
                record["pendingFullSeq"] = json!(seq);
            }
            note_replayable_projection(&mut record, user);
            record["pendingUserSeq"] = json!(seq);
            append(&known, &tx, &session, &request.id, None, "wake_briefing", record)?;
        }
        tx.commit().map_err(|_| STORAGE_ERROR)?;
        Ok(history)
    }

    /// Complete exactly this model attempt, durably retaining its complete canonical call list.
    pub fn complete_step(&self, turn: &str, assistant: &Event) -> Result<String, String> {
        let known = record_credentials(&self.context)?;
        let mut conn = self.conn.lock().map_err(|_| STORAGE_ERROR)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| STORAGE_ERROR)?;
        let session = running_session(&tx, turn)?;
        let attempt =
            end_attempt(&known, &tx, &session, turn, "completed", Some(assistant))?.ok_or(STORAGE_ERROR)?;
        tx.commit().map_err(|_| STORAGE_ERROR)?;
        Ok(attempt)
    }

    /// Close an incomplete stream before a retry can create another attempt.
    pub fn fail_attempt(&self, turn: &str) -> Result<(), String> {
        let mut conn = self.conn.lock().map_err(|_| STORAGE_ERROR)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| STORAGE_ERROR)?;
        let session = running_session(&tx, turn)?;
        end_attempt(&[], &tx, &session, turn, "failed", None)?.ok_or(STORAGE_ERROR)?;
        tx.commit().map_err(|_| STORAGE_ERROR)?;
        Ok(())
    }

    /// A new attempt of the running turn on route `route` of its chain (a step, a retry or a failover).
    pub fn next_attempt(
        &self,
        request: &TurnRequest,
        route: usize,
        size: super::budget::Size,
        prefix: &str,
        search: super::routes::Search,
    ) -> Result<String, String> {
        let route = request.route.routes.get(route).ok_or(STORAGE_ERROR)?;
        let known = record_credentials(&self.context)?;
        let mut conn = self.conn.lock().map_err(|_| STORAGE_ERROR)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| STORAGE_ERROR)?;
        let session = running_session(&tx, &request.id)?;
        let attempt = crate::turn_ledger::mint_id("model-attempt-");
        tx.execute("INSERT INTO model_attempts(id,turn_id,model,endpoint,state,begun_ms) VALUES(?1,?2,?3,?4,'running',?5)",
            params![attempt, request.id, safe_text(&known, &route.model), safe_text(&known, &request.route.endpoint), crate::parity_clock::now_ms()]).map_err(|_| STORAGE_ERROR)?;
        append(
            &known,
            &tx,
            &session,
            &request.id,
            Some(&attempt),
            "model_attempt_started",
            json!({"model":route.model,"endpoint":request.route.endpoint,"route":route.id,
                "estimatedInputTokens":size.input, "requestBytes":size.bytes,
                "omittedRounds":size.omitted_rounds, "submission":"unconfirmed",
                "protocol":route.spec.protocol, "prefix":prefix, "search":search}),
        )?;
        // State used for recovery belongs outside maskable diagnostic keys and labels.
        if search == super::routes::Search::Native {
            append(
                &[],
                &tx,
                &session,
                &request.id,
                Some(&attempt),
                "search_granted",
                Value::Null,
            )?;
        }
        tx.commit().map_err(|_| STORAGE_ERROR)?;
        Ok(attempt)
    }

    /// Record that a model attempt actually submitted the wake briefing / Material slice.
    pub(super) fn record_wake_briefing_submitted(
        &self,
        turn: &str,
        attempt: &str,
        recalled: &[i64],
        memory_incarnation: Option<&str>,
    ) -> Result<(), String> {
        let known = record_credentials(&self.context)?;
        let mut conn = self.conn.lock().map_err(|_| STORAGE_ERROR)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| STORAGE_ERROR)?;
        let session = running_session(&tx, turn)?;
        let mut payload = json!({"recalled": recalled});
        if let Some(inc) = memory_incarnation {
            payload["memoryIncarnation"] = json!(inc);
        }
        append(
            &known,
            &tx,
            &session,
            turn,
            Some(attempt),
            "wake_briefing_submitted",
            payload,
        )?;
        tx.commit().map_err(|_| STORAGE_ERROR)?;
        Ok(())
    }

    /// Record whether confirmed recall hit accounting completed or was skipped on incarnation mismatch.
    pub(super) fn record_wake_briefing_hits_applied(
        &self,
        turn: &str,
        recalled: &[i64],
        applied: bool,
    ) -> Result<(), String> {
        let known = record_credentials(&self.context)?;
        let mut conn = self.conn.lock().map_err(|_| STORAGE_ERROR)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| STORAGE_ERROR)?;
        let session: String = tx
            .query_row(
                "SELECT session_id FROM turns WHERE id=?1",
                [turn],
                |r| r.get(0),
            )
            .map_err(|_| STORAGE_ERROR)?;
        append(
            &known,
            &tx,
            &session,
            turn,
            None,
            "wake_briefing_hits_applied",
            json!({"recalled": recalled, "applied": applied}),
        )?;
        tx.commit().map_err(|_| STORAGE_ERROR)?;
        Ok(())
    }

    /// A content-free receipt at the model boundary. An interrupted submission
    /// with no receipt remains unconfirmed after reopening the store.
    pub(super) fn model_receipt(
        &self,
        turn: &str,
        attempt: &str,
        outcome: &str,
        usage: Option<&genai::chat::Usage>,
        late: bool,
    ) -> Result<(), String> {
        self.attempt_fact(
            turn,
            attempt,
            "model_receipt",
            json!({"outcome":outcome, "usage":super::usage::evidence(usage), "late":late}),
        )
    }

    /// An intent with no handoff must remain distinct from a process exit
    /// between recording the intent and observing the provider response.
    pub(super) fn not_submitted(&self, turn: &str, attempt: &str) -> Result<(), String> {
        let mut conn = self.conn.lock().map_err(|_| STORAGE_ERROR)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| STORAGE_ERROR)?;
        let session = running_session(&tx, turn)?;
        if end_attempt(&[], &tx, &session, turn, "not-submitted", None)?.as_deref() != Some(attempt)
        {
            return Err(STORAGE_ERROR.into());
        }
        append(
            &[],
            &tx,
            &session,
            turn,
            Some(attempt),
            "model_not_submitted",
            Value::Null,
        )?;
        tx.commit().map_err(|_| STORAGE_ERROR.into())
    }

    fn attempt_fact(
        &self,
        turn: &str,
        attempt: &str,
        kind: &str,
        payload: Value,
    ) -> Result<(), String> {
        let mut conn = self.conn.lock().map_err(|_| STORAGE_ERROR)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| STORAGE_ERROR)?;
        let session = running_session(&tx, turn)?;
        append(&[], &tx, &session, turn, Some(attempt), kind, payload)?;
        tx.commit().map_err(|_| STORAGE_ERROR.into())
    }

    /// Store only structured provider observations. No search query enters these records.
    pub(super) fn record_search(&self, turn: &str, attempt: &str, kind: &str, report: Value, credentials: &[String]) -> Result<(), String> {
        let mut known = record_credentials(&self.context)?;
        known.extend_from_slice(credentials);
        let mut conn = self.conn.lock().map_err(|_| STORAGE_ERROR)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(|_| STORAGE_ERROR)?;
        let session = running_session(&tx, turn)?;
        if kind == "search" && report["status"] == "unknown" {
            append(&[], &tx, &session, turn, Some(attempt), "search_uncertain", Value::Null)?;
        } else if report["possibleCharge"] == true {
            // A failed progress write must not turn a confirmed effect into an unexecuted wake.
            append(&[], &tx, &session, turn, Some(attempt), "search_possible_charge", Value::Null)?;
        }
        append(&known, &tx, &session, turn, Some(attempt), kind, report)?;
        tx.commit().map_err(|_| STORAGE_ERROR.into())
    }

    /// Intent commits before the blocking handler may be scheduled, including refused calls.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn tool_start(&self, turn: &str, attempt: &str, call: &ToolCall) -> Result<String, String> {
        self.tool_start_confirming_briefing(turn, attempt, call, None, None)
    }

    /// Record a tool start and optionally commit durable wake-briefing confirmation in one transaction.
    pub(super) fn tool_start_confirming_briefing(
        &self,
        turn: &str,
        attempt: &str,
        call: &ToolCall,
        confirm_recalled: Option<&[i64]>,
        memory_incarnation: Option<&str>,
    ) -> Result<String, String> {
        let mut diagnostic;
        let call = if call.fn_name == "web_search" {
            diagnostic = call.clone();
            diagnostic.fn_arguments = json!({});
            &diagnostic
        } else {
            call
        };
        let known = record_credentials(&self.context)?;
        let mut conn = self.conn.lock().map_err(|_| STORAGE_ERROR)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| STORAGE_ERROR)?;
        let session = running_session(&tx, turn)?;
        if let Some(recalled) = confirm_recalled {
            confirm_wake_briefing_in_tx(
                &known,
                &tx,
                &session,
                turn,
                Some(attempt),
                Some(recalled),
                memory_incarnation,
            )?;
        }
        let id = crate::turn_ledger::mint_id("tool-run-");
        tx.execute("INSERT INTO tool_runs(id,turn_id,attempt_id,call_id,name,arguments,state,begun_ms) VALUES(?1,?2,?3,?4,?5,?6,'running',?7)",
            params![id,turn,attempt,protocol_label(&known, &call.call_id, "her_call_"),safe_text(&known, &call.fn_name),safe_record(&known, &call.fn_arguments).to_string(),crate::parity_clock::now_ms()]).map_err(|_| STORAGE_ERROR)?;
        append(
            &known,
            &tx,
            &session,
            turn,
            Some(attempt),
            "tool_started",
            json!({"id":id,"call":call}),
        )?;
        tx.commit().map_err(|_| STORAGE_ERROR)?;
        Ok(id)
    }

    #[cfg(test)]
    pub fn tool_result(
        &self,
        turn: &str,
        run: &str,
        message: &ChatMessage,
        outcome: &Value,
    ) -> Result<(), String> {
        self.settle_tool(turn, run, message, outcome, outcome["_meta"]["herDelivery"] == "unknown")
    }

    pub(super) fn settle_tool(
        &self,
        turn: &str,
        run: &str,
        message: &ChatMessage,
        outcome: &Value,
        uncertain: bool,
    ) -> Result<(), String> {
        let known = record_credentials(&self.context)?;
        let mut conn = self.conn.lock().map_err(|_| STORAGE_ERROR)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| STORAGE_ERROR)?;
        let session = running_session(&tx, turn)?;
        let attempt: String = tx
            .query_row(
                "SELECT attempt_id FROM tool_runs WHERE id=?1 AND turn_id=?2 AND state='running'",
                params![run, turn],
                |r| r.get(0),
            )
            .map_err(|_| STORAGE_ERROR)?;
        let state = if uncertain {
            "uncertain"
        } else if outcome["isError"] == true {
            "refused"
        } else {
            "completed"
        };
        // The canonical message owns the real result. Search diagnostics omit query echoes.
        let diagnostic;
        let outcome = if outcome["_meta"]["herSearch"].is_object() {
            diagnostic = json!({"isError":outcome["isError"] == true, "_meta":{"herSearch":outcome["_meta"]["herSearch"]}});
            &diagnostic
        } else {
            outcome
        };
        tx.execute(
            "UPDATE tool_runs SET state=?2,ended_ms=?3,result=?4 WHERE id=?1",
            params![
                run,
                state,
                crate::parity_clock::now_ms(),
                safe_record(&known, outcome).to_string()
            ],
        )
        .map_err(|_| STORAGE_ERROR)?;
        append(
            &known,
            &tx,
            &session,
            turn,
            Some(&attempt),
            "tool_result",
            json!({"id":run,"state":state,"result":outcome,"message":message}),
        )?;
        tx.commit().map_err(|_| STORAGE_ERROR)?;
        Ok(())
    }

    /// Fixture-only history injection for inspector and masking checks. A failed summary
    /// (`checkpoint_failed`: purpose and failure class), then the session's new checkpoint (`checkpoint`: purpose, the
    /// sequence of the last fact it covers and the summary it carries); either may be absent. Later admissions replay
    /// from the newest checkpoint (`admit`); no fact is rewritten.
    #[cfg(test)]
    pub fn checkpoint(&self, turn: &str, failed: Option<Value>, checkpoint: Option<Value>) -> Result<(), String> {
        let known = record_credentials(&self.context)?;
        let mut conn = self.conn.lock().map_err(|_| STORAGE_ERROR)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| STORAGE_ERROR)?;
        let session = running_session(&tx, turn)?;
        if let Some(failed) = failed {
            append(&known, &tx, &session, turn, None, "checkpoint_failed", failed)?;
        }
        if let Some(checkpoint) = checkpoint {
            append(&known, &tx, &session, turn, None, "checkpoint", checkpoint)?;
        }
        tx.commit().map_err(|_| STORAGE_ERROR)?;
        Ok(())
    }

    /// Commit the complete assistant fact and terminal states together, before notifying delivery.
    pub fn finish(
        &self,
        turn: &str,
        status: &Status,
        assistant: Option<&Event>,
    ) -> Result<(), String> {
        let reason = matches!(status, Status::ObservationSleep).then_some("observationSleep");
        self.finish_with_reason(turn, status, assistant, reason)
    }

    pub(crate) fn finish_with_reason(
        &self,
        turn: &str,
        status: &Status,
        assistant: Option<&Event>,
        reason: Option<&str>,
    ) -> Result<(), String> {
        self.finish_confirming_briefing(turn, status, assistant, reason, None, None)
    }

    /// Finish a harness turn and confirm any pending wake briefing delivered by an assistant reply.
    pub(crate) fn finish_confirming_briefing(
        &self,
        turn: &str,
        status: &Status,
        assistant: Option<&Event>,
        reason: Option<&str>,
        confirm_recalled: Option<&[i64]>,
        memory_incarnation: Option<&str>,
    ) -> Result<(), String> {
        self.finish_checked(
            turn,
            status,
            assistant,
            reason,
            (confirm_recalled, memory_incarnation),
            None,
        )
    }

    /// The caller holds the exact turn owner. An attempt that never entered
    /// this store only needs a fresh read after acquisition.
    pub(super) fn settle_global_reset(
        context: &RuntimeContext,
        turn: &crate::turn_ledger::GlobalResetTurn<'_>,
    ) -> Result<(), String> {
        if !turn.has_store_row() {
            let conn = try_open_existing_ledger_reader(context)?;
            let tx = conn.unchecked_transaction().map_err(|_| STORAGE_ERROR)?;
            if turn.needs_settlement(&tx)? {
                return Err(STORAGE_ERROR.into());
            }
            return Ok(());
        }
        let store = Self {
            context: context.clone(),
            conn: Mutex::new(try_open_existing_ledger_writer(context)?),
        };
        store.finish_checked(&turn.id, &Status::Cancelled, None, None, (None, None), Some(turn))
    }

    fn finish_checked(
        &self,
        turn: &str,
        status: &Status,
        assistant: Option<&Event>,
        reason: Option<&str>,
        (confirm_recalled, memory_incarnation): (Option<&[i64]>, Option<&str>),
        reset: Option<&crate::turn_ledger::GlobalResetTurn<'_>>,
    ) -> Result<(), String> {
        let pause;
        let (state, result) = match status {
            Status::Running => return Err("cannot finish a running harness turn".into()),
            Status::Completed(text) => ("completed", text.as_str()),
            Status::ObservationSleep => ("completed", ""),
            Status::Failed(reason) => ("failed", reason.as_str()),
            Status::Cancelled => ("cancelled", "cancelled"),
            Status::Paused { reason, detail } => {
                pause = json!({"reason":reason,"detail":detail}).to_string();
                ("paused", pause.as_str())
            }
        };
        // Global cancellation writes fixed labels, counters and existing local
        // attempt IDs. Never open settings or social storage under its owner.
        let known = if reset.is_some() {
            Vec::new()
        } else {
            record_credentials(&self.context)?
        };
        let result = safe_text(&known, result);
        let mut conn = self.conn.lock().map_err(|_| STORAGE_ERROR)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| STORAGE_ERROR)?;
        if let Some(claim) = reset {
            if !claim.needs_settlement(&tx)? {
                return Ok(());
            }
        }
        let (session, began): (String, i64) = tx
            .query_row(
                "SELECT session_id,begun_ms FROM turns WHERE id=?1 AND state IN ('running','paused')",
                [turn],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|_| STORAGE_ERROR)?;
        if self.context.shadow.is_some() {
            // Offline shadow turns keep replay history without a provider submission.
            if let Some(Event::Assistant { text, message, .. }) = assistant {
                append(&known, &tx, &session, turn, None, "assistant", json!({"text":text,"message":message}))?;
            }
        } else {
            end_attempt(&known, &tx, &session, turn, state, assistant)?;
        }
        if assistant.is_some() && !matches!(status, Status::ObservationSleep) {
            confirm_wake_briefing_in_tx(
                &known,
                &tx,
                &session,
                turn,
                None,
                confirm_recalled,
                memory_incarnation,
            )?;
        }
        let now = crate::parity_clock::now_ms();
        tx.execute(
            "UPDATE turns SET state=?2,ended_ms=?3,result=?4 WHERE id=?1",
            params![turn, state, now, &result],
        )
        .map_err(|_| STORAGE_ERROR)?;
        let mut terminal = terminal_facts(&tx, &session, turn)?;
        terminal["state"] = json!(state);
        terminal["result"] = json!(result);
        terminal["elapsedMs"] = json!(now.saturating_sub(began).max(0));
        terminal["cause"] = json!(match status {
            Status::ObservationSleep => "observationSleep",
            Status::Paused { .. } => "delivery-pause",
            Status::Failed(reason) if reason == super::DEADLINE_EXCEEDED => "deadline",
            Status::Failed(reason) if reason.starts_with("model/backend ") =>
                crate::model_failure::Failure::classify("", reason).class,
            Status::Failed(_) => "execution",
            _ => state,
        });
        if matches!(status, Status::Paused { .. }) {
            terminal["lastFact"] = Value::Null;
        }
        if let Some(reason) = reason {
            if reason == "route-exhausted" {
                terminal["providerCause"] = terminal["cause"].take();
                terminal["cause"] = json!(reason);
            } else {
                terminal["reason"] = json!(reason);
            }
        }
        append(
            &known,
            &tx,
            &session,
            turn,
            None,
            if state == "paused" {
                "turn_paused"
            } else {
                "turn_ended"
            },
            terminal,
        )?;
        tx.commit().map_err(|_| STORAGE_ERROR)?;
        Ok(())
    }
}

/// Persist durable `wake_briefing_confirmed` (and update `installed` on Mimic) inside `tx`.
fn confirm_wake_briefing_in_tx(
    known: &[String],
    tx: &Transaction<'_>,
    session: &str,
    turn: &str,
    attempt: Option<&str>,
    effective_recalled: Option<&[i64]>,
    memory_incarnation: Option<&str>,
) -> Result<(), String> {
    let already_confirmed: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM events WHERE session_id=?1 AND turn_id=?2 AND kind='wake_briefing_confirmed')",
            params![session, turn],
            |r| r.get(0),
        )
        .map_err(|_| STORAGE_ERROR)?;
    if already_confirmed {
        return Ok(());
    }
    let payload: Option<String> = tx
        .query_row(
            "SELECT payload FROM events WHERE session_id=?1 AND turn_id=?2 AND kind='wake_briefing' ORDER BY seq DESC LIMIT 1",
            params![session, turn],
            |r| r.get(0),
        )
        .optional()
        .map_err(|_| STORAGE_ERROR)?;
    let Some(payload) = payload else {
        return Ok(());
    };
    let mut record: Value = serde_json::from_str(&payload).map_err(|_| STORAGE_ERROR)?;
    let resolved_incarnation = memory_incarnation
        .map(str::to_string)
        .or_else(|| {
            record
                .pointer("/pending/memoryIncarnation")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .or_else(|| record["memoryIncarnation"].as_str().map(str::to_string));
    let is_chatonly = record["chatOnly"] == true;
    let resolved_recalled: Vec<i64> = match effective_recalled {
        Some(ids) => ids.to_vec(),
        None => record["pending"]["recalled"]
            .as_array()
            .map(|arr| arr.iter().filter_map(Value::as_i64).collect())
            .unwrap_or_default(),
    };
    if is_chatonly {
        let gen_num = record["generation"].as_u64().unwrap_or(0);
        let mut confirmed = json!({"chatOnly": true, "generation": gen_num, "recalled": resolved_recalled});
        if let Some(inc) = &resolved_incarnation {
            confirmed["memoryIncarnation"] = json!(inc);
        }
        append(
            known,
            tx,
            session,
            turn,
            attempt,
            "wake_briefing_confirmed",
            confirmed,
        )?;
        return Ok(());
    }
    if !record["pending"].is_object() {
        return Ok(());
    }
    if effective_recalled.is_some() {
        // An empty submission with no reader cannot replace the identity of a
        // previously verified installation. Keep it only on the installation,
        // never on the new confirmation. The next reader still checks it.
        let prior = record["installed"]["memoryIncarnation"].as_str();
        let keep_prior =
            prior.is_some() && resolved_incarnation.is_none() && resolved_recalled.is_empty();
        let mut carried: Vec<i64> = if record["installed"].is_object()
            && record["installed"]["generation"] == record["generation"]
            && (keep_prior || prior == resolved_incarnation.as_deref())
        {
            if keep_prior {
                record["pending"]["memoryIncarnation"] =
                    record["installed"]["memoryIncarnation"].clone();
            }
            record["installed"]["recalled"]
                .as_array()
                .map(|arr| arr.iter().filter_map(Value::as_i64).collect())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        for id in &resolved_recalled {
            if !carried.contains(id) {
                carried.push(*id);
            }
        }
        record["pending"]["recalled"] = json!(carried);
    }
    let user_seq = record["pendingFullSeq"]
        .as_i64()
        .or_else(|| record["pendingUserSeq"].as_i64())
        .or_else(|| {
            tx.query_row(
                "SELECT seq FROM events WHERE session_id=?1 AND turn_id=?2 AND kind='user' ORDER BY seq DESC LIMIT 1",
                params![session, turn],
                |r| r.get(0),
            )
            .ok()
        })
        .unwrap_or(0);
    if record["pending"]["full"] == true && user_seq > 0 {
        record["fullSeq"] = json!(user_seq);
    }
    if crate::briefing_delivery::delivered(&mut record, turn, user_seq) {
        let gen_num = record["generation"].as_u64().unwrap_or(0);
        if let Some(obj) = record.as_object_mut() {
            obj.remove("pendingUserSeq");
            obj.remove("pendingFullSeq");
        }
        append(known, tx, session, turn, attempt, "wake_briefing", record)?;
        let mut confirmed = json!({"chatOnly": false, "generation": gen_num, "recalled": resolved_recalled});
        if let Some(inc) = &resolved_incarnation {
            confirmed["memoryIncarnation"] = json!(inc);
        }
        append(
            known,
            tx,
            session,
            turn,
            attempt,
            "wake_briefing_confirmed",
            confirmed,
        )?;
    }
    Ok(())
}

/// Derive the terminal counters from evidence in this transaction, including
/// when startup reconciliation closes a turn that outlived the process.
fn terminal_facts(tx: &Transaction<'_>, session: &str, turn: &str) -> Result<Value, String> {
    tx.query_row(
        "WITH sent AS (
            SELECT e.seq, e.attempt_id FROM events e
            WHERE e.session_id=?1 AND e.turn_id=?2 AND e.kind='model_attempt_started'
                AND NOT EXISTS (SELECT 1 FROM events x WHERE x.turn_id=?2
                    AND x.attempt_id=e.attempt_id AND x.kind='model_not_submitted')
         )
         SELECT (SELECT count(*) FROM sent),
                count(*) FILTER (WHERE kind='tool_started'),
                max(seq) FILTER (WHERE kind IN ('user','user_reassembled','assistant','tool_result')),
                max(CASE WHEN kind='turn_admitted' THEN json_extract(payload,'$.limits.deadlineMs') END),
                count(*) FILTER (WHERE kind='model_receipt' AND json_extract(payload,'$.usage.state')='reported'),
                (SELECT attempt_id FROM sent ORDER BY seq DESC LIMIT 1),
                (SELECT coalesce(sum(max(ended_ms-begun_ms,0)),0) FROM tool_runs
                    WHERE turn_id=?2 AND name IN ('qq_wait_for_messages','ask_owner'))
         FROM events WHERE session_id=?1 AND turn_id=?2",
        params![session, turn],
        |row| {
            let requests: i64 = row.get(0)?;
            let measured: i64 = row.get(4)?;
            Ok(json!({
                "requests":requests, "toolCalls":row.get::<_,i64>(1)?,
                "lastFact":row.get::<_,Option<i64>>(2)?, "deadlineMs":row.get::<_,Option<i64>>(3)?,
                "unknownUsage":requests.saturating_sub(measured),
                "lastAttemptId":row.get::<_,Option<String>>(5)?, "waitMs":row.get::<_,i64>(6)?
            }))
        },
    ).map_err(|_| STORAGE_ERROR.into())
}

/// The newest checkpoint of `session` (`Store::checkpoint`): the sequence of the last fact it covers and the summary it
/// carries; `(0, None)` without one.
fn latest_checkpoint(tx: &Connection, session: &str) -> Result<(i64, Option<String>,Vec<verbatim::read::Anchor>), String> {
    let payload: Option<String> = tx
        .query_row(
            "SELECT payload FROM events WHERE session_id=?1 AND kind='checkpoint' ORDER BY seq DESC LIMIT 1",
            [session],
            |r| r.get(0),
        )
        .optional()
        .map_err(|_| STORAGE_ERROR)?;
    let Some(payload) = payload else {
        return Ok((0, None, Vec::new()));
    };
    let payload: Value = serde_json::from_str(&payload).map_err(|_| STORAGE_ERROR)?;
    let through = payload["through"].as_i64().ok_or(STORAGE_ERROR)?;
    let anchors=payload.get("anchors").map(|v|serde_json::from_value(v.clone()))
        .transpose().map_err(|_|STORAGE_ERROR)?.unwrap_or_default();
    Ok((through, payload["summary"].as_str().map(str::to_string),anchors))
}

fn running_session(tx: &Transaction<'_>, turn: &str) -> Result<String, String> {
    tx.query_row(
        "SELECT session_id FROM turns WHERE id=?1 AND state='running'",
        [turn],
        |r| r.get(0),
    )
    .map_err(|_| STORAGE_ERROR.into())
}

fn end_attempt(
    known: &[String],
    tx: &Transaction<'_>,
    session: &str,
    turn: &str,
    state: &str,
    assistant: Option<&Event>,
) -> Result<Option<String>, String> {
    let attempt: Option<String> = tx
        .query_row(
            "SELECT id FROM model_attempts WHERE turn_id=?1 AND state='running'",
            [turn],
            |r| r.get(0),
        )
        .optional()
        .map_err(|_| STORAGE_ERROR)?;
    let Some(attempt) = attempt else {
        if assistant.is_some() {
            return Err(STORAGE_ERROR.into());
        }
        return Ok(None);
    };
    let raw = match assistant {
        Some(Event::Assistant { text, raw, message }) => {
            let mut diagnostic;
            let raw = if message.content.tool_calls().iter().any(|c| c.fn_name == "web_search") {
                diagnostic = raw.clone();
                if let Some(fields) = diagnostic.as_object_mut() {
                    fields.remove("captured_content");
                }
                &diagnostic
            } else {
                raw
            };
            append(
                known,
                tx,
                session,
                turn,
                Some(&attempt),
                "assistant",
                json!({"text":text,"raw":raw,"message":message}),
            )?;
            Some(safe_record(known, raw).to_string())
        }
        _ => None,
    };
    tx.execute(
        "UPDATE model_attempts SET state=?2,ended_ms=?3,response=?4 WHERE id=?1 AND turn_id=?5",
        params![attempt, state, crate::parity_clock::now_ms(), raw, turn],
    )
    .map_err(|_| STORAGE_ERROR)?;
    append(
        known,
        tx,
        session,
        turn,
        Some(&attempt),
        "model_attempt_ended",
        json!({"state":state}),
    )?;
    Ok(Some(attempt))
}

// A shared mask cannot be used as a protocol/uniqueness key. Reserved-prefix
// inputs are aliased too, so ordinary IDs cannot collide with generated aliases.
fn protocol_label(known: &[String], label: &str, prefix: &str) -> String {
    if !label.starts_with(prefix) && safe_text(known, label) == label {
        return label.to_string();
    }
    opaque_label(label, prefix)
}

pub(super) fn opaque_label(label: &str, prefix: &str) -> String {
    use base64::Engine as _;
    use sha2::{Digest, Sha256};
    format!("{prefix}{}", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(label.as_bytes())))
}

// Snapshot before taking the conversations connection lock. Both stores can wait on SQLite readers.
pub(super) fn record_credentials(context: &RuntimeContext) -> Result<Vec<String>, String> {
    let mut known = crate::activity::known_session_tokens(context);
    known.extend(crate::settings::harness_credential(context));
    known.extend(crate::settings::stored_secrets(context)?);
    Ok(known)
}

fn safe_text(known: &[String], text: &str) -> String {
    crate::activity::mask_log_text(text, known)
}

fn safe_record(known: &[String], value: &Value) -> Value {
    crate::activity::mask_json_session_tokens(value, known)
}

fn safe_message(known: &[String], mut message: ChatMessage) -> Result<Value, String> {
    // Record masking also decodes quoted strings. It can shorten the first
    // text part even after the route and session masks have already run.
    let (mut source, mut relationships) = match message.content.iter().last() {
        Some(ContentPart::Custom(meta)) if meta.typ() == Some(super::PROMPT_SOURCE_TYPE) => (
            Some(
                serde_json::from_value::<super::PromptSource>(meta.data["source"].clone())
                    .map_err(|_| STORAGE_ERROR)?,
            ),
            meta.data
                .get("relationships")
                .map(|v| serde_json::from_value::<Vec<super::RelationshipSpan>>(v.clone()))
                .transpose()
                .map_err(|_| STORAGE_ERROR)?,
        ),
        _ => (None, None),
    };
    for (index, part) in message.content.iter_mut().enumerate() {
        match part {
            ContentPart::Text(text) | ContentPart::ReasoningContent(text) => {
                let safe = safe_text(known, text);
                if index == 0 && *text != safe {
                    if let Some(source @ super::PromptSource::Rendered { .. }) = &mut source {
                        // The canonical copy and pending receipt commit together.
                        // Do not store a different base from the live prompt.
                        *text = source
                            .transform_text(
                                text,
                                relationships.as_deref_mut().unwrap_or_default(),
                                |s| safe_text(known, s),
                            )
                            .ok_or(STORAGE_ERROR)?;
                        continue;
                    }
                }
                *text = safe;
            }
            ContentPart::ToolCall(call) => {
                call.call_id = protocol_label(known, &call.call_id, "her_call_");
                call.fn_name = protocol_label(known, &call.fn_name, "her_tool_");
                call.fn_arguments = crate::activity::mask_json_session_tokens(&call.fn_arguments, known);
                // Provider signatures must remain valid for canonical replay.
            }
            ContentPart::ToolResponse(response) => {
                response.call_id = protocol_label(known, &response.call_id, "her_call_");
                if let Some(name) = &mut response.fn_name {
                    *name = protocol_label(known, name, "her_tool_");
                }
                response.content = crate::activity::mask_log_text(&response.content, known);
            }
            ContentPart::Binary(binary) => {
                if let Some(name) = &mut binary.name {
                    *name = crate::activity::mask_log_text(name, known);
                }
                // Encoded bytes/URLs and MIME types are operational image data.
            }
            ContentPart::ThoughtSignature(_) => {}
            ContentPart::Custom(custom) => {
                if custom.typ() == Some(super::PROMPT_SOURCE_TYPE) {
                    if let Some(mut source) = source.take() {
                        if let super::PromptSource::Chat(chat) = &mut source {
                            chat.map_text(|text| safe_text(known, text));
                        }
                        custom.data["source"] =
                            serde_json::to_value(source).map_err(|_| STORAGE_ERROR)?;
                        if let Some(spans) = relationships.take() {
                            custom.data["relationships"] = json!(spans);
                        }
                    }
                }
                custom.data = crate::activity::mask_json_session_tokens(&custom.data, known);
            }
        }
    }
    serde_json::to_value(message).map_err(|_| STORAGE_ERROR.into())
}

fn append(
    known: &[String],
    tx: &Transaction<'_>,
    session: &str,
    turn: &str,
    attempt: Option<&str>,
    kind: &str,
    payload: Value,
) -> Result<(), String> {
    let mut safe = safe_record(known, &payload);
    if matches!(kind, "user" | "user_reassembled") {
        let text = payload["text"].as_str().ok_or(STORAGE_ERROR)?;
        safe["text"] = Value::String(safe_text(known, text));
    }
    if let Some(message) = payload.get("message") {
        let message = serde_json::from_value(message.clone()).map_err(|_| STORAGE_ERROR)?;
        if matches!(kind,"user"|"user_reassembled"|"tool_result") {
            let pieces=super::history::anchor::capture(tx,turn,&message)?;
            if !pieces.is_empty() {
                safe["historyPieces"]=json!(pieces);
            }
        }
        safe["message"] = safe_message(known, message)?;
    }
    tx.execute("INSERT INTO events(session_id,turn_id,attempt_id,kind,payload,created_ms) VALUES(?1,?2,?3,?4,?5,?6)",
        params![session,turn,attempt,kind,safe.to_string(),crate::parity_clock::now_ms()]).map_err(|_| STORAGE_ERROR)?;
    Ok(())
}

/// HER's completed harness replies in `conversation` after position `after` = (created ms, event
/// sequence), in that order: (created_ms, seq, text). No database means none. Never creates or migrates storage.
pub(crate) fn assistant_texts(
    context: &RuntimeContext,
    conversation: &str,
    after: (i64, i64),
) -> Result<Vec<(i64, i64, String)>, String> {
    reply_page(context, conversation, after, None, i64::MAX)
}

/// A temporary turn may still deliver and replay its answer. Lasting
/// extraction also needs an uninterrupted learning grant for the reply.
fn reply_learning_revision(
    context: &RuntimeContext,
    key: &str,
    mode: crate::config::Mode,
) -> Option<i64> {
    // This optional evidence must never queue behind a settings writer or
    // consume the social marker used by the enclosing Digest. A policy edit
    // changes the revision and invalidates the stored reply on the next read.
    let context = context.without_read_retries();
    let deadline = std::time::Instant::now() + crate::conversation_state::SOCIAL_STATE_GATE_WAIT;
    let checked = || {
        let raw = context.load_config_document_now(deadline, None).map_err(|_| STORAGE_ERROR)?;
        let cfg = context.normalized_in_mode(&raw, Some(mode))?;
        crate::social_state::learning_revision_within(&context, &cfg, key, deadline)
    };
    match checked() {
        Ok(grant) => grant,
        Err(_) => {
            crate::safe_eprintln!("[digest] reply learning permission unavailable");
            None
        }
    }
}

/// A delayed turn can start after temporary mode has ended. Bind the reply
/// to the eligibility of its original incoming messages in this transaction.
fn reply_sources_permitted(tx: &Transaction<'_>, request: &TurnRequest) -> rusqlite::Result<bool> {
    let condition = verbatim::excluded_original_sql(tx, "r.seq")?;
    let mut inbound = tx.prepare_cached(
        "SELECT i.value FROM turn_ledger_turns t, json_each(t.inbound) i WHERE t.id=?1 AND t.key=?2",
    )?;
    let keys = inbound.query_map(params![request.id, request.conversation], |row| {
        row.get::<_, String>(0)
    })?;
    let mut denied = tx.prepare_cached(&format!(
        "SELECT EXISTS(SELECT 1 FROM verbatim_receipts r
         WHERE r.conversation=?1 AND r.identity=?2 AND (r.seq=0 OR {condition}))",
    ))?;
    for key in keys {
        let identity = verbatim::inbound_receipt(&key?);
        if denied.query_row(params![request.conversation, identity], |row| {
            row.get::<_, bool>(0)
        })? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The caller binds the conversation at ?1 and aliases its reply event as e.
/// In a shared Checkpoint, Mimic still uses its original anchors for consent.
pub(super) fn denied_reply_grant_sql(revision: &str, allow_mimic: bool) -> String {
    let mimic = if allow_mimic {
        // Legacy admissions prove their participation mode through the ledger.
        "AND coalesce(json_extract(a.payload,'$.admittedMimic'), EXISTS(
            SELECT 1 FROM turn_ledger_turns l WHERE l.id=e.turn_id AND l.key=?1
              AND l.reserved2=1)) IS NOT 1"
    } else {
        ""
    };
    format!(
        "EXISTS(SELECT 1 FROM events a WHERE a.turn_id=e.turn_id AND a.kind='turn_admitted'
          AND json_extract(a.payload,'$.replyLearningRevision') IS NOT {revision} {mimic})"
    )
}

/// Only this generation's completed, post-Clear replies can accompany
/// original-backed evidence. A replay event is never an inbound identity.
pub(crate) fn reply_page(
    context: &RuntimeContext,
    conversation: &str,
    after: (i64, i64),
    generation: Option<&str>,
    limit: i64,
) -> Result<Vec<(i64, i64, String)>, String> {
    let Some((conn, version)) = Store::inspect_read_only(context, BUSY_WAIT)? else {
        return Ok(Vec::new());
    };
    let mode = crate::social_state::mode_stamp_now(context).map_err(|_| STORAGE_ERROR)?.mode;
    let Some(revision) = reply_learning_revision(context, conversation, mode) else {
        return Ok(Vec::new());
    };
    let tx = conn.unchecked_transaction().map_err(|_| STORAGE_ERROR)?;
    let cleared = if version >= 4 {
        verbatim::cleared_reply_sql(&tx).map_err(|_| STORAGE_ERROR)?
    } else {
        String::from("e.seq<=0")
    };
    let denied = denied_reply_grant_sql("?6", false);
    let mut stmt = tx
        .prepare(&format!(
            "SELECT e.created_ms,e.seq,e.payload FROM events e
        JOIN turns t ON e.turn_id=t.id JOIN sessions s ON s.id=e.session_id
        WHERE t.conversation=?1 AND s.conversation=?1 AND t.state='completed' AND e.kind='assistant'
          AND (e.created_ms>?2 OR (e.created_ms=?2 AND e.seq>?3)) AND NOT ({cleared})
          AND (?4 IS NULL OR (s.generation=?4 AND NOT EXISTS(SELECT 1 FROM events w
             WHERE w.session_id=e.session_id AND w.turn_id=e.turn_id AND w.kind='wake_briefing')))
          AND NOT {denied}
        ORDER BY e.created_ms,e.seq LIMIT ?5"
        ))
        .map_err(|_| STORAGE_ERROR)?;
    let rows = stmt
        .query_map(
            params![conversation, after.0, after.1, generation, limit, revision],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?)),
        )
        .map_err(|_| STORAGE_ERROR)?;
    let mut out = Vec::new();
    for row in rows {
        let (at, seq, payload) = row.map_err(|_| STORAGE_ERROR)?;
        let payload: Value = serde_json::from_str(&payload).map_err(|_| STORAGE_ERROR)?;
        let text = payload["text"].as_str().unwrap_or("").trim();
        if !text.is_empty() {
            out.push((at, seq, text.to_string()));
        }
    }
    Ok(out)
}

fn switch_reader(context: &RuntimeContext) -> Result<Option<Connection>, String> {
    let path = database_path(context, PathIntent::ReadOptionalFile)?;
    if !path.try_exists().map_err(|_| STORAGE_ERROR)? {
        return Ok(None);
    }
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW)
        .map_err(|_| STORAGE_ERROR)?;
    conn.busy_timeout(std::time::Duration::from_secs(5)).map_err(|_| STORAGE_ERROR)?;
    Ok(Some(conn))
}

const INSPECTOR_EVENT_LIMIT: usize = 50;
const INSPECTOR_EVENT_BYTES: usize = 512 * 1024;

/// Read one page of a turn's committed events through the contained read-only connection.
/// The returned flag indicates that another event remains after this page.
pub(crate) fn inspect_events(
    context: &RuntimeContext,
    turn: &str,
    conversation: &str,
    after: i64,
    prices: &crate::pricing::PriceTable,
) -> Result<(Vec<Value>, bool), String> {
    let Some(conn) = switch_reader(context)? else {
        return Ok((Vec::new(), false));
    };
    let mut stmt = conn
        .prepare(
            "SELECT e.seq, e.created_ms, e.kind, e.attempt_id, a.model,
                    CASE WHEN length(CAST(e.payload AS BLOB)) <= 65536 THEN e.payload END
             FROM turns t JOIN events e ON e.session_id = t.session_id AND e.turn_id = t.id
             LEFT JOIN model_attempts a ON a.id = e.attempt_id
             WHERE t.id = ?1 AND t.conversation = ?2 AND e.seq > ?3
             ORDER BY e.seq LIMIT ?4",
        )
        .map_err(|_| STORAGE_ERROR)?;
    let mut rows = stmt
        .query(params![
            turn,
            conversation,
            after,
            (INSPECTOR_EVENT_LIMIT + 1) as i64
        ])
        .map_err(|_| STORAGE_ERROR)?;
    let mut events = Vec::new();
    let mut bytes = 2; // JSON array brackets.
    while let Some(row) = rows.next().map_err(|_| STORAGE_ERROR)? {
        if events.len() == INSPECTOR_EVENT_LIMIT {
            return Ok((events, true));
        }
        let seq: i64 = row.get(0).map_err(|_| STORAGE_ERROR)?;
        let at: i64 = row.get(1).map_err(|_| STORAGE_ERROR)?;
        let kind: String = row.get(2).map_err(|_| STORAGE_ERROR)?;
        let attempt: Option<String> = row.get(3).map_err(|_| STORAGE_ERROR)?;
        let model: Option<String> = row.get(4).map_err(|_| STORAGE_ERROR)?;
        let stored: Option<String> = row.get(5).map_err(|_| STORAGE_ERROR)?;
        let payload = match stored {
            Some(stored) => {
                let mut payload: Value = serde_json::from_str(&stored).map_err(|_| STORAGE_ERROR)?;
                // Canonical replay messages can contain opaque data. The view uses the recorded
                // text, results and attempt metadata rather than a duplicate replay message.
                if let Some(fields) = payload.as_object_mut() {
                    fields.remove("message");
                    if let Some(raw) = fields.remove("raw") {
                        if let Some(reasoning) = raw.get("captured_reasoning_content") {
                            fields.insert("reasoning".into(), reasoning.clone());
                        }
                        if let Some(usage) = inspector_usage(&raw, model.as_deref(), at, prices) {
                            fields.insert("usage".into(), usage);
                        }
                    }
                }
                payload
            }
            None => json!({"omitted": "event payload exceeds the inspector's size limit"}),
        };
        let mut event = json!({
            "seq": seq,
            "at": at,
            "kind": kind,
            "attemptId": attempt,
            "payload": payload,
        });
        let mut event_bytes = event.to_string().len();
        if event_bytes > INSPECTOR_EVENT_BYTES - 2 {
            event["payload"] = json!({"omitted": "event payload exceeds the inspector's size limit"});
            event_bytes = event.to_string().len();
        }
        let next_bytes = bytes + event_bytes + usize::from(!events.is_empty());
        if next_bytes > INSPECTOR_EVENT_BYTES {
            if events.is_empty() {
                return Err(STORAGE_ERROR.into());
            }
            return Ok((events, true));
        }
        events.push(event);
        bytes = next_bytes;
    }
    Ok((events, false))
}

fn inspector_usage(
    raw: &Value,
    model: Option<&str>,
    at: i64,
    prices: &crate::pricing::PriceTable,
) -> Option<Value> {
    let model = model?;
    let usage = raw.get("captured_usage").and_then(super::usage::parse);
    let mut receipt = super::usage::evidence(usage.as_ref());
    receipt["late"] = raw["usage_late"].clone();
    receipt["cost"] = Value::Null;
    if let Some(buckets) = usage.as_ref().and_then(super::usage::buckets) {
        let normalized = crate::pricing::normalize_usage(Some(&buckets));
        receipt["tokens"] = json!(normalized.total());
        receipt["buckets"] = buckets;
        if let Some((rates, cost)) = super::usage::Measurements::from_evidence(&receipt)
            .and_then(|counts| counts.price(model, at, prices))
        {
            receipt["cost"] = json!(cost.total);
            receipt["currency"] = json!(rates.currency);
            receipt["costByBucket"] = json!({
                "cacheHit":cost.cache_hit, "cacheMiss":cost.cache_miss,
                "cacheWrite":cost.cache_write, "output":cost.output
            });
        }
    }
    Some(receipt)
}

/// The newest model attempt of `conversation`'s session in `generation` that returned a response, ordered by its
/// `model_attempt_started` event (the append-only sequence, not the wall clock): the idle rotation rule's evidence
/// (`harness::rotation`). An older attempt never stands in for a newest one without reported usage. No database,
/// session or answered attempt means `None`. Never creates or migrates storage.
pub(crate) fn last_call(context: &RuntimeContext, conversation: &str, generation: &str) -> Result<Option<super::rotation::LastCall>, String> {
    let Some(conn) = Store::open_read_only(context, BUSY_WAIT)? else {
        return Ok(None);
    };
    let row: Option<(String, String, String)> = conn
        .query_row(
            "SELECT a.model, a.response, e.payload FROM events e JOIN sessions s ON e.session_id = s.id JOIN model_attempts a ON e.attempt_id = a.id
            WHERE s.conversation = ?1 AND s.generation = ?2 AND e.kind = 'model_attempt_started' AND a.response IS NOT NULL
            ORDER BY e.seq DESC LIMIT 1",
            params![conversation, generation],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(|_| STORAGE_ERROR)?;
    let Some((model, response, started)) = row else {
        return Ok(None);
    };
    let response: Value = serde_json::from_str(&response).map_err(|_| STORAGE_ERROR)?;
    let usage = response.get("captured_usage").and_then(super::usage::parse);
    let input = usage
        .as_ref()
        .filter(|usage| super::usage::buckets(usage).is_some())
        .and_then(|usage| usage.prompt_tokens)
        .and_then(|tokens| u64::try_from(tokens).ok())
        .filter(|tokens| *tokens > 0);
    Ok(Some(super::rotation::LastCall { route: attempt_route(model, &started), input }))
}

/// The route id a `model_attempt_started` payload names. An attempt from before routes names none: its model id was
/// its route id, the one route of `harness.model`.
fn attempt_route(model: String, started: &str) -> String {
    serde_json::from_str::<Value>(started)
        .ok()
        .and_then(|payload| payload["route"].as_str().map(str::to_string))
        .unwrap_or(model)
}

#[derive(Clone, Debug)]
pub(crate) struct AttemptUsageRecord {
    pub seq: i64,
    pub attempt_id: String,
    pub conversation: String,
    pub model: String,
    pub route: String,
    pub ended_ms: i64,
    pub usage: Value,
    pub request: Option<(super::routes::Protocol, String)>,
}

/// Read the model receipt, legacy saved response, or unresolved Native grant
/// for each attempt above the usage ledger's event cursor. Withdrawn attempts
/// are excluded. This reader never creates or migrates `conversations.db`.
pub(crate) fn attempt_usage_after(
    context: &RuntimeContext,
    after_seq: i64,
) -> Result<Vec<AttemptUsageRecord>, String> {
    let Some(conn) = switch_reader(context)? else {
        return Ok(Vec::new());
    };
    let mut stmt = conn
        .prepare(
            "SELECT e.seq, a.id, s.conversation, a.model, e.kind,
                CASE WHEN e.kind='model_attempt_ended' THEN coalesce(a.ended_ms, a.begun_ms)
                     ELSE e.created_ms END,
                CASE e.kind WHEN 'model_receipt' THEN e.payload
                            WHEN 'model_attempt_ended' THEN a.response END,
                (SELECT es.payload FROM events es
                 WHERE es.turn_id=e.turn_id AND es.attempt_id=a.id AND es.kind='model_attempt_started'
                 ORDER BY es.seq DESC LIMIT 1) AS started_payload
             FROM events e
             JOIN model_attempts a ON a.id = e.attempt_id
             JOIN sessions s ON s.id = e.session_id
             WHERE e.seq > ?1
               AND NOT EXISTS (SELECT 1 FROM events w WHERE w.turn_id=e.turn_id
                   AND w.attempt_id=a.id AND w.kind='model_not_submitted')
               AND (e.kind='model_receipt' OR (
                   ((e.kind='model_attempt_ended' AND a.state='completed' AND a.response IS NOT NULL)
                    OR (e.kind='search_granted' AND (a.state!='completed' OR a.response IS NULL)))
                   AND NOT EXISTS (SELECT 1 FROM events r WHERE r.turn_id=e.turn_id
                       AND r.attempt_id=a.id AND r.kind='model_receipt')
               ))
             ORDER BY e.seq ASC",
        )
        .map_err(|_| STORAGE_ERROR)?;
    let rows = stmt
        .query_map(params![after_seq], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<String>>(7)?,
            ))
        })
        .map_err(|_| STORAGE_ERROR)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| STORAGE_ERROR)?;
    let mut out = Vec::with_capacity(rows.len());
    for (seq, attempt_id, conversation, model, kind, ended_ms, payload, started) in rows {
        let usage = match (kind.as_str(), payload.as_deref()) {
            ("model_receipt", Some(receipt)) => {
                let receipt: Value = serde_json::from_str(receipt).map_err(|_| STORAGE_ERROR)?;
                receipt.get("usage").cloned().ok_or(STORAGE_ERROR)?
            }
            ("model_attempt_ended", Some(response)) => {
                let Ok(response) = serde_json::from_str::<Value>(response) else {
                    continue;
                };
                let reported = response.get("captured_usage").and_then(super::usage::parse);
                super::usage::evidence(reported.as_ref())
            }
            _ => super::usage::evidence(None),
        };
        let request = started.as_ref().and_then(|entry| {
            let metadata: Value = serde_json::from_str(entry).ok()?;
            let protocol = serde_json::from_value(metadata.get("protocol")?.clone()).ok()?;
            let prefix = metadata.get("prefix")?.as_str()?;
            if prefix.is_empty() || !super::usage::is_request_prefix(prefix) {
                return None;
            }
            Some((protocol, prefix.to_owned()))
        });
        let route = attempt_route(model.clone(), started.as_deref().unwrap_or(""));
        out.push(AttemptUsageRecord {
            seq,
            attempt_id,
            conversation,
            model,
            route,
            ended_ms,
            usage,
            request,
        });
    }
    Ok(out)
}

/// Highest `events.seq` that can serve as a usage-reconciliation cursor.
/// Covers all attempts when `attempt_ids` is `None`. No database returns `0`.
pub(crate) fn max_attempt_event_seq(
    context: &RuntimeContext,
    attempt_ids: Option<&[String]>,
) -> Result<i64, String> {
    let Some(conn) = switch_reader(context)? else {
        return Ok(0);
    };
    match attempt_ids {
        None => conn
            .query_row(
                "SELECT COALESCE(MAX(seq), 0) FROM events
                 WHERE kind IN ('model_receipt','model_attempt_ended','search_granted')",
                [],
                |r| r.get(0),
            )
            .map_err(|_| STORAGE_ERROR.to_string()),
        Some(&[]) => Ok(0),
        Some(ids) => {
            let mut max_seq = 0i64;
            for chunk in ids.chunks(200) {
                let placeholders = vec!["?"; chunk.len()].join(",");
                let sql = format!(
                    "SELECT COALESCE(MAX(seq), 0) FROM events
                     WHERE kind IN ('model_receipt','model_attempt_ended','search_granted')
                       AND attempt_id IN ({placeholders})"
                );
                let seq: i64 = conn
                    .query_row(&sql, rusqlite::params_from_iter(chunk.iter()), |r| r.get(0))
                    .map_err(|_| STORAGE_ERROR.to_string())?;
                max_seq = max_seq.max(seq);
            }
            Ok(max_seq)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::{Limits, ModelRoute, Tools};
    use crate::runtime::tests::runtime_fixture;
    use genai::chat::{Binary, BinarySource, ContentPart};

    #[test]
    fn harness_usage_h06_inspector_withholds_cost_for_unknown_billing_buckets() {
        let raw = json!({"captured_usage": {"input_tokens": 8, "output_tokens": 2,
            "input_tokens_details": {"cached_tokens": 3}}});
        let model = "deepseek-flash";
        let prices = crate::pricing::resolve(Some(&json!({
            "models": {"deepseek-flash": {"off": {"cacheMiss": 2, "cacheWrite": 4}}}
        })));
        let receipt = inspector_usage(&raw, Some(model), 1000, &prices).unwrap();
        assert!(receipt["cost"].is_null(), "unknown cache writes can change the charge");
        assert_eq!(receipt["tokens"].as_f64(), Some(10.0));
        let equal = inspector_usage(&raw, Some(model), 1000, &crate::pricing::PriceTable::default()).unwrap();
        assert!(equal["cost"].as_f64().is_some());
    }

    #[test]
    fn ticket219_core_harness_records_mask_stored_credentials() {
        let root = std::env::temp_dir().join(format!("her-record-credential-{}", crate::turn_ledger::mint_id("")));
        let fixture = runtime_fixture(root, &json!({"consoleToken": "fixture-console"}), &json!({
            "dsh": "http://127.0.0.1:1",
            "model": "http://127.0.0.1:2",
            "onebot": "http://127.0.0.1:3",
        }));
        let root = &fixture.0;
        std::fs::write(root.join("config/harness-api-key"), "fixture-harness-record-key").unwrap();
        let context = RuntimeContext::from_root(root).unwrap();
        let harness_secret = "fixture-harness-db-record-key";
        crate::settings::apply(&context, crate::settings::HARNESS_API_KEY.key, &json!(harness_secret), "fixture", "console").unwrap();
        let known = record_credentials(&context).unwrap();
        let captured = safe_record(&known, &json!({"body": harness_secret}));
        let message = safe_message(&known, ChatMessage::assistant(format!("before {harness_secret} after"))).unwrap();
        assert!(
            !captured.to_string().contains(harness_secret)
                && !message.to_string().contains(harness_secret),
            "harness record exposed a stored credential"
        );
        let route = ModelRoute::for_model(&context, "fixture-model").unwrap();
        assert_eq!(route.redact(&format!("fixture-harness-record-key {harness_secret}")), "[REDACTED] [REDACTED]");
    }

    #[test]
    fn ticket219_core_harness_withholds_payload_when_credentials_are_unreadable() {
        let root = std::env::temp_dir().join(format!("her-record-unreadable-{}", crate::turn_ledger::mint_id("")));
        let fixture = runtime_fixture(root, &json!({"consoleToken": "fixture-console"}), &json!({
            "dsh": "http://127.0.0.1:1",
            "model": "http://127.0.0.1:2",
            "onebot": "http://127.0.0.1:3",
        }));
        let root = &fixture.0;
        let context = RuntimeContext::from_root(root).unwrap();
        let store = Store::open(&context).unwrap();
        {
            let conn = store.conn.lock().unwrap();
            conn.execute_batch("INSERT INTO sessions(id,conversation,generation) VALUES('fixture','private:81','epoch');\nINSERT INTO turns(id,session_id,conversation,profile,state,begun_ms) VALUES('turn','fixture','private:81','fixture','running',1);").unwrap();
        }
        std::fs::write(root.join("data/settings.db"), b"unreadable fixture").unwrap();
        let result = store.checkpoint("turn", None, Some(json!({"summary":"fixture-unknown-key"})));
        let facts: i64 = store.conn.lock().unwrap().query_row("SELECT count(*) FROM events", [], |row| row.get(0)).unwrap();
        assert!(result.is_err() && facts == 0, "harness wrote a payload without a credential snapshot");
    }

    #[test]
    fn hotfix128_binary_records_preserve_opaque_data_for_replay() {
        let cfg = json!({"ownerQQ":8808,"consoleToken":"synthetic-console-128","harness":{"model":"fake-chat"}});
        let root = std::env::temp_dir().join(format!(
            "her-store-opaque-128-{}",
            crate::turn_ledger::mint_id("")
        ));
        let fixture = runtime_fixture(root, &cfg, &json!({
            "dsh": "http://127.0.0.1:43101",
            "model": "http://127.0.0.1:43102",
            "onebot": "http://127.0.0.1:43103"
        }));
        let root = &fixture.0;
        std::fs::write(root.join("config/harness-api-key"), "synthetic-model-key-128").unwrap();
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"closed-agent"}"#).unwrap();
        let context = RuntimeContext::from_root(root).unwrap();
        let token = crate::social_state::ensure_or_rotate(&context, "private:8808", false).unwrap();
        let generation = crate::send_outbox::token_epoch(&token);
        let mut request = TurnRequest {
            id:"opaque-first".into(), conversation:"private:8808".into(), generation:generation.clone(), prompt:"ordinary input".into(), media:Vec::new(), profile:"closed-agent".into(),
            route:ModelRoute::from_runtime(&context, &cfg).unwrap(), deadline:std::time::Duration::from_secs(10),
            tools:Tools::capture(&context, &cfg, crate::config::Mode::ClosedAgent, "private:8808", &generation).unwrap(), limits:Limits::from_config(&cfg),
        };
        let store = Store::open(&context).unwrap();
        store.admit(&request).unwrap();
        // A decodable PNG may contain a token-shaped run in its opaque base64 bytes.
        use base64::Engine as _;
        let token_shape = "a".repeat(48);
        let mut bytes = Vec::new();
        image::DynamicImage::new_rgba8(1, 1).write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png).unwrap();
        while bytes.len() % 3 != 0 { bytes.push(0); }
        bytes.extend(base64::engine::general_purpose::STANDARD.decode(format!("zzzz{token_shape}zzzz")).unwrap());
        assert!(image::load_from_memory(&bytes).is_ok());
        let opaque = base64::engine::general_purpose::STANDARD.encode(bytes);
        assert!(opaque.contains(&token_shape));
        let message = ChatMessage::assistant(vec![
            ContentPart::Text(format!("ordinary {token_shape}")),
            ContentPart::Binary(Binary::from_base64("image/png", opaque.clone(), None)),
            ContentPart::ThoughtSignature(opaque.clone()),
        ]);
        let event = Event::Assistant { text:format!("ordinary {token_shape}"), raw:json!({"diagnostic":token_shape}), message };
        store.finish(&request.id, &Status::Completed("done".into()), Some(&event)).unwrap();
        request.id = "opaque-next".into();
        let history = store.admit(&request).unwrap().messages();
        let parts: Vec<_> = history.iter().flat_map(|m| m.content.iter()).collect();
        let binary = parts.iter().find_map(|p| match p { ContentPart::Binary(b) => Some(b), _ => None }).unwrap();
        let BinarySource::Base64(data) = &binary.source else { panic!("binary source changed") };
        assert_eq!(data.as_ref(), opaque, "canonical binary bytes must survive record masking");
        assert!(parts.iter().any(|p| matches!(p, ContentPart::ThoughtSignature(signature) if signature == &opaque)));
        assert!(parts.iter().any(|p| matches!(p, ContentPart::Text(text) if text == "ordinary ***")), "model text is still masked");
    }

    #[test]
    fn harness_idle_rotation_last_call_reads_the_newest_answered_request_of_the_session() {
        use crate::harness::rotation::LastCall;
        let cfg = json!({"ownerQQ":8808,"consoleToken":"synthetic-console-165","harness":{"model":"fake-chat"}});
        let root = std::env::temp_dir().join(format!(
            "her-store-last-call-165-{}",
            crate::turn_ledger::mint_id("")
        ));
        let fixture = runtime_fixture(root, &cfg, &json!({
            "dsh": "http://127.0.0.1:43101",
            "model": "http://127.0.0.1:43102",
            "onebot": "http://127.0.0.1:43103"
        }));
        let root = &fixture.0;
        std::fs::write(root.join("config/harness-api-key"), "synthetic-model-key-165").unwrap();
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"closed-agent"}"#).unwrap();
        let context = RuntimeContext::from_root(root).unwrap();
        let token = crate::social_state::ensure_or_rotate(&context, "private:8808", false).unwrap();
        let generation = crate::send_outbox::token_epoch(&token);
        assert_eq!(last_call(&context, "private:8808", &generation).unwrap(), None, "no database: no request");
        assert!(!root.join("data").join(DB).exists(), "reading never creates the database");
        let mut request = TurnRequest {
            id:"last-call-first".into(), conversation:"private:8808".into(), generation:generation.clone(), prompt:"ordinary input".into(), media:Vec::new(), profile:"closed-agent".into(),
            route:ModelRoute::from_runtime(&context, &cfg).unwrap(), deadline:std::time::Duration::from_secs(10),
            tools:Tools::capture(&context, &cfg, crate::config::Mode::ClosedAgent, "private:8808", &generation).unwrap(), limits:Limits::from_config(&cfg),
        };
        let answer = |raw: Value| Event::Assistant { text: "answer".into(), raw, message: ChatMessage::assistant("answer".to_string()) };
        let store = Store::open(&context).unwrap();
        store.admit(&request).unwrap();
        store.finish(&request.id, &Status::Completed("answer".into()), Some(&answer(json!({"captured_usage":{"prompt_tokens":600_000,"total_tokens":600_100}})))).unwrap();
        let first = Some(LastCall { route: "fake-chat".into(), input: Some(600_000) });
        assert_eq!(last_call(&context, "private:8808", &generation).unwrap(), first, "the answered request's model and total input");
        request.id = "last-call-cancelled".into();
        store.admit(&request).unwrap();
        store.finish(&request.id, &Status::Cancelled, None).unwrap();
        assert_eq!(last_call(&context, "private:8808", &generation).unwrap(), first, "a request that never answered is not evidence");
        request.id = "last-call-unreported".into();
        store.admit(&request).unwrap();
        store.finish(&request.id, &Status::Completed("answer".into()), Some(&answer(json!({})))).unwrap();
        assert_eq!(
            last_call(&context, "private:8808", &generation).unwrap(),
            Some(LastCall { route: "fake-chat".into(), input: None }),
            "the newest answered request counts even without usage; an older one never stands in"
        );
        assert_eq!(last_call(&context, "private:8808", "other-generation").unwrap(), None, "another generation's session has its own evidence");
        assert_eq!(last_call(&context, "private:9909", &generation).unwrap(), None, "another conversation too");
    }

    #[test]
    fn harness_idle_rotation_last_call_names_the_route_its_attempt_recorded() {
        use crate::harness::rotation::LastCall;
        let cfg = json!({"ownerQQ":8808,"consoleToken":"synthetic-console-7","harness":{"routes":[{"id":"flash","model":"fake-flash"}]}});
        let root = std::env::temp_dir().join(format!(
            "her-store-last-route-7-{}",
            crate::turn_ledger::mint_id("")
        ));
        let fixture = runtime_fixture(root, &cfg, &json!({
            "dsh": "http://127.0.0.1:43101",
            "model": "http://127.0.0.1:43102",
            "onebot": "http://127.0.0.1:43103"
        }));
        let root = &fixture.0;
        std::fs::write(root.join("config/harness-api-key"), "synthetic-model-key-7").unwrap();
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"closed-agent"}"#).unwrap();
        let context = RuntimeContext::from_root(root).unwrap();
        let token = crate::social_state::ensure_or_rotate(&context, "private:8808", false).unwrap();
        let generation = crate::send_outbox::token_epoch(&token);
        let request = TurnRequest {
            id:"last-route".into(), conversation:"private:8808".into(), generation:generation.clone(), prompt:"ordinary input".into(), media:Vec::new(), profile:"closed-agent".into(),
            route:ModelRoute::from_runtime(&context, &cfg).unwrap(), deadline:std::time::Duration::from_secs(10),
            tools:Tools::capture(&context, &cfg, crate::config::Mode::ClosedAgent, "private:8808", &generation).unwrap(), limits:Limits::from_config(&cfg),
        };
        let store = Store::open(&context).unwrap();
        store.admit(&request).unwrap();
        let answer = Event::Assistant { text: "answer".into(), raw: json!({"captured_usage":{"prompt_tokens":600_000}}), message: ChatMessage::assistant("answer".to_string()) };
        store.finish(&request.id, &Status::Completed("answer".into()), Some(&answer)).unwrap();
        assert_eq!(
            last_call(&context, "private:8808", &generation).unwrap(),
            Some(LastCall { route: "flash".into(), input: Some(600_000) }),
            "rotation tables are keyed by the route id, not the model id"
        );
    }

    #[test]
    fn harness_idle_rotation_an_attempt_without_a_route_names_its_model() {
        assert_eq!(attempt_route("fake-flash".into(), r#"{"model":"fake-flash","endpoint":"x","route":"flash"}"#), "flash");
        assert_eq!(attempt_route("old-model".into(), r#"{"model":"old-model","endpoint":"x"}"#), "old-model", "an attempt from before routes");
        assert_eq!(attempt_route("old-model".into(), r#"{"model":"old-model","route":7}"#), "old-model");
        assert_eq!(attempt_route("m".into(), "not json"), "m");
    }

    #[test]
    fn verbatim_store_upgrades_to_v4_wal_preserving_turn_ledger() {
        let root = std::env::temp_dir().join(format!(
            "her-store-v3-{}",
            crate::turn_ledger::mint_id("")
        ));
        let fixture = runtime_fixture(root, &json!({"consoleToken": "fixture-console"}), &json!({
            "model": "http://127.0.0.1:2",
            "onebot": "http://127.0.0.1:3",
        }));
        let context = RuntimeContext::from_root(&fixture.0).unwrap();
        let store = Store::open(&context).unwrap();
        let conn = store.conn.lock().unwrap();
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(version, 4, "verbatim history needs schema v4");
        let mode: String = conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        let sync: i64 = conn
            .query_row("PRAGMA synchronous", [], |r| r.get(0))
            .unwrap();
        assert_eq!(sync, 2);
        for table in [
            "verbatim_messages",
            "verbatim_state",
            "verbatim_receipts",
            "verbatim_fts",
            "turn_ledger_turns",
            "turn_ledger_attempts",
            "turn_ledger_notes",
            "turn_ledger_replacements",
            "turn_ledger_resets",
            "turn_ledger_held",
            "turn_ledger_ended_holds",
            "recovery_reported",
            "turn_ledger_meta",
        ] {
            let exists: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
                    [table],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(exists, "missing conversation table {table}");
        }
        drop(conn);
        drop(store);

        // Version > 4 must fail closed.
        let conn = Connection::open(fixture.0.join("data/conversations.db")).unwrap();
        conn.execute_batch("PRAGMA user_version=5;").unwrap();
        drop(conn);
        assert!(
            Store::open(&context).is_err(),
            "user_version > 4 must fail closed"
        );
    }

    #[test]
    fn verbatim_migrated_v3_ledger_survives_an_interrupted_upgrade() {
        let root = runtime_fixture(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("her-v3-")),
            &json!({"consoleToken":"fixture-console"}),
            &json!({"model":"http://127.0.0.1:2","onebot":"http://127.0.0.1:3"}),
        );
        let context = RuntimeContext::from_root(&root.0).unwrap();
        let conn = open_write_connection(&context).unwrap();
        conn.execute_batch(
            "DROP TABLE verbatim_messages; DROP TABLE verbatim_receipts;
             DROP TABLE verbatim_state; DROP TABLE verbatim_fts;
             PRAGMA user_version=3;
             INSERT INTO turn_ledger_held(conversation,event_key,at) VALUES('group:41','held',11);
             INSERT INTO recovery_reported VALUES('done',12);
             CREATE TABLE verbatim_fts(conflict);",
        )
        .unwrap();
        std::fs::write(root.0.join("data/turn-ledger.jsonl"), b"broken\nbroken\n").unwrap();
        let verify = || {
            let live = crate::turn_ledger::snapshot_live(&context)
                .expect("the v3 migration marker must override legacy files before any v4 write");
            assert_eq!(live.held, [("group:41".into(), "held".into(), 11)]);
            assert_eq!(live.reported, [("done".into(), 12)]);
        };
        verify();
        assert!(Store::open(&context).is_err());
        assert_eq!(
            conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            3
        );
        assert!(!conn.table_exists(None, "verbatim_messages").unwrap());
        verify();
        conn.execute_batch("DROP TABLE verbatim_fts").unwrap();
        drop(Store::open(&context).unwrap());
        verify();
        assert_eq!(
            conn.query_row(
                "SELECT count(*) FROM verbatim_messages WHERE conversation='group:41'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );
        conn.execute_batch("PRAGMA user_version=5;").unwrap();
        assert!(crate::turn_ledger::snapshot_live(&context).is_err());
    }

    #[test]
    fn assistant_texts_and_last_call_open_read_only_and_check_version_and_sidecars() {
        let root = std::env::temp_dir().join(format!(
            "her-store-ro-{}",
            crate::turn_ledger::mint_id("")
        ));
        let fixture = runtime_fixture(root, &json!({"consoleToken": "fixture-console"}), &json!({
            "model": "http://127.0.0.1:2",
            "onebot": "http://127.0.0.1:3",
        }));
        let context = RuntimeContext::from_root(&fixture.0).unwrap();
        assert!(assistant_texts(&context, "group:1", (0, 0)).unwrap().is_empty());
        assert_eq!(last_call(&context, "group:1", "g1").unwrap(), None);
        assert!(!fixture.0.join("data/conversations.db").exists(), "read-only queries must never create conversations.db");

        let store = Store::open(&context).unwrap();
        drop(store);
        let conn = Connection::open(fixture.0.join("data/conversations.db")).unwrap();
        conn.execute_batch("PRAGMA user_version=99;").unwrap();
        drop(conn);
        assert!(assistant_texts(&context, "group:1", (0, 0)).is_err(), "assistant_texts must fail closed on unsupported user_version");
        assert!(last_call(&context, "group:1", "g1").is_err(), "last_call must fail closed on unsupported user_version");
    }

    fn startup_fixture(name: &str) -> (crate::runtime::tests::FixtureRoot, RuntimeContext) {
        let root = runtime_fixture(
            std::env::temp_dir().join(crate::turn_ledger::mint_id(name)),
            &json!({"consoleToken":"fixture-console"}),
            &json!({"model":"http://127.0.0.1:2","onebot":"http://127.0.0.1:3"}),
        );
        let context = RuntimeContext::from_root(&root.0).unwrap();
        (root, context)
    }

    fn busy_timeout_ms(conn: &Connection) -> u64 {
        let millis: i64 = conn
            .query_one("PRAGMA busy_timeout", [], |row| row.get(0))
            .unwrap();
        millis.try_into().unwrap()
    }

    fn check_wal_contention(
        wait_ms: u64,
        release_ms: Option<u64>,
        oversleep_ms: u64,
        slices_ms: &[u64],
    ) {
        let (_root, context) = startup_fixture("her-wal-retry-");
        let path = database_path(&context, PathIntent::WriteFile).unwrap();
        let owner = Connection::open(&path).unwrap();
        owner
            .execute_batch("PRAGMA journal_mode=DELETE; BEGIN IMMEDIATE")
            .unwrap();
        let contender = Connection::open(&path).unwrap();
        contender.busy_timeout(Duration::from_millis(1234)).unwrap();

        let start = std::time::Instant::now();
        let clock = std::cell::Cell::new(start);
        let mut attempts = 0;
        let mut slices = slices_ms.iter();
        let result = enable_wal_with(
            &contender,
            Duration::from_millis(wait_ms),
            |conn| {
                attempts += 1;
                assert!(attempts <= slices_ms.len() + 1, "unexpected WAL retry");
                assert_eq!(busy_timeout_ms(conn), 0);
                let mode = query_wal_mode(conn);
                if !owner.is_autocommit() {
                    assert_eq!(
                        mode.as_ref().unwrap_err().sqlite_error_code(),
                        Some(rusqlite::ErrorCode::DatabaseBusy)
                    );
                }
                mode
            },
            || clock.get(),
            |slice| {
                let expected = slices.next().expect("unexpected WAL sleep");
                assert_eq!(slice, Duration::from_millis(*expected));
                let wake = clock.get() + slice;
                if let Some(release) = release_ms {
                    let at = start + Duration::from_millis(release);
                    if at < wake {
                        assert!(clock.get() < at);
                        clock.set(at);
                        owner.execute_batch("ROLLBACK").unwrap();
                    }
                }
                clock.set(wake + Duration::from_millis(oversleep_ms));
            },
        );

        assert_eq!(slices.len(), 0);
        if release_ms.is_some() {
            assert_eq!(result, Ok(()), "WAL was available after the last slice");
            let mode: String = contender
                .query_one("PRAGMA journal_mode", [], |row| row.get(0))
                .unwrap();
            assert_eq!(mode, "wal");
            assert_eq!(busy_timeout_ms(&contender), wait_ms);
        } else {
            assert_eq!(result, Err(STORAGE_ERROR.to_string()));
            assert_eq!(busy_timeout_ms(&contender), 0);
            owner.execute_batch("ROLLBACK").unwrap();
        }
        assert_eq!(
            attempts,
            slices_ms.len() + 1,
            "one attempt plus one per slice"
        );
    }

    #[test]
    fn wal_retry_observes_release_during_a_short_final_slice() {
        check_wal_contention(3, Some(2), 0, &[3]);
    }

    #[test]
    fn wal_retry_observes_release_during_the_remainder() {
        check_wal_contention(7, Some(6), 0, &[5, 2]);
    }

    #[test]
    fn wal_retry_stops_after_one_final_busy_attempt() {
        check_wal_contention(3, None, 0, &[3]);
    }

    #[test]
    fn wal_retry_does_not_sleep_again_after_overshooting() {
        check_wal_contention(3, None, 1, &[3]);
    }

    #[test]
    fn wal_retry_zero_wait_attempts_once() {
        check_wal_contention(0, None, 0, &[]);
    }

    #[test]
    fn wal_retry_entry_point_restores_the_requested_timeout_on_success() {
        for wait in [Duration::ZERO, BUSY_WAIT] {
            let (_root, context) = startup_fixture("her-wal-timeout-");
            let path = database_path(&context, PathIntent::WriteFile).unwrap();
            let conn = Connection::open(path).unwrap();
            conn.busy_timeout(Duration::from_millis(1234)).unwrap();
            enable_wal(&conn, wait).unwrap();
            assert_eq!(Duration::from_millis(busy_timeout_ms(&conn)), wait);
        }
    }

    #[test]
    fn historical_repair_cold_creation_cannot_become_its_own_missing_ledger() {
        use crate::{config_tx, social_state, turn_ledger};
        let (root, _) = startup_fixture("her-access-cold-init-");
        let key = "group:31";
        std::fs::write(root.0.join("config/config.json"), json!({
            "consoleToken":"fixture-console", "allow":{"groups":[31]},
            "rollout":{"enabled":true,"rustGroups":[key]}
        }).to_string()).unwrap();
        std::fs::write(root.0.join("data/recovery-reported.json"), r#"["prior-notice"]"#).unwrap();
        let context = RuntimeContext::from_root(&root.0).unwrap();
        assert!(social_state::inbound_admitted(&context.load_config().unwrap(), key));
        assert!(!context.data_dir().join(DB).exists());
        let other = context.clone();
        let attempted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed = attempted.clone();
        AFTER_WAL_BEFORE_SCHEMA.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                let db = Connection::open_with_flags(
                    other.data_dir().join(DB),
                    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
                ).unwrap();
                assert_eq!(db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
                drop(db);
                let edit = std::thread::spawn(move || config_tx::change_conversation_scope(&other, key, "remove"));
                if let Err(error) = edit.join().unwrap() {
                    assert!(matches!(error.http_status(), 500 | 503));
                }
                observed.store(true, std::sync::atomic::Ordering::Release);
            }));
        });
        let startup = turn_ledger::ensure_migrated_if_legacy(&context);
        assert!(attempted.load(std::sync::atomic::Ordering::Acquire));
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        assert!(Store::open(&reopened).is_ok(),
            "the access intent permanently rejected the first writer's own version-zero ledger");
        assert!(startup.is_ok());
        if social_state::inbound_admitted(&reopened.load_config().unwrap(), key) {
            config_tx::change_conversation_scope(&reopened, key, "remove").unwrap();
        }
        assert!(social_state::finish_pending_revocations(&reopened).unwrap().1.is_empty());
        assert_eq!(turn_ledger::reset_count(&reopened, key).unwrap(), 1);
        assert!(!social_state::inbound_admitted(&reopened.load_config().unwrap(), key));
        let live = turn_ledger::snapshot_live(&reopened).unwrap();
        assert!(live.reported.iter().any(|(event, _)| event == "prior-notice"));
    }

    #[test]
    fn historical_repair_cold_access_manual_retry_does_not_publish_an_unfinished_store() {
        let (root, context) = cold_access_fixture("manual-legacy");
        let begun = json!({"k":"begun","turn":"original","key":"group:32","epoch":"old",
            "backend":"harness","reason":"atMention","t":1,"inbound":[]});
        let paused = json!({"k":"unknown","turn":"original","reason":"harness-interrupted","t":2});
        std::fs::write(root.0.join("data/turn-ledger.jsonl"), format!("{begun}\n{paused}\n")).unwrap();
        let other = context.clone();
        let (send, receive) = std::sync::mpsc::channel();
        AFTER_WAL_BEFORE_SCHEMA.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                let edit = std::thread::spawn(move || {
                    crate::config_tx::change_conversation_scope(&other, "group:31", "remove")
                });
                send.send(edit.join().unwrap()).unwrap();
            }));
        });
        let result = crate::console::handle_turns_resolve(
            &context, r#"{"turnId":"original","action":"retry","confirm":true}"#,
        );
        AFTER_WAL_BEFORE_SCHEMA.with(|hook| hook.borrow_mut().take());
        let edit = receive.recv().unwrap();
        assert!(result.is_ok(), "a concurrent access intent stranded the console's first ledger migration");
        assert_eq!(edit.unwrap_err().http_status(), 503);
        assert_eq!(crate::turn_ledger::read_turn(&context, "original").unwrap().unwrap().state,
            crate::turn_ledger::State::Resolved);
        retry_cold_access(&context);
    }

    fn cold_access_fixture(label: &str) -> (crate::runtime::tests::FixtureRoot, RuntimeContext) {
        let (root, _) = startup_fixture(label);
        std::fs::write(root.0.join("config/config.json"), json!({
            "consoleToken":"fixture-console","allow":{"groups":[31,32]},
            "rollout":{"enabled":true,"rustGroups":["group:31","group:32"]}
        }).to_string()).unwrap();
        let context = RuntimeContext::from_root(&root.0).unwrap();
        assert!(crate::social_state::inbound_admitted(&context.load_config().unwrap(), "group:31"));
        assert!(!context.data_dir().join(DB).exists());
        (root, context)
    }

    fn retry_cold_access(context: &RuntimeContext) {
        assert!(crate::social_state::inbound_admitted(&context.load_config().unwrap(), "group:31"));
        assert!(!context.data_dir().join(crate::social_state::PENDING_REVOCATIONS).exists());
        crate::config_tx::change_conversation_scope(context, "group:31", "remove").unwrap();
        assert_eq!(crate::turn_ledger::reset_count(context, "group:31").unwrap(), 1);
    }

    #[test]
    fn historical_repair_cold_access_rechecks_a_missing_store_when_recording_a_reply() {
        let (_root, context) = cold_access_fixture("reply-transition");
        // Pause a real access edit at the social gate, after its initial
        // pending repair and before it takes the policy snapshot.
        let gate = crate::conversation_state::acquire(&context).unwrap();
        let other = context.clone();
        let (waiting, ready) = std::sync::mpsc::channel();
        let editor = std::thread::spawn(move || {
            crate::conversation_state::on_gate_contention(move || waiting.send(()).unwrap());
            crate::config_tx::change_conversation_scope(&other, "group:31", "remove")
        });
        ready.recv_timeout(Duration::from_secs(6)).unwrap();
        assert!(!context.data_dir().join(DB).exists());
        let (send, receive) = std::sync::mpsc::channel();
        AFTER_WAL_BEFORE_SCHEMA.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                drop(gate);
                send.send(editor.join().unwrap()).unwrap();
            }));
        });
        let reply = crate::recorded_send::Recorded::begin(
            &context, crate::turn_ledger::now_ms, crate::turn_ledger::now_ms(),
            json!({"purpose":"reply","key":"group:32","messages":["fixture"],"delays":[]}),
        );
        AFTER_WAL_BEFORE_SCHEMA.with(|hook| hook.borrow_mut().take());
        let edit = receive.recv().unwrap();
        assert!(reply.is_ok(), "a newly visible database was mistaken for an earlier ledger during reply recording");
        drop(reply);
        assert_eq!(edit.unwrap_err().http_status(), 503);
        retry_cold_access(&context);
    }

    #[test]
    fn historical_repair_cold_access_retries_a_writer_failure_before_saving_a_new_policy() {
        let (root, context) = cold_access_fixture("post-wal-busy");
        let reports = root.0.join("data/recovery-reported.json");
        std::fs::write(&reports, r#"["original-receipt"]"#).unwrap();
        let path = context.data_dir().join(DB);
        let path_at_wal = path.clone();
        let holder = std::rc::Rc::new(std::cell::RefCell::new(None));
        let writer = holder.clone();
        AFTER_WAL_BEFORE_SCHEMA.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                let busy = Connection::open_with_flags(path_at_wal,
                    OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW).unwrap();
                busy.execute_batch("BEGIN IMMEDIATE").unwrap();
                *writer.borrow_mut() = Some(busy);
            }));
        });
        assert!(crate::turn_ledger::ensure_migrated_if_legacy(&context).is_err());
        let busy = holder.borrow_mut().take().unwrap();
        busy.execute_batch("ROLLBACK").unwrap();
        assert_eq!(busy.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
        drop(busy);
        let result = crate::config_tx::change_conversation_scope(&context, "group:31", "remove");
        assert!(crate::social_state::inbound_admitted(&context.load_config().unwrap(), "group:31"),
            "a failed startup migration stranded its own placeholder under a new policy");
        assert_eq!(result.unwrap_err().http_status(), 503);
        assert!(path.is_file() && reports.is_file());
        crate::turn_ledger::ensure_migrated_if_legacy(&context).unwrap();
        let live = crate::turn_ledger::snapshot_live(&context).unwrap();
        assert!(live.reported.iter().any(|(id, _)| id == "original-receipt"));
        retry_cold_access(&context);
    }

    #[test]
    fn historical_repair_cold_access_defers_while_an_exclusive_writer_hides_the_schema() {
        let (_root, context) = cold_access_fixture("exclusive-first-writer");
        let path = context.data_dir().join(DB);
        let db = Connection::open(&path).unwrap();
        db.execute_batch("PRAGMA journal_mode=DELETE; CREATE TABLE probe(value);
            DROP TABLE probe; BEGIN EXCLUSIVE").unwrap();
        assert_eq!(db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
        let edit = crate::config_tx::change_conversation_scope(&context, "group:31", "remove");
        db.execute_batch("ROLLBACK").unwrap();
        drop(db);
        assert!(Store::open(&context).is_ok(),
            "a locked first-use database became its own required existing ledger");
        assert_eq!(edit.unwrap_err().http_status(), 503);
        retry_cold_access(&context);
    }

    #[test]
    fn historical_repair_cold_access_preserves_emergency_rotation_for_a_damaged_store() {
        use crate::social_state::{finish_pending_revocations, inbound_admitted, token, PENDING_REVOCATIONS};
        let (root, context) = cold_access_fixture("damaged-prior-store");
        let key = "group:31";
        let prior = "fixture-prior-generation";
        let data = context.data_dir();
        std::fs::write(data.join("social-v2.json"), json!({
            "conversations":{key:{"agentToken":prior}}
        }).to_string()).unwrap();
        seed_session(&context, key, "prior", prior);
        let db = data.join(DB);
        let saved = data.join("original.db");
        std::fs::rename(&db, &saved).unwrap();
        std::fs::write(&db, b"not a SQLite database").unwrap();
        let error = crate::config_tx::change_conversation_scope(&context, key, "remove").unwrap_err();
        assert_eq!(error.http_status(), 500);
        assert!(error.message().contains(key));
        assert!(!inbound_admitted(&context.load_config().unwrap(), key));
        let rotated = token(&context, key).unwrap().unwrap();
        assert_ne!(rotated, prior);
        let marker = data.join(PENDING_REVOCATIONS);
        let pending: Value = serde_json::from_slice(&std::fs::read(&marker).unwrap()).unwrap();
        assert_eq!(pending["pending"][0]["pendingLedgerV1"]["originalEpochs"][key], crate::social_state::generation(prior));
        std::fs::remove_file(db).unwrap();
        std::fs::rename(saved, data.join(DB)).unwrap();
        for _ in 0..2 {
            let reopened = RuntimeContext::from_root(&root.0).unwrap();
            assert!(finish_pending_revocations(&reopened).unwrap().1.is_empty());
            assert_eq!(token(&reopened, key).unwrap().unwrap(), rotated);
            assert_eq!(crate::turn_ledger::reset_count(&reopened, key).unwrap(), 1);
        }
    }

    #[test]
    fn historical_repair_cold_access_rejects_invalid_legacy_input_before_creating_a_file() {
        for name in ["turn-ledger.jsonl", "recovery-reported.json"] {
            let (root, context) = cold_access_fixture("bad-legacy");
            let path = root.0.join("data").join(name);
            std::fs::write(&path, "not-json\n").unwrap();
            assert!(crate::turn_ledger::ensure_migrated_if_legacy(&context).is_err());
            assert!(!context.data_dir().join(DB).exists(), "bad legacy input created an empty store");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "not-json\n");
        }
    }

    #[test]
    fn historical_repair_cold_access_refuses_unverifiable_legacy_paths_until_a_migrated_source_exists() {
        for name in ["turn-ledger.jsonl", "recovery-reported.json"] {
            let (root, context) = cold_access_fixture("bad-legacy-path");
            let path = root.0.join("data").join(name);
            std::fs::create_dir(&path).unwrap();
            assert!(crate::turn_ledger::ensure_migrated_if_legacy(&context).is_err(),
                "an unverifiable source was treated as absent");
            assert!(!context.data_dir().join(DB).exists());
            std::fs::remove_dir(&path).unwrap();
            std::fs::write(context.data_dir().join("recovery-reported.json"), r#"["prior"]"#).unwrap();
            crate::turn_ledger::ensure_migrated_if_legacy(&context).unwrap();
            std::fs::create_dir(&path).unwrap();
            crate::turn_ledger::ensure_migrated_if_legacy(&context).unwrap();
            assert!(path.is_dir());
            assert_eq!(crate::turn_ledger::snapshot_live(&context).unwrap().reported.len(), 1);
        }
    }

    #[test]
    fn historical_repair_cold_access_refuses_a_malformed_paired_report_before_creation() {
        let (_root, context) = cold_access_fixture("bad-legacy-report");
        let ledger = context.data_dir().join("turn-ledger.jsonl");
        let reports = context.data_dir().join("recovery-reported.json");
        let entry = json!({"k":"begun","turn":"earlier","key":"group:32","epoch":"prior","t":1});
        std::fs::write(&ledger, format!("{entry}\n")).unwrap();
        std::fs::write(&reports, "[false]").unwrap();
        assert!(crate::turn_ledger::ensure_migrated_if_legacy(&context).is_err(),
            "invalid reports were retired with a valid turn ledger");
        assert!(!context.data_dir().join(DB).exists());
        assert_eq!(std::fs::read_to_string(&ledger).unwrap(), format!("{entry}\n"));
        assert_eq!(std::fs::read_to_string(&reports).unwrap(), "[false]");
        std::fs::write(reports, r#"["original-receipt"]"#).unwrap();
        crate::turn_ledger::ensure_migrated_if_legacy(&context).unwrap();
        let live = crate::turn_ledger::snapshot_live(&context).unwrap();
        assert_eq!(live.turns[0].id, "earlier");
        assert_eq!(live.reported[0].0, "original-receipt");
    }

    #[test]
    fn cold_start_wal_switch_honors_the_writer_budget() {
        let (_root, context) = startup_fixture("her-cold-wal-");
        let path = database_path(&context, PathIntent::WriteFile).unwrap();
        let owner = Connection::open(path).unwrap();
        owner.execute_batch("BEGIN IMMEDIATE").unwrap();
        assert!(try_open_write_connection(&context).is_err());
        let budget = Duration::from_millis(80);
        let start = std::time::Instant::now();
        assert!(open_write_with_wait(&context, budget).is_err());
        assert!(
            start.elapsed() >= budget,
            "a lock upgrade returned busy before its deadline"
        );
        owner.execute_batch("ROLLBACK").unwrap();
        let writer = open_write_connection(&context).unwrap();
        let mode: String = writer
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
    }

    #[test]
    fn cold_start_readers_do_not_pair_an_empty_version_with_a_new_schema() {
        let (_root, context) = startup_fixture("her-cold-read-");
        let path = database_path(&context, PathIntent::WriteFile).unwrap();
        assert!(open_read_only_if_migrated(&context).unwrap().is_none());
        assert!(!path.exists());

        let sibling = Connection::open(&path).unwrap();
        sibling.execute_batch("PRAGMA journal_mode=WAL").unwrap();
        AFTER_EMPTY_VERSION.with(|hook| {
            hook.replace(Some(Box::new(move || {
                sibling
                    .execute_batch("CREATE TABLE other (id INTEGER)")
                    .unwrap();
            })));
        });
        assert!(Store::open_read_only(&context, BUSY_WAIT)
            .unwrap()
            .is_none());

        // A second inspection must see the committed unversioned schema.
        assert!(
            matches!(Store::open_read_only(&context, BUSY_WAIT), Err(e) if e == UNSUPPORTED_VERSION_ERROR)
        );
        assert!(open_read_only_if_migrated(&context).unwrap().is_none());

        let writer = open_write_connection(&context).unwrap();
        let conn = open_read_only_if_migrated(&context).unwrap().unwrap();
        assert!(conn.is_readonly(rusqlite::MAIN_DB).unwrap());
        assert!(conn.is_autocommit());
        drop(writer);
    }

    #[test]
    fn cold_start_writer_and_reader_share_one_schema_snapshot() {
        let root = runtime_fixture(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("her-cold-concurrent-")),
            &json!({"consoleToken":"fixture-console"}),
            &json!({"model":"http://127.0.0.1:2","onebot":"http://127.0.0.1:3"}),
        );
        let context = RuntimeContext::from_root(&root.0).unwrap();
        let writer_context = context.clone();
        let (wal_ready_tx, wal_ready_rx) = std::sync::mpsc::channel();
        let (reader_paused_tx, reader_paused_rx) = std::sync::mpsc::channel();
        let (writer_done_tx, writer_done_rx) = std::sync::mpsc::channel();
        let reader_paused_seen =
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writer_done_seen = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writer_saw_reader = reader_paused_seen.clone();

        let writer = std::thread::spawn(move || {
            AFTER_WAL_BEFORE_SCHEMA.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    let _ = wal_ready_tx.send(());
                    writer_saw_reader.store(
                        reader_paused_rx.recv().is_ok(),
                        std::sync::atomic::Ordering::SeqCst,
                    );
                }));
            });
            let opened = open_write_connection(&writer_context);
            let _ = writer_done_tx.send(());
            opened
        });
        if wal_ready_rx.recv().is_err() {
            let writer = writer.join();
            match writer {
                Ok(result) => panic!("writer returned before signaling WAL readiness: {result:?}"),
                Err(payload) => std::panic::resume_unwind(payload),
            }
        }

        let reader_context = context.clone();
        let reader_reached_writer = writer_done_seen.clone();
        let reader = std::thread::spawn(move || {
            AFTER_EMPTY_VERSION.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    let _ = reader_paused_tx.send(());
                    reader_reached_writer.store(
                        writer_done_rx.recv().is_ok(),
                        std::sync::atomic::Ordering::SeqCst,
                    );
                }));
            });
            Store::open_read_only(&reader_context, BUSY_WAIT)
        });

        let writer = writer.join();
        let reader = reader.join();
        let (writer, reader) = match (writer, reader) {
            (Err(payload), _) => std::panic::resume_unwind(payload),
            (_, Err(payload)) => std::panic::resume_unwind(payload),
            (Ok(writer), Ok(reader)) => (writer, reader),
        };
        let writer_failure = writer.as_ref().err();
        let reader_failure = reader.as_ref().err();
        assert!(
            writer_failure.is_none() && reader_failure.is_none(),
            "concurrent cold-start open failed: writer={writer_failure:?}, reader={reader_failure:?}"
        );
        assert!(
            reader_paused_seen.load(std::sync::atomic::Ordering::SeqCst),
            "reader did not pause after reading the empty schema version"
        );
        assert!(
            writer_done_seen.load(std::sync::atomic::Ordering::SeqCst),
            "writer did not finish its schema commit before the reader resumed"
        );
        let writer = writer.expect("writer succeeded after its result was checked");
        let reader = reader.expect("reader succeeded after its result was checked");
        assert!(reader.is_none());
        drop(writer);

        let conn = open_read_only_if_migrated(&context).unwrap().unwrap();
        assert!(conn.is_readonly(rusqlite::MAIN_DB).unwrap());
        assert!(conn.is_autocommit());
        drop(conn);
    }

    #[test]
    fn idle_probe_uses_a_short_busy_timeout_and_refuses_a_held_writer() {
        let root = std::env::temp_dir().join(crate::turn_ledger::mint_id("her-foreground-"));
        let fixture = runtime_fixture(
            root,
            &json!({"consoleToken": "fixture-console"}),
            &json!({"model": "http://127.0.0.1:2", "onebot": "http://127.0.0.1:3"}),
        );
        let context = RuntimeContext::from_root(&fixture.0).unwrap();
        seed_session(&context, "group:1", "s1", "tok-1");
        assert_eq!(preparation::foreground(&context), Ok(false));

        let writer = open_write_connection(&context).unwrap();
        writer.execute_batch(
            "PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE;
             INSERT INTO turns(id,session_id,conversation,profile,state,begun_ms)
             VALUES('t1','s1','group:1','chat','running',1);",
        ).unwrap();
        let wait = std::rc::Rc::new(std::cell::Cell::new(-1));
        let observed = wait.clone();
        INSPECT_BUSY_TIMEOUT_OBSERVER.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |ms| observed.set(ms)));
        });
        let blocked = preparation::foreground(&context);
        INSPECT_BUSY_TIMEOUT_OBSERVER.with(|slot| *slot.borrow_mut() = None);
        assert!(blocked.is_err(), "a blocked reader cannot assume the foreground is idle");
        writer.execute_batch("COMMIT").unwrap();
        drop(writer);
        assert_eq!(preparation::foreground(&context), Ok(true));
        assert_eq!(wait.get(), 10, "the idle worker must use the bounded WAL wait");
    }

    #[test]
    fn live_sessions_waits_for_concurrent_writer_while_try_live_sessions_fails_closed() {
        struct ObserverReset;
        impl Drop for ObserverReset {
            fn drop(&mut self) {
                INSPECT_BUSY_TIMEOUT_OBSERVER.with(|cell| {
                    *cell.borrow_mut() = None;
                });
            }
        }

        let root = std::env::temp_dir().join(format!(
            "her-store-busy-{}",
            crate::turn_ledger::mint_id("")
        ));
        let fixture = runtime_fixture(
            root,
            &json!({"consoleToken": "fixture-console"}),
            &json!({
                "model": "http://127.0.0.1:2",
                "onebot": "http://127.0.0.1:3",
            }),
        );
        let context = RuntimeContext::from_root(&fixture.0).unwrap();
        let token = "tok-1";
        let generation = crate::social_state::generation(token);
        seed_session(&context, "group:1", "sess-1", token);

        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let lock_ctx = context.clone();
        let holder = std::thread::spawn(move || {
            let conn = open_write_connection(&lock_ctx).unwrap();
            conn.execute_batch(
                "PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE; DELETE FROM sessions WHERE 0;",
            )
            .unwrap();
            locked_tx.send(()).unwrap();
            entered_rx.recv().unwrap();
            std::thread::sleep(Duration::from_millis(350));
            conn.execute_batch("COMMIT;").unwrap();
            drop(conn);
        });
        locked_rx.recv().unwrap();

        let busy_wait_ms = i64::try_from(BUSY_WAIT.as_millis()).unwrap();
        let try_wait_ms = i64::try_from(TRY_READ_WAIT.as_millis()).unwrap();
        let observed = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let observed_cb = observed.clone();
        let mut entered_tx = Some(entered_tx);
        INSPECT_BUSY_TIMEOUT_OBSERVER.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(move |timeout_ms| {
                observed_cb.borrow_mut().push(timeout_ms);
                if timeout_ms >= busy_wait_ms {
                    if let Some(tx) = entered_tx.take() {
                        let _ = tx.send(());
                    }
                }
            }));
        });
        let _reset = ObserverReset;

        let gens = std::collections::BTreeMap::from([("group:1".to_string(), generation)]);
        let try_started = std::time::Instant::now();
        assert!(
            Store::try_live_sessions(&context, gens.clone()).is_err(),
            "bounded-wait under-gate session read must fail closed while an exclusive lock is held"
        );
        assert!(
            try_started.elapsed() < Duration::from_secs(1),
            "try_live_sessions must fail within its short TRY_READ_WAIT budget rather than waiting on BUSY_WAIT"
        );
        let sessions = Store::live_sessions(&context, gens).unwrap();
        assert_eq!(sessions.get("group:1").map(String::as_str), Some("sess-1"));
        assert_eq!(*observed.borrow(), vec![try_wait_ms, busy_wait_ms]);
        holder.join().unwrap();
    }

    #[test]
    fn wal_retry_a12_joint_one_attempt_storage_across_four_paths() {
        struct ObserverReset;
        impl Drop for ObserverReset {
            fn drop(&mut self) {
                INSPECT_BUSY_TIMEOUT_OBSERVER.with(|cell| *cell.borrow_mut() = None);
                INSPECT_PATH_WAIT_OBSERVER.with(|cell| *cell.borrow_mut() = None);
                OBSERVED_WRITER_TIMEOUTS.with(|cell| *cell.borrow_mut() = None);
            }
        }

        let root = std::env::temp_dir().join(format!(
            "her-a12-one-attempt-{}",
            crate::turn_ledger::mint_id("")
        ));
        let fixture = runtime_fixture(
            root,
            &json!({"consoleToken": "fixture-console"}),
            &json!({
                "model": "http://127.0.0.1:2",
                "onebot": "http://127.0.0.1:3",
            }),
        );
        let context = RuntimeContext::from_root(&fixture.0).unwrap();
        let token = "tok-a12-once";
        let generation = crate::social_state::generation(token);
        seed_session(&context, "group:1", "sess-a12", token);
        let db_path = fixture.0.join("data").join(DB);
        assert!(db_path.exists());

        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let lock_ctx = context.clone();
        let holder = std::thread::spawn(move || {
            let conn = open_write_connection(&lock_ctx).unwrap();
            conn.execute_batch(
                "PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE; DELETE FROM sessions WHERE 0;",
            )
            .unwrap();
            locked_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            conn.execute_batch("COMMIT;").unwrap();
        });
        locked_rx.recv().unwrap();

        let busy_seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::<i64>::new()));
        let path_seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::<Duration>::new()));
        let busy_cb = busy_seen.clone();
        let path_cb = path_seen.clone();
        INSPECT_BUSY_TIMEOUT_OBSERVER.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(move |ms| busy_cb.borrow_mut().push(ms)));
        });
        INSPECT_PATH_WAIT_OBSERVER.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(move |wait| path_cb.borrow_mut().push(wait)));
        });
        OBSERVED_WRITER_TIMEOUTS.with(|cell| *cell.borrow_mut() = Some(Vec::new()));
        let _reset = ObserverReset;

        let gens = std::collections::BTreeMap::from([("group:1".to_string(), generation)]);
        assert!(open_wake_ledger_once(&context).is_err());
        assert!(Store::live_sessions_once(&context, gens).is_err());
        assert!(crate::turn_ledger::access::inventory(&context, true).is_err());
        assert!(try_open_existing_ledger_reader(&context).is_err());
        assert!(try_open_existing_ledger_writer(&context).is_err());

        assert!(
            !busy_seen.borrow().is_empty() && busy_seen.borrow().iter().all(|&ms| ms == 0),
            "expected all observed busy timeouts to be 0, got {:?}",
            *busy_seen.borrow()
        );
        assert!(
            !path_seen.borrow().is_empty() && path_seen.borrow().iter().all(Duration::is_zero),
            "expected all observed path waits to be 0, got {:?}",
            *path_seen.borrow()
        );
        OBSERVED_WRITER_TIMEOUTS.with(|cell| {
            assert!(
                cell.borrow().as_ref().is_some_and(Vec::is_empty),
                "blocked writer must never succeed"
            );
        });

        release_tx.send(()).unwrap();
        holder.join().unwrap();

        for suffix in ["", "-wal", "-shm", "-journal"] {
            let _ = std::fs::remove_file(fixture.0.join("data").join(format!("{DB}{suffix}")));
        }
        assert!(!db_path.exists());
        assert!(crate::turn_ledger::access::inventory(&context, true).is_err());
        assert!(try_open_existing_ledger_writer(&context).is_err());
        assert!(
            !db_path.exists(),
            "disappearance of a bound store must never recreate conversations.db"
        );
    }

    #[test]
    fn w2_read_wake_briefing_preserves_mixed_mimic_and_chatonly_generation() {
        let root = std::env::temp_dir().join(format!(
            "her-store-chatonly-mix-{}",
            crate::turn_ledger::mint_id("")
        ));
        let fixture = runtime_fixture(
            root,
            &json!({"consoleToken": "fixture-console"}),
            &json!({
                "model": "http://127.0.0.1:2",
                "onebot": "http://127.0.0.1:3",
            }),
        );
        let context = RuntimeContext::from_root(&fixture.0).unwrap();
        let store = Store::open(&context).unwrap();
        let conv = "group:888";
        let token = "tok-mix";
        let generation = crate::social_state::generation(token);
        seed_session(&context, conv, "sess-mix", token);
        let conn = open_write_connection(&context).unwrap();
        conn.execute(
            "INSERT INTO turns(id,session_id,conversation,profile,state,begun_ms,ended_ms) VALUES('t1','sess-mix',?1,'mimic','completed',1,2)",
            [conv],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO events(session_id,turn_id,kind,payload,created_ms) VALUES('sess-mix','t1','wake_briefing',?1,1)",
            [json!({
                "conversation": conv,
                "generation": 1,
                "persona": "persona-a",
                "installed": {"identity": "h1"},
                "pending": null,
                "recalled": [],
                "fullSeq": 0
            })
            .to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO events(session_id,turn_id,kind,payload,created_ms) VALUES('sess-mix','t1','wake_briefing_confirmed',?1,2)",
            [json!({"recalled":[]}).to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO turns(id,session_id,conversation,profile,state,begun_ms,ended_ms) VALUES('t2','sess-mix',?1,'chatonly','completed',3,4)",
            [conv],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO events(session_id,turn_id,kind,payload,created_ms) VALUES('sess-mix','t2','wake_briefing',?1,3)",
            [json!({
                "chatOnly": true,
                "generation": 2,
                "persona": "persona-b"
            })
            .to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO events(session_id,turn_id,kind,payload,created_ms) VALUES('sess-mix','t2','wake_briefing_confirmed',?1,4)",
            [json!({"recalled":[]}).to_string()],
        )
        .unwrap();
        let rec = store.wake_briefing(conv, &generation).unwrap();
        assert_eq!(rec["generation"], 2);
        assert_eq!(rec["persona"], "persona-b");

        // Also cover generation-0 ChatOnly confirmation continuity without a prior Mimic record.
        let conv0 = "group:889";
        let token0 = "tok-gen0";
        let gen0 = crate::social_state::generation(token0);
        seed_session(&context, conv0, "sess-gen0", token0);
        conn.execute(
            "INSERT INTO turns(id,session_id,conversation,profile,state,begun_ms,ended_ms) VALUES('t0','sess-gen0',?1,'chatonly','completed',1,2)",
            [conv0],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO events(session_id,turn_id,kind,payload,created_ms) VALUES('sess-gen0','t0','wake_briefing',?1,1)",
            [json!({
                "chatOnly": true,
                "generation": 0,
                "persona": "persona-zero"
            })
            .to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO events(session_id,turn_id,kind,payload,created_ms) VALUES('sess-gen0','t0','wake_briefing_confirmed',?1,2)",
            [json!({"recalled":[7], "memoryIncarnation": "inc-old"}).to_string()],
        )
        .unwrap();
        let rec0 = store.wake_briefing(conv0, &gen0).unwrap();
        assert_eq!(rec0["generation"], 0);
        assert_eq!(rec0["persona"], "persona-zero");
        assert_eq!(rec0["confirmedRecalled"], json!([7]));
        assert_eq!(rec0["confirmedIncarnations"]["inc-old"], json!([7]));

        // Pending confirmed hits from an earlier session generation are still discovered after session rotation.
        std::fs::write(fixture.0.join("config/harness-api-key"), "synthetic-key").unwrap();
        let new_token = "tok-gen0-rotated";
        let new_gen = crate::social_state::generation(new_token);
        let req = crate::harness::TurnRequest {
            id: "t-after-sess-rotate".into(),
            conversation: conv0.into(),
            generation: new_gen,
            prompt: "hello".into(),
            media: vec![],
            profile: crate::harness::MIMIC_PROFILE.into(),
            route: crate::harness::ModelRoute::for_conversation(&context, &json!({"ownerQQ":8808,"allow":{"groups":[889]},"harness":{"model":"fake-m"}}), conv0).unwrap(),
            deadline: Duration::from_secs(30),
            tools: crate::harness::Tools::empty(),
            limits: crate::harness::Limits::from_config(&json!({})),
        };
        let hist = store.admit_with_briefing(&req, &mut ChatMessage::user("hello"), None, None).unwrap();
        assert!(
            hist.unapplied_hit_turns.iter().any(|(tid, inc, ids)| tid == "t0" && inc.as_deref() == Some("inc-old") && ids == &[7]),
            "unapplied hits must recover across session rotations: {:?}",
            hist.unapplied_hit_turns
        );
    }
}

#[cfg(test)]
mod wake_plan_tests {
    //! Semantic and work bounds for the session-scoped Wake receipt reader.
    use super::*;

    fn fixture() -> Connection {
        let mut db = Connection::open_in_memory().unwrap();
        let tx = db.transaction().unwrap();
        ensure_schema_in_tx(&tx).unwrap();
        tx.execute_batch(
            "INSERT INTO sessions(id,conversation,generation) VALUES
                ('a','group:42','active'), ('b','group:42','other'), ('c','group:24','active');",
        )
        .unwrap();
        tx.commit().unwrap();
        db
    }

    fn turn(db: &Connection, session: &str, id: &str, state: &str, events: &[(&str, Value)]) {
        db.execute(
            "INSERT INTO turns(id,session_id,conversation,profile,state,begun_ms,ended_ms)
             SELECT ?1,id,conversation,'mimic',?3,1,2 FROM sessions WHERE id=?2",
            params![id, session, state],
        )
        .unwrap();
        for (kind, payload) in events {
            db.execute(
                "INSERT INTO events(session_id,turn_id,kind,payload,created_ms) VALUES(?1,?2,?3,?4,1)",
                params![session, id, kind, payload.to_string()],
            )
            .unwrap();
        }
    }

    fn read(db: &Connection) -> Value {
        Store::read_wake_briefing(db, "group:42", "active").unwrap()
    }

    fn installed(generation: u64, incarnation: &str, ids: &[i64]) -> Value {
        json!({"generation":generation, "installed":{
            "generation":generation, "memoryIncarnation":incarnation, "recalled":ids
        }})
    }

    #[test]
    fn wake_plan_empty_confirmed_turn_preserves_generation_and_cleared_persona() {
        let db = fixture();
        let mut first = installed(0, "original", &[2]);
        first["persona"] = json!("first");
        turn(&db, "a", "first", "completed", &[("wake_briefing", first)]);
        let mut second = installed(1, "original", &[]);
        second["persona"] = Value::Null;
        turn(&db, "a", "second", "failed", &[
            ("wake_briefing", second),
            ("wake_briefing_confirmed", json!({"generation":1,"recalled":[]})),
        ]);
        let restored = read(&db);
        assert_eq!(restored["generation"], 1);
        assert_eq!(restored["persona"], Value::Null);
        assert_eq!(restored["confirmedGeneration"], 1);
        assert_eq!(restored["confirmedRecalled"], json!([]));
        assert!(crate::briefing_delivery::plan(&restored).held.is_empty());
    }

    #[test]
    fn wake_plan_after_a_confirmed_tool_and_failed_turn_keeps_the_new_generation() {
        let db = fixture();
        let mut first = installed(0, "same", &[1]);
        first["persona"] = json!("first");
        turn(&db, "a", "first", "completed", &[("wake_briefing", first)]);
        let mut second = installed(1, "same", &[5]);
        second["persona"] = json!("second");
        turn(
            &db,
            "a",
            "second",
            "failed",
            &[
                ("wake_briefing", second),
                (
                    "wake_briefing_confirmed",
                    json!({"generation":1, "recalled":[5], "memoryIncarnation":"same"}),
                ),
                ("tool_started", json!({})),
            ],
        );
        let restored = read(&db);
        assert_eq!(restored["generation"], 1);
        assert_eq!(restored["persona"], "second");
        let plan = crate::briefing_delivery::plan(&restored);
        assert!(plan.full, "failed history cannot supply the base Briefing");
        assert_eq!(plan.held, [5]);
        assert_eq!(restored["confirmedIncarnations"], json!({"same":[5]}));
    }

    #[test]
    fn wake_plan_orders_confirmations_before_legacy_and_scopes_restore_ids() {
        let db = fixture();
        for session in ["b", "c"] {
            turn(
                &db,
                session,
                session,
                "completed",
                &[
                    ("wake_briefing", installed(1, "new", &[90])),
                    (
                        "wake_briefing_confirmed",
                        json!({"generation":1,"recalled":[91]}),
                    ),
                ],
            );
        }
        turn(
            &db,
            "a",
            "legacy",
            "completed",
            &[
                ("wake_briefing", installed(1, "old", &[8, 9])),
                ("wake_briefing", installed(1, "new", &[9, 2])),
            ],
        );
        turn(
            &db,
            "a",
            "first",
            "completed",
            &[
                ("wake_briefing", installed(0, "old", &[40])),
                (
                    "wake_briefing_confirmed",
                    json!({"recalled":[1,2,1,"3",null],"memoryIncarnation":"old"}),
                ),
                (
                    "wake_briefing",
                    json!({"generation":8,"installed":{"generation":1,"recalled":[41]}}),
                ),
            ],
        );
        turn(
            &db,
            "a",
            "second",
            "completed",
            &[
                ("wake_briefing", installed(1, "new", &[42])),
                (
                    "wake_briefing_confirmed",
                    json!({"generation":1,"recalled":[4,1],"memoryIncarnation":"new"}),
                ),
                ("turn_ended", json!({"reason":"observationSleep"})),
            ],
        );
        turn(
            &db,
            "a",
            "earlier",
            "completed",
            &[(
                "wake_briefing_confirmed",
                json!({"generation":0,"recalled":[43],"memoryIncarnation":"old"}),
            )],
        );
        turn(
            &db,
            "a",
            "with-answer",
            "completed",
            &[
                ("wake_briefing", installed(1, "new", &[7])),
                ("turn_ended", json!({"reason":"observationSleep"})),
                ("assistant", json!({})),
            ],
        );
        turn(
            &db,
            "a",
            "sleep",
            "completed",
            &[
                ("wake_briefing", installed(1, "new", &[44])),
                ("turn_ended", json!({"reason":"observationSleep"})),
            ],
        );
        turn(
            &db,
            "a",
            "failed",
            "failed",
            &[("wake_briefing", installed(1, "new", &[45]))],
        );
        turn(
            &db,
            "a",
            "uninstalled",
            "completed",
            &[("wake_briefing", json!({"generation":7,"installed":null}))],
        );
        let record = read(&db);
        assert_eq!(record["installed"]["recalled"], json!([7]));
        assert_eq!(record["confirmedGeneration"], 1);
        assert_eq!(record["confirmedRecalled"], json!([1, 2, 4, 8, 9, 7]));
        assert_eq!(
            record["confirmedIncarnations"],
            json!({"old":[1,2,8,9],"new":[4,1,9,2,7]})
        );
        let mut held = crate::briefing_delivery::plan(&record).held;
        crate::briefing_delivery::filter_held_for_incarnation(&record, &mut held, Some("new"));
        assert_eq!(held, [7, 1, 2, 4, 9]);
    }

    #[test]
    fn wake_plan_preserves_checkpoint_gap_chatonly_and_generation_fallbacks() {
        let db = fixture();
        let mut base = installed(1, "old", &[1]);
        base["persona"] = json!("first");
        base["fullSeq"] = json!(1);
        base["pending"] = json!({"full":false});
        turn(
            &db,
            "a",
            "base",
            "completed",
            &[
                ("wake_briefing", base),
                (
                    "checkpoint",
                    json!({"through":1,"summary":"fixture","anchors":[]}),
                ),
            ],
        );
        turn(
            &db,
            "a",
            "chat",
            "completed",
            &[
                (
                    "wake_briefing",
                    json!({"chatOnly":1,"generation":2,"persona":"second"}),
                ),
                (
                    "wake_briefing_confirmed",
                    json!({"generation":null,"recalled":[2,3],"memoryIncarnation":"fresh"}),
                ),
            ],
        );
        turn(
            &db,
            "a",
            "no-confirmation",
            "completed",
            &[(
                "wake_briefing",
                json!({"chatOnly":true,"generation":3,"persona":"not-sent"}),
            )],
        );
        let record = read(&db);
        assert_eq!(record["generation"], 2);
        assert_eq!(record["persona"], "second");
        assert_eq!(record["needsBriefing"], true);
        assert_eq!(record["gapThrough"], 1);
        assert!(record["pending"].is_null());
        assert_eq!(record["confirmedRecalled"], json!([2, 3]));
        assert_eq!(record["confirmedIncarnations"], json!({"fresh":[2,3]}));
        assert_eq!(crate::briefing_delivery::plan(&record).held, [2, 3]);
    }

    #[test]
    fn wake_plan_distinguishes_missing_invalid_and_numeric_fields() {
        let db = fixture();
        assert_eq!(
            read(&db),
            crate::briefing_delivery::fresh("group:42", "active")
        );
        turn(
            &db,
            "a",
            "zero",
            "completed",
            &[
                (
                    "wake_briefing",
                    json!({"chatOnly":true,"generation":0,"persona":"initial"}),
                ),
                (
                    "wake_briefing_confirmed",
                    json!({"generation":"0","recalled":[1,"2",null,3.0],"memoryIncarnation":""}),
                ),
            ],
        );
        let zero = read(&db);
        assert_eq!(zero["persona"], "initial");
        assert_eq!(zero["confirmedRecalled"], json!([1]));
        assert!(zero.get("confirmedIncarnations").is_none());
        turn(
            &db,
            "a",
            "typed",
            "completed",
            &[
                (
                    "wake_briefing",
                    json!({"chatOnly":"1","generation":0,"installed":{"generation":0,"recalled":[4]}}),
                ),
                (
                    "wake_briefing_confirmed",
                    json!({"generation":0.5,"recalled":[5,5]}),
                ),
            ],
        );
        turn(
            &db,
            "a",
            "no-generation",
            "completed",
            &[
                (
                    "wake_briefing",
                    json!({"installed":{"generation":null,"recalled":[6]}}),
                ),
                ("wake_briefing_confirmed", json!({"recalled":[7]})),
            ],
        );
        turn(
            &db,
            "a",
            "held",
            "completed",
            &[(
                "wake_briefing",
                json!({"generation":0,"installed":{"generation":null,"recalled":[8]}}),
            )],
        );
        let record = read(&db);
        assert_eq!(record["installed"]["recalled"], json!([8]));
        assert_eq!(record["confirmedRecalled"], json!([1, 5, 7]));
        assert!(record.get("confirmedIncarnations").is_none());
    }

    #[test]
    fn wake_plan_sql_work_scales_with_session_events() {
        use std::cell::Cell;
        thread_local! {
            static TICKS: Cell<u64> = const { Cell::new(0) };
        }
        unsafe extern "C" fn tick(_: *mut std::ffi::c_void) -> std::ffi::c_int {
            TICKS.with(|n| n.set(n.get().saturating_add(1)));
            0
        }
        let work = |n: usize, legacy: bool| {
            let db = fixture();
            let tx = db.unchecked_transaction().unwrap();
            for i in 0..n {
                let mut events = vec![
                    ("user", json!({})),
                    ("wake_briefing", installed(1, "current", &[1])),
                    ("model_attempt_started", json!({})),
                    ("assistant", json!({})),
                    ("wake_briefing", installed(1, "current", &[1, 2])),
                ];
                if !legacy {
                    events.push((
                        "wake_briefing_confirmed",
                        json!({"generation":1,"recalled":[1,2]}),
                    ));
                }
                events.push(("turn_ended", json!({"reason":"completed"})));
                turn(&tx, "a", &format!("t-{i}"), "completed", &events);
            }
            tx.commit().unwrap();
            db.execute_batch("PRAGMA query_only=ON").unwrap();
            TICKS.with(|v| v.set(0));
            // SAFETY: this test owns the connection. The synchronous callback has no
            // data pointer or SQLite access and only updates its thread-local counter.
            unsafe {
                rusqlite::ffi::sqlite3_progress_handler(
                    db.handle(),
                    128,
                    Some(tick),
                    std::ptr::null_mut(),
                );
            }
            let record = read(&db);
            let pending = db.prepare(PENDING_HITS_SQL).unwrap()
                .query_map(["group:42", "current"], |row| row.get::<_, String>(0))
                .unwrap().collect::<rusqlite::Result<Vec<_>>>().unwrap();
            assert_eq!(pending.len(), if legacy { 0 } else { n });
            let ticks = TICKS.with(Cell::get);
            assert_eq!(record["confirmedRecalled"], json!([1, 2]));
            assert!(ticks > 0);
            ticks
        };
        let samples = [false, true].map(|legacy| (work(120, legacy), work(400, legacy)));
        eprintln!(
            "Wake receipt VM callbacks per 128 instructions, modern and legacy [120,400]: {samples:?}"
        );
        for (smaller, larger) in samples {
            // A 3.33x input with a generous allowance for planner constants. The
            // correlated per-turn rescans exceed 10x on the same production schema.
            assert!(
                larger <= 5 * smaller,
                "receipt work grew too quickly: {samples:?}"
            );
        }
    }
}
