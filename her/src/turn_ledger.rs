//! Durable turn ledger consolidated in `data/conversations.db` (SQLite WAL, `synchronous=FULL`,
//! `BEGIN IMMEDIATE`).
//!
//! ## Lock ordering (`CODING_STANDARDS.md`)
//!
//! `conversations.db` `BEGIN IMMEDIATE` is a leaf store transaction. Callers may hold
//! `social-v2.lock` / `config_gate`, `restore-writers.lock`, or `turn_gate` before calling into
//! `turn_ledger`, and `turn_ledger` NEVER acquires `social-v2.lock`, `inbound.db`, `settings.db`,
//! `turn-notice` channels, or OneBot/model HTTP I/O inside a SQLite transaction.

use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::Mutex;

use crate::runtime::{PathIntent, RuntimeArea, RuntimeContext};

pub(crate) mod access;

/// Relative name of the retired legacy JSONL ledger (imported once on v3 upgrade).
pub(crate) const LEGACY_LEDGER_FILE: &str = "turn-ledger.jsonl";
const LEGACY_REPORTED_FILE: &str = "recovery-reported.json";
const STORAGE_ERROR: &str = "turn ledger storage is unavailable";
pub(crate) const REPORTED_MAX: usize = 500;

pub fn now_ms() -> i64 {
    #[cfg(test)]
    if let Some(now) = crate::console::test_clock::now() {
        return now;
    }
    crate::parity_clock::now_ms() as i64
}

fn db_err(error: rusqlite::Error) -> String {
    format!("回合账本数据库错误：{error}")
}

fn open_write(context: &RuntimeContext) -> Result<Connection, String> {
    crate::harness::store::open_write_connection(context)
}

#[cfg(test)]
thread_local! {
    pub(crate) static RESTORE_LIVE_SNAPSHOT_HOOK: std::cell::RefCell<Option<Box<dyn FnMut(&RuntimeContext)>>> =
        const { std::cell::RefCell::new(None) };
    static AFTER_MIGRATION_MISS_HOOK: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        const { std::cell::RefCell::new(None) };
}

fn open_read_only_migrated(context: &RuntimeContext) -> Result<Option<Connection>, String> {
    crate::harness::store::open_read_only_if_migrated(context)
}

fn try_open_read_only_migrated(context: &RuntimeContext) -> Result<Option<Connection>, String> {
    crate::harness::store::try_open_read_only_if_migrated(context)
}

fn next_seq(tx: &Transaction<'_>) -> Result<i64, String> {
    let current: i64 = tx
        .query_row(
            "SELECT CAST(value AS INTEGER) FROM turn_ledger_meta WHERE key='next_seq'",
            [],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_err)?
        .unwrap_or(0);
    let next = current + 1;
    tx.execute(
        "INSERT INTO turn_ledger_meta(key, value) VALUES('next_seq', ?1)
         ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        [next.to_string()],
    )
    .map_err(db_err)?;
    Ok(next)
}

fn bump_min_record_at(tx: &Transaction<'_>, at: i64) -> Result<(), String> {
    let current: Option<i64> = tx
        .query_row(
            "SELECT CAST(value AS INTEGER) FROM turn_ledger_meta WHERE key='min_record_at'",
            [],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_err)?;
    if current.is_none_or(|prev| at < prev) {
        tx.execute(
            "INSERT INTO turn_ledger_meta(key, value) VALUES('min_record_at', ?1)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [at.to_string()],
        )
        .map_err(db_err)?;
    }
    Ok(())
}

/// Apply one legacy JSONL record inside an open `BEGIN IMMEDIATE` transaction.
fn apply_json_record_in_tx(tx: &Transaction<'_>, record: &Value) -> Result<(), String> {
    let kind = record.get("k").and_then(Value::as_str).unwrap_or_default();
    if let Some(t) = record.get("t").and_then(Value::as_i64) {
        bump_min_record_at(tx, t)?;
    }
    let at = record.get("t").and_then(Value::as_i64).unwrap_or(0);
    if kind == "replaced" {
        tx.execute(
            "INSERT INTO turn_ledger_replacements(key, old_session, new_session, reason, at)
             VALUES(?1, ?2, ?3, ?4, ?5)",
            params![
                text(record, "key"),
                text(record, "oldSession"),
                text(record, "newSession"),
                text(record, "reason"),
                at
            ],
        )
        .map_err(db_err)?;
        return Ok(());
    }
    if kind == "reset" {
        let key = text(record, "key");
        let why = record.get("why").and_then(Value::as_str);
        let policy = record.get("policy");
        let mode = record.get("mode").and_then(Value::as_str);
        let _seq = apply_reset_in_tx(tx, at, &key, why, policy, mode)?;
        return Ok(());
    }
    if kind == "held" {
        let key = text(record, "key");
        let events = record
            .get("inbound")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect::<Vec<_>>())
            .unwrap_or_default();
        for event_key in events {
            tx.execute(
                "INSERT INTO turn_ledger_held(conversation, event_key, at) VALUES(?1, ?2, ?3)",
                params![key, event_key, at],
            )
            .map_err(db_err)?;
        }
        return Ok(());
    }
    if kind == "requeued" || ended_hold(record) {
        let key = text(record, "key");
        let events = record
            .get("inbound")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect::<Vec<_>>())
            .unwrap_or_default();
        for event_key in events {
            tx.execute(
                "DELETE FROM turn_ledger_held WHERE conversation=?1 AND event_key=?2",
                params![key, event_key],
            )
            .map_err(db_err)?;
            if ended_hold(record) {
                tx.execute(
                    "INSERT OR REPLACE INTO turn_ledger_ended_holds(conversation, event_key, at)
                     VALUES(?1, ?2, ?3)",
                    params![key, event_key, at],
                )
                .map_err(db_err)?;
            }
        }
        return Ok(());
    }
    let id = text(record, "turn");
    if id.is_empty() {
        return Ok(());
    }
    if kind == "begun" {
        let order = next_seq(tx)?;
        let backend = record
            .get("backend")
            .and_then(Value::as_str)
            .unwrap_or("dsh");
        let reserved2 = i64::from(
            record["mode"]
                .as_str()
                .and_then(crate::config::Mode::parse)
                == Some(crate::config::Mode::Mimic),
        );
        let epoch = text(record, "epoch");
        let epochs = json!([epoch]).to_string();
        let inbound: Vec<String> = record
            .get("inbound")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        let resumed_from = record
            .get("resumedFrom")
            .and_then(Value::as_str)
            .map(str::to_string);
        tx.execute(
            "INSERT OR IGNORE INTO turn_ledger_turns(
                id, begun_order, key, backend, reserved2, reason, epoch, epochs,
                session_id, inbound, begun_at, resumed_from, state
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 'begun')",
            params![
                id,
                order,
                text(record, "key"),
                backend,
                reserved2,
                text(record, "reason"),
                epoch,
                epochs,
                text(record, "sessionId"),
                json!(inbound).to_string(),
                at,
                resumed_from,
            ],
        )
        .map_err(db_err)?;
        return Ok(());
    }
    let Some(state_str) = tx
        .query_row(
            "SELECT state FROM turn_ledger_turns WHERE id=?1",
            [&id],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .map_err(db_err)?
    else {
        return Ok(());
    };
    let state = State::from_label(&state_str).unwrap_or(State::Begun);
    match kind {
        "wake_claim" => {
            let claim = record.get("claim").map(Value::to_string);
            tx.execute(
                "UPDATE turn_ledger_turns SET wake_claim=?2 WHERE id=?1",
                params![id, claim],
            )
            .map_err(db_err)?;
        }
        "budget" => {
            tx.execute(
                "UPDATE turn_ledger_turns SET budget=?2 WHERE id=?1",
                params![id, record.to_string()],
            )
            .map_err(db_err)?;
        }
        "started" => {
            tx.execute(
                "UPDATE turn_ledger_turns SET started_at=?2 WHERE id=?1",
                params![id, at],
            )
            .map_err(db_err)?;
        }
        "session" => {
            tx.execute(
                "UPDATE turn_ledger_turns SET session_id=?2 WHERE id=?1",
                params![id, text(record, "sessionId")],
            )
            .map_err(db_err)?;
        }
        "epoch" => {
            let epoch = text(record, "epoch");
            let epochs_raw: String = tx
                .query_row(
                    "SELECT epochs FROM turn_ledger_turns WHERE id=?1",
                    [&id],
                    |r| r.get(0),
                )
                .map_err(db_err)?;
            let mut epochs: Vec<String> = serde_json::from_str(&epochs_raw).unwrap_or_default();
            epochs.push(epoch.clone());
            tx.execute(
                "UPDATE turn_ledger_turns SET epoch=?2, epochs=?3 WHERE id=?1",
                params![id, epoch, json!(epochs).to_string()],
            )
            .map_err(db_err)?;
        }
        "attempt" => {
            let rpc_id = text(record, "rpcId");
            let session_id = text(record, "sessionId");
            let layers = record.get("layers").map(Value::to_string);
            tx.execute(
                "INSERT INTO turn_ledger_attempts(turn_id, rpc_id, session_id, at, accepted, dsh_turn, layers)
                 VALUES(?1, ?2, ?3, ?4, 0, NULL, ?5)",
                params![id, rpc_id, session_id, at, layers],
            )
            .map_err(db_err)?;
            if !session_id.is_empty() {
                tx.execute(
                    "UPDATE turn_ledger_turns SET session_id=?2 WHERE id=?1",
                    params![id, session_id],
                )
                .map_err(db_err)?;
            }
            if state.is_open() {
                tx.execute(
                    "UPDATE turn_ledger_turns SET state='attempted' WHERE id=?1",
                    [&id],
                )
                .map_err(db_err)?;
            }
        }
        "accepted" => {
            let rpc_id = text(record, "rpcId");
            if let Some(attempt_row) = tx
                .query_row(
                    "SELECT id FROM turn_ledger_attempts WHERE turn_id=?1 AND rpc_id=?2 ORDER BY id DESC LIMIT 1",
                    params![id, rpc_id],
                    |r| r.get::<_, i64>(0),
                )
                .optional()
                .map_err(db_err)?
            {
                tx.execute(
                    "UPDATE turn_ledger_attempts SET accepted=1 WHERE id=?1",
                    [attempt_row],
                )
                .map_err(db_err)?;
            }
            if state.is_open() || state == State::Paused {
                tx.execute(
                    "UPDATE turn_ledger_turns SET state='running' WHERE id=?1",
                    [&id],
                )
                .map_err(db_err)?;
            }
        }
        "dsh_turn" => {
            let rpc_id = text(record, "rpcId");
            let dsh_turn = record.get("dshTurn").and_then(Value::as_i64);
            if let Some(attempt_row) = tx
                .query_row(
                    "SELECT id FROM turn_ledger_attempts WHERE turn_id=?1 AND rpc_id=?2 ORDER BY id DESC LIMIT 1",
                    params![id, rpc_id],
                    |r| r.get::<_, i64>(0),
                )
                .optional()
                .map_err(db_err)?
            {
                tx.execute(
                    "UPDATE turn_ledger_attempts SET dsh_turn=?2 WHERE id=?1",
                    params![attempt_row, dsh_turn],
                )
                .map_err(db_err)?;
            }
        }
        "tools" => {
            let tools = record
                .get("tools")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            tx.execute(
                "UPDATE turn_ledger_turns SET tools=?2 WHERE id=?1",
                params![id, json!(tools).to_string()],
            )
            .map_err(db_err)?;
        }
        "reattach" => {
            tx.execute(
                "UPDATE turn_ledger_turns SET reattaching=1 WHERE id=?1",
                [&id],
            )
            .map_err(db_err)?;
        }
        "applied" => {
            tx.execute(
                "UPDATE turn_ledger_turns SET resolution_applied=1 WHERE id=?1",
                [&id],
            )
            .map_err(db_err)?;
        }
        "pause_notified" => {
            tx.execute(
                "UPDATE turn_ledger_turns SET pause_notified=1, notification_intent=1 WHERE id=?1",
                [&id],
            )
            .map_err(db_err)?;
        }
        "resolution_notified" => {
            tx.execute(
                "UPDATE turn_ledger_turns SET resolution_notified=1 WHERE id=?1",
                [&id],
            )
            .map_err(db_err)?;
        }
        "ended" | "unknown" | "resolved" if state.is_final() => {}
        "ended" => {
            let next_state = outcome_state(
                record
                    .get("outcome")
                    .and_then(Value::as_str)
                    .unwrap_or("failed"),
            )
            .label();
            tx.execute(
                "UPDATE turn_ledger_turns
                 SET state=?2, outcome_reason=?3, ended_at=?4, reattaching=0, pause_reason='', pause_detail=''
                 WHERE id=?1",
                params![id, next_state, text(record, "reason"), at],
            )
            .map_err(db_err)?;
        }
        "unknown" => {
            let notify = i64::from(record.get("notify") == Some(&json!(true)));
            let reason = text(record, "reason");
            let detail = text(record, "detail");
            tx.execute(
                "UPDATE turn_ledger_turns
                 SET state='paused', paused_at=COALESCE(paused_at, ?2),
                     notification_intent=(notification_intent | ?3),
                     pause_reason=?4, last_pause_reason=?4, pause_detail=?5, reattaching=0
                 WHERE id=?1",
                params![id, at, notify, reason, detail],
            )
            .map_err(db_err)?;
        }
        "resolved" => {
            let action = text(record, "action");
            let by_opt = record.get("by").and_then(Value::as_str);
            let by = by_opt.unwrap_or("console");
            let notify = i64::from(by_opt.is_some());
            tx.execute(
                "UPDATE turn_ledger_turns
                 SET state='resolved', resolution=?2, resolution_by=?3,
                     notification_intent=(notification_intent | ?4),
                     ended_at=?5, reattaching=0, pause_reason='', pause_detail=''
                 WHERE id=?1",
                params![id, action, by, notify, at],
            )
            .map_err(db_err)?;
        }
        "verified" => {
            let verdict = text(record, "verdict");
            let detail = text(record, "detail");
            let rpc_id = record
                .get("rpcId")
                .and_then(Value::as_str)
                .map(str::to_string);
            let outcome = record
                .get("outcome")
                .and_then(Value::as_str)
                .map(str::to_string);
            tx.execute(
                "INSERT INTO turn_ledger_notes(turn_id, at, verdict, detail, rpc_id, outcome)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
                params![id, at, verdict, detail, rpc_id, outcome],
            )
            .map_err(db_err)?;
        }
        _ => {}
    }
    Ok(())
}

fn apply_reset_in_tx(
    tx: &Transaction<'_>,
    at: i64,
    key: &str,
    why: Option<&str>,
    policy: Option<&Value>,
    mode: Option<&str>,
) -> Result<i64, String> {
    let seq = next_seq(tx)?;
    tx.execute(
        "INSERT INTO turn_ledger_resets(seq, at, key, why, policy, mode)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
        params![seq, at, key, why, policy.map(Value::to_string), mode],
    )
    .map_err(db_err)?;
    clear_held_on_reset(tx, key, policy, mode)?;
    Ok(seq)
}

fn clear_held_on_reset(
    tx: &Transaction<'_>,
    key: &str,
    policy: Option<&Value>,
    mode: Option<&str>,
) -> Result<(), String> {
    if key == "*" {
        tx.execute("DELETE FROM turn_ledger_held", [])
            .map_err(db_err)?;
    } else if key == POLICY_RESET {
        let mut stmt = tx
            .prepare("SELECT DISTINCT conversation FROM turn_ledger_held")
            .map_err(db_err)?;
        let conversations: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .map_err(db_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(db_err)?;
        for conv in conversations {
            if !policy_reset_allows(policy, mode, &conv) {
                tx.execute("DELETE FROM turn_ledger_held WHERE conversation=?1", [conv])
                    .map_err(db_err)?;
            }
        }
    } else {
        tx.execute("DELETE FROM turn_ledger_held WHERE conversation=?1", [key])
            .map_err(db_err)?;
    }
    Ok(())
}

fn prune_recovery_reported_in_tx(tx: &Transaction<'_>) -> Result<(), String> {
    let count: i64 = tx
        .query_row("SELECT COUNT(*) FROM recovery_reported", [], |r| r.get(0))
        .map_err(db_err)?;
    let excess = count - (REPORTED_MAX as i64);
    if excess > 0 {
        tx.execute(
            "DELETE FROM recovery_reported WHERE rowid IN (
                SELECT rowid FROM recovery_reported ORDER BY reported_ms ASC, rowid ASC LIMIT ?1
             )",
            [excess],
        )
        .map_err(db_err)?;
    }
    Ok(())
}

fn verified_legacy_source(records: &[Value]) -> bool {
    let mut evidence = false;
    for row in records {
        let key = row["key"].as_str().unwrap_or_default();
        let conversation = crate::social_state::canonical_key(key).as_deref() == Some(key);
        let named = |value: &Value| value.as_str().is_some_and(|text| !text.trim().is_empty());
        let valid = match row["k"].as_str() {
            Some("begun") => conversation && named(&row["turn"]),
            Some("reset") => conversation || matches!(key, "*" | POLICY_RESET),
            Some("replaced") => conversation && named(&row["oldSession"]) && named(&row["newSession"]),
            _ if row["k"] == "held" || row["k"] == "requeued" || ended_hold(row) => {
                conversation && row["inbound"].as_array().is_some_and(|events| {
                    !events.is_empty() && events.iter().all(named)
                })
            }
            Some("wake_claim" | "budget" | "started" | "session" | "epoch" | "attempt" | "accepted"
                | "dsh_turn" | "tools" | "reattach" | "applied" | "pause_notified"
                | "resolution_notified" | "ended" | "unknown" | "resolved" | "verified")
                if named(&row["turn"]) => continue,
            _ => false,
        };
        if !valid {
            return false;
        }
        evidence = true;
    }
    evidence
}

fn legacy_for_import(context: &RuntimeContext, required: bool) -> Result<Vec<Value>, String> {
    let scoped;
    let reader = if required {
        scoped = context.without_read_retries();
        &scoped
    } else {
        context
    };
    let records = match reader.read_optional_text(RuntimeArea::Data, LEGACY_LEDGER_FILE)? {
        Some(text) => crate::runtime::parse_evidence_jsonl(&text, LEGACY_LEDGER_FILE, "回合账本行损坏")?,
        None => Vec::new(),
    };
    // A missing file, a torn tail alone or an unrecognized row cannot
    // account for a ledger that was unreadable during an access change.
    if required && !verified_legacy_source(&records) {
        return Err("legacy ledger evidence unavailable".into());
    }
    Ok(records)
}

/// Check before creating a file or enabling WAL on a cold store. The
/// migration transaction repeats the check on the rows it imports.
pub(crate) fn check_cold_ledger(context: &RuntimeContext, version: i64) -> Result<(), String> {
    let context = context.without_read_retries();
    let required = crate::social_state::access::legacy_evidence_required(&context, version)?;
    legacy_for_import(&context, required)?;
    read_legacy_reports(&context)?;
    Ok(())
}

fn read_legacy_reports(context: &RuntimeContext) -> Result<Option<Vec<String>>, String> {
    context.without_read_retries()
        .read_optional_text(RuntimeArea::Data, LEGACY_REPORTED_FILE)
        .map_err(|_| STORAGE_ERROR.to_string())?
        .map(|text| serde_json::from_str(&text).map_err(|_| STORAGE_ERROR.to_string()))
        .transpose()
}

/// One-time idempotent import of `data/turn-ledger.jsonl` and `data/recovery-reported.json` inside
/// `BEGIN IMMEDIATE`. Returns `Ok(true)` if migration ran now (caller removes legacy files after commit).
pub(crate) fn migrate_legacy_in_tx(
    context: &RuntimeContext,
    tx: &Transaction<'_>,
    original_version: i64,
) -> Result<bool, String> {
    let already: Option<String> = tx
        .query_row(
            "SELECT value FROM turn_ledger_meta WHERE key='legacy_migrated'",
            [],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_err)?;
    if already.as_deref() == Some("1") {
        return Ok(false);
    }
    let required = crate::social_state::access::legacy_evidence_required(context, original_version)?;
    for record in &legacy_for_import(context, required)? {
        apply_json_record_in_tx(tx, record)?;
    }
    if let Some(keys) = read_legacy_reports(context)? {
        for (idx, event_key) in keys.into_iter().enumerate() {
            tx.execute(
                "INSERT INTO recovery_reported(event_key, reported_ms) VALUES(?1, ?2)
                 ON CONFLICT(event_key) DO NOTHING",
                params![event_key, (idx as i64) + 1],
            )
            .map_err(db_err)?;
        }
        prune_recovery_reported_in_tx(tx)?;
    }
    tx.execute(
        "INSERT INTO turn_ledger_meta(key, value) VALUES('legacy_migrated', '1')
         ON CONFLICT(key) DO UPDATE SET value='1'",
        [],
    )
    .map_err(db_err)?;
    Ok(true)
}

/// Remove retired legacy files after SQLite migration has committed.
pub(crate) fn retire_legacy_files(context: &RuntimeContext) {
    for name in [LEGACY_LEDGER_FILE, LEGACY_REPORTED_FILE] {
        if let Ok(path) = context.resolve_path(RuntimeArea::Data, name, PathIntent::WriteFile) {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Only a confirmed missing leaf means the legacy source is absent.
/// A migrated ledger still takes precedence over stale legacy paths.
pub(crate) fn ensure_migrated_if_legacy(context: &RuntimeContext) -> Result<(), String> {
    if crate::restore::recovery_pending(context) {
        return Err(crate::restore::RECOVERY_REASON.into());
    }
    let mut found = false;
    let mut invalid = false;
    for name in [LEGACY_LEDGER_FILE, LEGACY_REPORTED_FILE] {
        match context.resolve_path_checked(RuntimeArea::Data, name, PathIntent::ReadFile) {
            Ok(_) => found = true,
            Err(crate::runtime::PathResolutionError::LeafMetadata(error))
                if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => invalid = true,
        }
    }
    if !found && !invalid {
        return Ok(());
    }
    if crate::harness::store::open_revocation_ledger(context)?.is_some() {
        return Ok(());
    }
    if invalid {
        return Err(STORAGE_ERROR.into());
    }
    // Startup holds neither interaction nor social authority. Exclude
    // access publication from the first visible file through migration
    // commit. Take interaction before SQLite, without waiting for either.
    let _interaction = crate::closed_agent::try_lock(context)?
        .ok_or("access change in progress")?;
    if crate::restore::recovery_pending(context) {
        return Err(crate::restore::RECOVERY_REASON.into());
    }
    let _ = crate::harness::store::try_open_write_connection(&context.without_read_retries())?;
    Ok(())
}

enum ReadSource {
    Sqlite(Connection),
    LegacyJsonl(Vec<Value>),
}

/// Open SQLite v3 read-only when migrated, or read legacy `turn-ledger.jsonl`.
/// If `open_read_only_if_migrated` returns `Ok(None)` and `turn-ledger.jsonl` is absent,
/// re-check `open_read_only_if_migrated` once in case migration just committed and retired it.
fn open_read_source(context: &RuntimeContext) -> Result<ReadSource, String> {
    read_source_with(context, open_read_only_migrated)
}

fn read_source_with(
    context: &RuntimeContext,
    mut open_migrated: impl FnMut(&RuntimeContext) -> Result<Option<Connection>, String>,
) -> Result<ReadSource, String> {
    if let Some(conn) = open_migrated(context)? {
        return Ok(ReadSource::Sqlite(conn));
    }
    #[cfg(test)]
    if let Some(mut hook) = AFTER_MIGRATION_MISS_HOOK.with(|h| h.borrow_mut().take()) {
        hook();
    }
    if let Some(text) = context
        .read_optional_text(RuntimeArea::Data, LEGACY_LEDGER_FILE)
        .map_err(str::to_string)?
    {
        let records =
            crate::runtime::parse_evidence_jsonl(&text, LEGACY_LEDGER_FILE, "回合账本行损坏")?;
        return Ok(ReadSource::LegacyJsonl(records));
    }
    if let Some(conn) = open_migrated(context)? {
        return Ok(ReadSource::Sqlite(conn));
    }
    Ok(ReadSource::LegacyJsonl(Vec::new()))
}

fn load_turns_from_conn(conn: &Connection, filter_sql: Option<(&str, &dyn rusqlite::ToSql)>) -> Result<Vec<Turn>, String> {
    let sql = match filter_sql {
        Some((where_clause, _)) => format!(
            "SELECT id, key, backend, reserved2, reason, wake_claim, budget, epoch, epochs,
                    session_id, inbound, begun_at, started_at, resumed_from, tools, state,
                    outcome_reason, pause_reason, pause_detail, paused_at, last_pause_reason,
                    pause_notified, resolution_notified, notification_intent, resolution,
                    resolution_by, resolution_applied, ended_at, reattaching, begun_order
             FROM turn_ledger_turns WHERE {where_clause} ORDER BY begun_order ASC"
        ),
        None => "SELECT id, key, backend, reserved2, reason, wake_claim, budget, epoch, epochs,
                    session_id, inbound, begun_at, started_at, resumed_from, tools, state,
                    outcome_reason, pause_reason, pause_detail, paused_at, last_pause_reason,
                    pause_notified, resolution_notified, notification_intent, resolution,
                    resolution_by, resolution_applied, ended_at, reattaching, begun_order
             FROM turn_ledger_turns ORDER BY begun_order ASC".to_string(),
    };
    let mut stmt = conn.prepare(&sql).map_err(db_err)?;
    let mut map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<Turn> {
        let wake_raw: Option<String> = r.get(5)?;
        let budget_raw: Option<String> = r.get(6)?;
        let epochs_raw: String = r.get(8)?;
        let inbound_raw: String = r.get(10)?;
        let tools_raw: String = r.get(14)?;
        let state_raw: String = r.get(15)?;
        Ok(Turn {
            id: r.get(0)?,
            key: r.get(1)?,
            backend: r.get(2)?,
            reserved2: r.get::<_, i64>(3)? != 0,
            reason: r.get(4)?,
            wake_claim: wake_raw.and_then(|s| serde_json::from_str(&s).ok()),
            budget: budget_raw.and_then(|s| serde_json::from_str(&s).ok()),
            epoch: r.get(7)?,
            epochs: serde_json::from_str(&epochs_raw).unwrap_or_default(),
            session_id: r.get(9)?,
            inbound: serde_json::from_str(&inbound_raw).unwrap_or_default(),
            begun_at: r.get(11)?,
            started_at: r.get(12)?,
            resumed_from: r.get(13)?,
            attempts: Vec::new(),
            tools: serde_json::from_str(&tools_raw).unwrap_or_default(),
            state: State::from_label(&state_raw).unwrap_or(State::Failed),
            outcome_reason: r.get(16)?,
            pause_reason: r.get(17)?,
            pause_detail: r.get(18)?,
            paused_at: r.get(19)?,
            last_pause_reason: r.get(20)?,
            pause_notified: r.get::<_, i64>(21)? != 0,
            resolution_notified: r.get::<_, i64>(22)? != 0,
            notification_intent: r.get::<_, i64>(23)? != 0,
            resolution: r.get(24)?,
            resolution_by: r.get(25)?,
            resolution_applied: r.get::<_, i64>(26)? != 0,
            ended_at: r.get(27)?,
            reattaching: r.get::<_, i64>(28)? != 0,
            notes: Vec::new(),
            begun_order: r.get(29)?,
        })
    };
    let mut turns = match filter_sql {
        Some((_, param)) => stmt
            .query_map([param], &mut map_row)
            .map_err(db_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(db_err)?,
        None => stmt
            .query_map([], &mut map_row)
            .map_err(db_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(db_err)?,
    };
    if turns.is_empty() {
        return Ok(turns);
    }
    let mut index_by_id = std::collections::HashMap::with_capacity(turns.len());
    for (idx, turn) in turns.iter().enumerate() {
        index_by_id.insert(turn.id.clone(), idx);
    }
    let single_id = filter_sql.and_then(|(w, _)| (w == "id=?1").then(|| turns[0].id.clone()));
    if let Some(tid) = single_id.as_deref() {
        let mut stmt = conn
            .prepare(
                "SELECT rpc_id, session_id, at, accepted, dsh_turn, layers
                 FROM turn_ledger_attempts WHERE turn_id=?1 ORDER BY id ASC",
            )
            .map_err(db_err)?;
        turns[0].attempts = stmt
            .query_map([tid], |r| {
                let layers_raw: Option<String> = r.get(5)?;
                Ok(Attempt {
                    rpc_id: r.get(0)?,
                    session_id: r.get(1)?,
                    at: r.get(2)?,
                    accepted: r.get::<_, i64>(3)? != 0,
                    dsh_turn: r.get(4)?,
                    layers: layers_raw.and_then(|s| serde_json::from_str(&s).ok()),
                })
            })
            .map_err(db_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(db_err)?;
        let mut stmt = conn
            .prepare(
                "SELECT at, verdict, detail, rpc_id, outcome
                 FROM turn_ledger_notes WHERE turn_id=?1 ORDER BY id ASC",
            )
            .map_err(db_err)?;
        turns[0].notes = stmt
            .query_map([tid], |r| {
                let at: i64 = r.get(0)?;
                let verdict: String = r.get(1)?;
                let detail: String = r.get(2)?;
                let rpc_id: Option<String> = r.get(3)?;
                let outcome: Option<String> = r.get(4)?;
                let mut note = json!({"at": at, "verdict": verdict, "detail": detail});
                if let Some(rpc_id) = rpc_id {
                    note["rpcId"] = json!(rpc_id);
                }
                if let Some(outcome) = outcome {
                    note["outcome"] = json!(outcome);
                }
                Ok(note)
            })
            .map_err(db_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(db_err)?;
    } else {
        let mut stmt = conn
            .prepare(
                "SELECT turn_id, rpc_id, session_id, at, accepted, dsh_turn, layers
                 FROM turn_ledger_attempts ORDER BY id ASC",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |r| {
                let layers_raw: Option<String> = r.get(6)?;
                Ok((
                    r.get::<_, String>(0)?,
                    Attempt {
                        rpc_id: r.get(1)?,
                        session_id: r.get(2)?,
                        at: r.get(3)?,
                        accepted: r.get::<_, i64>(4)? != 0,
                        dsh_turn: r.get(5)?,
                        layers: layers_raw.and_then(|s| serde_json::from_str(&s).ok()),
                    },
                ))
            })
            .map_err(db_err)?;
        for row in rows {
            let (tid, attempt) = row.map_err(db_err)?;
            if let Some(&idx) = index_by_id.get(&tid) {
                turns[idx].attempts.push(attempt);
            }
        }
        let mut stmt = conn
            .prepare(
                "SELECT turn_id, at, verdict, detail, rpc_id, outcome
                 FROM turn_ledger_notes ORDER BY id ASC",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |r| {
                let tid: String = r.get(0)?;
                let at: i64 = r.get(1)?;
                let verdict: String = r.get(2)?;
                let detail: String = r.get(3)?;
                let rpc_id: Option<String> = r.get(4)?;
                let outcome: Option<String> = r.get(5)?;
                let mut note = json!({"at": at, "verdict": verdict, "detail": detail});
                if let Some(rpc_id) = rpc_id {
                    note["rpcId"] = json!(rpc_id);
                }
                if let Some(outcome) = outcome {
                    note["outcome"] = json!(outcome);
                }
                Ok((tid, note))
            })
            .map_err(db_err)?;
        for row in rows {
            let (tid, note) = row.map_err(db_err)?;
            if let Some(&idx) = index_by_id.get(&tid) {
                turns[idx].notes.push(note);
            }
        }
    }
    Ok(turns)
}

fn load_replacements_from_conn(conn: &Connection) -> Result<Vec<Replacement>, String> {
    let mut stmt = conn
        .prepare("SELECT key, old_session, new_session, reason, at FROM turn_ledger_replacements ORDER BY id ASC")
        .map_err(db_err)?;
    let rows = stmt
        .query_map([], |r| {
            Ok(Replacement {
                key: r.get(0)?,
                old_session: r.get(1)?,
                new_session: r.get(2)?,
                reason: r.get(3)?,
                at: r.get(4)?,
            })
        })
        .map_err(db_err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(db_err)?;
    Ok(rows)
}

pub(crate) fn read_turns(context: &RuntimeContext) -> Result<Vec<Turn>, String> {
    load_turns(open_read_source(context)?)
}

pub(crate) struct RevocationReadError {
    pub(crate) message: String,
    pub(crate) requires_existing_ledger: bool,
}

pub(crate) fn read_turns_for_revocation(
    context: &RuntimeContext,
) -> Result<Vec<Turn>, RevocationReadError> {
    // Only a verified migration miss permits the legacy source. Remember
    // an uncertain SQLite open or a failed read from a migrated database.
    let mut requires_existing_ledger = false;
    let source = read_source_with(context, |ctx| {
        let opened = crate::harness::store::open_revocation_ledger(ctx);
        requires_existing_ledger = !matches!(&opened, Ok(None));
        opened
    });
    source.and_then(load_turns).map_err(|message| RevocationReadError {
        message,
        requires_existing_ledger,
    })
}

fn wake_source(context: &RuntimeContext) -> Result<ReadSource, String> {
    read_source_with(&context.without_read_retries(), crate::harness::store::open_wake_ledger_once)
}

pub(crate) fn read_turns_for_wake(context: &RuntimeContext) -> Result<Vec<Turn>, String> {
    load_turns(wake_source(context)?)
}

fn load_turns(source: ReadSource) -> Result<Vec<Turn>, String> {
    match source {
        ReadSource::Sqlite(conn) => load_turns_from_conn(&conn, None),
        ReadSource::LegacyJsonl(records) => Ok(fold(&records).0),
    }
}

pub(crate) fn read_turn(context: &RuntimeContext, id: &str) -> Result<Option<Turn>, String> {
    match open_read_source(context)? {
        ReadSource::Sqlite(conn) => Ok(load_turns_from_conn(&conn, Some(("id=?1", &id)))?.into_iter().next()),
        ReadSource::LegacyJsonl(records) => Ok(fold(&records).0.into_iter().find(|t| t.id == id)),
    }
}

pub(crate) fn read_turns_and_replacements(
    context: &RuntimeContext,
) -> Result<(Vec<Turn>, Vec<Replacement>), String> {
    match open_read_source(context)? {
        ReadSource::Sqlite(conn) => Ok((load_turns_from_conn(&conn, None)?, load_replacements_from_conn(&conn)?)),
        ReadSource::LegacyJsonl(records) => Ok(fold(&records)),
    }
}

/// Read distinct recent conversations and one page of turns for `/api/inspector/conversations`
/// strictly read-only (`SQLITE_OPEN_READ_ONLY | NOFOLLOW` when migrated, else legacy JSONL fallback).
pub(crate) fn inspector_conversations_and_page(
    context: &RuntimeContext,
    max_conversations: usize,
    conversation: Option<&str>,
    before: Option<&str>,
    limit: usize,
) -> Result<(Vec<String>, Vec<Turn>, bool), (u16, String)> {
    let unavailable = || (503, "turn ledger is unavailable".to_string());
    let records = match open_read_source(context).map_err(|_| unavailable())? {
        ReadSource::Sqlite(conn) => {
        let mut stmt = conn
            .prepare(
                "SELECT key FROM (
                    SELECT key, MAX(begun_order) AS last_seq
                    FROM turn_ledger_turns
                    GROUP BY key
                    ORDER BY last_seq DESC
                    LIMIT ?1
                 ) ORDER BY key ASC",
            )
            .map_err(|_| unavailable())?;
        let keys: Vec<String> = stmt
            .query_map([max_conversations as i64], |r| r.get(0))
            .map_err(|_| unavailable())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| unavailable())?;
        let Some(conv) = conversation else {
            return Ok((keys, Vec::new(), false));
        };
        let anchor_order: Option<i64> = if let Some(before_id) = before {
            let order = conn
                .query_row(
                    "SELECT begun_order FROM turn_ledger_turns WHERE id=?1 AND key=?2",
                    params![before_id, conv],
                    |r| r.get::<_, i64>(0),
                )
                .optional()
                .map_err(|_| unavailable())?;
            let Some(order) = order else {
                return Err((400, "before must identify a turn in this conversation".to_string()));
            };
            Some(order)
        } else {
            None
        };
        let fetch = (limit + 1) as i64;
        let sql = if anchor_order.is_some() {
            "SELECT id, key, backend, reserved2, reason, wake_claim, budget, epoch, epochs,
                    session_id, inbound, begun_at, started_at, resumed_from, tools, state,
                    outcome_reason, pause_reason, pause_detail, paused_at, last_pause_reason,
                    pause_notified, resolution_notified, notification_intent, resolution,
                    resolution_by, resolution_applied, ended_at, reattaching, begun_order
             FROM turn_ledger_turns
             WHERE key=?1 AND begun_order < ?2
             ORDER BY begun_order DESC LIMIT ?3"
        } else {
            "SELECT id, key, backend, reserved2, reason, wake_claim, budget, epoch, epochs,
                    session_id, inbound, begun_at, started_at, resumed_from, tools, state,
                    outcome_reason, pause_reason, pause_detail, paused_at, last_pause_reason,
                    pause_notified, resolution_notified, notification_intent, resolution,
                    resolution_by, resolution_applied, ended_at, reattaching, begun_order
             FROM turn_ledger_turns
             WHERE key=?1
             ORDER BY begun_order DESC LIMIT ?2"
        };
        let mut stmt = conn.prepare(sql).map_err(|_| unavailable())?;
        let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<Turn> {
            let wake_raw: Option<String> = r.get(5)?;
            let budget_raw: Option<String> = r.get(6)?;
            let epochs_raw: String = r.get(8)?;
            let inbound_raw: String = r.get(10)?;
            let tools_raw: String = r.get(14)?;
            let state_raw: String = r.get(15)?;
            Ok(Turn {
                id: r.get(0)?,
                key: r.get(1)?,
                backend: r.get(2)?,
                reserved2: r.get::<_, i64>(3)? != 0,
                reason: r.get(4)?,
                wake_claim: wake_raw.and_then(|s| serde_json::from_str(&s).ok()),
                budget: budget_raw.and_then(|s| serde_json::from_str(&s).ok()),
                epoch: r.get(7)?,
                epochs: serde_json::from_str(&epochs_raw).unwrap_or_default(),
                session_id: r.get(9)?,
                inbound: serde_json::from_str(&inbound_raw).unwrap_or_default(),
                begun_at: r.get(11)?,
                started_at: r.get(12)?,
                resumed_from: r.get(13)?,
                attempts: Vec::new(),
                tools: serde_json::from_str(&tools_raw).unwrap_or_default(),
                state: State::from_label(&state_raw).unwrap_or(State::Failed),
                outcome_reason: r.get(16)?,
                pause_reason: r.get(17)?,
                pause_detail: r.get(18)?,
                paused_at: r.get(19)?,
                last_pause_reason: r.get(20)?,
                pause_notified: r.get::<_, i64>(21)? != 0,
                resolution_notified: r.get::<_, i64>(22)? != 0,
                notification_intent: r.get::<_, i64>(23)? != 0,
                resolution: r.get(24)?,
                resolution_by: r.get(25)?,
                resolution_applied: r.get::<_, i64>(26)? != 0,
                ended_at: r.get(27)?,
                reattaching: r.get::<_, i64>(28)? != 0,
                notes: Vec::new(),
                begun_order: r.get(29)?,
            })
        };
        let mut rows = if let Some(anchor) = anchor_order {
            stmt.query_map(params![conv, anchor, fetch], map_row)
                .map_err(|_| unavailable())?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| unavailable())?
        } else {
            stmt.query_map(params![conv, fetch], map_row)
                .map_err(|_| unavailable())?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| unavailable())?
        };
        let has_more = rows.len() > limit;
        rows.truncate(limit);
        return Ok((keys, rows, has_more));
        }
        ReadSource::LegacyJsonl(records) => records,
    };

    // Legacy unmigrated fallback (read-only)
    let turns = fold(&records).0;
    let mut seen = HashSet::new();
    let mut keys = Vec::new();
    let mut matching = Vec::new();
    for (index, turn) in turns.iter().enumerate().rev() {
        if seen.insert(turn.key.clone()) && keys.len() < max_conversations {
            keys.push(turn.key.clone());
        }
        if conversation == Some(turn.key.as_str()) {
            matching.push(index);
        }
    }
    keys.sort_unstable();
    let Some(_) = conversation else {
        return Ok((keys, Vec::new(), false));
    };
    let start = if let Some(before_id) = before {
        let Some(pos) = matching.iter().position(|&idx| turns[idx].id == before_id) else {
            return Err((400, "before must identify a turn in this conversation".to_string()));
        };
        pos + 1
    } else {
        0
    };
    let remaining = &matching[start..];
    let has_more = remaining.len() > limit;
    let page = remaining.iter().take(limit).map(|&i| turns[i].clone()).collect();
    Ok((keys, page, has_more))
}

pub(crate) fn is_idle(context: &RuntimeContext) -> Result<bool, String> {
    match open_read_source(context)? {
        ReadSource::Sqlite(conn) => {
            let busy: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM turn_ledger_turns
                     WHERE state IN ('begun','attempted','running','paused')
                        OR (reattaching=1 AND state NOT IN ('completed','failed','cancelled','abandoned','resumed','resolved')))",
                    [],
                    |r| r.get(0),
                )
                .map_err(db_err)?;
            Ok(!busy)
        }
        ReadSource::LegacyJsonl(records) => {
            let (turns, _) = fold(&records);
            Ok(!turns.iter().any(|turn| {
                turn.state.is_open()
                    || turn.state == State::Paused
                    || (turn.reattaching && !turn.state.is_final())
            }))
        }
    }
}

#[cfg(test)]
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ResetRecord {
    pub at: i64,
    pub key: String,
    pub why: Option<String>,
    pub policy: Option<Value>,
    pub mode: Option<String>,
}

fn apply_json_record(context: &RuntimeContext, record: &Value) -> Result<(), String> {
    write_record(open_write(context)?, record)
}

fn write_record(mut conn: Connection, record: &Value) -> Result<(), String> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_err)?;
    apply_json_record_in_tx(&tx, record)?;
    tx.commit().map_err(db_err)?;
    Ok(())
}

pub(crate) fn insert_restored_turn(
    context: &RuntimeContext,
    id: &str,
    key: &str,
    epoch: &str,
    begun_at: i64,
    reason: &str,
) -> Result<(), String> {
    let mut conn = open_write(context)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_err)?;
    let exists: bool = tx
        .query_row("SELECT EXISTS(SELECT 1 FROM turn_ledger_turns WHERE id=?1)", [id], |r| r.get(0))
        .map_err(db_err)?;
    if !exists {
        apply_json_record_in_tx(
            &tx,
            &json!({
                "k": "begun", "turn": id, "key": key, "backend": "harness",
                "reason": reason, "epoch": epoch, "t": begun_at, "inbound": []
            }),
        )?;
    }
    tx.commit().map_err(db_err)?;
    Ok(())
}

#[cfg(test)]
pub(crate) fn read_resets(context: &RuntimeContext) -> Result<Vec<ResetRecord>, String> {
    match open_read_source(context)? {
        ReadSource::Sqlite(conn) => {
            let mut stmt = conn
                .prepare("SELECT at, key, why, policy, mode FROM turn_ledger_resets ORDER BY seq ASC")
                .map_err(db_err)?;
            let rows = stmt
                .query_map([], |r| {
                    let policy_raw: Option<String> = r.get(3)?;
                    Ok(ResetRecord {
                        at: r.get(0)?,
                        key: r.get(1)?,
                        why: r.get(2)?,
                        policy: policy_raw.and_then(|s| serde_json::from_str(&s).ok()),
                        mode: r.get(4)?,
                    })
                })
                .map_err(db_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_err)?;
            Ok(rows)
        }
        ReadSource::LegacyJsonl(records) => Ok(records
            .into_iter()
            .filter(|r| r.get("k").and_then(Value::as_str) == Some("reset"))
            .map(|r| ResetRecord {
                at: r.get("t").and_then(Value::as_i64).unwrap_or(0),
                key: r.get("key").and_then(Value::as_str).unwrap_or_default().to_string(),
                why: r.get("why").and_then(Value::as_str).map(str::to_string),
                policy: r.get("policy").cloned(),
                mode: r.get("mode").and_then(Value::as_str).map(str::to_string),
            })
            .collect()),
    }
}

pub(crate) fn open_turn_for_epoch_since_reset(
    context: &RuntimeContext,
    key: &str,
    epoch: &str,
) -> Result<Option<String>, String> {
    let records = match open_read_source(context)? {
        ReadSource::Sqlite(conn) => {
        let mut stmt = conn
            .prepare(
                "SELECT seq, key, policy, mode FROM turn_ledger_resets
                 WHERE key=?1 OR key='*' OR key=?2
                 ORDER BY seq DESC",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map(params![key, POLICY_RESET], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            })
            .map_err(db_err)?;
        let mut after_seq = 0i64;
        for row in rows {
            let (seq, r_key, policy_raw, mode) = row.map_err(db_err)?;
            let policy = policy_raw.and_then(|s| serde_json::from_str::<Value>(&s).ok());
            if is_reset_match(&r_key, policy.as_ref(), mode.as_deref(), key) {
                after_seq = seq;
                break;
            }
        }
        let turns = load_turns_from_conn(&conn, Some(("begun_order > ?1", &after_seq)))?;
        return Ok(turns
            .iter()
            .rev()
            .find(|t| t.key == key && t.state.is_open() && t.epochs.iter().any(|e| e == epoch))
            .map(|t| t.id.clone()));
        }
        ReadSource::LegacyJsonl(records) => records,
    };
    let after_reset = records.iter().rposition(|r| is_reset_of(r, key)).map_or(0, |i| i + 1);
    let (turns, _) = fold(&records[after_reset..]);
    Ok(turns
        .iter()
        .rev()
        .find(|t| t.key == key && t.state.is_open() && t.epochs.iter().any(|e| e == epoch))
        .map(|t| t.id.clone()))
}

/// Session resets hold the social gate until the durable fence and token change agree.
/// Fail before changing the token if either the schema check or the write would block.
pub fn record_reset(context: &RuntimeContext, key: &str, why: Option<&str>) -> Result<(), String> {
    let mut record = json!({"k": "reset", "t": now_ms(), "key": key});
    if let Some(why) = why {
        record["why"] = json!(why);
    }
    write_record(crate::harness::store::try_open_write_connection(context)?, &record)
}

/// Return this reset's committed ledger sequence so later cleanup can exclude new turns.
pub(crate) fn record_session_reset(
    context: &RuntimeContext,
    key: &str,
    floor: i64,
    clear: Option<(&str, &[String])>,
) -> Result<i64, String> {
    let mut conn = crate::harness::store::try_open_write_connection(context)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_err)?;
    let at = now_ms();
    bump_min_record_at(&tx, at)?;
    let reset_seq = apply_reset_in_tx(&tx, at, key, None, None, None)?;
    crate::harness::store::verbatim::reset_in_tx(&tx, key, floor, clear).map_err(db_err)?;
    tx.commit().map_err(db_err)?;
    Ok(reset_seq)
}

#[cfg(test)]
thread_local! {
    pub(crate) static ROLL_BACK_RESET: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(crate) static LOSE_RESET_ACK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(crate) static FAIL_RESET_PROOF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct GlobalResetSnapshot {
    pub latest: Option<(i64, String)>,
    pub max_seq: i64,
    pub had_ledger: bool,
}

impl GlobalResetSnapshot {
    // A first write can initialize the ledger and then roll back the reset.
    // Disappearance of an already initialized ledger cannot prove rollback.
    pub(crate) fn still_matches(&self, current: &Self) -> bool {
        (!self.had_ledger || current.had_ledger)
            && self.latest == current.latest
            && self.max_seq == current.max_seq
    }
}

pub(crate) fn record_global_reset(
    context: &RuntimeContext,
    floors: &std::collections::BTreeMap<String, i64>,
    reset_epoch: &str,
    prior: &GlobalResetSnapshot,
) -> Result<i64, String> {
    let mut conn = crate::harness::store::try_open_write_connection(context)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_err)?;
    if !prior.still_matches(&global_reset_snapshot_in_tx(&tx)?) {
        return Err(STORAGE_ERROR.into());
    }
    let at = now_ms();
    bump_min_record_at(&tx, at)?;
    let end_reason = "socialV2-reset";
    let reset_seq = apply_reset_in_tx(&tx, at, "*", Some(end_reason), None, None)?;
    let mut open_stmt = tx
        .prepare(
            "SELECT id FROM turn_ledger_turns
             WHERE begun_order < ?1 AND state IN ('begun', 'attempted', 'running', 'paused')",
        )
        .map_err(db_err)?;
    let open_ids: Vec<String> = open_stmt
        .query_map([reset_seq], |r| r.get(0))
        .map_err(db_err)?
        .collect::<Result<_, _>>()
        .map_err(db_err)?;
    drop(open_stmt);
    for id in open_ids {
        apply_json_record_in_tx(
            &tx,
            &json!({"k": "ended", "turn": id, "t": at, "outcome": "cancelled", "reason": end_reason}),
        )?;
    }
    for (meta_key, meta_val) in [
        ("last_global_reset_epoch", reset_epoch.to_string()),
        ("last_global_reset_seq", reset_seq.to_string()),
    ] {
        tx.execute(
            "INSERT INTO turn_ledger_meta(key, value) VALUES(?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![meta_key, meta_val],
        )
        .map_err(db_err)?;
    }
    crate::harness::store::verbatim::global_reset_in_tx(&tx, floors).map_err(db_err)?;
    #[cfg(test)]
    if ROLL_BACK_RESET.replace(false) {
        tx.rollback().map_err(db_err)?;
        FAIL_RESET_PROOF.set(true);
        return Err(STORAGE_ERROR.into());
    }
    tx.commit().map_err(db_err)?;
    #[cfg(test)]
    if LOSE_RESET_ACK.replace(false) {
        FAIL_RESET_PROOF.set(true);
        return Err(STORAGE_ERROR.into());
    }
    Ok(reset_seq)
}

pub(crate) fn global_reset_snapshot(context: &RuntimeContext) -> Result<GlobalResetSnapshot, String> {
    #[cfg(test)]
    if FAIL_RESET_PROOF.replace(false) {
        return Err(STORAGE_ERROR.into());
    }
    let Some(conn) = try_open_read_only_migrated(context)? else {
        return Ok(GlobalResetSnapshot::default());
    };
    let tx = conn.unchecked_transaction().map_err(db_err)?;
    global_reset_snapshot_in_tx(&tx)
}

/// A global fence ends ledger rows before live Harness handlers finish. Bind
/// each candidate to the decision and the exact identities seen at selection.
#[derive(PartialEq, Eq)]
pub(crate) struct GlobalResetTurn<'a> {
    pub id: String,
    epoch: &'a str,
    seq: i64,
    order: i64,
    key: String,
    epochs: Vec<String>,
    recorded_session: String,
    stored: Option<(String, String)>,
}

const RESET_TURNS: &str = "
    SELECT l.id,l.begun_order,l.key,l.epochs,l.session_id,
           t.state,t.conversation,s.conversation,t.session_id,s.generation
    FROM turn_ledger_turns l
    LEFT JOIN turns t ON t.id=l.id
    LEFT JOIN sessions s ON s.id=t.session_id
    WHERE l.backend='harness' AND l.begun_order < ?1
      AND l.state='cancelled' AND l.outcome_reason='socialV2-reset'";

fn check_reset_decision(db: &Connection, epoch: &str, seq: i64) -> Result<(), String> {
    let decision = global_reset_snapshot_in_tx(db)?;
    if decision.latest.is_some_and(|(n, id)| n == seq && id == epoch) {
        Ok(())
    } else {
        Err(STORAGE_ERROR.into())
    }
}

impl<'a> GlobalResetTurn<'a> {
    fn read(row: &rusqlite::Row<'_>, epoch: &'a str, seq: i64) -> Result<Self, String> {
        let id: String = row.get(0).map_err(db_err)?;
        let order: i64 = row.get(1).map_err(db_err)?;
        let key: String = row.get(2).map_err(db_err)?;
        let raw: String = row.get(3).map_err(db_err)?;
        let epochs: Vec<String> = serde_json::from_str(&raw).map_err(|_| STORAGE_ERROR)?;
        let recorded_session: String = row.get(4).map_err(db_err)?;
        if id.is_empty() || order <= 0 || key.is_empty() {
            return Err(STORAGE_ERROR.into());
        }
        let stored = if row.get::<_, Option<String>>(5).map_err(db_err)?.is_some() {
            let session: String = row.get(8).map_err(db_err)?;
            let generation: String = row.get(9).map_err(db_err)?;
            if row.get::<_, String>(6).map_err(db_err)? != key
                || row.get::<_, String>(7).map_err(db_err)? != key
                || session.is_empty()
                || (!recorded_session.is_empty() && recorded_session != session)
                || generation.is_empty()
                || !epochs.contains(&generation)
            {
                return Err(STORAGE_ERROR.into());
            }
            Some((session, generation))
        } else {
            None
        };
        Ok(Self { id, epoch, seq, order, key, epochs, recorded_session, stored })
    }

    pub(crate) fn has_store_row(&self) -> bool {
        self.stored.is_some()
    }

    /// Recheck after acquiring the turn owner, inside the final writer
    /// transaction for a stored row. A row that appeared or changed while
    /// taking ownership requires fresh selection on the next recovery pass.
    pub(crate) fn needs_settlement(&self, tx: &Transaction<'_>) -> Result<bool, String> {
        check_reset_decision(tx, self.epoch, self.seq)?;
        let mut stmt = tx.prepare(&format!("{RESET_TURNS} AND l.id=?2")).map_err(db_err)?;
        let mut rows = stmt.query(params![self.seq, self.id]).map_err(db_err)?;
        let row = rows.next().map_err(db_err)?.ok_or(STORAGE_ERROR)?;
        if Self::read(row, self.epoch, self.seq)? != *self {
            return Err(STORAGE_ERROR.into());
        }
        match row.get::<_, Option<String>>(5).map_err(db_err)?.as_deref() {
            Some("running" | "paused") => Ok(true),
            None | Some("completed" | "failed" | "cancelled") => Ok(false),
            _ => Err(STORAGE_ERROR.into()),
        }
    }
}

pub(crate) fn global_reset_harness_turns<'a>(
    context: &RuntimeContext,
    epoch: &'a str,
    seq: i64,
) -> Result<Vec<GlobalResetTurn<'a>>, String> {
    let conn = crate::harness::store::try_open_existing_ledger_reader(context)?;
    let tx = conn.unchecked_transaction().map_err(db_err)?;
    check_reset_decision(&tx, epoch, seq)?;
    // An attempt can arrive after cancellation. Without a Harness row, only
    // a turn begun since the preceding simulation reset can still be entering
    // this generation's store. A matching unfinished row is itself evidence
    // of outstanding work, including one stranded before an earlier reset.
    let mut stmt = tx.prepare(&format!(
        "{RESET_TURNS}
           AND (t.state IN ('running','paused') OR (
               t.id IS NULL
               AND l.begun_order > COALESCE((
                   SELECT MAX(seq) FROM turn_ledger_resets
                   WHERE seq < ?1 AND key='*' AND why='socialV2-reset'
                     AND policy IS NULL AND mode IS NULL
               ),0)
               AND EXISTS (SELECT 1 FROM turn_ledger_attempts a WHERE a.turn_id=l.id)
           ))"
    )).map_err(db_err)?;
    let mut rows = stmt.query([seq]).map_err(db_err)?;
    let mut pending = Vec::new();
    while let Some(row) = rows.next().map_err(db_err)? {
        pending.push(GlobalResetTurn::read(row, epoch, seq)?);
    }
    Ok(pending)
}

fn global_reset_snapshot_in_tx(db: &Connection) -> Result<GlobalResetSnapshot, String> {
    let meta = |key: &str| {
        db.query_row(
            "SELECT value FROM turn_ledger_meta WHERE key=?1",
            [key],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(db_err)
    };
    // Restore preserves reset rows and their order independently of global metadata.
    let max_seq: i64 = db
        .query_row(
            "SELECT COALESCE(MAX(seq),0) FROM turn_ledger_resets
             WHERE key='*' AND why='socialV2-reset' AND policy IS NULL AND mode IS NULL",
            [],
            |row| row.get(0),
        )
        .map_err(db_err)?;
    let latest = match (meta("last_global_reset_epoch")?, meta("last_global_reset_seq")?) {
        (None, None) => None,
        (Some(epoch), Some(seq))
            if !epoch.trim().is_empty() && max_seq > 0 && seq == max_seq.to_string() =>
        {
            let count: i64 = db
                .query_row(
                    "SELECT COUNT(*) FROM turn_ledger_resets WHERE seq=?1",
                    [max_seq],
                    |row| row.get(0),
                )
                .map_err(db_err)?;
            if count != 1 {
                return Err(STORAGE_ERROR.into());
            }
            Some((max_seq, epoch))
        }
        _ => return Err(STORAGE_ERROR.into()),
    };
    Ok(GlobalResetSnapshot { latest, max_seq, had_ledger: true })
}

#[cfg(test)]
pub fn record_reset_why(context: &RuntimeContext, key: &str, why: &str) -> Result<(), String> {
    record_reset(context, key, Some(why))
}

const POLICY_RESET: &str = "*policy";

fn policy_reset_allows(policy: Option<&Value>, mode: Option<&str>, conv: &str) -> bool {
    mode.and_then(crate::config::Mode::parse)
        .is_some_and(|m| crate::social_state::scope_admitted(policy.unwrap_or(&Value::Null), m, conv))
}

fn is_reset_match(record_key: &str, policy: Option<&Value>, mode: Option<&str>, key: &str) -> bool {
    if record_key == key || record_key == "*" {
        return true;
    }
    if record_key == POLICY_RESET {
        return !policy_reset_allows(policy, mode, key);
    }
    false
}

pub fn is_reset_of(record: &Value, key: &str) -> bool {
    if record.get("k").and_then(Value::as_str) != Some("reset") {
        return false;
    }
    let Some(r_key) = record.get("key").and_then(Value::as_str) else {
        return false;
    };
    is_reset_match(
        r_key,
        record.get("policy"),
        record.get("mode").and_then(Value::as_str),
        key,
    )
}

pub(crate) fn reset_count_in_tx(conn: &Connection, key: &str) -> Result<usize, String> {
    let mut stmt = conn
        .prepare("SELECT key, policy, mode FROM turn_ledger_resets WHERE key=?1 OR key='*' OR key=?2")
        .map_err(db_err)?;
    let rows = stmt
        .query_map(params![key, POLICY_RESET], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })
        .map_err(db_err)?;
    let mut count = 0usize;
    for row in rows {
        let (r_key, policy_raw, mode) = row.map_err(db_err)?;
        let policy = policy_raw.and_then(|s| serde_json::from_str::<Value>(&s).ok());
        if is_reset_match(&r_key, policy.as_ref(), mode.as_deref(), key) {
            count += 1;
        }
    }
    Ok(count)
}

pub fn reset_count(context: &RuntimeContext, key: &str) -> Result<usize, String> {
    reset_count_with(open_read_source(context)?, key)
}

pub(crate) fn try_reset_count(context: &RuntimeContext, key: &str) -> Result<usize, String> {
    reset_count_with(read_source_with(context, try_open_read_only_migrated)?, key)
}

pub(crate) fn reset_count_for_wake(context: &RuntimeContext, key: &str) -> Result<usize, String> {
    reset_count_with(wake_source(context)?, key)
}

fn reset_count_with(source: ReadSource, key: &str) -> Result<usize, String> {
    let records = match source {
        ReadSource::Sqlite(conn) => return reset_count_in_tx(&conn, key),
        ReadSource::LegacyJsonl(records) => records,
    };
    Ok(records.iter().filter(|r| is_reset_of(r, key)).count())
}

pub(crate) fn has_reset_since_ms(
    context: &RuntimeContext,
    key: &str,
    since_ms: i64,
) -> Result<bool, String> {
    let records = match open_read_source(context)? {
        ReadSource::Sqlite(conn) => {
            let mut stmt = conn
                .prepare(
                    "SELECT key, policy, mode FROM turn_ledger_resets
                     WHERE at >= ?1 AND (key=?2 OR key='*' OR key=?3)",
                )
                .map_err(db_err)?;
            let rows = stmt
                .query_map(params![since_ms, key, POLICY_RESET], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<String>>(2)?,
                    ))
                })
                .map_err(db_err)?;
            for row in rows {
                let (r_key, policy_raw, mode) = row.map_err(db_err)?;
                let policy = policy_raw.and_then(|s| serde_json::from_str::<Value>(&s).ok());
                if is_reset_match(&r_key, policy.as_ref(), mode.as_deref(), key) {
                    return Ok(true);
                }
            }
            return Ok(false);
        }
        ReadSource::LegacyJsonl(records) => records,
    };
    Ok(records.iter().any(|r| {
        r.get("t").and_then(Value::as_i64).is_some_and(|t| t >= since_ms) && is_reset_of(r, key)
    }))
}

pub(crate) fn epoch_ended_since(
    context: &RuntimeContext,
    turn_id: &str,
    key: &str,
) -> Result<bool, String> {
    let records = match open_read_source(context)? {
        ReadSource::Sqlite(conn) => {
            let Some(begun_order) = conn
                .query_row(
                    "SELECT begun_order FROM turn_ledger_turns WHERE id=?1",
                    [turn_id],
                    |r| r.get::<_, i64>(0),
                )
                .optional()
                .map_err(db_err)?
            else {
                return Ok(false);
            };
            let mut stmt = conn
                .prepare(
                    "SELECT key, policy, mode FROM turn_ledger_resets
                     WHERE seq > ?1 AND (key=?2 OR key='*' OR key=?3)",
                )
                .map_err(db_err)?;
            let rows = stmt
                .query_map(params![begun_order, key, POLICY_RESET], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<String>>(2)?,
                    ))
                })
                .map_err(db_err)?;
            for row in rows {
                let (r_key, policy_raw, mode) = row.map_err(db_err)?;
                let policy = policy_raw.and_then(|s| serde_json::from_str::<Value>(&s).ok());
                if is_reset_match(&r_key, policy.as_ref(), mode.as_deref(), key) {
                    return Ok(true);
                }
            }
            return Ok(false);
        }
        ReadSource::LegacyJsonl(records) => records,
    };
    Ok(records
        .iter()
        .skip_while(|r| {
            !(r.get("k").and_then(Value::as_str) == Some("begun")
                && r.get("turn").and_then(Value::as_str) == Some(turn_id))
        })
        .any(|r| is_reset_of(r, key)))
}

pub(crate) fn ledger_covers_at(context: &RuntimeContext, at_ms: i64) -> Result<bool, String> {
    let records = match open_read_source(context)? {
        ReadSource::Sqlite(conn) => {
            let min_at: Option<i64> = conn
                .query_row(
                    "SELECT CAST(value AS INTEGER) FROM turn_ledger_meta WHERE key='min_record_at'",
                    [],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_err)?;
            return Ok(min_at.is_some_and(|first| first <= at_ms));
        }
        ReadSource::LegacyJsonl(records) => records,
    };
    Ok(records
        .iter()
        .filter_map(|r| r.get("t").and_then(Value::as_i64))
        .min()
        .is_some_and(|first| first <= at_ms))
}

pub(crate) fn held_events_of(context: &RuntimeContext, key: &str) -> Result<Vec<String>, String> {
    match open_read_source(context)? {
        ReadSource::Sqlite(conn) => {
            let mut stmt = conn
                .prepare("SELECT event_key FROM turn_ledger_held WHERE conversation=?1 ORDER BY id ASC")
                .map_err(db_err)?;
            let rows = stmt
                .query_map([key], |r| r.get(0))
                .map_err(db_err)?
                .collect::<Result<Vec<String>, _>>()
                .map_err(db_err)?;
            Ok(rows)
        }
        ReadSource::LegacyJsonl(records) => Ok(held_events(&records, key)),
    }
}

pub(crate) fn held_keys(context: &RuntimeContext) -> Result<Vec<String>, String> {
    let records = match open_read_source(context)? {
        ReadSource::Sqlite(conn) => {
            let mut stmt = conn
                .prepare("SELECT DISTINCT conversation FROM turn_ledger_held ORDER BY conversation ASC")
                .map_err(db_err)?;
            let rows = stmt
                .query_map([], |r| r.get(0))
                .map_err(db_err)?
                .collect::<Result<Vec<String>, _>>()
                .map_err(db_err)?;
            return Ok(rows);
        }
        ReadSource::LegacyJsonl(records) => records,
    };
    let mut keys: Vec<String> = records
        .iter()
        .filter(|r| r.get("k").and_then(Value::as_str) == Some("held"))
        .filter_map(|r| r.get("key").and_then(Value::as_str).map(str::to_string))
        .collect();
    keys.sort();
    keys.dedup();
    Ok(keys)
}

pub(crate) fn has_ended_hold(
    context: &RuntimeContext,
    key: &str,
    event_key: &str,
) -> Result<bool, String> {
    let records = match open_read_source(context)? {
        ReadSource::Sqlite(conn) => {
            return conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM turn_ledger_ended_holds WHERE conversation=?1 AND event_key=?2)",
                    params![key, event_key],
                    |r| r.get(0),
                )
                .map_err(db_err);
        }
        ReadSource::LegacyJsonl(records) => records,
    };
    Ok(records.iter().any(|r| {
        ended_hold(r)
            && r["key"] == key
            && r["inbound"]
                .as_array()
                .is_some_and(|keys| keys.iter().any(|k| k.as_str() == Some(event_key)))
    }))
}

#[cfg(test)]
pub(crate) fn record_held(
    context: &RuntimeContext,
    key: &str,
    inbound: &[String],
) -> Result<(), String> {
    record_held_checked(&mut open_write(context)?, key, inbound, None, None).map(|_| ())
}

pub(crate) enum HeldPublication {
    Written,
    Cancelled,
    Deferred(String),
}

pub(crate) fn record_held_checked(
    conn: &mut Connection,
    key: &str,
    inbound: &[String],
    expected_resets: Option<usize>,
    stopped: Option<&dyn Fn() -> bool>,
) -> Result<HeldPublication, String> {
    // A guarded publication holds the social gate. It must never queue behind
    // a writer, and any Stop observed before commit must roll the event back.
    let tx = match conn.transaction_with_behavior(TransactionBehavior::Immediate) {
        Ok(tx) => tx,
        Err(err) if stopped.is_some() && matches!(
            err.sqlite_error_code(),
            Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
        ) => return Ok(HeldPublication::Deferred(db_err(err))),
        Err(err) => return Err(db_err(err)),
    };
    if let Some(expected) = expected_resets {
        if reset_count_in_tx(&tx, key)? != expected {
            return Err(ADMISSION_RESET_STALE_ERR.to_string());
        }
    }
    let at = now_ms();
    bump_min_record_at(&tx, at)?;
    for event_key in inbound {
        tx.execute(
            "INSERT INTO turn_ledger_held(conversation, event_key, at) VALUES(?1, ?2, ?3)",
            params![key, event_key, at],
        )
        .map_err(db_err)?;
    }
    if stopped.is_some_and(|check| check()) {
        return Ok(HeldPublication::Cancelled);
    }
    tx.commit().map_err(db_err)?;
    Ok(HeldPublication::Written)
}

pub(crate) fn requeue_held_if_unchanged(
    context: &RuntimeContext,
    key: &str,
    expected: &[String],
) -> Result<bool, String> {
    let mut conn = open_write(context)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_err)?;
    let current: Vec<String> = {
        let mut stmt = tx
            .prepare("SELECT event_key FROM turn_ledger_held WHERE conversation=?1 ORDER BY id ASC")
            .map_err(db_err)?;
        let rows = stmt
            .query_map([key], |r| r.get(0))
            .map_err(db_err)?
            .collect::<Result<Vec<String>, _>>()
            .map_err(db_err)?;
        rows
    };
    if current != expected {
        return Ok(false);
    }
    let at = now_ms();
    bump_min_record_at(&tx, at)?;
    tx.execute("DELETE FROM turn_ledger_held WHERE conversation=?1", [key])
        .map_err(db_err)?;
    tx.commit().map_err(db_err)?;
    Ok(true)
}

pub(crate) fn record_ended_hold(
    context: &RuntimeContext,
    key: &str,
    inbound: &[String],
) -> Result<(), String> {
    let mut conn = open_write(context)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_err)?;
    record_ended_hold_in_tx(&tx, key, inbound)?;
    tx.commit().map_err(db_err)
}

fn record_ended_hold_in_tx(
    tx: &Transaction<'_>,
    key: &str,
    inbound: &[String],
) -> Result<(), String> {
    let at = now_ms();
    bump_min_record_at(tx, at)?;
    for event_key in inbound {
        tx.execute(
            "DELETE FROM turn_ledger_held WHERE conversation=?1 AND event_key=?2",
            params![key, event_key],
        )
        .map_err(db_err)?;
        tx.execute(
            "INSERT OR REPLACE INTO turn_ledger_ended_holds(conversation, event_key, at)
             VALUES(?1, ?2, ?3)",
            params![key, event_key, at],
        )
        .map_err(db_err)?;
    }
    Ok(())
}

pub(crate) fn first_reported_in(
    seen: &Mutex<HashSet<String>>,
    context: &RuntimeContext,
    event_key: &str,
) -> bool {
    let scoped = format!("{}|{event_key}", context.data_dir().display());
    if !seen.lock().unwrap_or_else(|p| p.into_inner()).insert(scoped) {
        return false;
    }
    let Ok(mut conn) = open_write(context) else {
        return true;
    };
    let Ok(tx) = conn.transaction_with_behavior(TransactionBehavior::Immediate) else {
        return true;
    };
    let exists: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM recovery_reported WHERE event_key=?1)",
            [event_key],
            |r| r.get(0),
        )
        .unwrap_or(false);
    if exists {
        return false;
    }
    if tx
        .execute(
            "INSERT INTO recovery_reported(event_key, reported_ms) VALUES(?1, ?2)",
            params![event_key, now_ms()],
        )
        .is_ok()
    {
        let _ = prune_recovery_reported_in_tx(&tx);
        if let Err(error) = tx.commit() {
            println!("[recovery] 无法记录已通知的事件：{error}");
        }
    }
    true
}

/// Snapshot of authoritative live turn-ledger + `recovery_reported` state for `restore.rs`.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct LiveSnapshot {
    #[serde(default)]
    pub preparation: Vec<crate::harness::store::preparation::Charge>,
    #[serde(default)]
    pub access: access::Metadata,
    #[serde(default)]
    pub forward_state_included: Option<bool>,
    pub turns: Vec<Turn>,
    pub replacements: Vec<Replacement>,
    pub resets: Vec<(i64, i64, String, Option<String>, Option<String>, Option<String>)>,
    pub held: Vec<(String, String, i64)>,
    pub ended_holds: Vec<(String, String, i64)>,
    pub reported: Vec<(String, i64)>,
    pub next_seq: i64,
    pub min_record_at: Option<i64>,
}

impl LiveSnapshot {
    pub fn has_data(&self) -> bool {
        !self.access.is_empty()
            || !self.preparation.is_empty()
            || !self.turns.is_empty()
            || !self.replacements.is_empty()
            || !self.resets.is_empty()
            || !self.held.is_empty()
            || !self.ended_holds.is_empty()
            || !self.reported.is_empty()
    }
}

fn snapshot_live_from_conn(conn: &Connection) -> Result<LiveSnapshot, String> {
    let turns = load_turns_from_conn(conn, None)?;
    let replacements = load_replacements_from_conn(conn)?;
    let mut resets = Vec::new();
    {
        let mut stmt = conn
            .prepare("SELECT seq, at, key, why, policy, mode FROM turn_ledger_resets ORDER BY seq ASC")
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))
            .map_err(db_err)?;
        for row in rows {
            resets.push(row.map_err(db_err)?);
        }
    }
    let mut held = Vec::new();
    {
        let mut stmt = conn
            .prepare("SELECT conversation, event_key, at FROM turn_ledger_held ORDER BY id ASC")
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(db_err)?;
        for row in rows {
            held.push(row.map_err(db_err)?);
        }
    }
    let mut ended_holds = Vec::new();
    {
        let mut stmt = conn
            .prepare("SELECT conversation, event_key, at FROM turn_ledger_ended_holds")
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(db_err)?;
        for row in rows {
            ended_holds.push(row.map_err(db_err)?);
        }
    }
    let mut reported = Vec::new();
    {
        let mut stmt = conn
            .prepare("SELECT event_key, reported_ms FROM recovery_reported ORDER BY reported_ms ASC, rowid ASC")
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(db_err)?;
        for row in rows {
            reported.push(row.map_err(db_err)?);
        }
    }
    let next_seq: i64 = conn
        .query_row(
            "SELECT CAST(value AS INTEGER) FROM turn_ledger_meta WHERE key='next_seq'",
            [],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_err)?
        .unwrap_or(0);
    let min_record_at: Option<i64> = conn
        .query_row(
            "SELECT CAST(value AS INTEGER) FROM turn_ledger_meta WHERE key='min_record_at'",
            [],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_err)?;
    let access = access::metadata(conn)?;
    Ok(LiveSnapshot {
        preparation: crate::harness::store::preparation::snapshot(conn).map_err(db_err)?,
        access,
        forward_state_included: None,
        turns,
        replacements,
        resets,
        held,
        ended_holds,
        reported,
        next_seq,
        min_record_at,
    })
}

pub(crate) fn snapshot_live(context: &RuntimeContext) -> Result<LiveSnapshot, String> {
    snapshot_live_with(context, open_read_only_migrated, false)
}

pub(crate) fn snapshot_live_validated(context: &RuntimeContext) -> Result<LiveSnapshot, String> {
    let live = snapshot_live(context)?;
    access::validate_metadata_snapshot(&live)?;
    Ok(live)
}

/// A state-excluding restore keeps the destination's pending policies.
/// Validate the selected source before archive installation can replace it.
pub(crate) fn snapshot_retaining_access(context: &RuntimeContext) -> Result<LiveSnapshot, String> {
    let context = context.without_read_retries();
    let required = crate::social_state::access::ledger_requirements(&context)?;
    let mut live = snapshot_live_with(
        &context,
        |ctx| crate::harness::store::open_retained_ledger(ctx, required.existing),
        required.legacy,
    )?;
    if required.binding.as_ref().is_some_and(|id| live.access.get(access::IDENTITY) != Some(id)) {
        return Err("retained access ledger identity unavailable".into());
    }
    // Validate retained access metadata before stopping replacement writes can start.
    access::validate_metadata_snapshot(&live)?;
    // A verified ledger can fold to zero rows. Carry its requirement
    // through forward restore and rollback even if the archive has no DB.
    // Only a source admitted above may acquire a destination identity.
    if (required.existing || required.legacy) && !live.has_data() {
        access::destination(&mut live.access)?;
    }
    Ok(live)
}

fn snapshot_live_with(
    context: &RuntimeContext,
    mut open: impl FnMut(&RuntimeContext) -> Result<Option<Connection>, String>,
    require_legacy: bool,
) -> Result<LiveSnapshot, String> {
    let records = match read_source_with(context, &mut open)? {
        ReadSource::Sqlite(conn) => return snapshot_live_from_conn(&conn),
        ReadSource::LegacyJsonl(records) => records,
    };
    if require_legacy && !verified_legacy_source(&records) {
        return Err("legacy ledger evidence unavailable".into());
    }
    // Pre-migration destination: capture any legacy turn-ledger.jsonl and recovery-reported.json.
    let mut snap = LiveSnapshot::default();
    let mut seq = 0i64;
    for r in &records {
        if let Some(t) = r.get("t").and_then(Value::as_i64) {
            snap.min_record_at = Some(snap.min_record_at.map_or(t, |prev| prev.min(t)));
        }
        let at = r.get("t").and_then(Value::as_i64).unwrap_or(0);
        match r.get("k").and_then(Value::as_str) {
            Some("reset") => {
                seq += 1;
                snap.resets.push((
                    seq,
                    at,
                    text(r, "key"),
                    r.get("why").and_then(Value::as_str).map(str::to_string),
                    r.get("policy").map(Value::to_string),
                    r.get("mode").and_then(Value::as_str).map(str::to_string),
                ));
                let key = text(r, "key");
                if key == "*" {
                    snap.held.clear();
                } else if key == POLICY_RESET {
                    let policy = r.get("policy");
                    let mode = r.get("mode").and_then(Value::as_str);
                    snap.held
                        .retain(|(conv, _, _)| policy_reset_allows(policy, mode, conv));
                } else {
                    snap.held.retain(|(conv, _, _)| conv != &key);
                }
            }
            Some("held") => {
                let conv = text(r, "key");
                if let Some(arr) = r.get("inbound").and_then(Value::as_array) {
                    for v in arr.iter().filter_map(Value::as_str) {
                        snap.held.push((conv.clone(), v.to_string(), at));
                    }
                }
            }
            Some("requeued") => {
                let conv = text(r, "key");
                if let Some(arr) = r.get("inbound").and_then(Value::as_array) {
                    let done: Vec<&str> = arr.iter().filter_map(Value::as_str).collect();
                    snap.held.retain(|(c, e, _)| !(c == &conv && done.contains(&e.as_str())));
                }
            }
            _ if ended_hold(r) => {
                let conv = text(r, "key");
                if let Some(arr) = r.get("inbound").and_then(Value::as_array) {
                    let done: Vec<&str> = arr.iter().filter_map(Value::as_str).collect();
                    snap.held.retain(|(c, e, _)| !(c == &conv && done.contains(&e.as_str())));
                    for e in done {
                        snap.ended_holds.retain(|(c, ek, _)| !(c == &conv && ek == e));
                        snap.ended_holds.push((conv.clone(), e.to_string(), at));
                    }
                }
            }
            Some("begun") => {
                seq += 1;
            }
            _ => {}
        }
    }
    let (mut turns, replacements) = fold(&records);
    let mut begun_seq = 0i64;
    let mut reset_idx = 0usize;
    for r in &records {
        match r.get("k").and_then(Value::as_str) {
            Some("reset") => {
                begun_seq += 1;
                if let Some(row) = snap.resets.get_mut(reset_idx) {
                    row.0 = begun_seq;
                }
                reset_idx += 1;
            }
            Some("begun") => {
                begun_seq += 1;
                let tid = text(r, "turn");
                if let Some(t) = turns.iter_mut().find(|t| t.id == tid) {
                    t.begun_order = begun_seq;
                }
            }
            _ => {}
        }
    }
    snap.turns = turns;
    snap.replacements = replacements;
    snap.next_seq = begun_seq;
    if let Some(text) = context
        .read_optional_text(RuntimeArea::Data, LEGACY_REPORTED_FILE)
        .map_err(str::to_string)?
    {
        if let Ok(keys) = serde_json::from_str::<Vec<String>>(&text) {
            for (idx, event_key) in keys.into_iter().enumerate() {
                snap.reported.push((event_key, (idx as i64) + 1));
            }
        }
    } else if let Some(conn) = open(context)? {
        return snapshot_live_from_conn(&conn);
    }
    Ok(snap)
}

/// Restore preserved live turn-ledger + unioned `recovery_reported` rows into `conversations.db`
/// inside `BEGIN IMMEDIATE`, replacing any stale archive tables.
pub(crate) fn restore_live_snapshot(
    context: &RuntimeContext,
    snapshot: &LiveSnapshot,
    archive_has_conversations: bool,
) -> Result<(), String> {
    #[cfg(test)]
    if let Some(mut hook) = RESTORE_LIVE_SNAPSHOT_HOOK.with(|h| h.borrow_mut().take()) {
        hook(context);
    }
    let mut extra_reported: Vec<String> = Vec::new();
    let reported_path = context.resolve_path(RuntimeArea::Data, LEGACY_REPORTED_FILE, PathIntent::ReadOptionalFile)?;
    let has_extracted_reported = std::fs::symlink_metadata(&reported_path).is_ok();
    if has_extracted_reported {
        if let Some(text) = context
            .read_optional_text(RuntimeArea::Data, LEGACY_REPORTED_FILE)
            .map_err(str::to_string)?
        {
            if let Ok(keys) = serde_json::from_str::<Vec<String>>(&text) {
                extra_reported = keys;
            }
        }
    }
    let db_path = context.resolve_path(RuntimeArea::Data, crate::harness::store::DB, PathIntent::WriteFile)?;
    let db_exists = std::fs::symlink_metadata(&db_path).is_ok();

    if !archive_has_conversations && !db_exists && !snapshot.has_data() && extra_reported.is_empty() {
        retire_legacy_files(context);
        return Ok(());
    }

    // If the archive's DB is an uninitialized `probe` table (user_version == 0 without `turns`)
    // and we have no live ledger or extracted reported data to preserve, leave it alone.
    if db_exists && !snapshot.has_data() && extra_reported.is_empty() {
        let probe_conn = Connection::open_with_flags(
            &db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(db_err)?;
        let version: i64 = probe_conn.query_row("PRAGMA user_version", [], |r| r.get(0)).map_err(db_err)?;
        let has_turns: bool = probe_conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='turns')",
                [],
                |r| r.get(0),
            )
            .map_err(db_err)?;
        if version == 0 && !has_turns {
            retire_legacy_files(context);
            return Ok(());
        }
    }

    for name in [
        crate::harness::store::DB,
        "conversations.db-wal",
        "conversations.db-shm",
        "conversations.db-journal",
    ] {
        context
            .resolve_path(RuntimeArea::Data, name, PathIntent::WriteFile)
            .map_err(|_| STORAGE_ERROR)?;
    }
    let mut conn = Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
            | rusqlite::OpenFlags::SQLITE_OPEN_CREATE
            | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(db_err)?;
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(db_err)?;
    let mode: String = conn.query_row("PRAGMA journal_mode", [], |r| r.get(0)).map_err(db_err)?;
    if !mode.eq_ignore_ascii_case("wal") {
        conn.execute_batch("PRAGMA journal_mode=WAL;").map_err(db_err)?;
    }
    conn.execute_batch("PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;").map_err(db_err)?;

    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_err)?;
    crate::harness::store::ensure_schema_in_tx(&tx)?;
    crate::harness::store::preparation::restore(&tx, &snapshot.preparation).map_err(db_err)?;
    tx.execute_batch(
        "DELETE FROM turn_ledger_notes;
         DELETE FROM turn_ledger_attempts;
         DELETE FROM turn_ledger_turns;
         DELETE FROM turn_ledger_replacements;
         DELETE FROM turn_ledger_resets;
         DELETE FROM turn_ledger_held;
         DELETE FROM turn_ledger_ended_holds;
         DELETE FROM recovery_reported;
         DELETE FROM turn_ledger_meta;",
    )
    .map_err(db_err)?;

    for (idx, turn) in snapshot.turns.iter().enumerate() {
        let order = if turn.begun_order > 0 { turn.begun_order } else { (idx as i64) + 1 };
        tx.execute(
            "INSERT INTO turn_ledger_turns(
                id, begun_order, key, backend, reserved2, reason, wake_claim, budget,
                epoch, epochs, session_id, inbound, begun_at, started_at, resumed_from,
                tools, state, outcome_reason, pause_reason, pause_detail, paused_at,
                last_pause_reason, pause_notified, resolution_notified, notification_intent,
                resolution, resolution_by, resolution_applied, ended_at, reattaching
             ) VALUES(
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8,
                ?9, ?10, ?11, ?12, ?13, ?14, ?15,
                ?16, ?17, ?18, ?19, ?20, ?21,
                ?22, ?23, ?24, ?25,
                ?26, ?27, ?28, ?29, ?30
             )",
            params![
                turn.id,
                order,
                turn.key,
                turn.backend,
                i64::from(turn.reserved2),
                turn.reason,
                turn.wake_claim.as_ref().map(Value::to_string),
                turn.budget.as_ref().map(Value::to_string),
                turn.epoch,
                json!(turn.epochs).to_string(),
                turn.session_id,
                json!(turn.inbound).to_string(),
                turn.begun_at,
                turn.started_at,
                turn.resumed_from,
                json!(turn.tools).to_string(),
                turn.state.label(),
                turn.outcome_reason,
                turn.pause_reason,
                turn.pause_detail,
                turn.paused_at,
                turn.last_pause_reason,
                i64::from(turn.pause_notified),
                i64::from(turn.resolution_notified),
                i64::from(turn.notification_intent),
                turn.resolution,
                turn.resolution_by,
                i64::from(turn.resolution_applied),
                turn.ended_at,
                i64::from(turn.reattaching),
            ],
        )
        .map_err(db_err)?;
        for a in &turn.attempts {
            tx.execute(
                "INSERT INTO turn_ledger_attempts(turn_id, rpc_id, session_id, at, accepted, dsh_turn, layers)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    turn.id,
                    a.rpc_id,
                    a.session_id,
                    a.at,
                    i64::from(a.accepted),
                    a.dsh_turn,
                    a.layers.as_ref().map(Value::to_string),
                ],
            )
            .map_err(db_err)?;
        }
        for n in &turn.notes {
            tx.execute(
                "INSERT INTO turn_ledger_notes(turn_id, at, verdict, detail, rpc_id, outcome)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    turn.id,
                    n["at"].as_i64().unwrap_or(0),
                    n["verdict"].as_str().unwrap_or(""),
                    n["detail"].as_str().unwrap_or(""),
                    n.get("rpcId").and_then(Value::as_str),
                    n.get("outcome").and_then(Value::as_str),
                ],
            )
            .map_err(db_err)?;
        }
    }
    for r in &snapshot.replacements {
        tx.execute(
            "INSERT INTO turn_ledger_replacements(key, old_session, new_session, reason, at)
             VALUES(?1, ?2, ?3, ?4, ?5)",
            params![r.key, r.old_session, r.new_session, r.reason, r.at],
        )
        .map_err(db_err)?;
    }
    for (seq, at, key, why, policy, mode) in &snapshot.resets {
        tx.execute(
            "INSERT INTO turn_ledger_resets(seq, at, key, why, policy, mode)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
            params![seq, at, key, why, policy, mode],
        )
        .map_err(db_err)?;
    }
    access::restore_metadata(&tx, &snapshot.access)?;
    for (conv, evt, at) in &snapshot.held {
        tx.execute(
            "INSERT INTO turn_ledger_held(conversation, event_key, at) VALUES(?1, ?2, ?3)",
            params![conv, evt, at],
        )
        .map_err(db_err)?;
    }
    for (conv, evt, at) in &snapshot.ended_holds {
        tx.execute(
            "INSERT OR REPLACE INTO turn_ledger_ended_holds(conversation, event_key, at)
             VALUES(?1, ?2, ?3)",
            params![conv, evt, at],
        )
        .map_err(db_err)?;
    }
    for (event_key, reported_ms) in &snapshot.reported {
        tx.execute(
            "INSERT OR REPLACE INTO recovery_reported(event_key, reported_ms) VALUES(?1, ?2)",
            params![event_key, reported_ms],
        )
        .map_err(db_err)?;
    }
    let mut base_ms = snapshot
        .reported
        .iter()
        .map(|(_, ms)| *ms)
        .max()
        .unwrap_or(0);
    for event_key in extra_reported {
        base_ms += 1;
        tx.execute(
            "INSERT INTO recovery_reported(event_key, reported_ms) VALUES(?1, ?2)
             ON CONFLICT(event_key) DO NOTHING",
            params![event_key, base_ms],
        )
        .map_err(db_err)?;
    }
    prune_recovery_reported_in_tx(&tx)?;
    let max_seq = snapshot
        .next_seq
        .max(snapshot.turns.iter().map(|t| t.begun_order).max().unwrap_or(0))
        .max(snapshot.resets.iter().map(|r| r.0).max().unwrap_or(0))
        .max(snapshot.turns.len() as i64);
    tx.execute(
        "INSERT INTO turn_ledger_meta(key, value) VALUES('next_seq', ?1)",
        [max_seq.to_string()],
    )
    .map_err(db_err)?;
    if let Some(min_at) = snapshot.min_record_at {
        tx.execute(
            "INSERT INTO turn_ledger_meta(key, value) VALUES('min_record_at', ?1)",
            [min_at.to_string()],
        )
        .map_err(db_err)?;
    }
    tx.execute(
        "INSERT INTO turn_ledger_meta(key, value) VALUES('legacy_migrated', '1')",
        [],
    )
    .map_err(db_err)?;
    tx.commit().map_err(db_err)?;
    retire_legacy_files(context);
    Ok(())
}

/// A fresh identifier for a turn or a JSON-RPC call (UUID-shaped, unique per process and time).
pub fn mint_id(prefix: &str) -> String {
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut bytes = Vec::new();
    for _ in 0..2 {
        // RandomState is seeded by the operating system on every call.
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        hasher.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
        bytes.extend_from_slice(&hasher.finish().to_le_bytes());
    }
    bytes.extend_from_slice(&(now_ms() as u64).to_le_bytes());
    bytes.extend_from_slice(&std::process::id().to_le_bytes());
    let digest = <sha2::Sha256 as sha2::Digest>::digest(&bytes);
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("{prefix}{}", &hex[..24])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum State {
    Begun,
    Attempted,
    Running,
    Completed,
    Failed,
    Cancelled,
    Abandoned,
    Resumed,
    Paused,
    Resolved,
}

impl State {
    pub fn label(self) -> &'static str {
        match self {
            State::Begun => "begun",
            State::Attempted => "attempted",
            State::Running => "running",
            State::Completed => "completed",
            State::Failed => "failed",
            State::Cancelled => "cancelled",
            State::Abandoned => "abandoned",
            State::Resumed => "resumed",
            State::Paused => "paused",
            State::Resolved => "resolved",
        }
    }

    pub fn from_label(label: &str) -> Option<Self> {
        match label {
            "begun" => Some(State::Begun),
            "attempted" => Some(State::Attempted),
            "running" => Some(State::Running),
            "completed" => Some(State::Completed),
            "failed" => Some(State::Failed),
            "cancelled" => Some(State::Cancelled),
            "abandoned" => Some(State::Abandoned),
            "resumed" => Some(State::Resumed),
            "paused" => Some(State::Paused),
            "resolved" => Some(State::Resolved),
            _ => None,
        }
    }

    /// Not finished and not waiting for an administrator.
    pub fn is_open(self) -> bool {
        matches!(self, State::Begun | State::Attempted | State::Running)
    }

    /// Nothing more can happen to this turn; later records about it are ignored.
    pub fn is_final(self) -> bool {
        matches!(
            self,
            State::Completed
                | State::Failed
                | State::Cancelled
                | State::Abandoned
                | State::Resumed
                | State::Resolved
        )
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Attempt {
    pub rpc_id: String,
    pub session_id: String,
    pub at: i64,
    pub accepted: bool,
    pub dsh_turn: Option<i64>,
    pub layers: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Turn {
    pub id: String,
    pub key: String,
    pub backend: String,
    pub(crate) reserved2: bool,
    pub reason: String,
    pub wake_claim: Option<Value>,
    pub budget: Option<Value>,
    pub epoch: String,
    /// Every agent-token epoch the turn ran under (it changes when an attempt is abandoned).
    pub epochs: Vec<String>,
    pub session_id: String,
    pub inbound: Vec<String>,
    pub begun_at: i64,
    pub started_at: Option<i64>,
    pub resumed_from: Option<String>,
    pub attempts: Vec<Attempt>,
    pub tools: Vec<Value>,
    pub state: State,
    pub outcome_reason: String,
    pub pause_reason: String,
    pub pause_detail: String,
    pub paused_at: Option<i64>,
    pub last_pause_reason: String,
    pub pause_notified: bool,
    pub resolution_notified: bool,
    /// New pause/resolution records or an already-claimed alert require notification.
    pub notification_intent: bool,
    pub resolution: Option<String>,
    pub resolution_by: String,
    /// The recovery task already acted on the administrator's decision.
    pub resolution_applied: bool,
    pub ended_at: Option<i64>,
    /// Legacy reattach marker.
    pub reattaching: bool,
    pub notes: Vec<Value>,
    pub(crate) begun_order: i64,
}

impl Turn {
    /// First unreleased claim. Scoped completion protects only its own attempt until accepted.
    fn finalization_note(&self) -> Option<&Value> {
        self.notes.iter().find(|note| match note["verdict"].as_str() {
            Some("cancel-requested") => true,
            Some("completion-observed") => match note["rpcId"].as_str() {
                None => true,
                Some(rpc) => {
                    self.last_rpc_id() == Some(rpc)
                        && !self
                            .notes
                            .iter()
                            .any(|n| n["verdict"] == "completion-rejected" && n["rpcId"] == rpc)
                }
            },
            _ => false,
        })
    }

    pub fn finalization_claim(&self) -> Option<(&str, &str)> {
        self.finalization_note()
            .map(|n| (n["verdict"].as_str().unwrap(), n["detail"].as_str().unwrap_or("")))
    }

    /// Stable across restarts, including turns written by older binaries.
    pub fn code(&self) -> String {
        let hash = <sha2::Sha256 as sha2::Digest>::digest(self.id.as_bytes());
        hash[..4].iter().map(|b| format!("{b:02x}")).collect()
    }

    pub fn last_rpc_id(&self) -> Option<&str> {
        self.attempts.last().map(|a| a.rpc_id.as_str())
    }

    pub fn to_json(&self) -> Value {
        json!({
            "turnId": self.id,
            "code": self.code(),
            "key": self.key,
            "backend": self.backend,
            "reason": self.reason,
            "state": self.state.label(),
            "sessionId": self.session_id,
            "epoch": self.epoch,
            "inbound": self.inbound,
            "beganAt": self.begun_at,
            "endedAt": self.ended_at,
            "resumedFrom": self.resumed_from,
            "attempts": self.attempts.iter().map(|a| json!({
                "rpcId": a.rpc_id,
                "sessionId": a.session_id,
                "at": a.at,
                "accepted": a.accepted,
                "dshTurn": a.dsh_turn,
            })).collect::<Vec<_>>(),
            "tools": self.tools,
            "outcomeReason": self.outcome_reason,
            "pauseReason": self.pause_reason,
            "pauseDetail": self.pause_detail,
            "pausedAt": self.paused_at,
            "resolution": self.resolution,
            "resolutionBy": self.resolution_by,
            "reattaching": self.reattaching,
            "notes": self.notes,
        })
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Replacement {
    pub key: String,
    pub old_session: String,
    pub new_session: String,
    pub reason: String,
    pub at: i64,
}

fn text(record: &Value, field: &str) -> String {
    record
        .get(field)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn outcome_state(outcome: &str) -> State {
    match outcome {
        "completed" => State::Completed,
        "cancelled" => State::Cancelled,
        "abandoned" => State::Abandoned,
        "resumed" => State::Resumed,
        _ => State::Failed,
    }
}

/// Fold legacy JSONL records into per-turn state (in begin order) and session replacements.
pub fn fold(records: &[Value]) -> (Vec<Turn>, Vec<Replacement>) {
    let mut turns: Vec<Turn> = Vec::new();
    let mut replacements = Vec::new();
    for record in records {
        let kind = record.get("k").and_then(Value::as_str).unwrap_or_default();
        let at = record.get("t").and_then(Value::as_i64).unwrap_or(0);
        if kind == "replaced" {
            replacements.push(Replacement {
                key: text(record, "key"),
                old_session: text(record, "oldSession"),
                new_session: text(record, "newSession"),
                reason: text(record, "reason"),
                at,
            });
            continue;
        }
        let id = text(record, "turn");
        if kind == "begun" {
            turns.push(Turn {
                id,
                key: text(record, "key"),
                backend: record
                    .get("backend")
                    .and_then(Value::as_str)
                    .unwrap_or("dsh")
                    .to_string(),
                reserved2: record["mode"]
                    .as_str()
                    .and_then(crate::config::Mode::parse)
                    == Some(crate::config::Mode::Mimic),
                reason: text(record, "reason"),
                wake_claim: None,
                budget: None,
                epoch: text(record, "epoch"),
                epochs: vec![text(record, "epoch")],
                session_id: text(record, "sessionId"),
                inbound: record
                    .get("inbound")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                    .unwrap_or_default(),
                begun_at: at,
                started_at: None,
                resumed_from: record
                    .get("resumedFrom")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                attempts: Vec::new(),
                tools: Vec::new(),
                state: State::Begun,
                outcome_reason: String::new(),
                pause_reason: String::new(),
                pause_detail: String::new(),
                paused_at: None,
                last_pause_reason: String::new(),
                pause_notified: false,
                resolution_notified: false,
                notification_intent: false,
                resolution: None,
                resolution_by: String::new(),
                resolution_applied: false,
                ended_at: None,
                reattaching: false,
                notes: Vec::new(),
                begun_order: 0,
            });
            continue;
        }
        let Some(turn) = turns.iter_mut().rev().find(|t| t.id == id) else {
            continue;
        };
        match kind {
            "wake_claim" => turn.wake_claim = record.get("claim").cloned(),
            "budget" => turn.budget = Some(record.clone()),
            "started" => turn.started_at = Some(at),
            "session" => turn.session_id = text(record, "sessionId"),
            "epoch" => {
                turn.epoch = text(record, "epoch");
                turn.epochs.push(turn.epoch.clone());
            }
            "attempt" => {
                turn.attempts.push(Attempt {
                    rpc_id: text(record, "rpcId"),
                    session_id: text(record, "sessionId"),
                    at,
                    accepted: false,
                    dsh_turn: None,
                    layers: record.get("layers").cloned(),
                });
                if !text(record, "sessionId").is_empty() {
                    turn.session_id = text(record, "sessionId");
                }
                if turn.state.is_open() {
                    turn.state = State::Attempted;
                }
            }
            "accepted" => {
                let rpc = text(record, "rpcId");
                if let Some(attempt) = turn.attempts.iter_mut().rev().find(|a| a.rpc_id == rpc) {
                    attempt.accepted = true;
                }
                if turn.state.is_open() || turn.state == State::Paused {
                    turn.state = State::Running;
                }
            }
            "dsh_turn" => {
                let rpc = text(record, "rpcId");
                if let Some(attempt) = turn.attempts.iter_mut().rev().find(|a| a.rpc_id == rpc) {
                    attempt.dsh_turn = record.get("dshTurn").and_then(Value::as_i64);
                }
            }
            "tools" => {
                turn.tools = record
                    .get("tools")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
            }
            "reattach" => turn.reattaching = true,
            "applied" => turn.resolution_applied = true,
            "pause_notified" => {
                turn.pause_notified = true;
                turn.notification_intent = true;
            }
            "resolution_notified" => turn.resolution_notified = true,
            "ended" if turn.state.is_final() => {}
            "unknown" | "resolved" if turn.state.is_final() => {}
            "ended" => {
                turn.state = outcome_state(
                    record
                        .get("outcome")
                        .and_then(Value::as_str)
                        .unwrap_or("failed"),
                );
                turn.outcome_reason = text(record, "reason");
                turn.ended_at = Some(at);
                turn.reattaching = false;
                turn.pause_reason.clear();
                turn.pause_detail.clear();
            }
            "unknown" => {
                turn.state = State::Paused;
                turn.paused_at.get_or_insert(at);
                turn.notification_intent |= record.get("notify") == Some(&json!(true));
                turn.pause_reason = text(record, "reason");
                turn.last_pause_reason = turn.pause_reason.clone();
                turn.pause_detail = text(record, "detail");
                turn.reattaching = false;
            }
            "resolved" => {
                turn.state = State::Resolved;
                turn.resolution = Some(text(record, "action"));
                turn.resolution_by = record
                    .get("by")
                    .and_then(Value::as_str)
                    .unwrap_or("console")
                    .to_string();
                turn.notification_intent |= record.get("by").and_then(Value::as_str).is_some();
                turn.ended_at = Some(at);
                turn.reattaching = false;
                turn.pause_reason.clear();
                turn.pause_detail.clear();
            }
            "verified" => {
                let mut note = json!({"at": at, "verdict": text(record, "verdict"), "detail": text(record, "detail")});
                for field in ["rpcId", "outcome"] {
                    if let Some(value) = record.get(field) {
                        note[field] = value.clone();
                    }
                }
                turn.notes.push(note);
            }
            _ => {}
        }
    }
    (turns, replacements)
}

/// The turn record writer backed by transactional SQLite WAL (`conversations.db`).
#[derive(Clone)]
pub struct Recorder {
    context: RuntimeContext,
    pub id: String,
    pub key: String,
}

pub(crate) const ADMISSION_RESET_STALE_ERR: &str = "turn admission reset epoch changed";

impl Recorder {
    /// Write `begun`. Fails closed: without a durable record the turn must not start.
    #[cfg(test)]
    pub fn begin(
        context: &RuntimeContext,
        key: &str,
        backend: &str,
        reason: &str,
        epoch: &str,
        inbound: &[String],
        resumed_from: Option<&str>,
    ) -> Result<Self, String> {
        Self::begin_with_admission(context, key, backend, reason, epoch, inbound, resumed_from, None)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn begin_with_admission(
        context: &RuntimeContext,
        key: &str,
        backend: &str,
        reason: &str,
        epoch: &str,
        inbound: &[String],
        resumed_from: Option<&str>,
        expected_resets: Option<usize>,
    ) -> Result<Self, String> {
        Self::begin_record_checked(
            context,
            key,
            json!({
                "backend": backend, "reason": reason, "epoch": epoch, "inbound": inbound,
                "resumedFrom": resumed_from,
            }),
            expected_resets,
        )
    }

    pub(crate) fn begin_reserved2(
        context: &RuntimeContext,
        key: &str,
        backend: &str,
        reason: &str,
        epoch: &str,
        inbound: &[String],
    ) -> Result<Self, String> {
        Self::begin_reserved2_with_admission(context, key, backend, reason, epoch, inbound, None)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn begin_reserved2_with_admission(
        context: &RuntimeContext,
        key: &str,
        backend: &str,
        reason: &str,
        epoch: &str,
        inbound: &[String],
        expected_resets: Option<usize>,
    ) -> Result<Self, String> {
        Self::begin_record_checked(
            context,
            key,
            json!({
                "backend": backend, "reason": reason, "epoch": epoch, "inbound": inbound,
                "resumedFrom": null, "mode": crate::config::Mode::Mimic,
            }),
            expected_resets,
        )
    }

    fn begin_record_checked(
        context: &RuntimeContext,
        key: &str,
        mut record: Value,
        expected_resets: Option<usize>,
    ) -> Result<Self, String> {
        let id = mint_id("turn-");
        record["k"] = json!("begun");
        record["turn"] = json!(&id);
        record["t"] = json!(now_ms());
        record["key"] = json!(key);
        let mut conn = open_write(context)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        if let Some(expected) = expected_resets {
            if reset_count_in_tx(&tx, key)? != expected {
                return Err(ADMISSION_RESET_STALE_ERR.to_string());
            }
        }
        apply_json_record_in_tx(&tx, &record)?;
        tx.commit().map_err(db_err)?;
        Ok(Self {
            context: context.clone(),
            id,
            key: key.to_string(),
        })
    }

    pub fn attach(context: &RuntimeContext, id: &str, key: &str) -> Self {
        Self {
            context: context.clone(),
            id: id.to_string(),
            key: key.to_string(),
        }
    }

    fn put(&self, mut record: Value) -> Result<(), String> {
        record["turn"] = json!(self.id);
        record["t"] = json!(now_ms());
        apply_json_record(&self.context, &record)
    }

    pub fn started(&self) -> Result<(), String> {
        self.put(json!({"k": "started"}))
    }

    pub(crate) fn set_budget(&self, at: i64, deadline: i64, cap_ms: i64, ceiling: i64) -> Result<(), String> {
        let mut conn = open_write(&self.context)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        let record = json!({
            "k": "budget",
            "turn": self.id,
            "t": at,
            "deadline": deadline,
            "capMs": cap_ms,
            "ceiling": ceiling,
        });
        apply_json_record_in_tx(&tx, &record)?;
        tx.commit().map_err(db_err)?;
        Ok(())
    }

    pub fn wake_claim(&self, claim: &Value) -> Result<(), String> {
        self.put(json!({"k": "wake_claim", "claim": claim}))
    }

    pub fn epoch(&self, epoch: &str) -> Result<(), String> {
        self.put(json!({"k": "epoch", "epoch": epoch}))
    }

    /// Must succeed before model execution starts.
    #[cfg(test)]
    pub fn attempt(&self, rpc_id: &str, session_id: &str) -> Result<(), String> {
        self.attempt_with_layers(rpc_id, session_id, None)
    }

    /// `attempt` carrying a layered briefing's per-layer item counts (`{injected, cut}`, `briefing::Counts`).
    pub fn attempt_with_layers(
        &self,
        rpc_id: &str,
        session_id: &str,
        layers: Option<&Value>,
    ) -> Result<(), String> {
        let mut record = json!({"k": "attempt", "rpcId": rpc_id, "sessionId": session_id});
        if let Some(layers) = layers {
            record["layers"] = layers.clone();
        }
        self.put(record)
    }

    pub fn accepted(&self, rpc_id: &str) -> Result<(), String> {
        self.put(json!({"k": "accepted", "rpcId": rpc_id}))
    }

    #[cfg(test)]
    pub fn tools(&self, tools: Vec<Value>) -> Result<(), String> {
        self.put(json!({"k": "tools", "tools": tools}))
    }

    pub fn end(&self, outcome: &str, reason: &str) -> Result<(), String> {
        self.end_inner(
            open_write(&self.context)?,
            outcome,
            reason,
            if outcome == "cancelled" {
                "cancel-requested"
            } else {
                "completion-observed"
            },
            None,
        )
    }

    /// Revocation retains its pending record on contention. Never wait for a
    /// ledger writer while the restore and interaction gates are held.
    pub(crate) fn try_cancel_revoked(&self, reason: &str) -> Result<(), String> {
        self.end_inner(
            crate::harness::store::try_open_write_connection(&self.context)?,
            "cancelled",
            reason,
            "cancel-requested",
            None,
        )
    }

    /// Includes clean observation sleep, which is completed but owned by cancellation.
    pub fn end_cancellation(&self, outcome: &str, reason: &str) -> Result<(), String> {
        self.end_inner(open_write(&self.context)?, outcome, reason, "cancel-requested", None)
    }

    /// Recovery may settle a crashed owner's claim only with its owned outcome. A stale
    /// verdict or terminal race is an error, so its caller cannot replay input after a no-op.
    pub fn end_reconciled(&self, outcome: &str, reason: &str) -> Result<(), String> {
        self.end_inner(open_write(&self.context)?, outcome, reason, "reconciled", None)
    }

    /// Accept a classified result and commit it as this attempt's terminal outcome atomically.
    pub fn end_attempt(&self, rpc_id: &str, outcome: &str, reason: &str) -> Result<(), String> {
        self.end_inner(open_write(&self.context)?, outcome, reason, "completion-observed", Some(rpc_id))
    }

    fn load_turn_in_tx(&self, tx: &Transaction<'_>) -> Result<Option<Turn>, String> {
        Ok(load_turns_from_conn(tx, Some(("id=?1", &self.id)))?.into_iter().next())
    }

    fn end_inner(
        &self,
        conn: Connection,
        outcome: &str,
        reason: &str,
        owner: &str,
        rpc_id: Option<&str>,
    ) -> Result<(), String> {
        self.end_checked(conn, outcome, reason, owner, rpc_id, None)
    }

    fn end_checked(
        &self,
        mut conn: Connection,
        outcome: &str,
        reason: &str,
        owner: &str,
        rpc_id: Option<&str>,
        boundary: Option<(&str, Option<i64>)>,
    ) -> Result<(), String> {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        let current = self.load_turn_in_tx(&tx)?;
        if let Some((epoch, cutoff)) = boundary {
            let turn = current.as_ref().ok_or("access turn missing")?;
            if turn.key != self.key || turn.epoch != epoch || cutoff.is_some_and(|seq| turn.begun_order >= seq) {
                return Err("access turn identity conflict".into());
            }
        }
        if let Some(turn) = current {
            if turn.state.is_final() {
                return if owner == "reconciled" {
                    Err("turn already finalized; recovery must re-read".into())
                } else {
                    Ok(())
                };
            }
            if let Some(rpc_id) = rpc_id {
                if turn.last_rpc_id() != Some(rpc_id)
                    || turn
                        .notes
                        .iter()
                        .any(|n| n["verdict"] == "completion-rejected" && n["rpcId"] == rpc_id)
                {
                    return Err("completion belongs to a rejected or different attempt".into());
                }
            }
            if let Some((claim, detail)) = turn.finalization_claim() {
                let note = turn.finalization_note().unwrap();
                if owner == "cancel-requested"
                    && claim == "completion-observed"
                    && note["rpcId"].is_string()
                {
                    if let Some(intent) = turn.notes.iter().find(|n| n["verdict"] == "cancel-requested") {
                        if intent["detail"] != reason
                            || outcome
                                != if reason == "observationSleep" {
                                    "completed"
                                } else {
                                    "cancelled"
                                }
                        {
                            return Ok(());
                        }
                    }
                    if !turn.notes.iter().any(|n| {
                        n["verdict"] == "cancellation-ready" && n["rpcId"] == note["rpcId"]
                    }) {
                        let rec = json!({
                            "k": "verified", "turn": self.id, "t": now_ms(),
                            "verdict": "cancellation-ready", "rpcId": note["rpcId"],
                            "outcome": outcome, "detail": reason
                        });
                        apply_json_record_in_tx(&tx, &rec)?;
                        tx.commit().map_err(db_err)?;
                    }
                    return Ok(());
                }
                if owner == "completion-observed"
                    && claim == owner
                    && note["rpcId"].is_string()
                    && note["rpcId"].as_str() != rpc_id
                {
                    return Err("completion acceptance requires its attempt id".into());
                }
                let compatible = if claim == "completion-observed" {
                    matches!(outcome, "completed" | "failed")
                } else {
                    outcome
                        == if detail == "observationSleep" {
                            "completed"
                        } else {
                            "cancelled"
                        }
                        && reason == detail
                };
                if owner == "reconciled" {
                    if !compatible {
                        return Err("finalization claim changed; recovery must re-read".into());
                    }
                } else if claim != owner || !compatible {
                    return Ok(());
                }
            }
        }
        let rec = json!({
            "k": "ended", "turn": self.id, "t": now_ms(),
            "outcome": outcome, "reason": reason
        });
        apply_json_record_in_tx(&tx, &rec)?;
        tx.commit().map_err(db_err)?;
        Ok(())
    }

    pub fn unknown(&self, reason: &str, detail: &str) -> Result<(), String> {
        self.put(json!({"k": "unknown", "reason": reason, "detail": detail, "notify": true}))
    }

    #[cfg(test)]
    pub fn observe_completion(&self, rpc_id: &str) -> Result<(), String> {
        self.claim("completion-observed", "DSH completed", Some(rpc_id))
    }

    #[cfg(test)]
    pub fn release_completion(&self, rpc_id: &str) -> Result<(), String> {
        let mut conn = open_write(&self.context)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        let Some(turn) = self.load_turn_in_tx(&tx)? else {
            return Ok(());
        };
        if turn.state.is_final()
            || turn.last_rpc_id() != Some(rpc_id)
            || !turn
                .notes
                .iter()
                .any(|n| n["verdict"] == "completion-observed" && n["rpcId"] == rpc_id)
        {
            return Ok(());
        }
        if !turn
            .notes
            .iter()
            .any(|n| n["verdict"] == "completion-rejected" && n["rpcId"] == rpc_id)
        {
            let rec = json!({
                "k": "verified", "turn": self.id, "t": now_ms(),
                "verdict": "completion-rejected", "rpcId": rpc_id, "detail": "result rejected"
            });
            apply_json_record_in_tx(&tx, &rec)?;
        }
        if let Some(ready) = turn
            .notes
            .iter()
            .find(|n| n["verdict"] == "cancellation-ready" && n["rpcId"] == rpc_id)
        {
            let rec = json!({
                "k": "ended", "turn": self.id, "t": now_ms(),
                "outcome": ready["outcome"], "reason": ready["detail"]
            });
            apply_json_record_in_tx(&tx, &rec)?;
        }
        tx.commit().map_err(db_err)?;
        Ok(())
    }

    pub fn verified(&self, verdict: &str, detail: &str) -> Result<(), String> {
        if !matches!(verdict, "completion-observed" | "cancel-requested") {
            return self.put(json!({"k": "verified", "verdict": verdict, "detail": detail}));
        }
        self.claim(verdict, detail, None)
    }

    fn claim(&self, verdict: &str, detail: &str, rpc_id: Option<&str>) -> Result<(), String> {
        let mut conn = open_write(&self.context)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        if let Some(turn) = self.load_turn_in_tx(&tx)? {
            if turn.state.is_final() || (rpc_id.is_some() && rpc_id != turn.last_rpc_id()) {
                return Ok(());
            }
            if let Some(note) = turn.finalization_note() {
                if verdict != "cancel-requested"
                    || note["verdict"] != "completion-observed"
                    || !note["rpcId"].is_string()
                    || turn.notes.iter().any(|n| n["verdict"] == "cancel-requested")
                {
                    return Ok(());
                }
            }
        }
        let mut record = json!({
            "k": "verified", "turn": self.id, "t": now_ms(),
            "verdict": verdict, "detail": detail
        });
        if let Some(rpc_id) = rpc_id {
            record["rpcId"] = json!(rpc_id);
        }
        apply_json_record_in_tx(&tx, &record)?;
        tx.commit().map_err(db_err)?;
        Ok(())
    }

    pub fn applied(&self) -> Result<(), String> {
        self.put(json!({"k": "applied"}))
    }

    #[cfg(test)]
    pub fn resolved(&self, action: &str) -> Result<(), String> {
        self.resolved_by(action, "console")
    }

    #[cfg(test)]
    pub fn resolved_by(&self, action: &str, by: &str) -> Result<(), String> {
        self.put(json!({"k": "resolved", "action": action, "by": by}))
    }

    /// Atomically resolve a paused turn inside `BEGIN IMMEDIATE`, checking state == Paused.
    pub(crate) fn try_resolve_paused(
        &self,
        action: &str,
        by: &str,
        confirmed: bool,
        auto_check: Option<impl FnOnce(&Turn) -> bool>,
    ) -> Result<(), (u16, String)> {
        let mut conn = open_write(&self.context).map_err(|e| (503, e))?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| (503, db_err(e)))?;
        let turn = self
            .load_turn_in_tx(&tx)
            .map_err(|e| (503, e))?
            .ok_or_else(|| (404, "回合不存在".to_string()))?;
        if turn.state != State::Paused {
            return Err((
                409,
                format!(
                    "回合当前状态为 {}，只有暂停的回合可以处理",
                    turn.state.label()
                ),
            ));
        }
        if let Some(check) = auto_check {
            if !check(&turn) {
                return Err((409, "尚未到自动放弃时间".to_string()));
            }
        }
        if action == "retry" {
            if let Some((claim, _)) = turn.finalization_claim() {
                return Err((
                    409,
                    format!("该回合已有终态声明（{claim}），不能重试；请使用 abandon 关闭"),
                ));
            }
        }
        if action == "retry" && turn.pause_reason == "send-unresolved" && !confirmed {
            return Err((409, "该回合有发送结果未知的消息，重试可能重复发送；确认可以接受后请带 confirm:true 再次提交".to_string()));
        }
        let rec = json!({
            "k": "resolved", "turn": self.id, "t": now_ms(),
            "action": action, "by": by
        });
        apply_json_record_in_tx(&tx, &rec).map_err(|e| (500, e))?;
        tx.commit().map_err(|e| (500, db_err(e)))?;
        Ok(())
    }

    /// Atomically claim a pause or resolution notice inside `BEGIN IMMEDIATE`.
    /// Returns `Ok(true)` if this caller won the claim, `Ok(false)` if already notified or inapplicable.
    pub(crate) fn claim_notified(&self, resolved: bool) -> Result<bool, String> {
        let mut conn = open_write(&self.context)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        let Some(turn) = self.load_turn_in_tx(&tx)? else {
            return Ok(false);
        };
        if resolved {
            if !turn.state.is_final() || turn.paused_at.is_none() || turn.resolution_notified {
                return Ok(false);
            }
        } else if turn.paused_at.is_none() || turn.pause_notified {
            return Ok(false);
        }
        let rec = json!({
            "k": if resolved { "resolution_notified" } else { "pause_notified" },
            "turn": self.id,
            "t": now_ms()
        });
        apply_json_record_in_tx(&tx, &rec)?;
        tx.commit().map_err(db_err)?;
        Ok(true)
    }
}

/// Terminal admission expiry owns the held inbound even though no turn began for it.
pub(crate) fn ended_hold(record: &Value) -> bool {
    record["k"] == "ended" && record["held"] == true
}

/// Inbound events whose turn was refused because the conversation had a paused or recovering
/// turn (`held`), excluding holds that ended at admission or were handed back (`requeued`).
pub fn held_events(records: &[Value], key: &str) -> Vec<String> {
    let mut held: Vec<String> = Vec::new();
    for record in records {
        let matches_key = record.get("key").and_then(Value::as_str) == Some(key);
        let events = || -> Vec<String> {
            record
                .get("inbound")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                .unwrap_or_default()
        };
        match record.get("k").and_then(Value::as_str) {
            Some("held") if matches_key => held.extend(events()),
            _ if matches_key && (record["k"] == "requeued" || ended_hold(record)) => {
                let done = events();
                held.retain(|e| !done.contains(e));
            }
            Some("reset") if is_reset_of(record, key) => held.clear(),
            _ => {}
        }
    }
    held
}

pub fn blocking_turn<'a>(turns: &'a [Turn], key: &str) -> Option<&'a Turn> {
    turns
        .iter()
        .find(|t| t.key == key && (t.state == State::Paused || t.state.is_open()))
}

pub(crate) fn blocking_turn_for(context: &RuntimeContext, key: &str) -> Result<Option<Turn>, String> {
    let records = match open_read_source(context)? {
        ReadSource::Sqlite(conn) => {
            let id: Option<String> = conn
                .query_row(
                    "SELECT id FROM turn_ledger_turns
                     WHERE key=?1 AND state IN ('begun','attempted','running','paused')
                     ORDER BY begun_order ASC LIMIT 1",
                    [key],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_err)?;
            return match id {
                Some(id) => Ok(load_turns_from_conn(&conn, Some(("id=?1", &id)))?.into_iter().next()),
                None => Ok(None),
            };
        }
        ReadSource::LegacyJsonl(records) => records,
    };
    let (turns, _) = fold(&records);
    Ok(blocking_turn(&turns, key).cloned())
}

pub fn batches_of_turn(
    turn: &Turn,
    next_begin: Option<i64>,
    outbox: &[Value],
) -> Vec<crate::send_outbox::Batch> {
    let until = turn.ended_at.or(next_begin).unwrap_or(i64::MAX);
    outbox
        .iter()
        .filter(|r| r.get("k").and_then(Value::as_str) == Some("intent"))
        .filter(|r| r.get("key").and_then(Value::as_str) == Some(turn.key.as_str()))
        .filter(|r| {
            r.get("epoch")
                .and_then(Value::as_str)
                .is_some_and(|e| turn.epochs.iter().any(|x| x == e))
        })
        .filter(|r| {
            let t = r.get("t").and_then(Value::as_i64).unwrap_or(0);
            t >= turn.begun_at && t <= until
        })
        .filter_map(|r| r.get("batch").and_then(Value::as_str))
        .filter_map(|id| crate::send_outbox::fold_batch(outbox, id))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(kind: &str, turn: &str, t: i64, extra: Value) -> Value {
        let mut value = json!({"k": kind, "turn": turn, "t": t});
        if let (Some(o), Some(e)) = (value.as_object_mut(), extra.as_object()) {
            for (k, v) in e {
                o.insert(k.clone(), v.clone());
            }
        }
        value
    }

    fn begun(turn: &str, t: i64) -> Value {
        rec(
            "begun",
            turn,
            t,
            json!({"key": "group:1", "epoch": "e1", "inbound": ["group:1|message:7"], "reason": "atMention"}),
        )
    }

    fn ledger_root(tag: &str) -> (std::path::PathBuf, RuntimeContext) {
        let root = crate::install_root::development_root(std::env::temp_dir().join(mint_id(tag)));
        for dir in ["config", "data", "resources", "user/dsh"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(
            root.join("config/config.json"),
            r#"{"consoleToken":"synthetic-review-token-abcdefghij"}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            r#"{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#,
        )
        .unwrap();
        std::fs::write(root.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        (root, context)
    }

    #[test]
    fn a_crash_torn_prefix_is_skipped_at_the_tail_and_after_a_later_append() {
        let (root, context) = ledger_root("her-ledger-torn-");
        let path = root.join("data").join(LEGACY_LEDGER_FILE);
        std::fs::write(
            &path,
            format!("{}\n{{\"k\":\"attempt\",\"turn\":\"t1\",\"t\":1\n", begun("t1", 10)),
        )
        .unwrap();
        assert_eq!(
            read_turns(&context).expect("a torn tail is not a read error").len(),
            1
        );
        // Mid-file corruption must fail closed during migration without deleting the JSONL.
        std::fs::write(&path, format!("{}\nnot json\n{}\n", begun("t1", 10), begun("t2", 12))).unwrap();
        assert!(crate::harness::store::Store::open(&context).is_err());
        assert!(path.exists(), "failed migration must leave legacy JSONL intact");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_cancellation_request_defers_completion_until_authority_is_revoked() {
        let (root, context) = ledger_root("her-ledger-cancel-pending-");
        let turn = Recorder::begin(&context, "group:1", "dsh", "atMention", "e1", &[], None).unwrap();
        let control = Recorder::attach(&context, &turn.id, &turn.key);
        control.verified("cancel-requested", "turnTimeout").unwrap();
        turn.end("completed", "ok").unwrap();
        turn.end("failed", "collector timeout").unwrap();
        let before = read_turn(&context, &turn.id).unwrap().unwrap();
        assert!(before.state.is_open());
        control.end("cancelled", "turnTimeout").unwrap();
        turn.end("completed", "late end").unwrap();
        let after = read_turn(&context, &turn.id).unwrap().unwrap();
        assert_eq!(after.state, State::Cancelled);
        assert_eq!(after.outcome_reason, "turnTimeout");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn completed_observation_and_cancellation_intent_keep_the_first_decision() {
        for completion_first in [true, false] {
            let (root, context) = ledger_root("her-ledger-completed-observation-");
            let turn = Recorder::begin(&context, "group:1", "dsh", "atMention", "e1", &[], None).unwrap();
            let control = Recorder::attach(&context, &turn.id, &turn.key);
            if completion_first {
                turn.verified("completion-observed", "DSH completed").unwrap();
                control.verified("cancel-requested", "turnTimeout").unwrap();
            } else {
                control.verified("cancel-requested", "turnTimeout").unwrap();
                turn.verified("completion-observed", "DSH completed").unwrap();
            }
            control.end("cancelled", "turnTimeout").unwrap();
            let held = read_turn(&context, &turn.id).unwrap().unwrap();
            if completion_first {
                assert!(held.state.is_open(), "completion bookkeeping is pending");
            }
            turn.end("completed", "ok").unwrap();
            let final_turn = read_turn(&context, &turn.id).unwrap().unwrap();
            assert_eq!(
                final_turn.state,
                if completion_first {
                    State::Completed
                } else {
                    State::Cancelled
                }
            );
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn hf136_fix1_stale_recovery_cannot_override_a_new_cancellation_claim() {
        let (root, context) = ledger_root("hf136-fix1-recovery-race-");
        let turn = Recorder::begin(&context, "group:136", "dsh", "test", "epoch", &[], None).unwrap();
        let recovery = Recorder::attach(&context, &turn.id, &turn.key);
        turn.clone().verified("cancel-requested", "turnTimeout").unwrap();
        let result = recovery.end_reconciled("resumed", "old verdict");
        let loaded = read_turn(&context, &turn.id).unwrap().unwrap();
        std::fs::remove_dir_all(root).unwrap();
        assert!(result.is_err(), "an old recovery verdict must retry under the current claim before replay");
        assert!(loaded.state.is_open());
    }

    #[test]
    fn hf136_fix1_first_observation_owns_terminal_in_both_race_orders() {
        for completion_first in [true, false] {
            for sleep in [true, false] {
                let (root, context) = ledger_root("hf136-fix1-race-");
                let collector = Recorder::begin(&context, "group:136", "dsh", "test", "epoch", &[], None).unwrap();
                let control = Recorder::attach(&context, &collector.id, &collector.key);
                let reason = if sleep { "observationSleep" } else { "turnTimeout" };
                if completion_first {
                    collector.verified("completion-observed", "DSH completed").unwrap();
                    control.verified("cancel-requested", reason).unwrap();
                } else {
                    control.verified("cancel-requested", reason).unwrap();
                    collector.verified("completion-observed", "DSH completed").unwrap();
                }
                if completion_first {
                    control.end_cancellation(if sleep { "completed" } else { "cancelled" }, reason).unwrap();
                } else {
                    collector.end("completed", "ok").unwrap();
                }
                collector.tools(vec![]).unwrap();
                if completion_first {
                    collector.end("completed", "ok").unwrap();
                } else {
                    control.end_cancellation(if sleep { "completed" } else { "cancelled" }, reason).unwrap();
                }
                let terminal = read_turn(&context, &collector.id).unwrap().unwrap();
                assert_eq!(terminal.outcome_reason, if completion_first { "ok" } else { reason });
                assert_eq!(
                    terminal.state,
                    if completion_first || sleep {
                        State::Completed
                    } else {
                        State::Cancelled
                    }
                );
                assert_eq!(
                    terminal
                        .notes
                        .iter()
                        .filter(|n| matches!(n["verdict"].as_str(), Some("completion-observed" | "cancel-requested")))
                        .count(),
                    1
                );
                assert!(!terminal.state.is_open());
                std::fs::remove_dir_all(root).unwrap();
            }
        }
    }

    #[test]
    fn hf136_fix2_scoped_completion_keeps_both_round1_race_orders() {
        for completion_first in [true, false] {
            for sleep in [true, false] {
                let (root, context) = ledger_root("hf136-fix2-scoped-race-");
                let collector = Recorder::begin(&context, "group:136", "dsh", "test", "epoch", &[], None).unwrap();
                collector.attempt("rpc-1", "sid").unwrap();
                let control = Recorder::attach(&context, &collector.id, &collector.key);
                let reason = if sleep { "observationSleep" } else { "turnTimeout" };
                let outcome = if sleep { "completed" } else { "cancelled" };
                if completion_first {
                    collector.observe_completion("rpc-1").unwrap();
                    control.verified("cancel-requested", reason).unwrap();
                    control.end_cancellation(outcome, reason).unwrap();
                    assert!(read_turn(&context, &collector.id).unwrap().unwrap().state.is_open());
                    collector.end_attempt("rpc-1", "completed", "ok").unwrap();
                } else {
                    control.verified("cancel-requested", reason).unwrap();
                    collector.observe_completion("rpc-1").unwrap();
                    collector.end_attempt("rpc-1", "completed", "ok").unwrap();
                    control.end_cancellation(outcome, reason).unwrap();
                }
                let turn = read_turn(&context, &collector.id).unwrap().unwrap();
                assert_eq!(turn.state, outcome_state(if completion_first { "completed" } else { outcome }));
                assert_eq!(turn.outcome_reason, if completion_first { "ok" } else { reason });
                assert!(blocking_turn_for(&context, &collector.key).unwrap().is_none());
                std::fs::remove_dir_all(root).unwrap();
            }
        }
    }

    #[test]
    fn concurrent_attached_recorders_write_only_one_end() {
        let (root, context) = ledger_root("her-ledger-one-end-");
        let turn = Recorder::begin(&context, "group:1", "dsh", "atMention", "e1", &[], None).unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let workers: Vec<_> = (0..8)
            .map(|_| {
                let writer = Recorder::attach(&context, &turn.id, &turn.key);
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    writer.end("completed", "ok").unwrap();
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
        Recorder::attach(&context, &turn.id, &turn.key)
            .end("cancelled", "late cancel")
            .unwrap();
        let loaded = read_turn(&context, &turn.id).unwrap().unwrap();
        assert_eq!(loaded.state, State::Completed);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn hf136_fix2_rejection_and_cap_settlement_commute_including_sleep() {
        for release_first in [true, false] {
            for sleep in [true, false] {
                let (root, context) = ledger_root("hf136-fix2-rejection-race-");
                let collector = Recorder::begin(&context, "group:136", "dsh", "test", "epoch", &[], None).unwrap();
                collector.attempt("rpc-1", "sid").unwrap();
                collector.observe_completion("rpc-1").unwrap();
                let control = Recorder::attach(&context, &collector.id, &collector.key);
                let reason = if sleep { "observationSleep" } else { "turnTimeout" };
                let outcome = if sleep { "completed" } else { "cancelled" };
                control.verified("cancel-requested", reason).unwrap();
                if release_first {
                    collector.release_completion("rpc-1").unwrap();
                }
                control.end_cancellation(outcome, reason).unwrap();
                if !release_first {
                    collector.release_completion("rpc-1").unwrap();
                }
                collector.release_completion("rpc-1").unwrap();
                collector.end("failed", "rejected result").unwrap();
                let turn = read_turn(&context, &collector.id).unwrap().unwrap();
                assert_eq!(turn.state, outcome_state(outcome));
                assert_eq!(turn.outcome_reason, reason);
                assert!(blocking_turn_for(&context, &collector.key).unwrap().is_none());
                std::fs::remove_dir_all(root).unwrap();
            }
        }
    }

    #[test]
    fn hf136_fix2_a_stale_attempt_cannot_release_or_accept_its_successor() {
        let (root, context) = ledger_root("hf136-fix2-attempt-id-");
        let turn = Recorder::begin(&context, "group:136", "dsh", "test", "epoch", &[], None).unwrap();
        turn.attempt("rpc-1", "sid").unwrap();
        turn.observe_completion("rpc-1").unwrap();
        turn.release_completion("rpc-1").unwrap();
        assert_eq!(
            read_turn(&context, &turn.id).unwrap().unwrap().finalization_claim(),
            None
        );
        assert!(turn.end_attempt("rpc-1", "completed", "rejected result").is_err());
        turn.attempt("rpc-2", "sid").unwrap();
        turn.observe_completion("rpc-2").unwrap();
        turn.release_completion("rpc-1").unwrap();
        assert!(turn.end_attempt("rpc-1", "completed", "stale result").is_err());
        assert!(turn.end("completed", "unscoped result").is_err());
        turn.end_attempt("rpc-2", "completed", "ok").unwrap();
        let final_turn = read_turn(&context, &turn.id).unwrap().unwrap();
        assert_eq!(final_turn.state, State::Completed);
        assert_eq!(final_turn.outcome_reason, "ok");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn try_resolve_paused_rejects_retry_with_finalization_claim_and_allows_abandon() {
        for (verdict, detail) in [
            ("cancel-requested", "turnTimeout"),
            ("cancel-requested", "observationSleep"),
            ("completion-observed", "turn completed"),
        ] {
            let _fixture = crate::runtime::tests::runtime_fixture(
                std::env::temp_dir().join(mint_id("finalization-claim-retry-")),
                &json!({"consoleToken":"synthetic-review-token-abcdefghij"}),
                &json!({"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}),
            );
            let context = RuntimeContext::from_root(&_fixture.0).unwrap();
            let turn = Recorder::begin(&context, "group:136", "harness", "atMention", "epoch", &[], None).unwrap();
            turn.attempt("rpc-1", "sid").unwrap();
            turn.verified(verdict, detail).unwrap();
            turn.unknown("send-unresolved", "outbox unreadable").unwrap();
            assert_eq!(
                turn.try_resolve_paused("retry", "console", true, None::<fn(&Turn) -> bool>)
                    .unwrap_err()
                    .0,
                409,
                "confirmed retry must fail for finalization claim {verdict}/{detail}"
            );
            assert_eq!(
                turn.try_resolve_paused("retry", "console", false, None::<fn(&Turn) -> bool>)
                    .unwrap_err()
                    .0,
                409
            );
            assert_eq!(
                read_turn(&context, &turn.id).unwrap().unwrap().state,
                State::Paused
            );
            turn.try_resolve_paused("abandon", "console", false, None::<fn(&Turn) -> bool>)
                .unwrap();
            let resolved = read_turn(&context, &turn.id).unwrap().unwrap();
            assert_eq!(resolved.state, State::Resolved);
            assert_eq!(resolved.resolution.as_deref(), Some("abandon"));
        }

        // Control: paused send-unresolved turn without a finalization claim still requires confirm:true then allows retry.
        let _fixture = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(mint_id("finalization-claim-retry-control-")),
            &json!({"consoleToken":"synthetic-review-token-abcdefghij"}),
            &json!({"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}),
        );
        let context = RuntimeContext::from_root(&_fixture.0).unwrap();
        let turn = Recorder::begin(&context, "group:136", "harness", "atMention", "epoch", &[], None).unwrap();
        turn.attempt("rpc-1", "sid").unwrap();
        turn.unknown("send-unresolved", "outbox unreadable").unwrap();
        assert_eq!(
            turn.try_resolve_paused("retry", "console", false, None::<fn(&Turn) -> bool>)
                .unwrap_err()
                .0,
            409
        );
        turn.try_resolve_paused("retry", "console", true, None::<fn(&Turn) -> bool>)
            .unwrap();
        let resolved = read_turn(&context, &turn.id).unwrap().unwrap();
        assert_eq!(resolved.state, State::Resolved);
        assert_eq!(resolved.resolution.as_deref(), Some("retry"));
    }

    #[test]
    fn hf136_independent_writers_emit_one_terminal_record() {
        let (root, context) = ledger_root("hf136-terminal-");
        let turn = Recorder::begin(&context, "group:136", "dsh", "test", "epoch", &[], None).unwrap();
        let collector = Recorder::attach(&context, &turn.id, &turn.key);
        turn.end("cancelled", "turnTimeout").unwrap();
        collector.end("completed", "ok").unwrap();
        collector.end("failed", "late failure").unwrap();
        let turns = read_turns(&context).unwrap();
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].state, State::Cancelled);
        assert!(blocking_turn(&turns, &turn.key).is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn minted_ids_are_unique() {
        assert_ne!(mint_id("turn-"), mint_id("turn-"));
        assert!(mint_id("rpc-").starts_with("rpc-"));
    }

    #[test]
    fn an_attempt_carries_the_briefing_layer_counts_and_persists_unchanged() {
        let (root, context) = ledger_root("her-ledger-layers-");
        let turn = Recorder::begin(&context, "group:1", "dsh", "atMention", "e1", &[], None).unwrap();
        let layers = json!({"injected":{"identity":1,"relationship":0,"conversation":2,"material":1},
            "cut":{"identity":0,"relationship":0,"conversation":0,"material":0}});
        turn.attempt_with_layers("r1", "s1", Some(&layers)).unwrap();
        turn.attempt("r2", "s1").unwrap();
        let loaded = read_turn(&context, &turn.id).unwrap().unwrap();
        assert_eq!(loaded.attempts.len(), 2);
        assert_eq!(loaded.attempts[0].layers.as_ref(), Some(&layers));
        assert!(loaded.attempts[1].layers.is_none());
        assert_eq!(loaded.state, State::Attempted);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ticket385_recorder_writes_sqlite_without_jsonl_and_readonly_never_creates_db() {
        let (root, context) = ledger_root("her-385-sqlite-");
        assert!(read_turns(&context).unwrap().is_empty());
        assert_eq!(reset_count(&context, "group:1").unwrap(), 0);
        assert!(!root.join("data/conversations.db").exists(), "read-only checks must never create conversations.db");

        let turn = Recorder::begin(&context, "group:1", "harness", "atMention", "e1", &["group:1|message:7".into()], None).unwrap();
        turn.attempt("rpc-1", "sess-1").unwrap();
        turn.accepted("rpc-1").unwrap();
        turn.end("completed", "ok").unwrap();
        assert!(!root.join("data/turn-ledger.jsonl").exists(), "live writes must not create turn-ledger.jsonl");
        assert!(root.join("data/conversations.db").exists(), "live writes must persist in conversations.db");

        let turns = read_turns(&context).unwrap();
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].id, turn.id);
        assert_eq!(turns[0].state, State::Completed);
        assert_eq!(turns[0].attempts.len(), 1);
        assert!(turns[0].attempts[0].accepted);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn service_loss_repair_claim_version_survives_import_and_live_snapshot_restore() {
        let (root, context) = ledger_root("repair-version-");
        let claim = json!({"at":10, "version":17, "previous":{"wakeConfig":{"confirmedAt":1}},
            "futureMetadata":{"source":"private-repair-fixture"}});
        let rows = [
            json!({"k":"begun","turn":"prior","key":"group:1","t":10,"backend":"harness",
                "mode":"reserved2","reason":"timeout","epoch":"prior","inbound":[]}),
            json!({"k":"wake_claim","turn":"prior","t":11,"claim":claim}),
        ];
        let lines = rows.iter().map(Value::to_string).collect::<Vec<_>>().join("\n") + "\n";
        std::fs::write(root.join("data/turn-ledger.jsonl"), lines).unwrap();
        let check = || {
            let turn = read_turn(&context, "prior").unwrap().unwrap();
            assert_eq!(turn.wake_claim.as_ref(), Some(&claim));
            assert!(!turn.to_json().to_string().contains("private-repair-fixture"));
        };
        check();
        drop(crate::harness::store::Store::open(&context).unwrap());
        check();
        let snapshot = snapshot_live(&context).unwrap();
        restore_live_snapshot(&context, &snapshot, true).unwrap();
        check();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ticket385_one_time_migration_imports_jsonl_and_reported_then_retires_files() {
        let (root, context) = ledger_root("her-385-migrate-");
        let ledger_path = root.join("data/turn-ledger.jsonl");
        let reported_path = root.join("data/recovery-reported.json");
        let lines = [
            json!({"k":"begun","turn":"t-legacy-1","t":100,"key":"group:1","backend":"harness","mode":"reserved2","reason":"atMention","epoch":"e1","inbound":["group:1|message:1"]}).to_string(),
            json!({"k":"budget","turn":"t-legacy-1","t":101,"deadline":5000,"capMs":1000,"ceiling":9000}).to_string(),
            json!({"k":"started","turn":"t-legacy-1","t":102}).to_string(),
            json!({"k":"unknown","turn":"t-legacy-1","t":103,"reason":"send-unresolved","detail":"legacy pause","notify":true}).to_string(),
            json!({"k":"reset","t":104,"key":"group:2"}).to_string(),
            json!({"k":"held","t":105,"key":"group:3","inbound":["group:3|message:9"],"reason":"atMention","blockedBy":"other"}).to_string(),
            json!({"k":"replaced","t":106,"key":"group:1","oldSession":"s1","newSession":"s2","reason":"rotated"}).to_string(),
            r#"{"k":"attempt","turn":"t-legacy-1","t":10"#.to_string(),
        ];
        std::fs::write(&ledger_path, lines.join("\n") + "\n").unwrap();
        std::fs::write(&reported_path, serde_json::to_string(&vec!["evt-legacy-1", "evt-legacy-2"]).unwrap()).unwrap();

        let store = crate::harness::store::Store::open(&context).unwrap();
        assert!(!ledger_path.exists(), "legacy turn-ledger.jsonl must be retired after SQLite commit");
        assert!(!reported_path.exists(), "legacy recovery-reported.json must be retired after SQLite commit");
        drop(store);

        let conn = rusqlite::Connection::open(root.join("data/conversations.db")).unwrap();
        let state: String = conn.query_row("SELECT state FROM turn_ledger_turns WHERE id='t-legacy-1'", [], |r| r.get(0)).unwrap();
        assert_eq!(state, "paused");
        let reported_count: i64 = conn.query_row("SELECT COUNT(*) FROM recovery_reported", [], |r| r.get(0)).unwrap();
        assert_eq!(reported_count, 2);
        let reset_count_val: i64 = conn.query_row("SELECT COUNT(*) FROM turn_ledger_resets WHERE key='group:2'", [], |r| r.get(0)).unwrap();
        assert_eq!(reset_count_val, 1);
        let held_count: i64 = conn.query_row("SELECT COUNT(*) FROM turn_ledger_held WHERE conversation='group:3'", [], |r| r.get(0)).unwrap();
        assert_eq!(held_count, 1);
        let repl_count: i64 = conn.query_row("SELECT COUNT(*) FROM turn_ledger_replacements WHERE key='group:1'", [], |r| r.get(0)).unwrap();
        assert_eq!(repl_count, 1);
        drop(conn);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn item17_read_only_rechecks_sqlite_when_migration_retires_legacy_files() {
        let (root1, ctx1) = ledger_root("her-item17-race-turns-");
        std::fs::write(
            root1.join("data/turn-ledger.jsonl"),
            format!(
                "{}\n",
                json!({"k":"begun","turn":"t-race-1","t":100,"key":"group:1","backend":"harness","mode":"reserved2","reason":"atMention","epoch":"e1","inbound":["group:1|message:1"]})
            ),
        )
        .unwrap();
        let hook_ctx1 = ctx1.clone();
        AFTER_MIGRATION_MISS_HOOK.with(|h| {
            *h.borrow_mut() = Some(Box::new(move || {
                let _ = crate::harness::store::Store::open(&hook_ctx1).unwrap();
            }));
        });
        let blocking = blocking_turn_for(&ctx1, "group:1").unwrap();
        std::fs::remove_dir_all(&root1).unwrap();
        assert_eq!(
            blocking.as_ref().map(|t| t.id.as_str()),
            Some("t-race-1"),
            "blocking_turn_for must re-check SQLite v3 after concurrent migration retires turn-ledger.jsonl"
        );

        let (root2, ctx2) = ledger_root("her-item17-race-reported-");
        std::fs::write(
            root2.join("data/recovery-reported.json"),
            r#"["group:1|message:race-1"]"#,
        )
        .unwrap();
        let hook_ctx2 = ctx2.clone();
        AFTER_MIGRATION_MISS_HOOK.with(|h| {
            *h.borrow_mut() = Some(Box::new(move || {
                let _ = crate::harness::store::Store::open(&hook_ctx2).unwrap();
            }));
        });
        let snap = snapshot_live(&ctx2).unwrap();
        std::fs::remove_dir_all(&root2).unwrap();
        assert!(
            snap.reported.iter().any(|(k, _)| k == "group:1|message:race-1"),
            "snapshot_live must re-check SQLite v3 after concurrent migration retires recovery-reported.json: {:?}",
            snap.reported
        );
    }
}
