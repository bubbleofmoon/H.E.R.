//! SQLite memory store (`data/memory.db`): ACL scope resolution, FTS5 bigram search,
//! and strict `private` visibility (limited to owners and the originating private chat).

use rusqlite::{params, Connection, OptionalExtension, ToSql};

mod dense;
pub mod gate2;
pub mod migrate;
pub mod parity_clock;
mod store;

pub use dense::{
    run_sql_within, BatchEncodeResult, DenseModel, DenseModelSpec, DenseProbe,
    DenseUnavailableReason, EmbeddingFn, FileStamp, ModelResources, PendingQueryEmbed,
    SemanticQuery, SqlDeadlineGuard, MULTILINGUAL_E5_SMALL,
};
pub use gate2::{load_gate2_thresholds_json, Gate2Thresholds};
pub use migrate::{
    MemoryMigrator, MigrationPhase, MigrationPhaseState, MigrationPrecheck, MigrationStatus,
    PendingEmbeddingBatch, StepOutcome,
};
use parity_clock::now_ms;
pub use store::coverage::{
    digest_counts, DigestCounts, DigestCoverage, DigestReceipt, JointCounts,
};
pub use store::{
    affinity_band, ActiveMemoryRecord, Admin, AffinityAdminAction, AffinityAdminConflict,
    AffinityRejectReason, AffinityUpdateOutcome, AffinityView, CardEvidenceInput,
    CardVersionWithEvidence, DatedEvent, DigestCardWrite, DigestCursor, DigestMemorySupersession,
    EventSourceLink, ForgetError, ImpressionCard, ImpressionCardEvidence, ImpressionCardVersion,
    MemoryStore, NewDatedEvent, NewMemory, PersonAffinity, PersonCardDetail, PersonCardSummary,
    ReadOnlyOpenError, Reader, VerifiedMessage, VisibleCard, AFFINITY_24H_MAX_ABS_DELTA,
    AFFINITY_24H_WINDOW_MS, AFFINITY_DECAY_PERIOD_MS, AFFINITY_DELTA_CLAMP, AFFINITY_MAX_SCORE,
    AFFINITY_MIN_SCORE, DEFAULT_AFFINITY_SCORE,
};

/// Offline calibration receipts and private evaluation samples must stay
/// outside every checkout. The caller separately verifies path containment
/// and rejects redirects before creating directories or publishing files.
pub fn check_evidence_destination(path: &std::path::Path) -> Result<(), &'static str> {
    for part in path.ancestors() {
        if part
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case(".git"))
        {
            return Err("refusing a Git metadata destination");
        }
        // Inspect the entry itself. A directory, worktree file or dangling
        // link all represent boundaries, even in another checkout.
        match std::fs::symlink_metadata(part.join(".git")) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Ok(_) => return Err("refusing output inside a Git checkout or worktree"),
            Err(_) => return Err("cannot inspect output checkout boundary"),
        }
    }
    Ok(())
}

/// Current memory schema version (`PRAGMA user_version`). Version 1 is the frozen
/// `spec/memory-schema.sql`, version 2 adds `digest_cursor`, version 3 adds `memory_provenance`,
/// version 4 adds the derived embedding cache, version 5 adds impression cards and digest token usage,
/// version 6 adds `dated_events`, and version 7 adds scoped `person_affinity`,
/// `person_affinity_updates`, and `affinity_scope_generations`.
pub const SCHEMA_VERSION: i64 = 7;
const PROVENANCE_V3: &str = "CREATE TABLE IF NOT EXISTS memory_provenance (
  memory_id INTEGER PRIMARY KEY, message_id TEXT, attributed_to TEXT, author_id TEXT, message_at INTEGER, message_seq INTEGER, superseded_by INTEGER
);
CREATE INDEX IF NOT EXISTS memory_provenance_message ON memory_provenance(message_id);
CREATE TRIGGER IF NOT EXISTS remove_memory_provenance AFTER DELETE ON memory
BEGIN DELETE FROM memory_provenance WHERE memory_id=OLD.id; END;";
/// Version 2: the Digest's progress per conversation and sequence space, written with its memories.
const DIGEST_CURSOR_V2: &str = "CREATE TABLE IF NOT EXISTS digest_cursor (
  conversation TEXT NOT NULL, space TEXT NOT NULL, through_seq INTEGER NOT NULL, updated_at INTEGER NOT NULL,
  replies_ms INTEGER NOT NULL DEFAULT 0, replies_seq INTEGER NOT NULL DEFAULT 0, failed_at INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (conversation, space));";
/// Version 5: versioned evidence-linked impression cards and daily digest token accounting.
const IMPRESSION_CARDS_V5: &str = "CREATE TABLE IF NOT EXISTS impression_cards (
  id INTEGER PRIMARY KEY,
  person_id TEXT NOT NULL,
  scope TEXT NOT NULL,
  active_version INTEGER,
  pending_version INTEGER,
  updated_at INTEGER NOT NULL,
  UNIQUE(person_id, scope)
);
CREATE INDEX IF NOT EXISTS idx_impression_cards_scope ON impression_cards(scope, updated_at DESC);
CREATE TABLE IF NOT EXISTS impression_card_versions (
  id INTEGER PRIMARY KEY,
  card_id INTEGER NOT NULL REFERENCES impression_cards(id),
  version INTEGER NOT NULL,
  summary TEXT NOT NULL,
  provenance TEXT NOT NULL CHECK(provenance IN ('inference','owner_fact')),
  status TEXT NOT NULL CHECK(status IN ('active','pending','superseded')),
  created_at INTEGER NOT NULL,
  source_run TEXT,
  UNIQUE(card_id, version)
);
CREATE INDEX IF NOT EXISTS idx_card_versions_card ON impression_card_versions(card_id, version DESC);
CREATE TABLE IF NOT EXISTS impression_card_evidence (
  id INTEGER PRIMARY KEY,
  card_version_id INTEGER NOT NULL REFERENCES impression_card_versions(id),
  conversation TEXT NOT NULL,
  scope TEXT NOT NULL,
  message_seq INTEGER,
  quote TEXT NOT NULL,
  owner_fact INTEGER NOT NULL DEFAULT 0,
  superseded_by INTEGER,
  created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_card_evidence_version ON impression_card_evidence(card_version_id);
CREATE TABLE IF NOT EXISTS digest_token_usage (
  day TEXT PRIMARY KEY,
  tokens_used INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
);";
/// Version 6: dated events for shared history across digest, compaction and live notes.
const DATED_EVENTS_V6: &str = "CREATE TABLE IF NOT EXISTS dated_events (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  conversation TEXT NOT NULL,
  scope TEXT NOT NULL,
  occurred_at TEXT NOT NULL,
  saved_at INTEGER NOT NULL,
  participants_json TEXT NOT NULL,
  summary TEXT NOT NULL,
  sources_json TEXT NOT NULL,
  provenance TEXT NOT NULL CHECK(provenance IN ('fact','inference','owner_fact')),
  source_kind TEXT NOT NULL CHECK(source_kind IN ('digest','compaction','live_note')),
  superseded_by INTEGER,
  created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_dated_events_conv ON dated_events(conversation, superseded_by, occurred_at DESC, id DESC);
CREATE INDEX IF NOT EXISTS idx_dated_events_scope ON dated_events(scope, superseded_by, created_at DESC);";
/// Version 7: conversation-scoped per-person affinity, bounded update log, and admission generations.
const AFFINITY_V7: &str = "CREATE TABLE IF NOT EXISTS person_affinity (
  person_id TEXT NOT NULL,
  canonical_scope TEXT NOT NULL,
  score INTEGER NOT NULL DEFAULT 50 CHECK(score BETWEEN 0 AND 100),
  pinned INTEGER NOT NULL DEFAULT 0 CHECK(pinned IN (0, 1)),
  version INTEGER NOT NULL DEFAULT 1,
  updated_at INTEGER NOT NULL,
  last_interaction_at INTEGER NOT NULL,
  last_decay_at INTEGER NOT NULL,
  PRIMARY KEY (person_id, canonical_scope)
);
CREATE TABLE IF NOT EXISTS person_affinity_updates (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  person_id TEXT NOT NULL,
  canonical_scope TEXT NOT NULL,
  interaction_id TEXT,
  delta INTEGER NOT NULL,
  old_score INTEGER NOT NULL,
  new_score INTEGER NOT NULL,
  source TEXT NOT NULL CHECK(source IN ('decision','admin_set','admin_pin','admin_reset','decay')),
  created_at INTEGER NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_person_affinity_interaction
  ON person_affinity_updates(person_id, canonical_scope, interaction_id)
  WHERE interaction_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_person_affinity_updates_window
  ON person_affinity_updates(person_id, canonical_scope, created_at);
CREATE TABLE IF NOT EXISTS affinity_scope_generations (
  canonical_scope TEXT PRIMARY KEY,
  generation INTEGER NOT NULL DEFAULT 1,
  state TEXT NOT NULL DEFAULT 'active' CHECK(state IN ('active', 'revoking')),
  updated_at INTEGER NOT NULL
);";

const RUNTIME_META_DDL: &str = "CREATE TABLE IF NOT EXISTS memory_runtime_meta (
  id INTEGER PRIMARY KEY CHECK(id = 1),
  incarnation TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS memory_hit_receipts (
  receipt_id TEXT PRIMARY KEY,
  applied_at INTEGER NOT NULL
);";

static INCARNATION_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn mint_incarnation() -> String {
    let seq = INCARNATION_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("inc-{}-{nanos}-{seq}", std::process::id())
}

/// Initializes the `memory_runtime_meta` singleton row carrying the current database incarnation.
pub(crate) fn ensure_runtime_meta(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(RUNTIME_META_DDL)?;
    let inc = mint_incarnation();
    conn.execute(
        "INSERT OR IGNORE INTO memory_runtime_meta(id, incarnation) VALUES(1, ?1)",
        [&inc],
    )?;
    Ok(())
}

/// Returns the current database incarnation token, initializing runtime metadata if absent.
pub fn db_incarnation(conn: &Connection) -> rusqlite::Result<String> {
    db_incarnation_within(conn, None)
}

fn db_incarnation_within(
    conn: &Connection,
    deadline: Option<std::time::Instant>,
) -> rusqlite::Result<String> {
    check_sql_deadline(deadline)?;
    let has_meta: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='memory_runtime_meta')",
        [],
        |r| r.get(0),
    )?;
    if has_meta {
        check_sql_deadline(deadline)?;
        if let Some(inc) = conn
            .query_row(
                "SELECT incarnation FROM memory_runtime_meta WHERE id = 1",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()?
        {
            return Ok(inc);
        }
    }
    check_sql_deadline(deadline)?;
    if conn.is_readonly(rusqlite::MAIN_DB)? {
        // An untagged source is eligible for migration only through a writable preflight.
        return Err(rusqlite::Error::QueryReturnedNoRows);
    }
    atomic(conn, |tx| {
        ensure_runtime_meta(tx)?;
        tx.query_row(
            "SELECT incarnation FROM memory_runtime_meta WHERE id = 1",
            [],
            |r| r.get(0),
        )
    })
}

/// Rotates the database incarnation token (e.g. after restore replaces `memory.db`) so any detached
/// backfill, migration batch, or hit-recording job from a prior incarnation fails closed.
pub fn rotate_incarnation(conn: &Connection) -> rusqlite::Result<String> {
    let inc = mint_incarnation();
    atomic(conn, |tx| {
        tx.execute_batch(RUNTIME_META_DDL)?;
        tx.execute(
            "INSERT INTO memory_runtime_meta(id, incarnation) VALUES(1, ?1)
             ON CONFLICT(id) DO UPDATE SET incarnation = excluded.incarnation",
            [&inc],
        )?;
        Ok(())
    })?;
    Ok(inc)
}

/// Prepare an opened memory connection for the current schema with a caller-supplied SQLite busy timeout.
pub fn prepare_connection_with_timeout(
    conn: Connection,
    busy_timeout: std::time::Duration,
) -> Result<Connection, String> {
    prepare_in_place(&conn, busy_timeout, None).map_err(MigrationError::into_message)?;
    Ok(conn)
}

/// Preserve the SQLite status through open, schema preparation and write
/// so migration can retry contention without retrying a policy refusal.
#[derive(Debug)]
pub enum MigrationError {
    Sqlite(rusqlite::Error),
    Refused(String),
}

impl From<rusqlite::Error> for MigrationError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

impl From<String> for MigrationError {
    fn from(reason: String) -> Self {
        Self::Refused(reason)
    }
}

impl MigrationError {
    pub fn into_message(self) -> String {
        match self {
            Self::Sqlite(error) => error.to_string(),
            Self::Refused(reason) => reason,
        }
    }
}

/// Prepare without a SQLite busy wait, preserving its error code for migration retries.
pub fn prepare_connection_for_migration(conn: Connection) -> Result<Connection, MigrationError> {
    prepare_in_place(&conn, std::time::Duration::ZERO, None)?;
    Ok(conn)
}

/// Prepare under the Wake's original deadline and disarm before transferring the connection.
pub fn prepare_connection_within(
    conn: Connection,
    busy_timeout: std::time::Duration,
    deadline: std::time::Instant,
) -> Result<Connection, String> {
    run_sql_within(&conn, deadline, || {
        prepare_in_place(&conn, busy_timeout, Some(deadline))
    })
    .map_err(str::to_owned)?
    .map_err(MigrationError::into_message)?;
    Ok(conn)
}

fn prepare_in_place(
    conn: &Connection,
    busy_timeout: std::time::Duration,
    deadline: Option<std::time::Instant>,
) -> Result<(), MigrationError> {
    let check = || check_sql_deadline(deadline);
    // SQLite's busy sleep does not run VM progress callbacks. A timed connection must
    // not acquire a fresh wait allowance with every later statement.
    let busy_timeout = if deadline.is_some() {
        std::time::Duration::ZERO
    } else {
        busy_timeout
    };
    conn.busy_timeout(busy_timeout)?;
    // A newer schema is refused before the first write: the journal_mode change below rewrites the header.
    check()?;
    let stored: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if stored > SCHEMA_VERSION {
        return Err(MigrationError::Refused(
            "unsupported memory database version".into(),
        ));
    }
    check()?;
    let journal: String = conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
    if !journal.eq_ignore_ascii_case("wal") {
        // journal_mode cannot change in a transaction. Set it first; the schema's same-mode
        // PRAGMA is then harmless inside the transaction containing every DDL/seed operation.
        check()?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
    }
    check()?;
    let has_meta: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='memory_runtime_meta')",
            [],
            |r| r.get(0),
        )?;
    let has_incarnation = if has_meta {
        check()?;
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM memory_runtime_meta WHERE id = 1)",
            [],
            |r| r.get::<_, bool>(0),
        )?
    } else {
        false
    };
    if stored < SCHEMA_VERSION || !has_incarnation {
        check()?;
        let version = atomic(conn, |tx| {
            let v = migrate(tx)?;
            ensure_runtime_meta(tx)?;
            Ok(v)
        })?;
        if version != SCHEMA_VERSION {
            return Err(MigrationError::Refused(
                "unsupported memory database version".into(),
            ));
        }
        // The frozen v1 initializer sets a default 5 s timeout on the connection.
        conn.busy_timeout(busy_timeout)?;
    }
    Ok(())
}

/// Prepare an opened memory connection for the current schema. A newer version refuses to open.
pub fn prepare_connection(conn: Connection) -> Result<Connection, String> {
    prepare_connection_with_timeout(conn, std::time::Duration::from_secs(5))
}

/// Bring the schema to `SCHEMA_VERSION` inside one IMMEDIATE transaction and return the version
/// in force. Version 0 is every database made before versioning, including ones an older
/// initializer left incomplete: it is completed in place and stamped. A newer version is untouched.
fn migrate(conn: &Connection) -> rusqlite::Result<i64> {
    let mut version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version == 0 {
        complete_unversioned(conn)?;
        version = 1;
        conn.pragma_update(None, "user_version", version)?;
    }
    if version == 1 {
        conn.execute_batch(DIGEST_CURSOR_V2)?;
        version = 2;
        conn.pragma_update(None, "user_version", version)?;
    }
    if version == 2 {
        conn.execute_batch(PROVENANCE_V3)?;
        version = 3;
        conn.pragma_update(None, "user_version", version)?;
    }
    if version == 3 {
        conn.execute_batch(dense::CACHE_SCHEMA_V4)?;
        version = 4;
        conn.pragma_update(None, "user_version", version)?;
    }
    if version == 4 {
        conn.execute_batch(IMPRESSION_CARDS_V5)?;
        version = 5;
        conn.pragma_update(None, "user_version", version)?;
    }
    if version == 5 {
        conn.execute_batch(DATED_EVENTS_V6)?;
        version = 6;
        conn.pragma_update(None, "user_version", version)?;
    }
    if version == 6 {
        conn.execute_batch(AFFINITY_V7)?;
        version = 7;
        conn.pragma_update(None, "user_version", version)?;
    }
    Ok(version)
}

/// Existing rows, grants and FTS entries survive; only a missing FTS table is populated from rows.
fn complete_unversioned(conn: &Connection) -> rusqlite::Result<()> {
    let exists = |name: &str| -> rusqlite::Result<bool> {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name=?1)",
            [name],
            |r| r.get(0),
        )
    };
    let had_fts = exists("memory_fts")?;
    let had_acl = exists("memory_acl")?;
    let mut complete = true;
    for name in [
        "memory",
        "memory_fts",
        "memory_acl",
        "team",
        "team_member",
        "role_group",
        "role_group_session",
        "memory_audit",
        "idx_memory_owner",
        "idx_memory_recent",
        "idx_acl_reader",
    ] {
        complete &= exists(name)?;
    }
    if complete {
        return Ok(());
    }
    conn.execute_batch(include_str!("../spec/memory-schema.sql"))?;
    if !had_fts {
        let mut stmt = conn.prepare("SELECT id, subject, content, tags FROM memory")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        })?;
        for row in rows {
            let (id, subject, content, tags) = row?;
            let seg = segment(&format!(
                "{} {} {}",
                subject.unwrap_or_default(),
                content,
                tags.unwrap_or_default()
            ))
            .join(" ");
            conn.execute(
                "INSERT INTO memory_fts(rowid,seg) VALUES(?1,?2)",
                params![id, seg],
            )?;
        }
    }
    if !had_acl {
        conn.execute("INSERT INTO memory_acl(reader_type,reader_id,read_type,read_id,level,created_at) VALUES('owner','main','*','*','read',?1)", [now_ms()])?;
    }
    Ok(())
}

fn atomic<T>(
    conn: &Connection,
    operation: impl FnOnce(&Connection) -> rusqlite::Result<T>,
) -> rusqlite::Result<T> {
    if !conn.is_autocommit() {
        return operation(conn);
    }
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let result = operation(&tx)?;
    tx.commit()?;
    Ok(result)
}

/// 中文按 2 字 bigram、英文/数字按词切分，用空格连接（与 memory/schema.mjs 的 segment 一致）。
pub fn segment(text: &str) -> Vec<String> {
    segment_spans(text)
        .into_iter()
        .map(|(token, _, _)| token)
        .collect()
}

/// `segment` with where each token came from: its start and end (exclusive) as character indexes
/// of `text`. A Han bigram covers its two characters, so neighbouring bigrams overlap.
fn segment_spans(text: &str) -> Vec<(String, usize, usize)> {
    let mut out: Vec<(String, usize, usize)> = Vec::new();
    let mut han = String::new();
    let mut han_start = 0usize;
    let mut word = String::new();
    let mut word_start = 0usize;

    fn flush_han(han: &mut String, start: usize, out: &mut Vec<(String, usize, usize)>) {
        let chars: Vec<char> = han.chars().collect();
        if chars.len() == 1 {
            out.push((chars[0].to_string(), start, start + 1));
        }
        for (i, w) in chars.windows(2).enumerate() {
            out.push((w.iter().collect(), start + i, start + i + 2));
        }
        han.clear();
    }
    fn flush_word(word: &mut String, start: usize, out: &mut Vec<(String, usize, usize)>) {
        if !word.is_empty() {
            out.push((word.to_lowercase(), start, start + word.chars().count()));
            word.clear();
        }
    }

    for (i, ch) in text.chars().enumerate() {
        let is_han = ('\u{4e00}'..='\u{9fff}').contains(&ch);
        let is_word = ch.is_ascii_alphanumeric() || ch == '_' || ch == '.';
        if is_han {
            flush_word(&mut word, word_start, &mut out);
            if han.is_empty() {
                han_start = i;
            }
            han.push(ch);
        } else if is_word {
            flush_han(&mut han, han_start, &mut out);
            if word.is_empty() {
                word_start = i;
            }
            word.push(ch);
        } else {
            flush_han(&mut han, han_start, &mut out);
            flush_word(&mut word, word_start, &mut out);
        }
    }
    flush_han(&mut han, han_start, &mut out);
    flush_word(&mut word, word_start, &mut out);
    out
}

fn private_peer(key: &str) -> Option<&str> {
    key.strip_prefix("private:").filter(|id| !id.is_empty())
}

/// 读者可见的 owner 范围。
#[derive(Debug, Clone)]
struct ReaderScope {
    allow_all: bool,
    ids: Vec<String>,
}

/// 解析读者能读哪些 owner_id（对应 JS 的 resolveReaderScope）。
fn resolve_reader_scope(
    conn: &Connection,
    reader_key: &str,
    is_owner: bool,
) -> rusqlite::Result<ReaderScope> {
    resolve_reader_scope_within(conn, reader_key, is_owner, None)
}

fn resolve_reader_scope_within(
    conn: &Connection,
    reader_key: &str,
    is_owner: bool,
    deadline: Option<std::time::Instant>,
) -> rusqlite::Result<ReaderScope> {
    check_sql_deadline(deadline)?;
    let mut ids: Vec<String> = vec![reader_key.to_string()];
    // An absent person must bind SQL NULL, never the empty reader ID.
    let person = private_peer(reader_key)
        .filter(|id| id.bytes().all(|b| b.is_ascii_digit()))
        .map(|qq| format!("person:{qq}"));
    if let Some(p) = &person {
        ids.push(p.clone());
    }

    let mut stmt = conn.prepare(
        "SELECT reader_type, read_type, read_id FROM memory_acl
         WHERE (reader_type='session' AND reader_id=?1)
            OR (reader_type='person'  AND reader_id=?2)
            OR (reader_type='team'    AND reader_id IN
                (SELECT team_id FROM team_member WHERE member_type='session' AND member_id=?1))",
    )?;
    let rows: Vec<(String, String, String)> = stmt
        .query_map(params![reader_key, person], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut allow_all = is_owner;
    for (_rtype, read_type, read_id) in rows {
        match read_type.as_str() {
            "*" => allow_all = true,
            "session" if read_id == "*" => allow_all = true,
            "session" if !read_id.is_empty() => ids.push(read_id),
            "person" if !read_id.is_empty() && read_id != "*" => {
                ids.push(format!("person:{read_id}"))
            }
            "team" if !read_id.is_empty() => {
                check_sql_deadline(deadline)?;
                let mut ms = conn
                    .prepare("SELECT member_type, member_id FROM team_member WHERE team_id=?1")?;
                let members: Vec<(String, String)> = ms
                    .query_map(params![read_id], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                for (mt, mid) in members {
                    ids.push(if mt == "person" {
                        format!("person:{mid}")
                    } else {
                        mid
                    });
                }
            }
            _ => {}
        }
    }
    ids.sort();
    ids.dedup();
    Ok(ReaderScope { allow_all, ids })
}

/// 数据库行（FTS 与回退查询共用同一形状）。
type Row = (
    i64,
    String,
    String,
    String,
    Option<String>,
    String,
    f64,
    i64,
    f64,
    i64,
    i64,
    Option<String>,
    String,
    Option<i64>,
    String,
    i64,
    Option<i64>,
);

/// Read one `Row` (the 17 `memory` columns in the order both queries select them).
fn read_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
        r.get::<_, f64>(6)?,
        r.get(7)?,
        r.get(8)?,
        r.get(9)?,
        r.get(10)?,
        r.get(11)?,
        r.get(12)?,
        r.get::<_, Option<i64>>(13)?,
        r.get(14)?,
        r.get(15)?,
        r.get::<_, Option<i64>>(16)?,
    ))
}

fn hit_from_row(row: Row, score: f64) -> Hit {
    let (
        id,
        owner_id,
        scope,
        kind,
        subject,
        content,
        _rank,
        pinned,
        importance,
        hits,
        created_at,
        tags,
        source,
        last_used_at,
        owner_type,
        archived,
        expires_at,
    ) = row;
    Hit {
        id,
        owner_id,
        scope,
        kind,
        subject,
        content,
        score,
        tags,
        source,
        importance,
        pinned,
        hits,
        created_at,
        last_used_at,
        owner_type,
        archived,
        expires_at,
        provenance: Provenance::Inference,
        message_id: None,
        attributed_to: None,
    }
}

#[derive(Debug, Clone, Copy, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provenance {
    Fact,
    #[default]
    Inference,
}

/// 一条检索结果。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Hit {
    pub id: i64,
    pub owner_id: String,
    pub scope: String,
    pub kind: String,
    pub subject: Option<String>,
    pub content: String,
    pub score: f64,
    // 下面这些是给 `/api/memory/search` 用的完整投影：JS 那边返回的是 `SELECT m.*`，
    // 少一列对拍就是硬差异；提示词那条链只用前面几个字段，多出来不影响。
    pub tags: Option<String>,
    pub source: String,
    pub importance: f64,
    pub pinned: i64,
    pub hits: i64,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
    pub owner_type: String,
    pub archived: i64,
    pub expires_at: Option<i64>,
    #[serde(default)]
    pub provenance: Provenance,
    #[serde(default)]
    pub message_id: Option<String>,
    #[serde(default)]
    pub attributed_to: Option<String>,
}

impl Hit {
    pub fn provenance_label(&self) -> &'static str {
        match self.provenance {
            Provenance::Fact => "事实",
            Provenance::Inference => "推断",
        }
    }
}

/// SQLite messages may contain query text, stored values, trigger messages or paths.
/// Public errors and recall diagnostics keep only the operation and numeric code.
pub fn search_error_message(error: &rusqlite::Error) -> String {
    match error {
        rusqlite::Error::SqliteFailure(code, _) => {
            format!("memory search failed (sqlite code {})", code.extended_code)
        }
        _ => "memory search failed (row or statement error)".to_string(),
    }
}

/// The rows a reader may see, as a WHERE fragment over `memory m` plus its bound arguments:
/// not archived, inside the reader's owner scope, of the requested kinds, and never another
/// session's private rows (no ACL bypasses that). Search and Recall share it.
fn visibility_filter(
    conn: &Connection,
    reader_key: &str,
    is_owner: bool,
    kinds: &[String],
    deadline: Option<std::time::Instant>,
) -> rusqlite::Result<(String, Vec<String>)> {
    let scope = resolve_reader_scope_within(conn, reader_key, is_owner, deadline)?;

    let mut where_parts: Vec<String> = vec!["m.archived = 0".to_string()];
    let mut args: Vec<String> = Vec::new();

    if !scope.allow_all {
        let placeholders = vec!["?"; scope.ids.len()].join(",");
        where_parts.push(format!("m.owner_id IN ({placeholders})"));
        for id in &scope.ids {
            args.push(id.clone());
        }
    }
    if !kinds.is_empty() {
        let placeholders = vec!["?"; kinds.len()].join(",");
        where_parts.push(format!("m.kind IN ({placeholders})"));
        for k in kinds {
            args.push(k.clone());
        }
    }
    // A group cannot own private rows even if their owner_id matches the group.
    if !is_owner {
        if private_peer(reader_key).is_some() {
            where_parts.push("(m.scope <> 'private' OR m.owner_id = ?)".to_string());
            args.push(reader_key.to_string());
        } else {
            where_parts.push("m.scope <> 'private'".to_string());
        }
    }
    Ok((where_parts.join(" AND "), args))
}

/// Restrict automatic Material before sparse paging or dense ranking. An ineligible
/// leader must not consume a rank, affect the runner-up gap or appear in a subject hint.
fn material_filter(
    conn: &Connection,
    reader_key: &str,
    is_owner: bool,
    now: i64,
    deadline: Option<std::time::Instant>,
) -> rusqlite::Result<(String, Vec<String>)> {
    let (visibility, args) = visibility_filter(conn, reader_key, is_owner, &[], deadline)?;
    let filter = format!("{visibility} AND m.kind IN ('fact','preference','event') AND (m.expires_at IS NULL OR m.expires_at > {now})");
    Ok((filter, args))
}

pub(crate) fn check_sql_deadline(deadline: Option<std::time::Instant>) -> rusqlite::Result<()> {
    if deadline.is_some_and(|limit_at| std::time::Instant::now() >= limit_at) {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_INTERRUPT),
            None,
        ));
    }
    Ok(())
}

/// Deadline-aware variant of `visible_hits_by_ids` that aborts with `SQLITE_INTERRUPT` if the
/// caller's wall-clock deadline has expired before or during execution.
pub(crate) fn visible_hits_by_ids_within(
    conn: &Connection,
    reader_key: &str,
    is_owner: bool,
    ids: &[i64],
    now_ms: i64,
    deadline: Option<std::time::Instant>,
) -> rusqlite::Result<Vec<Hit>> {
    check_sql_deadline(deadline)?;
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let (where_sql, args) = material_filter(conn, reader_key, is_owner, now_ms, deadline)?;
    check_sql_deadline(deadline)?;
    let id_placeholders = vec!["?"; ids.len()].join(",");
    let sql = format!(
        "SELECT m.id, m.owner_id, m.scope, m.kind, m.subject, m.content,
                0 AS rank, m.pinned, m.importance, m.hits, m.created_at,
                m.tags, m.source, m.last_used_at, m.owner_type, m.archived, m.expires_at
         FROM memory m
         WHERE {where_sql}
              AND m.id IN ({id_placeholders})"
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut refs: Vec<&dyn ToSql> = Vec::with_capacity(args.len() + ids.len());
    for a in &args {
        refs.push(a as &dyn ToSql);
    }
    for id in ids {
        refs.push(id as &dyn ToSql);
    }
    let mut by_id = std::collections::HashMap::new();
    let mapped = stmt.query_map(refs.as_slice(), read_row)?;
    for row in mapped {
        check_sql_deadline(deadline)?;
        let hit = hit_from_row(row?, 0.0);
        by_id.insert(hit.id, hit);
    }
    let mut ordered = Vec::with_capacity(ids.len());
    for id in ids {
        if let Some(hit) = by_id.remove(id) {
            ordered.push(hit);
        }
    }
    Ok(ordered)
}

/// 检索记忆（对应 JS 的 searchMemory）。命中会自增 `hits`。
fn search(
    conn: &Connection,
    reader_key: &str,
    is_owner: bool,
    query: &str,
    kinds: &[String],
    limit: usize,
) -> rusqlite::Result<Vec<Hit>> {
    search_with(conn, reader_key, is_owner, query, kinds, limit, true)
}

/// 同 `search`；`count_hits=false` 只读（唤醒提示词渲染用），不改 `hits` / `last_used_at`；
/// 内容真正送达后由 `record_hits` 按送达的 id 计数。
fn search_with(
    conn: &Connection,
    reader_key: &str,
    is_owner: bool,
    query: &str,
    kinds: &[String],
    limit: usize,
    count_hits: bool,
) -> rusqlite::Result<Vec<Hit>> {
    let (where_sql, args) = visibility_filter(conn, reader_key, is_owner, kinds, None)?;

    let seg = segment(query)
        .into_iter()
        // Mirror JS searchMemory; segment itself also feeds the stored index.
        .map(|token| {
            token
                .chars()
                .filter(|c| {
                    ('\u{4e00}'..='\u{9fff}').contains(c)
                        || c.is_ascii_lowercase()
                        || c.is_ascii_digit()
                        || *c == '_'
                })
                .collect::<String>()
        })
        .filter(|token| !token.is_empty())
        .take(24)
        .collect::<Vec<_>>()
        .join(" ");

    let mut rows: Vec<Row> = Vec::new();

    if !seg.is_empty() {
        let sql = format!(
            "SELECT m.id, m.owner_id, m.scope, m.kind, m.subject, m.content,
                    bm25(memory_fts) AS rank, m.pinned, m.importance, m.hits, m.created_at,
                    m.tags, m.source, m.last_used_at, m.owner_type, m.archived, m.expires_at
             FROM memory_fts f JOIN memory m ON m.id = f.rowid
             WHERE memory_fts MATCH ? AND {where_sql}
             ORDER BY rank LIMIT 60"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut refs: Vec<&dyn ToSql> = vec![&seg as &dyn ToSql];
        for a in &args {
            refs.push(a as &dyn ToSql);
        }
        let mapped = stmt.query_map(refs.as_slice(), read_row)?;
        for row in mapped {
            rows.push(row?);
        }
    }

    if rows.is_empty() {
        let sql = format!(
            "SELECT m.id, m.owner_id, m.scope, m.kind, m.subject, m.content, 0 AS rank,
                    m.pinned, m.importance, m.hits, m.created_at,
                    m.tags, m.source, m.last_used_at, m.owner_type, m.archived, m.expires_at
             FROM memory m WHERE {where_sql}
             ORDER BY m.pinned DESC, m.importance DESC, m.created_at DESC LIMIT ?"
        );
        let mut stmt = conn.prepare(&sql)?;
        let lim = (limit * 4).max(20) as i64;
        let mut refs: Vec<&dyn ToSql> = Vec::new();
        for a in &args {
            refs.push(a as &dyn ToSql);
        }
        refs.push(&lim as &dyn ToSql);
        let mapped = stmt.query_map(refs.as_slice(), read_row)?;
        for row in mapped {
            rows.push(row?);
        }
    }

    let now = now_ms();
    let mut scored: Vec<Hit> = rows
        .into_iter()
        .map(|row| {
            let (rank, pinned, importance, hits, created_at) = (row.6, row.7, row.8, row.9, row.10);
            let age_days = ((now - created_at) as f64 / 86_400_000.0).max(0.0);
            let recency = (-age_days / 30.0).exp();
            let bm = if rank != 0.0 { -rank } else { 0.0 };
            let score = (if pinned != 0 { 1.0 } else { 0.0 })
                + 0.5 * importance
                + 0.3 * recency
                + 0.2 * bm.tanh()
                + 0.05 * ((hits as f64) / 5.0).tanh();
            hit_from_row(row, score)
        })
        .collect();

    scored.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    // JS 的 searchMemory 只返回 limit 条；不截断会让调用方拿到比问的多得多的结果
    scored.truncate(limit);

    // 命中计数（与 JS 一致：只对最终 top N 自增）
    if count_hits {
        record_hits(conn, &scored.iter().map(|h| h.id).collect::<Vec<_>>())?;
    }
    Ok(scored)
}

// ── Recall: the automatic memory recall a wake carries ─────────────────────────

/// A Wake may contain 300 burst characters and 120 continuity characters. A Han
/// bigram per character must not push the newest identifier out of the FTS query.
const RECALL_MAX_TERMS: usize = 420;
const RECALL_MAX_ITEMS: usize = 5;
const FUSION_DEPTH: usize = 20;
/// Relevance bar: a memory qualifies when it shares two or more distinct terms totalling at least
/// this many characters with the message (two Chinese words), or exactly one term that is an
/// identifier or at least `RECALL_LONG_TERM_CHARS` characters long. One shared Chinese bigram or
/// short common word (`好的`, `https`, `2026`) is not evidence of relevance, however short the
/// message is.
const RECALL_MIN_SHARED_CHARS: usize = 4;
const RECALL_LONG_TERM_CHARS: usize = 6;
/// bm25-ranked candidates are read in pages of this size until `limit` of them pass the bar, at
/// most `RECALL_MAX_CANDIDATES` in all, so a run of near-misses cannot hide a qualifying row.
const RECALL_PAGE: usize = 60;
const RECALL_MAX_CANDIDATES: usize = 600;

/// A character that counts toward the message floor and the shared amount: Han or ASCII
/// letter or digit (not the dot or underscore that only join a word).
fn recall_counts(c: char) -> bool {
    ('\u{4e00}'..='\u{9fff}').contains(&c) || c.is_ascii_alphanumeric()
}

/// A single-term evidence: at least four letters or digits, with a dot or underscore or letters
/// mixed with digits (`zebra148kw`, `v0.2.1`, `foo_bar`; not `__a_`).
fn recall_is_identifier(term: &str) -> bool {
    term.chars().filter(|c| c.is_ascii_alphanumeric()).count() >= 4
        && (term.contains(['.', '_'])
            || (term.chars().any(|c| c.is_ascii_lowercase())
                && term.chars().any(|c| c.is_ascii_digit())))
}

/// `covered` is the number of distinct message characters the shared terms cover (知道 and 道了
/// cover three, not four). A single shared term is judged by its own length, never by how often
/// the message repeats it.
fn recall_qualifies(
    shared: &[&String],
    covered: usize,
    min_shared_chars: usize,
    long_term_chars: usize,
) -> bool {
    match shared {
        [] => false,
        [one] => {
            recall_is_identifier(one)
                || one.chars().filter(|c| recall_counts(*c)).count() >= long_term_chars
        }
        _ => covered >= min_shared_chars,
    }
}

/// One index term as Recall compares it: Han, lowercase ASCII, digits, underscore and the dot
/// `segment` keeps inside a word; a term without a letter, digit or Han character is dropped.
fn recall_term(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .filter(|c| {
            ('\u{4e00}'..='\u{9fff}').contains(c)
                || c.is_ascii_lowercase()
                || c.is_ascii_digit()
                || *c == '_'
                || *c == '.'
        })
        .collect();
    let cleaned = cleaned.trim_matches('.');
    let stopword = matches!(
        cleaned,
        "你好" | "谢谢" | "请问" | "那个" | "这个" | "什么" | "一下"
    );
    (!stopword && cleaned.chars().any(char::is_alphanumeric)).then(|| cleaned.to_string())
}

/// The distinct terms of a message in message order, each with the indexes of the message
/// characters (`recall_counts`) it covers.
fn recall_term_spans(text: &str) -> Vec<(String, Vec<usize>)> {
    let chars: Vec<char> = text.chars().collect();
    let mut out: Vec<(String, Vec<usize>)> = Vec::new();
    for (token, start, end) in segment_spans(text) {
        let Some(term) = recall_term(&token) else {
            continue;
        };
        let covered: Vec<usize> = (start..end).filter(|&i| recall_counts(chars[i])).collect();
        if let Some(seen) = out.iter().position(|(existing, _)| *existing == term) {
            out[seen].1.extend(covered);
        } else if out.len() < RECALL_MAX_TERMS {
            out.push((term, covered));
        }
    }
    out
}

/// The distinct terms of a message, in message order.
#[cfg(test)]
fn recall_terms(text: &str) -> Vec<String> {
    recall_term_spans(text)
        .into_iter()
        .map(|(term, _)| term)
        .collect()
}

/// Whether `text` yields at least one qualifying sparse recall term.
pub fn has_qualifying_sparse_terms(text: &str) -> bool {
    !recall_term_spans(text).is_empty()
}

/// An FTS5 expression that matches a row holding any of the terms. Each term is a quoted FTS5
/// string, so punctuation and operator words in the message are data, never syntax.
fn recall_match_expression(terms: &[String]) -> String {
    terms
        .iter()
        .map(|term| format!("\"{}\"", term.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" OR ")
}

fn default_channel_weight() -> f64 {
    1.0
}

fn default_dense_only_max_distance() -> f64 {
    MULTILINGUAL_E5_SMALL.max_distance
}

fn default_dense_only_min_gap() -> f64 {
    MULTILINGUAL_E5_SMALL.max_distance
}

/// Parameterization seam for `Dream-RSI` offline recall threshold sweeps.
/// `Default` matches the frozen runtime constants verbatim.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecallConfig {
    pub max_distance: f64,
    /// Absolute cosine distance ceiling for admitting the rank-1 dense-only candidate
    /// when no candidate is corroborated by sparse recall.
    #[serde(default = "default_dense_only_max_distance")]
    pub dense_only_max_distance: f64,
    /// Minimum cosine distance gap `(d_2 - d_1)` to the in-scope runner-up within `max_distance`
    /// required to admit the rank-1 dense-only candidate.
    #[serde(default = "default_dense_only_min_gap")]
    pub dense_only_min_gap: f64,
    pub rank_offset: f64,
    #[serde(default = "default_channel_weight")]
    pub sparse_weight: f64,
    #[serde(default = "default_channel_weight")]
    pub dense_weight: f64,
    pub min_shared_chars: usize,
    pub long_term_chars: usize,
    pub fusion_depth: usize,
    pub max_items: usize,
    pub sparse_shared_weight: f64,
    pub sparse_bm25_weight: f64,
    pub sparse_pinned_boost: f64,
    pub sparse_importance_boost: f64,
    pub sparse_recency_boost: f64,
    pub sparse_hits_boost: f64,
    /// Optional fixed clock (epoch ms) for deterministic offline `Dream-RSI` replay.
    #[serde(default)]
    pub reference_now_ms: Option<i64>,
}

impl Default for RecallConfig {
    fn default() -> Self {
        Self {
            max_distance: MULTILINGUAL_E5_SMALL.max_distance,
            dense_only_max_distance: MULTILINGUAL_E5_SMALL.max_distance,
            dense_only_min_gap: MULTILINGUAL_E5_SMALL.max_distance,
            rank_offset: 60.0,
            sparse_weight: 1.0,
            dense_weight: 1.0,
            min_shared_chars: RECALL_MIN_SHARED_CHARS,
            long_term_chars: RECALL_LONG_TERM_CHARS,
            fusion_depth: FUSION_DEPTH,
            max_items: RECALL_MAX_ITEMS,
            sparse_shared_weight: 0.5,
            sparse_bm25_weight: 0.5,
            sparse_pinned_boost: 0.02,
            sparse_importance_boost: 0.015,
            sparse_recency_boost: 0.01,
            sparse_hits_boost: 0.005,
            reference_now_ms: None,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct DenseCandidate {
    pub(crate) hit: Hit,
    pub(crate) distance: f64,
}

#[derive(Default)]
pub(crate) struct SparseRecall {
    pub(crate) fallback: Vec<Hit>,
    pub(crate) fusion: Vec<Hit>,
}

/// Deterministic dense-only admission predicate over scoped dense candidates ordered by ascending
/// finite cosine distance `(d_1 <= d_2 <= ...)` within `max_distance`.
pub(crate) fn dense_only_admits(
    d1: f64,
    d2: Option<f64>,
    max_distance: f64,
    dense_only_max_distance: f64,
    dense_only_min_gap: f64,
) -> bool {
    if !max_distance.is_finite()
        || !(0.0..=2.0).contains(&max_distance)
        || !dense_only_max_distance.is_finite()
        || dense_only_max_distance < 0.0
        || !dense_only_min_gap.is_finite()
        || dense_only_min_gap <= 0.0
    {
        return false;
    }
    if !d1.is_finite() || d1 < 0.0 || d1 > max_distance || d1 > dense_only_max_distance {
        return false;
    }
    match d2 {
        None => true,
        Some(second) => {
            second.is_finite()
                && second >= d1
                && second <= max_distance
                && (second - d1) >= dense_only_min_gap
        }
    }
}

/// Automatic recall fuses applicable local semantic and sparse ranks. Both channels
/// filter by reader scope and the ids already held by this session generation.
/// Hits are not counted here: the caller counts the items it actually delivered with `record_hits`.
pub fn recall(
    reader: &Reader<'_>,
    text: &str,
    semantic: Option<SemanticQuery<'_>>,
    limit: usize,
    exclude: &[i64],
) -> rusqlite::Result<Vec<Hit>> {
    let mut config = RecallConfig::default();
    if let Some(model) = semantic.as_ref().and_then(|s| s.model) {
        config.max_distance = model.spec.max_distance;
        config.dense_only_max_distance =
            config.dense_only_max_distance.min(model.spec.max_distance);
    }
    recall_with_config(reader, text, semantic, None, limit, exclude, &config)
}

impl RecallConfig {
    /// Returns `(sparse_enabled, dense_enabled)` for this recall configuration.
    pub fn channel_policy(&self) -> (bool, bool) {
        let sparse = self.sparse_weight.is_finite() && self.sparse_weight > 0.0;
        let dense = self.dense_weight.is_finite()
            && self.dense_weight > 0.0
            && self.max_distance.is_finite()
            && (0.0..=2.0).contains(&self.max_distance)
            && self.dense_only_max_distance.is_finite()
            && self.dense_only_max_distance >= 0.0
            && self.dense_only_min_gap.is_finite()
            && self.dense_only_min_gap > 0.0
            && self.fusion_depth > 0
            && self.rank_offset.is_finite()
            && self.rank_offset >= 0.0;
        (sparse, dense)
    }
}

/// Parameterized recall used by offline `Dream-RSI` threshold sweeps.
pub fn recall_with_config(
    reader: &Reader<'_>,
    text: &str,
    semantic: Option<SemanticQuery<'_>>,
    probe_vector: Option<&DenseProbe>,
    limit: usize,
    exclude: &[i64],
    config: &RecallConfig,
) -> rusqlite::Result<Vec<Hit>> {
    let limit = limit.min(config.max_items);
    // A message under four letters, digits or Han characters is too short to say what it is about.
    if limit == 0 || text.chars().filter(|c| recall_counts(*c)).count() < config.min_shared_chars {
        return Ok(Vec::new());
    }
    let (sparse_enabled, dense_enabled) = config.channel_policy();
    if !sparse_enabled && !dense_enabled {
        return Ok(Vec::new());
    }
    let excluded = if exclude.is_empty() {
        String::new()
    } else {
        let ids: Vec<String> = exclude.iter().map(i64::to_string).collect();
        format!(" AND m.id NOT IN ({})", ids.join(","))
    };

    let dense = if dense_enabled {
        // Fetch at least two in-scope candidates within `max_distance` so dense-only gap
        // gating inspects the runner-up before any output or fusion-depth truncation.
        let dense_fetch = config.fusion_depth.max(2);
        match (semantic, probe_vector) {
            (Some(query), _) => {
                dense::rank_with_ceiling(query, reader, &excluded, dense_fetch, config)
            }
            (None, Some(probe)) => {
                dense::rank_cached_probe(reader, probe, &excluded, dense_fetch, config)
            }
            (None, None) => None,
        }
        .unwrap_or_default()
    } else {
        Vec::new()
    };
    // Propagate sparse read errors directly: never infer "no overlap" or admit dense-only results
    // when sparse could not be evaluated.
    let sparse = if sparse_enabled {
        let fusion_depth = (!dense.is_empty()).then_some(config.fusion_depth);
        sparse_recall_candidates(reader, text, &excluded, limit, fusion_depth, config)?
    } else {
        SparseRecall::default()
    };
    let mut hits = if dense.is_empty() {
        sparse.fallback
    } else {
        fuse_two_tier_recall(sparse.fallback, sparse.fusion, dense, limit, config)
    };
    reader.attach_provenance(&mut hits)?;
    Ok(hits)
}

/// Machine-readable reason dense ranking fell back to sparse candidates in Wake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DenseFallbackReason {
    Disabled,
    NotConfigured,
    Busy,
    DeadlineExceeded,
    Unavailable,
    SnapshotChanged,
}

/// Exact Wake recall path recorded per turn for latency/promotion auditing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecallPath {
    VerifiedEmpty,
    SparseSuccess,
    HybridSuccess,
    DenseFallback(DenseFallbackReason),
    SparseTimeout,
    SparseUnavailable,
}

/// Pre-captured sparse recall candidates and active DB incarnation for split-phase Wake.
#[derive(Debug, Clone)]
pub struct SparseSnapshot {
    pub incarnation: String,
    pub eligible: bool,
    pub fallback: Vec<Hit>,
    reader_key: String,
    owner: bool,
    // Only a successful dense search needs the deeper lexical ranking.
    fusion_query: Option<String>,
    pub excluded_sql: String,
}

/// Capture the independent sparse result, including provenance and the database
/// incarnation. Optional fusion work starts only after a dense result arrives.
pub fn prepare_sparse_snapshot(
    reader: &Reader<'_>,
    text: &str,
    limit: usize,
    exclude: &[i64],
    config: &RecallConfig,
    with_fusion: bool,
) -> rusqlite::Result<SparseSnapshot> {
    prepare_sparse_snapshot_within(reader, text, limit, exclude, config, with_fusion, None)
}

/// Deadline-aware variant of `prepare_sparse_snapshot` that checks `deadline` between SQL steps
/// and pagination pages, failing closed with `SQLITE_INTERRUPT` if the wake budget expires.
pub fn prepare_sparse_snapshot_within(
    reader: &Reader<'_>,
    text: &str,
    limit: usize,
    exclude: &[i64],
    config: &RecallConfig,
    with_fusion: bool,
    deadline: Option<std::time::Instant>,
) -> rusqlite::Result<SparseSnapshot> {
    check_sql_deadline(deadline)?;
    let incarnation = db_incarnation_within(reader.conn, deadline)?;
    let limit = limit.min(config.max_items);
    let (sparse_enabled, dense_enabled) = config.channel_policy();
    if limit == 0
        || (!sparse_enabled && !dense_enabled)
        || text.chars().filter(|c| recall_counts(*c)).count() < config.min_shared_chars
    {
        return Ok(SparseSnapshot {
            incarnation,
            reader_key: reader.key.clone(),
            owner: reader.is_owner,
            eligible: false,
            fallback: Vec::new(),
            fusion_query: None,
            excluded_sql: String::new(),
        });
    }
    let excluded_sql = if exclude.is_empty() {
        String::new()
    } else {
        let ids: Vec<String> = exclude.iter().map(i64::to_string).collect();
        format!(" AND m.id NOT IN ({})", ids.join(","))
    };
    let mut sparse = if sparse_enabled {
        sparse_recall_candidates_within(reader, text, &excluded_sql, limit, None, config, deadline)?
    } else {
        SparseRecall::default()
    };
    reader.attach_provenance_within(&mut sparse.fallback, deadline)?;
    Ok(SparseSnapshot {
        incarnation,
        reader_key: reader.key.clone(),
        owner: reader.is_owner,
        eligible: true,
        fallback: sparse.fallback,
        fusion_query: (with_fusion && sparse_enabled && dense_enabled).then(|| text.to_owned()),
        excluded_sql,
    })
}

#[cfg(test)]
type ProvenanceObservation = (i64, Option<rusqlite::ErrorCode>);

#[cfg(test)]
std::thread_local! {
    static INTERRUPT_FUSION_PAGE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static TEST_PROVENANCE: std::cell::RefCell<Option<Vec<ProvenanceObservation>>> =
        const { std::cell::RefCell::new(None) };
}

/// Completes hybrid two-tier ranking from a previously captured `SparseSnapshot` using a precomputed
/// query vector, enforcing an optional `deadline` and falling back cleanly on timeout, incarnation
/// change, or dense unavailability.
pub fn complete_hybrid_from_snapshot_within(
    reader: &Reader<'_>,
    snapshot: &SparseSnapshot,
    query_vec: &[u8],
    model_fingerprint: &[u8; 32],
    limit: usize,
    config: &RecallConfig,
    deadline: Option<std::time::Instant>,
) -> rusqlite::Result<Result<Vec<Hit>, DenseFallbackReason>> {
    if deadline.is_some_and(|limit_at| std::time::Instant::now() >= limit_at) {
        return Ok(Err(DenseFallbackReason::DeadlineExceeded));
    }
    if reader.key != snapshot.reader_key || reader.is_owner != snapshot.owner {
        return Ok(Err(DenseFallbackReason::SnapshotChanged));
    }
    let current_inc = {
        let inc_guard = match deadline {
            Some(limit_at) => match SqlDeadlineGuard::arm(reader.conn, limit_at) {
                Ok(g) => Some(g),
                Err(_) => return Ok(Err(DenseFallbackReason::DeadlineExceeded)),
            },
            None => None,
        };
        let res = db_incarnation_within(reader.conn, deadline);
        if inc_guard.is_some_and(SqlDeadlineGuard::finish)
            || deadline.is_some_and(|limit_at| std::time::Instant::now() >= limit_at)
        {
            return Ok(Err(DenseFallbackReason::DeadlineExceeded));
        }
        res?
    };
    if current_inc != snapshot.incarnation {
        return Ok(Err(DenseFallbackReason::SnapshotChanged));
    }
    if !snapshot.eligible {
        return Ok(Ok(Vec::new()));
    }
    let (_, dense_enabled) = config.channel_policy();
    if !dense_enabled {
        return Ok(Err(DenseFallbackReason::Disabled));
    }
    let limit = limit.min(config.max_items);
    let dense_fetch = config.fusion_depth.max(2);
    let dense = match dense::rank_cached_vector_within(
        reader,
        query_vec,
        &snapshot.excluded_sql,
        dense_fetch,
        model_fingerprint,
        config,
        deadline,
    ) {
        Ok(rows) => rows,
        Err(reason) => return Ok(Err(reason)),
    };
    if dense.is_empty() {
        return Ok(Ok(snapshot.fallback.clone()));
    }
    // Keep optional pagination on the dense reader and deadline. A partial
    // ranking must never replace the already fitted sparse result.
    let fusion = if let Some(text) = &snapshot.fusion_query {
        let rank = || {
            sparse_recall_candidates_within(
                reader,
                text,
                &snapshot.excluded_sql,
                config.fusion_depth,
                None,
                config,
                deadline,
            )
        };
        let ranked = match deadline {
            Some(end) => match run_sql_within(reader.conn, end, rank) {
                Ok(result) => result,
                Err(_) => return Ok(Err(DenseFallbackReason::DeadlineExceeded)),
            },
            None => rank(),
        };
        match ranked {
            Ok(rows) => rows.fallback,
            Err(error)
                if error.sqlite_error_code() == Some(rusqlite::ErrorCode::OperationInterrupted) =>
            {
                return Ok(Err(DenseFallbackReason::DeadlineExceeded));
            }
            Err(error) => return Err(error),
        }
    } else {
        Vec::new()
    };
    let mut hits = fuse_two_tier_recall(snapshot.fallback.clone(), fusion, dense, limit, config);
    {
        let prov_guard = match deadline {
            Some(limit_at) => match SqlDeadlineGuard::arm(reader.conn, limit_at) {
                Ok(g) => Some(g),
                Err(_) => return Ok(Err(DenseFallbackReason::DeadlineExceeded)),
            },
            None => None,
        };
        let res = reader.attach_provenance_within(&mut hits, deadline);
        if prov_guard.is_some_and(SqlDeadlineGuard::finish)
            || deadline.is_some_and(|limit_at| std::time::Instant::now() >= limit_at)
        {
            return Ok(Err(DenseFallbackReason::DeadlineExceeded));
        }
        res?;
    }
    Ok(Ok(hits))
}

/// Completes hybrid two-tier ranking from a previously captured `SparseSnapshot` using a precomputed
/// query vector, failing back cleanly if the database incarnation changed or dense ranking failed.
pub fn complete_hybrid_from_snapshot(
    reader: &Reader<'_>,
    snapshot: &SparseSnapshot,
    query_vec: &[u8],
    model_fingerprint: &[u8; 32],
    limit: usize,
    config: &RecallConfig,
) -> rusqlite::Result<Result<Vec<Hit>, DenseFallbackReason>> {
    complete_hybrid_from_snapshot_within(
        reader,
        snapshot,
        query_vec,
        model_fingerprint,
        limit,
        config,
        None,
    )
}

fn rank_and_truncate(mut hits: Vec<Hit>, cap: usize) -> Vec<Hit> {
    hits.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.id.cmp(&b.id)));
    hits.truncate(cap);
    hits
}

/// Production two-tier sparse + dense recall gating and RRF fusion shared with offline calibration.
pub(crate) fn fuse_two_tier_recall(
    sparse_fallback: Vec<Hit>,
    sparse_fusion: Vec<Hit>,
    dense: Vec<DenseCandidate>,
    limit: usize,
    config: &RecallConfig,
) -> Vec<Hit> {
    if limit == 0 {
        return Vec::new();
    }
    let (sparse_enabled, dense_enabled) = config.channel_policy();
    let fallback = |mut hits: Vec<Hit>| -> Vec<Hit> {
        if sparse_enabled {
            hits.truncate(limit);
            hits
        } else {
            Vec::new()
        }
    };
    if !dense_enabled || dense.is_empty() {
        return fallback(sparse_fallback);
    }

    let rrf_dense_len = dense.len().min(config.fusion_depth);
    let has_overlap = sparse_enabled
        && dense[..rrf_dense_len]
            .iter()
            .any(|c| sparse_fusion.iter().any(|s| s.id == c.hit.id));

    if has_overlap {
        let mut hits = sparse_fusion;
        let fusion_len = hits.len();
        for hit in sparse_fallback {
            if !hits.iter().any(|existing| existing.id == hit.id) {
                hits.push(hit);
            }
        }
        for (pos, hit) in hits.iter_mut().enumerate() {
            hit.score = config.sparse_weight / (config.rank_offset + 1.0 + pos as f64);
        }
        for (pos, candidate) in dense.into_iter().take(rrf_dense_len).enumerate() {
            if let Some(existing) = hits[..fusion_len]
                .iter_mut()
                .find(|h| h.id == candidate.hit.id)
            {
                existing.score += config.dense_weight / (config.rank_offset + 1.0 + pos as f64);
            }
        }
        return rank_and_truncate(hits, limit);
    }

    let d1 = dense[0].distance;
    let d2 = dense.get(1).map(|c| c.distance);
    if !dense_only_admits(
        d1,
        d2,
        config.max_distance,
        config.dense_only_max_distance,
        config.dense_only_min_gap,
    ) {
        return fallback(sparse_fallback);
    }

    let mut hits = if sparse_enabled {
        let mut base = sparse_fallback;
        for (pos, hit) in base.iter_mut().enumerate() {
            hit.score = config.sparse_weight / (config.rank_offset + 1.0 + pos as f64);
        }
        base
    } else {
        Vec::new()
    };
    if let Some(candidate) = dense.into_iter().next() {
        if !hits.iter().any(|h| h.id == candidate.hit.id) {
            let mut winner = candidate.hit;
            winner.score = config.dense_weight / (config.rank_offset + 1.0);
            hits.push(winner);
        }
    }
    rank_and_truncate(hits, limit)
}

#[cfg(test)]
fn sparse_recall(
    reader: &Reader<'_>,
    text: &str,
    excluded: &str,
    limit: usize,
) -> rusqlite::Result<Vec<Hit>> {
    sparse_recall_candidates(
        reader,
        text,
        excluded,
        limit,
        None,
        &RecallConfig::default(),
    )
    .map(|candidates| candidates.fallback)
}

/// Retrieves lexical sparse fallback and fusion-pool candidates for `text` inside `reader`'s scope.
pub(crate) fn sparse_recall_candidates(
    reader: &Reader<'_>,
    text: &str,
    excluded: &str,
    limit: usize,
    fusion_depth: Option<usize>,
    config: &RecallConfig,
) -> rusqlite::Result<SparseRecall> {
    sparse_recall_candidates_within(reader, text, excluded, limit, fusion_depth, config, None)
}

/// Deadline-aware variant of `sparse_recall_candidates` checking `deadline` before visibility
/// resolution and every FTS pagination query.
pub(crate) fn sparse_recall_candidates_within(
    reader: &Reader<'_>,
    text: &str,
    excluded: &str,
    limit: usize,
    fusion_depth: Option<usize>,
    config: &RecallConfig,
    deadline: Option<std::time::Instant>,
) -> rusqlite::Result<SparseRecall> {
    check_sql_deadline(deadline)?;
    let target_depth = fusion_depth.map_or(limit, |fd| limit.max(fd));
    if target_depth == 0 {
        return Ok(SparseRecall::default());
    }
    let (conn, reader_key, is_owner) = (reader.conn, reader.key.as_str(), reader.is_owner);
    let spans = recall_term_spans(text);
    let terms: Vec<String> = spans.iter().map(|(term, _)| term.clone()).collect();
    if terms.is_empty() {
        return Ok(SparseRecall::default());
    }
    let now = config.reference_now_ms.unwrap_or_else(now_ms);
    let (where_sql, args) = material_filter(conn, reader_key, is_owner, now, deadline)?;
    check_sql_deadline(deadline)?;
    let sql = format!(
        "SELECT m.id, m.owner_id, m.scope, m.kind, m.subject, m.content,
                bm25(memory_fts) AS rank, m.pinned, m.importance, m.hits, m.created_at,
                m.tags, m.source, m.last_used_at, m.owner_type, m.archived, m.expires_at,
                f.seg
         FROM memory_fts f JOIN memory m ON m.id = f.rowid
         WHERE memory_fts MATCH ? AND {where_sql}{excluded}
         ORDER BY rank, m.id LIMIT {RECALL_PAGE} OFFSET ?"
    );
    let expression = recall_match_expression(&terms);
    let mut stmt = conn.prepare(&sql)?;

    let mut fallback: Option<Vec<Hit>> = None;
    let mut scored: Vec<Hit> = Vec::new();
    let mut offset = 0usize;
    while offset < RECALL_MAX_CANDIDATES && scored.len() < target_depth {
        check_sql_deadline(deadline)?;
        #[cfg(test)]
        if offset > 0 && INTERRUPT_FUSION_PAGE.replace(false) {
            check_sql_deadline(Some(std::time::Instant::now()))?;
        }
        let offset_arg = offset as i64;
        let mut refs: Vec<&dyn ToSql> = vec![&expression as &dyn ToSql];
        for a in &args {
            refs.push(a as &dyn ToSql);
        }
        refs.push(&offset_arg as &dyn ToSql);
        let page = stmt
            .query_map(refs.as_slice(), |r| {
                Ok((read_row(r)?, r.get::<_, String>(17)?))
            })?
            .collect::<rusqlite::Result<Vec<(Row, String)>>>()?;
        let last_page = page.len() < RECALL_PAGE;
        for (row, seg) in page {
            // An indexed dotted word (`example.test`) is also its parts, as the FTS tokenizer sees it.
            let mut indexed: std::collections::HashSet<String> = std::collections::HashSet::new();
            for token in seg.split_whitespace() {
                indexed.extend(token.split('.').filter_map(recall_term));
                indexed.extend(recall_term(token));
            }
            let shared_spans: Vec<&(String, Vec<usize>)> = spans
                .iter()
                .filter(|(term, _)| indexed.contains(term))
                .collect();
            let shared: Vec<&String> = shared_spans.iter().map(|(term, _)| term).collect();
            let covered: std::collections::HashSet<usize> = shared_spans
                .iter()
                .flat_map(|(_, positions)| positions.iter().copied())
                .collect();
            let shared_chars = covered.len();
            if !recall_qualifies(
                &shared,
                shared_chars,
                config.min_shared_chars,
                config.long_term_chars,
            ) {
                continue;
            }
            let (rank, pinned, importance, hits, created_at) = (row.6, row.7, row.8, row.9, row.10);
            let age_days = ((now - created_at) as f64 / 86_400_000.0).max(0.0);
            // Relevance spans most of [0, 1); the boosts add at most 0.05 in total under default weights.
            let relevance = config.sparse_shared_weight * (shared_chars as f64 / 12.0).tanh()
                + config.sparse_bm25_weight * (-rank).max(0.0).tanh();
            let boost = config.sparse_pinned_boost * if pinned != 0 { 1.0 } else { 0.0 }
                + config.sparse_importance_boost * importance.clamp(0.0, 1.0)
                + config.sparse_recency_boost * (-age_days / 30.0).exp()
                + config.sparse_hits_boost * ((hits as f64) / 5.0).tanh();
            let score = relevance + boost;
            if score.is_finite() {
                scored.push(hit_from_row(row, score));
            }
        }
        if fallback.is_none() && scored.len() >= limit {
            if target_depth == limit {
                break;
            }
            fallback = Some(scored.clone());
        }
        if last_page {
            break;
        }
        offset += RECALL_PAGE;
    }
    match fusion_depth {
        None => Ok(SparseRecall {
            fallback: rank_and_truncate(scored, limit),
            fusion: Vec::new(),
        }),
        Some(fd) if fd <= limit => {
            let fallback_hits = rank_and_truncate(scored, limit);
            let fusion_hits = fallback_hits[..fallback_hits.len().min(fd)].to_vec();
            Ok(SparseRecall {
                fallback: fallback_hits,
                fusion: fusion_hits,
            })
        }
        Some(fd) => {
            let fallback_hits =
                rank_and_truncate(fallback.unwrap_or_else(|| scored.clone()), limit);
            let fusion_hits = rank_and_truncate(scored, fd);
            Ok(SparseRecall {
                fallback: fallback_hits,
                fusion: fusion_hits,
            })
        }
    }
}

/// 每条记忆计一次命中（`hits` +1，`last_used_at` 更新）。
pub fn record_hits(conn: &Connection, ids: &[i64]) -> rusqlite::Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let now = now_ms();
    let mut bump =
        conn.prepare("UPDATE memory SET hits = hits + 1, last_used_at = ?1 WHERE id = ?2")?;
    for id in ids {
        bump.execute(params![now, id])?;
    }
    Ok(())
}

/// Applies delivered recall hit increments idempotently inside a single immediate transaction keyed
/// by `receipt_id`, refusing if `expected_incarnation` does not match the current database.
/// Returns `Ok(true)` if applied (or already previously applied), `Ok(false)` on incarnation mismatch.
pub fn record_hits_idempotent(
    conn: &Connection,
    receipt_id: &str,
    expected_incarnation: Option<&str>,
    ids: &[i64],
) -> rusqlite::Result<bool> {
    atomic(conn, |tx| {
        ensure_runtime_meta(tx)?;
        if let Some(expected) = expected_incarnation {
            let current: String = tx.query_row(
                "SELECT incarnation FROM memory_runtime_meta WHERE id = 1",
                [],
                |r| r.get(0),
            )?;
            if current != expected {
                return Ok(false);
            }
        }
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO memory_hit_receipts(receipt_id, applied_at) VALUES(?1, ?2)",
            params![receipt_id, now_ms()],
        )?;
        if inserted == 1 && !ids.is_empty() {
            record_hits(tx, ids)?;
        }
        Ok(true)
    })
}

// ── 写路径（与 memory-store.mjs / schema.mjs 对齐）────────────────────────────

/// 新增一条记忆并写入 FTS 索引（对应 schema.mjs 的 writeMemory）。
pub struct MemoryInput<'a> {
    pub owner_type: &'a str,
    pub owner_id: &'a str,
    pub scope: &'a str,
    pub kind: &'a str,
    pub subject: Option<&'a str>,
    pub content: &'a str,
    pub tags: Option<&'a str>,
    pub source: &'a str,
    pub importance: f64,
}

pub fn write_memory(conn: &Connection, m: &MemoryInput<'_>) -> rusqlite::Result<i64> {
    atomic(conn, |conn| write_memory_inner(conn, m))
}

fn write_memory_inner(conn: &Connection, m: &MemoryInput<'_>) -> rusqlite::Result<i64> {
    let now = now_ms();
    conn.execute(
        "INSERT INTO memory(owner_type,owner_id,scope,kind,subject,content,tags,source,importance,created_at)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
        params![m.owner_type, m.owner_id, m.scope, m.kind, m.subject, m.content, m.tags, m.source, m.importance, now],
    )?;
    let id = conn.last_insert_rowid();
    let seg = segment(&format!(
        "{} {} {}",
        m.subject.unwrap_or(""),
        m.content,
        m.tags.unwrap_or("")
    ))
    .join(" ");
    conn.execute(
        "INSERT INTO memory_fts(rowid, seg) VALUES(?1, ?2)",
        params![id, seg],
    )?;
    Ok(id)
}

/// 幂等写入：同 (owner, source, content) 视为同一条（对应 upsertMemory）。
/// 返回 (id, 是否去重命中, 命中行是否已归档)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpsertOutcome {
    pub id: i64,
    pub deduped: bool,
    pub archived: bool,
}

fn upsert_memory(conn: &Connection, m: &MemoryInput<'_>) -> rusqlite::Result<UpsertOutcome> {
    atomic(conn, |conn| upsert_memory_inner(conn, m))
}

fn upsert_memory_inner(conn: &Connection, m: &MemoryInput<'_>) -> rusqlite::Result<UpsertOutcome> {
    let existing: Option<(i64, bool)> = conn
        .query_row(
            "SELECT id, archived FROM memory
             WHERE owner_id = ?1 AND source = ?2 AND content = ?3
               AND owner_type = ?4 AND scope = ?5 LIMIT 1",
            params![m.owner_id, m.source, m.content, m.owner_type, m.scope],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((id, archived)) = existing {
        if !archived {
            conn.execute(
                "UPDATE memory SET last_used_at = ?1, importance = MAX(importance, ?2)
                 WHERE id = ?3",
                params![now_ms(), m.importance, id],
            )?;
        }
        return Ok(UpsertOutcome {
            id,
            deduped: true,
            archived,
        });
    }
    let id = write_memory(conn, m)?;
    audit(conn, m.source, "write", Some(id), Some(m.kind))?;
    Ok(UpsertOutcome {
        id,
        deduped: false,
        archived: false,
    })
}

/// 删除一条记忆（连同 FTS 行），返回是否真的删掉了。
fn forget_memory(conn: &Connection, id: i64, actor: &str) -> rusqlite::Result<bool> {
    atomic(conn, |conn| {
        let changed = conn.execute("DELETE FROM memory WHERE id = ?1", params![id])?;
        conn.execute("DELETE FROM memory_fts WHERE rowid = ?1", params![id])?;
        audit(conn, actor, "forget", Some(id), None)?;
        Ok(changed > 0)
    })
}

/// Exact visibility check without a bounded search or hit-counter side effects.
fn can_read_id(conn: &Connection, key: &str, is_owner: bool, id: i64) -> rusqlite::Result<bool> {
    let (filter, args) = visibility_filter(conn, key, is_owner, &[], None)?;
    let sql = format!("SELECT EXISTS(SELECT 1 FROM memory m WHERE m.id = ? AND {filter})");
    let params = std::iter::once(&id as &dyn ToSql).chain(args.iter().map(|arg| arg as &dyn ToSql));
    conn.query_row(&sql, rusqlite::params_from_iter(params), |r| r.get(0))
}

fn archive_memory(
    conn: &Connection,
    id: i64,
    archived: bool,
    actor: &str,
) -> rusqlite::Result<bool> {
    atomic(conn, |conn| {
        let changed = conn.execute(
            "UPDATE memory SET archived=?1 WHERE id=?2",
            params![archived as i64, id],
        )?;
        audit(
            conn,
            actor,
            if archived { "archive" } else { "unarchive" },
            Some(id),
            None,
        )?;
        Ok(changed > 0)
    })
}

/// 审计（对应 memory-store.mjs 的 audit）。
fn audit(
    conn: &Connection,
    actor: &str,
    action: &str,
    memory_id: Option<i64>,
    detail: Option<&str>,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO memory_audit(at,actor,action,memory_id,detail) VALUES(?1,?2,?3,?4,?5)",
        params![now_ms(), actor, action, memory_id, detail],
    )?;
    Ok(())
}

/// ACL 列表的 JSON 投影（JS 那边是 `SELECT * FROM memory_acl`，键名就是列名）。
pub fn list_acl_json(conn: &Connection) -> rusqlite::Result<Vec<serde_json::Value>> {
    Ok(list_acl(conn)?
        .into_iter()
        .map(
            |(id, reader_type, reader_id, read_type, read_id, level, created_at)| {
                serde_json::json!({
                    "id": id,
                    "reader_type": reader_type,
                    "reader_id": reader_id,
                    "read_type": read_type,
                    "read_id": read_id,
                    "level": level,
                    "created_at": created_at,
                })
            },
        )
        .collect())
}
/// 授权（存在则只更新 level）。
#[allow(dead_code)] // P4 MCP 工具会用到
fn grant_acl(
    conn: &Connection,
    reader_type: &str,
    reader_id: &str,
    read_type: &str,
    read_id: &str,
    level: &str,
    actor: &str,
) -> rusqlite::Result<i64> {
    atomic(conn, |conn| {
        let existing: Option<i64> = conn
        .query_row(
            "SELECT id FROM memory_acl WHERE reader_type=?1 AND reader_id=?2 AND read_type=?3 AND read_id=?4",
            params![reader_type, reader_id, read_type, read_id],
            |r| r.get(0),
        )
        .optional()?;
        let detail = format!("{reader_type}:{reader_id} -> {read_type}:{read_id}={level}");
        if let Some(id) = existing {
            conn.execute(
                "UPDATE memory_acl SET level=?1 WHERE id=?2",
                params![level, id],
            )?;
            audit(conn, actor, "acl-update", None, Some(&detail))?;
            return Ok(id);
        }
        conn.execute(
        "INSERT INTO memory_acl(reader_type,reader_id,read_type,read_id,level,created_at) VALUES(?1,?2,?3,?4,?5,?6)",
        params![reader_type, reader_id, read_type, read_id, level, now_ms()],
    )?;
        let id = conn.last_insert_rowid();
        audit(conn, actor, "acl-grant", None, Some(&detail))?;
        Ok(id)
    })
}

/// 撤销授权。
#[allow(dead_code)] // P4 MCP 工具会用到
fn revoke_acl(
    conn: &Connection,
    reader_type: &str,
    reader_id: &str,
    read_type: &str,
    read_id: &str,
    actor: &str,
) -> rusqlite::Result<bool> {
    atomic(conn, |conn| {
        let changed = conn.execute(
        "DELETE FROM memory_acl WHERE reader_type=?1 AND reader_id=?2 AND read_type=?3 AND read_id=?4",
        params![reader_type, reader_id, read_type, read_id],
    )?;
        let detail = format!("{reader_type}:{reader_id} -> {read_type}:{read_id}");
        audit(conn, actor, "acl-revoke", None, Some(&detail))?;
        Ok(changed > 0)
    })
}

/// ACL 行：(id, reader_type, reader_id, read_type, read_id, level)。
type AclRow = (i64, String, String, String, String, String, i64);

/// 列出现有授权。
#[allow(dead_code)] // P4 MCP 工具会用到
fn list_acl(conn: &Connection) -> rusqlite::Result<Vec<AclRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, reader_type, reader_id, read_type, read_id, level, created_at FROM memory_acl ORDER BY id",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

// ── 索引提示（对应 memory-store.mjs 的 indexHint）─────

/// 索引提示：只返回「库里有什么」的词，不含正文。
pub fn index_hint(
    reader: &Reader<'_>,
    exclude: &[String],
    max_terms: usize,
) -> rusqlite::Result<(i64, Vec<String>)> {
    read_index_hint(reader, exclude, max_terms, None, None)
}

/// Deadline-aware subject hint drawn only from rows eligible for automatic Material.
pub fn index_hint_within(
    reader: &Reader<'_>,
    exclude: &[String],
    max_terms: usize,
    now_ms: i64,
    deadline: Option<std::time::Instant>,
) -> rusqlite::Result<(i64, Vec<String>)> {
    read_index_hint(reader, exclude, max_terms, Some(now_ms), deadline)
}

fn read_index_hint(
    reader: &Reader<'_>,
    exclude: &[String],
    max_terms: usize,
    material_as_of: Option<i64>,
    deadline: Option<std::time::Instant>,
) -> rusqlite::Result<(i64, Vec<String>)> {
    let conn = reader.conn;
    let (where_sql, args) = if let Some(now) = material_as_of {
        material_filter(conn, &reader.key, reader.is_owner, now, deadline)?
    } else {
        visibility_filter(conn, &reader.key, reader.is_owner, &[], deadline)?
    };
    check_sql_deadline(deadline)?;
    let sql = format!(
        "SELECT COALESCE(subject, kind) AS term, COUNT(*) AS n FROM memory m
         WHERE {where_sql} GROUP BY term ORDER BY n DESC, MAX(created_at) DESC LIMIT ?"
    );
    let lim = max_terms as i64;
    let mut refs: Vec<&dyn ToSql> = Vec::new();
    for a in &args {
        refs.push(a as &dyn ToSql);
    }
    refs.push(&lim as &dyn ToSql);

    let mut stmt = conn.prepare(&sql)?;
    let raw_terms: Vec<Option<String>> = stmt
        .query_map(refs.as_slice(), |r| r.get::<_, Option<String>>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    check_sql_deadline(deadline)?;
    let terms: Vec<String> = raw_terms
        .into_iter()
        .flatten()
        .filter(|t| !exclude.iter().any(|e| e == t))
        .collect();

    let count_sql = format!("SELECT COUNT(*) FROM memory m WHERE {where_sql}");
    let mut crefs: Vec<&dyn ToSql> = Vec::new();
    for a in &args {
        crefs.push(a as &dyn ToSql);
    }
    check_sql_deadline(deadline)?;
    let total: i64 = conn.query_row(&count_sql, crefs.as_slice(), |r| r.get(0))?;
    Ok((total, terms))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_hidden_from_group(conn: &Connection) {
        let key = "group:101";
        let reader = reader_for(conn, key, false);
        assert!(recall(&reader, "membership", 5, &[]).unwrap().is_empty());
        assert!(reader.visible_hits_by_ids(&[1], 1).unwrap().is_empty());
        // An empty text match falls back to recent visible rows.
        let hits = reader.search("membership", &[], 5).unwrap();
        assert_eq!(hits.iter().map(|hit| hit.id).collect::<Vec<_>>(), [2]);
        assert_eq!(index_hint_within(&reader, &[], 5, 1, None).unwrap().0, 1);
        assert_eq!(reader.forget(1).unwrap(), None);
    }

    #[test]
    fn group_cannot_own_private_memory_even_with_a_wildcard() {
        let conn = fts_fixture("membership");
        conn.execute_batch(
            "UPDATE memory SET scope='private' WHERE id=1;
             INSERT INTO memory_acl(reader_type,reader_id,read_type,read_id,level,created_at)
             VALUES('session','group:101','*','*','read',0);",
        )
        .unwrap();
        assert_hidden_from_group(&conn);
        let owner = reader_for(&conn, "private:9", true);
        assert_eq!(owner.visible_hits_by_ids(&[1], 1).unwrap().len(), 1);
    }

    #[test]
    fn absent_person_cannot_match_an_empty_person_grant() {
        let conn = fts_fixture("membership");
        conn.execute_batch(
            "UPDATE memory SET owner_id='group:404' WHERE id=1;
             INSERT INTO memory_acl(reader_type,reader_id,read_type,read_id,level,created_at)
             VALUES('person','','session','group:404','read',0),
                   ('person','person:9','session','group:404','read',0);",
        )
        .unwrap();
        assert_hidden_from_group(&conn);
        let direct = reader_for(&conn, "private:9", false);
        assert_eq!(recall(&direct, "membership", 5, &[]).unwrap()[0].id, 1);
    }

    #[test]
    fn r6_automatic_recall_excludes_stale_and_non_material_before_ranking_and_publication() {
        let conn = fts_fixture("retained-signature");
        let reader = reader_for(&conn, "group:101", false);
        let id = recall(&reader, "retained-signature", 5, &[]).unwrap()[0].id;
        conn.execute("UPDATE memory SET archived=1 WHERE id<>?1", [id])
            .unwrap();
        for kind in [
            "fact",
            "preference",
            "event",
            "inference",
            "impression",
            "topic",
            "thought",
        ] {
            conn.execute(
                "UPDATE memory SET kind=?1 WHERE id=?2",
                rusqlite::params![kind, id],
            )
            .unwrap();
            let allowed = matches!(kind, "fact" | "preference" | "event");
            assert_eq!(
                recall(&reader, "retained-signature", 5, &[]).unwrap().len(),
                usize::from(allowed),
                "{kind}"
            );
            assert_eq!(
                reader.visible_hits_by_ids(&[id], 1).unwrap().len(),
                usize::from(allowed),
                "{kind}"
            );
            assert_eq!(
                index_hint_within(&reader, &[], 8, 1, None).unwrap().0,
                i64::from(allowed),
                "{kind}"
            );
            assert_eq!(
                index_hint(&reader, &[], 8).unwrap().0,
                1,
                "explicit directory"
            );
            assert_eq!(
                reader.search("retained", &[], 5).unwrap().len(),
                1,
                "explicit search"
            );
        }
        conn.execute(
            "UPDATE memory SET kind='fact',expires_at=100 WHERE id=?1",
            [id],
        )
        .unwrap();
        assert_eq!(
            index_hint_within(&reader, &[], 8, 100, None).unwrap(),
            (0, Vec::new())
        );
        for now in [99, 100, 101] {
            let cfg = RecallConfig {
                reference_now_ms: Some(now),
                ..Default::default()
            };
            let hits = recall_with_config(&reader, "retained-signature", None, None, 5, &[], &cfg)
                .unwrap();
            assert_eq!(hits.len(), usize::from(now < 100));
            assert_eq!(
                index_hint_within(&reader, &[], 8, now, None).unwrap().0,
                i64::from(now < 100)
            );
        }
    }

    #[test]
    fn r6_automatic_dense_eligibility_precedes_top_two_even_in_a_frozen_snapshot() {
        let store = MemoryStore::open_prepared(
            Connection::open_in_memory().unwrap(),
            Some("private:7001".into()),
        )
        .unwrap();
        let reader = store.for_reader("private:7001");
        let probe_vector = synthetic_unit_vector(0.0, 1);
        let probe = DenseProbe::new(&MULTILINGUAL_E5_SMALL, probe_vector.clone()).unwrap();
        let wrong = insert_cached_memory(&reader, "wrong", "overlapping leader", 1, &probe_vector);
        let expired = insert_cached_memory(
            &reader,
            "expired",
            "expired leader",
            2,
            &synthetic_unit_vector(0.01, 2),
        );
        let target = insert_cached_memory(
            &reader,
            "valid",
            "valid unrelated row",
            3,
            &synthetic_unit_vector(0.02, 3),
        );
        reader
            .conn
            .execute("UPDATE memory SET kind='impression' WHERE id=?1", [wrong])
            .unwrap();
        reader
            .conn
            .execute("UPDATE memory SET expires_at=100 WHERE id=?1", [expired])
            .unwrap();
        let cfg = RecallConfig {
            reference_now_ms: Some(100),
            fusion_depth: 2,
            ..Default::default()
        };
        let hits = recall_with_config(&reader, "distant subject", None, Some(&probe), 5, &[], &cfg)
            .unwrap();
        assert_eq!(hits.iter().map(|h| h.id).collect::<Vec<_>>(), [target]);
        let snap = prepare_sparse_snapshot(&reader, "distant subject", 5, &[], &cfg, true).unwrap();
        let vec_bytes: Vec<u8> = probe_vector.iter().flat_map(|n| n.to_ne_bytes()).collect();
        let hits = complete_hybrid_from_snapshot_within(
            &reader,
            &snap,
            &vec_bytes,
            &MULTILINGUAL_E5_SMALL.fingerprint(),
            5,
            &cfg,
            None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(hits.iter().map(|h| h.id).collect::<Vec<_>>(), [target]);
        let earlier = RecallConfig {
            reference_now_ms: Some(99),
            ..cfg
        };
        assert!(
            recall_with_config(
                &reader,
                "distant subject",
                None,
                Some(&probe),
                5,
                &[],
                &earlier
            )
            .unwrap()
            .is_empty(),
            "two valid near ties require abstention before expiry"
        );
    }

    #[test]
    fn r6_automatic_sparse_terms_preserve_the_newest_identifier_in_a_long_han_burst() {
        let conn = fts_fixture("finalcue987");
        let reader = reader_for(&conn, "group:101", false);
        let prefix: String = (0x4E00..0x4F10).filter_map(char::from_u32).collect();
        let cue = format!("{prefix} finalcue987");
        assert!(cue.chars().count() <= 300);
        assert!(recall_terms(&cue).ends_with(&["finalcue987".to_string()]));
        assert_eq!(recall(&reader, &cue, 5, &[]).unwrap().len(), 1);
    }

    #[test]
    fn r6_sql_preparation_preserves_explicit_no_wait_through_schema_initialization() {
        let wait = |c: &Connection| {
            c.query_row("PRAGMA busy_timeout", [], |r| r.get::<_, i64>(0))
                .unwrap()
        };
        let conn = prepare_connection_with_timeout(
            Connection::open_in_memory().unwrap(),
            std::time::Duration::ZERO,
        )
        .unwrap();
        assert_eq!(wait(&conn), 0);
        let conn = prepare_connection_within(
            Connection::open_in_memory().unwrap(),
            std::time::Duration::from_millis(400),
            std::time::Instant::now() + std::time::Duration::from_secs(1),
        )
        .unwrap();
        assert_eq!(
            wait(&conn),
            0,
            "no fresh busy wait may restart in a later statement"
        );
        let conn = prepare_connection(Connection::open_in_memory().unwrap()).unwrap();
        assert_eq!(
            wait(&conn),
            5000,
            "ordinary writers retain their own policy"
        );
    }

    fn fts_fixture(content: &str) -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(include_str!("../spec/memory-schema.sql"))
            .unwrap();
        for (text, importance) in [(content, 0.0), ("unrelated decoy", 1.0)] {
            write_memory(
                &conn,
                &MemoryInput {
                    owner_type: "session",
                    owner_id: "group:101",
                    scope: "group",
                    kind: "fact",
                    subject: None,
                    content: text,
                    tags: None,
                    source: "fixture",
                    importance,
                },
            )
            .unwrap();
        }
        conn
    }

    // ── Recall (automatic recall) ───────────────────────────────────────────────

    fn reader_for<'a>(conn: &'a Connection, key: &str, is_owner: bool) -> Reader<'a> {
        Reader {
            conn,
            key: key.to_string(),
            is_owner,
            has_provenance: false,
        }
    }

    fn recall(
        reader: &Reader<'_>,
        text: &str,
        limit: usize,
        exclude: &[i64],
    ) -> rusqlite::Result<Vec<Hit>> {
        super::recall(reader, text, None, limit, exclude)
    }

    fn recall_fixture() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(include_str!("../spec/memory-schema.sql"))
            .unwrap();
        for (owner, scope, subject, content, importance, pinned) in [
            (
                "group:101",
                "group",
                "户外计划",
                "周末一起去爬山看日出，早上六点出发",
                0.3,
                0,
            ),
            (
                "group:101",
                "group",
                "备份规则",
                "数据库备份每天凌晨三点执行并保留七天",
                1.0,
                1,
            ),
            (
                "group:101",
                "group",
                "饮食习惯",
                "不吃香菜，喜欢喝无糖的热豆浆",
                0.9,
                0,
            ),
            (
                "group:202",
                "group",
                "别群计划",
                "周末一起去爬山的另一个群的约定",
                0.5,
                0,
            ),
        ] {
            let id = write_memory(
                &conn,
                &MemoryInput {
                    owner_type: "session",
                    owner_id: owner,
                    scope,
                    kind: "fact",
                    subject: Some(subject),
                    content,
                    tags: None,
                    source: "fixture",
                    importance,
                },
            )
            .unwrap();
            conn.execute(
                "UPDATE memory SET pinned=?1 WHERE id=?2",
                params![pinned, id],
            )
            .unwrap();
        }
        conn
    }

    fn recalled_subjects(hits: &[Hit]) -> Vec<String> {
        hits.iter()
            .map(|h| h.subject.clone().unwrap_or_default())
            .collect()
    }

    #[test]
    fn recall_finds_a_memory_that_shares_two_words_with_a_chat_length_message() {
        let conn = recall_fixture();
        let message = "我觉得这个周末可以一起去爬山吧，天气应该不错呀";
        assert!(message.chars().count() >= 20);
        let hits = recall(&reader_for(&conn, "group:101", false), message, 3, &[]).unwrap();
        assert_eq!(
            recalled_subjects(&hits),
            vec!["户外计划"],
            "only the memory that shares words, not the pinned or important rows"
        );
    }

    #[test]
    fn recall_finds_a_memory_by_one_shared_identifier() {
        let conn = recall_fixture();
        write_memory(
            &conn,
            &MemoryInput {
                owner_type: "session",
                owner_id: "group:101",
                scope: "group",
                kind: "fact",
                subject: Some("暗号"),
                content: "zebra148kw 是约好的暗号",
                tags: None,
                source: "fixture",
                importance: 0.1,
            },
        )
        .unwrap();
        let hits = recall(
            &reader_for(&conn, "group:101", false),
            "zebra148kw 你还记得吗",
            3,
            &[],
        )
        .unwrap();
        assert_eq!(recalled_subjects(&hits), vec!["暗号"]);
    }

    #[test]
    fn recall_of_an_unrelated_message_is_empty_even_with_pinned_and_recent_rows() {
        let conn = recall_fixture();
        for message in [
            "今天的天气真是太好了呀",
            "hello there general kenobi",
            "。。。！！！",
            "",
            "周末天气怎么样呢",
        ] {
            let hits = recall(&reader_for(&conn, "group:101", false), message, 3, &[]).unwrap();
            assert!(
                hits.is_empty(),
                "{message:?} recalled {:?}",
                recalled_subjects(&hits)
            );
        }
    }

    #[test]
    fn recall_never_repeats_an_item_the_session_generation_already_holds() {
        let conn = recall_fixture();
        let message = "周末一起去爬山看日出吧，早上出发";
        let first = recall(&reader_for(&conn, "group:101", false), message, 3, &[]).unwrap();
        assert_eq!(recalled_subjects(&first), vec!["户外计划"]);
        let held: Vec<i64> = first.iter().map(|h| h.id).collect();
        assert!(
            recall(&reader_for(&conn, "group:101", false), message, 3, &held)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn recall_stays_inside_the_readers_scope() {
        let conn = recall_fixture();
        let hits = recall(
            &reader_for(&conn, "group:101", false),
            "周末一起去爬山的约定",
            5,
            &[],
        )
        .unwrap();
        assert!(
            hits.iter().all(|h| h.owner_id == "group:101"),
            "{:?}",
            recalled_subjects(&hits)
        );
        let hits = recall(
            &reader_for(&conn, "group:101", true),
            "周末一起去爬山的约定",
            5,
            &[],
        )
        .unwrap();
        assert_eq!(hits.len(), 2, "the owner reads every group");
    }

    #[test]
    fn recall_query_punctuation_and_operators_cannot_break_the_match_expression() {
        let conn = recall_fixture();
        for message in [
            "周末 \"一起去爬山\" OR (NOT 备份) AND * : ^ - + NEAR(a b) 周末一起去爬山",
            "周末一起去爬山 \"",
            "' ; DROP TABLE memory; -- 周末一起去爬山",
        ] {
            let hits =
                recall(&reader_for(&conn, "group:101", false), message, 3, &[]).expect(message);
            assert_eq!(recalled_subjects(&hits)[..1], ["户外计划"], "{message}");
        }
        let long: String = "周末一起去爬山看日出".chars().cycle().take(200).collect();
        assert_eq!(
            recalled_subjects(
                &recall(&reader_for(&conn, "group:101", false), &long, 3, &[]).unwrap()
            )[..1],
            ["户外计划"]
        );
    }

    #[test]
    fn recall_ranks_by_relevance_before_pin_importance_and_recency() {
        let conn = recall_fixture();
        let message = "不吃香菜，喜欢喝热豆浆，数据库备份";
        let hits = recall(&reader_for(&conn, "group:101", false), message, 3, &[]).unwrap();
        // The pinned, importance 1.0 backup row shares one word; the diet row shares four.
        assert_eq!(
            recalled_subjects(&hits).first().map(String::as_str),
            Some("饮食习惯")
        );
    }

    fn add_row(
        conn: &Connection,
        owner: &str,
        scope: &str,
        subject: &str,
        content: &str,
        importance: f64,
        pinned: i64,
    ) -> i64 {
        let id = write_memory(
            conn,
            &MemoryInput {
                owner_type: "session",
                owner_id: owner,
                scope,
                kind: "fact",
                subject: Some(subject),
                content,
                tags: None,
                source: "fixture",
                importance,
            },
        )
        .unwrap();
        conn.execute(
            "UPDATE memory SET pinned=?1 WHERE id=?2",
            params![pinned, id],
        )
        .unwrap();
        id
    }

    #[test]
    fn recall_of_a_very_short_message_recalls_nothing_even_when_a_row_contains_it() {
        let conn = recall_fixture();
        add_row(
            &conn,
            "group:101",
            "group",
            "应答",
            "好的，哈哈，嗯，知道了",
            1.0,
            1,
        );
        for message in ["好的", "哈哈", "嗯", "好的。", "ok"] {
            let hits = recall(&reader_for(&conn, "group:101", false), message, 3, &[]).unwrap();
            assert!(
                hits.is_empty(),
                "{message:?} recalled {:?}",
                recalled_subjects(&hits)
            );
        }
    }

    #[test]
    fn recall_one_shared_common_token_is_not_enough() {
        let conn = recall_fixture();
        add_row(&conn, "group:101", "group", "链接", "这是一条专门用于验证检索分词规则的测试句子：参考 https://example.test/a 里的说明，2026 年计划，haha 好玩", 1.0, 1);
        for message in [
            "https",
            "2026",
            "haha",
            "你看这个 https 呀",
            "2026 怎么样",
            "haha 笑死我了",
        ] {
            let hits = recall(&reader_for(&conn, "group:101", false), message, 3, &[]).unwrap();
            assert!(
                hits.is_empty(),
                "{message:?} recalled {:?}",
                recalled_subjects(&hits)
            );
        }
        // A long word, or two distinct shared terms, is enough.
        let hits = recall(
            &reader_for(&conn, "group:101", false),
            "example 怎么样",
            3,
            &[],
        )
        .unwrap();
        assert_eq!(
            recalled_subjects(&hits),
            vec!["链接"],
            "a seven-character word alone"
        );
        let hits = recall(
            &reader_for(&conn, "group:101", false),
            "https 和 2026 都有",
            3,
            &[],
        )
        .unwrap();
        assert_eq!(
            recalled_subjects(&hits),
            vec!["链接"],
            "two distinct shared terms totalling four characters"
        );
    }

    #[test]
    fn recall_does_not_lose_a_qualifying_row_to_the_candidate_cut() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(include_str!("../spec/memory-schema.sql"))
            .unwrap();
        // 80 distinct Han characters: every neighbouring pair is a distinct message term.
        let chars: Vec<char> = (0..80u32)
            .map(|i| char::from_u32(0x4e00 + i * 13).unwrap())
            .collect();
        let message: String = chars.iter().collect();
        // 70 short rows each share exactly one term with the message and outrank the long row by
        // bm25; each alone is below the relevance bar.
        for i in 0..70 {
            add_row(
                &conn,
                "group:101",
                "group",
                &format!("短{i}"),
                &format!("{}{}，无关", chars[i], chars[i + 1]),
                0.0,
                0,
            );
        }
        let filler = "无关内容，".repeat(60);
        add_row(
            &conn,
            "group:101",
            "group",
            "长",
            &format!(
                "{}{}，{}{}，{filler}",
                chars[72], chars[73], chars[75], chars[76]
            ),
            0.0,
            0,
        );
        let hits = recall(&reader_for(&conn, "group:101", false), &message, 3, &[]).unwrap();
        assert_eq!(recalled_subjects(&hits), vec!["长"]);
    }

    #[test]
    fn recall_never_returns_another_sessions_private_row_or_an_archived_row() {
        let conn = recall_fixture();
        let private = add_row(
            &conn,
            "private:9",
            "private",
            "私聊",
            "周末一起去爬山看日出的私人安排",
            1.0,
            1,
        );
        let archived = add_row(
            &conn,
            "group:101",
            "group",
            "已归档",
            "周末一起去爬山看日出的旧安排",
            1.0,
            1,
        );
        archive_memory(&conn, archived, true, "fixture").unwrap();
        // Everything is readable to the group by a wildcard grant, except what the hard rules hide.
        grant_acl(&conn, "session", "group:101", "*", "", "read", "fixture").unwrap();
        let hits = recall(
            &reader_for(&conn, "group:101", false),
            "周末一起去爬山看日出",
            10,
            &[],
        )
        .unwrap();
        let ids: Vec<i64> = hits.iter().map(|h| h.id).collect();
        assert!(
            !ids.contains(&private),
            "another session's private row: {:?}",
            recalled_subjects(&hits)
        );
        assert!(
            !ids.contains(&archived),
            "an archived row: {:?}",
            recalled_subjects(&hits)
        );
        assert!(
            hits.iter()
                .any(|h| h.subject.as_deref() == Some("别群计划")),
            "the grant itself works: {:?}",
            recalled_subjects(&hits)
        );
    }

    #[test]
    fn recall_relevance_outweighs_pin_importance_and_recency() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(include_str!("../spec/memory-schema.sql"))
            .unwrap();
        add_row(
            &conn,
            "group:101",
            "group",
            "置顶少",
            "周末，一起，爬山，安排很满，计划另议",
            1.0,
            1,
        );
        add_row(
            &conn,
            "group:101",
            "group",
            "普通多",
            "周末一起去爬山看日出，然后吃早茶",
            0.0,
            0,
        );
        let hits = recall(
            &reader_for(&conn, "group:101", false),
            "周末一起去爬山看日出吧",
            3,
            &[],
        )
        .unwrap();
        assert_eq!(
            recalled_subjects(&hits),
            vec!["普通多", "置顶少"],
            "the pinned row shares fewer terms"
        );
    }

    #[test]
    fn recall_runs_the_full_width_expression_for_200_distinct_han_characters() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(include_str!("../spec/memory-schema.sql"))
            .unwrap();
        let chars: Vec<char> = (0..200u32)
            .map(|i| char::from_u32(0x4e00 + i * 7).unwrap())
            .collect();
        let message: String = chars.iter().collect();
        assert_eq!(recall_terms(&message).len(), 199);
        // The match (four distinct message characters) sits at the end, past any short term cap.
        add_row(
            &conn,
            "group:101",
            "group",
            "尾部",
            &format!(
                "{}{}{}{}，其余无关",
                chars[195], chars[196], chars[197], chars[198]
            ),
            0.0,
            0,
        );
        let hits = recall(&reader_for(&conn, "group:101", false), &message, 3, &[]).unwrap();
        assert_eq!(recalled_subjects(&hits), vec!["尾部"]);
    }

    #[test]
    fn recall_of_a_message_under_four_characters_recalls_nothing_even_through_overlapping_bigrams()
    {
        let conn = recall_fixture();
        add_row(
            &conn,
            "group:101",
            "group",
            "应答",
            "我早就知道了，没问题",
            1.0,
            1,
        );
        // 知道了 is three characters: its two bigrams overlap and must not count as four.
        for message in ["知道了", "知道了。", "我知道"] {
            let hits = recall(&reader_for(&conn, "group:101", false), message, 3, &[]).unwrap();
            assert!(
                hits.is_empty(),
                "{message:?} recalled {:?}",
                recalled_subjects(&hits)
            );
        }
    }

    #[test]
    fn recall_measures_what_is_shared_in_distinct_message_characters() {
        let conn = recall_fixture();
        add_row(
            &conn,
            "group:101",
            "group",
            "三字",
            "早就知道了，没问题",
            0.0,
            0,
        );
        add_row(
            &conn,
            "group:101",
            "group",
            "四字",
            "他知道了吗，我没问",
            0.0,
            0,
        );
        // 知道 + 道了 cover three characters; 知道 + 道了 + 了吗 cover four.
        let hits = recall(&reader_for(&conn, "group:101", false), "知道了吗", 3, &[]).unwrap();
        assert_eq!(
            recalled_subjects(&hits),
            vec!["四字"],
            "only the row sharing four distinct characters"
        );
        let hits = recall(
            &reader_for(&conn, "group:101", false),
            "你到底知道了没",
            3,
            &[],
        )
        .unwrap();
        assert!(
            hits.is_empty(),
            "three shared characters are not enough: {:?}",
            recalled_subjects(&hits)
        );
    }

    #[test]
    fn recall_identifier_counts_only_alphanumeric_characters() {
        assert!(!recall_is_identifier("__a_"));
        assert!(!recall_is_identifier("a.b"));
        assert!(!recall_is_identifier("v4.1"));
        assert!(recall_is_identifier("zebra148kw"));
        assert!(recall_is_identifier("v0.2.1"));
        assert!(recall_is_identifier("foo_bar"));
        let conn = recall_fixture();
        add_row(
            &conn,
            "group:101",
            "group",
            "符号",
            "代号 __a_ 的说明",
            1.0,
            1,
        );
        let hits = recall(
            &reader_for(&conn, "group:101", false),
            "请问 __a_ 怎么办",
            3,
            &[],
        )
        .unwrap();
        assert!(hits.is_empty(), "{:?}", recalled_subjects(&hits));
    }

    #[test]
    fn recall_a_repeated_short_term_does_not_pass_as_a_long_one() {
        let conn = recall_fixture();
        add_row(
            &conn,
            "group:101",
            "group",
            "链接",
            "参考 https 的说明，哈哈 很好玩",
            1.0,
            1,
        );
        add_row(
            &conn,
            "group:101",
            "group",
            "长词",
            "program 的写法很多",
            0.0,
            0,
        );
        for message in [
            "https https https",
            "哈哈 哈哈 哈哈",
            "哈哈哈哈哈哈",
            "https，https，https，https",
        ] {
            let hits = recall(&reader_for(&conn, "group:101", false), message, 3, &[]).unwrap();
            assert!(
                hits.is_empty(),
                "{message:?} recalled {:?}",
                recalled_subjects(&hits)
            );
        }
        // A word of six or more letters alone still recalls, repeated or not.
        for message in ["program", "program program"] {
            let hits = recall(&reader_for(&conn, "group:101", false), message, 3, &[]).unwrap();
            assert_eq!(recalled_subjects(&hits), vec!["长词"], "{message:?}");
        }
    }

    #[test]
    fn fts_dot_query_cleaning_matches_js_before_token_cap() {
        // The high-scoring decoy distinguishes MATCH from the recent-memory fallback.
        for (query, indexed) in [
            ("deepseek-v4.1-flash", "deepseek v41 flash"),
            ("v0.2.1", "v021"),
            ("管理员偏好", "管理员偏好"),
            (
                "管理员 DeepSeek-v4.1-flash v0.2.1",
                "管理员 deepseek v41 flash v021",
            ),
        ] {
            let conn = fts_fixture(indexed);
            let hits = search(&conn, "group:101", false, query, &[], 1).unwrap();
            assert_eq!(hits[0].content, indexed, "query: {query}");
        }
        let conn = fts_fixture("needle");
        let query = format!("{} needle", ". ".repeat(24));
        assert_eq!(
            search(&conn, "group:101", false, &query, &[], 1).unwrap()[0].content,
            "needle"
        );
        let query = format!("{} absent", "needle ".repeat(24));
        assert_eq!(
            search(&conn, "group:101", false, &query, &[], 1).unwrap()[0].content,
            "needle"
        );
    }

    #[test]
    fn fts_dot_punctuation_skips_match_and_dotted_storage_remains_searchable() {
        let conn = fts_fixture("deepseek-v4.1-flash v0.2.1");
        assert_eq!(
            search(&conn, "group:101", false, "deepseek", &[], 1).unwrap()[0].content,
            "deepseek-v4.1-flash v0.2.1",
            "existing dotted index tokens stay searchable"
        );
        conn.execute("DELETE FROM memory WHERE content='unrelated decoy'", [])
            .unwrap();
        for query in ["deepseek-v4.1-flash", "v0.2.1"] {
            assert_eq!(
                search(&conn, "group:101", false, query, &[], 1).unwrap()[0].content,
                "deepseek-v4.1-flash v0.2.1"
            );
        }
        // No FTS table: a punctuation-only query must take the normal recent fallback.
        conn.execute_batch("DROP TABLE memory_fts").unwrap();
        assert_eq!(
            search(&conn, "group:101", false, "...-!?", &[], 1)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn fts_dot_search_returns_row_and_hit_update_failures() {
        let conn = fts_fixture("needle");
        conn.execute("UPDATE memory SET content=x'FF' WHERE id=1", [])
            .unwrap();
        for query in ["needle", ""] {
            assert!(
                search(&conn, "group:101", false, query, &[], 5).is_err(),
                "must report row decoding failure for {query:?}"
            );
        }
        conn.execute("UPDATE memory SET content='needle' WHERE id=1", [])
            .unwrap();
        conn.execute_batch("CREATE TRIGGER fail_hits BEFORE UPDATE OF hits ON memory BEGIN SELECT RAISE(FAIL, 'private-query-token-path'); END;").unwrap();
        assert!(
            search(&conn, "group:101", false, "needle", &[], 5).is_err(),
            "must report hit-update failure as JS does"
        );
    }

    #[test]
    fn segment_matches_js() {
        // 与 JS 版对拍过的示例
        assert_eq!(segment("管理员偏好").join(" "), "管理 理员 员偏 偏好");
        assert_eq!(segment("你好").join(" "), "你好");
        assert_eq!(segment("A").join(" "), "a");
        assert_eq!(segment("DS 模型").join(" "), "ds 模型");
    }

    #[test]
    fn segment_single_han_kept() {
        assert_eq!(segment("鱼").join(" "), "鱼");
    }

    #[test]
    fn upsert_reports_archived_state_and_skips_touching_archived_row() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(include_str!("../spec/memory-schema.sql"))
            .unwrap();
        let input = |importance| MemoryInput {
            owner_type: "session",
            owner_id: "group:101",
            scope: "group",
            kind: "thought",
            subject: None,
            content: "已归档去重测试",
            tags: None,
            source: "agent",
            importance,
        };
        let created = upsert_memory(&conn, &input(0.3)).unwrap();
        assert_eq!(
            created,
            UpsertOutcome {
                id: 1,
                deduped: false,
                archived: false
            }
        );
        archive_memory(&conn, created.id, true, "console").unwrap();
        let deduped = upsert_memory(&conn, &input(0.9)).unwrap();
        assert_eq!(
            deduped,
            UpsertOutcome {
                id: created.id,
                deduped: true,
                archived: true
            }
        );
        let (last_used_at, importance): (Option<i64>, f64) = conn
            .query_row(
                "SELECT last_used_at, importance FROM memory WHERE id = ?1",
                [created.id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(last_used_at, None);
        assert!((importance - 0.3).abs() < f64::EPSILON);

        archive_memory(&conn, created.id, false, "console").unwrap();
        let restored = upsert_memory(&conn, &input(0.9)).unwrap();
        assert_eq!(
            restored,
            UpsertOutcome {
                id: created.id,
                deduped: true,
                archived: false
            }
        );
    }

    #[test]
    fn recall_ignores_chinese_stopwords() {
        let conn = recall_fixture();
        add_row(
            &conn,
            "group:101",
            "group",
            "礼貌",
            "你好 谢谢 请问 那个 这个 什么 一下",
            1.0,
            1,
        );
        let hits = recall(
            &reader_for(&conn, "group:101", false),
            "你好请问一下那个是什么谢谢",
            3,
            &[],
        )
        .unwrap();
        assert!(
            hits.is_empty(),
            "stopwords alone must not trigger recall: {:?}",
            recalled_subjects(&hits)
        );
    }

    #[test]
    fn schema_v4_adds_embedding_cache_and_invalidates_on_update_or_delete() {
        let conn = prepare_connection(Connection::open_in_memory().unwrap()).unwrap();
        assert_eq!(
            conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            SCHEMA_VERSION
        );
        let id1 = write_memory(
            &conn,
            &MemoryInput {
                owner_type: "session",
                owner_id: "group:101",
                scope: "group",
                kind: "fact",
                subject: Some("s"),
                content: "first",
                tags: None,
                source: "fixture",
                importance: 0.5,
            },
        )
        .unwrap();
        let id2 = write_memory(
            &conn,
            &MemoryInput {
                owner_type: "session",
                owner_id: "group:101",
                scope: "group",
                kind: "fact",
                subject: Some("s"),
                content: "second",
                tags: None,
                source: "fixture",
                importance: 0.5,
            },
        )
        .unwrap();
        for id in [id1, id2] {
            conn.execute("INSERT INTO memory_embedding_cache(memory_id, model, embedding) VALUES(?1, X'01', X'02')", [id]).unwrap();
        }
        conn.execute("UPDATE memory SET content='updated' WHERE id=?1", [id1])
            .unwrap();
        conn.execute("DELETE FROM memory WHERE id=?1", [id2])
            .unwrap();
        let remaining: i64 = conn
            .query_row("SELECT count(*) FROM memory_embedding_cache", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(remaining, 0);
    }

    #[test]
    fn hybrid_recall_attaches_provenance_to_dense_hits() {
        struct DummyResources(std::path::PathBuf);
        impl ModelResources for DummyResources {
            fn resources_dir(&self) -> &std::path::Path {
                &self.0
            }
            fn read_model_file(&self, _relative: &str) -> Option<Vec<u8>> {
                None
            }
            fn model_file_stamp(&self, _relative: &str) -> Option<FileStamp> {
                None
            }
        }
        let store = MemoryStore::open_prepared(
            Connection::open_in_memory().unwrap(),
            Some("private:7001".to_string()),
        )
        .unwrap();
        let reader = store.for_reader("private:7001");
        reader
            .write_message(
                VerifiedMessage {
                    id: "msg-1",
                    text: "幼童遇到风暴时需要拥抱",
                    author_id: "7001",
                    position: (10, 0),
                },
                None,
            )
            .unwrap()
            .unwrap();
        let model = DenseModel::with_loader(|_| {
            Some(Box::new(|texts: &[String]| {
                Some(
                    texts
                        .iter()
                        .map(|t| {
                            let mut v = vec![0.0f32; crate::MULTILINGUAL_E5_SMALL.dimensions];
                            v[if t.contains("小孩") || t.contains("幼童") {
                                0
                            } else {
                                1
                            }] = 1.0;
                            v
                        })
                        .collect(),
                )
            }))
        });
        let resources = std::sync::Arc::new(DummyResources(std::path::PathBuf::from("dummy")));
        let hits = super::recall(
            &reader,
            "小孩害怕打雷该如何安抚",
            Some(SemanticQuery {
                query: "小孩害怕打雷该如何安抚",
                resources,
                model: Some(&model),
            }),
            5,
            &[],
        )
        .unwrap();
        assert_eq!(hits.len(), 1);
        assert!(matches!(hits[0].provenance, Provenance::Fact));
        assert_eq!(hits[0].message_id.as_deref(), Some("msg-1"));
    }

    #[test]
    fn schema_v5_migrates_v4_and_adds_impression_cards_and_token_usage() {
        let conn = prepare_connection(Connection::open_in_memory().unwrap()).unwrap();
        assert_eq!(
            conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            SCHEMA_VERSION
        );
        for table in [
            "impression_cards",
            "impression_card_versions",
            "impression_card_evidence",
            "digest_token_usage",
        ] {
            conn.prepare(&format!("SELECT * FROM {table}")).unwrap();
        }
    }

    #[test]
    fn schema_v6_migrates_v5_and_adds_dated_events() {
        let conn = prepare_connection(Connection::open_in_memory().unwrap()).unwrap();
        assert_eq!(
            conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            SCHEMA_VERSION
        );
        conn.prepare(
            "SELECT id, conversation, scope, occurred_at, saved_at, participants_json, summary, sources_json, provenance, source_kind, superseded_by, created_at FROM dated_events",
        )
        .unwrap();
    }

    #[test]
    fn schema_v7_migrates_v6_and_adds_affinity_tables_without_reason_column() {
        let conn = prepare_connection(Connection::open_in_memory().unwrap()).unwrap();
        assert_eq!(
            conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            7
        );
        conn.prepare(
            "SELECT person_id, canonical_scope, score, pinned, version, updated_at, last_interaction_at, last_decay_at FROM person_affinity",
        )
        .unwrap();
        conn.prepare(
            "SELECT id, person_id, canonical_scope, interaction_id, delta, old_score, new_score, source, created_at FROM person_affinity_updates",
        )
        .unwrap();
        conn.prepare(
            "SELECT canonical_scope, generation, state, updated_at FROM affinity_scope_generations",
        )
        .unwrap();
        for table in ["person_affinity", "person_affinity_updates"] {
            let mut stmt = conn
                .prepare(&format!("PRAGMA table_info({table})"))
                .unwrap();
            let cols: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(1))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert!(
                !cols.iter().any(|c| c == "reason"),
                "{table} must never have a reason column: {cols:?}"
            );
        }
    }

    #[test]
    fn recall_with_config_applies_custom_thresholds_and_ceiling() {
        struct DummyResources(std::path::PathBuf);
        impl ModelResources for DummyResources {
            fn resources_dir(&self) -> &std::path::Path {
                &self.0
            }
            fn read_model_file(&self, _relative: &str) -> Option<Vec<u8>> {
                None
            }
            fn model_file_stamp(&self, _relative: &str) -> Option<FileStamp> {
                None
            }
        }
        let store = MemoryStore::open_prepared(
            Connection::open_in_memory().unwrap(),
            Some("private:7001".to_string()),
        )
        .unwrap();
        let reader = store.for_reader("private:7001");
        for (idx, text) in ["咖啡烘焙笔记一", "咖啡烘焙笔记二", "咖啡烘焙笔记三"]
            .iter()
            .enumerate()
        {
            reader
                .write_message(
                    VerifiedMessage {
                        id: &format!("m-sparse-{idx}"),
                        text,
                        author_id: "7001",
                        position: (10 + idx as i64, 0),
                    },
                    None,
                )
                .unwrap()
                .unwrap();
        }
        // Dense hit with cosine distance ~0.29 (1 - cos(theta) = 1 - 0.7071 = 0.2929),
        // which exceeds default cosine ceiling (0.18) but passes ceiling 0.35.
        reader
            .write_message(
                VerifiedMessage {
                    id: "m-dense-1",
                    text: "纯语义召回记忆样本",
                    author_id: "7001",
                    position: (20, 0),
                },
                None,
            )
            .unwrap()
            .unwrap();
        let model = DenseModel::with_loader(|_| {
            Some(Box::new(|texts: &[String]| {
                Some(
                    texts
                        .iter()
                        .map(|t| {
                            let mut v = vec![0.0f32; crate::MULTILINGUAL_E5_SMALL.dimensions];
                            if t.contains("纯语义") {
                                v[0] = std::f32::consts::FRAC_1_SQRT_2;
                                v[1] = std::f32::consts::FRAC_1_SQRT_2;
                            } else if t.contains("完全无关查询") {
                                v[0] = 1.0;
                            } else {
                                v[2] = 1.0;
                            }
                            v
                        })
                        .collect(),
                )
            }))
        });
        let resources = std::sync::Arc::new(DummyResources(std::path::PathBuf::from("dummy")));
        let default_hits = super::recall(
            &reader,
            "完全无关查询",
            Some(SemanticQuery {
                query: "完全无关查询",
                resources: resources.clone(),
                model: Some(&model),
            }),
            5,
            &[],
        )
        .unwrap();
        assert!(
            default_hits.is_empty(),
            "default max_distance=0.18 must exclude distance ~0.29"
        );

        let wider = RecallConfig {
            max_distance: 0.35,
            dense_only_max_distance: 0.35,
            max_items: 2,
            ..RecallConfig::default()
        };
        let wider_hits = super::recall_with_config(
            &reader,
            "完全无关查询",
            Some(SemanticQuery {
                query: "完全无关查询",
                resources,
                model: Some(&model),
            }),
            None,
            5,
            &[],
            &wider,
        )
        .unwrap();
        assert_eq!(
            wider_hits.len(),
            1,
            "wider ceiling 0.35 must admit dense hit"
        );

        let capped = RecallConfig {
            max_items: 2,
            ..RecallConfig::default()
        };
        let capped_hits =
            super::recall_with_config(&reader, "咖啡烘焙笔记", None, None, 5, &[], &capped)
                .unwrap();
        assert_eq!(capped_hits.len(), 2, "max_items=2 must cap sparse hits");

        let custom_offset = RecallConfig {
            rank_offset: 10.0,
            ..RecallConfig::default()
        };
        let sparse_only =
            super::recall_with_config(&reader, "咖啡烘焙笔记", None, None, 5, &[], &custom_offset)
                .unwrap();
        assert_eq!(sparse_only.len(), 3);
        let default_sparse = super::recall(&reader, "咖啡烘焙笔记", None, 5, &[]).unwrap();
        assert_eq!(
            sparse_only.iter().map(|h| h.id).collect::<Vec<_>>(),
            default_sparse.iter().map(|h| h.id).collect::<Vec<_>>()
        );

        // Probe-vector dense recall + weighted RRF fusion must respond to sparse_weight / dense_weight.
        let mut probe = vec![0.0f32; crate::MULTILINGUAL_E5_SMALL.dimensions];
        probe[0] = 1.0;
        let dense_id = reader
            .conn
            .query_row(
                "SELECT id FROM memory WHERE content = '纯语义召回记忆样本'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap();
        let unit_bytes: Vec<u8> = probe.iter().flat_map(|v| v.to_ne_bytes()).collect();
        reader
            .conn
            .execute(
                "INSERT OR REPLACE INTO memory_embedding_cache(memory_id, model, embedding) VALUES(?1, ?2, ?3)",
                rusqlite::params![dense_id, crate::MULTILINGUAL_E5_SMALL.fingerprint(), unit_bytes],
            )
            .unwrap();
        let probe = crate::DenseProbe::new(&crate::MULTILINGUAL_E5_SMALL, probe).unwrap();
        let sparse_heavy = RecallConfig {
            sparse_weight: 2.0,
            dense_weight: 0.2,
            ..RecallConfig::default()
        };
        let dense_heavy = RecallConfig {
            sparse_weight: 0.2,
            dense_weight: 2.0,
            ..RecallConfig::default()
        };
        let sh_hits = super::recall_with_config(
            &reader,
            "咖啡烘焙笔记",
            None,
            Some(&probe),
            5,
            &[],
            &sparse_heavy,
        )
        .unwrap();
        let dh_hits = super::recall_with_config(
            &reader,
            "咖啡烘焙笔记",
            None,
            Some(&probe),
            5,
            &[],
            &dense_heavy,
        )
        .unwrap();
        assert_ne!(
            sh_hits[0].id, dh_hits[0].id,
            "channel weights must change top hit"
        );
    }

    fn synthetic_unit_vector(cosine_distance: f64, ortho_axis: usize) -> Vec<f32> {
        let mut vector = vec![0.0f32; crate::MULTILINGUAL_E5_SMALL.dimensions];
        let cos = 1.0 - cosine_distance;
        let sin = (1.0 - cos * cos).max(0.0).sqrt();
        vector[0] = cos as f32;
        vector[ortho_axis] = sin as f32;
        vector
    }

    fn insert_cached_memory(
        reader: &Reader<'_>,
        msg_id: &str,
        text: &str,
        position: i64,
        vector: &[f32],
    ) -> i64 {
        // Seed a fact with an original source while retaining the reader's real ACL.
        // The separate attribution control exercises the default non-owner policy.
        let row_id = reader
            .write_message_with_policy(
                VerifiedMessage {
                    id: msg_id,
                    text,
                    author_id: "7001",
                    position: (position, 0),
                },
                None,
                false,
            )
            .unwrap()
            .unwrap()
            .id;
        let bytes: Vec<u8> = vector.iter().flat_map(|v| v.to_ne_bytes()).collect();
        reader
            .conn
            .execute(
                "INSERT OR REPLACE INTO memory_embedding_cache(memory_id, model, embedding) VALUES(?1, ?2, ?3)",
                rusqlite::params![row_id, crate::MULTILINGUAL_E5_SMALL.fingerprint(), bytes],
            )
            .unwrap();
        row_id
    }

    #[test]
    fn two_tier_dense_gating_mixed_pool_excludes_closer_uncorroborated_dense_leader() {
        let store = MemoryStore::open_prepared(
            Connection::open_in_memory().unwrap(),
            Some("private:7001".to_string()),
        )
        .unwrap();
        let reader = store.for_reader("private:7001");
        let sparse_only_id = insert_cached_memory(
            &reader,
            "m-sparse-only",
            "咖啡烘焙笔记",
            10,
            &synthetic_unit_vector(1.0, 5),
        );
        let corroborated_id = insert_cached_memory(
            &reader,
            "m-corroborated",
            "咖啡烘焙记录",
            11,
            &synthetic_unit_vector(0.14, 3),
        );
        let uncorroborated_leader_id = insert_cached_memory(
            &reader,
            "m-uncorroborated-leader",
            "天文望远镜观测日志",
            12,
            &synthetic_unit_vector(0.01, 4),
        );
        let probe =
            crate::DenseProbe::new(&crate::MULTILINGUAL_E5_SMALL, synthetic_unit_vector(0.0, 1))
                .unwrap();

        let hits = super::recall_with_config(
            &reader,
            "咖啡烘焙笔记",
            None,
            Some(&probe),
            5,
            &[],
            &RecallConfig::default(),
        )
        .unwrap();
        let ids: Vec<i64> = hits.iter().map(|h| h.id).collect();
        assert_eq!(
            ids,
            vec![corroborated_id, sparse_only_id],
            "mixed pool must exclude closer uncorroborated dense leader ({uncorroborated_leader_id}), boost corroborated hit, and preserve sparse-only hits"
        );
    }

    #[test]
    fn two_tier_dense_gating_no_overlap_rejects_bunched_dense_cluster() {
        let store = MemoryStore::open_prepared(
            Connection::open_in_memory().unwrap(),
            Some("private:7001".to_string()),
        )
        .unwrap();
        let reader = store.for_reader("private:7001");
        let _cluster_a = insert_cached_memory(
            &reader,
            "m-cluster-a",
            "天文望远镜观测日志甲",
            10,
            &synthetic_unit_vector(0.05, 1),
        );
        let _cluster_b = insert_cached_memory(
            &reader,
            "m-cluster-b",
            "天文望远镜观测日志乙",
            11,
            &synthetic_unit_vector(0.05, 2),
        );
        let probe =
            crate::DenseProbe::new(&crate::MULTILINGUAL_E5_SMALL, synthetic_unit_vector(0.0, 1))
                .unwrap();

        let zero_sparse_hits = super::recall_with_config(
            &reader,
            "海洋生态珊瑚研究",
            None,
            Some(&probe),
            5,
            &[],
            &RecallConfig::default(),
        )
        .unwrap();
        assert!(
            zero_sparse_hits.is_empty(),
            "zero-sparse bunched dense cluster with zero gap must admit no candidates, got {:?}",
            zero_sparse_hits.iter().map(|h| h.id).collect::<Vec<_>>()
        );

        let sparse_only_id = insert_cached_memory(
            &reader,
            "m-sparse-only",
            "海洋生态珊瑚研究记录",
            12,
            &synthetic_unit_vector(1.0, 5),
        );
        let no_overlap_hits = super::recall_with_config(
            &reader,
            "海洋生态珊瑚研究",
            None,
            Some(&probe),
            5,
            &[],
            &RecallConfig::default(),
        )
        .unwrap();
        let no_overlap_ids: Vec<i64> = no_overlap_hits.iter().map(|h| h.id).collect();
        assert_eq!(
            no_overlap_ids,
            vec![sparse_only_id],
            "zero-overlap bunched dense cluster must be rejected while preserving sparse hits"
        );
    }

    fn exact_unit_vector(numerator_64ths: &[f32], tail_offset: usize) -> Vec<f32> {
        let mut vector = vec![0.0f32; crate::MULTILINGUAL_E5_SMALL.dimensions];
        vector[0] = numerator_64ths[0] / 64.0;
        for (i, &num) in numerator_64ths[1..].iter().enumerate() {
            vector[tail_offset + i] = num / 64.0;
        }
        vector
    }

    #[test]
    fn two_tier_dense_gating_boundaries_equalities_runner_up_outside_and_near_duplicates() {
        // Exact binary-fraction unit vectors (sum of squares = 64^2 = 4096):
        // d = 0.0625 (60/64), d = 0.125 (56/64), d = 0.1875 (52/64, just outside 0.18).
        let v_0625_a = exact_unit_vector(&[60.0, 20.0, 8.0, 4.0, 4.0], 1);
        let v_0625_b = exact_unit_vector(&[60.0, 20.0, 8.0, 4.0, 4.0], 10);
        let v_1250 = exact_unit_vector(&[56.0, 30.0, 6.0, 4.0, 2.0, 2.0], 20);
        let v_1875 = exact_unit_vector(&[52.0, 36.0, 8.0, 4.0, 4.0], 30);
        let probe =
            crate::DenseProbe::new(&crate::MULTILINGUAL_E5_SMALL, synthetic_unit_vector(0.0, 1))
                .unwrap();

        // 1) One neighbor inside ceiling + runner-up just outside 0.18: evaluates d1 alone.
        let store = MemoryStore::open_prepared(
            Connection::open_in_memory().unwrap(),
            Some("private:7001".to_string()),
        )
        .unwrap();
        let reader = store.for_reader("private:7001");
        let leader = insert_cached_memory(&reader, "m-lead", "天文观测记录甲", 10, &v_0625_a);
        let _outside = insert_cached_memory(&reader, "m-out", "天文观测记录乙", 11, &v_1875);

        let exact_ceiling = RecallConfig {
            dense_only_max_distance: 0.0625,
            dense_only_min_gap: 0.15,
            ..RecallConfig::default()
        };
        let hits = super::recall_with_config(
            &reader,
            "海洋生态珊瑚研究",
            None,
            Some(&probe),
            5,
            &[],
            &exact_ceiling,
        )
        .unwrap();
        assert_eq!(
            hits.iter().map(|h| h.id).collect::<Vec<_>>(),
            vec![leader],
            "exact d1 equality with runner-up outside 0.18 must admit leader"
        );

        let tighter_ceiling = RecallConfig {
            dense_only_max_distance: 0.0625 - 1e-6,
            dense_only_min_gap: 0.15,
            ..RecallConfig::default()
        };
        assert!(
            super::recall_with_config(
                &reader,
                "海洋生态珊瑚研究",
                None,
                Some(&probe),
                5,
                &[],
                &tighter_ceiling,
            )
            .unwrap()
            .is_empty(),
            "d1 just above dense_only_max_distance must reject"
        );

        // 2) Runner-up inside 0.18 at d2 = 0.125 (exact gap = 0.0625): equality admits leader only.
        let _runner_up = insert_cached_memory(&reader, "m-run", "天文观测记录丙", 12, &v_1250);
        let exact_gap = RecallConfig {
            dense_only_max_distance: 0.0625,
            dense_only_min_gap: 0.0625,
            ..RecallConfig::default()
        };
        let gap_hits = super::recall_with_config(
            &reader,
            "海洋生态珊瑚研究",
            None,
            Some(&probe),
            5,
            &[],
            &exact_gap,
        )
        .unwrap();
        assert_eq!(
            gap_hits.iter().map(|h| h.id).collect::<Vec<_>>(),
            vec![leader],
            "exact gap equality must admit only rank-1 leader even when limit=5"
        );

        let stricter_gap = RecallConfig {
            dense_only_max_distance: 0.0625,
            dense_only_min_gap: 0.0625 + 1e-6,
            ..RecallConfig::default()
        };
        assert!(
            super::recall_with_config(
                &reader,
                "海洋生态珊瑚研究",
                None,
                Some(&probe),
                5,
                &[],
                &stricter_gap,
            )
            .unwrap()
            .is_empty(),
            "gap just below dense_only_min_gap must reject"
        );

        // 3) Near-duplicate / tied runner-up at d2 = 0.0625 must reject.
        let _near_dup = insert_cached_memory(&reader, "m-dup", "天文观测记录丁", 13, &v_0625_b);
        assert!(
            super::recall_with_config(
                &reader,
                "海洋生态珊瑚研究",
                None,
                Some(&probe),
                5,
                &[],
                &exact_gap,
            )
            .unwrap()
            .is_empty(),
            "tied/near-duplicate runner-up inside 0.18 must reject"
        );
    }

    #[test]
    fn two_tier_dense_gating_examines_runner_up_before_limit_one_truncation() {
        let store = MemoryStore::open_prepared(
            Connection::open_in_memory().unwrap(),
            Some("private:7001".to_string()),
        )
        .unwrap();
        let reader = store.for_reader("private:7001");
        let v_a = exact_unit_vector(&[60.0, 20.0, 8.0, 4.0, 4.0], 1);
        let v_b = exact_unit_vector(&[60.0, 20.0, 8.0, 4.0, 4.0], 10);
        insert_cached_memory(&reader, "m-1", "天文观测甲", 10, &v_a);
        insert_cached_memory(&reader, "m-2", "天文观测乙", 11, &v_b);
        let probe =
            crate::DenseProbe::new(&crate::MULTILINGUAL_E5_SMALL, synthetic_unit_vector(0.0, 1))
                .unwrap();
        let cfg = RecallConfig {
            dense_only_max_distance: 0.12,
            dense_only_min_gap: 0.02,
            fusion_depth: 1,
            max_items: 1,
            ..RecallConfig::default()
        };
        let hits = super::recall_with_config(
            &reader,
            "海洋生态珊瑚研究",
            None,
            Some(&probe),
            1,
            &[],
            &cfg,
        )
        .unwrap();
        assert!(
            hits.is_empty(),
            "limit=1 and fusion_depth=1 must still inspect d2 before truncation and reject tied pair"
        );
    }

    #[test]
    fn two_tier_dense_gating_respects_acl_exclusions_and_invisible_cross_scope_neighbors() {
        let store =
            MemoryStore::open_prepared(Connection::open_in_memory().unwrap(), None).unwrap();
        let reader_a = store.for_reader("private:7001");
        let reader_b = store.for_reader("private:9999");
        assert!(!reader_a.is_owner && !reader_b.is_owner);

        let v_0625_a = exact_unit_vector(&[60.0, 20.0, 8.0, 4.0, 4.0], 1);
        let v_0625_b = exact_unit_vector(&[60.0, 20.0, 8.0, 4.0, 4.0], 10);
        let v_0625_c = exact_unit_vector(&[60.0, 20.0, 8.0, 4.0, 4.0], 20);
        // Cross-scope neighbors in private:9999 are closer / tied, but invisible to private:7001.
        insert_cached_memory(
            &reader_b,
            "m-foreign-close",
            "他方私密记忆甲",
            10,
            &synthetic_unit_vector(0.01, 4),
        );
        insert_cached_memory(&reader_b, "m-foreign-tie", "他方私密记忆乙", 11, &v_0625_c);

        let visible_hit =
            insert_cached_memory(&reader_a, "m-visible", "己方观测记录甲", 12, &v_0625_a);
        let excluded_tie =
            insert_cached_memory(&reader_a, "m-excluded", "己方观测记录乙", 13, &v_0625_b);
        assert_eq!(reader_b.visible_hits_by_ids(&[1, 2], 0).unwrap().len(), 2);
        assert!(reader_a.visible_hits_by_ids(&[1, 2], 0).unwrap().is_empty());

        let probe =
            crate::DenseProbe::new(&crate::MULTILINGUAL_E5_SMALL, synthetic_unit_vector(0.0, 1))
                .unwrap();
        let cfg = RecallConfig {
            dense_only_max_distance: 0.10,
            dense_only_min_gap: 0.05,
            ..RecallConfig::default()
        };

        // Excluding `excluded_tie` leaves `visible_hit` isolated in scope: invisible foreign
        // neighbors must neither leak nor block `visible_hit` as fake runner-ups.
        let hits = super::recall_with_config(
            &reader_a,
            "海洋生态珊瑚研究",
            None,
            Some(&probe),
            5,
            &[excluded_tie],
            &cfg,
        )
        .unwrap();
        assert_eq!(
            hits.iter().map(|h| h.id).collect::<Vec<_>>(),
            vec![visible_hit],
            "cross-scope and excluded neighbors must not leak or distort dense-only gating"
        );

        // Without excluding `excluded_tie`, the in-scope tied runner-up rejects admission.
        assert!(
            super::recall_with_config(
                &reader_a,
                "海洋生态珊瑚研究",
                None,
                Some(&probe),
                5,
                &[],
                &cfg,
            )
            .unwrap()
            .is_empty(),
            "in-scope non-excluded tied neighbor must still block admission"
        );
    }

    fn two_sparse_pages() -> (Connection, i64) {
        let conn = Connection::open_in_memory().unwrap();
        let conn = prepare_connection(conn).unwrap();
        // Seed background docs so IDF(alpha) is high, then page 1 (60 FTS hits) with 6 short
        // qualifying rows + 54 short non-qualifying single-word rows, plus a page-2 row with
        // worse BM25 (longer doc) but higher final sparse score (more shared chars + pinned).
        for i in 0..500 {
            write_memory(
                &conn,
                &MemoryInput {
                    owner_type: "session",
                    owner_id: "group:101",
                    scope: "group",
                    kind: "fact",
                    subject: None,
                    content: &format!("zz{i}"),
                    tags: None,
                    source: "fixture",
                    importance: 0.0,
                },
            )
            .unwrap();
        }
        for _ in 0..54 {
            write_memory(
                &conn,
                &MemoryInput {
                    owner_type: "session",
                    owner_id: "group:101",
                    scope: "group",
                    kind: "fact",
                    subject: None,
                    content: "alpha",
                    tags: None,
                    source: "fixture",
                    importance: 0.0,
                },
            )
            .unwrap();
        }
        for _ in 0..6 {
            write_memory(
                &conn,
                &MemoryInput {
                    owner_type: "session",
                    owner_id: "group:101",
                    scope: "group",
                    kind: "fact",
                    subject: None,
                    content: "bravo delta",
                    tags: None,
                    source: "fixture",
                    importance: 0.0,
                },
            )
            .unwrap();
        }
        let filler = " pad".repeat(35);
        let page2_high_id = write_memory(
            &conn,
            &MemoryInput {
                owner_type: "session",
                owner_id: "group:101",
                scope: "group",
                kind: "fact",
                subject: None,
                content: &format!("alpha bravo charl delta echoo{filler}"),
                tags: None,
                source: "fixture",
                importance: 1.0,
            },
        )
        .unwrap();
        conn.execute(
            "UPDATE memory SET pinned = 1 WHERE id = ?1",
            [page2_high_id],
        )
        .unwrap();
        conn.execute("UPDATE memory SET created_at = 0", [])
            .unwrap();

        (conn, page2_high_id)
    }

    #[test]
    fn split_recall_rejects_a_different_reader_or_lost_owner_authority() {
        let store = MemoryStore::open_prepared(
            Connection::open_in_memory().unwrap(),
            Some("private:9".into()),
        )
        .unwrap();
        let source = store.for_reader("private:9");
        source
            .write(&NewMemory {
                owner_type: "session",
                scope: None,
                kind: "fact",
                subject: None,
                content: "retained membership",
                tags: None,
                source: "fixture",
                importance: 0.9,
            })
            .unwrap();
        let cfg = RecallConfig::default();
        let snapshot = prepare_sparse_snapshot(&source, "membership", 5, &[], &cfg, true).unwrap();
        assert_eq!(snapshot.fallback.len(), 1);
        let query = synthetic_unit_vector(0.0, 1)
            .into_iter()
            .flat_map(f32::to_ne_bytes)
            .collect::<Vec<_>>();
        let fingerprint = MULTILINGUAL_E5_SMALL.fingerprint();
        let complete = |reader: &Reader<'_>| {
            complete_hybrid_from_snapshot(reader, &snapshot, &query, &fingerprint, 5, &cfg).unwrap()
        };
        assert_eq!(complete(&source).unwrap().len(), 1);
        for other in [
            store.for_reader("group:7"),
            reader_for(store.conn(), "private:9", false),
        ] {
            assert!(matches!(
                complete(&other),
                Err(DenseFallbackReason::SnapshotChanged)
            ));
        }
    }

    #[test]
    fn wake_fusion_page_interruption_preserves_ready_sparse_order_and_provenance() {
        use std::time::{Duration, Instant};
        let (conn, high) = two_sparse_pages();
        conn.execute(
            "INSERT INTO memory_provenance(memory_id,message_id) SELECT id,'source-'||id FROM memory",
            [],
        ).unwrap();
        let store = MemoryStore::open_prepared(conn, None).unwrap();
        let reader = store.for_reader("group:101");
        let query = "alpha bravo charl delta echoo";
        let config = RecallConfig {
            reference_now_ms: Some(0),
            ..Default::default()
        };
        let deadline = Instant::now() + Duration::from_secs(1);
        let ordinary =
            prepare_sparse_snapshot_within(&reader, query, 5, &[], &config, false, Some(deadline))
                .unwrap();
        let delivered = |s: &SparseSnapshot| {
            s.fallback
                .iter()
                .map(|h| (h.id, h.message_id.clone()))
                .collect::<Vec<_>>()
        };
        let expected = delivered(&ordinary);
        assert_eq!(expected.len(), 5);
        assert!(expected
            .iter()
            .all(|(id, source)| *id != high && source.is_some()));
        let fingerprint = MULTILINGUAL_E5_SMALL.fingerprint();
        let bytes = synthetic_unit_vector(0.0, 1)
            .into_iter()
            .flat_map(f32::to_ne_bytes)
            .collect::<Vec<_>>();
        reader
            .conn
            .execute(
                "INSERT INTO memory_embedding_cache(memory_id,model,embedding) VALUES(?1,?2,?3)",
                rusqlite::params![high, fingerprint.as_slice(), bytes],
            )
            .unwrap();
        INTERRUPT_FUSION_PAGE.set(true);
        let result =
            prepare_sparse_snapshot_within(&reader, query, 5, &[], &config, true, Some(deadline));
        let snap = result.expect("a fusion-only page discarded an already available sparse result");
        assert_eq!(delivered(&snap), expected);
        assert!(
            INTERRUPT_FUSION_PAGE.get(),
            "a busy dense path must not request the extra page"
        );
        let finish = || {
            complete_hybrid_from_snapshot_within(
                &reader,
                &snap,
                &bytes,
                &fingerprint,
                5,
                &config,
                Some(deadline),
            )
            .unwrap()
        };
        assert!(matches!(
            finish(),
            Err(DenseFallbackReason::DeadlineExceeded)
        ));
        assert!(
            !INTERRUPT_FUSION_PAGE.get(),
            "the second page must actually run after dense admission"
        );
        assert_eq!(delivered(&snap), expected);
        let full = finish().unwrap();
        assert_eq!(
            full.first().map(|h| h.id),
            Some(high),
            "the healthy candidate must retain the deeper match"
        );
    }

    #[test]
    fn two_tier_dense_gating_preserves_sparse_page_depth_and_order_on_fallback() {
        let (conn, page2_high_id) = two_sparse_pages();
        let store = MemoryStore::from_connection(conn, None);
        let reader = store.for_reader("group:101");
        let query = "alpha bravo charl delta echoo";
        let cfg = RecallConfig {
            reference_now_ms: Some(0),
            ..RecallConfig::default()
        };

        let sparse_absent =
            super::recall_with_config(&reader, query, None, None, 5, &[], &cfg).unwrap();
        let sparse_absent_ids: Vec<i64> = sparse_absent.iter().map(|h| h.id).collect();
        assert_eq!(sparse_absent_ids.len(), 5);
        assert!(
            !sparse_absent_ids.contains(&page2_high_id),
            "fixture precondition: dense-absent recall stops after page 1"
        );
        let deep_sparse = super::sparse_recall(&reader, query, "", 20).unwrap();
        assert_eq!(
            deep_sparse.first().map(|h| h.id),
            Some(page2_high_id),
            "fixture precondition: depth-20 sparse scan reaches page-2 highest scorer"
        );

        // Add bunched uncorroborated dense distractors that fail dense-only gating.
        let v_a = exact_unit_vector(&[60.0, 20.0, 8.0, 4.0, 4.0], 1);
        let v_b = exact_unit_vector(&[60.0, 20.0, 8.0, 4.0, 4.0], 10);
        for (idx, vec) in [v_a, v_b].iter().enumerate() {
            let id = write_memory(
                reader.conn,
                &MemoryInput {
                    owner_type: "session",
                    owner_id: "group:101",
                    scope: "group",
                    kind: "fact",
                    subject: None,
                    content: &format!("天文望远镜日志{idx}"),
                    tags: None,
                    source: "fixture",
                    importance: 0.5,
                },
            )
            .unwrap();
            let bytes: Vec<u8> = vec.iter().flat_map(|v| v.to_ne_bytes()).collect();
            reader
                .conn
                .execute(
                    "INSERT INTO memory_embedding_cache(memory_id, model, embedding) VALUES(?1, ?2, ?3)",
                    rusqlite::params![id, crate::MULTILINGUAL_E5_SMALL.fingerprint(), bytes],
                )
                .unwrap();
        }
        let probe =
            crate::DenseProbe::new(&crate::MULTILINGUAL_E5_SMALL, synthetic_unit_vector(0.0, 1))
                .unwrap();
        let dense_rejected =
            super::recall_with_config(&reader, query, None, Some(&probe), 5, &[], &cfg).unwrap();
        assert_eq!(
            dense_rejected.iter().map(|h| h.id).collect::<Vec<_>>(),
            sparse_absent_ids,
            "rejected dense candidates must preserve exact sparse-only page depth and order"
        );
    }

    #[test]
    fn two_tier_dense_gating_zero_weights_invalid_config_and_legacy_json() {
        let store = MemoryStore::open_prepared(
            Connection::open_in_memory().unwrap(),
            Some("private:7001".to_string()),
        )
        .unwrap();
        let reader = store.for_reader("private:7001");
        let sparse_id = insert_cached_memory(
            &reader,
            "m-sparse",
            "咖啡烘焙笔记",
            10,
            &synthetic_unit_vector(1.0, 5),
        );
        let dense_id = insert_cached_memory(
            &reader,
            "m-dense",
            "天文望远镜观测日志",
            11,
            &exact_unit_vector(&[60.0, 20.0, 8.0, 4.0, 4.0], 1),
        );
        let probe =
            crate::DenseProbe::new(&crate::MULTILINGUAL_E5_SMALL, synthetic_unit_vector(0.0, 1))
                .unwrap();

        // Zero dense weight grants no dense results.
        let zero_dense = RecallConfig {
            dense_weight: 0.0,
            ..RecallConfig::default()
        };
        let zd_hits = super::recall_with_config(
            &reader,
            "海洋生态珊瑚研究",
            None,
            Some(&probe),
            5,
            &[],
            &zero_dense,
        )
        .unwrap();
        assert!(
            zd_hits.is_empty(),
            "zero dense_weight must grant no dense hits"
        );

        // Zero sparse weight grants no sparse results, while dense-only still works.
        let zero_sparse = RecallConfig {
            sparse_weight: 0.0,
            dense_only_max_distance: 0.10,
            dense_only_min_gap: 0.02,
            ..RecallConfig::default()
        };
        let zs_hits = super::recall_with_config(
            &reader,
            "咖啡烘焙笔记",
            None,
            Some(&probe),
            5,
            &[],
            &zero_sparse,
        )
        .unwrap();
        assert_eq!(
            zs_hits.iter().map(|h| h.id).collect::<Vec<_>>(),
            vec![dense_id],
            "zero sparse_weight must exclude sparse hits and evaluate dense-only cleanly"
        );

        // Both weights zero returns empty.
        let both_zero = RecallConfig {
            sparse_weight: 0.0,
            dense_weight: 0.0,
            ..RecallConfig::default()
        };
        assert!(super::recall_with_config(
            &reader,
            "咖啡烘焙笔记",
            None,
            Some(&probe),
            5,
            &[],
            &both_zero,
        )
        .unwrap()
        .is_empty());

        // Malformed / non-positive / non-finite gate parameters fail closed rather than relaxing.
        for bad in [
            RecallConfig {
                dense_only_min_gap: 0.0,
                ..RecallConfig::default()
            },
            RecallConfig {
                dense_only_min_gap: -0.01,
                ..RecallConfig::default()
            },
            RecallConfig {
                dense_only_min_gap: f64::NAN,
                ..RecallConfig::default()
            },
            RecallConfig {
                dense_only_max_distance: -0.01,
                ..RecallConfig::default()
            },
            RecallConfig {
                dense_only_max_distance: f64::INFINITY,
                ..RecallConfig::default()
            },
            RecallConfig {
                max_distance: f64::NAN,
                ..RecallConfig::default()
            },
            RecallConfig {
                rank_offset: -1.0,
                ..RecallConfig::default()
            },
        ] {
            let dense_only = super::recall_with_config(
                &reader,
                "海洋生态珊瑚研究",
                None,
                Some(&probe),
                5,
                &[],
                &bad,
            )
            .unwrap();
            assert!(
                dense_only.is_empty(),
                "invalid RecallConfig must fail closed on dense-only recall: {bad:?}"
            );
            let sparse_fallback = super::recall_with_config(
                &reader,
                "咖啡烘焙笔记",
                None,
                Some(&probe),
                5,
                &[],
                &bad,
            )
            .unwrap();
            assert_eq!(
                sparse_fallback.iter().map(|h| h.id).collect::<Vec<_>>(),
                vec![sparse_id],
                "invalid dense gate config must still preserve sparse fallback: {bad:?}"
            );
        }

        // Legacy RecallConfig JSON without denseOnly* fields keeps strict 0.18 defaults.
        let legacy_json = r#"{
            "maxDistance": 0.18,
            "rankOffset": 60.0,
            "minSharedChars": 4,
            "longTermChars": 6,
            "fusionDepth": 20,
            "maxItems": 5,
            "sparseSharedWeight": 0.5,
            "sparseBm25Weight": 0.5,
            "sparsePinnedBoost": 0.02,
            "sparseImportanceBoost": 0.015,
            "sparseRecencyBoost": 0.01,
            "sparseHitsBoost": 0.005
        }"#;
        let parsed: RecallConfig = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(
            parsed.dense_only_max_distance,
            crate::MULTILINGUAL_E5_SMALL.max_distance
        );
        assert_eq!(
            parsed.dense_only_min_gap,
            crate::MULTILINGUAL_E5_SMALL.max_distance
        );

        // A sparse read error must propagate and never infer "no overlap" to admit dense-only hits.
        let valid_dense_only = RecallConfig {
            dense_only_max_distance: 0.10,
            dense_only_min_gap: 0.02,
            ..RecallConfig::default()
        };
        reader.conn.execute_batch("DROP TABLE memory_fts").unwrap();
        assert!(
            super::recall_with_config(
                &reader,
                "海洋生态珊瑚研究",
                None,
                Some(&probe),
                5,
                &[],
                &valid_dense_only,
            )
            .is_err(),
            "sparse read error must fail closed without inferring no-overlap dense admission"
        );
    }

    #[test]
    fn two_tier_dense_gating_review_red_fusion_depth_le_limit_and_disjoint_admit_or_reject() {
        let probe =
            crate::DenseProbe::new(&crate::MULTILINGUAL_E5_SMALL, synthetic_unit_vector(0.0, 1))
                .unwrap();
        let v_0625 = exact_unit_vector(&[60.0, 20.0, 8.0, 4.0, 4.0], 1);
        let v_1250 = exact_unit_vector(&[56.0, 30.0, 6.0, 4.0, 2.0, 2.0], 20);

        // 1) Mixed pool with fusion_depth (2) <= max_items/limit (5):
        // sparse_only + corroborated (d=0.125) + closer uncorroborated dense leader (d=0.0625).
        // Corroboration MUST NOT be lost when fusion_depth <= limit.
        let store = MemoryStore::open_prepared(
            Connection::open_in_memory().unwrap(),
            Some("private:7001".to_string()),
        )
        .unwrap();
        let reader = store.for_reader("private:7001");
        let sparse_only_id = insert_cached_memory(
            &reader,
            "m-fd-sparse",
            "咖啡烘焙笔记",
            10,
            &synthetic_unit_vector(1.0, 5),
        );
        let corroborated_id =
            insert_cached_memory(&reader, "m-fd-corr", "咖啡烘焙记录", 11, &v_1250);
        let uncorroborated_id = insert_cached_memory(
            &reader,
            "m-fd-dense-only",
            "天文望远镜观测日志",
            12,
            &v_0625,
        );
        let small_depth_cfg = RecallConfig {
            fusion_depth: 2,
            max_items: 5,
            dense_only_max_distance: 0.10,
            dense_only_min_gap: 0.02,
            ..RecallConfig::default()
        };
        let mixed_hits = super::recall_with_config(
            &reader,
            "咖啡烘焙笔记",
            None,
            Some(&probe),
            5,
            &[],
            &small_depth_cfg,
        )
        .unwrap();
        assert_eq!(
            mixed_hits.iter().map(|h| h.id).collect::<Vec<_>>(),
            vec![corroborated_id, sparse_only_id],
            "fusion_depth <= limit must retain sparse corroboration and exclude closer uncorroborated dense leader ({uncorroborated_id})"
        );

        // 2) Non-empty disjoint sparse + genuinely admitted rank-1 dense-only vs rejected fallback.
        let disjoint_store = MemoryStore::open_prepared(
            Connection::open_in_memory().unwrap(),
            Some("private:7001".to_string()),
        )
        .unwrap();
        let d_reader = disjoint_store.for_reader("private:7001");
        let d_sparse = insert_cached_memory(
            &d_reader,
            "m-disj-sparse",
            "咖啡烘焙笔记",
            10,
            &synthetic_unit_vector(1.0, 5),
        );
        let d_leader = insert_cached_memory(&d_reader, "m-disj-lead", "天文观测甲", 11, &v_0625);
        let _d_runner = insert_cached_memory(&d_reader, "m-disj-run", "天文观测乙", 12, &v_1250);

        let admit_cfg = RecallConfig {
            dense_only_max_distance: 0.10,
            dense_only_min_gap: 0.05,
            ..RecallConfig::default()
        };
        let admitted = super::recall_with_config(
            &d_reader,
            "咖啡烘焙笔记",
            None,
            Some(&probe),
            5,
            &[],
            &admit_cfg,
        )
        .unwrap();
        assert_eq!(
            admitted.iter().map(|h| h.id).collect::<Vec<_>>(),
            vec![d_sparse, d_leader],
            "genuinely admitted rank-1 dense candidate must combine with non-empty disjoint sparse hits without admitting runner-up"
        );

        let reject_cfg = RecallConfig {
            dense_only_max_distance: 0.10,
            dense_only_min_gap: 0.10,
            ..RecallConfig::default()
        };
        let rejected = super::recall_with_config(
            &d_reader,
            "咖啡烘焙笔记",
            None,
            Some(&probe),
            5,
            &[],
            &reject_cfg,
        )
        .unwrap();
        let sparse_only =
            super::recall_with_config(&d_reader, "咖啡烘焙笔记", None, None, 5, &[], &reject_cfg)
                .unwrap();
        assert_eq!(
            rejected.iter().map(|h| h.id).collect::<Vec<_>>(),
            sparse_only.iter().map(|h| h.id).collect::<Vec<_>>(),
            "rejected dense-only with non-empty disjoint sparse hits must match sparse-only fallback"
        );
    }

    #[test]
    fn risk601_corroborated_overlap_preserves_all_sparse_candidates_up_to_limit() {
        let store = MemoryStore::open_prepared(
            Connection::open_in_memory().unwrap(),
            Some("private:7001".to_string()),
        )
        .unwrap();
        let reader = store.for_reader("private:7001");
        let v_0625 = exact_unit_vector(&[60.0, 20.0, 8.0, 4.0, 4.0], 1);
        let v_orth = synthetic_unit_vector(1.0, 5);

        let mut sparse_ids = Vec::new();
        for (idx, suffix) in ["一", "二", "三", "四", "五"].iter().enumerate() {
            let vec = if idx == 1 { &v_0625 } else { &v_orth };
            sparse_ids.push(insert_cached_memory(
                &reader,
                &format!("m-sp-{idx}"),
                &format!("咖啡烘焙笔记{suffix}"),
                10 + idx as i64,
                vec,
            ));
        }
        let corroborated_id = sparse_ids[1];
        let probe =
            crate::DenseProbe::new(&crate::MULTILINGUAL_E5_SMALL, synthetic_unit_vector(0.0, 1))
                .unwrap();
        let cfg = RecallConfig {
            fusion_depth: 2,
            max_items: 5,
            reference_now_ms: Some(0),
            ..RecallConfig::default()
        };
        let sparse_before: Vec<i64> =
            super::recall_with_config(&reader, "咖啡烘焙笔记", None, None, 5, &[], &cfg)
                .unwrap()
                .into_iter()
                .map(|h| h.id)
                .collect();
        assert_eq!(
            sparse_before, sparse_ids,
            "pre-fusion sparse order must keep corroborated row inside fusion_depth=2"
        );
        let hits =
            super::recall_with_config(&reader, "咖啡烘焙笔记", None, Some(&probe), 5, &[], &cfg)
                .unwrap();
        let ids: Vec<i64> = hits.iter().map(|h| h.id).collect();
        assert_eq!(
            ids.len(),
            5,
            "corroborated overlap with fusion_depth=2 and limit=5 must preserve all 5 sparse hits, got {ids:?}"
        );
        assert_eq!(
            ids[0], corroborated_id,
            "corroborated sparse candidate must rank first"
        );
        for id in sparse_ids {
            assert!(ids.contains(&id), "missing sparse hit {id} in {ids:?}");
        }
    }

    #[test]
    fn w2_invalid_dense_only_settings_fail_closed_on_overlap_disjoint_and_disabled_channels() {
        let store = MemoryStore::open_prepared(
            Connection::open_in_memory().unwrap(),
            Some("private:7001".to_string()),
        )
        .unwrap();
        let reader = store.for_reader("private:7001");
        let v_0625 = exact_unit_vector(&[60.0, 20.0, 8.0, 4.0, 4.0], 1);
        let v_orth = synthetic_unit_vector(1.0, 5);

        let first_sparse = insert_cached_memory(&reader, "m-inv-1", "咖啡烘焙笔记甲", 10, &v_orth);
        let second_corroborated =
            insert_cached_memory(&reader, "m-inv-2", "咖啡烘焙笔记乙", 11, &v_0625);
        let _disjoint_dense =
            insert_cached_memory(&reader, "m-inv-3", "远古地质化石记录", 12, &v_0625);

        let probe =
            crate::DenseProbe::new(&crate::MULTILINGUAL_E5_SMALL, synthetic_unit_vector(0.0, 1))
                .unwrap();

        let valid_cfg = RecallConfig {
            reference_now_ms: Some(0),
            ..RecallConfig::default()
        };
        let baseline_sparse: Vec<i64> =
            super::recall_with_config(&reader, "咖啡烘焙笔记", None, None, 5, &[], &valid_cfg)
                .unwrap()
                .into_iter()
                .map(|h| h.id)
                .collect();
        assert_eq!(baseline_sparse, vec![first_sparse, second_corroborated]);

        for bad in [
            RecallConfig {
                dense_only_min_gap: f64::NAN,
                reference_now_ms: Some(0),
                ..RecallConfig::default()
            },
            RecallConfig {
                dense_only_min_gap: 0.0,
                reference_now_ms: Some(0),
                ..RecallConfig::default()
            },
            RecallConfig {
                dense_only_max_distance: -0.01,
                reference_now_ms: Some(0),
                ..RecallConfig::default()
            },
            RecallConfig {
                dense_only_max_distance: f64::INFINITY,
                reference_now_ms: Some(0),
                ..RecallConfig::default()
            },
        ] {
            // Overlap query: invalid dense_only_* must disable dense RRF reranking and preserve sparse order.
            let overlap_hits: Vec<i64> = super::recall_with_config(
                &reader,
                "咖啡烘焙笔记",
                None,
                Some(&probe),
                5,
                &[],
                &bad,
            )
            .unwrap()
            .into_iter()
            .map(|h| h.id)
            .collect();
            assert_eq!(
                overlap_hits, baseline_sparse,
                "invalid dense-only config must not rerank corroborated sparse hits: {bad:?}"
            );

            // Disjoint query: must return empty instead of dense-only.
            let disjoint_hits = super::recall_with_config(
                &reader,
                "海洋生态珊瑚研究",
                None,
                Some(&probe),
                5,
                &[],
                &bad,
            )
            .unwrap();
            assert!(disjoint_hits.is_empty());

            // Disabled sparse channel + invalid dense-only config: must return empty.
            let disabled_sparse = RecallConfig {
                sparse_weight: 0.0,
                ..bad
            };
            assert!(super::recall_with_config(
                &reader,
                "咖啡烘焙笔记",
                None,
                Some(&probe),
                5,
                &[],
                &disabled_sparse,
            )
            .unwrap()
            .is_empty());
        }
    }

    #[test]
    fn has_qualifying_sparse_terms_matches_recall_term_spans() {
        assert!(!super::has_qualifying_sparse_terms(""));
        assert!(!super::has_qualifying_sparse_terms("   \t\n  "));
        assert!(!super::has_qualifying_sparse_terms("。。。！？，"));
        assert!(!super::has_qualifying_sparse_terms("你好 谢谢 请问"));
        assert!(super::has_qualifying_sparse_terms("咖啡烘焙"));
        assert!(super::has_qualifying_sparse_terms("rust benchmark"));
    }

    #[test]
    fn r6_sql_deadline_never_loses_an_outer_guard_to_a_second_registration() {
        let conn = Connection::open_in_memory().unwrap();
        let other = Connection::open_in_memory().unwrap();
        let end = std::time::Instant::now() + std::time::Duration::from_millis(100);
        let outer = SqlDeadlineGuard::arm(&conn, end).unwrap();
        assert!(
            SqlDeadlineGuard::arm(&conn, end).is_err(),
            "replacing a live hook disarms its owner"
        );
        let inner = SqlDeadlineGuard::arm(&other, end).unwrap();
        assert!(!inner.finish());
        let err = conn.query_row(
            "WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n<50*1000*1000) SELECT max(n) FROM seq",
            [], |r| r.get::<_, i64>(0),
        ).unwrap_err();
        assert_eq!(
            err.sqlite_error_code(),
            Some(rusqlite::ErrorCode::OperationInterrupted)
        );
        assert!(outer.finish());
        let fresh = std::time::Instant::now() + std::time::Duration::from_secs(1);
        assert!(
            run_sql_within(&conn, fresh, || conn.execute_batch("SELECT 1"))
                .unwrap()
                .is_ok()
        );
    }

    #[test]
    fn sql_deadline_guard_interrupts_subsequent_statements_after_expiry_and_within_aborts() {
        let conn = fts_fixture("咖啡烘焙实验记录");
        let expired = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_millis(5))
            .unwrap();
        let reader = reader_for(&conn, "group:101", false);
        assert!(matches!(
            super::prepare_sparse_snapshot_within(
                &reader,
                "咖啡烘焙",
                5,
                &[],
                &RecallConfig::default(),
                false,
                Some(expired),
            ),
            Err(rusqlite::Error::SqliteFailure(e, _))
                if e.code == rusqlite::ErrorCode::OperationInterrupted
        ));
        assert!(matches!(
            super::index_hint_within(&reader, &[], 8, 0, Some(expired)),
            Err(rusqlite::Error::SqliteFailure(e, _))
                if e.code == rusqlite::ErrorCode::OperationInterrupted
        ));

        // SQLite must interrupt the later VM itself, not just reject its result on return.
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(15);
        let mut stmt2_result: Option<rusqlite::Result<i64>> = None;
        let err = super::run_sql_within(&conn, deadline, || {
            conn.query_row("SELECT COUNT(*) FROM memory", [], |r| r.get::<_, i64>(0))
                .unwrap();
            let res: rusqlite::Result<i64> = conn.query_row(
                "WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM cnt WHERE x < 50 * 1000 * 1000) SELECT COUNT(*) FROM cnt",
                [],
                |r| r.get(0),
            );
            stmt2_result = Some(res);
        });
        assert!(err.is_err());
        assert!(
            matches!(
                stmt2_result,
                Some(Err(rusqlite::Error::SqliteFailure(ref e, _)))
                    if e.code == rusqlite::ErrorCode::OperationInterrupted
            ),
            "second long-running statement must itself be interrupted by SQLite, got: {stmt2_result:?}"
        );
    }

    #[test]
    fn r5_03_hybrid_provenance_interrupts_second_read_and_retires_statement() {
        let store =
            MemoryStore::open_prepared(Connection::open_in_memory().unwrap(), None).unwrap();
        let reader = store.for_reader("group:101");
        let vector = synthetic_unit_vector(0.0, 1);
        let bytes: Vec<u8> = vector.iter().flat_map(|v| v.to_ne_bytes()).collect();
        let fp = MULTILINGUAL_E5_SMALL.fingerprint();
        let cfg = RecallConfig {
            reference_now_ms: Some(0),
            ..RecallConfig::default()
        };
        for (i, suffix) in ["甲", "乙", "丙"].iter().enumerate() {
            insert_cached_memory(
                &reader,
                &format!("ref-{i}"),
                &format!("手冲水温 {suffix}"),
                i as i64,
                &vector,
            );
        }
        let ids = |hits: &[Hit]| hits.iter().map(|hit| hit.id).collect::<Vec<_>>();
        let sparse = recall_with_config(&reader, "手冲水温", None, None, 5, &[], &cfg).unwrap();
        let snap = prepare_sparse_snapshot(&reader, "手冲水温", 5, &[], &cfg, true).unwrap();
        assert_eq!(ids(&snap.fallback), ids(&sparse));
        let run = |deadline| {
            complete_hybrid_from_snapshot_within(&reader, &snap, &bytes, &fp, 5, &cfg, deadline)
                .unwrap()
        };
        let control = run(None).unwrap();
        assert_eq!(control.len(), 3);
        assert!(control.iter().all(|h| h.message_id.is_some()));
        // Only the second row performs an expensive query. The observer sits after the
        // actual statement, so an early timeout or a sleeping hook cannot satisfy this test.
        let conn = store.conn();
        conn.execute_batch(&format!(
            "CREATE TEMP VIEW memory_provenance AS
             SELECT memory_id, attributed_to, CASE WHEN memory_id={} THEN
             (WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n < 50*1000*1000)
              SELECT CAST(max(n) AS TEXT) FROM seq) ELSE message_id END AS message_id
             FROM main.memory_provenance", control[1].id
        )).unwrap();
        TEST_PROVENANCE.with(|slot| *slot.borrow_mut() = Some(Vec::new()));
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(80);
        let result = run(Some(deadline));
        let observed = TEST_PROVENANCE.with(|slot| slot.take().unwrap());
        assert!(matches!(result, Err(DenseFallbackReason::DeadlineExceeded)));
        assert_eq!(
            observed,
            [
                (control[0].id, None),
                (
                    control[1].id,
                    Some(rusqlite::ErrorCode::OperationInterrupted)
                ),
            ]
        );
        assert_eq!(ids(&snap.fallback), ids(&sparse));
        assert!(conn.is_autocommit());
        conn.execute_batch("DROP VIEW temp.memory_provenance")
            .unwrap();
        assert_eq!(ids(&run(None).unwrap()), ids(&control));
    }
}
