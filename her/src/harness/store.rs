//! Selected-runtime conversation facts. Only route labels are persisted.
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
pub(crate) mod verbatim;

pub(crate) const LEDGER_VERSION: i64 = 3;
pub(crate) const SCHEMA_VERSION: i64 = 4;
const BUSY_WAIT: Duration = Duration::from_secs(5);
/// Short bounded wait for read-only checks under `locks/social-v2.lock` and Windows sidecar
/// unlink transients: rides out last-connection WAL auto-checkpoint/unlink without queuing 5s.
const TRY_READ_WAIT: Duration = Duration::from_millis(250);
const STORAGE_ERROR: &str = "harness conversation storage is unavailable";
const UNSUPPORTED_VERSION_ERROR: &str = "unsupported harness conversation database version";

/// One completed turn's replayed facts, in order, and the event sequence of its last fact.
#[derive(Clone, Debug)]
pub(crate) struct Round {
    pub through: i64,
    pub confirmed: bool,
    pub tracked_material: bool,
    pub confirmed_recalled: Vec<i64>,
    pub confirmed_incarnation: Option<String>,
    pub messages: Vec<ChatMessage>,
    /// Typed receipts parallel to the message facts. A reassembly replaces both.
    pub pieces: Vec<Vec<super::history::anchor::Piece>>,
}

/// What an admission replays (`Store::admit`): the newest checkpoint's summary and the completed turns after it.
#[derive(Clone, Debug)]
pub(crate) struct History {
    pub session: String,
    /// The initial `model_attempts.id` opened for this turn admission.
    pub attempt: String,
    /// The summary the session's newest checkpoint carries (`None`: no checkpoint, or one without a summary).
    pub summary: Option<String>,
    pub anchors: Vec<verbatim::read::Anchor>,
    /// The completed turns after that checkpoint, oldest first.
    pub rounds: Vec<Round>,
    /// Turns whose briefing was durably confirmed (`(turn_id, expected_incarnation, recalled_ids)`) without recorded `wake_briefing_hits_applied`.
    pub unapplied_hit_turns: Vec<(String, Option<String>, Vec<i64>)>,
    /// When the session's last turn ended (ms): the idle start of the idle rotation check. `None`: none ended yet.
    pub idle_from: Option<i64>,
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
    let key = record["sid"].as_str().unwrap();
    let generation = record["epoch"].as_str().unwrap();
    let mut conn = open_write_connection(context).unwrap();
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
    tx.commit().unwrap();
}

pub(crate) fn ensure_schema_in_tx(tx: &Transaction<'_>) -> Result<(), String> {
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
    Ok(())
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
    #[cfg_attr(not(windows), allow(unused_variables))] wait: Duration,
) -> Result<std::path::PathBuf, String> {
    #[cfg(unix)]
    let checked = |name: &str, _allow_zero_link: bool| -> Result<std::path::PathBuf, String> {
        let path = context
            .resolve_path(RuntimeArea::Data, name, intent)
            .map_err(|_| STORAGE_ERROR)?;
        // Opening and closing an extra descriptor can release this process's
        // SQLite byte-range locks. Inspect the directory entry instead.
        use std::os::unix::fs::MetadataExt;
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() && meta.nlink() == 1 => Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(path),
            _ => Err(STORAGE_ERROR.into()),
        }
    };
    #[cfg(windows)]
    let checked = |name: &str, allow_zero_link: bool| -> Result<std::path::PathBuf, bool> {
        let path = context
            .resolve_path(RuntimeArea::Data, name, intent)
            .map_err(|_| false)?;
        let file = match crate::guarded_file::open_no_follow_regular(&path, false) {
            Ok(Some(file)) => file,
            Ok(None) => return Ok(path),
            Err(err) => return Err(crate::guarded_file::transient(&err)),
        };
        match crate::guarded_file::file_link_count(&file) {
            Ok(1) => Ok(path),
            Ok(0) => Err(allow_zero_link),
            Err(err) => Err(crate::guarded_file::transient(&err)),
            Ok(_) => Err(false),
        }
    };
    #[cfg(windows)]
    let deadline = std::time::Instant::now()
        + if wait.is_zero() {
            TRY_READ_WAIT
        } else {
            wait.min(Duration::from_millis(500))
        };
    for (name, allow_zero_link) in [
        ("conversations.db-wal", true),
        ("conversations.db-shm", true),
        ("conversations.db-journal", true),
        (DB, false),
    ] {
        #[cfg(unix)]
        {
            let path = checked(name, allow_zero_link)?;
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
                match checked(name, allow_zero_link) {
                    Ok(path) => break path,
                    Err(true) => {
                        if std::time::Instant::now() >= deadline {
                            return Err(STORAGE_ERROR.into());
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(false) => return Err(STORAGE_ERROR.into()),
                }
            };
            if name == DB {
                return Ok(path);
            }
        }
    }
    unreachable!("checked loop always returns on DB")
}

fn open_write_with_wait(context: &RuntimeContext, wait: Duration) -> Result<Connection, String> {
    let path = database_path_with_wait(context, PathIntent::WriteFile, wait)?;
    let mut conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| STORAGE_ERROR)?;
    conn.busy_timeout(wait)
        .map_err(|_| STORAGE_ERROR)?;
    let mode: String = conn
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .map_err(|_| STORAGE_ERROR)?;
    if !mode.eq_ignore_ascii_case("wal") {
        conn.execute_batch("PRAGMA journal_mode=WAL;")
            .map_err(|_| STORAGE_ERROR)?;
    }
    conn.execute_batch("PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;")
        .map_err(|_| STORAGE_ERROR)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| STORAGE_ERROR)?;
    ensure_schema_in_tx(&tx)?;
    let _migrated = crate::turn_ledger::migrate_legacy_in_tx(context, &tx)?;
    tx.commit().map_err(|_| STORAGE_ERROR)?;
    crate::turn_ledger::retire_legacy_files(context);
    Ok(conn)
}

pub(crate) fn open_read_only_if_migrated(
    context: &RuntimeContext,
) -> Result<Option<Connection>, String> {
    open_read_only_if_migrated_with_wait(context, BUSY_WAIT)
}

pub(crate) fn try_open_read_only_if_migrated(
    context: &RuntimeContext,
) -> Result<Option<Connection>, String> {
    open_read_only_if_migrated_with_wait(context, TRY_READ_WAIT)
}

fn open_read_only_if_migrated_with_wait(
    context: &RuntimeContext,
    wait: Duration,
) -> Result<Option<Connection>, String> {
    // Before migration the retained ledger is authoritative, including during restore
    // of a database without the Harness schema. Do not initialize it during inspection.
    let Some((conn, version)) = Store::inspect_read_only(context, wait)? else {
        return Ok(None);
    };
    if version < LEDGER_VERSION {
        return Ok(None);
    }
    let migrated: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='turn_ledger_meta')
             AND EXISTS(SELECT 1 FROM turn_ledger_meta WHERE key='legacy_migrated' AND value='1')",
            [],
            |r| r.get(0),
        )
        .map_err(|_| STORAGE_ERROR.to_string())?;
    if !migrated {
        return Ok(None);
    }
    Ok(Some(conn))
}

#[cfg(test)]
std::thread_local! {
    static INSPECT_BUSY_TIMEOUT_OBSERVER: std::cell::RefCell<Option<Box<dyn FnMut(i64)>>> =
        const { std::cell::RefCell::new(None) };
}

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
        Self::inspect_read_only_with_deadline(context, wait, None)
    }

    fn inspect_read_only_with_deadline(
        context: &RuntimeContext,
        wait: Duration,
        deadline: Option<std::time::Instant>,
    ) -> Result<Option<(Connection, i64)>, String> {
        let path = database_path_with_wait(context, PathIntent::ReadOptionalFile, wait)?;
        if !path.try_exists().map_err(|_| STORAGE_ERROR)? {
            return Ok(None);
        }
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|_| STORAGE_ERROR.to_string())?;
        let busy_wait = match deadline {
            Some(dl) => dl
                .checked_duration_since(std::time::Instant::now())
                .filter(|d| !d.is_zero())
                .ok_or_else(|| "wake briefing read budget expired".to_string())?,
            None => wait,
        };
        conn.busy_timeout(busy_wait)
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
        let inspected = (|| -> Result<i64, String> {
            let version: i64 = conn
                .query_row("PRAGMA user_version", [], |r| r.get(0))
                .map_err(|_| STORAGE_ERROR.to_string())?;
            if !(0..=SCHEMA_VERSION).contains(&version) {
                return Err(UNSUPPORTED_VERSION_ERROR.into());
            }
            if deadline.is_some() && version == 0 {
                let empty: bool = conn
                    .query_row("SELECT NOT EXISTS(SELECT 1 FROM sqlite_schema)", [], |row| row.get(0))
                    .map_err(|_| STORAGE_ERROR.to_string())?;
                if !empty {
                    return Err(UNSUPPORTED_VERSION_ERROR.into());
                }
            }
            Ok(version)
        })();
        if deadline_guard.is_some_and(her_memory::SqlDeadlineGuard::finish) {
            return Err("wake briefing read budget expired".into());
        }
        let version = inspected?;
        if deadline.is_some() && version == 0 {
            return Ok(None);
        }
        Ok(Some((conn, version)))
    }

    fn open_read_only(context: &RuntimeContext, wait: Duration) -> Result<Option<Connection>, String> {
        let Some((conn, version)) = Self::inspect_read_only(context, wait)? else {
            return Ok(None);
        };
        Self::finish_open_read_only(conn, version)
    }

    fn open_read_only_within(
        context: &RuntimeContext,
        deadline: std::time::Instant,
    ) -> Result<Option<Connection>, String> {
        let wait = deadline
            .checked_duration_since(std::time::Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or_else(|| "wake briefing read budget expired".to_string())?;
        let Some((conn, version)) =
            Self::inspect_read_only_with_deadline(context, wait, Some(deadline))?
        else {
            return Ok(None);
        };
        if version == 0 {
            return Ok(None);
        }
        Ok(Some(conn))
    }

    fn finish_open_read_only(conn: Connection, version: i64) -> Result<Option<Connection>, String> {
        if version == 0 {
            let empty: bool = conn
                .query_row("SELECT NOT EXISTS(SELECT 1 FROM sqlite_schema)", [], |row| row.get(0))
                .map_err(|_| STORAGE_ERROR)?;
            if empty {
                return Ok(None);
            }
            return Err(UNSUPPORTED_VERSION_ERROR.into());
        }
        Ok(Some(conn))
    }

    /// Resolve only the session belonging to each currently authorized token generation.
    /// Runs outside `locks/social-v2.lock`, so allow `BUSY_WAIT` for concurrent WAL recovery.
    pub(crate) fn live_sessions(
        context: &RuntimeContext,
        generations: std::collections::BTreeMap<String, String>,
    ) -> Result<std::collections::BTreeMap<String, String>, String> {
        Self::read_sessions(context, generations, BUSY_WAIT)
    }

    /// Short-bounded sibling for callers holding `locks/social-v2.lock`. Uses `TRY_READ_WAIT`
    /// to ride out transient WAL auto-checkpoint/unlink rather than queuing for `BUSY_WAIT`.
    pub(crate) fn try_live_sessions(
        context: &RuntimeContext,
        generations: std::collections::BTreeMap<String, String>,
    ) -> Result<std::collections::BTreeMap<String, String>, String> {
        Self::read_sessions(context, generations, TRY_READ_WAIT)
    }

    fn read_sessions(
        context: &RuntimeContext,
        generations: std::collections::BTreeMap<String, String>,
        wait: Duration,
    ) -> Result<std::collections::BTreeMap<String, String>, String> {
        let mut sessions = std::collections::BTreeMap::new();
        let Some(conn) = Self::open_read_only(context, wait)? else {
            return Ok(sessions);
        };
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
                sessions.insert(key, id);
            }
        }
        Ok(sessions)
    }

    /// Return the newest checkpoint's summary and anchors for `(conversation, generation)` without
    /// creating `conversations.db`, optionally bounded by an absolute `deadline`.
    pub(crate) fn latest_checkpoint_summary_if_present_within(
        context: &RuntimeContext,
        conversation: &str,
        generation: &str,
        deadline: Option<std::time::Instant>,
    ) -> Result<Option<(String, Vec<verbatim::read::Anchor>)>, String> {
        if conversation.is_empty() || generation.is_empty() {
            return Ok(None);
        }
        let conn = match deadline {
            Some(dl) => {
                let Some(c) = Self::open_read_only_within(context, dl)? else {
                    return Ok(None);
                };
                c
            }
            None => {
                let Some(c) = Self::open_read_only(context, TRY_READ_WAIT)? else {
                    return Ok(None);
                };
                c
            }
        };
        let guard = match deadline {
            Some(dl) => Some(
                her_memory::SqlDeadlineGuard::arm(&conn, dl)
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
            let (_through, summary, anchors) = latest_checkpoint(&conn, &session)?;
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
            "SELECT EXISTS(SELECT 1 FROM tool_runs WHERE turn_id=?1 AND state IN ('running','uncertain'))",
            [turn],
            |r| r.get(0),
        )
        .map_err(|_| STORAGE_ERROR.into())
    }

    /// Whether this turn recorded any tool call intent (completed, refused, running or uncertain).
    pub fn has_tool_runs(&self, turn: &str) -> Result<bool, String> {
        let conn = self.conn.lock().map_err(|_| STORAGE_ERROR)?;
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM tool_runs WHERE turn_id=?1)",
            [turn],
            |r| r.get(0),
        )
        .map_err(|_| STORAGE_ERROR.into())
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

    /// Reads the durable wake-briefing state if `harness.db` exists within `deadline`.
    pub(crate) fn wake_briefing_if_present_within(
        context: &RuntimeContext,
        conversation: &str,
        generation: &str,
        deadline: std::time::Instant,
    ) -> Result<Option<Value>, String> {
        let Some(conn) = Self::open_read_only_within(context, deadline)? else {
            return Ok(None);
        };
        let guard = her_memory::SqlDeadlineGuard::arm(&conn, deadline)
            .map_err(|_| "wake briefing read budget expired".to_string())?;
        let res = Self::read_wake_briefing(&conn, conversation, generation);
        if guard.finish() {
            return Err("wake briefing read budget expired".into());
        }
        res.map(Some)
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
        let current: Option<(i64, String, String)> = conn.query_row(
            "SELECT e.seq,e.session_id,e.payload FROM events e JOIN turns t ON e.turn_id=t.id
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
               )
             ORDER BY e.seq DESC LIMIT 1",
            params![conversation, generation], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).optional().map_err(|_| STORAGE_ERROR)?;
        let (mimic_seq, mut record) = match current {
            Some((seq, session, payload)) => {
                let mut record: Value =
                    serde_json::from_str(&payload).map_err(|_| STORAGE_ERROR)?;
                let through = latest_checkpoint(conn, &session)?.0;
                let full_seq = record["fullSeq"].as_i64().unwrap_or(0);
                if full_seq > 0 && through >= full_seq {
                    crate::briefing_delivery::history_gap(&mut record, through);
                }
                (seq, record)
            }
            None => (0, crate::briefing_delivery::fresh(conversation, generation)),
        };
        let latest_chatonly: Option<String> = conn
            .query_row(
                "SELECT e.payload FROM events e
                 JOIN turns t ON e.turn_id=t.id
                 JOIN sessions s ON s.id=e.session_id
                 WHERE s.conversation=?1 AND s.generation=?2 AND e.kind='wake_briefing'
                   AND e.seq>?3
                   AND COALESCE(json_extract(e.payload,'$.chatOnly'),0)=1
                   AND EXISTS(SELECT 1 FROM events c WHERE c.session_id=e.session_id AND c.turn_id=e.turn_id AND c.kind='wake_briefing_confirmed')
                 ORDER BY e.seq DESC LIMIT 1",
                params![conversation, generation, mimic_seq],
                |row| row.get(0),
            )
            .optional()
            .map_err(|_| STORAGE_ERROR)?;
        if let Some(payload) = latest_chatonly {
            if let Ok(val) = serde_json::from_str::<Value>(&payload) {
                let current_gen = record["generation"].as_u64().unwrap_or(0);
                let chat_gen = val["generation"].as_u64().unwrap_or(0);
                if (mimic_seq == 0 && current_gen == 0 && chat_gen == 0) || chat_gen > current_gen {
                    if chat_gen > current_gen {
                        record["generation"] = serde_json::json!(chat_gen);
                    }
                    if let Some(persona) = val["persona"].as_str().filter(|s| !s.is_empty()) {
                        record["persona"] = serde_json::json!(persona);
                    }
                }
            }
        }
        let record_gen = record["generation"].as_u64().unwrap_or(0);
        let mut confirmed_recalled = Vec::<i64>::new();
        let mut confirmed_by_inc = std::collections::BTreeMap::<String, Vec<i64>>::new();
        {
            let mut stmt = conn
                .prepare(
                    "SELECT e.payload,
                            (SELECT w.payload FROM events w
                             WHERE w.session_id=e.session_id AND w.turn_id=e.turn_id AND w.kind='wake_briefing'
                             ORDER BY w.seq DESC LIMIT 1)
                     FROM events e
                     JOIN sessions s ON s.id=e.session_id
                     WHERE s.conversation=?1 AND s.generation=?2 AND e.kind='wake_briefing_confirmed'
                     ORDER BY e.seq ASC",
                )
                .map_err(|_| STORAGE_ERROR)?;
            let rows = stmt
                .query_map(params![conversation, generation], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
                })
                .map_err(|_| STORAGE_ERROR)?;
            for row in rows {
                let (confirmed_raw, wb_raw) = row.map_err(|_| STORAGE_ERROR)?;
                let Ok(confirmed_val) = serde_json::from_str::<Value>(&confirmed_raw) else {
                    continue;
                };
                let ev_gen = confirmed_val["generation"]
                    .as_u64()
                    .or_else(|| {
                        wb_raw.as_deref().and_then(|s| {
                            serde_json::from_str::<Value>(s).ok().and_then(|wb| {
                                wb.pointer("/installed/generation")
                                    .and_then(Value::as_u64)
                                    .or_else(|| wb["generation"].as_u64())
                            })
                        })
                    })
                    .unwrap_or(0);
                if ev_gen != record_gen {
                    continue;
                }
                let ev_inc = confirmed_val["memoryIncarnation"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                if let Some(arr) = confirmed_val["recalled"].as_array() {
                    for id in arr.iter().filter_map(Value::as_i64) {
                        if !confirmed_recalled.contains(&id) {
                            confirmed_recalled.push(id);
                        }
                        if let Some(inc) = &ev_inc {
                            let entry = confirmed_by_inc.entry(inc.clone()).or_default();
                            if !entry.contains(&id) {
                                entry.push(id);
                            }
                        }
                    }
                }
            }
        }
        {
            // Fallback only for legacy completed Mimic turns predating `wake_briefing_confirmed`.
            let mut stmt = conn
                .prepare(
                    "SELECT e.payload FROM events e JOIN turns t ON e.turn_id=t.id
                     JOIN sessions s ON s.id=e.session_id
                     WHERE s.conversation=?1 AND s.generation=?2 AND e.kind='wake_briefing'
                       AND COALESCE(json_extract(e.payload,'$.chatOnly'),0)<>1
                       AND t.state='completed'
                       AND json_extract(e.payload,'$.installed') IS NOT NULL
                       AND NOT EXISTS(SELECT 1 FROM events c WHERE c.session_id=e.session_id AND c.turn_id=e.turn_id AND c.kind='wake_briefing_confirmed')
                       AND NOT (
                           EXISTS(SELECT 1 FROM events te WHERE te.session_id=e.session_id AND te.turn_id=e.turn_id AND te.kind='turn_ended' AND json_extract(te.payload,'$.reason')='observationSleep')
                           AND NOT EXISTS(SELECT 1 FROM events a WHERE a.session_id=e.session_id AND a.turn_id=e.turn_id AND a.kind='assistant')
                       )
                     ORDER BY e.seq ASC",
                )
                .map_err(|_| STORAGE_ERROR)?;
            let rows = stmt
                .query_map(params![conversation, generation], |row| row.get::<_, String>(0))
                .map_err(|_| STORAGE_ERROR)?;
            for row in rows {
                let raw = row.map_err(|_| STORAGE_ERROR)?;
                if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                    if val.pointer("/installed/generation").and_then(Value::as_u64) == Some(record_gen) {
                        let ev_inc = val
                            .pointer("/installed/memoryIncarnation")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        if let Some(arr) = val.pointer("/installed/recalled").and_then(Value::as_array) {
                            for id in arr.iter().filter_map(Value::as_i64) {
                                if !confirmed_recalled.contains(&id) {
                                    confirmed_recalled.push(id);
                                }
                                if let Some(inc) = &ev_inc {
                                    let entry = confirmed_by_inc.entry(inc.clone()).or_default();
                                    if !entry.contains(&id) {
                                        entry.push(id);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        if !confirmed_recalled.is_empty() {
            record["confirmedGeneration"] = serde_json::json!(record_gen);
            record["confirmedRecalled"] = serde_json::json!(confirmed_recalled);
            if !confirmed_by_inc.is_empty() {
                record["confirmedIncarnations"] = serde_json::json!(confirmed_by_inc);
            }
        }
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

    /// Append an updated `wake_briefing` record for `turn` (used when the compaction audit forces `next_generation`).
    pub(super) fn append_wake_briefing(&self, turn: &str, record: &Value) -> Result<(), String> {
        let known = record_credentials(&self.context)?;
        let mut conn = self.conn.lock().map_err(|_| STORAGE_ERROR)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| STORAGE_ERROR)?;
        let session = running_session(&tx, turn)?;
        append(&known, &tx, &session, turn, None, "wake_briefing", record.clone())?;
        tx.commit().map_err(|_| STORAGE_ERROR)?;
        Ok(())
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
        self.admit_with_briefing(request, &request.user_message(), None)
    }

    /// Atomic admission and attempt intent, before the model request is allowed to start. Returns what the turn
    /// replays: the session's newest checkpoint summary, the completed turns after it and its idle start.
    pub(crate) fn admit_with_briefing(&self, request: &TurnRequest, user: &ChatMessage, briefing: Option<Value>) -> Result<History, String> {
        let known = record_credentials(&self.context)?;
        let initial = crate::turn_engine::handover_summary(
            &self.context,
            &request.conversation,
            &request.generation,
        )?.map(|summary| safe_text(&known, &summary));
        let mut conn = self.conn.lock().map_err(|_| STORAGE_ERROR)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| STORAGE_ERROR)?;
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
        let (through, summary, anchors) = latest_checkpoint(&tx, &session)?;
        let summary = if through == 0 { summary.or(initial) } else { summary };
        let idle_from: Option<i64> = tx
            .query_row("SELECT MAX(ended_ms) FROM turns WHERE session_id=?1", [&session], |r| r.get(0))
            .map_err(|_| STORAGE_ERROR)?;
        let attempt = crate::turn_ledger::mint_id("model-attempt-");
        let history = {
            let mut stmt = tx.prepare("SELECT e.seq,e.turn_id,e.kind,e.payload FROM events e JOIN turns t ON e.turn_id=t.id
                WHERE e.session_id=?1 AND e.seq>?2 AND t.state='completed' AND e.kind IN ('user','user_reassembled','assistant','tool_result') ORDER BY e.seq").map_err(|_| STORAGE_ERROR)?;
            let facts = stmt
                .query_map(params![session, through], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                })
                .map_err(|_| STORAGE_ERROR)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| STORAGE_ERROR)?;
            let mut confirmed_stmt = tx
                .prepare("SELECT turn_id, payload FROM events WHERE session_id=?1 AND kind='wake_briefing_confirmed'")
                .map_err(|_| STORAGE_ERROR)?;
            let mut confirmed_turns: std::collections::HashMap<String, (Vec<i64>, Option<String>)> =
                std::collections::HashMap::new();
            for row in confirmed_stmt
                .query_map([&session], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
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
            let mut wb_stmt = tx
                .prepare("SELECT DISTINCT turn_id FROM events WHERE session_id=?1 AND kind='wake_briefing'")
                .map_err(|_| STORAGE_ERROR)?;
            let wb_turns: std::collections::HashSet<String> = wb_stmt
                .query_map([&session], |r| r.get::<_, String>(0))
                .map_err(|_| STORAGE_ERROR)?
                .collect::<Result<_, _>>()
                .map_err(|_| STORAGE_ERROR)?;
            drop(wb_stmt);
            let mut legacy_stmt = tx
                .prepare("SELECT DISTINCT turn_id FROM events WHERE session_id=?1 AND kind='assistant'")
                .map_err(|_| STORAGE_ERROR)?;
            let legacy_confirmed: std::collections::HashSet<String> = legacy_stmt
                .query_map([&session], |r| r.get::<_, String>(0))
                .map_err(|_| STORAGE_ERROR)?
                .collect::<Result<_, _>>()
                .map_err(|_| STORAGE_ERROR)?;
            drop(legacy_stmt);

            let mut conv_confirmed_stmt = tx
                .prepare(
                    "SELECT e.turn_id, e.payload FROM events e
                     JOIN sessions s ON s.id=e.session_id
                     WHERE s.conversation=?1 AND e.turn_id<>?2
                       AND e.kind='wake_briefing_confirmed'
                       AND NOT EXISTS(
                           SELECT 1 FROM events a
                           WHERE a.turn_id=e.turn_id AND a.kind='wake_briefing_hits_applied'
                       )",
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

            // Facts are grouped by turn: one round each, in event order.
            let mut rounds: Vec<(String, Round)> = Vec::new();
            for (seq, turn, kind, payload) in facts {
                let payload: Value = serde_json::from_str(&payload).map_err(|_| STORAGE_ERROR)?;
                let message: ChatMessage = match payload.get("message") {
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
                let pieces = payload.get("historyPieces").map(|v|serde_json::from_value(v.clone()))
                    .transpose().map_err(|_|STORAGE_ERROR)?.unwrap_or_default();
                let (confirmed_recalled, confirmed_incarnation) = confirmed_turns
                    .get(&turn)
                    .map(|(ids, inc)| (ids.clone(), inc.clone()))
                    .unwrap_or_default();
                let confirmed = confirmed_turns.contains_key(&turn) || legacy_confirmed.contains(&turn);
                let tracked_material = confirmed_turns.contains_key(&turn) || wb_turns.contains(&turn);
                match rounds.last_mut() {
                    Some((last, round)) if *last == turn => {
                        round.through = seq;
                        if kind == "user_reassembled" && !round.messages.is_empty() {
                            round.messages[0] = message;
                            round.pieces[0] = pieces;
                        } else {
                            round.messages.push(message);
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
                            pieces: vec![pieces],
                        },
                    )),
                }
            }
            History {
                session: session.clone(),
                attempt: attempt.clone(),
                summary,
                anchors,
                rounds: rounds.into_iter().map(|(_, round)| round).collect(),
                unapplied_hit_turns,
                idle_from,
            }
        };
        let now = crate::parity_clock::now_ms();
        tx.execute("INSERT INTO turns(id,session_id,conversation,profile,state,begun_ms) VALUES(?1,?2,?3,?4,'running',?5)",
            params![request.id, session, request.conversation, request.profile, now]).map_err(|_| STORAGE_ERROR)?;
        // The first attempt goes to the turn's start route (`ModelRoute::start`).
        let route = request.route.routes.get(request.route.start).ok_or(STORAGE_ERROR)?;
        tx.execute("INSERT INTO model_attempts(id,turn_id,model,endpoint,state,begun_ms) VALUES(?1,?2,?3,?4,'running',?5)",
            params![attempt, request.id, safe_text(&known, &route.model), safe_text(&known, &request.route.endpoint), now]).map_err(|_| STORAGE_ERROR)?;
        append(
            &known,
            &tx,
            &session,
            &request.id,
            None,
            "turn_admitted",
            json!({"generation":request.generation,"profile":request.profile,"tools":request.tools.definitions(),"limits":{"maxSteps":request.limits.max_steps,"maxTokens":request.limits.max_tokens,"imageInput":request.limits.image_input,"toolResultChars":request.limits.tool_result_chars}}),
        )?;
        append(
            &known,
            &tx,
            &session,
            &request.id,
            None,
            "user",
            json!({"text":request.prompt,"message":user}),
        )?;
        if let Some(mut record) = briefing {
            // The preceding insert is the canonical user fact. Store the pending briefing receipt
            // durably without prematurely marking it delivered/installed until model confirmation.
            let seq = tx.last_insert_rowid();
            if record["pending"]["full"] == true {
                record["pendingFullSeq"] = json!(seq);
            }
            record["pendingUserSeq"] = json!(seq);
            append(&known, &tx, &session, &request.id, None, "wake_briefing", record)?;
        }
        append(
            &known,
            &tx,
            &session,
            &request.id,
            Some(&attempt),
            "model_attempt_started",
            json!({"model":route.model,"endpoint":request.route.endpoint,"route":route.id}),
        )?;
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
    pub fn next_attempt(&self, request: &TurnRequest, route: usize) -> Result<String, String> {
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
            json!({"model":route.model,"endpoint":request.route.endpoint,"route":route.id}),
        )?;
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

    pub fn tool_result(
        &self,
        turn: &str,
        run: &str,
        message: &ChatMessage,
        outcome: &Value,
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
        let state = if outcome["_meta"]["herDelivery"] == "unknown" {
            "uncertain"
        } else if outcome["isError"] == true {
            "refused"
        } else {
            "completed"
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

    /// Records the running turn's history step (`harness/handover.rs`) in one transaction: a summary that failed
    /// (`checkpoint_failed`: purpose and failure class), then the session's new checkpoint (`checkpoint`: purpose, the
    /// sequence of the last fact it covers and the summary it carries); either may be absent. Later admissions replay
    /// from the newest checkpoint (`admit`); no fact is rewritten.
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
        let known = record_credentials(&self.context)?;
        let result = safe_text(&known, result);
        let mut conn = self.conn.lock().map_err(|_| STORAGE_ERROR)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| STORAGE_ERROR)?;
        let session: String = tx
            .query_row(
                "SELECT session_id FROM turns WHERE id=?1 AND state IN ('running','paused')",
                [turn],
                |r| r.get(0),
            )
            .map_err(|_| STORAGE_ERROR)?;
        end_attempt(&known, &tx, &session, turn, state, assistant)?;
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
        let mut terminal = json!({"state":state,"result":result});
        if let Some(reason) = reason {
            terminal["reason"] = json!(reason);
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
        let same_incarnation = match (
            record["installed"]["memoryIncarnation"].as_str(),
            resolved_incarnation.as_deref(),
        ) {
            (Some(inst_inc), Some(cur_inc)) => inst_inc == cur_inc,
            (None, None) => true,
            _ => false,
        };
        let mut carried: Vec<i64> = if record["installed"].is_object()
            && record["installed"]["generation"] == record["generation"]
            && same_incarnation
        {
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

fn opaque_label(label: &str, prefix: &str) -> String {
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
    for part in message.content.iter_mut() {
        match part {
            ContentPart::Text(text) | ContentPart::ReasoningContent(text) => {
                *text = crate::activity::mask_log_text(text, known);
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
pub(crate) fn assistant_texts(context: &RuntimeContext, conversation: &str, after: (i64, i64)) -> Result<Vec<(i64, i64, String)>, String> {
    let Some(conn) = Store::open_read_only(context, BUSY_WAIT)? else {
        return Ok(Vec::new());
    };
    let mut stmt = conn.prepare("SELECT e.created_ms, e.seq, e.payload FROM events e JOIN turns t ON e.turn_id = t.id
        WHERE t.conversation = ?1 AND t.state = 'completed' AND e.kind = 'assistant'
        AND (e.created_ms > ?2 OR (e.created_ms = ?2 AND e.seq > ?3)) ORDER BY e.created_ms, e.seq")
        .map_err(|_| STORAGE_ERROR)?;
    let rows = stmt.query_map(params![conversation, after.0, after.1], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?)))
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
    let usage =
        serde_json::from_value::<genai::chat::Usage>(raw.get("captured_usage")?.clone()).ok()?;
    let buckets = super::usage::buckets(&usage)?;
    let normalized = crate::pricing::normalize_usage(Some(&buckets));
    let (rates, cost) = crate::pricing::price_usage(&normalized, model, at, prices);
    Some(json!({
        "tokens": normalized.total(),
        "buckets": buckets,
        "cost": cost.total,
        "currency": rates.currency,
        "estimated": rates.estimated,
    }))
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
    let input = response
        .pointer("/captured_usage/prompt_tokens")
        .and_then(Value::as_u64)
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
pub(crate) struct CompletedAttemptRecord {
    pub seq: i64,
    pub attempt_id: String,
    pub conversation: String,
    pub model: String,
    pub route: String,
    pub ended_ms: i64,
    pub usage: Option<genai::chat::Usage>,
}

/// Completed model attempts committed after `after_seq` (`events.seq` of `model_attempt_ended`)
/// that carry a saved response, for startup usage-ledger crash reconciliation. Never creates or
/// migrates `conversations.db`.
pub(crate) fn completed_attempts_after(
    context: &RuntimeContext,
    after_seq: i64,
) -> Result<Vec<CompletedAttemptRecord>, String> {
    let Some(conn) = switch_reader(context)? else {
        return Ok(Vec::new());
    };
    let mut stmt = conn
        .prepare(
            "SELECT e.seq, a.id, s.conversation, a.model, a.ended_ms, a.begun_ms, a.response,
                (SELECT es.payload FROM events es
                 WHERE es.attempt_id = a.id AND es.kind = 'model_attempt_started'
                 ORDER BY es.seq DESC LIMIT 1) AS started_payload
             FROM events e
             JOIN model_attempts a ON a.id = e.attempt_id
             JOIN sessions s ON s.id = e.session_id
             WHERE e.kind = 'model_attempt_ended'
               AND a.state = 'completed'
               AND a.response IS NOT NULL
               AND e.seq > ?1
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
                r.get::<_, Option<i64>>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, Option<String>>(7)?,
            ))
        })
        .map_err(|_| STORAGE_ERROR)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| STORAGE_ERROR)?;
    let mut out = Vec::with_capacity(rows.len());
    for (seq, attempt_id, conversation, model, ended_ms, begun_ms, response_raw, started) in rows {
        let Ok(response) = serde_json::from_str::<Value>(&response_raw) else {
            continue;
        };
        let usage = response
            .get("captured_usage")
            .filter(|v| !v.is_null())
            .and_then(|v| serde_json::from_value::<genai::chat::Usage>(v.clone()).ok());
        let route = attempt_route(model.clone(), started.as_deref().unwrap_or(""));
        out.push(CompletedAttemptRecord {
            seq,
            attempt_id,
            conversation,
            model,
            route,
            ended_ms: ended_ms.unwrap_or(begun_ms),
            usage,
        });
    }
    Ok(out)
}

/// Highest `events.seq` among `model_attempt_ended` events (all events when `attempt_ids` is
/// `None`, or those matching `attempt_ids` when `Some`). Returns `0` when no database exists.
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
                "SELECT COALESCE(MAX(seq), 0) FROM events WHERE kind = 'model_attempt_ended'",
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
                     WHERE kind = 'model_attempt_ended' AND attempt_id IN ({placeholders})"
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
        let hist = store.admit_with_briefing(&req, &ChatMessage::user("hello"), None).unwrap();
        assert!(
            hist.unapplied_hit_turns.iter().any(|(tid, inc, ids)| tid == "t0" && inc.as_deref() == Some("inc-old") && ids == &[7]),
            "unapplied hits must recover across session rotations: {:?}",
            hist.unapplied_hit_turns
        );
    }
}
