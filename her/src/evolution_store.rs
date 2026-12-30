//! Unified SQLite operational store (`data/evolution.db`, WAL + `synchronous=FULL`) for
//! `evolution_ledger`, `playbook`, `persona_suggestions`, `hand_skills`, and `eval::ab`.
//!
//! ## Lock ordering (`CODING_STANDARDS.md`)
//!
//! `evolution.db` `BEGIN IMMEDIATE` is a leaf store transaction. Callers may hold
//! `locks/restore-writers.lock`, `locks/social-v2.lock` / `config_gate`, `locks/authority.lock`,
//! `locks/personas.lock`, or `locks/settings-store.lock` before calling into `evolution_store`,
//! and `evolution_store` NEVER acquires any other store lock, sleeps while holding a DB
//! transaction, or performs `.await` / network I/O inside a SQLite transaction.

use crate::eval::ab::{AbSessionStored, AbVote, MAX_SESSIONS as AB_SESSIONS_MAX};
use crate::evolution_ledger::{
    normalize_problem_tag, LedgerEntry, LedgerQuery, LedgerStatus, LedgerTier, NewLedgerEntry,
    RejectionWindowEntry, LEDGER_MAX_ENTRIES, REJECTION_WINDOW_MAX,
};
use crate::guarded_file::{file_link_count, is_link};
use crate::hand_skills::{
    CandidateKind, ProbeOutcome, SandboxKind, SkillBundle, SkillRecord, SkillStatus,
    CATALOG_MAX_SKILLS,
};
use crate::playbook::{
    ActiveDigestOverride, InputOrigin, PlaybookProposal, ProposalStatus, RefusalAuditEntry,
    PROPOSALS_MAX, REFUSAL_AUDIT_MAX,
};
use crate::runtime::{
    resolve_contained_path, resolve_contained_path_inner, PathIntent, PathResolutionError,
    RuntimeContext,
};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior};
use serde::Deserialize;
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

pub(crate) const DB_FILE: &str = "evolution.db";
pub(crate) const DB_SIDECARS: [&str; 3] = [
    "evolution.db-wal",
    "evolution.db-shm",
    "evolution.db-journal",
];
const SCHEMA_VERSION: i64 = 1;
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const STORAGE_ERROR: &str = "evolution store is unavailable";
const DAMAGED_ERROR: &str = "evolution store is damaged";
const NEWER_SCHEMA_ERROR: &str = "evolution database version is not supported";
const SUGGESTIONS_MAX: usize = 200;

const LEGACY_LEDGER_KEY: &str = "evolution_ledger";
const LEGACY_PLAYBOOK_KEY: &str = "playbooks";
const LEGACY_SUGGESTIONS_KEY: &str = "persona_suggestions";
const LEGACY_SKILLS_KEY: &str = "hand_skills";
const LEGACY_AB_KEY: &str = "eval_ab";

const LEGACY_FILES: [(&str, &str, &str); 5] = [
    (
        LEGACY_LEDGER_KEY,
        "evolution-ledger.json",
        "evolution ledger store",
    ),
    (LEGACY_PLAYBOOK_KEY, "playbooks.json", "playbook store"),
    (
        LEGACY_SUGGESTIONS_KEY,
        "persona-suggestions.json",
        "persona suggestions store",
    ),
    (
        LEGACY_SKILLS_KEY,
        "skills/catalog.json",
        "hand skills catalog",
    ),
    (LEGACY_AB_KEY, "eval/ab-sessions.json", "eval ab store"),
];

const META_NEXT_LEDGER_ID: &str = "next_ledger_id";
const META_NEXT_PROPOSAL_ID: &str = "next_proposal_id";
const META_NEXT_AUDIT_ID: &str = "next_audit_id";
const META_NEXT_SUGGESTION_ID: &str = "next_suggestion_id";
const META_NEXT_AB_ID: &str = "next_ab_id";
const META_ACTIVE_DIGEST_PROMPT: &str = "active_digest_prompt";

/// Leaf process-local guard serializing one-shot legacy JSON -> `evolution.db` imports within this process.
///
/// Lock acquisition order:
/// `restore-writers.lock` -> `social-v2.lock` -> `authority.lock` -> `personas.lock`
/// -> `settings-store.lock` -> `IMPORT_GATE` -> `evolution.db` (`BEGIN IMMEDIATE`).
///
/// Always acquired strictly after any caller-held store/authority lock and strictly before opening
/// `evolution.db`; never held across `.await`, channel receives, or I/O to any other store.
static IMPORT_GATE: Mutex<()> = Mutex::new(());

pub(crate) type Failure = (u16, String);

fn fail(status: u16, msg: impl Into<String>) -> Failure {
    (status, msg.into())
}

fn db_err(status: u16, prefix: &str, err: rusqlite::Error) -> Failure {
    fail(status, format!("{prefix}: {err}"))
}

fn open_no_follow_readonly(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    opts.open(path)
}

fn volatile_sidecar(name: &str) -> bool {
    matches!(name, "evolution.db-wal" | "evolution.db-shm")
}

fn check_plain_one_link_if_exists(path: &Path, label: &str) -> Result<bool, Failure> {
    check_plain_with(path, label, open_no_follow_readonly)
}

fn check_plain_with(
    path: &Path,
    label: &str,
    mut open: impl FnMut(&Path) -> std::io::Result<File>,
) -> Result<bool, Failure> {
    // SQLite can remove the WAL and shared-memory files as the last connection
    // closes. Reinspect once, including all checks on any replacement.
    let mut recheck = path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(volatile_sidecar);
    loop {
        let meta = match fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(_) => return Err(fail(503, format!("{label} is unavailable"))),
        };
        if is_link(&meta) || !meta.is_file() {
            return Err(fail(503, format!("{label} is redirected or invalid")));
        }
        match open(path).and_then(|file| file_link_count(&file)) {
            Ok(1) => return Ok(true),
            Ok(0) if recheck => {}
            Err(err) if recheck && err.kind() == std::io::ErrorKind::NotFound => {}
            Ok(_) => return Err(fail(503, format!("{label} is redirected or invalid"))),
            Err(_) => return Err(fail(503, format!("{label} is unavailable"))),
        }
        recheck = false;
    }
}

fn inspect_data_dir_readonly(root: &Path) -> Result<bool, Failure> {
    let data = root.join("data");
    match fs::symlink_metadata(&data) {
        Ok(meta) => {
            if is_link(&meta) || !meta.is_dir() {
                return Err(fail(503, STORAGE_ERROR));
            }
            Ok(true)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(fail(503, STORAGE_ERROR)),
    }
}

fn validate_db_and_sidecars(root: &Path, intent: PathIntent) -> Result<PathBuf, Failure> {
    for sidecar in DB_SIDECARS {
        // The unlink can also occur before the resolver finishes canonicalization.
        let p = match resolve_contained_path_inner(root, "data", sidecar, intent) {
            Ok(path) => path,
            Err(PathResolutionError::Canonicalize(error))
                if volatile_sidecar(sidecar) && error.kind() == std::io::ErrorKind::NotFound =>
            {
                resolve_contained_path(root, "data", sidecar, intent)
                    .map_err(|_| fail(503, STORAGE_ERROR))?
            }
            Err(_) => return Err(fail(503, STORAGE_ERROR)),
        };
        check_plain_one_link_if_exists(&p, "evolution database sidecar")?;
    }
    let db_path = resolve_contained_path(root, "data", DB_FILE, intent)
        .map_err(|_| fail(503, STORAGE_ERROR))?;
    check_plain_one_link_if_exists(&db_path, "evolution database")?;
    Ok(db_path)
}

fn open_write_raw(root: &Path) -> Result<Connection, Failure> {
    let db_path = validate_db_and_sidecars(root, PathIntent::WriteFile)?;
    let mut conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
    conn.busy_timeout(BUSY_TIMEOUT)
        .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
    let mode: String = conn
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
    if !mode.eq_ignore_ascii_case("wal") {
        conn.execute_batch("PRAGMA journal_mode=WAL;")
            .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
    }
    conn.execute_batch("PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;")
        .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
    ensure_schema_in_tx(&tx)?;
    tx.commit().map_err(|e| db_err(503, STORAGE_ERROR, e))?;
    Ok(conn)
}

fn open_read_only_raw(root: &Path) -> Result<Option<Connection>, Failure> {
    if !inspect_data_dir_readonly(root)? {
        return Ok(None);
    }
    let db_path = validate_db_and_sidecars(root, PathIntent::ReadOptionalFile)?;
    if !check_plain_one_link_if_exists(&db_path, "evolution database")? {
        return Ok(None);
    }
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
    conn.busy_timeout(BUSY_TIMEOUT)
        .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(|_| fail(503, DAMAGED_ERROR))?;
    if version > SCHEMA_VERSION {
        return Err(fail(503, NEWER_SCHEMA_ERROR));
    }
    if version == 0 {
        // A crash immediately after file creation and before schema commit leaves an empty
        // user_version == 0 database with zero user tables; treat it as uninitialized so
        // open_write_raw can finish schema init and legacy import. Non-empty version-0 DBs
        // still fail closed as damaged.
        let user_tables: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'",
                [],
                |r| r.get(0),
            )
            .map_err(|_| fail(503, DAMAGED_ERROR))?;
        if user_tables == 0 {
            return Ok(None);
        }
        return Err(fail(503, DAMAGED_ERROR));
    }
    if version < SCHEMA_VERSION {
        return Err(fail(503, DAMAGED_ERROR));
    }
    Ok(Some(conn))
}

fn ensure_schema_in_tx(tx: &Transaction<'_>) -> Result<(), Failure> {
    let version: i64 = tx
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(|_| fail(503, DAMAGED_ERROR))?;
    if version > SCHEMA_VERSION {
        return Err(fail(503, NEWER_SCHEMA_ERROR));
    }
    if version < 0 {
        return Err(fail(503, DAMAGED_ERROR));
    }
    if version == 0 {
        let user_tables: i64 = tx
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'",
                [],
                |r| r.get(0),
            )
            .map_err(|_| fail(503, DAMAGED_ERROR))?;
        if user_tables != 0 {
            return Err(fail(503, DAMAGED_ERROR));
        }
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS evolution_meta (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS ledger_entries (
                seq INTEGER PRIMARY KEY AUTOINCREMENT,
                id TEXT NOT NULL UNIQUE,
                created_at_ms INTEGER NOT NULL,
                round INTEGER NOT NULL,
                tier TEXT NOT NULL,
                target_kind TEXT NOT NULL,
                target_id TEXT NOT NULL,
                problem_tag TEXT NOT NULL,
                status TEXT NOT NULL,
                edit_summary TEXT NOT NULL,
                edit_fingerprint TEXT NOT NULL,
                rationale TEXT NOT NULL,
                predicted_outcome TEXT NOT NULL,
                observed_outcome TEXT NOT NULL,
                model_route TEXT NOT NULL,
                model_id TEXT NOT NULL,
                version_before INTEGER,
                version_after INTEGER,
                suggestion_id TEXT,
                gate_summary_json TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_ledger_entries_target_problem
                ON ledger_entries(target_id, problem_tag, seq);
            CREATE INDEX IF NOT EXISTS idx_ledger_entries_target_status
                ON ledger_entries(target_id, status);
            CREATE TABLE IF NOT EXISTS ledger_recent_rejections (
                seq INTEGER PRIMARY KEY AUTOINCREMENT,
                target_id TEXT NOT NULL,
                edit_fingerprint TEXT NOT NULL,
                problem_tag TEXT NOT NULL,
                status TEXT NOT NULL,
                created_at_ms INTEGER NOT NULL,
                entry_id TEXT NOT NULL,
                model_route TEXT NOT NULL,
                UNIQUE(target_id, edit_fingerprint)
            );
            CREATE TABLE IF NOT EXISTS playbook_proposals (
                seq INTEGER PRIMARY KEY AUTOINCREMENT,
                id TEXT NOT NULL UNIQUE,
                created_at_ms INTEGER NOT NULL,
                target TEXT NOT NULL,
                target_kind TEXT NOT NULL,
                status TEXT NOT NULL,
                input_origin TEXT NOT NULL,
                baseline_text TEXT NOT NULL,
                proposed_text TEXT NOT NULL,
                previous_text TEXT,
                rationale TEXT NOT NULL,
                problem_tag TEXT NOT NULL,
                predicted_outcome TEXT NOT NULL,
                edit_fingerprint TEXT NOT NULL,
                model_route TEXT NOT NULL,
                model_id TEXT NOT NULL,
                used_local_planner INTEGER NOT NULL,
                critic_evaluated INTEGER NOT NULL DEFAULT 0,
                gate_summary_json TEXT NOT NULL,
                rejection_reason TEXT,
                approved_at_ms INTEGER,
                rejected_at_ms INTEGER,
                rolled_back_at_ms INTEGER,
                setting_revision INTEGER,
                rollback_revision INTEGER
            );
            CREATE INDEX IF NOT EXISTS idx_playbook_proposals_target_status
                ON playbook_proposals(target, status);
            CREATE TABLE IF NOT EXISTS refusal_audit (
                seq INTEGER PRIMARY KEY AUTOINCREMENT,
                id TEXT NOT NULL UNIQUE,
                created_at_ms INTEGER NOT NULL,
                kind TEXT NOT NULL,
                target TEXT NOT NULL,
                reason TEXT NOT NULL,
                input_origin TEXT NOT NULL,
                model_route TEXT NOT NULL,
                model_id TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS persona_suggestions (
                seq INTEGER PRIMARY KEY AUTOINCREMENT,
                id TEXT NOT NULL UNIQUE,
                persona_id TEXT NOT NULL,
                status TEXT NOT NULL,
                mode TEXT NOT NULL,
                created_at_ms INTEGER NOT NULL,
                payload_json TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_persona_suggestions_persona_status
                ON persona_suggestions(persona_id, status, created_at_ms);
            CREATE TABLE IF NOT EXISTS persona_auto_paused (
                persona_id TEXT PRIMARY KEY,
                paused INTEGER NOT NULL DEFAULT 1,
                payload_json TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS hand_skills (
                seq INTEGER PRIMARY KEY AUTOINCREMENT,
                skill_id TEXT NOT NULL UNIQUE,
                status TEXT NOT NULL,
                candidate_kind TEXT NOT NULL,
                sandbox_kind TEXT NOT NULL,
                task_id TEXT NOT NULL,
                summary TEXT NOT NULL,
                rationale TEXT NOT NULL,
                problem_tag TEXT NOT NULL,
                model_route TEXT NOT NULL,
                model_id TEXT NOT NULL,
                probes_executed INTEGER NOT NULL,
                probe_outcomes_json TEXT NOT NULL,
                gate_summary_json TEXT NOT NULL,
                updated_at_ms INTEGER NOT NULL,
                approved_at_ms INTEGER,
                rejected_at_ms INTEGER,
                rolled_back_at_ms INTEGER,
                pending_bundle_json TEXT,
                approved_bundle_json TEXT,
                previous_approved_bundle_json TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_hand_skills_status_kind
                ON hand_skills(status, candidate_kind);
            CREATE TABLE IF NOT EXISTS eval_ab_sessions (
                seq INTEGER PRIMARY KEY AUTOINCREMENT,
                id TEXT NOT NULL UNIQUE,
                created_at_ms INTEGER NOT NULL,
                title TEXT NOT NULL,
                prompt TEXT NOT NULL,
                candidate_a_label TEXT NOT NULL,
                candidate_a_output TEXT NOT NULL,
                candidate_b_label TEXT NOT NULL,
                candidate_b_output TEXT NOT NULL,
                seed TEXT NOT NULL,
                left_is_a INTEGER NOT NULL,
                vote TEXT,
                voted_at_ms INTEGER,
                revealed INTEGER NOT NULL DEFAULT 0,
                revealed_at_ms INTEGER
            );
            PRAGMA user_version=1;",
        )
        .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
    }
    Ok(())
}

fn meta_get(tx: &Connection, key: &str) -> Result<Option<String>, Failure> {
    tx.query_row(
        "SELECT value FROM evolution_meta WHERE key=?1",
        [key],
        |r| r.get(0),
    )
    .optional()
    .map_err(|e| db_err(503, STORAGE_ERROR, e))
}

fn meta_set(tx: &Transaction<'_>, key: &str, value: &str) -> Result<(), Failure> {
    tx.execute(
        "INSERT INTO evolution_meta(key, value) VALUES(?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![key, value],
    )
    .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
    Ok(())
}

fn meta_delete(tx: &Transaction<'_>, key: &str) -> Result<(), Failure> {
    tx.execute("DELETE FROM evolution_meta WHERE key=?1", [key])
        .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
    Ok(())
}

fn next_counter_in_tx(tx: &Transaction<'_>, key: &str) -> Result<u64, Failure> {
    let current = meta_get(tx, key)?
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|n| *n >= 1)
        .unwrap_or(1);
    let next = current.saturating_add(1);
    meta_set(tx, key, &next.to_string())?;
    Ok(current)
}

fn bump_counter_at_least_in_tx(
    tx: &Transaction<'_>,
    key: &str,
    min_next: u64,
) -> Result<(), Failure> {
    let current = meta_get(tx, key)?
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|n| *n >= 1)
        .unwrap_or(1);
    let updated = current.max(min_next.max(1));
    meta_set(tx, key, &updated.to_string())
}

// ---------------------------------------------------------------------------
// Legacy JSON import (idempotent, fail-closed, no-op on empty runtimes)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct LegacyLedgerDoc {
    format: u64,
    #[serde(rename = "nextId")]
    next_id: u64,
    #[serde(default)]
    entries: Vec<LedgerEntry>,
    #[serde(rename = "recentRejections", default)]
    recent_rejections: Vec<RejectionWindowEntry>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum LegacyProposalStatus {
    Pending,
    Activating,
    Approved,
    Rejected,
    RollingBack,
    RolledBack,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyPlaybookProposal {
    id: String,
    created_at_ms: i64,
    target: String,
    target_kind: String,
    status: LegacyProposalStatus,
    input_origin: InputOrigin,
    baseline_text: String,
    proposed_text: String,
    previous_text: Option<String>,
    rationale: String,
    problem_tag: String,
    predicted_outcome: String,
    edit_fingerprint: String,
    model_route: String,
    model_id: String,
    used_local_planner: bool,
    #[serde(default)]
    critic_evaluated: bool,
    gate_summary: Value,
    rejection_reason: Option<String>,
    approved_at_ms: Option<i64>,
    rejected_at_ms: Option<i64>,
    rolled_back_at_ms: Option<i64>,
    setting_revision: Option<i64>,
    rollback_revision: Option<i64>,
}

fn resolve_legacy_proposal(
    p: LegacyPlaybookProposal,
    active_digest: Option<&ActiveDigestOverride>,
) -> Result<PlaybookProposal, Failure> {
    let mut approved_at_ms = p.approved_at_ms;
    let status = match p.status {
        LegacyProposalStatus::Pending => ProposalStatus::Pending,
        LegacyProposalStatus::Approved => ProposalStatus::Approved,
        LegacyProposalStatus::Rejected => ProposalStatus::Rejected,
        LegacyProposalStatus::RolledBack => ProposalStatus::RolledBack,
        LegacyProposalStatus::Activating => {
            if p.target == "digest.prompt" {
                if let Some(active) = active_digest.filter(|a| a.proposal_id == p.id) {
                    if approved_at_ms.is_none() {
                        approved_at_ms = Some(active.activated_at_ms);
                    }
                    ProposalStatus::Approved
                } else {
                    ProposalStatus::Pending
                }
            } else {
                return Err(fail(503, "playbook store has interrupted transition"));
            }
        }
        LegacyProposalStatus::RollingBack => {
            if p.target == "digest.prompt" {
                if active_digest.is_some_and(|a| a.proposal_id == p.id) {
                    ProposalStatus::Approved
                } else {
                    ProposalStatus::RolledBack
                }
            } else {
                return Err(fail(503, "playbook store has interrupted transition"));
            }
        }
    };
    Ok(PlaybookProposal {
        id: p.id,
        created_at_ms: p.created_at_ms,
        target: p.target,
        target_kind: p.target_kind,
        status,
        input_origin: p.input_origin,
        baseline_text: p.baseline_text,
        proposed_text: p.proposed_text,
        previous_text: p.previous_text,
        rationale: p.rationale,
        problem_tag: p.problem_tag,
        predicted_outcome: p.predicted_outcome,
        edit_fingerprint: p.edit_fingerprint,
        model_route: p.model_route,
        model_id: p.model_id,
        used_local_planner: p.used_local_planner,
        critic_evaluated: p.critic_evaluated,
        gate_summary: p.gate_summary,
        rejection_reason: p.rejection_reason,
        approved_at_ms,
        rejected_at_ms: p.rejected_at_ms,
        rolled_back_at_ms: p.rolled_back_at_ms,
        setting_revision: p.setting_revision,
        rollback_revision: p.rollback_revision,
    })
}

struct ResolvedLegacyPlaybookDoc {
    next_id: u64,
    next_audit_id: u64,
    proposals: Vec<PlaybookProposal>,
    refusal_audit: Vec<RefusalAuditEntry>,
    active_digest_prompt: Option<ActiveDigestOverride>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyPlaybookDoc {
    format: u64,
    next_id: u64,
    #[serde(default = "default_next_audit_id")]
    next_audit_id: u64,
    #[serde(default)]
    proposals: Vec<LegacyPlaybookProposal>,
    #[serde(default)]
    refusal_audit: Vec<RefusalAuditEntry>,
    #[serde(default)]
    active_digest_prompt: Option<ActiveDigestOverride>,
}

fn default_next_audit_id() -> u64 {
    1
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyCatalogDoc {
    format: u64,
    #[serde(default)]
    skills: Vec<SkillRecord>,
}

#[derive(Deserialize)]
struct LegacyAbDoc {
    format: u64,
    #[serde(rename = "nextId")]
    next_id: u64,
    #[serde(default)]
    sessions: Vec<AbSessionStored>,
}

struct LegacySuggestionsDoc {
    next_id: u64,
    suggestions: Vec<Value>,
    auto_paused: Map<String, Value>,
}

struct ParsedLegacyBundle {
    ledger: Option<(PathBuf, LegacyLedgerDoc)>,
    playbook: Option<(PathBuf, ResolvedLegacyPlaybookDoc)>,
    suggestions: Option<(PathBuf, LegacySuggestionsDoc)>,
    skills: Option<(PathBuf, LegacyCatalogDoc)>,
    ab: Option<(PathBuf, LegacyAbDoc)>,
    already_migrated_paths: Vec<PathBuf>,
}

fn find_present_legacy_paths(root: &Path) -> Result<Vec<(&'static str, PathBuf, &'static str)>, Failure> {
    if !inspect_data_dir_readonly(root)? {
        return Ok(Vec::new());
    }
    let mut found = Vec::new();
    for (key, rel, label) in LEGACY_FILES {
        let path = resolve_contained_path(root, "data", rel, PathIntent::ReadOptionalFile)
            .map_err(|_| fail(503, format!("{label} is unavailable")))?;
        if check_plain_one_link_if_exists(&path, label)? {
            found.push((key, path, label));
        }
    }
    Ok(found)
}

fn read_legacy_text(path: &Path, label: &str) -> Result<String, Failure> {
    let mut file = open_no_follow_readonly(path)
        .map_err(|_| fail(503, format!("{label} is unavailable")))?;
    if file_link_count(&file).ok() != Some(1) {
        return Err(fail(503, format!("{label} is unavailable")));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|_| fail(503, format!("{label} is unavailable")))?;
    let text = String::from_utf8(bytes).map_err(|_| fail(503, format!("{label} is damaged")))?;
    Ok(text.strip_prefix('\u{FEFF}').unwrap_or(&text).to_string())
}

fn parse_legacy_suggestions(text: &str) -> Result<LegacySuggestionsDoc, Failure> {
    let doc: Value =
        serde_json::from_str(text).map_err(|_| fail(503, "persona suggestions store is damaged"))?;
    let Some(next_id) = doc.get("nextId").and_then(Value::as_u64) else {
        return Err(fail(503, "persona suggestions store is damaged"));
    };
    let Some(suggestions) = doc.get("suggestions").and_then(Value::as_array) else {
        return Err(fail(503, "persona suggestions store is damaged"));
    };
    let Some(auto_paused) = doc.get("autoPaused").and_then(Value::as_object) else {
        return Err(fail(503, "persona suggestions store is damaged"));
    };
    if doc.get("format").and_then(Value::as_u64) != Some(1) || next_id == 0 {
        return Err(fail(503, "persona suggestions store is damaged"));
    }
    for item in suggestions {
        let id = item.get("id").and_then(Value::as_str).map(str::trim);
        let persona_id = item.get("personaId").and_then(Value::as_str);
        let status = item.get("status").and_then(Value::as_str);
        if id.is_none_or(str::is_empty) || persona_id.is_none() || status.is_none() {
            return Err(fail(503, "persona suggestions store is damaged"));
        }
    }
    Ok(LegacySuggestionsDoc {
        next_id,
        suggestions: suggestions.clone(),
        auto_paused: auto_paused.clone(),
    })
}

fn migrated_meta_key(legacy_key: &str) -> String {
    format!("migrated:{legacy_key}")
}

fn rename_to_migrated(path: &Path) -> Result<(), Failure> {
    let mut target_os = OsString::from(path.as_os_str());
    target_os.push(".migrated");
    let target = PathBuf::from(target_os);
    match fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if fs::symlink_metadata(&target).is_ok() {
                return Ok(());
            }
            return Err(fail(
                503,
                format!("failed to retire migrated legacy file: {e}"),
            ));
        }
        Err(e) => {
            return Err(fail(
                503,
                format!("failed to retire migrated legacy file: {e}"),
            ));
        }
    }
    match fs::rename(path, &target) {
        Ok(()) => Ok(()),
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                && fs::symlink_metadata(&target).is_ok() =>
        {
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            if fs::symlink_metadata(path).is_err() && fs::symlink_metadata(&target).is_ok() {
                return Ok(());
            }
            let _ = fs::remove_file(&target);
            match fs::rename(path, &target) {
                Ok(()) => Ok(()),
                Err(err)
                    if err.kind() == std::io::ErrorKind::NotFound
                        && fs::symlink_metadata(&target).is_ok() =>
                {
                    Ok(())
                }
                Err(err) => Err(fail(
                    503,
                    format!("failed to retire migrated legacy file: {err}"),
                )),
            }
        }
        Err(e) => Err(fail(
            503,
            format!("failed to retire migrated legacy file: {e}"),
        )),
    }
}

fn parse_legacy_bundle(
    root: &Path,
    present: Vec<(&'static str, PathBuf, &'static str)>,
) -> Result<ParsedLegacyBundle, Failure> {
    let already_migrated: HashSet<String> = if let Some(ro) = open_read_only_raw(root)? {
        let mut set = HashSet::new();
        for (key, _, _) in &present {
            let meta_k = migrated_meta_key(key);
            let done: Option<String> = ro
                .query_row(
                    "SELECT value FROM evolution_meta WHERE key=?1",
                    [&meta_k],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
            if done.as_deref() == Some("1") {
                set.insert((*key).to_string());
            }
        }
        set
    } else {
        HashSet::new()
    };

    let mut bundle = ParsedLegacyBundle {
        ledger: None,
        playbook: None,
        suggestions: None,
        skills: None,
        ab: None,
        already_migrated_paths: Vec::new(),
    };

    for (key, path, label) in present {
        if already_migrated.contains(key) {
            bundle.already_migrated_paths.push(path);
            continue;
        }
        let text = read_legacy_text(&path, label)?;
        match key {
            LEGACY_LEDGER_KEY => {
                let doc: LegacyLedgerDoc = serde_json::from_str(&text)
                    .map_err(|_| fail(503, "evolution ledger store is damaged"))?;
                if doc.format != 1 || doc.next_id == 0 {
                    return Err(fail(503, "evolution ledger store is damaged"));
                }
                bundle.ledger = Some((path, doc));
            }
            LEGACY_PLAYBOOK_KEY => {
                let doc: LegacyPlaybookDoc = serde_json::from_str(&text)
                    .map_err(|_| fail(503, "playbook store is damaged"))?;
                if doc.format != 1 || doc.next_id == 0 || doc.next_audit_id == 0 {
                    return Err(fail(503, "playbook store is damaged"));
                }
                let mut resolved_proposals = Vec::with_capacity(doc.proposals.len());
                for item in doc.proposals {
                    resolved_proposals
                        .push(resolve_legacy_proposal(item, doc.active_digest_prompt.as_ref())?);
                }
                bundle.playbook = Some((
                    path,
                    ResolvedLegacyPlaybookDoc {
                        next_id: doc.next_id,
                        next_audit_id: doc.next_audit_id,
                        proposals: resolved_proposals,
                        refusal_audit: doc.refusal_audit,
                        active_digest_prompt: doc.active_digest_prompt,
                    },
                ));
            }
            LEGACY_SUGGESTIONS_KEY => {
                let doc = parse_legacy_suggestions(&text)?;
                bundle.suggestions = Some((path, doc));
            }
            LEGACY_SKILLS_KEY => {
                let doc: LegacyCatalogDoc = serde_json::from_str(&text)
                    .map_err(|_| fail(503, "hand skills catalog is damaged"))?;
                if doc.format != 1 {
                    return Err(fail(503, "hand skills catalog is damaged"));
                }
                bundle.skills = Some((path, doc));
            }
            LEGACY_AB_KEY => {
                let doc: LegacyAbDoc = serde_json::from_str(&text)
                    .map_err(|_| fail(503, "eval ab store is damaged"))?;
                if doc.format != 1 || doc.next_id == 0 {
                    return Err(fail(503, "eval ab store is damaged"));
                }
                bundle.ab = Some((path, doc));
            }
            _ => {}
        }
    }

    Ok(bundle)
}

/// Imports any present legacy JSON files atomically into `data/evolution.db`, marks them in
/// `evolution_meta`, and renames each imported file to `<name>.migrated`.
///
/// - No-op on empty/unconfigured runtimes (does NOT create `data/evolution.db`).
/// - Fails closed on malformed or unreadable legacy JSON without creating/mutating `evolution.db`
///   or renaming/discarding any legacy file.
/// - Idempotent across crash recovery or repeated calls.
pub(crate) fn ensure_imported_at_root(root: &Path) -> Result<bool, Failure> {
    let _guard = IMPORT_GATE.lock().unwrap_or_else(|p| p.into_inner());
    let present = find_present_legacy_paths(root)?;
    if present.is_empty() {
        return Ok(false);
    }

    let bundle = parse_legacy_bundle(root, present)?;
    let needs_db = bundle.ledger.is_some()
        || bundle.playbook.is_some()
        || bundle.suggestions.is_some()
        || bundle.skills.is_some()
        || bundle.ab.is_some();

    let mut migrated_paths = bundle.already_migrated_paths;
    if needs_db {
        let mut conn = open_write_raw(root)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| db_err(503, STORAGE_ERROR, e))?;

        if let Some((path, doc)) = bundle.ledger {
            let meta_k = migrated_meta_key(LEGACY_LEDGER_KEY);
            if meta_get(&tx, &meta_k)?.as_deref() != Some("1") {
                bump_counter_at_least_in_tx(&tx, META_NEXT_LEDGER_ID, doc.next_id)?;
                for entry in doc.entries {
                    insert_raw_ledger_entry_in_tx(&tx, &entry)?;
                }
                for rej in doc.recent_rejections {
                    insert_raw_rejection_in_tx(&tx, &rej)?;
                }
                prune_ledger_in_tx(&tx)?;
                meta_set(&tx, &meta_k, "1")?;
            }
            migrated_paths.push(path);
        }

        if let Some((path, doc)) = bundle.playbook {
            let meta_k = migrated_meta_key(LEGACY_PLAYBOOK_KEY);
            if meta_get(&tx, &meta_k)?.as_deref() != Some("1") {
                bump_counter_at_least_in_tx(&tx, META_NEXT_PROPOSAL_ID, doc.next_id)?;
                bump_counter_at_least_in_tx(&tx, META_NEXT_AUDIT_ID, doc.next_audit_id)?;
                for proposal in doc.proposals {
                    insert_raw_playbook_proposal_in_tx(&tx, &proposal)?;
                }
                for audit in doc.refusal_audit {
                    insert_raw_refusal_audit_in_tx(&tx, &audit)?;
                }
                if let Some(active) = doc.active_digest_prompt {
                    if meta_get(&tx, META_ACTIVE_DIGEST_PROMPT)?.is_none() {
                        let encoded = serde_json::to_string(&active)
                            .map_err(|_| fail(500, "playbook override encode failed"))?;
                        meta_set(&tx, META_ACTIVE_DIGEST_PROMPT, &encoded)?;
                    }
                }
                prune_playbook_in_tx(&tx)?;
                meta_set(&tx, &meta_k, "1")?;
            }
            migrated_paths.push(path);
        }

        if let Some((path, doc)) = bundle.suggestions {
            let meta_k = migrated_meta_key(LEGACY_SUGGESTIONS_KEY);
            if meta_get(&tx, &meta_k)?.as_deref() != Some("1") {
                bump_counter_at_least_in_tx(&tx, META_NEXT_SUGGESTION_ID, doc.next_id)?;
                for suggestion in doc.suggestions {
                    upsert_suggestion_value_in_tx(&tx, &suggestion, false)?;
                }
                for (persona_id, paused_val) in doc.auto_paused {
                    let is_paused = paused_val.get("paused").and_then(Value::as_bool) == Some(true);
                    let encoded = serde_json::to_string(&paused_val)
                        .map_err(|_| fail(500, "autoPaused encode failed"))?;
                    tx.execute(
                        "INSERT INTO persona_auto_paused(persona_id, paused, payload_json)
                         VALUES(?1, ?2, ?3)
                         ON CONFLICT(persona_id) DO NOTHING",
                        params![persona_id, i64::from(is_paused), encoded],
                    )
                    .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
                }
                prune_suggestions_in_tx(&tx, None)?;
                meta_set(&tx, &meta_k, "1")?;
            }
            migrated_paths.push(path);
        }

        if let Some((path, doc)) = bundle.skills {
            let meta_k = migrated_meta_key(LEGACY_SKILLS_KEY);
            if meta_get(&tx, &meta_k)?.as_deref() != Some("1") {
                for skill in doc.skills {
                    insert_raw_hand_skill_in_tx(&tx, &skill)?;
                }
                prune_hand_skills_in_tx(&tx)?;
                meta_set(&tx, &meta_k, "1")?;
            }
            migrated_paths.push(path);
        }

        if let Some((path, doc)) = bundle.ab {
            let meta_k = migrated_meta_key(LEGACY_AB_KEY);
            if meta_get(&tx, &meta_k)?.as_deref() != Some("1") {
                bump_counter_at_least_in_tx(&tx, META_NEXT_AB_ID, doc.next_id)?;
                for session in doc.sessions {
                    insert_raw_ab_session_in_tx(&tx, &session)?;
                }
                prune_ab_sessions_in_tx(&tx)?;
                meta_set(&tx, &meta_k, "1")?;
            }
            migrated_paths.push(path);
        }

        tx.commit().map_err(|e| db_err(503, STORAGE_ERROR, e))?;
    }

    for path in migrated_paths {
        rename_to_migrated(&path)?;
    }

    Ok(true)
}

/// Startup hook for `--console-serve`, `--live`, and `supervise`.
/// No-op on empty/unconfigured runtimes; fails closed on malformed or unreadable legacy JSON.
pub(crate) fn import_legacy_if_present(context: &RuntimeContext) -> Result<bool, Failure> {
    ensure_imported_at_root(context.runtime_root())
}

pub(crate) fn with_read_at_root<T>(
    root: &Path,
    default_if_missing: impl FnOnce() -> T,
    f: impl FnOnce(&Connection) -> Result<T, Failure>,
) -> Result<T, Failure> {
    ensure_imported_at_root(root)?;
    let Some(conn) = open_read_only_raw(root)? else {
        return Ok(default_if_missing());
    };
    f(&conn)
}

pub(crate) fn with_write_tx_at_root<T>(
    root: &Path,
    f: impl FnOnce(&Transaction<'_>) -> Result<T, Failure>,
) -> Result<T, Failure> {
    ensure_imported_at_root(root)?;
    let mut conn = open_write_raw(root)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
    let out = f(&tx)?;
    tx.commit().map_err(|e| db_err(503, STORAGE_ERROR, e))?;
    Ok(out)
}

// ---------------------------------------------------------------------------
// Evolution ledger
// ---------------------------------------------------------------------------

fn insert_raw_ledger_entry_in_tx(
    tx: &Transaction<'_>,
    entry: &LedgerEntry,
) -> Result<usize, Failure> {
    let gate_json = entry
        .gate_summary
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|_| fail(500, "gate summary could not be encoded"))?;
    let v_before = entry.version_before.map(|v| v.min(i64::MAX as u64) as i64);
    let v_after = entry.version_after.map(|v| v.min(i64::MAX as u64) as i64);
    tx.execute(
        "INSERT OR IGNORE INTO ledger_entries(
            id, created_at_ms, round, tier, target_kind, target_id, problem_tag, status,
            edit_summary, edit_fingerprint, rationale, predicted_outcome, observed_outcome,
            model_route, model_id, version_before, version_after, suggestion_id, gate_summary_json
        ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19)",
        params![
            entry.id,
            entry.created_at_ms,
            entry.round.min(i64::MAX as u64) as i64,
            entry.tier.as_str(),
            entry.target_kind,
            entry.target_id,
            entry.problem_tag,
            entry.status.as_str(),
            entry.edit_summary,
            entry.edit_fingerprint,
            entry.rationale,
            entry.predicted_outcome,
            entry.observed_outcome,
            entry.model_route,
            entry.model_id,
            v_before,
            v_after,
            entry.suggestion_id,
            gate_json,
        ],
    )
    .map_err(|e| db_err(503, STORAGE_ERROR, e))
}

fn insert_raw_rejection_in_tx(
    tx: &Transaction<'_>,
    rej: &RejectionWindowEntry,
) -> Result<(), Failure> {
    tx.execute(
        "DELETE FROM ledger_recent_rejections WHERE target_id=?1 AND edit_fingerprint=?2",
        params![rej.target_id, rej.edit_fingerprint],
    )
    .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
    let inserted = tx
        .execute(
            "INSERT INTO ledger_recent_rejections(
            target_id, edit_fingerprint, problem_tag, status, created_at_ms, entry_id, model_route
        ) VALUES(?1,?2,?3,?4,?5,?6,?7)",
            params![
                rej.target_id,
                rej.edit_fingerprint,
                rej.problem_tag,
                rej.status.as_str(),
                rej.created_at_ms,
                rej.entry_id,
                rej.model_route,
            ],
        )
        .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
    if inserted != 1 {
        return Err(fail(503, DAMAGED_ERROR));
    }
    Ok(())
}

fn prune_ledger_in_tx(tx: &Transaction<'_>) -> Result<(), Failure> {
    // Retained applications need their own proof pair. Never let those pairs
    // crowd the newest ordinary outcomes out of the rolling ledger window.
    tx.execute(
        "DELETE FROM ledger_entries AS e WHERE e.seq NOT IN (
            SELECT seq FROM ledger_entries ORDER BY seq DESC LIMIT ?1
        ) AND NOT (
            e.target_kind='persona' AND e.status IN ('accepted','reverted')
            AND EXISTS(SELECT 1 FROM persona_suggestions AS s
                       WHERE s.id=e.suggestion_id AND s.persona_id=e.target_id
                         AND s.status IN ('approved','applied','reverted','publishing')
                         AND json_type(s.payload_json,'$.applicationId')='text')
        )",
        [LEDGER_MAX_ENTRIES as i64],
    )
    .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
    tx.execute(
        "DELETE FROM ledger_recent_rejections WHERE seq NOT IN (
            SELECT seq FROM ledger_recent_rejections ORDER BY seq DESC LIMIT ?1
        )",
        [REJECTION_WINDOW_MAX as i64],
    )
    .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
    Ok(())
}

pub(crate) fn insert_ledger_entry_in_tx(
    tx: &Transaction<'_>,
    input: NewLedgerEntry,
) -> Result<LedgerEntry, Failure> {
    insert_outcome_through(tx, input, i64::MAX)
}

/// Capture the rejection window in the same transaction as a publication.
/// The sequence is monotonic even when pruning removes the last entry.
pub(crate) fn rejection_ceiling(tx: &Transaction<'_>) -> Result<i64, Failure> {
    tx.query_row(
        "SELECT COALESCE(MAX(seq),0) FROM ledger_recent_rejections",
        [],
        |row| row.get(0),
    )
    .map_err(|e| db_err(503, STORAGE_ERROR, e))
}

pub(crate) fn reserve_ledger_id_in_tx(tx: &Transaction<'_>) -> Result<String, Failure> {
    let id_num = next_counter_in_tx(tx, META_NEXT_LEDGER_ID)?;
    let id = format!("el{id_num}");
    let exists: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM ledger_entries WHERE id=?1)",
            [&id],
            |r| r.get(0),
        )
        .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
    if exists {
        return Err(fail(503, DAMAGED_ERROR));
    }
    Ok(id)
}

pub(crate) fn insert_outcome_through(
    tx: &Transaction<'_>,
    input: NewLedgerEntry,
    last_rejection: i64,
) -> Result<LedgerEntry, Failure> {
    insert_outcome_with_id(tx, None, input, last_rejection)
}

pub(crate) fn insert_outcome_with_id(
    tx: &Transaction<'_>,
    reserved_id: Option<&str>,
    input: NewLedgerEntry,
    last_rejection: i64,
) -> Result<LedgerEntry, Failure> {
    let target_id = input.target_id.trim().to_string();
    if target_id.is_empty() {
        return Err(fail(400, "target_id is required"));
    }
    let problem_tag = normalize_problem_tag(Some(&input.problem_tag), &input.target_kind);
    let created_at_ms = input
        .created_at_ms
        .unwrap_or_else(|| crate::parity_clock::now_ms() as i64);
    let target_kind = if input.target_kind.trim().is_empty() {
        "persona".to_string()
    } else {
        input.target_kind.trim().to_string()
    };
    let model_route = if input.model_route.trim().is_empty() {
        "unspecified".to_string()
    } else {
        input.model_route.trim().to_string()
    };
    let model_id = if input.model_id.trim().is_empty() {
        "unspecified".to_string()
    } else {
        input.model_id.trim().to_string()
    };

    let id = match reserved_id {
        Some(id) if !id.trim().is_empty() => id.trim().to_string(),
        Some(_) => return Err(fail(503, DAMAGED_ERROR)),
        None => {
            let id_num = next_counter_in_tx(tx, META_NEXT_LEDGER_ID)?;
            format!("el{id_num}")
        }
    };
    let round = match input.round {
        Some(r) if r > 0 => r,
        _ => {
            let prev_round: Option<i64> = tx
                .query_row(
                    "SELECT round FROM ledger_entries WHERE target_id=?1 AND problem_tag=?2 ORDER BY seq DESC LIMIT 1",
                    params![target_id, problem_tag],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
            prev_round
                .and_then(|r| u64::try_from(r).ok())
                .map_or(1, |r| r.saturating_add(1))
        }
    };

    let entry = LedgerEntry {
        id: id.clone(),
        created_at_ms,
        round,
        tier: input.tier,
        target_kind,
        target_id: target_id.clone(),
        problem_tag: problem_tag.clone(),
        status: input.status,
        edit_summary: input.edit_summary,
        edit_fingerprint: input.edit_fingerprint.clone(),
        rationale: input.rationale,
        predicted_outcome: input.predicted_outcome,
        observed_outcome: input.observed_outcome,
        model_route: model_route.clone(),
        model_id,
        version_before: input.version_before,
        version_after: input.version_after,
        suggestion_id: input.suggestion_id,
        gate_summary: input.gate_summary,
    };

    if insert_raw_ledger_entry_in_tx(tx, &entry)? != 1 {
        return Err(fail(503, DAMAGED_ERROR));
    }

    if matches!(entry.status, LedgerStatus::Rejected | LedgerStatus::Reverted)
        && !entry.edit_fingerprint.is_empty()
        && !tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM ledger_recent_rejections
              WHERE target_id=?1 AND edit_fingerprint=?2 AND seq>?3)",
            params![entry.target_id, entry.edit_fingerprint, last_rejection],
            |row| row.get::<_, bool>(0),
        ).map_err(|e| db_err(503, STORAGE_ERROR, e))?
    {
        insert_raw_rejection_in_tx(
            tx,
            &RejectionWindowEntry {
                target_id: entry.target_id.clone(),
                edit_fingerprint: entry.edit_fingerprint.clone(),
                problem_tag: entry.problem_tag.clone(),
                status: entry.status,
                created_at_ms: entry.created_at_ms,
                entry_id: entry.id.clone(),
                model_route: entry.model_route.clone(),
            },
        )?;
    } else if entry.status == LedgerStatus::Accepted && !entry.edit_fingerprint.is_empty() {
        tx.execute(
            "DELETE FROM ledger_recent_rejections WHERE target_id=?1 AND edit_fingerprint=?2 AND seq<=?3",
            params![entry.target_id, entry.edit_fingerprint, last_rejection],
        )
        .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
        let remaining: bool = tx
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM ledger_recent_rejections
                    WHERE target_id=?1 AND edit_fingerprint=?2 AND seq<=?3
                )",
                params![entry.target_id, entry.edit_fingerprint, last_rejection],
                |r| r.get(0),
            )
            .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
        if remaining {
            return Err(fail(503, DAMAGED_ERROR));
        }
    }

    prune_ledger_in_tx(tx)?;
    Ok(entry)
}

pub(crate) fn record_ledger_entry(
    context: &RuntimeContext,
    input: NewLedgerEntry,
) -> Result<LedgerEntry, Failure> {
    with_write_tx_at_root(context.runtime_root(), |tx| {
        insert_ledger_entry_in_tx(tx, input)
    })
}

pub(crate) fn is_recently_rejected(
    context: &RuntimeContext,
    target_id: &str,
    edit_fingerprint: &str,
) -> Result<bool, Failure> {
    let target_id = target_id.trim();
    let edit_fingerprint = edit_fingerprint.trim();
    if target_id.is_empty() || edit_fingerprint.is_empty() {
        return Ok(false);
    }
    with_read_at_root(
        context.runtime_root(),
        || false,
        |conn| recently_rejected_in_tx(conn, target_id, edit_fingerprint),
    )
}

pub(crate) fn recently_rejected_in_tx(
    conn: &Connection,
    target_id: &str,
    edit_fingerprint: &str,
) -> Result<bool, Failure> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM ledger_recent_rejections WHERE target_id=?1 AND edit_fingerprint=?2)",
        params![target_id, edit_fingerprint],
        |r| r.get(0),
    )
    .map_err(|e| db_err(503, STORAGE_ERROR, e))
}

pub(crate) fn accepted_rounds_count(context: &RuntimeContext, target_id: &str) -> usize {
    let target_id = target_id.trim();
    if target_id.is_empty() {
        return 0;
    }
    with_read_at_root(
        context.runtime_root(),
        || 0usize,
        |conn| accepted_rounds(conn, target_id),
    )
    .unwrap_or(0)
}

pub(crate) fn accepted_rounds(conn: &Connection, target_id: &str) -> Result<usize, Failure> {
    conn.query_row(
        "SELECT COUNT(*) FROM ledger_entries WHERE target_id=?1 AND status='accepted'",
        [target_id],
        |r| r.get::<_, i64>(0),
    )
    .map_err(|e| db_err(503, STORAGE_ERROR, e))
    .and_then(|count| usize::try_from(count).map_err(|_| fail(503, DAMAGED_ERROR)))
}

fn row_to_ledger_entry(row: &rusqlite::Row<'_>) -> rusqlite::Result<LedgerEntry> {
    let tier_str: String = row.get(3)?;
    let status_str: String = row.get(7)?;
    let tier = LedgerTier::parse(&tier_str).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            3,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid ledger tier",
            )),
        )
    })?;
    let status = LedgerStatus::parse(&status_str).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            7,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid ledger status",
            )),
        )
    })?;
    let v_before: Option<i64> = row.get(15)?;
    let v_after: Option<i64> = row.get(16)?;
    let gate_json: Option<String> = row.get(18)?;
    let gate_summary = match gate_json {
        Some(raw) => Some(serde_json::from_str::<Value>(&raw).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(18, rusqlite::types::Type::Text, Box::new(e))
        })?),
        None => None,
    };
    let round_raw: i64 = row.get(2)?;
    Ok(LedgerEntry {
        id: row.get(0)?,
        created_at_ms: row.get(1)?,
        round: round_raw.max(0) as u64,
        tier,
        target_kind: row.get(4)?,
        target_id: row.get(5)?,
        problem_tag: row.get(6)?,
        status,
        edit_summary: row.get(8)?,
        edit_fingerprint: row.get(9)?,
        rationale: row.get(10)?,
        predicted_outcome: row.get(11)?,
        observed_outcome: row.get(12)?,
        model_route: row.get(13)?,
        model_id: row.get(14)?,
        version_before: v_before.and_then(|v| u64::try_from(v).ok()),
        version_after: v_after.and_then(|v| u64::try_from(v).ok()),
        suggestion_id: row.get(17)?,
        gate_summary,
    })
}

fn row_to_rejection_entry(row: &rusqlite::Row<'_>) -> rusqlite::Result<RejectionWindowEntry> {
    let status_str: String = row.get(3)?;
    let status = LedgerStatus::parse(&status_str).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            3,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid rejection status",
            )),
        )
    })?;
    Ok(RejectionWindowEntry {
        target_id: row.get(0)?,
        edit_fingerprint: row.get(1)?,
        problem_tag: row.get(2)?,
        status,
        created_at_ms: row.get(4)?,
        entry_id: row.get(5)?,
        model_route: row.get(6)?,
    })
}

pub(crate) fn load_ledger_all(
    context: &RuntimeContext,
) -> Result<(Vec<LedgerEntry>, Vec<RejectionWindowEntry>), Failure> {
    with_read_at_root(
        context.runtime_root(),
        || (Vec::new(), Vec::new()),
        |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, created_at_ms, round, tier, target_kind, target_id, problem_tag, status,
                            edit_summary, edit_fingerprint, rationale, predicted_outcome, observed_outcome,
                            model_route, model_id, version_before, version_after, suggestion_id, gate_summary_json
                     FROM ledger_entries ORDER BY seq ASC",
                )
                .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
            let entries = stmt
                .query_map([], row_to_ledger_entry)
                .map_err(|e| db_err(503, STORAGE_ERROR, e))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| fail(503, DAMAGED_ERROR))?;

            let mut rej_stmt = conn
                .prepare(
                    "SELECT target_id, edit_fingerprint, problem_tag, status, created_at_ms, entry_id, model_route
                     FROM ledger_recent_rejections ORDER BY seq ASC",
                )
                .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
            let rejections = rej_stmt
                .query_map([], row_to_rejection_entry)
                .map_err(|e| db_err(503, STORAGE_ERROR, e))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| fail(503, DAMAGED_ERROR))?;

            Ok((entries, rejections))
        },
    )
}

pub(crate) fn query_ledger(
    context: &RuntimeContext,
    filter: &LedgerQuery<'_>,
) -> Result<(Vec<LedgerEntry>, usize, Vec<RejectionWindowEntry>), Failure> {
    fn norm(opt: Option<&str>) -> Option<&str> {
        opt.map(str::trim).filter(|s| !s.is_empty())
    }
    let target_id = norm(filter.target_id);
    let problem_tag = norm(filter.problem_tag);
    let status = norm(filter.status);
    let model_route = norm(filter.model_route);
    let tier = norm(filter.tier);
    let limit = filter.limit.unwrap_or(50).min(LEDGER_MAX_ENTRIES);

    with_read_at_root(
        context.runtime_root(),
        || (Vec::new(), 0usize, Vec::new()),
        |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, created_at_ms, round, tier, target_kind, target_id, problem_tag, status,
                            edit_summary, edit_fingerprint, rationale, predicted_outcome, observed_outcome,
                            model_route, model_id, version_before, version_after, suggestion_id, gate_summary_json
                     FROM ledger_entries
                     WHERE (?1 IS NULL OR target_id = ?1)
                       AND (?2 IS NULL OR problem_tag = ?2)
                       AND (?3 IS NULL OR status = ?3)
                       AND (?4 IS NULL OR model_route = ?4)
                       AND (?5 IS NULL OR tier = ?5)
                     ORDER BY seq DESC",
                )
                .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
            let mut matched = stmt
                .query_map(
                    params![target_id, problem_tag, status, model_route, tier],
                    row_to_ledger_entry,
                )
                .map_err(|e| db_err(503, STORAGE_ERROR, e))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| fail(503, DAMAGED_ERROR))?;
            let total = matched.len();
            matched.truncate(limit);

            let mut rej_stmt = conn
                .prepare(
                    "SELECT target_id, edit_fingerprint, problem_tag, status, created_at_ms, entry_id, model_route
                     FROM ledger_recent_rejections
                     WHERE (?1 IS NULL OR target_id = ?1)
                       AND (?2 IS NULL OR problem_tag = ?2)
                       AND (?3 IS NULL OR status = ?3)
                       AND (?4 IS NULL OR model_route = ?4)
                     ORDER BY seq DESC",
                )
                .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
            let rejections = rej_stmt
                .query_map(
                    params![target_id, problem_tag, status, model_route],
                    row_to_rejection_entry,
                )
                .map_err(|e| db_err(503, STORAGE_ERROR, e))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| fail(503, DAMAGED_ERROR))?;

            Ok((matched, total, rejections))
        },
    )
}

// ---------------------------------------------------------------------------
// Playbook proposals, refusal audit, active digest override
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub(crate) struct PlaybookSnapshot {
    pub proposals: Vec<PlaybookProposal>,
    pub refusal_audit: Vec<RefusalAuditEntry>,
    pub active_digest_prompt: Option<ActiveDigestOverride>,
}

fn insert_raw_playbook_proposal_in_tx(
    tx: &Transaction<'_>,
    p: &PlaybookProposal,
) -> Result<(), Failure> {
    let gate_json = serde_json::to_string(&p.gate_summary)
        .map_err(|_| fail(500, "playbook gate summary encode failed"))?;
    tx.execute(
        "INSERT OR IGNORE INTO playbook_proposals(
            id, created_at_ms, target, target_kind, status, input_origin, baseline_text,
            proposed_text, previous_text, rationale, problem_tag, predicted_outcome,
            edit_fingerprint, model_route, model_id, used_local_planner, critic_evaluated,
            gate_summary_json, rejection_reason, approved_at_ms, rejected_at_ms,
            rolled_back_at_ms, setting_revision, rollback_revision
        ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24)",
        params![
            p.id,
            p.created_at_ms,
            p.target,
            p.target_kind,
            p.status.as_str(),
            p.input_origin.as_str(),
            p.baseline_text,
            p.proposed_text,
            p.previous_text,
            p.rationale,
            p.problem_tag,
            p.predicted_outcome,
            p.edit_fingerprint,
            p.model_route,
            p.model_id,
            i64::from(p.used_local_planner),
            i64::from(p.critic_evaluated),
            gate_json,
            p.rejection_reason,
            p.approved_at_ms,
            p.rejected_at_ms,
            p.rolled_back_at_ms,
            p.setting_revision,
            p.rollback_revision,
        ],
    )
    .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
    Ok(())
}

fn update_playbook_proposal_in_tx(
    tx: &Transaction<'_>,
    p: &PlaybookProposal,
) -> Result<(), Failure> {
    let gate_json = serde_json::to_string(&p.gate_summary)
        .map_err(|_| fail(500, "playbook gate summary encode failed"))?;
    let changed = tx
        .execute(
            "UPDATE playbook_proposals SET
                status=?2, previous_text=?3, rejection_reason=?4, approved_at_ms=?5,
                rejected_at_ms=?6, rolled_back_at_ms=?7, setting_revision=?8,
                rollback_revision=?9, gate_summary_json=?10
             WHERE id=?1",
            params![
                p.id,
                p.status.as_str(),
                p.previous_text,
                p.rejection_reason,
                p.approved_at_ms,
                p.rejected_at_ms,
                p.rolled_back_at_ms,
                p.setting_revision,
                p.rollback_revision,
                gate_json,
            ],
        )
        .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
    if changed == 0 {
        return Err(fail(404, "playbook proposal not found"));
    }
    Ok(())
}

fn insert_raw_refusal_audit_in_tx(
    tx: &Transaction<'_>,
    a: &RefusalAuditEntry,
) -> Result<(), Failure> {
    tx.execute(
        "INSERT OR IGNORE INTO refusal_audit(
            id, created_at_ms, kind, target, reason, input_origin, model_route, model_id
        ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
        params![
            a.id,
            a.created_at_ms,
            a.kind,
            a.target,
            a.reason,
            a.input_origin.as_str(),
            a.model_route,
            a.model_id,
        ],
    )
    .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
    Ok(())
}

fn prune_playbook_in_tx(tx: &Transaction<'_>) -> Result<(), Failure> {
    loop {
        let count: i64 = tx
            .query_row("SELECT COUNT(*) FROM playbook_proposals", [], |r| r.get(0))
            .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
        if count <= PROPOSALS_MAX as i64 {
            break;
        }
        let non_pending_seq: Option<i64> = tx
            .query_row(
                "SELECT seq FROM playbook_proposals WHERE status != 'pending' ORDER BY seq ASC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
        let target_seq = match non_pending_seq {
            Some(seq) => Some(seq),
            None => tx
                .query_row(
                    "SELECT seq FROM playbook_proposals ORDER BY seq ASC LIMIT 1",
                    [],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| db_err(503, STORAGE_ERROR, e))?,
        };
        let Some(seq) = target_seq else {
            break;
        };
        tx.execute("DELETE FROM playbook_proposals WHERE seq=?1", [seq])
            .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
    }
    tx.execute(
        "DELETE FROM refusal_audit WHERE seq NOT IN (
            SELECT seq FROM refusal_audit ORDER BY seq DESC LIMIT ?1
        )",
        [REFUSAL_AUDIT_MAX as i64],
    )
    .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
    Ok(())
}

fn row_to_playbook_proposal(row: &rusqlite::Row<'_>) -> rusqlite::Result<PlaybookProposal> {
    let status_str: String = row.get(4)?;
    let origin_str: String = row.get(5)?;
    let gate_raw: String = row.get(17)?;
    let status = ProposalStatus::parse(&status_str).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            4,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid proposal status",
            )),
        )
    })?;
    let input_origin = InputOrigin::parse(&origin_str).map_err(|(_, msg)| {
        rusqlite::Error::FromSqlConversionFailure(
            5,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, msg)),
        )
    })?;
    let gate_summary = serde_json::from_str::<Value>(&gate_raw).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(17, rusqlite::types::Type::Text, Box::new(e))
    })?;
    let used_local: i64 = row.get(15)?;
    let critic_eval: i64 = row.get(16)?;
    Ok(PlaybookProposal {
        id: row.get(0)?,
        created_at_ms: row.get(1)?,
        target: row.get(2)?,
        target_kind: row.get(3)?,
        status,
        input_origin,
        baseline_text: row.get(6)?,
        proposed_text: row.get(7)?,
        previous_text: row.get(8)?,
        rationale: row.get(9)?,
        problem_tag: row.get(10)?,
        predicted_outcome: row.get(11)?,
        edit_fingerprint: row.get(12)?,
        model_route: row.get(13)?,
        model_id: row.get(14)?,
        used_local_planner: used_local != 0,
        critic_evaluated: critic_eval != 0,
        gate_summary,
        rejection_reason: row.get(18)?,
        approved_at_ms: row.get(19)?,
        rejected_at_ms: row.get(20)?,
        rolled_back_at_ms: row.get(21)?,
        setting_revision: row.get(22)?,
        rollback_revision: row.get(23)?,
    })
}

fn row_to_refusal_audit(row: &rusqlite::Row<'_>) -> rusqlite::Result<RefusalAuditEntry> {
    let origin_str: String = row.get(5)?;
    let input_origin = InputOrigin::parse(&origin_str).map_err(|(_, msg)| {
        rusqlite::Error::FromSqlConversionFailure(
            5,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, msg)),
        )
    })?;
    Ok(RefusalAuditEntry {
        id: row.get(0)?,
        created_at_ms: row.get(1)?,
        kind: row.get(2)?,
        target: row.get(3)?,
        reason: row.get(4)?,
        input_origin,
        model_route: row.get(6)?,
        model_id: row.get(7)?,
    })
}

pub(crate) fn load_playbook_snapshot(context: &RuntimeContext) -> Result<PlaybookSnapshot, Failure> {
    with_read_at_root(
        context.runtime_root(),
        PlaybookSnapshot::default,
        |conn| {
            let mut p_stmt = conn
                .prepare(
                    "SELECT id, created_at_ms, target, target_kind, status, input_origin, baseline_text,
                            proposed_text, previous_text, rationale, problem_tag, predicted_outcome,
                            edit_fingerprint, model_route, model_id, used_local_planner, critic_evaluated,
                            gate_summary_json, rejection_reason, approved_at_ms, rejected_at_ms,
                            rolled_back_at_ms, setting_revision, rollback_revision
                     FROM playbook_proposals ORDER BY seq ASC",
                )
                .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
            let proposals = p_stmt
                .query_map([], row_to_playbook_proposal)
                .map_err(|e| db_err(503, STORAGE_ERROR, e))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| fail(503, DAMAGED_ERROR))?;

            let mut a_stmt = conn
                .prepare(
                    "SELECT id, created_at_ms, kind, target, reason, input_origin, model_route, model_id
                     FROM refusal_audit ORDER BY seq ASC",
                )
                .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
            let refusal_audit = a_stmt
                .query_map([], row_to_refusal_audit)
                .map_err(|e| db_err(503, STORAGE_ERROR, e))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| fail(503, DAMAGED_ERROR))?;

            let digest_raw: Option<String> = conn
                .query_row(
                    "SELECT value FROM evolution_meta WHERE key=?1",
                    [META_ACTIVE_DIGEST_PROMPT],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
            let active_digest_prompt = match digest_raw {
                Some(raw) => Some(
                    serde_json::from_str::<ActiveDigestOverride>(&raw)
                        .map_err(|_| fail(503, DAMAGED_ERROR))?,
                ),
                None => None,
            };

            Ok(PlaybookSnapshot {
                proposals,
                refusal_audit,
                active_digest_prompt,
            })
        },
    )
}

pub(crate) fn load_active_digest_prompt(
    context: &RuntimeContext,
) -> Result<Option<ActiveDigestOverride>, Failure> {
    with_read_at_root(context.runtime_root(), || None, load_active_digest_tx)
}

/// Settings inspection must never import or rename a legacy Playbook.
pub(crate) fn inspect_digest_prompt(
    context: &RuntimeContext,
) -> Result<Option<ActiveDigestOverride>, Failure> {
    let root = context.runtime_root();
    if !find_present_legacy_paths(root)?.is_empty() {
        return Err(fail(503, STORAGE_ERROR));
    }
    let Some(conn) = open_read_only_raw(root)? else {
        return Ok(None);
    };
    load_active_digest_tx(&conn)
}

pub(crate) fn find_playbook_proposal(
    context: &RuntimeContext,
    id: &str,
) -> Result<Option<PlaybookProposal>, Failure> {
    with_read_at_root(
        context.runtime_root(),
        || None,
        |conn| {
            conn.query_row(
                "SELECT id, created_at_ms, target, target_kind, status, input_origin, baseline_text,
                        proposed_text, previous_text, rationale, problem_tag, predicted_outcome,
                        edit_fingerprint, model_route, model_id, used_local_planner, critic_evaluated,
                        gate_summary_json, rejection_reason, approved_at_ms, rejected_at_ms,
                        rolled_back_at_ms, setting_revision, rollback_revision
                 FROM playbook_proposals WHERE id=?1",
                [id],
                row_to_playbook_proposal,
            )
            .optional()
            .map_err(|e| db_err(503, STORAGE_ERROR, e))
        },
    )
}

pub(crate) fn create_playbook_proposal_with_ledger(
    context: &RuntimeContext,
    build_proposal: impl FnOnce(String) -> PlaybookProposal,
    build_ledger: Option<impl FnOnce(&PlaybookProposal) -> NewLedgerEntry>,
) -> Result<PlaybookProposal, Failure> {
    with_write_tx_at_root(context.runtime_root(), |tx| {
        let id_num = next_counter_in_tx(tx, META_NEXT_PROPOSAL_ID)?;
        let proposal = build_proposal(format!("pb{id_num}"));
        insert_raw_playbook_proposal_in_tx(tx, &proposal)?;
        prune_playbook_in_tx(tx)?;
        if let Some(make_ledger) = build_ledger {
            insert_ledger_entry_in_tx(tx, make_ledger(&proposal))?;
        }
        Ok(proposal)
    })
}

pub(crate) fn record_playbook_refusal_with_ledger(
    context: &RuntimeContext,
    build_audit: impl FnOnce(String) -> RefusalAuditEntry,
    ledger_entry: NewLedgerEntry,
) -> Result<(), Failure> {
    with_write_tx_at_root(context.runtime_root(), |tx| {
        let audit_num = next_counter_in_tx(tx, META_NEXT_AUDIT_ID)?;
        let audit = build_audit(format!("pa{audit_num}"));
        insert_raw_refusal_audit_in_tx(tx, &audit)?;
        prune_playbook_in_tx(tx)?;
        insert_ledger_entry_in_tx(tx, ledger_entry)?;
        Ok(())
    })
}

pub(crate) fn mutate_playbook_with_ledger<T>(
    context: &RuntimeContext,
    f: impl FnOnce(&Transaction<'_>) -> Result<T, Failure>,
) -> Result<T, Failure> {
    with_write_tx_at_root(context.runtime_root(), f)
}

pub(crate) fn load_playbook_proposal_tx(
    tx: &Transaction<'_>,
    id: &str,
) -> Result<Option<PlaybookProposal>, Failure> {
    tx.query_row(
        "SELECT id, created_at_ms, target, target_kind, status, input_origin, baseline_text,
                proposed_text, previous_text, rationale, problem_tag, predicted_outcome,
                edit_fingerprint, model_route, model_id, used_local_planner, critic_evaluated,
                gate_summary_json, rejection_reason, approved_at_ms, rejected_at_ms,
                rolled_back_at_ms, setting_revision, rollback_revision
         FROM playbook_proposals WHERE id=?1",
        [id],
        row_to_playbook_proposal,
    )
    .optional()
    .map_err(|e| db_err(503, STORAGE_ERROR, e))
}

pub(crate) fn save_playbook_proposal_tx(
    tx: &Transaction<'_>,
    proposal: &PlaybookProposal,
) -> Result<(), Failure> {
    update_playbook_proposal_in_tx(tx, proposal)
}

pub(crate) fn load_active_digest_tx(
    tx: &Connection,
) -> Result<Option<ActiveDigestOverride>, Failure> {
    let raw = meta_get(tx, META_ACTIVE_DIGEST_PROMPT)?;
    match raw {
        Some(text) => Ok(Some(
            serde_json::from_str::<ActiveDigestOverride>(&text)
                .map_err(|_| fail(503, DAMAGED_ERROR))?,
        )),
        None => Ok(None),
    }
}

pub(crate) fn save_active_digest_tx(
    tx: &Transaction<'_>,
    active: Option<&ActiveDigestOverride>,
) -> Result<(), Failure> {
    match active {
        Some(value) => {
            let encoded = serde_json::to_string(value)
                .map_err(|_| fail(500, "active digest override encode failed"))?;
            meta_set(tx, META_ACTIVE_DIGEST_PROMPT, &encoded)
        }
        None => meta_delete(tx, META_ACTIVE_DIGEST_PROMPT),
    }
}

// ---------------------------------------------------------------------------
// Persona suggestions & autoPaused
// ---------------------------------------------------------------------------

fn upsert_suggestion_value_in_tx(
    tx: &Transaction<'_>,
    suggestion: &Value,
    replace_existing: bool,
) -> Result<usize, Failure> {
    let id = suggestion
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| fail(500, "suggestion id is required"))?;
    let persona_id = suggestion
        .get("personaId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let status = suggestion
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("pending");
    let mode = suggestion
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("auto");
    let created_at_ms = suggestion
        .get("createdAt")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let payload_json = serde_json::to_string(suggestion)
        .map_err(|_| fail(500, "persona suggestions could not be encoded"))?;

    if replace_existing {
        tx.execute(
            "INSERT INTO persona_suggestions(
                id, persona_id, status, mode, created_at_ms, payload_json
             ) VALUES(?1,?2,?3,?4,?5,?6)
             ON CONFLICT(id) DO UPDATE SET
                persona_id=excluded.persona_id,
                status=excluded.status,
                mode=excluded.mode,
                created_at_ms=excluded.created_at_ms,
                payload_json=excluded.payload_json",
            params![id, persona_id, status, mode, created_at_ms, payload_json],
        )
        .map_err(|e| db_err(503, STORAGE_ERROR, e))
    } else {
        tx.execute(
            "INSERT OR IGNORE INTO persona_suggestions(
                id, persona_id, status, mode, created_at_ms, payload_json
             ) VALUES(?1,?2,?3,?4,?5,?6)",
            params![id, persona_id, status, mode, created_at_ms, payload_json],
        )
        .map_err(|e| db_err(503, STORAGE_ERROR, e))
    }
}

pub(crate) fn prune_suggestions_in_tx(tx: &Transaction<'_>, library: Option<&Value>) -> Result<(), Failure> {
    let count: i64 = tx
        .query_row("SELECT COUNT(*) FROM persona_suggestions", [], |r| r.get(0))
        .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
    let excess = count - SUGGESTIONS_MAX as i64;
    if excess <= 0 {
        return Ok(());
    }
    // Never retire an evaluation, an unresolved reservation or an unexpired
    // charge. A later selection clears suggestionActivation, even if the same
    // version is selected again. Legacy import has no locked library snapshot.
    let active = library.map(|doc| {
        let mut versions = serde_json::Map::new();
        if let Some(personas) = doc["personas"].as_object() {
            for (id, entry) in personas {
                if entry["suggestionActivation"].is_string() {
                    versions.insert(id.clone(), entry["activeVersion"].clone());
                }
            }
        }
        Value::Object(versions).to_string()
    });
    let cutoff = crate::parity_clock::now_ms() as i64 - crate::persona_suggestions::WEEK_MS;
    let deleted = tx.execute(
        "DELETE FROM persona_suggestions WHERE seq IN (
             SELECT s.seq FROM persona_suggestions AS s
             WHERE s.status NOT IN ('publishing','verifying')
               AND s.seq != (SELECT MAX(seq) FROM persona_suggestions)
               AND (s.mode='auto' AND COALESCE(json_extract(s.payload_json,'$.resolvedAt'),s.created_at_ms)>=?1
                        AND (s.status='applied' OR (s.status='reverted'
                             AND json_extract(s.payload_json,'$.applicationOrigin') IN ('auto','narrowed')))) IS NOT TRUE
               AND (s.status IN ('applied','approved') AND json_type(s.payload_json,'$.applicationId')='text'
                        AND (?2 IS NULL OR EXISTS(SELECT 1 FROM json_each(?2) AS active
                            WHERE active.key=s.persona_id
                              AND active.value=json_extract(s.payload_json,'$.appliedVersion')))) IS NOT TRUE
             ORDER BY (json_type(s.payload_json,'$.applicationId')='text'
                       AND s.status IN ('applied','approved','reverted')) IS TRUE,
                      (s.status = 'pending'), s.seq LIMIT ?3)",
        params![cutoff, active, excess],
    ).map_err(|e| db_err(503, STORAGE_ERROR, e))?;
    if deleted != excess as usize {
        return Err(fail(409, "suggestion history is fully reserved"));
    }
    Ok(())
}

pub(crate) fn load_persona_suggestions_doc(context: &RuntimeContext) -> Result<Value, Failure> {
    read_persona_suggestions(context, |_, _| Ok(()))
}

/// Project console eligibility against the same read snapshot as the suggestion.
pub(crate) fn read_persona_suggestions(
    context: &RuntimeContext,
    project: impl Fn(&Transaction<'_>, &mut Value) -> Result<(), Failure>,
) -> Result<Value, Failure> {
    with_read_at_root(
        context.runtime_root(),
        || {
            serde_json::json!({
                "format": 1,
                "nextId": 1,
                "suggestions": [],
                "autoPaused": {}
            })
        },
        |conn| {
            let conn = conn.unchecked_transaction().map_err(|e| db_err(503, STORAGE_ERROR, e))?;
            let next_id: u64 = conn
                .query_row(
                    "SELECT value FROM evolution_meta WHERE key=?1",
                    [META_NEXT_SUGGESTION_ID],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .map_err(|e| db_err(503, STORAGE_ERROR, e))?
                .and_then(|s| s.parse::<u64>().ok())
                .filter(|n| *n >= 1)
                .unwrap_or(1);

            let mut s_stmt = conn
                .prepare("SELECT payload_json FROM persona_suggestions ORDER BY seq ASC")
                .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
            let raw_list = s_stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(|e| db_err(503, STORAGE_ERROR, e))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| fail(503, DAMAGED_ERROR))?;
            let mut suggestions = Vec::with_capacity(raw_list.len());
            for raw in raw_list {
                let mut parsed: Value =
                    serde_json::from_str(&raw).map_err(|_| fail(503, DAMAGED_ERROR))?;
                project(&conn, &mut parsed)?;
                suggestions.push(parsed);
            }

            let mut p_stmt = conn
                .prepare("SELECT persona_id, payload_json FROM persona_auto_paused ORDER BY persona_id ASC")
                .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
            let raw_paused = p_stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .map_err(|e| db_err(503, STORAGE_ERROR, e))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| fail(503, DAMAGED_ERROR))?;
            let mut auto_paused = Map::new();
            for (pid, raw) in raw_paused {
                let parsed: Value =
                    serde_json::from_str(&raw).map_err(|_| fail(503, DAMAGED_ERROR))?;
                auto_paused.insert(pid, parsed);
            }

            Ok(serde_json::json!({
                "format": 1,
                "nextId": next_id,
                "suggestions": suggestions,
                "autoPaused": Value::Object(auto_paused),
            }))
        },
    )
}

pub(crate) fn find_persona_suggestion(
    context: &RuntimeContext,
    id: &str,
) -> Result<Option<Value>, Failure> {
    with_read_at_root(
        context.runtime_root(),
        || None,
        |conn| {
            let raw: Option<String> = conn
                .query_row(
                    "SELECT payload_json FROM persona_suggestions WHERE id=?1",
                    [id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
            match raw {
                Some(text) => Ok(Some(
                    serde_json::from_str::<Value>(&text).map_err(|_| fail(503, DAMAGED_ERROR))?,
                )),
                None => Ok(None),
            }
        },
    )
}

/// Prepared after the initial lookup and before acquiring fresh authority.
/// Under the persona writer use only short, zero-wait leaf transactions.
/// The library replacement happens between transactions, never inside one.
pub(crate) struct ManualDecisions(Connection);

/// The archive verifier operates only on a private read-only copy. Older
/// snapshots can predate the suggestions table. Never migrate them here.
pub(crate) fn snapshot_has_publication(db: &Connection) -> Result<bool, String> {
    let table: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='persona_suggestions' COLLATE NOCASE)",
        [], |row| row.get(0)
    ).map_err(|_| DAMAGED_ERROR.to_owned())?;
    if !table {
        return Ok(false);
    }
    has_publication(db).map_err(|_| DAMAGED_ERROR.to_owned())
}

pub(crate) fn snapshot_publication_receipts(db: &Connection) -> Result<Option<(String, String)>, String> {
    if !snapshot_has_publication(db)? {
        return Ok(None);
    }
    let mut stmt = db
        .prepare("SELECT payload_json FROM persona_suggestions WHERE status='publishing' LIMIT 2")
        .map_err(|_| DAMAGED_ERROR.to_owned())?;
    let mut rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|_| DAMAGED_ERROR.to_owned())?;
    let Some(raw) = rows
        .next()
        .transpose()
        .map_err(|_| DAMAGED_ERROR.to_owned())?
    else {
        return Ok(None);
    };
    if rows.next().is_some() {
        return Err(DAMAGED_ERROR.to_owned());
    }
    let payload: Value =
        serde_json::from_str(&raw).map_err(|_| DAMAGED_ERROR.to_owned())?;
    let pub_obj = payload
        .get("publication")
        .and_then(Value::as_object)
        .ok_or_else(|| DAMAGED_ERROR.to_owned())?;
    let token = pub_obj
        .get("token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| DAMAGED_ERROR.to_owned())?;
    let previous = pub_obj
        .get("previous")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && *s != token)
        .ok_or_else(|| DAMAGED_ERROR.to_owned())?;
    Ok(Some((token.to_owned(), previous.to_owned())))
}

fn has_publication(db: &Connection) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM persona_suggestions WHERE status='publishing')",
        [],
        |row| row.get(0),
    )
}

impl ManualDecisions {
    /// Queue changes may initialize a new store. Finish that work before taking authority.
    pub(crate) fn prepare_queue(context: &RuntimeContext) -> Result<Self, Failure> {
        ensure_imported_at_root(context.runtime_root())?;
        Self::without_wait(open_write_raw(context.runtime_root())?)
    }

    fn without_wait(conn: Connection) -> Result<Self, Failure> {
        conn.busy_timeout(Duration::ZERO)
            .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
        Ok(Self(conn))
    }

    pub(crate) fn open(context: &RuntimeContext) -> Result<Self, Failure> {
        let path = validate_db_and_sidecars(context.runtime_root(), PathIntent::WriteFile)?;
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
        // The first PRAGMA can race a WAL last-close checkpoint. Wait only here,
        // before acquiring fresh authority or the persona library writer.
        conn.busy_timeout(BUSY_TIMEOUT)
            .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
        let mode: String = conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
        if version != SCHEMA_VERSION || !mode.eq_ignore_ascii_case("wal") {
            return Err(fail(503, STORAGE_ERROR));
        }
        conn.execute_batch("PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;")
            .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
        Self::without_wait(conn)
    }

    pub(crate) fn has_publication(&self) -> Result<bool, Failure> {
        has_publication(&self.0).map_err(|e| db_err(503, STORAGE_ERROR, e))
    }

    /// Read the current decision without reserving a writer or committing.
    pub(crate) fn inspect(
        &mut self,
        check: impl FnOnce(&Transaction<'_>) -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
        check(&tx)
    }

    pub(crate) fn commit<T>(
        &mut self,
        change: impl FnOnce(&Transaction<'_>) -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
        let result = change(&tx)?;
        tx.commit().map_err(|e| db_err(503, STORAGE_ERROR, e))?;
        Ok(result)
    }
}

pub(crate) fn decision_digest(item: &Value) -> Result<String, Failure> {
    let serialized = serde_json::to_string(item)
        .map_err(|_| fail(503, DAMAGED_ERROR))?;
    use sha2::{Digest, Sha256};
    Ok(format!("{:x}", Sha256::digest(serialized)))
}

pub(crate) fn bind_decision(
    item: &Value,
    ledger: &mut NewLedgerEntry,
) -> Result<(), Failure> {
    let digest = decision_digest(item)?;
    let Some(gate_object) = ledger.gate_summary.as_mut().and_then(Value::as_object_mut) else {
        return Err(fail(503, DAMAGED_ERROR));
    };
    let key = match ledger.status {
        LedgerStatus::Accepted => "acceptedDecision",
        LedgerStatus::Reverted => "revertedDecision",
        _ => return Err(fail(503, DAMAGED_ERROR)),
    };
    gate_object.insert(key.to_owned(), Value::String(digest));
    Ok(())
}

pub(crate) fn has_decision(
    tx: &Transaction<'_>,
    item: &Value,
) -> Result<bool, Failure> {
    let id = item["id"].as_str().ok_or_else(|| fail(503, DAMAGED_ERROR))?;
    let target = item["personaId"].as_str().ok_or_else(|| fail(503, DAMAGED_ERROR))?;
    let (status, from, to, key) = match item["status"].as_str() {
        Some("approved" | "applied") => ("accepted", "previousActiveVersion", "appliedVersion", "acceptedDecision"),
        Some("reverted") => ("reverted", "appliedVersion", "restoredVersion", "revertedDecision"),
        _ => return Ok(false),
    };
    let mut stmt = tx
        .prepare(
            "SELECT version_before, version_after, gate_summary_json
             FROM ledger_entries
             WHERE target_kind='persona' AND status=?3
               AND target_id=?1 AND suggestion_id=?2 LIMIT 2",
        )
        .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
    let mut rows = stmt
        .query_map(params![target, id, status], |row| {
            Ok((
                row.get::<_, Option<i64>>(0)?,
                row.get::<_, Option<i64>>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })
        .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
    let Some((Some(before), Some(after), Some(summary))) = rows.next()
        .transpose().map_err(|e| db_err(503, STORAGE_ERROR, e))? else {
        return Ok(false);
    };
    if rows.next().is_some() || item[from] != before || item[to] != after {
        return Ok(false);
    }
    let evidence: Value = serde_json::from_str(&summary).map_err(|_| fail(503, DAMAGED_ERROR))?;
    Ok(evidence[key] == decision_digest(item)?)
}

/// The index columns used by competing writers and pruning must agree with
/// the proposal we evaluated, as well as the full stored payload.
pub(crate) fn decision_row_tx(
    tx: &Transaction<'_>,
    id: &str,
    persona: &str,
    status: &str,
) -> Result<Option<Value>, Failure> {
    let raw: Option<String> = tx.query_row(
        "SELECT payload_json FROM persona_suggestions WHERE id=?1 AND persona_id=?2 AND status=?3",
        params![id, persona, status],
        |r| r.get(0),
    ).optional().map_err(|e| db_err(503, STORAGE_ERROR, e))?;
    raw.map(|s| serde_json::from_str(&s).map_err(|_| fail(503, DAMAGED_ERROR)))
        .transpose()
}

pub(crate) fn publishing_suggestion_tx(tx: &Transaction<'_>) -> Result<Option<Value>, Failure> {
    let mut stmt = tx
        .prepare("SELECT id,persona_id,payload_json FROM persona_suggestions WHERE status='publishing' LIMIT 2")
        .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
    let mut rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })
        .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
    let Some((id, persona_id, raw)) = rows
        .next()
        .transpose()
        .map_err(|e| db_err(503, STORAGE_ERROR, e))?
    else {
        return Ok(None);
    };
    if rows.next().is_some() {
        return Err(fail(503, DAMAGED_ERROR));
    }
    let item: Value = serde_json::from_str(&raw).map_err(|_| fail(503, DAMAGED_ERROR))?;
    if item["id"] != id || item["personaId"] != persona_id {
        return Err(fail(503, DAMAGED_ERROR));
    }
    Ok(Some(item))
}

pub(crate) fn require_new_application_tx(tx: &Transaction<'_>, key: &str) -> Result<(), Failure> {
    let exists: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM persona_suggestions
                       WHERE json_extract(payload_json, '$.applicationRequest')=?1)",
        [key], |r| r.get(0),
    ).map_err(|e| db_err(503, STORAGE_ERROR, e))?;
    if exists {
        return Err(fail(409, "this suggestion request already has a decision"));
    }
    Ok(())
}

pub(crate) fn insert_new_suggestion_tx(
    tx: &Transaction<'_>,
    mut suggestion: Value,
) -> Result<Value, Failure> {
    let id_num = next_counter_in_tx(tx, META_NEXT_SUGGESTION_ID)?;
    let id = format!("ps{id_num}");
    if let Some(obj) = suggestion.as_object_mut() {
        obj.insert("id".to_string(), Value::String(id));
    }
    // A stale counter on import must never replace an existing decision.
    if upsert_suggestion_value_in_tx(tx, &suggestion, false)? != 1 {
        return Err(fail(503, DAMAGED_ERROR));
    }
    Ok(suggestion)
}

pub(crate) fn load_suggestion_tx(
    tx: &Transaction<'_>,
    id: &str,
) -> Result<Option<Value>, Failure> {
    let raw: Option<String> = tx
        .query_row(
            "SELECT payload_json FROM persona_suggestions WHERE id=?1",
            [id],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
    match raw {
        Some(text) => Ok(Some(
            serde_json::from_str::<Value>(&text).map_err(|_| fail(503, DAMAGED_ERROR))?,
        )),
        None => Ok(None),
    }
}

// Manual settlement runs synchronously on the approving thread. Capture the SQL
// count before it is collapsed into the same status as other storage errors.
#[cfg(test)]
thread_local! {
    static MANUAL_WRITES: std::cell::RefCell<Option<Vec<&'static str>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn observe_manual_writes<T>(run: impl FnOnce() -> T) -> (T, Vec<&'static str>) {
    struct Restore(Option<Vec<&'static str>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            MANUAL_WRITES.replace(self.0.take());
        }
    }
    let _restore = Restore(MANUAL_WRITES.replace(Some(Vec::new())));
    (run(), MANUAL_WRITES.take().expect("write observation absent"))
}

pub(crate) fn save_suggestion_tx(tx: &Transaction<'_>, suggestion: &Value) -> Result<(), Failure> {
    let rows = upsert_suggestion_value_in_tx(tx, suggestion, true)?;
    #[cfg(test)]
    MANUAL_WRITES.with_borrow_mut(|trace| {
        if let Some(events) = trace {
            events.push(match (suggestion["status"].as_str(), rows) {
                (Some("publishing"), 0) => "reserve-zero",
                (Some("publishing"), 1) => "reserve-one",
                (Some("approved"), 0) => "final-zero",
                (Some("approved"), 1) => "final-one",
                _ => "other",
            });
        }
    });
    if rows != 1 {
        return Err(fail(503, DAMAGED_ERROR));
    }
    Ok(())
}

pub(crate) fn is_persona_auto_paused_tx(
    tx: &Transaction<'_>,
    persona_id: &str,
) -> Result<bool, Failure> {
    let paused: Option<i64> = tx
        .query_row(
            "SELECT paused FROM persona_auto_paused WHERE persona_id=?1",
            [persona_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
    Ok(paused == Some(1))
}

pub(crate) fn set_persona_auto_paused_tx(
    tx: &Transaction<'_>,
    persona_id: &str,
    payload: &Value,
) -> Result<(), Failure> {
    let is_paused = payload.get("paused").and_then(Value::as_bool) == Some(true);
    let encoded = serde_json::to_string(payload)
        .map_err(|_| fail(500, "autoPaused encode failed"))?;
    tx.execute(
        "INSERT INTO persona_auto_paused(persona_id, paused, payload_json)
         VALUES(?1, ?2, ?3)
         ON CONFLICT(persona_id) DO UPDATE SET
            paused=excluded.paused,
            payload_json=excluded.payload_json",
        params![persona_id, i64::from(is_paused), encoded],
    )
    .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
    Ok(())
}

pub(crate) fn clear_persona_auto_paused_tx(
    tx: &Transaction<'_>,
    persona_id: &str,
) -> Result<(), Failure> {
    tx.execute(
        "DELETE FROM persona_auto_paused WHERE persona_id=?1",
        [persona_id],
    )
    .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
    Ok(())
}

pub(crate) fn weekly_auto_applied_count_tx(
    tx: &Transaction<'_>,
    persona_id: &str,
    cutoff_ms: i64,
) -> Result<usize, Failure> {
    let count: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM persona_suggestions
             WHERE persona_id=?1 AND mode='auto' AND COALESCE(json_extract(payload_json,'$.resolvedAt'),created_at_ms) >= ?2
               AND (status='applied'
                    OR (status='reverted' AND json_extract(payload_json,'$.resolvedBy')='undo'
                        AND json_extract(payload_json,'$.applicationOrigin') IN ('auto','narrowed'))
                    OR (status='publishing' AND json_extract(payload_json,'$.publication.prior_status')='applied'))",
            params![persona_id, cutoff_ms],
            |r| r.get(0),
        )
        .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
    Ok(count.max(0) as usize)
}

// ---------------------------------------------------------------------------
// Hand skills
// ---------------------------------------------------------------------------

fn write_hand_skill_in_tx(
    tx: &Transaction<'_>,
    rec: &SkillRecord,
    sql: &str,
) -> Result<(), Failure> {
    let outcomes_json = serde_json::to_string(&rec.probe_outcomes)
        .map_err(|_| fail(500, "probe outcomes encode failed"))?;
    let gate_json = serde_json::to_string(&rec.gate_summary)
        .map_err(|_| fail(500, "skill gate summary encode failed"))?;
    let pending_json = rec
        .pending_bundle
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|_| fail(500, "pending bundle encode failed"))?;
    let approved_json = rec
        .approved_bundle
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|_| fail(500, "approved bundle encode failed"))?;
    let prev_json = rec
        .previous_approved_bundle
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|_| fail(500, "previous approved bundle encode failed"))?;

    tx.execute(
        sql,
        params![
            rec.skill_id,
            rec.status.as_str(),
            rec.candidate_kind.as_str(),
            rec.sandbox_kind.as_str(),
            rec.task_id,
            rec.summary,
            rec.rationale,
            rec.problem_tag,
            rec.model_route,
            rec.model_id,
            rec.probes_executed.min(i64::MAX as usize) as i64,
            outcomes_json,
            gate_json,
            rec.updated_at_ms,
            rec.approved_at_ms,
            rec.rejected_at_ms,
            rec.rolled_back_at_ms,
            pending_json,
            approved_json,
            prev_json,
        ],
    )
    .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
    Ok(())
}

fn insert_raw_hand_skill_in_tx(tx: &Transaction<'_>, rec: &SkillRecord) -> Result<(), Failure> {
    write_hand_skill_in_tx(
        tx,
        rec,
        "INSERT OR IGNORE INTO hand_skills(
            skill_id, status, candidate_kind, sandbox_kind, task_id, summary, rationale,
            problem_tag, model_route, model_id, probes_executed, probe_outcomes_json,
            gate_summary_json, updated_at_ms, approved_at_ms, rejected_at_ms, rolled_back_at_ms,
            pending_bundle_json, approved_bundle_json, previous_approved_bundle_json
        ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20)",
    )
}

fn upsert_hand_skill_in_tx(tx: &Transaction<'_>, rec: &SkillRecord) -> Result<(), Failure> {
    write_hand_skill_in_tx(
        tx,
        rec,
        "INSERT INTO hand_skills(
            skill_id, status, candidate_kind, sandbox_kind, task_id, summary, rationale,
            problem_tag, model_route, model_id, probes_executed, probe_outcomes_json,
            gate_summary_json, updated_at_ms, approved_at_ms, rejected_at_ms, rolled_back_at_ms,
            pending_bundle_json, approved_bundle_json, previous_approved_bundle_json
        ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20)
        ON CONFLICT(skill_id) DO UPDATE SET
            status=excluded.status,
            candidate_kind=excluded.candidate_kind,
            sandbox_kind=excluded.sandbox_kind,
            task_id=excluded.task_id,
            summary=excluded.summary,
            rationale=excluded.rationale,
            problem_tag=excluded.problem_tag,
            model_route=excluded.model_route,
            model_id=excluded.model_id,
            probes_executed=excluded.probes_executed,
            probe_outcomes_json=excluded.probe_outcomes_json,
            gate_summary_json=excluded.gate_summary_json,
            updated_at_ms=excluded.updated_at_ms,
            approved_at_ms=excluded.approved_at_ms,
            rejected_at_ms=excluded.rejected_at_ms,
            rolled_back_at_ms=excluded.rolled_back_at_ms,
            pending_bundle_json=excluded.pending_bundle_json,
            approved_bundle_json=excluded.approved_bundle_json,
            previous_approved_bundle_json=excluded.previous_approved_bundle_json",
    )
}

fn prune_hand_skills_in_tx(tx: &Transaction<'_>) -> Result<(), Failure> {
    loop {
        let count: i64 = tx
            .query_row("SELECT COUNT(*) FROM hand_skills", [], |r| r.get(0))
            .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
        if count <= CATALOG_MAX_SKILLS as i64 {
            break;
        }
        let target_seq: Option<i64> = tx
            .query_row(
                "SELECT seq FROM hand_skills WHERE approved_bundle_json IS NULL AND status != 'pending' ORDER BY seq ASC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
        let Some(seq) = target_seq else {
            break;
        };
        tx.execute("DELETE FROM hand_skills WHERE seq=?1", [seq])
            .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
    }
    Ok(())
}

fn row_to_hand_skill(row: &rusqlite::Row<'_>) -> rusqlite::Result<SkillRecord> {
    let status_str: String = row.get(1)?;
    let kind_str: String = row.get(2)?;
    let sandbox_str: String = row.get(3)?;
    let status = SkillStatus::parse(&status_str).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            1,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid skill status",
            )),
        )
    })?;
    let candidate_kind = CandidateKind::parse(&kind_str).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            2,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid candidate kind",
            )),
        )
    })?;
    let sandbox_kind = SandboxKind::parse(&sandbox_str).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            3,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid sandbox kind",
            )),
        )
    })?;
    let probes_raw: i64 = row.get(10)?;
    let outcomes_raw: String = row.get(11)?;
    let gate_raw: String = row.get(12)?;
    let pending_raw: Option<String> = row.get(17)?;
    let approved_raw: Option<String> = row.get(18)?;
    let prev_raw: Option<String> = row.get(19)?;

    let probe_outcomes: Vec<ProbeOutcome> = serde_json::from_str(&outcomes_raw).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(11, rusqlite::types::Type::Text, Box::new(e))
    })?;
    let gate_summary: Value = serde_json::from_str(&gate_raw).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(12, rusqlite::types::Type::Text, Box::new(e))
    })?;
    let pending_bundle = pending_raw
        .map(|s| serde_json::from_str::<SkillBundle>(&s))
        .transpose()
        .map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(17, rusqlite::types::Type::Text, Box::new(e))
        })?;
    let approved_bundle = approved_raw
        .map(|s| serde_json::from_str::<SkillBundle>(&s))
        .transpose()
        .map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(18, rusqlite::types::Type::Text, Box::new(e))
        })?;
    let previous_approved_bundle = prev_raw
        .map(|s| serde_json::from_str::<SkillBundle>(&s))
        .transpose()
        .map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(19, rusqlite::types::Type::Text, Box::new(e))
        })?;

    Ok(SkillRecord {
        skill_id: row.get(0)?,
        status,
        candidate_kind,
        sandbox_kind,
        task_id: row.get(4)?,
        summary: row.get(5)?,
        rationale: row.get(6)?,
        problem_tag: row.get(7)?,
        model_route: row.get(8)?,
        model_id: row.get(9)?,
        probes_executed: probes_raw.max(0) as usize,
        probe_outcomes,
        gate_summary,
        updated_at_ms: row.get(13)?,
        approved_at_ms: row.get(14)?,
        rejected_at_ms: row.get(15)?,
        rolled_back_at_ms: row.get(16)?,
        pending_bundle,
        approved_bundle,
        previous_approved_bundle,
    })
}

const HAND_SKILL_COLS: &str =
    "skill_id, status, candidate_kind, sandbox_kind, task_id, summary, rationale,
     problem_tag, model_route, model_id, probes_executed, probe_outcomes_json,
     gate_summary_json, updated_at_ms, approved_at_ms, rejected_at_ms, rolled_back_at_ms,
     pending_bundle_json, approved_bundle_json, previous_approved_bundle_json";

pub(crate) fn load_hand_skills(context: &RuntimeContext) -> Result<Vec<SkillRecord>, Failure> {
    with_read_at_root(
        context.runtime_root(),
        Vec::new,
        |conn| {
            let sql = format!("SELECT {HAND_SKILL_COLS} FROM hand_skills ORDER BY seq ASC");
            let mut stmt = conn
                .prepare(&sql)
                .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
            let rows = stmt
                .query_map([], row_to_hand_skill)
                .map_err(|e| db_err(503, STORAGE_ERROR, e))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| fail(503, DAMAGED_ERROR));
            rows
        },
    )
}

pub(crate) fn find_hand_skill(
    context: &RuntimeContext,
    skill_id: &str,
) -> Result<Option<SkillRecord>, Failure> {
    with_read_at_root(
        context.runtime_root(),
        || None,
        |conn| {
            let sql = format!("SELECT {HAND_SKILL_COLS} FROM hand_skills WHERE skill_id=?1");
            conn.query_row(&sql, [skill_id], row_to_hand_skill)
                .optional()
                .map_err(|e| db_err(503, STORAGE_ERROR, e))
        },
    )
}

pub(crate) fn mutate_hand_skills_with_ledger<T>(
    context: &RuntimeContext,
    f: impl FnOnce(&Transaction<'_>) -> Result<T, Failure>,
) -> Result<T, Failure> {
    with_write_tx_at_root(context.runtime_root(), f)
}

pub(crate) fn load_hand_skill_tx(
    tx: &Transaction<'_>,
    skill_id: &str,
) -> Result<Option<SkillRecord>, Failure> {
    let sql = format!("SELECT {HAND_SKILL_COLS} FROM hand_skills WHERE skill_id=?1");
    tx.query_row(&sql, [skill_id], row_to_hand_skill)
        .optional()
        .map_err(|e| db_err(503, STORAGE_ERROR, e))
}

pub(crate) fn save_hand_skill_tx(tx: &Transaction<'_>, rec: &SkillRecord) -> Result<(), Failure> {
    upsert_hand_skill_in_tx(tx, rec)?;
    prune_hand_skills_in_tx(tx)
}

// ---------------------------------------------------------------------------
// Eval blind A/B sessions
// ---------------------------------------------------------------------------

fn insert_raw_ab_session_in_tx(
    tx: &Transaction<'_>,
    s: &AbSessionStored,
) -> Result<(), Failure> {
    tx.execute(
        "INSERT OR IGNORE INTO eval_ab_sessions(
            id, created_at_ms, title, prompt, candidate_a_label, candidate_a_output,
            candidate_b_label, candidate_b_output, seed, left_is_a, vote, voted_at_ms,
            revealed, revealed_at_ms
        ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
        params![
            s.id,
            s.created_at_ms,
            s.title,
            s.prompt,
            s.candidate_a_label,
            s.candidate_a_output,
            s.candidate_b_label,
            s.candidate_b_output,
            s.seed.to_string(),
            i64::from(s.left_is_a),
            s.vote.map(AbVote::as_str),
            s.voted_at_ms,
            i64::from(s.revealed),
            s.revealed_at_ms,
        ],
    )
    .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
    Ok(())
}

fn prune_ab_sessions_in_tx(tx: &Transaction<'_>) -> Result<(), Failure> {
    tx.execute(
        "DELETE FROM eval_ab_sessions WHERE seq NOT IN (
            SELECT seq FROM eval_ab_sessions ORDER BY seq DESC LIMIT ?1
        )",
        [AB_SESSIONS_MAX as i64],
    )
    .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
    Ok(())
}

fn row_to_ab_session(row: &rusqlite::Row<'_>) -> rusqlite::Result<AbSessionStored> {
    let seed_raw: String = row.get(8)?;
    let seed = seed_raw.parse::<u64>().map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(8, rusqlite::types::Type::Text, Box::new(e))
    })?;
    let left_is_a_raw: i64 = row.get(9)?;
    let vote_raw: Option<String> = row.get(10)?;
    let vote = match vote_raw {
        Some(v) => Some(AbVote::parse(&v).ok_or_else(|| {
            rusqlite::Error::FromSqlConversionFailure(
                10,
                rusqlite::types::Type::Text,
                Box::new(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "invalid ab vote",
                )),
            )
        })?),
        None => None,
    };
    let revealed_raw: i64 = row.get(12)?;
    Ok(AbSessionStored {
        id: row.get(0)?,
        created_at_ms: row.get(1)?,
        title: row.get(2)?,
        prompt: row.get(3)?,
        candidate_a_label: row.get(4)?,
        candidate_a_output: row.get(5)?,
        candidate_b_label: row.get(6)?,
        candidate_b_output: row.get(7)?,
        seed,
        left_is_a: left_is_a_raw != 0,
        vote,
        voted_at_ms: row.get(11)?,
        revealed: revealed_raw != 0,
        revealed_at_ms: row.get(13)?,
    })
}

const AB_SESSION_COLS: &str =
    "id, created_at_ms, title, prompt, candidate_a_label, candidate_a_output,
     candidate_b_label, candidate_b_output, seed, left_is_a, vote, voted_at_ms,
     revealed, revealed_at_ms";

pub(crate) fn list_ab_sessions(canonical_root: &Path) -> Result<Vec<AbSessionStored>, Failure> {
    with_read_at_root(canonical_root, Vec::new, |conn| {
        let sql = format!("SELECT {AB_SESSION_COLS} FROM eval_ab_sessions ORDER BY seq ASC");
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
        let rows = stmt
            .query_map([], row_to_ab_session)
            .map_err(|e| db_err(503, STORAGE_ERROR, e))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| fail(503, DAMAGED_ERROR));
        rows
    })
}

pub(crate) fn create_ab_session(
    canonical_root: &Path,
    build: impl FnOnce(&str) -> AbSessionStored,
) -> Result<AbSessionStored, Failure> {
    with_write_tx_at_root(canonical_root, |tx| {
        let id_num = next_counter_in_tx(tx, META_NEXT_AB_ID)?;
        let id = format!("ab{id_num}");
        let session = build(&id);
        insert_raw_ab_session_in_tx(tx, &session)?;
        prune_ab_sessions_in_tx(tx)?;
        Ok(session)
    })
}

pub(crate) fn mutate_ab_session(
    canonical_root: &Path,
    session_id: &str,
    update: impl FnOnce(&mut AbSessionStored) -> Result<(), Failure>,
) -> Result<(AbSessionStored, Vec<AbSessionStored>), Failure> {
    with_write_tx_at_root(canonical_root, |tx| {
        let select_sql = format!("SELECT {AB_SESSION_COLS} FROM eval_ab_sessions WHERE id=?1");
        let mut session = tx
            .query_row(&select_sql, [session_id], row_to_ab_session)
            .optional()
            .map_err(|e| db_err(503, STORAGE_ERROR, e))?
            .ok_or_else(|| fail(404, "eval ab session not found"))?;
        update(&mut session)?;
        tx.execute(
            "UPDATE eval_ab_sessions SET vote=?2, voted_at_ms=?3, revealed=?4, revealed_at_ms=?5 WHERE id=?1",
            params![
                session.id,
                session.vote.map(AbVote::as_str),
                session.voted_at_ms,
                i64::from(session.revealed),
                session.revealed_at_ms,
            ],
        )
        .map_err(|e| db_err(503, STORAGE_ERROR, e))?;

        let all_sql = format!("SELECT {AB_SESSION_COLS} FROM eval_ab_sessions ORDER BY seq ASC");
        let mut stmt = tx
            .prepare(&all_sql)
            .map_err(|e| db_err(503, STORAGE_ERROR, e))?;
        let all = stmt
            .query_map([], row_to_ab_session)
            .map_err(|e| db_err(503, STORAGE_ERROR, e))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| fail(503, DAMAGED_ERROR))?;
        Ok((session, all))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Fixture {
        root: PathBuf,
        context: RuntimeContext,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    impl Fixture {
        fn new(label: &str) -> Self {
            static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let root = crate::install_root::development_root(std::env::temp_dir().join(format!(
                "her-553-evostore-{label}-{}-{}-{n}",
                std::process::id(),
                crate::parity_clock::now_ms()
            )));
            for dir in ["config", "data", "resources"] {
                fs::create_dir_all(root.join(dir)).unwrap();
            }
            fs::write(
                root.join("config/config.json"),
                json!({
                    "consoleToken": "fixture-token",
                    "ownerQQ": 8808,
                    "allow": {"groups": [420042], "private": [8808]}
                })
                .to_string(),
            )
            .unwrap();
            fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
            fs::write(root.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();
            fs::write(
                root.join("dependencies.json"),
                r#"{"model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#,
            )
            .unwrap();
            let context = RuntimeContext::from_root(&root).unwrap();
            Self { root, context }
        }
    }

    #[test]
    fn sidecar_disappearance_between_inspection_and_open_is_rechecked() {
        let fix = Fixture::new("sidecar-race");
        for name in [
            "evolution.db-wal",
            "evolution.db-shm",
            "evolution.db-journal",
            DB_FILE,
            "legacy.json",
        ] {
            let path = fix.root.join("data").join(name);
            fs::write(&path, b"fixture").unwrap();
            let result = check_plain_with(&path, "fixture", |p| {
                fs::remove_file(p).unwrap();
                open_no_follow_readonly(p)
            });
            if matches!(name, "evolution.db-wal" | "evolution.db-shm") {
                assert!(!result.unwrap());
            } else {
                assert_eq!(result.unwrap_err().0, 503, "{name}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn sidecar_unlinked_after_open_is_absent() {
        let fix = Fixture::new("sidecar-unlink");
        let path = fix.root.join("data").join("evolution.db-shm");
        fs::write(&path, b"fixture").unwrap();
        let result = check_plain_with(&path, "fixture", |p| {
            let file = open_no_follow_readonly(p)?;
            fs::remove_file(p)?;
            Ok(file)
        });
        assert!(!result.unwrap());
    }

    #[test]
    fn sidecar_recheck_is_bounded_and_revalidates_the_replacement() {
        let fix = Fixture::new("sidecar-replace");
        let root = fix.context.runtime_root();
        let path = root.join("data").join("evolution.db-wal");
        fs::write(&path, b"fixture").unwrap();
        assert!(validate_db_and_sidecars(root, PathIntent::ReadOptionalFile).is_ok());
        assert!(check_plain_one_link_if_exists(&path, "fixture").unwrap());

        for (kind, expected_calls) in [
            (std::io::ErrorKind::PermissionDenied, 1),
            (std::io::ErrorKind::NotFound, 2),
        ] {
            let mut calls = 0;
            let result = check_plain_with(&path, "fixture", |_| {
                calls += 1;
                Err(kind.into())
            });
            assert_eq!(calls, expected_calls);
            assert_eq!(result.unwrap_err().0, 503);
        }
        let alias = root.join("data").join("alias");
        for linked in [false, true] {
            let mut calls = 0;
            let result = check_plain_with(&path, "fixture", |p| {
                calls += 1;
                if calls == 1 {
                    if linked {
                        fs::rename(p, &alias)?;
                        fs::hard_link(&alias, p)?;
                    } else {
                        fs::remove_file(p)?;
                        fs::write(p, b"fresh")?;
                    }
                    return Err(std::io::ErrorKind::NotFound.into());
                }
                open_no_follow_readonly(p)
            });
            assert_eq!(calls, 2);
            let checked = validate_db_and_sidecars(root, PathIntent::ReadOptionalFile);
            if linked {
                assert_eq!(
                    result.unwrap_err(),
                    fail(503, "fixture is redirected or invalid")
                );
                assert_eq!(
                    checked.unwrap_err(),
                    fail(503, "evolution database sidecar is redirected or invalid")
                );
            } else {
                assert!(result.unwrap());
                assert!(checked.is_ok());
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn sidecar_disappearance_during_canonicalization_is_rechecked() {
        use crate::runtime::BEFORE_CANONICALIZE;
        struct ResetHook;
        impl Drop for ResetHook {
            fn drop(&mut self) {
                BEFORE_CANONICALIZE.with(|slot| *slot.borrow_mut() = None);
            }
        }

        let fix = Fixture::new("sidecar-resolve");
        let root = fix.context.runtime_root();
        for (name, denied) in [
            ("evolution.db-wal", false),
            ("evolution.db-shm", false),
            ("evolution.db-wal", true),
            ("evolution.db-journal", false),
            (DB_FILE, false),
        ] {
            let path = root.join("data").join(name);
            fs::write(&path, b"fixture").unwrap();
            let target = path.clone();
            let mut attempted = false;
            BEFORE_CANONICALIZE.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move |candidate| {
                    if candidate == target {
                        assert!(!attempted);
                        attempted = true;
                        if denied {
                            return Err(std::io::ErrorKind::PermissionDenied.into());
                        }
                        fs::remove_file(candidate)?;
                    }
                    Ok(())
                }));
            });
            let _reset = ResetHook;
            let result = validate_db_and_sidecars(root, PathIntent::ReadOptionalFile);
            assert_eq!(path.exists(), denied);
            if !denied && matches!(name, "evolution.db-wal" | "evolution.db-shm") {
                assert!(result.is_ok(), "{name} {result:?}");
            } else {
                assert_eq!(result.unwrap_err(), fail(503, STORAGE_ERROR));
            }
        }
    }

    #[test]
    fn empty_runtime_startup_import_is_noop_and_creates_no_db() {
        let fix = Fixture::new("empty-noop");
        assert!(!import_legacy_if_present(&fix.context).unwrap());
        assert!(!fix.root.join("data/evolution.db").exists());

        // Read-only queries on empty runtime must not create data/evolution.db.
        assert!(!is_recently_rejected(&fix.context, "p1", "fp").unwrap());
        assert_eq!(accepted_rounds_count(&fix.context, "p1"), 0);
        assert!(load_playbook_snapshot(&fix.context).unwrap().proposals.is_empty());
        assert!(load_hand_skills(&fix.context).unwrap().is_empty());
        assert!(list_ab_sessions(fix.context.runtime_root()).unwrap().is_empty());
        assert_eq!(load_persona_suggestions_doc(&fix.context).unwrap()["suggestions"], json!([]));
        assert!(
            !fix.root.join("data/evolution.db").exists(),
            "read-only operations on empty runtime must not create data/evolution.db"
        );
    }

    #[test]
    fn malformed_legacy_json_fails_closed_without_creating_db_or_renaming_files() {
        let fix = Fixture::new("malformed-fail-closed");
        let valid_ledger = json!({
            "format": 1,
            "nextId": 2,
            "entries": [{
                "id": "el1",
                "created_at_ms": 1000,
                "round": 1,
                "tier": "tier1_persona",
                "target_kind": "persona",
                "target_id": "p1",
                "problem_tag": "tone",
                "status": "accepted",
                "edit_summary": "ok",
                "edit_fingerprint": "fp1",
                "rationale": "r",
                "predicted_outcome": "p",
                "observed_outcome": "o",
                "model_route": "local",
                "model_id": "m1",
                "version_before": 1,
                "version_after": 2,
                "suggestion_id": "ps1",
                "gate_summary": null
            }],
            "recentRejections": []
        });
        fs::write(
            fix.root.join("data/evolution-ledger.json"),
            valid_ledger.to_string(),
        )
        .unwrap();
        let corrupt_bytes = b"{not valid json";
        fs::write(fix.root.join("data/persona-suggestions.json"), corrupt_bytes).unwrap();

        let err = import_legacy_if_present(&fix.context).unwrap_err();
        assert_eq!(err.0, 503, "{err:?}");
        assert!(
            !fix.root.join("data/evolution.db").exists(),
            "failed import must not create evolution.db"
        );
        assert!(fix.root.join("data/evolution-ledger.json").exists());
        assert!(!fix.root.join("data/evolution-ledger.json.migrated").exists());
        assert_eq!(
            fs::read(fix.root.join("data/persona-suggestions.json")).unwrap(),
            corrupt_bytes,
            "malformed legacy JSON must remain intact on disk"
        );
        assert!(!fix.root.join("data/persona-suggestions.json.migrated").exists());
    }

    #[test]
    fn startup_import_migrates_all_five_stores_idempotently_and_renames_to_migrated() {
        let fix = Fixture::new("import-all-five");
        fs::create_dir_all(fix.root.join("data/skills")).unwrap();
        fs::create_dir_all(fix.root.join("data/eval")).unwrap();

        fs::write(
            fix.root.join("data/evolution-ledger.json"),
            json!({
                "format": 1,
                "nextId": 3,
                "entries": [{
                    "id": "el2",
                    "created_at_ms": 2000,
                    "round": 1,
                    "tier": "tier1_persona",
                    "target_kind": "persona",
                    "target_id": "p1",
                    "problem_tag": "tone",
                    "status": "rejected",
                    "edit_summary": "notes: x",
                    "edit_fingerprint": "fp-rej",
                    "rationale": "r",
                    "predicted_outcome": "p",
                    "observed_outcome": "o",
                    "model_route": "local",
                    "model_id": "m1",
                    "version_before": 1,
                    "version_after": null,
                    "suggestion_id": "ps1",
                    "gate_summary": null
                }],
                "recentRejections": [{
                    "target_id": "p1",
                    "edit_fingerprint": "fp-rej",
                    "problem_tag": "tone",
                    "status": "rejected",
                    "created_at_ms": 2000,
                    "entry_id": "el2",
                    "model_route": "local"
                }]
            })
            .to_string(),
        )
        .unwrap();

        fs::write(
            fix.root.join("data/persona-suggestions.json"),
            json!({
                "format": 1,
                "nextId": 4,
                "autoPaused": {
                    "p1": {"paused": true, "reason": "weeklyLimit", "detail": "fixture paused", "pausedAt": 1}
                },
                "suggestions": [{
                    "id": "ps1",
                    "personaId": "p1",
                    "personaName": "小鲸鱼",
                    "conversation": "group:420042",
                    "baseVersion": 1,
                    "part": "notes",
                    "proposedText": "喜欢大海。",
                    "reason": "test",
                    "evidenceMessageIds": ["7001"],
                    "status": "pending",
                    "mode": "manual",
                    "createdAt": 100
                }]
            })
            .to_string(),
        )
        .unwrap();

        fs::write(
            fix.root.join("data/playbooks.json"),
            json!({
                "format": 1,
                "nextId": 2,
                "nextAuditId": 2,
                "proposals": [{
                    "id": "pb1",
                    "createdAtMs": 100,
                    "target": "prompt.notAClerk",
                    "targetKind": "prompt_text",
                    "status": "pending",
                    "inputOrigin": "synthetic_fixture",
                    "baselineText": "a",
                    "proposedText": "b",
                    "previousText": null,
                    "rationale": "r",
                    "problemTag": "tone",
                    "predictedOutcome": "o",
                    "editFingerprint": "fp-pb",
                    "modelRoute": "local",
                    "modelId": "m1",
                    "usedLocalPlanner": true,
                    "criticEvaluated": false,
                    "gateSummary": {"passed": true},
                    "rejectionReason": null,
                    "approvedAtMs": null,
                    "rejectedAtMs": null,
                    "rolledBackAtMs": null,
                    "settingRevision": null,
                    "rollbackRevision": null
                }],
                "refusalAudit": [{
                    "id": "pa1",
                    "createdAtMs": 50,
                    "kind": "tier3_refusal",
                    "target": "rules.redLines.noLeaks",
                    "reason": "blocked",
                    "inputOrigin": "synthetic_fixture",
                    "modelRoute": "policy-guard",
                    "modelId": "policy-guard"
                }],
                "activeDigestPrompt": {
                    "proposalId": "pb0",
                    "text": "custom digest",
                    "previousText": null,
                    "activatedAtMs": 40
                }
            })
            .to_string(),
        )
        .unwrap();

        fs::write(
            fix.root.join("data/skills/catalog.json"),
            json!({
                "format": 1,
                "skills": [{
                    "skillId": "fetch-logs",
                    "status": "pending",
                    "candidateKind": "domain",
                    "sandboxKind": "linux_worker_vm",
                    "taskId": "t1",
                    "summary": "read logs",
                    "rationale": "helpful",
                    "problemTag": "ops",
                    "modelRoute": "local",
                    "modelId": "m1",
                    "probesExecuted": 1,
                    "probeOutcomes": [],
                    "gateSummary": {"passed": true},
                    "updatedAtMs": 100,
                    "approvedAtMs": null,
                    "rejectedAtMs": null,
                    "rolledBackAtMs": null,
                    "pendingBundle": null,
                    "approvedBundle": null,
                    "previousApprovedBundle": null
                }]
            })
            .to_string(),
        )
        .unwrap();

        fs::write(
            fix.root.join("data/eval/ab-sessions.json"),
            json!({
                "format": 1,
                "nextId": 2,
                "sessions": [{
                    "id": "ab1",
                    "createdAtMs": 10,
                    "title": "t",
                    "prompt": "hi",
                    "candidateALabel": "A",
                    "candidateAOutput": "outA",
                    "candidateBLabel": "B",
                    "candidateBOutput": "outB",
                    "seed": 42,
                    "leftIsA": true,
                    "vote": "left",
                    "votedAtMs": 20,
                    "revealed": false,
                    "revealedAtMs": null
                }]
            })
            .to_string(),
        )
        .unwrap();

        assert!(import_legacy_if_present(&fix.context).unwrap());
        assert!(fix.root.join("data/evolution.db").exists());
        for rel in [
            "data/evolution-ledger.json",
            "data/persona-suggestions.json",
            "data/playbooks.json",
            "data/skills/catalog.json",
            "data/eval/ab-sessions.json",
        ] {
            assert!(!fix.root.join(rel).exists(), "{rel} should be renamed");
            assert!(
                fix.root.join(format!("{rel}.migrated")).exists(),
                "{rel}.migrated should exist"
            );
        }

        // Verify WAL + synchronous=FULL + imported contents.
        let conn = Connection::open(fix.root.join("data/evolution.db")).unwrap();
        let mode: String = conn.query_row("PRAGMA journal_mode", [], |r| r.get(0)).unwrap();
        let sync: i64 = conn.query_row("PRAGMA synchronous", [], |r| r.get(0)).unwrap();
        assert!(mode.eq_ignore_ascii_case("wal"), "mode={mode}");
        assert_eq!(sync, 2, "synchronous=FULL must be 2");

        assert!(is_recently_rejected(&fix.context, "p1", "fp-rej").unwrap());
        let pb = load_playbook_snapshot(&fix.context).unwrap();
        assert_eq!(pb.proposals.len(), 1);
        assert_eq!(pb.proposals[0].status, ProposalStatus::Pending);
        assert_eq!(pb.refusal_audit.len(), 1);
        assert_eq!(pb.active_digest_prompt.unwrap().text, "custom digest");
        assert_eq!(load_hand_skills(&fix.context).unwrap().len(), 1);
        assert_eq!(list_ab_sessions(fix.context.runtime_root()).unwrap().len(), 1);
        let ps = load_persona_suggestions_doc(&fix.context).unwrap();
        assert_eq!(ps["suggestions"].as_array().unwrap().len(), 1);
        assert_eq!(ps["autoPaused"]["p1"]["paused"], true);

        // Idempotent second run (even if a legacy file remained unrenamed after crash).
        fs::copy(
            fix.root.join("data/evolution-ledger.json.migrated"),
            fix.root.join("data/evolution-ledger.json"),
        )
        .unwrap();
        assert!(import_legacy_if_present(&fix.context).unwrap());
        assert!(!fix.root.join("data/evolution-ledger.json").exists());
        let (entries, _) = load_ledger_all(&fix.context).unwrap();
        assert_eq!(entries.len(), 1, "idempotent re-import must not duplicate rows");
    }

    #[test]
    fn multi_table_transaction_rolls_back_atomically_on_error() {
        let fix = Fixture::new("atomic-rollback");
        let err = with_write_tx_at_root(fix.context.runtime_root(), |tx| {
            let suggestion = json!({
                "personaId": "p1",
                "status": "applied",
                "mode": "auto",
                "createdAt": 100
            });
            insert_new_suggestion_tx(tx, suggestion)?;
            insert_ledger_entry_in_tx(
                tx,
                NewLedgerEntry {
                    created_at_ms: Some(100),
                    round: None,
                    tier: LedgerTier::Tier1Persona,
                    target_kind: "persona".into(),
                    target_id: "".into(), // triggers Err(400) after suggestion insert
                    problem_tag: "tone".into(),
                    status: LedgerStatus::Accepted,
                    edit_summary: "s".into(),
                    edit_fingerprint: "fp".into(),
                    rationale: "r".into(),
                    predicted_outcome: "p".into(),
                    observed_outcome: "o".into(),
                    model_route: "local".into(),
                    model_id: "m1".into(),
                    version_before: Some(1),
                    version_after: Some(2),
                    suggestion_id: Some("ps1".into()),
                    gate_summary: None,
                },
            )?;
            Ok(())
        })
        .unwrap_err();
        assert_eq!(err.0, 400);

        let ps_doc = load_persona_suggestions_doc(&fix.context).unwrap();
        assert_eq!(ps_doc["suggestions"].as_array().unwrap().len(), 0);
        let (entries, _) = load_ledger_all(&fix.context).unwrap();
        assert_eq!(entries.len(), 0);
    }

    #[test]
    fn imports_ui_fixture_persona_suggestions_shape_on_startup() {
        let fix = Fixture::new("ui-fixture-import");
        fs::write(
            fix.root.join("data/persona-suggestions.json"),
            json!({
                "format": 1,
                "nextId": 3,
                "autoPaused": {
                    "p1": { "paused": true, "reason": "weeklyLimit", "detail": "fixture paused", "pausedAt": 1 }
                },
                "suggestions": [
                    {
                        "id": "ps1",
                        "personaId": "p1",
                        "personaName": "Fixture persona v2",
                        "conversation": "group:9001",
                        "baseVersion": 2,
                        "part": "notes",
                        "proposedText": "Fixture suggestion note.",
                        "reason": "Fixture seeded suggestion 1",
                        "evidenceMessageIds": ["7001"],
                        "patch": { "notes": "Fixture suggestion note." },
                        "status": "pending",
                        "mode": "manual",
                        "createdAt": 1
                    },
                    {
                        "id": "ps2",
                        "personaId": "p1",
                        "personaName": "Fixture persona v2",
                        "conversation": "group:9001",
                        "baseVersion": 2,
                        "part": "notes",
                        "proposedText": "Fixture rejected suggestion note.",
                        "reason": "Fixture seeded suggestion 2",
                        "evidenceMessageIds": ["7002"],
                        "patch": { "notes": "Fixture rejected suggestion note." },
                        "status": "rejected",
                        "mode": "manual",
                        "createdAt": 2
                    }
                ]
            })
            .to_string(),
        )
        .unwrap();

        assert!(import_legacy_if_present(&fix.context).unwrap());
        assert!(!fix.root.join("data/persona-suggestions.json").exists());
        assert!(fix.root.join("data/persona-suggestions.json.migrated").exists());

        let ps_doc = load_persona_suggestions_doc(&fix.context).unwrap();
        assert_eq!(ps_doc["autoPaused"]["p1"]["paused"], true);
        assert_eq!(ps_doc["suggestions"].as_array().unwrap().len(), 2);
        let next = crate::persona_suggestions::mutate_persona_suggestions(&fix.context, |tx| {
            insert_new_suggestion_tx(
                tx,
                json!({
                    "personaId": "p1",
                    "status": "pending",
                    "mode": "manual",
                    "createdAt": 3
                }),
            )
        })
        .unwrap();
        assert_eq!(next["id"], "ps3");
    }

    #[test]
    fn recovers_empty_version_zero_db_during_legacy_import_and_rejects_non_empty_v0() {
        // 1. Empty 0-byte evolution.db (crash right after creation before schema commit) recovers cleanly.
        let fix_empty = Fixture::new("v0-empty-recover");
        fs::write(fix_empty.root.join("data/evolution.db"), b"").unwrap();
        fs::write(
            fix_empty.root.join("data/evolution-ledger.json"),
            json!({
                "format": 1,
                "nextId": 2,
                "entries": [{
                    "id": "el1",
                    "created_at_ms": 100,
                    "round": 1,
                    "tier": "tier1_persona",
                    "target_kind": "persona",
                    "target_id": "p1",
                    "problem_tag": "tone",
                    "status": "accepted",
                    "edit_summary": "recover v0",
                    "edit_fingerprint": "fp-v0",
                    "rationale": "r",
                    "predicted_outcome": "p",
                    "observed_outcome": "o",
                    "model_route": "local",
                    "model_id": "m1",
                    "version_before": 1,
                    "version_after": 2,
                    "suggestion_id": null,
                    "gate_summary": null
                }],
                "recentRejections": []
            })
            .to_string(),
        )
        .unwrap();
        assert!(import_legacy_if_present(&fix_empty.context).unwrap());
        let (entries, _) = load_ledger_all(&fix_empty.context).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, "el1");
        assert!(fix_empty.root.join("data/evolution-ledger.json.migrated").exists());

        // 2. Non-empty version-0 DB (has user tables but user_version == 0) must still fail closed as damaged.
        let fix_non_empty = Fixture::new("v0-non-empty-damaged");
        {
            let conn = Connection::open(fix_non_empty.root.join("data/evolution.db")).unwrap();
            conn.execute_batch("CREATE TABLE stray_table (id INTEGER PRIMARY KEY);")
                .unwrap();
        }
        let err = load_ledger_all(&fix_non_empty.context).unwrap_err();
        assert_eq!(err.0, 503);
        assert!(
            err.1.contains("damaged"),
            "non-empty version-0 DB must fail closed as damaged: {err:?}"
        );
    }

    #[test]
    fn rename_to_migrated_is_idempotent_when_source_already_retired() {
        let fix = Fixture::new("rename-migrated-race");
        let source = fix.root.join("data/evolution-ledger.json");
        let target = fix.root.join("data/evolution-ledger.json.migrated");
        fs::write(&target, b"{\"already\":\"retired\"}").unwrap();
        // Source is already gone (retired by another process); must succeed and preserve target.
        rename_to_migrated(&source).unwrap();
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "{\"already\":\"retired\"}"
        );
    }

    #[test]
    fn legacy_playbook_interrupted_non_digest_transition_fails_closed_and_digest_resolves() {
        // 1. Non-digest Activating / RollingBack must fail closed without creating evolution.db or renaming file.
        for status in ["activating", "rolling_back"] {
            let fix = Fixture::new(&format!("interrupted-{status}"));
            fs::write(
                fix.root.join("data/playbooks.json"),
                json!({
                    "format": 1,
                    "nextId": 2,
                    "nextAuditId": 1,
                    "proposals": [{
                        "id": "pb1",
                        "createdAtMs": 100,
                        "target": "prompt.groupConduct",
                        "targetKind": "settings_prompt",
                        "status": status,
                        "inputOrigin": "synthetic_fixture",
                        "baselineText": "",
                        "proposedText": "自然接话",
                        "rationale": "r",
                        "problemTag": "t",
                        "predictedOutcome": "p",
                        "editFingerprint": "fp1",
                        "modelRoute": "local",
                        "modelId": "m1",
                        "usedLocalPlanner": true,
                        "gateSummary": {"passed": true}
                    }],
                    "refusalAudit": []
                })
                .to_string(),
            )
            .unwrap();
            let err = import_legacy_if_present(&fix.context).unwrap_err();
            assert_eq!(err.0, 503);
            assert!(
                err.1.contains("interrupted transition"),
                "expected interrupted transition error for {status}: {err:?}"
            );
            assert!(
                !fix.root.join("data/evolution.db").exists(),
                "fail-closed import must not create evolution.db"
            );
            assert!(
                fix.root.join("data/playbooks.json").exists(),
                "fail-closed import must keep playbooks.json untouched"
            );
        }

        // 2. digest.prompt Activating / RollingBack resolves cleanly against activeDigestPrompt.
        let fix = Fixture::new("interrupted-digest-resolve");
        fs::write(
            fix.root.join("data/playbooks.json"),
            json!({
                "format": 1,
                "nextId": 5,
                "nextAuditId": 1,
                "activeDigestPrompt": {
                    "proposalId": "pb1",
                    "text": "活跃摘要提示词",
                    "previousText": null,
                    "activatedAtMs": 200
                },
                "proposals": [
                    {
                        "id": "pb1",
                        "createdAtMs": 100,
                        "target": "digest.prompt",
                        "targetKind": "digest_prompt",
                        "status": "activating",
                        "inputOrigin": "synthetic_fixture",
                        "baselineText": "",
                        "proposedText": "活跃摘要提示词",
                        "rationale": "r",
                        "problemTag": "t",
                        "predictedOutcome": "p",
                        "editFingerprint": "fp1",
                        "modelRoute": "local",
                        "modelId": "m1",
                        "usedLocalPlanner": true,
                        "gateSummary": {"passed": true}
                    },
                    {
                        "id": "pb2",
                        "createdAtMs": 110,
                        "target": "digest.prompt",
                        "targetKind": "digest_prompt",
                        "status": "activating",
                        "inputOrigin": "synthetic_fixture",
                        "baselineText": "",
                        "proposedText": "未生效摘要提示词",
                        "rationale": "r",
                        "problemTag": "t",
                        "predictedOutcome": "p",
                        "editFingerprint": "fp2",
                        "modelRoute": "local",
                        "modelId": "m1",
                        "usedLocalPlanner": true,
                        "gateSummary": {"passed": true}
                    },
                    {
                        "id": "pb3",
                        "createdAtMs": 120,
                        "target": "digest.prompt",
                        "targetKind": "digest_prompt",
                        "status": "rolling_back",
                        "inputOrigin": "synthetic_fixture",
                        "baselineText": "",
                        "proposedText": "已回滚摘要提示词",
                        "rationale": "r",
                        "problemTag": "t",
                        "predictedOutcome": "p",
                        "editFingerprint": "fp3",
                        "modelRoute": "local",
                        "modelId": "m1",
                        "usedLocalPlanner": true,
                        "gateSummary": {"passed": true}
                    }
                ],
                "refusalAudit": []
            })
            .to_string(),
        )
        .unwrap();
        assert!(import_legacy_if_present(&fix.context).unwrap());
        let state = load_playbook_snapshot(&fix.context).unwrap();
        let status_of = |id: &str| {
            state
                .proposals
                .iter()
                .find(|p| p.id == id)
                .map(|p| p.status)
                .unwrap()
        };
        assert_eq!(status_of("pb1"), ProposalStatus::Approved);
        assert_eq!(status_of("pb2"), ProposalStatus::Pending);
        assert_eq!(status_of("pb3"), ProposalStatus::RolledBack);
    }
}
