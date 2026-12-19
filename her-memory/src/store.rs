//! Reader-bound access to the memory database. ACL scope, the private rule and owner authority are
//! applied here; callers name a conversation, never an `is_owner` flag.
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;

use super::{Hit, MemoryInput, Provenance, UpsertOutcome};

#[path = "coverage.rs"]
pub(super) mod coverage;

pub struct MemoryStore {
    conn: Connection,
    owner: Option<String>,
    has_provenance: bool,
    _guard: Option<Box<dyn std::any::Any + Send>>,
}

/// One conversation's view: search, write, forget and index see only what it may read.
pub struct Reader<'a> {
    pub(super) conn: &'a Connection,
    pub(super) key: String,
    pub(super) is_owner: bool,
    pub(super) has_provenance: bool,
}

/// ACL and archive administration, for callers that authorized first.
pub struct Admin<'a> {
    conn: &'a Connection,
    has_provenance: bool,
    owner: Option<&'a str>,
}

/// An impression card header (`impression_cards` table).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImpressionCard {
    pub id: i64,
    pub person_id: String,
    pub scope: String,
    pub active_version: Option<i64>,
    pub pending_version: Option<i64>,
    pub updated_at: i64,
}

/// One immutable version of an impression card (`impression_card_versions` table).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImpressionCardVersion {
    pub id: i64,
    pub card_id: i64,
    pub version: i64,
    pub summary: String,
    pub provenance: String,
    pub status: String,
    pub created_at: i64,
    pub source_run: Option<String>,
}

/// One verbatim evidence quote linked to an impression card version (`impression_card_evidence` table).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImpressionCardEvidence {
    pub id: i64,
    pub card_version_id: i64,
    pub conversation: String,
    pub scope: String,
    pub message_seq: Option<i64>,
    pub quote: String,
    pub owner_fact: bool,
    pub superseded_by: Option<i64>,
    pub created_at: i64,
}

/// An active impression card version paired with its evidence rows, returned only when every
/// evidence row is visible to the reader.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VisibleCard {
    pub card: ImpressionCard,
    pub version: ImpressionCardVersion,
    pub evidence: Vec<ImpressionCardEvidence>,
}

/// Evidence row specification for creating a new card version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardEvidenceInput {
    pub conversation: String,
    pub scope: String,
    pub message_seq: Option<i64>,
    pub quote: String,
    pub owner_fact: bool,
}

/// Input for writing or clearing one impression card inside a digest transaction.
#[derive(Debug, Clone)]
pub struct DigestCardWrite<'a> {
    pub person_id: &'a str,
    pub scope: &'a str,
    pub summary: &'a str,
    pub provenance: &'a str,
    pub pending: bool,
    pub source_run: Option<&'a str>,
    pub evidence: &'a [CardEvidenceInput],
    pub superseded_evidence_ids: &'a [i64],
    pub clear_active: bool,
}

/// Neutral affinity baseline (`50` on `0..=100`).
pub const DEFAULT_AFFINITY_SCORE: i32 = 50;
pub const AFFINITY_MIN_SCORE: i32 = 0;
pub const AFFINITY_MAX_SCORE: i32 = 100;
pub const AFFINITY_DELTA_CLAMP: i32 = 5;
pub const AFFINITY_24H_WINDOW_MS: i64 = 86_400_000;
pub const AFFINITY_24H_MAX_ABS_DELTA: i32 = 15;
pub const AFFINITY_DECAY_PERIOD_MS: i64 = 7 * 86_400_000;

/// Map a `0..=100` affinity score to one of the five canonical Chinese relationship bands.
pub fn affinity_band(score: i32) -> &'static str {
    match score.clamp(AFFINITY_MIN_SCORE, AFFINITY_MAX_SCORE) {
        0..=19 => "疏离",
        20..=39 => "冷淡",
        40..=59 => "普通",
        60..=79 => "亲近",
        _ => "非常亲近",
    }
}

/// Conversation-scoped per-person affinity row (`person_affinity` table).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersonAffinity {
    pub person_id: String,
    pub canonical_scope: String,
    pub score: i32,
    pub band: String,
    pub pinned: bool,
    pub version: i64,
    pub updated_at: i64,
    pub last_interaction_at: i64,
    pub last_decay_at: i64,
}

/// Console projection of a person's affinity in one scope.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AffinityView {
    pub score: i32,
    pub band: String,
    pub pinned: bool,
    pub version: i64,
    pub updated_at: i64,
}

impl AffinityView {
    pub fn default_neutral() -> Self {
        Self {
            score: DEFAULT_AFFINITY_SCORE,
            band: affinity_band(DEFAULT_AFFINITY_SCORE).to_string(),
            pinned: false,
            version: 0,
            updated_at: 0,
        }
    }
}

/// Reason an automated affinity delta was discarded without mutating `person_affinity`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AffinityRejectReason {
    ScopeRevokingOrGenerationMismatch,
    Pinned,
    VersionMismatch,
    DuplicateInteraction,
    DailyCapReached,
}

/// Outcome of `MemoryStore::apply_automated_affinity_update`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AffinityUpdateOutcome {
    Applied(PersonAffinity),
    Rejected(AffinityRejectReason),
}

/// Administrator console mutation for one `(person_id, canonical_scope)` affinity row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AffinityAdminAction {
    Set(i32),
    Pin(bool),
    Reset,
}

/// Optimistic concurrency conflict returned when `expected_version` does not match the current row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AffinityAdminConflict {
    pub current_version: i64,
}

/// Console summary row for `GET /api/memory/people`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersonCardSummary {
    pub person_id: String,
    pub scope: String,
    pub active_version: Option<i64>,
    pub pending_version: Option<i64>,
    pub active_count: i64,
    pub pending_count: i64,
    pub version_count: i64,
    pub summary: Option<String>,
    pub provenance: Option<String>,
    pub updated_at: i64,
    pub affinity: AffinityView,
}

/// A single version paired with all of its evidence rows for console history inspection.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CardVersionWithEvidence {
    pub version: ImpressionCardVersion,
    pub evidence: Vec<ImpressionCardEvidence>,
}

/// Full read-only person card detail for `GET /api/memory/person`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersonCardDetail {
    pub card: ImpressionCard,
    pub active: Option<CardVersionWithEvidence>,
    pub pending: Option<CardVersionWithEvidence>,
    pub versions: Vec<CardVersionWithEvidence>,
    pub affinity: AffinityView,
}

/// Source link attached to a dated event (conversation + optional message sequence/id/quote).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventSourceLink {
    pub conversation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_seq: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<String>,
}

/// A dated shared-history event (`dated_events` table). `occurred_at` is strictly separate
/// from `saved_at`, and dated events never decay or expire.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DatedEvent {
    pub id: i64,
    pub conversation: String,
    pub scope: String,
    pub occurred_at: String,
    pub saved_at: i64,
    pub participants: Vec<String>,
    pub summary: String,
    pub sources: Vec<EventSourceLink>,
    pub provenance: String,
    pub source_kind: String,
    pub superseded_by: Option<i64>,
    pub created_at: i64,
}

/// Input specification for recording a dated event in the reader's conversation.
#[derive(Debug, Clone)]
pub struct NewDatedEvent<'a> {
    pub occurred_at: &'a str,
    pub saved_at: Option<i64>,
    pub participants: &'a [String],
    pub summary: &'a str,
    pub sources: &'a [EventSourceLink],
    pub provenance: &'a str,
    pub source_kind: &'a str,
}

/// Active memory entry summary returned to digest write-path hygiene for Fact preservation
/// and stale-Inference supersession checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveMemoryRecord {
    pub id: i64,
    pub kind: String,
    pub subject: Option<String>,
    pub content: String,
    pub is_fact: bool,
}

/// Request to archive/supersede an existing non-Fact memory inside a digest transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DigestMemorySupersession {
    pub old_memory_id: i64,
    pub replacement_memory_index: Option<usize>,
}

/// A memory a conversation writes; its owner is always the reader's conversation.
pub struct NewMemory<'a> {
    pub owner_type: &'a str,
    /// `None`: `private` for a private conversation, otherwise `group`.
    pub scope: Option<&'a str>,
    pub kind: &'a str,
    pub subject: Option<&'a str>,
    pub content: &'a str,
    pub tags: Option<&'a str>,
    pub source: &'a str,
    pub importance: f64,
}

/// A verbatim incoming message resolved by the bridge in the reader's own conversation.
pub struct VerifiedMessage<'a> {
    pub id: &'a str,
    pub text: &'a str,
    pub author_id: &'a str,
    pub position: (i64, i64),
}

/// Digest progress of one conversation in one sequence space.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DigestCursor {
    /// Last consumed sequence; 0 before the first digest.
    pub through: i64,
    /// When a digest last moved the cursor (ms); 0 never.
    pub digested_at: i64,
    /// Creation time (ms) of the last HER harness reply a digest consumed; 0 none yet.
    pub replies_ms: i64,
    /// Event sequence of that reply (ties of one millisecond); 0 none yet.
    pub replies_seq: i64,
    /// When the last model call or answer failed (ms); 0 when the last attempt succeeded.
    pub failed_at: i64,
}

/// Error returned by `Reader::forget`; both stages execute inside a single atomic transaction.
#[derive(Debug)]
pub enum ForgetError {
    /// The visibility check could not be read; nothing was deleted.
    Check(rusqlite::Error),
    /// The delete or its index removal failed; the transaction rolled back.
    Delete(rusqlite::Error),
}

/// Keep SQLite's typed failure until the timed reader decides whether to retry.
#[derive(Debug)]
pub enum ReadOnlyOpenError {
    Sqlite(rusqlite::Error),
    Refused(&'static str),
}

impl ReadOnlyOpenError {
    pub fn into_message(self) -> String {
        match self {
            Self::Sqlite(error) => error.to_string(),
            Self::Refused(reason) => reason.to_string(),
        }
    }
}

impl MemoryStore {
    /// Prepare an open connection to the current memory schema version and enable provenance queries.
    pub fn open_prepared(conn: Connection, owner: Option<String>) -> Result<Self, String> {
        Ok(Self {
            conn: super::prepare_connection(conn)?,
            owner,
            has_provenance: true,
            _guard: None,
        })
    }

    /// Wrap a connection already prepared via `prepare_connection_with_timeout`, enabling provenance.
    pub fn from_prepared_connection(conn: Connection, owner: Option<String>) -> Self {
        Self {
            conn,
            owner,
            has_provenance: true,
            _guard: None,
        }
    }

    /// Open a read-only connection to an already-prepared memory database (detecting provenance
    /// support from `memory_provenance` presence without writing or migrating).
    pub fn open_read_only_prepared(
        conn: Connection,
        owner: Option<String>,
    ) -> Result<Self, String> {
        let has_provenance =
            Self::check_source(&conn, None).map_err(ReadOnlyOpenError::into_message)?;
        Ok(Self {
            conn,
            owner,
            has_provenance,
            _guard: None,
        })
    }

    fn check_source(
        conn: &Connection,
        deadline: Option<std::time::Instant>,
    ) -> Result<bool, ReadOnlyOpenError> {
        super::check_sql_deadline(deadline).map_err(ReadOnlyOpenError::Sqlite)?;
        let stored: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .map_err(ReadOnlyOpenError::Sqlite)?;
        if stored > super::SCHEMA_VERSION {
            return Err(ReadOnlyOpenError::Refused(
                "unsupported memory database version",
            ));
        }
        super::check_sql_deadline(deadline).map_err(ReadOnlyOpenError::Sqlite)?;
        conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='memory_provenance')",
                [],
                |r| r.get(0),
            )
            .map_err(ReadOnlyOpenError::Sqlite)
    }

    /// Open a prepared read-only connection without extending the Wake's deadline.
    pub fn open_read_only_within(
        conn: Connection,
        owner: Option<String>,
        deadline: std::time::Instant,
    ) -> Result<Self, ReadOnlyOpenError> {
        let has_provenance = super::run_sql_within(&conn, deadline, || {
            Self::check_source(&conn, Some(deadline))
        })
        .map_err(ReadOnlyOpenError::Refused)??;
        Ok(Self {
            conn,
            owner,
            has_provenance,
            _guard: None,
        })
    }

    /// Bind an initialized connection and the optional owner conversation (probes and tests; no migration runs).
    pub fn from_connection(conn: Connection, owner: Option<String>) -> Self {
        Self {
            conn,
            owner,
            has_provenance: false,
            _guard: None,
        }
    }

    /// Underlying SQLite connection handle for short-lived scoped deadline/diagnostic inspection.
    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    /// Current database incarnation token (detects database replacement/restore across detached phases).
    pub fn incarnation(&self) -> rusqlite::Result<String> {
        super::db_incarnation(&self.conn)
    }

    /// Count delivered recall hits idempotently once per `receipt_id` when incarnation matches.
    pub fn record_hits_idempotent(
        &self,
        receipt_id: &str,
        expected_incarnation: Option<&str>,
        ids: &[i64],
    ) -> rusqlite::Result<bool> {
        super::record_hits_idempotent(&self.conn, receipt_id, expected_incarnation, ids)
    }

    /// Attach an opaque lock/resource guard kept alive for the lifetime of this store handle.
    pub fn with_guard<G: std::any::Any + Send + 'static>(mut self, guard: G) -> Self {
        self._guard = Some(Box::new(guard));
        self
    }

    pub fn has_guard(&self) -> bool {
        self._guard.is_some()
    }

    pub fn for_reader(&self, conversation: &str) -> Reader<'_> {
        Reader {
            conn: &self.conn,
            key: conversation.to_string(),
            is_owner: self.owner.as_deref() == Some(conversation),
            has_provenance: self.has_provenance,
        }
    }

    pub fn admin(&self) -> Admin<'_> {
        Admin {
            conn: &self.conn,
            has_provenance: self.has_provenance,
            owner: self.owner.as_deref(),
        }
    }

    /// Create a resumable batch migrator for this store without altering `PRAGMA user_version`.
    pub fn migrator(&self) -> rusqlite::Result<crate::MemoryMigrator<'_>> {
        crate::MemoryMigrator::new(&self.conn)
    }

    /// Read current migration progress without mutating the database.
    pub fn migration_status(&self) -> rusqlite::Result<crate::MigrationStatus> {
        crate::migrate::status_readonly(&self.conn)
    }

    /// Count one hit (`hits` +1, `last_used_at` updated) for each delivered memory ID.
    pub fn record_hits(&self, ids: &[i64]) -> rusqlite::Result<()> {
        super::record_hits(&self.conn, ids)
    }

    /// Total digest tokens recorded for civil day `day` (`YYYY-MM-DD`).
    pub fn digest_token_usage(&self, day: &str) -> rusqlite::Result<i64> {
        self.conn
            .query_row(
                "SELECT tokens_used FROM digest_token_usage WHERE day=?1",
                [day],
                |r| r.get(0),
            )
            .optional()
            .map(|v| v.unwrap_or(0))
    }

    /// Add `delta` tokens to `digest_token_usage` for civil day `day` and return the updated total.
    pub fn add_digest_token_usage(&self, day: &str, delta: i64) -> rusqlite::Result<i64> {
        let delta = delta.max(0);
        let now = super::now_ms();
        super::atomic(&self.conn, |conn| {
            conn.execute(
                "INSERT INTO digest_token_usage(day, tokens_used, updated_at) VALUES(?1, ?2, ?3)
                 ON CONFLICT(day) DO UPDATE SET
                   tokens_used = digest_token_usage.tokens_used + excluded.tokens_used,
                   updated_at = excluded.updated_at",
                params![day, delta, now],
            )?;
            conn.query_row(
                "SELECT tokens_used FROM digest_token_usage WHERE day=?1",
                [day],
                |r| r.get(0),
            )
        })
    }

    /// Owner correction on an impression card: writes an `owner_fact` version superseding any
    /// matching prior inference entry without deleting history. Subsequent digest rebuilds must
    /// preserve `owner_fact` entries verbatim.
    pub fn correct_card_line(
        &self,
        person_id: &str,
        scope: &str,
        old_line: Option<&str>,
        new_line: &str,
        source_run: Option<&str>,
    ) -> rusqlite::Result<VisibleCard> {
        let new_line = new_line.trim();
        if new_line.is_empty() {
            return Err(rusqlite::Error::InvalidParameterName(
                "correction line cannot be empty".into(),
            ));
        }
        let owner_fallback = self.owner.as_deref();
        super::atomic(&self.conn, |conn| {
            let now = super::now_ms();
            let existing = load_card_header(conn, person_id, scope)?;
            let old_trimmed = old_line.map(str::trim).filter(|s| !s.is_empty());

            let (prev_active, prev_evidence) = match &existing {
                Some(card) if card.active_version.is_some() => {
                    let ver_num = card.active_version.unwrap_or(0);
                    let ver = load_card_version_by_num(conn, card.id, ver_num)?;
                    let ev = match &ver {
                        Some(v) => load_version_evidence(conn, v.id)?,
                        None => Vec::new(),
                    };
                    (ver, ev)
                }
                _ => (None, Vec::new()),
            };

            let mut lines: Vec<String> = prev_active
                .as_ref()
                .map(|v| {
                    v.summary
                        .lines()
                        .map(str::trim)
                        .filter(|l| !l.is_empty())
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();

            let mut replaced = false;
            if let Some(target) = old_trimmed {
                for line in &mut lines {
                    if line == target {
                        *line = new_line.to_string();
                        replaced = true;
                        break;
                    }
                }
                if !replaced {
                    if let Some(line) = lines.iter_mut().find(|l| l.contains(target)) {
                        *line = new_line.to_string();
                        replaced = true;
                    }
                }
            }
            if !replaced && !lines.iter().any(|l| l == new_line) {
                lines.push(new_line.to_string());
            } else {
                // Deduplicate identical lines while preserving order.
                let mut seen = std::collections::HashSet::new();
                lines.retain(|l| seen.insert(l.clone()));
            }
            let summary = lines.join("\n");

            let card_id = match existing {
                Some(ref card) => card.id,
                None => {
                    conn.execute(
                        "INSERT INTO impression_cards(person_id, scope, active_version, pending_version, updated_at)
                         VALUES(?1, ?2, NULL, NULL, ?3)",
                        params![person_id, scope, now],
                    )?;
                    conn.last_insert_rowid()
                }
            };
            let next_version: i64 = conn.query_row(
                "SELECT COALESCE(MAX(version), 0) + 1 FROM impression_card_versions WHERE card_id=?1",
                [card_id],
                |r| r.get(0),
            )?;
            conn.execute(
                "UPDATE impression_card_versions SET status='superseded' WHERE card_id=?1 AND status='active'",
                [card_id],
            )?;
            conn.execute(
                "INSERT INTO impression_card_versions(card_id, version, summary, provenance, status, created_at, source_run)
                 VALUES(?1, ?2, ?3, 'owner_fact', 'active', ?4, ?5)",
                params![card_id, next_version, summary, now, source_run],
            )?;
            let new_version_id = conn.last_insert_rowid();

            let (ev_conv, ev_scope) = if scope.starts_with("private:") {
                (scope.to_string(), "private".to_string())
            } else if scope.starts_with("group:") {
                (scope.to_string(), "group".to_string())
            } else if scope == "private" {
                (
                    owner_fallback.unwrap_or("private:owner").to_string(),
                    "private".to_string(),
                )
            } else {
                (scope.to_string(), "group".to_string())
            };

            let mut superseded_old_ids = Vec::new();
            for ev in &prev_evidence {
                if ev.superseded_by.is_some() {
                    continue;
                }
                let matches_target = old_trimmed.is_some_and(|t| {
                    ev.quote.trim() == t
                        || t.contains(ev.quote.trim())
                        || ev.quote.trim().contains(t)
                });
                if matches_target {
                    superseded_old_ids.push(ev.id);
                    continue;
                }
                conn.execute(
                    "INSERT INTO impression_card_evidence(card_version_id, conversation, scope, message_seq, quote, owner_fact, superseded_by, created_at)
                     VALUES(?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7)",
                    params![
                        new_version_id,
                        ev.conversation,
                        ev.scope,
                        ev.message_seq,
                        ev.quote,
                        i64::from(ev.owner_fact),
                        ev.created_at,
                    ],
                )?;
            }

            conn.execute(
                "INSERT INTO impression_card_evidence(card_version_id, conversation, scope, message_seq, quote, owner_fact, superseded_by, created_at)
                 VALUES(?1, ?2, ?3, NULL, ?4, 1, NULL, ?5)",
                params![new_version_id, ev_conv, ev_scope, new_line, now],
            )?;
            let new_ev_id = conn.last_insert_rowid();

            for old_ev_id in superseded_old_ids {
                conn.execute(
                    "UPDATE impression_card_evidence SET superseded_by=?1 WHERE id=?2",
                    params![new_ev_id, old_ev_id],
                )?;
            }

            conn.execute(
                "UPDATE impression_cards SET active_version=?1, updated_at=?2 WHERE id=?3",
                params![next_version, now, card_id],
            )?;
            super::audit(
                conn,
                "owner",
                "correct-card",
                None,
                Some(&format!("{person_id}@{scope}")),
            )?;

            load_visible_card_for_version(conn, card_id, new_version_id)
        })
    }

    /// List all cards belonging to `scope` (with active & pending versions) for digest verification
    /// and rebuilding.
    pub fn cards_in_scope(&self, scope: &str) -> rusqlite::Result<Vec<PersonCardDetail>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, person_id, scope, active_version, pending_version, updated_at
             FROM impression_cards WHERE scope=?1 ORDER BY person_id ASC",
        )?;
        let cards: Vec<ImpressionCard> = stmt
            .query_map([scope], read_card_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut out = Vec::with_capacity(cards.len());
        for card in cards {
            if let Some(detail) = load_card_detail(&self.conn, card)? {
                out.push(detail);
            }
        }
        Ok(out)
    }

    /// Read (and register if absent) the active admission generation for `canonical_scope`
    /// (`None` when `'revoking'`). Registering an implicitly admitted scope guarantees later
    /// access/mode revocations enumerate and fence it even before its first score exists.
    pub fn current_admission_generation(
        &self,
        canonical_scope: &str,
    ) -> rusqlite::Result<Option<i64>> {
        let scope = canonical_scope.trim();
        if scope.is_empty() {
            return Err(rusqlite::Error::InvalidParameterName(
                "canonical_scope cannot be empty".into(),
            ));
        }
        let existing: Option<(i64, String)> = self
            .conn
            .query_row(
                "SELECT generation, state FROM affinity_scope_generations WHERE canonical_scope = ?1",
                [scope],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((generation, state)) = existing {
            return Ok((state == "active").then_some(generation));
        }
        let now = super::now_ms();
        super::atomic(&self.conn, |conn| {
            conn.execute(
                "INSERT OR IGNORE INTO affinity_scope_generations(canonical_scope, generation, state, updated_at)
                 VALUES(?1, 1, 'active', ?2)",
                params![scope, now],
            )?;
            let (generation, state): (i64, String) = conn.query_row(
                "SELECT generation, state FROM affinity_scope_generations WHERE canonical_scope = ?1",
                [scope],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            Ok((state == "active").then_some(generation))
        })
    }

    /// Atomically transition `canonical_scope` to `'revoking'` and bump its generation (`BEGIN IMMEDIATE`).
    pub fn mark_scope_revoking(&self, canonical_scope: &str) -> rusqlite::Result<i64> {
        let updated = self.mark_scopes_state(&[canonical_scope], "revoking")?;
        Ok(updated[0])
    }

    /// Atomically transition `canonical_scope` to `'active'` and bump its generation (`BEGIN IMMEDIATE`).
    pub fn mark_scope_active(&self, canonical_scope: &str) -> rusqlite::Result<i64> {
        let updated = self.mark_scopes_state(&[canonical_scope], "active")?;
        Ok(updated[0])
    }

    /// Atomically transition every scope in `canonical_scopes` to `'revoking'` in one transaction.
    pub fn mark_scopes_revoking(&self, canonical_scopes: &[&str]) -> rusqlite::Result<Vec<i64>> {
        self.mark_scopes_state(canonical_scopes, "revoking")
    }

    /// Atomically transition every scope in `canonical_scopes` to `'active'` in one transaction.
    pub fn mark_scopes_active(&self, canonical_scopes: &[&str]) -> rusqlite::Result<Vec<i64>> {
        self.mark_scopes_state(canonical_scopes, "active")
    }

    fn mark_scopes_state(
        &self,
        canonical_scopes: &[&str],
        state: &str,
    ) -> rusqlite::Result<Vec<i64>> {
        let mut scopes = Vec::with_capacity(canonical_scopes.len());
        for raw in canonical_scopes {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(rusqlite::Error::InvalidParameterName(
                    "canonical_scope cannot be empty".into(),
                ));
            }
            scopes.push(trimmed);
        }
        if scopes.is_empty() {
            return Ok(Vec::new());
        }
        let now = super::now_ms();
        super::atomic(&self.conn, |conn| {
            let mut generations = Vec::with_capacity(scopes.len());
            for scope in &scopes {
                conn.execute(
                    "INSERT INTO affinity_scope_generations(canonical_scope, generation, state, updated_at)
                     VALUES(?1, 2, ?2, ?3)
                     ON CONFLICT(canonical_scope) DO UPDATE SET
                       generation = affinity_scope_generations.generation + 1,
                       state = excluded.state,
                       updated_at = excluded.updated_at",
                    params![scope, state, now],
                )?;
                let gen: i64 = conn.query_row(
                    "SELECT generation FROM affinity_scope_generations WHERE canonical_scope = ?1",
                    [scope],
                    |r| r.get(0),
                )?;
                generations.push(gen);
            }
            Ok(generations)
        })
    }

    /// All `(canonical_scope, state)` entries recorded in `affinity_scope_generations`.
    pub fn affinity_generation_states(&self) -> rusqlite::Result<Vec<(String, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT canonical_scope, state FROM affinity_scope_generations ORDER BY canonical_scope ASC",
        )?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Number of `person_affinity_updates` audit rows recorded for `canonical_scope`.
    pub fn scope_update_count(&self, canonical_scope: &str) -> rusqlite::Result<i64> {
        self.conn.query_row(
            "SELECT COUNT(*) FROM person_affinity_updates WHERE canonical_scope = ?1",
            [canonical_scope],
            |r| r.get(0),
        )
    }

    /// Distinct `canonical_scope` values recorded in `affinity_scope_generations` or `person_affinity`.
    pub fn known_affinity_scopes(&self) -> rusqlite::Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT canonical_scope FROM affinity_scope_generations
             UNION
             SELECT canonical_scope FROM person_affinity
             ORDER BY canonical_scope ASC",
        )?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Apply passive decay (`1` point per `7` inactive days toward `50` unless `pinned`) at current time.
    pub fn apply_passive_decay(&self) -> rusqlite::Result<usize> {
        self.apply_passive_decay_at(super::now_ms())
    }

    /// Apply passive decay (`1` point per `7` inactive days toward `50` unless `pinned`) at `now_ms`.
    pub fn apply_passive_decay_at(&self, now_ms: i64) -> rusqlite::Result<usize> {
        super::atomic(&self.conn, |conn| {
            let mut stmt = conn.prepare(
                "SELECT person_id, canonical_scope, score, pinned, version, updated_at, last_interaction_at, last_decay_at
                 FROM person_affinity
                 WHERE pinned = 0 AND score <> ?1",
            )?;
            let rows = stmt
                .query_map([DEFAULT_AFFINITY_SCORE], read_affinity_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut decayed = 0usize;
            for row in rows {
                if apply_decay_to_row_tx(conn, &row, now_ms)?.is_some() {
                    decayed += 1;
                }
            }
            Ok(decayed)
        })
    }

    /// Atomically apply an automated interaction delta (`[-5, +5]`, rolling 24h `±15` cap,
    /// `pinned == 0`, `expected_generation`, required `expected_version` (`0` when absent),
    /// and `(person_id, canonical_scope, interaction_id)` dedupe) inside a single `BEGIN IMMEDIATE`
    /// SQLite transaction. Neutral (`0`) deltas still record the eligible interaction and refresh
    /// `last_interaction_at` without changing the score.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_automated_affinity_update(
        &self,
        person_id: &str,
        canonical_scope: &str,
        interaction_id: &str,
        delta: i32,
        expected_generation: i64,
        expected_version: i64,
    ) -> rusqlite::Result<AffinityUpdateOutcome> {
        self.apply_automated_affinity_update_at(
            person_id,
            canonical_scope,
            interaction_id,
            delta,
            expected_generation,
            expected_version,
            super::now_ms(),
        )
    }

    /// Deterministic-clock variant of `apply_automated_affinity_update`.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_automated_affinity_update_at(
        &self,
        person_id: &str,
        canonical_scope: &str,
        interaction_id: &str,
        delta: i32,
        expected_generation: i64,
        expected_version: i64,
        now_ms: i64,
    ) -> rusqlite::Result<AffinityUpdateOutcome> {
        let person_id = person_id.trim();
        let canonical_scope = canonical_scope.trim();
        let interaction_id = interaction_id.trim();
        if person_id.is_empty() || canonical_scope.is_empty() || interaction_id.is_empty() {
            return Err(rusqlite::Error::InvalidParameterName(
                "person_id, canonical_scope, and interaction_id must be non-empty".into(),
            ));
        }
        super::atomic(&self.conn, |conn| {
            let gen_row: Option<(i64, String)> = conn
                .query_row(
                    "SELECT generation, state FROM affinity_scope_generations WHERE canonical_scope = ?1",
                    [canonical_scope],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((cur_gen, cur_state)) = gen_row else {
                return Ok(AffinityUpdateOutcome::Rejected(
                    AffinityRejectReason::ScopeRevokingOrGenerationMismatch,
                ));
            };
            if cur_state != "active" || cur_gen != expected_generation {
                return Ok(AffinityUpdateOutcome::Rejected(
                    AffinityRejectReason::ScopeRevokingOrGenerationMismatch,
                ));
            }

            let existing = load_affinity_row(conn, person_id, canonical_scope)?;
            if let Some(row) = &existing {
                if row.pinned {
                    return Ok(AffinityUpdateOutcome::Rejected(
                        AffinityRejectReason::Pinned,
                    ));
                }
                if expected_version != row.version {
                    return Ok(AffinityUpdateOutcome::Rejected(
                        AffinityRejectReason::VersionMismatch,
                    ));
                }
            } else if expected_version != 0 {
                return Ok(AffinityUpdateOutcome::Rejected(
                    AffinityRejectReason::VersionMismatch,
                ));
            }

            let already_applied: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM person_affinity_updates WHERE person_id = ?1 AND canonical_scope = ?2 AND interaction_id = ?3)",
                params![person_id, canonical_scope, interaction_id],
                |r| r.get(0),
            )?;
            if already_applied {
                return Ok(AffinityUpdateOutcome::Rejected(
                    AffinityRejectReason::DuplicateInteraction,
                ));
            }

            let clamped = delta.clamp(-AFFINITY_DELTA_CLAMP, AFFINITY_DELTA_CLAMP);
            let bounded_delta = if clamped == 0 {
                0
            } else {
                let window_start = now_ms.saturating_sub(AFFINITY_24H_WINDOW_MS);
                let used_24h: i64 = conn.query_row(
                    "SELECT COALESCE(SUM(ABS(delta)), 0) FROM person_affinity_updates
                     WHERE person_id = ?1 AND canonical_scope = ?2 AND source = 'decision' AND created_at >= ?3",
                    params![person_id, canonical_scope, window_start],
                    |r| r.get(0),
                )?;
                let remaining = (AFFINITY_24H_MAX_ABS_DELTA as i64 - used_24h).max(0) as i32;
                if remaining <= 0 {
                    return Ok(AffinityUpdateOutcome::Rejected(
                        AffinityRejectReason::DailyCapReached,
                    ));
                }
                if clamped > 0 {
                    clamped.min(remaining)
                } else {
                    clamped.max(-remaining)
                }
            };

            let base_row = match existing {
                Some(row) => apply_decay_to_row_tx(conn, &row, now_ms)?.unwrap_or(row),
                None => PersonAffinity {
                    person_id: person_id.to_string(),
                    canonical_scope: canonical_scope.to_string(),
                    score: DEFAULT_AFFINITY_SCORE,
                    band: affinity_band(DEFAULT_AFFINITY_SCORE).to_string(),
                    pinned: false,
                    version: 0,
                    updated_at: now_ms,
                    last_interaction_at: now_ms,
                    last_decay_at: now_ms,
                },
            };

            let old_score = base_row.score;
            let new_score =
                (old_score + bounded_delta).clamp(AFFINITY_MIN_SCORE, AFFINITY_MAX_SCORE);
            let actual_delta = new_score - old_score;
            let new_version = base_row.version + 1;

            conn.execute(
                "INSERT INTO person_affinity(person_id, canonical_scope, score, pinned, version, updated_at, last_interaction_at, last_decay_at)
                 VALUES(?1, ?2, ?3, 0, ?4, ?5, ?5, ?5)
                 ON CONFLICT(person_id, canonical_scope) DO UPDATE SET
                   score = excluded.score,
                   version = excluded.version,
                   updated_at = excluded.updated_at,
                   last_interaction_at = excluded.last_interaction_at,
                   last_decay_at = excluded.last_decay_at",
                params![person_id, canonical_scope, new_score, new_version, now_ms],
            )?;
            conn.execute(
                "INSERT INTO person_affinity_updates(person_id, canonical_scope, interaction_id, delta, old_score, new_score, source, created_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, 'decision', ?7)",
                params![
                    person_id,
                    canonical_scope,
                    interaction_id,
                    actual_delta,
                    old_score,
                    new_score,
                    now_ms
                ],
            )?;

            Ok(AffinityUpdateOutcome::Applied(PersonAffinity {
                person_id: person_id.to_string(),
                canonical_scope: canonical_scope.to_string(),
                score: new_score,
                band: affinity_band(new_score).to_string(),
                pinned: false,
                version: new_version,
                updated_at: now_ms,
                last_interaction_at: now_ms,
                last_decay_at: now_ms,
            }))
        })
    }
}

impl Reader<'_> {
    pub fn is_owner(&self) -> bool {
        self.is_owner
    }

    /// Exact-scope affinity (`canonical_scope == self.key`) for `person_id`, never inheriting
    /// cross-group ACL visibility. Defaults to neutral `50` / `"普通"` when absent, and persists
    /// any overdue `1 pt / 7d` passive decay idempotently.
    pub fn affinity_for_person(&self, person_id: &str) -> rusqlite::Result<PersonAffinity> {
        self.affinity_for_person_at(person_id, super::now_ms())
    }

    /// Deterministic-clock variant of `Reader::affinity_for_person`.
    pub fn affinity_for_person_at(
        &self,
        person_id: &str,
        now_ms: i64,
    ) -> rusqlite::Result<PersonAffinity> {
        let Some(row) = load_affinity_row(self.conn, person_id, &self.key)? else {
            return Ok(PersonAffinity {
                person_id: person_id.to_string(),
                canonical_scope: self.key.clone(),
                score: DEFAULT_AFFINITY_SCORE,
                band: affinity_band(DEFAULT_AFFINITY_SCORE).to_string(),
                pinned: false,
                version: 0,
                updated_at: 0,
                last_interaction_at: 0,
                last_decay_at: 0,
            });
        };
        if !row.pinned && row.score != DEFAULT_AFFINITY_SCORE && decay_periods(&row, now_ms) >= 1 {
            if self.conn.is_readonly(rusqlite::MAIN_DB)? {
                // Previews see the same effective score without advancing version or decay time.
                let projected = projected_affinity_view(&row, now_ms);
                return Ok(PersonAffinity {
                    score: projected.score,
                    band: projected.band,
                    ..row
                });
            }
            let updated = super::atomic(self.conn, |conn| {
                let current = load_affinity_row(conn, person_id, &self.key)?;
                match current {
                    Some(cur) => Ok(apply_decay_to_row_tx(conn, &cur, now_ms)?.unwrap_or(cur)),
                    None => Ok(row.clone()),
                }
            })?;
            return Ok(updated);
        }
        Ok(row)
    }

    /// Explicit search; counts a hit on every returned memory.
    pub fn search(
        &self,
        query: &str,
        kinds: &[String],
        limit: usize,
    ) -> rusqlite::Result<Vec<Hit>> {
        let mut hits = super::search(self.conn, &self.key, self.is_owner, query, kinds, limit)?;
        self.attach_provenance(&mut hits)?;
        Ok(hits)
    }

    /// Apply the explicit search ranking and scope without updating hit accounting.
    pub fn search_read_only(
        &self,
        query: &str,
        kinds: &[String],
        limit: usize,
    ) -> rusqlite::Result<Vec<Hit>> {
        let mut hits = super::search_with(
            self.conn,
            &self.key,
            self.is_owner,
            query,
            kinds,
            limit,
            false,
        )?;
        self.attach_provenance(&mut hits)?;
        Ok(hits)
    }

    /// Revalidate visibility and expiration for `ids` preserving order, without counting hits.
    pub fn visible_hits_by_ids(&self, ids: &[i64], now_ms: i64) -> rusqlite::Result<Vec<Hit>> {
        self.visible_hits_by_ids_within(ids, now_ms, None)
    }

    /// Revalidate visibility and expiration for `ids` preserving order under an optional deadline.
    pub fn visible_hits_by_ids_within(
        &self,
        ids: &[i64],
        now_ms: i64,
        deadline: Option<std::time::Instant>,
    ) -> rusqlite::Result<Vec<Hit>> {
        let mut hits = super::visible_hits_by_ids_within(
            self.conn,
            &self.key,
            self.is_owner,
            ids,
            now_ms,
            deadline,
        )?;
        self.attach_provenance_within(&mut hits, deadline)?;
        Ok(hits)
    }

    pub(super) fn attach_provenance(&self, hits: &mut [Hit]) -> rusqlite::Result<()> {
        self.attach_provenance_within(hits, None)
    }

    pub(super) fn attach_provenance_within(
        &self,
        hits: &mut [Hit],
        deadline: Option<std::time::Instant>,
    ) -> rusqlite::Result<()> {
        super::check_sql_deadline(deadline)?;
        if !self.has_provenance || hits.is_empty() {
            return Ok(());
        }
        let mut stmt = self.conn.prepare_cached(
            "SELECT message_id, attributed_to FROM memory_provenance WHERE memory_id=?1",
        )?;
        for hit in hits {
            super::check_sql_deadline(deadline)?;
            let result = stmt
                .query_row([hit.id], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional();
            #[cfg(test)]
            super::TEST_PROVENANCE.with(|slot| {
                if let Some(log) = slot.borrow_mut().as_mut() {
                    log.push((
                        hit.id,
                        result
                            .as_ref()
                            .err()
                            .and_then(rusqlite::Error::sqlite_error_code),
                    ));
                }
            });
            if let Some((message_id, attributed_to)) = result? {
                hit.message_id = message_id;
                hit.attributed_to = attributed_to;
                if hit.message_id.is_some() && hit.attributed_to.is_none() {
                    hit.provenance = Provenance::Fact;
                }
            }
        }
        Ok(())
    }

    /// A correction and its predecessor update commit together. Only the original speaker
    /// can correct a linked message. The owner can also correct an unlinked private note.
    pub fn write_message(
        &self,
        message: VerifiedMessage<'_>,
        supersedes: Option<i64>,
    ) -> rusqlite::Result<Option<UpsertOutcome>> {
        self.write_message_with_policy(message, supersedes, true)
    }

    pub fn write_message_with_policy(
        &self,
        message: VerifiedMessage<'_>,
        supersedes: Option<i64>,
        enforce_attribution: bool,
    ) -> rusqlite::Result<Option<UpsertOutcome>> {
        let attribution = (enforce_attribution && !self.is_owner).then_some(message.author_id);
        let content = match attribution {
            Some(speaker) => format!("{speaker}说：{}", message.text),
            None => message.text.to_string(),
        };
        let scope = if self.key.starts_with("private:") {
            "private"
        } else {
            "group"
        };
        super::atomic(self.conn, |conn| {
            let existing = conn.query_row(
                "SELECT m.id, m.archived FROM memory m JOIN memory_provenance p ON p.memory_id=m.id
                 WHERE m.owner_id=?1 AND p.message_id=?2
                   AND m.owner_type='session' AND m.scope=?3",
                params![self.key, message.id, scope], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, bool>(1)?)),
            ).optional()?;
            let existing_id = existing.map(|(id, _)| id);
            if let Some(previous) = supersedes {
                let predecessor = conn.query_row(
                    "SELECT m.archived, p.author_id, p.message_at, p.message_seq, p.superseded_by
                     FROM memory m LEFT JOIN memory_provenance p ON p.memory_id=m.id
                     WHERE m.id=?1 AND m.owner_id=?2 AND m.owner_type='session' AND m.scope=?3",
                    params![previous, self.key, scope],
                    |r| Ok((r.get::<_, bool>(0)?, r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<i64>>(2)?.zip(r.get::<_, Option<i64>>(3)?),
                        r.get::<_, Option<i64>>(4)?)),
                ).optional()?;
                let Some((archived, author, at, replacement)) = predecessor else {
                    return Ok(None);
                };
                if replacement.is_some() && replacement == existing_id {
                    return Ok(existing.map(|(id, archived)| UpsertOutcome {
                        id,
                        deduped: true,
                        archived,
                    }));
                }
                let same_author = author.as_deref() == Some(message.author_id)
                    || (author.is_none() && self.is_owner);
                if archived
                    || replacement.is_some()
                    || !same_author
                    || existing_id == Some(previous)
                    || existing.is_some_and(|(_, archived)| archived)
                    || at.is_some_and(|old| message.position <= old)
                {
                    return Ok(None);
                }
            }

            let written = if let Some((id, archived)) = existing {
                UpsertOutcome {
                    id,
                    deduped: true,
                    archived,
                }
            } else {
                let id = super::write_memory(
                    conn,
                    &MemoryInput {
                        owner_type: "session",
                        owner_id: &self.key,
                        scope,
                        kind: if attribution.is_some() {
                            "inference"
                        } else {
                            "fact"
                        },
                        subject: None,
                        content: &content,
                        tags: None,
                        source: "verified-message",
                        importance: 0.5,
                    },
                )?;
                conn.execute(
                    "INSERT INTO memory_provenance(memory_id,message_id,attributed_to,author_id,message_at,message_seq)
                     VALUES(?1,?2,?3,?4,?5,?6)",
                    params![id, message.id, attribution, message.author_id,
                        message.position.0, message.position.1],
                )?;
                super::audit(conn, &self.key, "write-message", Some(id), None)?;
                UpsertOutcome {
                    id,
                    deduped: false,
                    archived: false,
                }
            };
            if let Some(previous) = supersedes {
                conn.execute(
                    "INSERT INTO memory_provenance(memory_id,superseded_by) VALUES(?1,?2)
                     ON CONFLICT(memory_id) DO UPDATE SET superseded_by=excluded.superseded_by",
                    params![previous, written.id],
                )?;
                conn.execute("UPDATE memory SET archived=1 WHERE id=?1", [previous])?;
                super::audit(conn, &self.key, "supersede", Some(previous), None)?;
            }
            Ok(Some(written))
        })
    }

    fn can_use_own_private_rows(&self) -> bool {
        self.is_owner || super::private_peer(&self.key).is_some()
    }

    pub fn correction_history(&self, id: i64) -> rusqlite::Result<Option<Value>> {
        if !self.has_provenance {
            return Ok(None);
        }
        self.conn.query_row(
            "SELECT m.content, p.superseded_by FROM memory m
             JOIN memory_provenance p ON p.memory_id=m.id
             WHERE m.id=?1 AND m.owner_id=?2 AND p.superseded_by IS NOT NULL
               AND (m.scope <> 'private' OR ?3)",
            params![id, self.key, self.can_use_own_private_rows()],
            |r| Ok(serde_json::json!({
                "id": id, "content": r.get::<_, String>(0)?, "superseded_by": r.get::<_, i64>(1)?
            })),
        ).optional()
    }

    pub fn index(&self, max_terms: usize) -> rusqlite::Result<(i64, Vec<String>)> {
        super::index_hint(self, &[], max_terms)
    }

    pub fn write(&self, m: &NewMemory<'_>) -> rusqlite::Result<UpsertOutcome> {
        let default_scope = if self.key.starts_with("private:") {
            "private"
        } else {
            "group"
        };
        super::upsert_memory(
            self.conn,
            &MemoryInput {
                owner_type: m.owner_type,
                owner_id: &self.key,
                scope: m.scope.unwrap_or(default_scope),
                kind: m.kind,
                subject: m.subject,
                content: m.content,
                tags: m.tags,
                source: if m.source == "verified-message" {
                    "agent"
                } else {
                    m.source
                },
                importance: m.importance,
            },
        )
    }

    /// Digest progress in one sequence space (`msg`, `inbound`); `None` before any digest or failure.
    pub fn digest_cursor(&self, space: &str) -> rusqlite::Result<Option<DigestCursor>> {
        use rusqlite::OptionalExtension;
        self.conn.query_row("SELECT through_seq, updated_at, replies_ms, replies_seq, failed_at FROM digest_cursor WHERE conversation=?1 AND space=?2",
            rusqlite::params![self.key, space],
            |r| Ok(DigestCursor { through: r.get(0)?, digested_at: r.get(1)?, replies_ms: r.get(2)?, replies_seq: r.get(3)?, failed_at: r.get(4)? })).optional()
    }

    /// Write a digest's memories and move its cursor to `through` (HER's replies to `replies_ms`) in one
    /// transaction; a success clears the failure time. `Ok(None)`: the stored sequence (0 when there is none)
    /// is no longer `expected` because another run digested first; nothing is written.
    pub fn write_digest(
        &self,
        space: &str,
        expected: i64,
        through: i64,
        replies: (i64, i64),
        memories: &[NewMemory<'_>],
    ) -> rusqlite::Result<Option<Vec<UpsertOutcome>>> {
        self.write_digest_with_cards(space, expected, through, replies, memories, &[])
    }

    /// Atomically write a digest's memories, impression card updates, and cursor advance in one transaction.
    pub fn write_digest_with_cards(
        &self,
        space: &str,
        expected: i64,
        through: i64,
        replies: (i64, i64),
        memories: &[NewMemory<'_>],
        cards: &[DigestCardWrite<'_>],
    ) -> rusqlite::Result<Option<Vec<UpsertOutcome>>> {
        self.write_digest_with_cards_and_events(
            space,
            expected,
            through,
            replies,
            memories,
            cards,
            &[],
        )
    }

    /// Atomically write a digest's memories, impression card updates, dated events, and cursor advance in one transaction.
    #[allow(clippy::too_many_arguments)]
    pub fn write_digest_with_cards_and_events(
        &self,
        space: &str,
        expected: i64,
        through: i64,
        replies: (i64, i64),
        memories: &[NewMemory<'_>],
        cards: &[DigestCardWrite<'_>],
        events: &[NewDatedEvent<'_>],
    ) -> rusqlite::Result<Option<Vec<UpsertOutcome>>> {
        self.write_digest_with_hygiene(
            space,
            expected,
            through,
            replies,
            memories,
            cards,
            events,
            &[],
        )
    }

    /// List active (non-archived) memories in this conversation for digest hygiene verification.
    pub fn active_memories_for_hygiene(&self) -> rusqlite::Result<Vec<ActiveMemoryRecord>> {
        if self.has_provenance {
            let mut stmt = self.conn.prepare(
                "SELECT m.id, m.kind, m.subject, m.content, p.message_id, p.attributed_to
                 FROM memory m
                 LEFT JOIN memory_provenance p ON p.memory_id = m.id
                 WHERE m.owner_id = ?1 AND m.owner_type = 'session' AND m.archived = 0
                   AND (m.scope <> 'private' OR ?2)
                 ORDER BY m.id ASC",
            )?;
            let rows = stmt.query_map(params![self.key, self.can_use_own_private_rows()], |r| {
                let kind: String = r.get(1)?;
                let message_id: Option<String> = r.get(4)?;
                let attributed_to: Option<String> = r.get(5)?;
                let is_fact = kind == "fact" || (message_id.is_some() && attributed_to.is_none());
                Ok(ActiveMemoryRecord {
                    id: r.get(0)?,
                    kind,
                    subject: r.get(2)?,
                    content: r.get(3)?,
                    is_fact,
                })
            })?;
            rows.collect()
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT id, kind, subject, content
                 FROM memory
                 WHERE owner_id = ?1 AND owner_type = 'session' AND archived = 0
                   AND (scope <> 'private' OR ?2)
                 ORDER BY id ASC",
            )?;
            let rows = stmt.query_map(params![self.key, self.can_use_own_private_rows()], |r| {
                let kind: String = r.get(1)?;
                let is_fact = kind == "fact";
                Ok(ActiveMemoryRecord {
                    id: r.get(0)?,
                    kind,
                    subject: r.get(2)?,
                    content: r.get(3)?,
                    is_fact,
                })
            })?;
            rows.collect()
        }
    }

    /// Atomically write a digest's memories, impression card updates, dated events, stale-inference
    /// supersessions, and cursor advance in one transaction. Never archives or supersedes `Fact` rows.
    #[allow(clippy::too_many_arguments)]
    pub fn write_digest_with_hygiene(
        &self,
        space: &str,
        expected: i64,
        through: i64,
        replies: (i64, i64),
        memories: &[NewMemory<'_>],
        cards: &[DigestCardWrite<'_>],
        events: &[NewDatedEvent<'_>],
        superseded_memories: &[DigestMemorySupersession],
    ) -> rusqlite::Result<Option<Vec<UpsertOutcome>>> {
        self.write_covered_digest(
            space,
            expected,
            through,
            replies,
            memories,
            cards,
            events,
            superseded_memories,
            None,
        )
    }

    /// All results and receipts are committed together or not at all.
    #[allow(clippy::too_many_arguments)]
    pub fn write_covered_digest(
        &self,
        space: &str,
        expected: i64,
        through: i64,
        replies: (i64, i64),
        memories: &[NewMemory<'_>],
        cards: &[DigestCardWrite<'_>],
        events: &[NewDatedEvent<'_>],
        superseded_memories: &[DigestMemorySupersession],
        coverage: Option<&crate::DigestCoverage<'_>>,
    ) -> rusqlite::Result<Option<Vec<UpsertOutcome>>> {
        super::atomic(self.conn, |conn| {
            use rusqlite::OptionalExtension;
            let current: Option<i64> = conn
                .query_row(
                    "SELECT through_seq FROM digest_cursor WHERE conversation=?1 AND space=?2",
                    rusqlite::params![self.key, space],
                    |r| r.get(0),
                )
                .optional()?;
            if current.unwrap_or(0) != expected {
                return Ok(None);
            }
            if let Some(receipts) = coverage {
                if !self.record_coverage(space, receipts)? {
                    return Ok(None);
                }
            }
            let mut written = Vec::with_capacity(memories.len());
            for memory in memories {
                written.push(self.write(memory)?);
            }
            for sup in superseded_memories {
                let row: Option<(bool, String, Option<String>, Option<String>)> =
                    if self.has_provenance {
                        conn.query_row(
                            "SELECT m.archived, m.kind, p.message_id, p.attributed_to
                         FROM memory m
                         LEFT JOIN memory_provenance p ON p.memory_id = m.id
                         WHERE m.id = ?1 AND m.owner_id = ?2 AND m.owner_type = 'session'
                           AND (m.scope <> 'private' OR ?3)",
                            params![sup.old_memory_id, self.key, self.can_use_own_private_rows()],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                        )
                        .optional()?
                    } else {
                        conn.query_row(
                            "SELECT archived, kind FROM memory
                         WHERE id = ?1 AND owner_id = ?2 AND owner_type = 'session'
                           AND (scope <> 'private' OR ?3)",
                            params![sup.old_memory_id, self.key, self.can_use_own_private_rows()],
                            |r| Ok((r.get(0)?, r.get(1)?, None, None)),
                        )
                        .optional()?
                    };
                let Some((archived, kind, message_id, attributed_to)) = row else {
                    continue;
                };
                let is_fact = kind == "fact" || (message_id.is_some() && attributed_to.is_none());
                if archived || is_fact {
                    continue;
                }
                let replacement_id = sup
                    .replacement_memory_index
                    .and_then(|idx| written.get(idx))
                    .map(|u| u.id)
                    .filter(|&id| id != sup.old_memory_id);
                conn.execute(
                    "UPDATE memory SET archived = 1 WHERE id = ?1",
                    [sup.old_memory_id],
                )?;
                if self.has_provenance {
                    if let Some(rep_id) = replacement_id {
                        conn.execute(
                            "INSERT INTO memory_provenance(memory_id, superseded_by) VALUES(?1, ?2)
                             ON CONFLICT(memory_id) DO UPDATE SET superseded_by = excluded.superseded_by",
                            params![sup.old_memory_id, rep_id],
                        )?;
                    }
                }
                super::audit(
                    conn,
                    &self.key,
                    "digest-supersede",
                    Some(sup.old_memory_id),
                    None,
                )?;
            }
            for card in cards {
                write_card_version_tx(conn, card)?;
            }
            for event in events {
                write_dated_event_tx(conn, &self.key, event, coverage.is_some())?;
            }
            conn.execute("INSERT INTO digest_cursor(conversation,space,through_seq,updated_at,replies_ms,replies_seq,failed_at) VALUES(?1,?2,?3,?4,?5,?6,0)
                ON CONFLICT(conversation,space) DO UPDATE SET through_seq=excluded.through_seq, updated_at=excluded.updated_at,
                replies_ms=excluded.replies_ms, replies_seq=excluded.replies_seq, failed_at=0",
                rusqlite::params![self.key, space, through, super::now_ms(), replies.0, replies.1])?;
            Ok(Some(written))
        })
    }

    /// Record one dated event in this conversation (`occurred_at` kept strictly separate from `saved_at`).
    pub fn write_dated_event(&self, event: &NewDatedEvent<'_>) -> rusqlite::Result<i64> {
        super::atomic(self.conn, |conn| {
            write_dated_event_tx(conn, &self.key, event, false)
        })
    }

    /// Supersede an existing dated event in this conversation without deleting it.
    pub fn supersede_dated_event(
        &self,
        old_id: i64,
        replacement_id: i64,
    ) -> rusqlite::Result<bool> {
        super::atomic(self.conn, |conn| {
            let changed = conn.execute(
                "UPDATE dated_events SET superseded_by=?1 WHERE id=?2 AND conversation=?3 AND superseded_by IS NULL",
                params![replacement_id, old_id, self.key],
            )?;
            Ok(changed > 0)
        })
    }

    /// Visible, non-superseded dated events ordered newest-first (`occurred_at DESC`, `saved_at DESC`, `id DESC`).
    /// Enforces `MemoryStore::for_reader` scope isolation: private events are visible only to the owning
    /// conversation and admin private; group events are visible to that group, ACL grants, and admin private.
    pub fn dated_events(
        &self,
        conversation_filter: Option<&str>,
        limit: usize,
    ) -> rusqlite::Result<Vec<DatedEvent>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let scope_acl = super::resolve_reader_scope(self.conn, &self.key, self.is_owner)?;
        let rows = if let Some(target) = conversation_filter {
            let mut stmt = self.conn.prepare(
                "SELECT id, conversation, scope, occurred_at, saved_at, participants_json, summary, sources_json, provenance, source_kind, superseded_by, created_at
                 FROM dated_events
                 WHERE superseded_by IS NULL AND conversation=?1
                 ORDER BY occurred_at DESC, saved_at DESC, id DESC",
            )?;
            let out = stmt
                .query_map([target], read_dated_event_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            out
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT id, conversation, scope, occurred_at, saved_at, participants_json, summary, sources_json, provenance, source_kind, superseded_by, created_at
                 FROM dated_events
                 WHERE superseded_by IS NULL
                 ORDER BY occurred_at DESC, saved_at DESC, id DESC",
            )?;
            let out = stmt
                .query_map([], read_dated_event_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            out
        };
        let mut visible = Vec::new();
        for ev in rows {
            if is_evidence_visible(
                &self.key,
                self.is_owner,
                &scope_acl,
                &ev.conversation,
                &ev.scope,
            ) {
                visible.push(ev);
                if visible.len() >= limit {
                    break;
                }
            }
        }
        Ok(visible)
    }

    /// Persist one impression card version (or clear active version when `clear_active` is set).
    pub fn save_card_version(
        &self,
        write: &DigestCardWrite<'_>,
    ) -> rusqlite::Result<Option<VisibleCard>> {
        super::atomic(self.conn, |conn| write_card_version_tx(conn, write))
    }

    /// All active impression cards visible to this reader under the intersection visibility rule
    /// (every active evidence row linked to the card version must be visible to this reader, and
    /// private evidence is strictly hidden from non-owner readers).
    pub fn visible_cards(&self) -> rusqlite::Result<Vec<VisibleCard>> {
        let scope_acl = super::resolve_reader_scope(self.conn, &self.key, self.is_owner)?;
        let mut stmt = self.conn.prepare(
            "SELECT c.id, c.person_id, c.scope, c.active_version, c.pending_version, c.updated_at,
                    v.id, v.card_id, v.version, v.summary, v.provenance, v.status, v.created_at, v.source_run
             FROM impression_cards c
             JOIN impression_card_versions v
               ON v.card_id = c.id AND v.version = c.active_version AND v.status = 'active'
             ORDER BY (c.scope = ?1) DESC, c.updated_at DESC, c.id ASC",
        )?;
        let candidates: Vec<(ImpressionCard, ImpressionCardVersion)> = stmt
            .query_map([&self.key], |r| {
                Ok((read_card_row_offset(r, 0)?, read_version_row_offset(r, 6)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let mut visible = Vec::new();
        for (card, version) in candidates {
            let evidence = load_version_evidence(self.conn, version.id)?;
            if is_card_visible_to_reader(&self.key, self.is_owner, &scope_acl, &card, &evidence) {
                visible.push(VisibleCard {
                    card,
                    version,
                    evidence,
                });
            }
        }
        Ok(visible)
    }

    /// Active visible impression card for `person_id` (optionally matching `scope`), strictly
    /// enforcing the intersection visibility rule.
    pub fn visible_card_for_person(
        &self,
        person_id: &str,
        scope: Option<&str>,
    ) -> rusqlite::Result<Option<VisibleCard>> {
        let mut cards = self.visible_cards_for_people(&[person_id], scope, 1)?;
        Ok(cards.pop())
    }

    /// Active visible impression cards for the given `person_ids` in speaker priority order, up to
    /// `limit`, strictly enforcing the intersection visibility rule.
    pub fn visible_cards_for_people(
        &self,
        person_ids: &[&str],
        scope: Option<&str>,
        limit: usize,
    ) -> rusqlite::Result<Vec<VisibleCard>> {
        if person_ids.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let all_visible = self.visible_cards()?;
        let mut out = Vec::new();
        let mut seen_people = std::collections::HashSet::new();
        for &pid in person_ids {
            if out.len() >= limit {
                break;
            }
            if !seen_people.insert(pid) {
                continue;
            }
            // `visible_cards()` orders `c.scope = self.key` first, then `updated_at DESC`.
            if let Some(found) = all_visible
                .iter()
                .find(|vc| vc.card.person_id == pid && scope.is_none_or(|s| vc.card.scope == s))
            {
                out.push(found.clone());
            }
        }
        Ok(out)
    }

    /// Record that a digest's model call or answer failed now; its progress stays as it was.
    pub fn digest_failed(&self, space: &str) -> rusqlite::Result<()> {
        self.conn.execute("INSERT INTO digest_cursor(conversation,space,through_seq,updated_at,replies_ms,failed_at) VALUES(?1,?2,0,0,0,?3)
            ON CONFLICT(conversation,space) DO UPDATE SET failed_at=excluded.failed_at",
            rusqlite::params![self.key, space, super::now_ms()]).map(|_| ())
    }

    /// Delete one memory this conversation can read, checking and deleting in one transaction.
    /// `Ok(None)`: absent or not visible; nothing changed.
    pub fn forget(&self, id: i64) -> Result<Option<bool>, ForgetError> {
        let mut deleting = false;
        super::atomic(self.conn, |conn| {
            if !super::can_read_id(conn, &self.key, self.is_owner, id)? {
                return Ok(None);
            }
            deleting = true;
            let deleted = super::forget_memory(conn, id, &self.key)?;
            if deleted && self.has_provenance {
                conn.execute(
                    "UPDATE memory_provenance SET superseded_by=NULL WHERE superseded_by=?1",
                    [id],
                )?;
            }
            Ok(Some(deleted))
        })
        .map_err(|error| {
            if deleting {
                ForgetError::Delete(error)
            } else {
                ForgetError::Check(error)
            }
        })
    }
}

impl Admin<'_> {
    pub fn grant(
        &self,
        reader_type: &str,
        reader_id: &str,
        read_type: &str,
        read_id: &str,
        level: &str,
        actor: &str,
    ) -> rusqlite::Result<i64> {
        super::grant_acl(
            self.conn,
            reader_type,
            reader_id,
            read_type,
            read_id,
            level,
            actor,
        )
    }

    pub fn revoke(
        &self,
        reader_type: &str,
        reader_id: &str,
        read_type: &str,
        read_id: &str,
        actor: &str,
    ) -> rusqlite::Result<bool> {
        super::revoke_acl(self.conn, reader_type, reader_id, read_type, read_id, actor)
    }

    pub fn acl(&self) -> rusqlite::Result<Vec<Value>> {
        super::list_acl_json(self.conn)
    }

    pub fn archive(&self, id: i64, archived: bool, actor: &str) -> rusqlite::Result<bool> {
        let has_provenance = self.has_provenance;
        super::atomic(self.conn, |conn| {
            if !archived && has_provenance && conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM memory_provenance WHERE memory_id=?1 AND superseded_by IS NOT NULL)",
                [id], |r| r.get::<_, bool>(0),
            )? {
                return Ok(false);
            }
            super::archive_memory(conn, id, archived, actor)
        })
    }

    /// Read-only list of all impression cards across scopes for the console memory view.
    pub fn list_people_cards(
        &self,
        scope_filter: Option<&str>,
    ) -> rusqlite::Result<Vec<PersonCardSummary>> {
        let now = super::now_ms();
        let mut stmt = self.conn.prepare(
            "SELECT c.id, c.person_id, c.scope, c.active_version, c.pending_version, c.updated_at,
                    (SELECT COUNT(*) FROM impression_card_versions v WHERE v.card_id = c.id),
                    (SELECT COUNT(*) FROM impression_card_versions v WHERE v.card_id = c.id AND v.status = 'active'),
                    (SELECT COUNT(*) FROM impression_card_versions v WHERE v.card_id = c.id AND v.status = 'pending'),
                    av.summary, av.provenance,
                    a.score, a.pinned, a.version, a.updated_at, a.last_interaction_at, a.last_decay_at
             FROM impression_cards c
             LEFT JOIN impression_card_versions av
               ON av.card_id = c.id AND av.version = c.active_version AND av.status = 'active'
             LEFT JOIN person_affinity a
               ON a.person_id = c.person_id AND a.canonical_scope = c.scope
             ORDER BY c.updated_at DESC, c.person_id ASC, c.scope ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            let person_id: String = r.get(1)?;
            let scope: String = r.get(2)?;
            let aff_score: Option<i32> = r.get(11)?;
            let affinity = match aff_score {
                Some(score) => {
                    let row = PersonAffinity {
                        person_id: person_id.clone(),
                        canonical_scope: scope.clone(),
                        score,
                        band: affinity_band(score).to_string(),
                        pinned: r.get::<_, i64>(12)? != 0,
                        version: r.get(13)?,
                        updated_at: r.get(14)?,
                        last_interaction_at: r.get(15)?,
                        last_decay_at: r.get(16)?,
                    };
                    projected_affinity_view(&row, now)
                }
                None => AffinityView::default_neutral(),
            };
            Ok(PersonCardSummary {
                person_id,
                scope,
                active_version: r.get(3)?,
                pending_version: r.get(4)?,
                version_count: r.get(6)?,
                active_count: r.get(7)?,
                pending_count: r.get(8)?,
                summary: r.get(9)?,
                provenance: r.get(10)?,
                updated_at: r.get(5)?,
                affinity,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            let item = row?;
            if scope_filter.is_none_or(|s| item.scope == s) {
                out.push(item);
            }
        }
        Ok(out)
    }

    /// Read-only affinity projection for one `(person_id, canonical_scope)` pair.
    pub fn affinity_for_person(
        &self,
        person_id: &str,
        canonical_scope: &str,
    ) -> rusqlite::Result<AffinityView> {
        let now = super::now_ms();
        Ok(load_affinity_row(self.conn, person_id, canonical_scope)?
            .map(|row| projected_affinity_view(&row, now))
            .unwrap_or_else(AffinityView::default_neutral))
    }

    /// Admin-only affinity mutation (`set`, `pin`, `reset`) with optimistic `expected_version`.
    pub fn mutate_affinity(
        &self,
        person_id: &str,
        canonical_scope: &str,
        action: AffinityAdminAction,
        expected_version: Option<i64>,
    ) -> rusqlite::Result<Result<AffinityView, AffinityAdminConflict>> {
        self.mutate_affinity_at(
            person_id,
            canonical_scope,
            action,
            expected_version,
            super::now_ms(),
        )
    }

    /// Deterministic-clock variant of `Admin::mutate_affinity`.
    pub fn mutate_affinity_at(
        &self,
        person_id: &str,
        canonical_scope: &str,
        action: AffinityAdminAction,
        expected_version: Option<i64>,
        now_ms: i64,
    ) -> rusqlite::Result<Result<AffinityView, AffinityAdminConflict>> {
        let person_id = person_id.trim();
        let canonical_scope = canonical_scope.trim();
        if person_id.is_empty() || canonical_scope.is_empty() {
            return Err(rusqlite::Error::InvalidParameterName(
                "person_id and canonical_scope must be non-empty".into(),
            ));
        }
        if let AffinityAdminAction::Set(score) = action {
            if !(AFFINITY_MIN_SCORE..=AFFINITY_MAX_SCORE).contains(&score) {
                return Err(rusqlite::Error::InvalidParameterName(
                    "affinity score must be in 0..=100".into(),
                ));
            }
        }
        super::atomic(self.conn, |conn| {
            let existing = load_affinity_row(conn, person_id, canonical_scope)?;
            let current_version = existing.as_ref().map(|r| r.version).unwrap_or(0);
            if expected_version.is_some_and(|exp| exp != current_version) {
                return Ok(Err(AffinityAdminConflict { current_version }));
            }
            let effective = match existing {
                Some(row) if matches!(action, AffinityAdminAction::Pin(_)) => {
                    Some(apply_decay_to_row_tx(conn, &row, now_ms)?.unwrap_or(row))
                }
                other => other,
            };
            let effective_version = effective.as_ref().map(|r| r.version).unwrap_or(0);
            let old_score = effective
                .as_ref()
                .map(|r| r.score)
                .unwrap_or(DEFAULT_AFFINITY_SCORE);
            let old_pinned = effective.as_ref().is_some_and(|r| r.pinned);
            let last_interaction_at = effective
                .as_ref()
                .map(|r| r.last_interaction_at)
                .unwrap_or(now_ms);
            let (new_score, new_pinned, source) = match action {
                AffinityAdminAction::Set(score) => (score, old_pinned, "admin_set"),
                AffinityAdminAction::Pin(pinned) => (old_score, pinned, "admin_pin"),
                AffinityAdminAction::Reset => (DEFAULT_AFFINITY_SCORE, old_pinned, "admin_reset"),
            };
            let delta = new_score - old_score;
            let new_version = effective_version + 1;
            conn.execute(
                "INSERT INTO person_affinity(person_id, canonical_scope, score, pinned, version, updated_at, last_interaction_at, last_decay_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?6)
                 ON CONFLICT(person_id, canonical_scope) DO UPDATE SET
                   score = excluded.score,
                   pinned = excluded.pinned,
                   version = excluded.version,
                   updated_at = excluded.updated_at,
                   last_decay_at = excluded.last_decay_at",
                params![
                    person_id,
                    canonical_scope,
                    new_score,
                    i64::from(new_pinned),
                    new_version,
                    now_ms,
                    last_interaction_at,
                ],
            )?;
            conn.execute(
                "INSERT INTO person_affinity_updates(person_id, canonical_scope, interaction_id, delta, old_score, new_score, source, created_at)
                 VALUES(?1, ?2, NULL, ?3, ?4, ?5, ?6, ?7)",
                params![
                    person_id,
                    canonical_scope,
                    delta,
                    old_score,
                    new_score,
                    source,
                    now_ms
                ],
            )?;
            super::audit(
                conn,
                "console",
                source,
                None,
                Some(&format!("{person_id}@{canonical_scope}")),
            )?;
            Ok(Ok(AffinityView {
                score: new_score,
                band: affinity_band(new_score).to_string(),
                pinned: new_pinned,
                version: new_version,
                updated_at: now_ms,
            }))
        })
    }

    /// Full read-only detail of one `(person_id, scope)` card: header, active/pending versions,
    /// full version history, and linked verbatim evidence quotes.
    pub fn person_card_detail(
        &self,
        person_id: &str,
        scope: &str,
    ) -> rusqlite::Result<Option<PersonCardDetail>> {
        let Some(card) = load_card_header(self.conn, person_id, scope)? else {
            return Ok(None);
        };
        load_card_detail(self.conn, card)
    }

    /// Approve or reject the current `pending` version of an impression card.
    pub fn approve_pending_card(
        &self,
        person_id: &str,
        scope: &str,
        approve: bool,
    ) -> rusqlite::Result<Option<PersonCardDetail>> {
        let _ = self.owner;
        super::atomic(self.conn, |conn| {
            let Some(card) = load_card_header(conn, person_id, scope)? else {
                return Ok(None);
            };
            let Some(pending_ver) = card.pending_version else {
                return Ok(None);
            };
            let Some(pending_row) = load_card_version_by_num(conn, card.id, pending_ver)? else {
                return Ok(None);
            };
            let now = super::now_ms();
            if approve {
                // Carry forward any owner_fact lines from the active version that aren't already in pending.
                let active_owner_facts: Vec<ImpressionCardEvidence> = match card.active_version {
                    Some(av) => match load_card_version_by_num(conn, card.id, av)? {
                        Some(v) => load_version_evidence(conn, v.id)?
                            .into_iter()
                            .filter(|e| e.owner_fact && e.superseded_by.is_none())
                            .collect(),
                        None => Vec::new(),
                    },
                    None => Vec::new(),
                };
                let pending_ev = load_version_evidence(conn, pending_row.id)?;
                let missing_facts: Vec<ImpressionCardEvidence> = active_owner_facts
                    .into_iter()
                    .filter(|fact| {
                        !pending_ev
                            .iter()
                            .any(|e| e.owner_fact && e.quote.trim() == fact.quote.trim())
                    })
                    .collect();
                if missing_facts.is_empty() {
                    conn.execute(
                        "UPDATE impression_card_versions SET status='superseded' WHERE card_id=?1 AND status='active'",
                        [card.id],
                    )?;
                    conn.execute(
                        "UPDATE impression_card_versions SET status='active' WHERE id=?1",
                        [pending_row.id],
                    )?;
                    conn.execute(
                        "UPDATE impression_cards SET active_version=?1, pending_version=NULL, updated_at=?2 WHERE id=?3",
                        params![pending_ver, now, card.id],
                    )?;
                } else {
                    let mut lines: Vec<String> = pending_row
                        .summary
                        .lines()
                        .map(str::trim)
                        .filter(|l| !l.is_empty())
                        .map(str::to_string)
                        .collect();
                    for fact in &missing_facts {
                        let q = fact.quote.trim();
                        if !q.is_empty() && !lines.iter().any(|l| l == q) {
                            lines.push(q.to_string());
                        }
                    }
                    let merged_summary = lines.join("\n");
                    let next_ver: i64 = conn.query_row(
                        "SELECT COALESCE(MAX(version), 0) + 1 FROM impression_card_versions WHERE card_id=?1",
                        [card.id],
                        |r| r.get(0),
                    )?;
                    conn.execute(
                        "UPDATE impression_card_versions SET status='superseded' WHERE card_id=?1 AND status IN ('active','pending')",
                        [card.id],
                    )?;
                    conn.execute(
                        "INSERT INTO impression_card_versions(card_id, version, summary, provenance, status, created_at, source_run)
                         VALUES(?1, ?2, ?3, ?4, 'active', ?5, ?6)",
                        params![
                            card.id,
                            next_ver,
                            merged_summary,
                            pending_row.provenance,
                            now,
                            pending_row.source_run,
                        ],
                    )?;
                    let new_ver_id = conn.last_insert_rowid();
                    for ev in pending_ev.into_iter().chain(missing_facts) {
                        conn.execute(
                            "INSERT INTO impression_card_evidence(card_version_id, conversation, scope, message_seq, quote, owner_fact, superseded_by, created_at)
                             VALUES(?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7)",
                            params![
                                new_ver_id,
                                ev.conversation,
                                ev.scope,
                                ev.message_seq,
                                ev.quote,
                                i64::from(ev.owner_fact),
                                ev.created_at,
                            ],
                        )?;
                    }
                    conn.execute(
                        "UPDATE impression_cards SET active_version=?1, pending_version=NULL, updated_at=?2 WHERE id=?3",
                        params![next_ver, now, card.id],
                    )?;
                }
                super::audit(
                    conn,
                    "console",
                    "approve-card",
                    None,
                    Some(&format!("{person_id}@{scope}")),
                )?;
            } else {
                conn.execute(
                    "UPDATE impression_card_versions SET status='superseded' WHERE id=?1",
                    [pending_row.id],
                )?;
                conn.execute(
                    "UPDATE impression_cards SET pending_version=NULL, updated_at=?1 WHERE id=?2",
                    params![now, card.id],
                )?;
                super::audit(
                    conn,
                    "console",
                    "reject-card",
                    None,
                    Some(&format!("{person_id}@{scope}")),
                )?;
            }
            let updated_card = load_card_header(conn, person_id, scope)?
                .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
            load_card_detail(conn, updated_card)
        })
    }

    /// Read-only list of `(owner_id, scope, content)` for non-archived, non-superseded rows.
    pub fn list_memory_contents(
        &self,
        scope_filter: Option<&str>,
    ) -> rusqlite::Result<Vec<(String, String, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT m.owner_id, m.scope, m.content
             FROM memory m
             LEFT JOIN memory_provenance p ON p.memory_id = m.id
             WHERE m.archived = 0 AND p.superseded_by IS NULL",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        let mut out = Vec::new();
        for row in rows {
            let item: (String, String, String) = row?;
            if scope_filter.is_none_or(|s| item.1 == s) {
                out.push(item);
            }
        }
        Ok(out)
    }
}

fn read_card_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ImpressionCard> {
    read_card_row_offset(r, 0)
}

fn read_card_row_offset(r: &rusqlite::Row<'_>, off: usize) -> rusqlite::Result<ImpressionCard> {
    Ok(ImpressionCard {
        id: r.get(off)?,
        person_id: r.get(off + 1)?,
        scope: r.get(off + 2)?,
        active_version: r.get(off + 3)?,
        pending_version: r.get(off + 4)?,
        updated_at: r.get(off + 5)?,
    })
}

fn read_version_row_offset(
    r: &rusqlite::Row<'_>,
    off: usize,
) -> rusqlite::Result<ImpressionCardVersion> {
    Ok(ImpressionCardVersion {
        id: r.get(off)?,
        card_id: r.get(off + 1)?,
        version: r.get(off + 2)?,
        summary: r.get(off + 3)?,
        provenance: r.get(off + 4)?,
        status: r.get(off + 5)?,
        created_at: r.get(off + 6)?,
        source_run: r.get(off + 7)?,
    })
}

fn read_evidence_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ImpressionCardEvidence> {
    Ok(ImpressionCardEvidence {
        id: r.get(0)?,
        card_version_id: r.get(1)?,
        conversation: r.get(2)?,
        scope: r.get(3)?,
        message_seq: r.get(4)?,
        quote: r.get(5)?,
        owner_fact: r.get::<_, i64>(6)? != 0,
        superseded_by: r.get(7)?,
        created_at: r.get(8)?,
    })
}

fn read_dated_event_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<DatedEvent> {
    let participants_json: String = r.get(5)?;
    let sources_json: String = r.get(7)?;
    let participants: Vec<String> = serde_json::from_str(&participants_json).unwrap_or_default();
    let sources: Vec<EventSourceLink> = serde_json::from_str(&sources_json).unwrap_or_default();
    Ok(DatedEvent {
        id: r.get(0)?,
        conversation: r.get(1)?,
        scope: r.get(2)?,
        occurred_at: r.get(3)?,
        saved_at: r.get(4)?,
        participants,
        summary: r.get(6)?,
        sources,
        provenance: r.get(8)?,
        source_kind: r.get(9)?,
        superseded_by: r.get(10)?,
        created_at: r.get(11)?,
    })
}

fn write_dated_event_tx(
    conn: &Connection,
    conversation: &str,
    event: &NewDatedEvent<'_>,
    covered: bool,
) -> rusqlite::Result<i64> {
    let scope = if conversation.starts_with("private:") {
        "private"
    } else {
        "group"
    };
    let occurred_at = event.occurred_at.trim();
    let summary = event.summary.trim();
    if let Some(existing_id) = conn
        .query_row(
            "SELECT id FROM dated_events
             WHERE NOT ?5 AND conversation=?1 AND occurred_at=?2 AND summary=?3 AND source_kind=?4 AND superseded_by IS NULL
             ORDER BY id ASC LIMIT 1",
            params![conversation, occurred_at, summary, event.source_kind, covered],
            |r| r.get::<_, i64>(0),
        )
        .optional()?
    {
        return Ok(existing_id);
    }
    let now = super::now_ms();
    let saved_at = event.saved_at.unwrap_or(now);
    let participants_json =
        serde_json::to_string(event.participants).unwrap_or_else(|_| "[]".to_string());
    let sources_json = serde_json::to_string(event.sources).unwrap_or_else(|_| "[]".to_string());
    conn.execute(
        "INSERT INTO dated_events(conversation, scope, occurred_at, saved_at, participants_json, summary, sources_json, provenance, source_kind, superseded_by, created_at)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL, ?10)",
        params![
            conversation,
            scope,
            occurred_at,
            saved_at,
            participants_json,
            summary,
            sources_json,
            event.provenance,
            event.source_kind,
            now,
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

fn load_card_header(
    conn: &Connection,
    person_id: &str,
    scope: &str,
) -> rusqlite::Result<Option<ImpressionCard>> {
    conn.query_row(
        "SELECT id, person_id, scope, active_version, pending_version, updated_at
         FROM impression_cards WHERE person_id=?1 AND scope=?2",
        params![person_id, scope],
        read_card_row,
    )
    .optional()
}

fn load_card_version_by_num(
    conn: &Connection,
    card_id: i64,
    version: i64,
) -> rusqlite::Result<Option<ImpressionCardVersion>> {
    conn.query_row(
        "SELECT id, card_id, version, summary, provenance, status, created_at, source_run
         FROM impression_card_versions WHERE card_id=?1 AND version=?2",
        params![card_id, version],
        |r| read_version_row_offset(r, 0),
    )
    .optional()
}

fn load_version_evidence(
    conn: &Connection,
    version_id: i64,
) -> rusqlite::Result<Vec<ImpressionCardEvidence>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, card_version_id, conversation, scope, message_seq, quote, owner_fact, superseded_by, created_at
         FROM impression_card_evidence WHERE card_version_id=?1 ORDER BY id ASC",
    )?;
    let rows = stmt
        .query_map([version_id], read_evidence_row)?
        .collect::<rusqlite::Result<Vec<_>>>();
    rows
}

fn load_visible_card_for_version(
    conn: &Connection,
    card_id: i64,
    version_id: i64,
) -> rusqlite::Result<VisibleCard> {
    let card = conn.query_row(
        "SELECT id, person_id, scope, active_version, pending_version, updated_at
         FROM impression_cards WHERE id=?1",
        [card_id],
        read_card_row,
    )?;
    let version = conn.query_row(
        "SELECT id, card_id, version, summary, provenance, status, created_at, source_run
         FROM impression_card_versions WHERE id=?1",
        [version_id],
        |r| read_version_row_offset(r, 0),
    )?;
    let evidence = load_version_evidence(conn, version_id)?;
    Ok(VisibleCard {
        card,
        version,
        evidence,
    })
}

fn load_card_detail(
    conn: &Connection,
    card: ImpressionCard,
) -> rusqlite::Result<Option<PersonCardDetail>> {
    let mut stmt = conn.prepare(
        "SELECT id, card_id, version, summary, provenance, status, created_at, source_run
         FROM impression_card_versions WHERE card_id=?1 ORDER BY version DESC",
    )?;
    let vers: Vec<ImpressionCardVersion> = stmt
        .query_map([card.id], |r| read_version_row_offset(r, 0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut versions = Vec::with_capacity(vers.len());
    let mut active = None;
    let mut pending = None;
    for ver in vers {
        let evidence = load_version_evidence(conn, ver.id)?;
        let item = CardVersionWithEvidence {
            version: ver,
            evidence,
        };
        if card.active_version == Some(item.version.version) && item.version.status == "active" {
            active = Some(item.clone());
        }
        if card.pending_version == Some(item.version.version) && item.version.status == "pending" {
            pending = Some(item.clone());
        }
        versions.push(item);
    }
    let now = super::now_ms();
    let affinity = load_affinity_row(conn, &card.person_id, &card.scope)?
        .map(|row| projected_affinity_view(&row, now))
        .unwrap_or_else(AffinityView::default_neutral);
    Ok(Some(PersonCardDetail {
        card,
        active,
        pending,
        versions,
        affinity,
    }))
}

fn read_affinity_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<PersonAffinity> {
    let score: i32 = r.get(2)?;
    Ok(PersonAffinity {
        person_id: r.get(0)?,
        canonical_scope: r.get(1)?,
        score,
        band: affinity_band(score).to_string(),
        pinned: r.get::<_, i64>(3)? != 0,
        version: r.get(4)?,
        updated_at: r.get(5)?,
        last_interaction_at: r.get(6)?,
        last_decay_at: r.get(7)?,
    })
}

fn load_affinity_row(
    conn: &Connection,
    person_id: &str,
    canonical_scope: &str,
) -> rusqlite::Result<Option<PersonAffinity>> {
    conn.query_row(
        "SELECT person_id, canonical_scope, score, pinned, version, updated_at, last_interaction_at, last_decay_at
         FROM person_affinity
         WHERE person_id = ?1 AND canonical_scope = ?2",
        params![person_id, canonical_scope],
        read_affinity_row,
    )
    .optional()
}

fn decay_periods(row: &PersonAffinity, now_ms: i64) -> i64 {
    let anchor = row.last_interaction_at.max(row.last_decay_at);
    let elapsed = now_ms.saturating_sub(anchor);
    if elapsed <= 0 {
        0
    } else {
        elapsed / AFFINITY_DECAY_PERIOD_MS
    }
}

fn projected_affinity_view(row: &PersonAffinity, now_ms: i64) -> AffinityView {
    let mut score = row.score;
    if !row.pinned && score != DEFAULT_AFFINITY_SCORE {
        let periods = decay_periods(row, now_ms);
        if periods >= 1 {
            let steps = (periods.min(AFFINITY_MAX_SCORE as i64) as i32)
                .min((score - DEFAULT_AFFINITY_SCORE).abs());
            if score > DEFAULT_AFFINITY_SCORE {
                score -= steps;
            } else {
                score += steps;
            }
        }
    }
    AffinityView {
        score,
        band: affinity_band(score).to_string(),
        pinned: row.pinned,
        version: row.version,
        updated_at: row.updated_at,
    }
}

fn apply_decay_to_row_tx(
    conn: &Connection,
    row: &PersonAffinity,
    now_ms: i64,
) -> rusqlite::Result<Option<PersonAffinity>> {
    if row.pinned || row.score == DEFAULT_AFFINITY_SCORE {
        return Ok(None);
    }
    let periods = decay_periods(row, now_ms);
    if periods < 1 {
        return Ok(None);
    }
    let steps = (periods.min(AFFINITY_MAX_SCORE as i64) as i32)
        .min((row.score - DEFAULT_AFFINITY_SCORE).abs());
    if steps <= 0 {
        return Ok(None);
    }
    let old_score = row.score;
    let new_score = if old_score > DEFAULT_AFFINITY_SCORE {
        old_score - steps
    } else {
        old_score + steps
    };
    let delta = new_score - old_score;
    let new_version = row.version + 1;
    let anchor = row.last_interaction_at.max(row.last_decay_at);
    let new_last_decay_at = anchor.saturating_add(periods.saturating_mul(AFFINITY_DECAY_PERIOD_MS));

    conn.execute(
        "UPDATE person_affinity
         SET score = ?1, version = ?2, updated_at = ?3, last_decay_at = ?4
         WHERE person_id = ?5 AND canonical_scope = ?6",
        params![
            new_score,
            new_version,
            now_ms,
            new_last_decay_at,
            row.person_id,
            row.canonical_scope,
        ],
    )?;
    conn.execute(
        "INSERT INTO person_affinity_updates(person_id, canonical_scope, interaction_id, delta, old_score, new_score, source, created_at)
         VALUES(?1, ?2, NULL, ?3, ?4, ?5, 'decay', ?6)",
        params![
            row.person_id,
            row.canonical_scope,
            delta,
            old_score,
            new_score,
            now_ms,
        ],
    )?;

    Ok(Some(PersonAffinity {
        person_id: row.person_id.clone(),
        canonical_scope: row.canonical_scope.clone(),
        score: new_score,
        band: affinity_band(new_score).to_string(),
        pinned: row.pinned,
        version: new_version,
        updated_at: now_ms,
        last_interaction_at: row.last_interaction_at,
        last_decay_at: new_last_decay_at,
    }))
}

fn is_evidence_visible(
    reader_key: &str,
    is_owner: bool,
    scope_acl: &super::ReaderScope,
    conversation: &str,
    ev_scope: &str,
) -> bool {
    if is_owner {
        return true;
    }
    if ev_scope == "private" || conversation.starts_with("private:") {
        return conversation == reader_key && super::private_peer(reader_key).is_some();
    }
    scope_acl.allow_all || scope_acl.ids.iter().any(|id| id == conversation)
}

fn is_card_visible_to_reader(
    reader_key: &str,
    is_owner: bool,
    scope_acl: &super::ReaderScope,
    card: &ImpressionCard,
    evidence: &[ImpressionCardEvidence],
) -> bool {
    if card.scope.starts_with("private:") {
        if !is_evidence_visible(reader_key, is_owner, scope_acl, &card.scope, "private") {
            return false;
        }
    } else if card.scope.starts_with("group:") {
        if !is_evidence_visible(reader_key, is_owner, scope_acl, &card.scope, "group") {
            return false;
        }
    } else if card.scope == "private" && !is_owner {
        // A legacy private card has no peer encoded in its scope. Only active
        // private evidence from the reader's own session can establish that peer.
        if !evidence.iter().any(|ev| {
            ev.superseded_by.is_none()
                && ev.conversation == reader_key
                && super::private_peer(reader_key).is_some()
        }) {
            return false;
        }
    }

    evidence
        .iter()
        .filter(|ev| ev.superseded_by.is_none())
        .all(|ev| is_evidence_visible(reader_key, is_owner, scope_acl, &ev.conversation, &ev.scope))
}

fn load_active_owner_facts_for_card(
    conn: &Connection,
    card: Option<&ImpressionCard>,
) -> rusqlite::Result<Vec<ImpressionCardEvidence>> {
    let Some(card) = card else {
        return Ok(Vec::new());
    };
    let Some(av) = card.active_version else {
        return Ok(Vec::new());
    };
    let Some(ver) = load_card_version_by_num(conn, card.id, av)? else {
        return Ok(Vec::new());
    };
    Ok(load_version_evidence(conn, ver.id)?
        .into_iter()
        .filter(|ev| ev.owner_fact && ev.superseded_by.is_none())
        .collect())
}

fn load_superseded_owner_fact_quotes(
    conn: &Connection,
    card_id: i64,
) -> rusqlite::Result<std::collections::HashSet<String>> {
    let mut stmt = conn.prepare_cached(
        "SELECT DISTINCT e.quote
         FROM impression_card_evidence e
         JOIN impression_card_versions v ON v.id = e.card_version_id
         WHERE v.card_id = ?1 AND e.owner_fact = 1 AND e.superseded_by IS NOT NULL",
    )?;
    let quotes = stmt
        .query_map([card_id], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(quotes.into_iter().map(|q| q.trim().to_string()).collect())
}

fn write_card_version_tx(
    conn: &Connection,
    write: &DigestCardWrite<'_>,
) -> rusqlite::Result<Option<VisibleCard>> {
    let now = super::now_ms();
    let existing = load_card_header(conn, write.person_id, write.scope)?;
    let active_owner_facts = load_active_owner_facts_for_card(conn, existing.as_ref())?;
    if write.clear_active {
        let Some(card) = existing else {
            return Ok(None);
        };
        for &ev_id in write.superseded_evidence_ids {
            conn.execute(
                "UPDATE impression_card_evidence SET superseded_by=0 WHERE id=?1 AND owner_fact=0 AND superseded_by IS NULL",
                [ev_id],
            )?;
        }
        if !active_owner_facts.is_empty() {
            return Ok(None);
        }
        if let Some(av) = card.active_version {
            if let Some(ver) = load_card_version_by_num(conn, card.id, av)? {
                conn.execute(
                    "UPDATE impression_card_versions SET status='superseded' WHERE id=?1",
                    [ver.id],
                )?;
            }
        }
        conn.execute(
            "UPDATE impression_cards SET active_version=NULL, updated_at=?1 WHERE id=?2",
            params![now, card.id],
        )?;
        return Ok(None);
    }

    let card_id = match existing {
        Some(card) => card.id,
        None => {
            conn.execute(
                "INSERT INTO impression_cards(person_id, scope, active_version, pending_version, updated_at)
                 VALUES(?1, ?2, NULL, NULL, ?3)",
                params![write.person_id, write.scope, now],
            )?;
            conn.last_insert_rowid()
        }
    };
    let superseded_owner_quotes =
        if active_owner_facts.is_empty() && write.evidence.iter().all(|e| !e.owner_fact) {
            std::collections::HashSet::new()
        } else {
            load_superseded_owner_fact_quotes(conn, card_id)?
        };
    let active_owner_quotes: std::collections::HashSet<String> = active_owner_facts
        .iter()
        .map(|ev| ev.quote.trim().to_string())
        .filter(|q| !q.is_empty())
        .collect();

    let mut merged_evidence: Vec<CardEvidenceInput> = Vec::new();
    let mut seen_owner_quotes: std::collections::HashSet<String> = std::collections::HashSet::new();
    for fact in &active_owner_facts {
        let q = fact.quote.trim().to_string();
        if !q.is_empty() && seen_owner_quotes.insert(q.clone()) {
            merged_evidence.push(CardEvidenceInput {
                conversation: fact.conversation.clone(),
                scope: fact.scope.clone(),
                message_seq: fact.message_seq,
                quote: q,
                owner_fact: true,
            });
        }
    }
    for ev in write.evidence {
        if ev.owner_fact {
            let q = ev.quote.trim().to_string();
            if q.is_empty()
                || seen_owner_quotes.contains(&q)
                || (!active_owner_quotes.contains(&q) && superseded_owner_quotes.contains(&q))
            {
                continue;
            }
            seen_owner_quotes.insert(q);
        }
        merged_evidence.push(ev.clone());
    }

    let mut summary_lines: Vec<String> = write
        .summary
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .filter(|l| active_owner_quotes.contains(*l) || !superseded_owner_quotes.contains(*l))
        .map(str::to_string)
        .collect();
    let mut prefix_owner_lines: Vec<String> = Vec::new();
    for fact in &active_owner_facts {
        let q = fact.quote.trim();
        if !q.is_empty()
            && !summary_lines.iter().any(|l| l == q)
            && !prefix_owner_lines.iter().any(|l| l == q)
        {
            prefix_owner_lines.push(q.to_string());
        }
    }
    prefix_owner_lines.extend(summary_lines);
    summary_lines = prefix_owner_lines;
    let merged_summary = summary_lines.join("\n");
    let merged_provenance =
        if !merged_evidence.is_empty() && merged_evidence.iter().all(|e| e.owner_fact) {
            "owner_fact"
        } else {
            write.provenance
        };

    let next_version: i64 = conn.query_row(
        "SELECT COALESCE(MAX(version), 0) + 1 FROM impression_card_versions WHERE card_id=?1",
        [card_id],
        |r| r.get(0),
    )?;
    let status = if write.pending { "pending" } else { "active" };
    if write.pending {
        conn.execute(
            "UPDATE impression_card_versions SET status='superseded' WHERE card_id=?1 AND status='pending'",
            [card_id],
        )?;
    } else {
        conn.execute(
            "UPDATE impression_card_versions SET status='superseded' WHERE card_id=?1 AND status='active'",
            [card_id],
        )?;
    }
    conn.execute(
        "INSERT INTO impression_card_versions(card_id, version, summary, provenance, status, created_at, source_run)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            card_id,
            next_version,
            merged_summary,
            merged_provenance,
            status,
            now,
            write.source_run,
        ],
    )?;
    let version_id = conn.last_insert_rowid();
    for ev in &merged_evidence {
        conn.execute(
            "INSERT INTO impression_card_evidence(card_version_id, conversation, scope, message_seq, quote, owner_fact, superseded_by, created_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7)",
            params![
                version_id,
                ev.conversation,
                ev.scope,
                ev.message_seq,
                ev.quote,
                i64::from(ev.owner_fact),
                now,
            ],
        )?;
    }
    for &ev_id in write.superseded_evidence_ids {
        conn.execute(
            "UPDATE impression_card_evidence SET superseded_by=?1 WHERE id=?2 AND owner_fact=0 AND superseded_by IS NULL",
            params![version_id, ev_id],
        )?;
    }
    if write.pending {
        conn.execute(
            "UPDATE impression_cards SET pending_version=?1, updated_at=?2 WHERE id=?3",
            params![next_version, now, card_id],
        )?;
    } else {
        conn.execute(
            "UPDATE impression_cards SET active_version=?1, updated_at=?2 WHERE id=?3",
            params![next_version, now, card_id],
        )?;
    }
    load_visible_card_for_version(conn, card_id, version_id).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWNER: &str = "private:9";

    /// Rows 1 group:1 (group), 2 private:2 (private), 3 group:3 (group), 4 the owner's private row.
    /// ACL: group:1 reads group:3; group:7 holds a wildcard grant.
    fn store(owner: Option<&str>) -> MemoryStore {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(include_str!("../spec/memory-schema.sql"))
            .unwrap();
        for (owner_id, scope) in [
            ("group:1", "group"),
            ("private:2", "private"),
            ("group:3", "group"),
            (OWNER, "private"),
        ] {
            crate::write_memory(
                &conn,
                &MemoryInput {
                    owner_type: "session",
                    owner_id,
                    scope,
                    kind: "fact",
                    subject: None,
                    content: &format!("needle {owner_id}"),
                    tags: None,
                    source: "fixture",
                    importance: 0.5,
                },
            )
            .unwrap();
        }
        conn.execute_batch("INSERT INTO memory_acl(reader_type,reader_id,read_type,read_id,level,created_at) VALUES
            ('session','group:1','session','group:3','read',1),
            ('session','group:7','*','*','read',1);").unwrap();
        MemoryStore::from_connection(conn, owner.map(str::to_string))
    }

    fn visible(store: &MemoryStore, reader: &str) -> Vec<i64> {
        let mut ids: Vec<i64> = store
            .for_reader(reader)
            .search("needle", &[], 50)
            .unwrap()
            .into_iter()
            .map(|h| h.id)
            .collect();
        ids.sort();
        ids
    }

    fn exists(store: &MemoryStore, id: i64) -> bool {
        store
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM memory WHERE id=?1)",
                [id],
                |r| r.get(0),
            )
            .unwrap()
    }

    #[test]
    fn group_digest_cannot_select_or_archive_a_private_row() {
        let store =
            MemoryStore::open_prepared(Connection::open_in_memory().unwrap(), None).unwrap();
        store
            .conn()
            .execute_batch(
                "INSERT INTO memory(owner_type,owner_id,scope,kind,content,source,created_at)
             VALUES('session','group:1','private','inference','note','fixture',1);",
            )
            .unwrap();
        let reader = store.for_reader("group:1");
        let before = reader.active_memories_for_hygiene().unwrap();
        let written = reader
            .write_digest_with_hygiene(
                "msg",
                0,
                1,
                (0, 0),
                &[NewMemory {
                    owner_type: "session",
                    scope: None,
                    kind: "inference",
                    subject: None,
                    content: "note",
                    tags: None,
                    source: "fixture",
                    importance: 0.8,
                }],
                &[],
                &[],
                &[DigestMemorySupersession {
                    old_memory_id: 1,
                    replacement_memory_index: None,
                }],
            )
            .unwrap()
            .unwrap();
        assert!(before.is_empty());
        assert_ne!(written[0].id, 1);
        let archived: bool = store
            .conn()
            .query_row("SELECT archived FROM memory WHERE id=1", [], |r| r.get(0))
            .unwrap();
        assert!(!archived);
    }

    #[test]
    fn correction_history_never_exposes_a_private_group_row() {
        let store =
            MemoryStore::open_prepared(Connection::open_in_memory().unwrap(), None).unwrap();
        store.conn().execute_batch(
            "INSERT INTO memory(owner_type, owner_id, scope, kind, content, source, created_at, archived)
             VALUES ('session','group:1','private','fact','original','fixture',1,1),
                    ('session','group:1','group','fact','replacement','fixture',2,0);
             INSERT INTO memory_provenance(memory_id,superseded_by) VALUES(1,2);",
        ).unwrap();
        let reader = store.for_reader("group:1");
        assert!(reader.correction_history(1).unwrap().is_none());
        store
            .conn()
            .execute("UPDATE memory SET scope='group' WHERE id=1", [])
            .unwrap();
        assert_eq!(
            reader.correction_history(1).unwrap().unwrap()["content"],
            "original"
        );
    }

    #[test]
    fn private_evidence_and_events_require_a_private_reader() {
        let store =
            MemoryStore::open_prepared(Connection::open_in_memory().unwrap(), Some(OWNER.into()))
                .unwrap();
        store.conn().execute_batch(
            "INSERT INTO impression_cards(id,person_id,scope,active_version,updated_at)
             VALUES(1,'44','private',1,1);
             INSERT INTO impression_card_versions(id,card_id,version,summary,provenance,status,created_at)
             VALUES(1,1,1,'note','inference','active',1);
             INSERT INTO impression_card_evidence(card_version_id,conversation,scope,quote,created_at)
             VALUES(1,'group:7','group','evidence',1);
             INSERT INTO dated_events(conversation,scope,occurred_at,saved_at,participants_json,
                                      summary,sources_json,provenance,source_kind,created_at)
             VALUES('group:7','private','fixture',1,'[]','event','[]','fact','digest',1);",
        ).unwrap();
        let group = store.for_reader("group:7");
        let owner = store.for_reader(OWNER);
        assert_eq!(owner.visible_cards().unwrap().len(), 1);
        assert_eq!(owner.dated_events(None, 1).unwrap().len(), 1);
        assert!(group.dated_events(None, 1).unwrap().is_empty());
        assert!(group.visible_cards().unwrap().is_empty());
        store
            .conn()
            .execute_batch(
                "UPDATE impression_cards SET scope='group:7';
             UPDATE impression_card_evidence SET scope='private';",
            )
            .unwrap();
        assert!(group.visible_cards().unwrap().is_empty());
        store
            .conn()
            .execute("UPDATE impression_card_evidence SET scope='group'", [])
            .unwrap();
        assert_eq!(group.visible_cards().unwrap().len(), 1);
    }

    #[test]
    fn private_rule_hides_other_private_rows_even_with_wildcard_grant() {
        let store = store(Some(OWNER));
        assert_eq!(visible(&store, "group:7"), vec![1, 3]);
        let reader = store.for_reader("group:7");
        assert_eq!(reader.index(12).unwrap().0, 2);
        assert_eq!(reader.forget(2).unwrap(), None);
        assert_eq!(reader.forget(4).unwrap(), None);
        assert!(exists(&store, 2) && exists(&store, 4));
        assert_eq!(
            visible(&store, "private:2"),
            vec![2],
            "a private conversation reads only its own private rows"
        );
    }

    #[test]
    fn scope_rule_limits_reader_to_its_rows_and_grants() {
        let store = store(Some(OWNER));
        assert_eq!(visible(&store, "group:1"), vec![1, 3]);
        assert_eq!(visible(&store, "group:3"), vec![3]);
        let reader = store.for_reader("group:3");
        assert_eq!(reader.index(12).unwrap().0, 1);
        assert_eq!(reader.forget(1).unwrap(), None);
        assert!(exists(&store, 1));
        assert_eq!(reader.forget(3).unwrap(), Some(true));
        assert!(!exists(&store, 3));
    }

    #[test]
    fn owner_rule_reads_everything_only_for_the_configured_owner() {
        let owned = store(Some(OWNER));
        assert_eq!(visible(&owned, OWNER), vec![1, 2, 3, 4]);
        assert_eq!(owned.for_reader(OWNER).index(12).unwrap().0, 4);
        assert_eq!(owned.for_reader(OWNER).forget(2).unwrap(), Some(true));
        let unowned = store(None);
        assert_eq!(
            visible(&unowned, OWNER),
            vec![4],
            "without a configured owner it is an ordinary private reader"
        );
        assert_eq!(unowned.for_reader(OWNER).forget(2).unwrap(), None);
    }

    #[test]
    fn writes_belong_to_the_reader_conversation() {
        let store = store(Some(OWNER));
        let new = |scope: Option<&'static str>| NewMemory {
            owner_type: "session",
            scope,
            kind: "fact",
            subject: None,
            content: "written",
            tags: None,
            source: "fixture",
            importance: 0.5,
        };
        let group = store.for_reader("group:3").write(&new(None)).unwrap();
        let private = store.for_reader("private:2").write(&new(None)).unwrap();
        let row = |id: i64| -> (String, String) {
            store
                .conn
                .query_row(
                    "SELECT owner_id, scope FROM memory WHERE id=?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap()
        };
        assert_eq!(row(group.id), ("group:3".to_string(), "group".to_string()));
        assert_eq!(
            row(private.id),
            ("private:2".to_string(), "private".to_string())
        );
    }

    #[test]
    fn digest_write_commits_memories_with_its_cursor_and_refuses_a_moved_cursor() {
        let store = store(Some(OWNER));
        store.conn.execute_batch(crate::DIGEST_CURSOR_V2).unwrap();
        let new = |content: &'static str| NewMemory {
            owner_type: "session",
            scope: None,
            kind: "inference",
            subject: Some("s"),
            content,
            tags: None,
            source: "digest:group:3:msg:1-4",
            importance: 0.5,
        };
        let reader = store.for_reader("group:3");
        assert_eq!(reader.digest_cursor("msg").unwrap(), None);
        assert_eq!(
            reader
                .write_digest("msg", 0, 4, (7, 3), &[new("digested")])
                .unwrap()
                .map(|w| w.len()),
            Some(1)
        );
        let stored = reader.digest_cursor("msg").unwrap().unwrap();
        assert_eq!(
            (
                stored.through,
                stored.replies_ms,
                stored.replies_seq,
                stored.failed_at
            ),
            (4, 7, 3, 0)
        );
        assert!(
            reader
                .write_digest("msg", 0, 9, (7, 3), &[new("stale")])
                .unwrap()
                .is_none(),
            "a stale expected cursor writes nothing"
        );
        let rows: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM memory WHERE source LIKE 'digest:%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rows, 1);
        reader.digest_failed("msg").unwrap();
        let failed = reader.digest_cursor("msg").unwrap().unwrap();
        assert!(
            failed.through == 4 && failed.failed_at > 0,
            "a failure keeps the progress: {failed:?}"
        );
        assert_eq!(
            reader
                .write_digest("msg", 4, 6, (8, 1), &[])
                .unwrap()
                .map(|w| w.len()),
            Some(0)
        );
        assert_eq!(
            reader
                .digest_cursor("msg")
                .unwrap()
                .map(|c| (c.through, c.failed_at)),
            Some((6, 0)),
            "a success clears the failure"
        );
        assert_eq!(
            store.for_reader("group:1").digest_cursor("msg").unwrap(),
            None,
            "cursors are per conversation"
        );
        assert_eq!(
            reader.digest_cursor("inbound").unwrap(),
            None,
            "cursors are per sequence space"
        );
    }

    #[test]
    fn a_fault_after_the_memory_insert_rolls_back_the_memories_and_the_cursor() {
        let store = store(Some(OWNER));
        store.conn.execute_batch(crate::DIGEST_CURSOR_V2).unwrap();
        let new = |content: &'static str| NewMemory {
            owner_type: "session",
            scope: None,
            kind: "inference",
            subject: Some("s"),
            content,
            tags: None,
            source: "digest:group:3:msg:1-4",
            importance: 0.5,
        };
        let reader = store.for_reader("group:3");
        reader
            .write_digest("msg", 0, 4, (0, 0), &[new("kept")])
            .unwrap();
        let counts = || -> (i64, i64) {
            (
                store
                    .conn
                    .query_row(
                        "SELECT count(*) FROM memory WHERE source LIKE 'digest:%'",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap(),
                store
                    .conn
                    .query_row("SELECT count(*) FROM memory_fts", [], |r| r.get(0))
                    .unwrap(),
            )
        };
        let before = counts();
        // The cursor statement fails after this digest's memory rows were inserted.
        store.conn.execute_batch("CREATE TEMP TRIGGER digest_fault_insert BEFORE INSERT ON digest_cursor BEGIN SELECT RAISE(ABORT, 'injected'); END;
            CREATE TEMP TRIGGER digest_fault_update BEFORE UPDATE ON digest_cursor BEGIN SELECT RAISE(ABORT, 'injected'); END;").unwrap();
        assert!(reader
            .write_digest("msg", 4, 9, (0, 0), &[new("lost one"), new("lost two")])
            .is_err());
        assert_eq!(counts(), before, "a failed cursor commit kept memory rows");
        assert_eq!(
            reader.digest_cursor("msg").unwrap().map(|c| c.through),
            Some(4),
            "a failed commit moved the cursor"
        );
    }

    #[test]
    fn pre_v3_from_connection_guards_correction_history_and_archive() {
        let store = store(Some(OWNER));
        assert_eq!(store.for_reader(OWNER).correction_history(1).unwrap(), None);
        assert!(store.admin().archive(1, true, "fixture").unwrap());
        assert!(store.admin().archive(1, false, "fixture").unwrap());
    }

    #[test]
    fn rewriting_an_archived_message_reports_its_archived_state() {
        let store =
            MemoryStore::open_prepared(Connection::open_in_memory().unwrap(), Some(OWNER.into()))
                .unwrap();
        let reader = store.for_reader(OWNER);
        let msg = || VerifiedMessage {
            id: "msg-1",
            text: "我喜欢热茶",
            author_id: "9",
            position: (10, 0),
        };
        let first = reader.write_message(msg(), None).unwrap().unwrap();
        assert_eq!(
            first,
            UpsertOutcome {
                id: 1,
                deduped: false,
                archived: false
            }
        );

        assert!(store.admin().archive(first.id, true, "console").unwrap());
        let while_archived = reader.write_message(msg(), None).unwrap().unwrap();
        assert_eq!(
            while_archived,
            UpsertOutcome {
                id: first.id,
                deduped: true,
                archived: true
            }
        );
        assert!(reader.search("热茶", &[], 10).unwrap().is_empty());

        assert!(store.admin().archive(first.id, false, "console").unwrap());
        let after_unarchive = reader.write_message(msg(), None).unwrap().unwrap();
        assert_eq!(
            after_unarchive,
            UpsertOutcome {
                id: first.id,
                deduped: true,
                archived: false
            }
        );
        assert_eq!(reader.search("热茶", &[], 10).unwrap().len(), 1);
    }

    #[test]
    fn retrying_an_archived_correction_reports_archived_and_refuses_new_supersession() {
        let store =
            MemoryStore::open_prepared(Connection::open_in_memory().unwrap(), Some(OWNER.into()))
                .unwrap();
        let reader = store.for_reader(OWNER);
        let first = reader
            .write_message(
                VerifiedMessage {
                    id: "m1",
                    text: "热茶",
                    author_id: "9",
                    position: (10, 0),
                },
                None,
            )
            .unwrap()
            .unwrap();
        let second_msg = || VerifiedMessage {
            id: "m2",
            text: "冷茶",
            author_id: "9",
            position: (11, 0),
        };
        let second = reader
            .write_message(second_msg(), Some(first.id))
            .unwrap()
            .unwrap();
        assert_eq!(
            second,
            UpsertOutcome {
                id: 2,
                deduped: false,
                archived: false
            }
        );

        assert!(store.admin().archive(second.id, true, "console").unwrap());
        let retried = reader
            .write_message(second_msg(), Some(first.id))
            .unwrap()
            .unwrap();
        assert_eq!(
            retried,
            UpsertOutcome {
                id: second.id,
                deduped: true,
                archived: true
            }
        );

        let third = reader
            .write_message(
                VerifiedMessage {
                    id: "m3",
                    text: "乌龙茶",
                    author_id: "9",
                    position: (12, 0),
                },
                None,
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            reader.write_message(second_msg(), Some(third.id)).unwrap(),
            None,
            "an archived message cannot supersede a fresh memory"
        );
    }

    #[test]
    fn memory_store_record_hits_increments_delivered_rows_only() {
        let store =
            MemoryStore::open_prepared(Connection::open_in_memory().unwrap(), None).unwrap();
        let reader = store.for_reader("group:1");
        let first = reader
            .write(&NewMemory {
                owner_type: "session",
                scope: Some("group"),
                kind: "fact",
                subject: None,
                content: "alpha tea preference",
                tags: None,
                source: "fixture",
                importance: 0.5,
            })
            .unwrap()
            .id;
        let second = reader
            .write(&NewMemory {
                owner_type: "session",
                scope: Some("group"),
                kind: "fact",
                subject: None,
                content: "beta coffee preference",
                tags: None,
                source: "fixture",
                importance: 0.5,
            })
            .unwrap()
            .id;

        store.record_hits(&[]).unwrap();
        let before = super::super::recall(&reader, "preference", None, 5, &[]).unwrap();
        assert_eq!(before.len(), 2);
        assert!(before
            .iter()
            .all(|h| h.hits == 0 && h.last_used_at.is_none()));

        store.record_hits(&[first]).unwrap();
        let after = super::super::recall(&reader, "preference", None, 5, &[]).unwrap();
        let hit_first = after.iter().find(|h| h.id == first).unwrap();
        let hit_second = after.iter().find(|h| h.id == second).unwrap();
        assert_eq!(hit_first.hits, 1, "delivered memory hit must increment");
        assert!(
            hit_first.last_used_at.is_some(),
            "delivered memory must record last_used_at"
        );
        assert_eq!(
            hit_second.hits, 0,
            "undelivered memory hit must remain zero"
        );
        assert!(hit_second.last_used_at.is_none());
    }

    #[test]
    fn impression_card_intersection_visibility_hides_card_with_any_private_evidence_from_groups() {
        let store =
            MemoryStore::open_prepared(Connection::open_in_memory().unwrap(), Some(OWNER.into()))
                .unwrap();
        store
            .admin()
            .grant("session", "group:7", "*", "*", "read", "fixture")
            .unwrap();

        // Card A in group:1 with purely group:1 evidence -> visible to group:1, group:7 (wildcard), and owner; hidden from group:3.
        store
            .for_reader("group:1")
            .save_card_version(&DigestCardWrite {
                person_id: "1001",
                scope: "group:1",
                summary: "喜欢打羽毛球",
                provenance: "inference",
                pending: false,
                source_run: Some("digest:1"),
                evidence: &[CardEvidenceInput {
                    conversation: "group:1".into(),
                    scope: "group".into(),
                    message_seq: Some(10),
                    quote: "周末打羽毛球".into(),
                    owner_fact: false,
                }],
                superseded_evidence_ids: &[],
                clear_active: false,
            })
            .unwrap();

        // Card B in group:1 with BOTH group:1 evidence AND private:9 evidence -> suppressed in group:1 AND group:7 (even with wildcard!), visible ONLY to owner!
        store
            .for_reader("group:1")
            .save_card_version(&DigestCardWrite {
                person_id: "1002",
                scope: "group:1",
                summary: "私下提到想辞职",
                provenance: "inference",
                pending: false,
                source_run: Some("digest:1"),
                evidence: &[
                    CardEvidenceInput {
                        conversation: "group:1".into(),
                        scope: "group".into(),
                        message_seq: Some(11),
                        quote: "今天好累".into(),
                        owner_fact: false,
                    },
                    CardEvidenceInput {
                        conversation: OWNER.into(),
                        scope: "private".into(),
                        message_seq: Some(4),
                        quote: "他私下跟我说想辞职".into(),
                        owner_fact: false,
                    },
                ],
                superseded_evidence_ids: &[],
                clear_active: false,
            })
            .unwrap();

        let g1 = store.for_reader("group:1").visible_cards().unwrap();
        assert_eq!(g1.len(), 1);
        assert_eq!(g1[0].card.person_id, "1001");

        let g7 = store.for_reader("group:7").visible_cards().unwrap();
        assert_eq!(
            g7.len(),
            1,
            "wildcard group must never see private-evidence card"
        );
        assert_eq!(g7[0].card.person_id, "1001");

        let g3 = store.for_reader("group:3").visible_cards().unwrap();
        assert!(g3.is_empty(), "ungranted group cannot see group:1 card");

        let owner_cards = store.for_reader(OWNER).visible_cards().unwrap();
        assert_eq!(owner_cards.len(), 2, "owner sees all visible cards");
    }

    #[test]
    fn impression_card_owner_correction_creates_owner_fact_without_deleting_prior_inference() {
        let store =
            MemoryStore::open_prepared(Connection::open_in_memory().unwrap(), Some(OWNER.into()))
                .unwrap();
        store
            .for_reader("group:1")
            .save_card_version(&DigestCardWrite {
                person_id: "1001",
                scope: "group:1",
                summary: "喜欢喝黑咖啡\n周末常去爬山",
                provenance: "inference",
                pending: false,
                source_run: Some("digest:1"),
                evidence: &[
                    CardEvidenceInput {
                        conversation: "group:1".into(),
                        scope: "group".into(),
                        message_seq: Some(1),
                        quote: "喜欢喝黑咖啡".into(),
                        owner_fact: false,
                    },
                    CardEvidenceInput {
                        conversation: "group:1".into(),
                        scope: "group".into(),
                        message_seq: Some(2),
                        quote: "周末常去爬山".into(),
                        owner_fact: false,
                    },
                ],
                superseded_evidence_ids: &[],
                clear_active: false,
            })
            .unwrap();

        let corrected = store
            .correct_card_line(
                "1001",
                "group:1",
                Some("喜欢喝黑咖啡"),
                "其实只喝拿铁，不喝黑咖啡",
                Some("owner:console"),
            )
            .unwrap();
        assert_eq!(corrected.version.version, 2);
        assert_eq!(corrected.version.provenance, "owner_fact");
        assert_eq!(corrected.version.status, "active");
        assert_eq!(
            corrected.version.summary,
            "其实只喝拿铁，不喝黑咖啡\n周末常去爬山"
        );
        assert!(corrected
            .evidence
            .iter()
            .any(|e| e.owner_fact && e.quote == "其实只喝拿铁，不喝黑咖啡"));

        let detail = store
            .admin()
            .person_card_detail("1001", "group:1")
            .unwrap()
            .unwrap();
        assert_eq!(
            detail.versions.len(),
            2,
            "prior inference version must be preserved"
        );
        let v1 = detail
            .versions
            .iter()
            .find(|v| v.version.version == 1)
            .unwrap();
        assert_eq!(v1.version.status, "superseded");
        assert_eq!(v1.version.provenance, "inference");
        assert!(
            v1.evidence
                .iter()
                .any(|e| e.quote == "喜欢喝黑咖啡" && e.superseded_by.is_some()),
            "prior inference evidence must be marked superseded_by without deletion: {:?}",
            v1.evidence
        );
    }

    #[test]
    fn impression_card_pending_approval_and_rejection_preserve_active_and_owner_facts() {
        let store =
            MemoryStore::open_prepared(Connection::open_in_memory().unwrap(), Some(OWNER.into()))
                .unwrap();
        store
            .correct_card_line("9", OWNER, None, "对芒果过敏", Some("owner:console"))
            .unwrap();

        // Pending update arrives via digest (manual approval).
        store
            .for_reader(OWNER)
            .save_card_version(&DigestCardWrite {
                person_id: "9",
                scope: OWNER,
                summary: "对芒果过敏\n最近在学 Rust",
                provenance: "inference",
                pending: true,
                source_run: Some("digest:2"),
                evidence: &[
                    CardEvidenceInput {
                        conversation: OWNER.into(),
                        scope: "private".into(),
                        message_seq: None,
                        quote: "对芒果过敏".into(),
                        owner_fact: true,
                    },
                    CardEvidenceInput {
                        conversation: OWNER.into(),
                        scope: "private".into(),
                        message_seq: Some(8),
                        quote: "今天在学 Rust".into(),
                        owner_fact: false,
                    },
                ],
                superseded_evidence_ids: &[],
                clear_active: false,
            })
            .unwrap();

        let active_before = store
            .for_reader(OWNER)
            .visible_card_for_person("9", Some(OWNER))
            .unwrap()
            .unwrap();
        assert_eq!(active_before.version.version, 1);
        assert_eq!(active_before.version.summary, "对芒果过敏");

        // Approve promotes pending to active.
        let detail = store
            .admin()
            .approve_pending_card("9", OWNER, true)
            .unwrap()
            .unwrap();
        assert_eq!(detail.card.active_version, Some(2));
        assert_eq!(detail.card.pending_version, None);

        // Next pending update rejected leaves active unchanged.
        store
            .for_reader(OWNER)
            .save_card_version(&DigestCardWrite {
                person_id: "9",
                scope: OWNER,
                summary: "对芒果过敏\n错误的推测",
                provenance: "inference",
                pending: true,
                source_run: Some("digest:3"),
                evidence: &[CardEvidenceInput {
                    conversation: OWNER.into(),
                    scope: "private".into(),
                    message_seq: Some(9),
                    quote: "推测".into(),
                    owner_fact: false,
                }],
                superseded_evidence_ids: &[],
                clear_active: false,
            })
            .unwrap();
        let after_reject = store
            .admin()
            .approve_pending_card("9", OWNER, false)
            .unwrap()
            .unwrap();
        assert_eq!(after_reject.card.active_version, Some(2));
        assert_eq!(after_reject.card.pending_version, None);
    }

    #[test]
    fn digest_releases_only_proven_unsent_reservations() {
        let store =
            MemoryStore::open_prepared(Connection::open_in_memory().unwrap(), None).unwrap();
        let day = "a";
        assert!(store.reserve_digest(day, "sent", 40, 100).unwrap());
        assert!(store.reserve_digest(day, "withheld", 60, 100).unwrap());
        assert!(!store.reserve_digest(day, "blocked", 1, 100).unwrap());
        store.release_digest(day, "withheld").unwrap();
        assert!(store.reserve_digest(day, "replacement", 60, 100).unwrap());
        store.settle_digest(day, "sent", 20).unwrap();
        store.release_digest(day, "sent").unwrap();
        assert_eq!(store.digest_token_usage(day).unwrap(), 20);
        assert!(!store.reserve_digest(day, "over", 21, 100).unwrap());
        assert!(store.reserve_digest(day, "remaining", 20, 100).unwrap());
    }

    #[test]
    fn digest_token_usage_tracks_per_day_totals() {
        let store =
            MemoryStore::open_prepared(Connection::open_in_memory().unwrap(), None).unwrap();
        assert_eq!(store.digest_token_usage("2026-12-01").unwrap(), 0);
        assert_eq!(
            store.add_digest_token_usage("2026-12-01", 1200).unwrap(),
            1200
        );
        assert_eq!(
            store.add_digest_token_usage("2026-12-01", 800).unwrap(),
            2000
        );
        assert_eq!(store.digest_token_usage("2026-12-02").unwrap(), 0);
    }

    #[test]
    fn dated_events_enforce_reader_scope_hide_superseded_and_separate_occurred_at_from_saved_at() {
        let store =
            MemoryStore::open_prepared(Connection::open_in_memory().unwrap(), Some(OWNER.into()))
                .unwrap();
        // Grant wildcard ACL to group:7 to prove private dated_events STILL stay private.
        store
            .admin()
            .grant("session", "group:7", "*", "*", "read", "test")
            .unwrap();
        // Grant group:1 read access to group:3.
        store
            .admin()
            .grant("session", "group:1", "session", "group:3", "read", "test")
            .unwrap();

        let p_owner = vec!["9".to_string(), "小鲸鱼".to_string()];
        let s_owner = vec![EventSourceLink {
            conversation: OWNER.to_string(),
            message_seq: Some(11),
            message_id: Some("m-11".to_string()),
            quote: Some("去年冬天一起看海".to_string()),
        }];
        let owner_ev_id = store
            .for_reader(OWNER)
            .write_dated_event(&NewDatedEvent {
                occurred_at: "2025-12-20",
                saved_at: Some(1_765_000_000_000),
                participants: &p_owner,
                summary: "管理员私聊约定看海",
                sources: &s_owner,
                provenance: "owner_fact",
                source_kind: "live_note",
            })
            .unwrap();

        let p_other_priv = vec!["2".to_string()];
        store
            .for_reader("private:2")
            .write_dated_event(&NewDatedEvent {
                occurred_at: "2026-01-05",
                saved_at: Some(1_767_000_000_000),
                participants: &p_other_priv,
                summary: "private:2 的秘密事件",
                sources: &[],
                provenance: "fact",
                source_kind: "live_note",
            })
            .unwrap();

        let p_group3 = vec!["1001".to_string(), "1002".to_string()];
        let old_g3_id = store
            .for_reader("group:3")
            .write_dated_event(&NewDatedEvent {
                occurred_at: "2026-02-01",
                saved_at: Some(1_770_000_000_000),
                participants: &p_group3,
                summary: "旧版聚餐日期",
                sources: &[],
                provenance: "inference",
                source_kind: "digest",
            })
            .unwrap();
        let new_g3_id = store
            .for_reader("group:3")
            .write_dated_event(&NewDatedEvent {
                occurred_at: "2026-02-02",
                saved_at: Some(1_770_000_001_000),
                participants: &p_group3,
                summary: "新版聚餐改到周日",
                sources: &[],
                provenance: "inference",
                source_kind: "compaction",
            })
            .unwrap();
        assert!(store
            .for_reader("group:3")
            .supersede_dated_event(old_g3_id, new_g3_id)
            .unwrap());

        // Wildcard group:7 sees group:3 (non-superseded) but NEVER private:9 or private:2.
        let g7 = store.for_reader("group:7").dated_events(None, 20).unwrap();
        assert_eq!(g7.len(), 1, "group:7 must see only group events: {g7:?}");
        assert_eq!(g7[0].summary, "新版聚餐改到周日");

        // group:1 sees ACL-granted group:3 (excluding superseded old_g3_id) and no private events.
        let g1 = store.for_reader("group:1").dated_events(None, 20).unwrap();
        assert_eq!(g1.len(), 1);
        assert_eq!(g1[0].id, new_g3_id);

        // private:2 sees only private:2, never owner private:9 or group:3.
        let p2 = store
            .for_reader("private:2")
            .dated_events(None, 20)
            .unwrap();
        assert_eq!(p2.len(), 1);
        assert_eq!(p2[0].summary, "private:2 的秘密事件");

        // Owner private:9 sees own private event (and when unfiltered, sees all visible).
        let owner_own = store
            .for_reader(OWNER)
            .dated_events(Some(OWNER), 20)
            .unwrap();
        assert_eq!(owner_own.len(), 1);
        assert_eq!(owner_own[0].id, owner_ev_id);
        assert_eq!(owner_own[0].occurred_at, "2025-12-20");
        assert_eq!(owner_own[0].saved_at, 1_765_000_000_000);
        assert_eq!(owner_own[0].participants, p_owner);
        assert_eq!(owner_own[0].sources, s_owner);
        assert_eq!(owner_own[0].provenance, "owner_fact");
        assert_eq!(owner_own[0].source_kind, "live_note");

        let owner_all = store.for_reader(OWNER).dated_events(None, 20).unwrap();
        assert_eq!(
            owner_all.len(),
            3,
            "admin private sees all non-superseded events"
        );
    }

    #[test]
    fn digest_commit_preserves_concurrent_owner_corrections() {
        let store =
            MemoryStore::open_prepared(Connection::open_in_memory().unwrap(), Some(OWNER.into()))
                .unwrap();

        // 1) Initial card v1 with one owner_fact ("喜欢黑咖啡") and one inference ("周末去爬山").
        store
            .correct_card_line("1001", "group:1", None, "喜欢黑咖啡", Some("owner:console"))
            .unwrap();

        // 2) Simulate digest snapshotting v1, then while digest model runs:
        //    (a) owner adds a brand-new correction "对花生过敏", AND
        //    (b) owner replaces "喜欢黑咖啡" with "只喝燕麦拿铁".
        store
            .correct_card_line("1001", "group:1", None, "对花生过敏", Some("owner:console"))
            .unwrap();
        store
            .correct_card_line(
                "1001",
                "group:1",
                Some("喜欢黑咖啡"),
                "只喝燕麦拿铁",
                Some("owner:console"),
            )
            .unwrap();

        // 3) Now digest commits its stale snapshot (which only knew "喜欢黑咖啡") plus a new inference.
        store
            .for_reader("group:1")
            .save_card_version(&DigestCardWrite {
                person_id: "1001",
                scope: "group:1",
                summary: "喜欢黑咖啡\n周末常去爬山",
                provenance: "inference",
                pending: false,
                source_run: Some("digest:stale-snapshot"),
                evidence: &[
                    CardEvidenceInput {
                        conversation: "group:1".into(),
                        scope: "group".into(),
                        message_seq: None,
                        quote: "喜欢黑咖啡".into(),
                        owner_fact: true,
                    },
                    CardEvidenceInput {
                        conversation: "group:1".into(),
                        scope: "group".into(),
                        message_seq: Some(2),
                        quote: "周末常去爬山".into(),
                        owner_fact: false,
                    },
                ],
                superseded_evidence_ids: &[],
                clear_active: false,
            })
            .unwrap();

        let active = store
            .for_reader(OWNER)
            .visible_card_for_person("1001", Some("group:1"))
            .unwrap()
            .unwrap();
        let owner_quotes: Vec<&str> = active
            .evidence
            .iter()
            .filter(|e| e.owner_fact && e.superseded_by.is_none())
            .map(|e| e.quote.as_str())
            .collect();
        assert!(
            owner_quotes.contains(&"对花生过敏"),
            "concurrently added owner_fact must be preserved: {owner_quotes:?}"
        );
        assert!(
            owner_quotes.contains(&"只喝燕麦拿铁"),
            "concurrent replacement owner_fact must be preserved: {owner_quotes:?}"
        );
        assert!(
            !owner_quotes.contains(&"喜欢黑咖啡"),
            "concurrently superseded owner_fact must not be resurrected from stale snapshot: {owner_quotes:?}"
        );
        assert!(
            active.version.summary.contains("对花生过敏")
                && active.version.summary.contains("只喝燕麦拿铁")
                && active.version.summary.contains("周末常去爬山"),
            "merged active summary must keep concurrent owner_facts and new inference: {}",
            active.version.summary
        );

        // 4) Also ensure clear_active from stale digest snapshot never wipes an active owner_fact card.
        store
            .for_reader("group:1")
            .save_card_version(&DigestCardWrite {
                person_id: "1001",
                scope: "group:1",
                summary: "",
                provenance: "inference",
                pending: false,
                source_run: Some("digest:stale-clear"),
                evidence: &[],
                superseded_evidence_ids: &[],
                clear_active: true,
            })
            .unwrap();
        let still_active = store
            .for_reader(OWNER)
            .visible_card_for_person("1001", Some("group:1"))
            .unwrap()
            .expect("clear_active must not wipe a card with active owner_facts");
        assert!(still_active
            .evidence
            .iter()
            .any(|e| e.owner_fact && e.quote == "对花生过敏"));
    }

    #[test]
    fn affinity_bands_cover_exact_ranges() {
        assert_eq!(affinity_band(0), "疏离");
        assert_eq!(affinity_band(19), "疏离");
        assert_eq!(affinity_band(20), "冷淡");
        assert_eq!(affinity_band(39), "冷淡");
        assert_eq!(affinity_band(40), "普通");
        assert_eq!(affinity_band(50), "普通");
        assert_eq!(affinity_band(59), "普通");
        assert_eq!(affinity_band(60), "亲近");
        assert_eq!(affinity_band(79), "亲近");
        assert_eq!(affinity_band(80), "非常亲近");
        assert_eq!(affinity_band(100), "非常亲近");
    }

    #[test]
    fn affinity_enforces_exact_scope_isolation_and_ignores_acl_grants() {
        let store =
            MemoryStore::open_prepared(Connection::open_in_memory().unwrap(), Some(OWNER.into()))
                .unwrap();
        store
            .admin()
            .grant("session", "group:7", "*", "*", "read", "test")
            .unwrap();
        let res = store
            .admin()
            .mutate_affinity("1001", "group:1", AffinityAdminAction::Set(88), Some(0))
            .unwrap()
            .unwrap();
        assert_eq!(res.score, 88);
        assert_eq!(res.band, "非常亲近");

        let g1 = store
            .for_reader("group:1")
            .affinity_for_person("1001")
            .unwrap();
        assert_eq!(g1.score, 88);
        assert_eq!(g1.band, "非常亲近");

        // Wildcard ACL group:7 and owner private:9 must NEVER inherit group:1 affinity.
        let g7 = store
            .for_reader("group:7")
            .affinity_for_person("1001")
            .unwrap();
        assert_eq!(g7.score, 50);
        assert_eq!(g7.band, "普通");
        assert_eq!(g7.version, 0);

        let owner = store.for_reader(OWNER).affinity_for_person("1001").unwrap();
        assert_eq!(owner.score, 50);
        assert_eq!(owner.band, "普通");
    }

    #[test]
    fn automated_affinity_update_enforces_dedupe_clamp_24h_cap_pin_version_and_generation() {
        let store =
            MemoryStore::open_prepared(Connection::open_in_memory().unwrap(), Some(OWNER.into()))
                .unwrap();
        let t0 = 1_760_000_000_000i64;
        let gen1 = store
            .current_admission_generation("group:1")
            .unwrap()
            .unwrap();
        assert_eq!(gen1, 1);

        // Delta +12 clamps to +5; neutral 50 -> 55.
        let out1 = store
            .apply_automated_affinity_update_at("1001", "group:1", "turn-1", 12, gen1, 0, t0)
            .unwrap();
        let AffinityUpdateOutcome::Applied(aff1) = out1 else {
            panic!("expected Applied: {out1:?}");
        };
        assert_eq!(aff1.score, 55);
        assert_eq!(aff1.version, 1);

        // Capturing an absent row (version 0) is rejected if an owner `set` created the row in the interim.
        store
            .admin()
            .mutate_affinity_at("2002", "group:1", AffinityAdminAction::Set(70), Some(0), t0)
            .unwrap()
            .unwrap();
        let owner_raced = store
            .apply_automated_affinity_update_at("2002", "group:1", "turn-race", 3, gen1, 0, t0)
            .unwrap();
        assert_eq!(
            owner_raced,
            AffinityUpdateOutcome::Rejected(AffinityRejectReason::VersionMismatch)
        );

        // Duplicate interaction_id is rejected atomically.
        let dup = store
            .apply_automated_affinity_update_at("1001", "group:1", "turn-1", 5, gen1, 1, t0 + 1_000)
            .unwrap();
        assert_eq!(
            dup,
            AffinityUpdateOutcome::Rejected(AffinityRejectReason::DuplicateInteraction)
        );

        // Version mismatch is rejected.
        let stale_ver = store
            .apply_automated_affinity_update_at("1001", "group:1", "turn-2", 5, gen1, 0, t0 + 2_000)
            .unwrap();
        assert_eq!(
            stale_ver,
            AffinityUpdateOutcome::Rejected(AffinityRejectReason::VersionMismatch)
        );

        // Rolling 24h cap (±15): +5 (turn-1) + +5 (turn-2) + -5 (turn-3) = 15 cumulative movement.
        let out2 = store
            .apply_automated_affinity_update_at("1001", "group:1", "turn-2", 5, gen1, 1, t0 + 3_000)
            .unwrap();
        assert!(matches!(out2, AffinityUpdateOutcome::Applied(ref a) if a.score == 60));

        let out3 = store
            .apply_automated_affinity_update_at(
                "1001",
                "group:1",
                "turn-3",
                -9,
                gen1,
                2,
                t0 + 4_000,
            )
            .unwrap();
        assert!(matches!(out3, AffinityUpdateOutcome::Applied(ref a) if a.score == 55));

        let capped = store
            .apply_automated_affinity_update_at("1001", "group:1", "turn-4", 5, gen1, 3, t0 + 5_000)
            .unwrap();
        assert_eq!(
            capped,
            AffinityUpdateOutcome::Rejected(AffinityRejectReason::DailyCapReached)
        );

        // Neutral delta (0) consumes interaction_id and refreshes last_interaction_at even at the 15-point daily cap.
        let neutral = store
            .apply_automated_affinity_update_at(
                "1001",
                "group:1",
                "turn-neutral",
                0,
                gen1,
                3,
                t0 + 5_500,
            )
            .unwrap();
        assert!(
            matches!(neutral, AffinityUpdateOutcome::Applied(ref a) if a.score == 55 && a.version == 4)
        );
        let neutral_dup = store
            .apply_automated_affinity_update_at(
                "1001",
                "group:1",
                "turn-neutral",
                2,
                gen1,
                4,
                t0 + 6_000,
            )
            .unwrap();
        assert_eq!(
            neutral_dup,
            AffinityUpdateOutcome::Rejected(AffinityRejectReason::DuplicateInteraction)
        );

        // After 24h passes from turn-1, movement headroom opens again.
        let after_24h = store
            .apply_automated_affinity_update_at(
                "1001",
                "group:1",
                "turn-5",
                4,
                gen1,
                4,
                t0 + AFFINITY_24H_WINDOW_MS + 10_000,
            )
            .unwrap();
        assert!(
            matches!(after_24h, AffinityUpdateOutcome::Applied(ref a) if a.score == 59 && a.version == 5)
        );

        // Pinning blocks automated updates.
        let pinned = store
            .admin()
            .mutate_affinity_at(
                "1001",
                "group:1",
                AffinityAdminAction::Pin(true),
                Some(5),
                t0 + AFFINITY_24H_WINDOW_MS + 18_000,
            )
            .unwrap()
            .unwrap();
        assert!(pinned.pinned);
        assert_eq!(pinned.version, 6);
        let blocked_pin = store
            .apply_automated_affinity_update_at(
                "1001",
                "group:1",
                "turn-6",
                3,
                gen1,
                6,
                t0 + AFFINITY_24H_WINDOW_MS + 20_000,
            )
            .unwrap();
        assert_eq!(
            blocked_pin,
            AffinityUpdateOutcome::Rejected(AffinityRejectReason::Pinned)
        );

        // Unpin + generation revocation/readmission invalidates captured gen1.
        store
            .admin()
            .mutate_affinity_at(
                "1001",
                "group:1",
                AffinityAdminAction::Pin(false),
                Some(6),
                t0 + AFFINITY_24H_WINDOW_MS + 25_000,
            )
            .unwrap()
            .unwrap();
        store.mark_scope_revoking("group:1").unwrap();
        assert_eq!(store.current_admission_generation("group:1").unwrap(), None);
        let blocked_revoking = store
            .apply_automated_affinity_update_at(
                "1001",
                "group:1",
                "turn-7",
                3,
                gen1,
                7,
                t0 + AFFINITY_24H_WINDOW_MS + 30_000,
            )
            .unwrap();
        assert_eq!(
            blocked_revoking,
            AffinityUpdateOutcome::Rejected(
                AffinityRejectReason::ScopeRevokingOrGenerationMismatch
            )
        );
        let gen3 = store.mark_scope_active("group:1").unwrap();
        assert!(gen3 > gen1);
        let blocked_stale_gen = store
            .apply_automated_affinity_update_at(
                "1001",
                "group:1",
                "turn-7",
                3,
                gen1,
                7,
                t0 + AFFINITY_24H_WINDOW_MS + 31_000,
            )
            .unwrap();
        assert_eq!(
            blocked_stale_gen,
            AffinityUpdateOutcome::Rejected(
                AffinityRejectReason::ScopeRevokingOrGenerationMismatch
            )
        );
    }

    #[test]
    fn r6_read_only_affinity_projects_decay_without_persisting_it() {
        let dir = std::env::temp_dir().join(format!(
            "her-readonly-affinity-{}-{}",
            std::process::id(),
            crate::now_ms()
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("memory.db");
        let t0 = 1_760_000_000_000i64;
        let writer = MemoryStore::open_prepared(Connection::open(&path).unwrap(), None).unwrap();
        writer
            .admin()
            .mutate_affinity_at(
                "subject",
                "group:1",
                AffinityAdminAction::Set(75),
                Some(0),
                t0,
            )
            .unwrap()
            .unwrap();
        let original = writer
            .for_reader("group:1")
            .affinity_for_person_at("subject", t0)
            .unwrap();
        drop(writer);
        let read = || {
            let db = Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();
            MemoryStore::open_read_only_prepared(db, None).unwrap()
        };
        let projection = read()
            .for_reader("group:1")
            .affinity_for_person_at("subject", t0 + AFFINITY_DECAY_PERIOD_MS)
            .unwrap();
        assert_eq!(projection.score, 74);
        assert_eq!(projection.band, affinity_band(74));
        assert_eq!(projection.version, original.version);
        assert_eq!(
            read()
                .for_reader("group:1")
                .affinity_for_person_at("subject", t0)
                .unwrap(),
            original
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn passive_decay_moves_toward_50_once_per_7_days_and_respects_pinned_and_neutral_interactions()
    {
        let store =
            MemoryStore::open_prepared(Connection::open_in_memory().unwrap(), None).unwrap();
        let t0 = 1_760_000_000_000i64;
        // High score (52), low score (49), pinned score (90), active-neutral (80), and due-pin (80).
        store
            .admin()
            .mutate_affinity_at("high", "group:1", AffinityAdminAction::Set(52), Some(0), t0)
            .unwrap()
            .unwrap();
        store
            .admin()
            .mutate_affinity_at("low", "group:1", AffinityAdminAction::Set(49), Some(0), t0)
            .unwrap()
            .unwrap();
        store
            .admin()
            .mutate_affinity_at(
                "pinned",
                "group:1",
                AffinityAdminAction::Set(90),
                Some(0),
                t0,
            )
            .unwrap()
            .unwrap();
        store
            .admin()
            .mutate_affinity_at(
                "pinned",
                "group:1",
                AffinityAdminAction::Pin(true),
                Some(1),
                t0,
            )
            .unwrap()
            .unwrap();
        store
            .admin()
            .mutate_affinity_at(
                "active_neutral",
                "group:1",
                AffinityAdminAction::Set(80),
                Some(0),
                t0,
            )
            .unwrap()
            .unwrap();
        store
            .admin()
            .mutate_affinity_at(
                "due_pin",
                "group:1",
                AffinityAdminAction::Set(80),
                Some(0),
                t0,
            )
            .unwrap()
            .unwrap();

        let gen1 = store
            .current_admission_generation("group:1")
            .unwrap()
            .unwrap();
        // Neutral delta=0 at day 4 resets active_neutral's 7-day inactivity window.
        store
            .apply_automated_affinity_update_at(
                "active_neutral",
                "group:1",
                "turn-midweek",
                0,
                gen1,
                1,
                t0 + 4 * 86_400_000,
            )
            .unwrap();

        // Day 6: no decay.
        assert_eq!(
            store.apply_passive_decay_at(t0 + 6 * 86_400_000).unwrap(),
            0
        );

        // Day 7: pinning `due_pin` (shown as 79) materializes overdue decay first so it pins at 79, not 80.
        let due_pinned = store
            .admin()
            .mutate_affinity_at(
                "due_pin",
                "group:1",
                AffinityAdminAction::Pin(true),
                Some(1),
                t0 + AFFINITY_DECAY_PERIOD_MS,
            )
            .unwrap()
            .unwrap();
        assert_eq!(due_pinned.score, 79);
        assert!(due_pinned.pinned);
        assert_eq!(due_pinned.version, 3);

        // Day 7: high 52 -> 51, low 49 -> 50, pinned stays 90, active_neutral stays 80 (last interaction was day 4).
        assert_eq!(
            store
                .apply_passive_decay_at(t0 + AFFINITY_DECAY_PERIOD_MS)
                .unwrap(),
            2
        );
        // Calling again in the same 7-day window is idempotent (0 changes).
        assert_eq!(
            store
                .apply_passive_decay_at(t0 + AFFINITY_DECAY_PERIOD_MS + 3_600_000)
                .unwrap(),
            0
        );
        // Day 14: high 51 -> 50, active_neutral 80 -> 79 (10 days after day-4 interaction), low stays 50.
        assert_eq!(
            store
                .apply_passive_decay_at(t0 + 2 * AFFINITY_DECAY_PERIOD_MS)
                .unwrap(),
            2
        );
        // Day 21: active_neutral 79 -> 78; high/low stay at 50; pinned/due_pin stay pinned.
        assert_eq!(
            store
                .apply_passive_decay_at(t0 + 3 * AFFINITY_DECAY_PERIOD_MS)
                .unwrap(),
            1
        );

        let reader = store.for_reader("group:1");
        assert_eq!(
            reader
                .affinity_for_person_at("high", t0 + 3 * AFFINITY_DECAY_PERIOD_MS)
                .unwrap()
                .score,
            50
        );
        assert_eq!(
            reader
                .affinity_for_person_at("low", t0 + 3 * AFFINITY_DECAY_PERIOD_MS)
                .unwrap()
                .score,
            50
        );
        assert_eq!(
            reader
                .affinity_for_person_at("pinned", t0 + 3 * AFFINITY_DECAY_PERIOD_MS)
                .unwrap()
                .score,
            90
        );
        assert_eq!(
            reader
                .affinity_for_person_at("due_pin", t0 + 3 * AFFINITY_DECAY_PERIOD_MS)
                .unwrap()
                .score,
            79
        );
        assert_eq!(
            reader
                .affinity_for_person_at("active_neutral", t0 + 3 * AFFINITY_DECAY_PERIOD_MS)
                .unwrap()
                .score,
            78
        );
    }

    #[test]
    fn admin_mutate_affinity_handles_set_pin_reset_and_version_conflict() {
        let store =
            MemoryStore::open_prepared(Connection::open_in_memory().unwrap(), None).unwrap();
        let conflict = store
            .admin()
            .mutate_affinity("1001", "group:1", AffinityAdminAction::Set(75), Some(1))
            .unwrap()
            .unwrap_err();
        assert_eq!(conflict.current_version, 0);

        let set_res = store
            .admin()
            .mutate_affinity("1001", "group:1", AffinityAdminAction::Set(75), Some(0))
            .unwrap()
            .unwrap();
        assert_eq!(
            (set_res.score, set_res.band.as_str(), set_res.version),
            (75, "亲近", 1)
        );

        let pin_res = store
            .admin()
            .mutate_affinity("1001", "group:1", AffinityAdminAction::Pin(true), Some(1))
            .unwrap()
            .unwrap();
        assert_eq!(
            (pin_res.score, pin_res.pinned, pin_res.version),
            (75, true, 2)
        );

        let reset_res = store
            .admin()
            .mutate_affinity("1001", "group:1", AffinityAdminAction::Reset, Some(2))
            .unwrap()
            .unwrap();
        assert_eq!(
            (reset_res.score, reset_res.band.as_str(), reset_res.version),
            (50, "普通", 3)
        );
    }
}
