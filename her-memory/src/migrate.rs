//! Resumable, batch-oriented migration of legacy memory rows (provenance, dense embeddings,
//! and initial impression cards).
//!
//! Creates `memory_migration_state` idempotently without bumping `PRAGMA user_version`
//! (`SCHEMA_VERSION` remains owned by schema evolution). Never deletes existing rows and never
//! holds SQLite write locks across batches or embedding inference.

mod legacy_impressions;

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};

use crate::{
    atomic,
    dense::{
        publish_rows, valid_embedding_batch, BatchEncodeResult, DenseModel, ModelResources,
        PendingRow,
    },
    parity_clock::now_ms,
    Provenance, SCHEMA_VERSION,
};

pub const PHASE_PROVENANCE: &str = "provenance";
pub const PHASE_EMBEDDINGS: &str = "embeddings";
pub const PHASE_INITIAL_CARDS: &str = "initial_cards";
pub const KEY_BACKUP: &str = "backup";

pub const STATUS_PENDING: &str = "pending";
pub const STATUS_IN_PROGRESS: &str = "in_progress";
pub const STATUS_COMPLETED: &str = "completed";
pub const STATUS_SKIPPED_UNAVAILABLE: &str = "skipped_unavailable";

pub const DEFAULT_BATCH_SIZE: usize = 50;
pub const DEFAULT_EMBEDDING_BATCH_SIZE: usize = 16;

pub const MIGRATION_STATE_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS memory_migration_state (
    key TEXT PRIMARY KEY,
    status TEXT NOT NULL,
    last_id INTEGER NOT NULL,
    backup_path TEXT,
    updated_at INTEGER NOT NULL
);";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationPhaseState {
    pub key: String,
    pub status: String,
    pub last_id: i64,
    pub backup_path: Option<String>,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationStatus {
    pub complete: bool,
    pub backup_path: Option<String>,
    pub provenance: MigrationPhaseState,
    pub embeddings: MigrationPhaseState,
    pub initial_cards: MigrationPhaseState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationPrecheck {
    pub has_memory_table: bool,
    pub user_version: i64,
    pub has_rows: bool,
    pub needs_migration: bool,
    pub needs_backup: bool,
    pub backup_path: Option<String>,
    pub complete: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrationPhase {
    Provenance,
    Embeddings,
    InitialCards,
}

impl MigrationPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Provenance => PHASE_PROVENANCE,
            Self::Embeddings => PHASE_EMBEDDINGS,
            Self::InitialCards => PHASE_INITIAL_CARDS,
        }
    }
}

/// Discrete progress status emitted by each migration worker step (`EmbeddingsDeferred` signals
/// worker contention backoff, while `IncarnationMismatch` signals database replacement requiring
/// fresh precheck/backup from the top).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepOutcome {
    Progressed {
        phase: MigrationPhase,
        processed: usize,
        last_id: i64,
    },
    PhaseCompleted {
        phase: MigrationPhase,
    },
    EmbeddingsDeferred,
    IncarnationMismatch,
    EmbeddingsUnavailable,
    Completed,
}

/// Pending rows bound to the database incarnation and model selected in phase 1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingEmbeddingBatch {
    pub incarnation: String,
    pub prev_last_id: i64,
    pub recheck: bool,
    pub(crate) fingerprint: [u8; 32],
    pub(crate) rows: Vec<PendingRow>,
}

impl PendingEmbeddingBatch {
    /// Encode outside the restore gate and the SQLite transaction. Empty selections
    /// complete without loading the model or taking an inference permit.
    pub fn encode(
        &self,
        model: &DenseModel,
        resources: &dyn ModelResources,
        stop: &AtomicBool,
    ) -> BatchEncodeResult {
        if self.rows.is_empty() {
            return BatchEncodeResult::Encoded {
                fingerprint: model.spec.fingerprint(),
                vectors: Vec::new(),
            };
        }
        let texts: Vec<_> = self.rows.iter().map(|row| row.text(&model.spec)).collect();
        model.encode_batch_interruptible(resources, &texts, stop)
    }
}

/// Ensure `memory_migration_state` exists without modifying `PRAGMA user_version`.
pub fn ensure_state_table(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(MIGRATION_STATE_SCHEMA)
}

fn table_exists(conn: &Connection, name: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        [name],
        |r| r.get(0),
    )
}

fn default_phase(key: &str) -> MigrationPhaseState {
    MigrationPhaseState {
        key: key.to_string(),
        status: STATUS_PENDING.to_string(),
        last_id: 0,
        backup_path: None,
        updated_at: 0,
    }
}

fn is_phase_done(phase: &MigrationPhaseState) -> bool {
    if phase.key == PHASE_EMBEDDINGS {
        matches!(
            phase.status.as_str(),
            STATUS_COMPLETED | STATUS_SKIPPED_UNAVAILABLE
        )
    } else {
        phase.status == STATUS_COMPLETED
    }
}

/// Read-only inspection of whether `conn` needs pre-migration backup and/or migration.
/// Performs zero database writes so a pre-migration backup captures the untouched legacy bytes.
pub fn precheck_readonly(conn: &Connection) -> rusqlite::Result<MigrationPrecheck> {
    let has_memory_table = table_exists(conn, "memory")?;
    let user_version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if !has_memory_table || user_version > SCHEMA_VERSION {
        return Ok(MigrationPrecheck {
            has_memory_table,
            user_version,
            has_rows: false,
            needs_migration: false,
            needs_backup: false,
            backup_path: None,
            complete: false,
        });
    }
    let has_rows: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM memory)", [], |r| r.get(0))?;
    let status = status_readonly(conn)?;
    let needs_migration = !status.complete && has_rows;
    let needs_backup = needs_migration && status.backup_path.is_none();
    Ok(MigrationPrecheck {
        has_memory_table,
        user_version,
        has_rows,
        needs_migration,
        needs_backup,
        backup_path: status.backup_path,
        complete: status.complete,
    })
}

/// Read migration status without mutating the database.
pub fn status_readonly(conn: &Connection) -> rusqlite::Result<MigrationStatus> {
    if !table_exists(conn, "memory_migration_state")? {
        return Ok(MigrationStatus {
            complete: false,
            backup_path: None,
            provenance: default_phase(PHASE_PROVENANCE),
            embeddings: default_phase(PHASE_EMBEDDINGS),
            initial_cards: default_phase(PHASE_INITIAL_CARDS),
        });
    }
    let mut stmt = conn.prepare(
        "SELECT key, status, last_id, backup_path, updated_at FROM memory_migration_state",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(MigrationPhaseState {
            key: r.get(0)?,
            status: r.get(1)?,
            last_id: r.get(2)?,
            backup_path: r.get(3)?,
            updated_at: r.get(4)?,
        })
    })?;
    let mut backup_path: Option<String> = None;
    let mut provenance = default_phase(PHASE_PROVENANCE);
    let mut embeddings = default_phase(PHASE_EMBEDDINGS);
    let mut initial_cards = default_phase(PHASE_INITIAL_CARDS);
    for row in rows {
        let state = row?;
        if backup_path.is_none() {
            backup_path = state.backup_path.clone();
        }
        match state.key.as_str() {
            PHASE_PROVENANCE => provenance = state,
            PHASE_EMBEDDINGS => embeddings = state,
            PHASE_INITIAL_CARDS => initial_cards = state,
            KEY_BACKUP if state.backup_path.is_some() => {
                backup_path = state.backup_path;
            }
            _ => {}
        }
    }
    let complete =
        is_phase_done(&provenance) && is_phase_done(&embeddings) && is_phase_done(&initial_cards);
    Ok(MigrationStatus {
        complete,
        backup_path,
        provenance,
        embeddings,
        initial_cards,
    })
}

/// Legacy/unverified `source` values never grant `'fact'` authority.
pub fn classify_legacy_provenance(_source: &str) -> Provenance {
    Provenance::Inference
}

pub struct MemoryMigrator<'a> {
    conn: &'a Connection,
    batch_size: usize,
    embedding_batch_size: usize,
    resources: Option<Arc<dyn ModelResources>>,
    model: Option<&'a DenseModel>,
}

impl<'a> MemoryMigrator<'a> {
    pub fn new(conn: &'a Connection) -> rusqlite::Result<Self> {
        atomic(conn, |tx| {
            ensure_state_table(tx)?;
            let now = now_ms();
            let existing_backup: Option<String> = tx
                .query_row(
                    "SELECT backup_path FROM memory_migration_state WHERE backup_path IS NOT NULL LIMIT 1",
                    [],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            for key in [PHASE_PROVENANCE, PHASE_EMBEDDINGS, PHASE_INITIAL_CARDS] {
                tx.execute(
                    "INSERT OR IGNORE INTO memory_migration_state(key, status, last_id, backup_path, updated_at)
                     VALUES(?1, ?2, 0, ?3, ?4)",
                    params![key, STATUS_PENDING, existing_backup, now],
                )?;
            }
            Ok(())
        })?;
        Ok(Self {
            conn,
            batch_size: DEFAULT_BATCH_SIZE,
            embedding_batch_size: DEFAULT_EMBEDDING_BATCH_SIZE,
            resources: None,
            model: None,
        })
    }

    pub fn with_batch_size(mut self, batch_size: usize) -> Self {
        self.batch_size = batch_size.max(1);
        self
    }

    pub fn with_embedding_batch_size(mut self, batch_size: usize) -> Self {
        self.embedding_batch_size = batch_size.max(1);
        self
    }

    pub fn with_model_resources(mut self, resources: Arc<dyn ModelResources>) -> Self {
        self.resources = Some(resources);
        self
    }

    pub fn with_dense_model(mut self, model: Option<&'a DenseModel>) -> Self {
        self.model = model;
        self
    }

    pub fn record_backup_path(&self, backup_path: &str) -> rusqlite::Result<()> {
        let now = now_ms();
        atomic(self.conn, |tx| {
            ensure_state_table(tx)?;
            tx.execute(
                "INSERT INTO memory_migration_state(key, status, last_id, backup_path, updated_at)
                 VALUES(?1, ?2, 0, ?3, ?4)
                 ON CONFLICT(key) DO UPDATE SET backup_path = COALESCE(memory_migration_state.backup_path, excluded.backup_path),
                                                updated_at = excluded.updated_at",
                params![KEY_BACKUP, STATUS_COMPLETED, backup_path, now],
            )?;
            tx.execute(
                "UPDATE memory_migration_state SET backup_path = ?1, updated_at = ?2 WHERE backup_path IS NULL",
                params![backup_path, now],
            )?;
            Ok(())
        })
    }

    pub fn status(&self) -> rusqlite::Result<MigrationStatus> {
        status_readonly(self.conn)
    }

    /// Execute one resumable batch across the active migration phase.
    pub fn step(&mut self) -> rusqlite::Result<StepOutcome> {
        self.step_for_job(&AtomicBool::new(false), None)
    }

    fn step_for_job(
        &mut self,
        stop: &AtomicBool,
        expected: Option<&str>,
    ) -> rusqlite::Result<StepOutcome> {
        let status = self.status()?;
        if stop.load(Ordering::Acquire) {
            return Ok(StepOutcome::EmbeddingsDeferred);
        }
        if let Some(incarnation) = expected {
            if crate::db_incarnation(self.conn)? != incarnation {
                return Ok(StepOutcome::IncarnationMismatch);
            }
        }
        if !is_phase_done(&status.provenance) {
            return self.step_provenance(status.provenance.last_id);
        }
        if !is_phase_done(&status.embeddings) {
            return self.step_embeddings(status.embeddings.last_id, false, stop, expected);
        }
        if !is_phase_done(&status.initial_cards) {
            return self.step_initial_cards(status.initial_cards.last_id);
        }
        // The old completion cursor says nothing about a new model, changed rows or
        // imports after migration. An explicit activation checks the derived cache afresh.
        if self.model.is_some() && self.resources.is_some() {
            return match self.step_embeddings(0, true, stop, expected)? {
                StepOutcome::EmbeddingsUnavailable => Ok(StepOutcome::Completed),
                outcome => Ok(outcome),
            };
        }
        Ok(StepOutcome::Completed)
    }

    fn incarnation_mismatch_err() -> rusqlite::Error {
        rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ABORT),
            Some("memory database incarnation changed during migration".to_string()),
        )
    }

    fn embedding_mismatch_err() -> rusqlite::Error {
        rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_MISMATCH),
            Some("embedding batch does not match its selected model or rows".into()),
        )
    }

    pub fn run_to_completion(&mut self) -> rusqlite::Result<MigrationStatus> {
        let never_stop = AtomicBool::new(false);
        self.run_until_stopped(&never_stop)
    }

    pub fn run_until_stopped(&mut self, stop: &AtomicBool) -> rusqlite::Result<MigrationStatus> {
        if stop.load(Ordering::Acquire) {
            return self.status();
        }
        // A deferral discards the batch, never the identity admitted for this run.
        let expected = crate::db_incarnation(self.conn)?;
        let mut deferred_spins = 0usize;
        while !stop.load(Ordering::Acquire) {
            match self.step_for_job(stop, Some(&expected))? {
                StepOutcome::Completed => break,
                StepOutcome::IncarnationMismatch => return Err(Self::incarnation_mismatch_err()),
                StepOutcome::EmbeddingsDeferred => {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    deferred_spins += 1;
                    if deferred_spins >= 8 {
                        return Err(rusqlite::Error::SqliteFailure(
                            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                            Some("memory embedding worker is busy, retry migration later".into()),
                        ));
                    }
                    std::thread::yield_now();
                }
                StepOutcome::Progressed { .. }
                | StepOutcome::PhaseCompleted { .. }
                | StepOutcome::EmbeddingsUnavailable => {
                    deferred_spins = 0;
                }
            }
        }
        self.status()
    }

    fn step_provenance(&self, prev_last_id: i64) -> rusqlite::Result<StepOutcome> {
        let limit = self.batch_size as i64;
        atomic(self.conn, |tx| {
            let mut stmt =
                tx.prepare("SELECT id, source FROM memory WHERE id > ?1 ORDER BY id ASC LIMIT ?2")?;
            let rows: Vec<(i64, String)> = stmt
                .query_map(params![prev_last_id, limit], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(stmt);

            let now = now_ms();
            if rows.is_empty() {
                tx.execute(
                    "UPDATE memory_migration_state SET status = ?1, updated_at = ?2 WHERE key = ?3",
                    params![STATUS_COMPLETED, now, PHASE_PROVENANCE],
                )?;
                return Ok(StepOutcome::PhaseCompleted {
                    phase: MigrationPhase::Provenance,
                });
            }

            let mut ins = tx.prepare_cached(
                "INSERT OR IGNORE INTO memory_provenance(memory_id, message_id, attributed_to, author_id, message_at, message_seq, superseded_by)
                 VALUES(?1, NULL, NULL, NULL, NULL, NULL, NULL)",
            )?;
            let mut last_id = prev_last_id;
            for (id, source) in &rows {
                // Legacy/unverified rows never gain `'fact'` provenance from `source`.
                let _prov = classify_legacy_provenance(source);
                ins.execute([*id])?;
                last_id = *id;
            }
            drop(ins);

            tx.execute(
                "UPDATE memory_migration_state SET status = ?1, last_id = ?2, updated_at = ?3 WHERE key = ?4",
                params![STATUS_IN_PROGRESS, last_id, now, PHASE_PROVENANCE],
            )?;
            Ok(StepOutcome::Progressed {
                phase: MigrationPhase::Provenance,
                processed: rows.len(),
                last_id,
            })
        })
    }

    /// Phase 1 of decoupled embedding migration: select pending rows + DB incarnation under a short
    /// transaction without performing inference. Returns `Ok(None)` if no embeddings step is ready.
    pub fn select_embedding_batch(&self) -> rusqlite::Result<Option<PendingEmbeddingBatch>> {
        let Some(model) = self.model else {
            return Ok(None);
        };
        let status = self.status()?;
        if !is_phase_done(&status.provenance) {
            return Ok(None);
        }
        let (prev_last_id, recheck) = if !is_phase_done(&status.embeddings) {
            (status.embeddings.last_id, false)
        } else if is_phase_done(&status.initial_cards) && self.resources.is_some() {
            (0, true)
        } else {
            return Ok(None);
        };
        self.pending_batch(model, prev_last_id, recheck, None)
            .map(Some)
    }

    fn pending_batch(
        &self,
        model: &DenseModel,
        prev_last_id: i64,
        recheck: bool,
        expected: Option<&str>,
    ) -> rusqlite::Result<PendingEmbeddingBatch> {
        let incarnation = match expected {
            Some(admitted) => admitted.to_owned(),
            None => crate::db_incarnation(self.conn)?,
        };
        let rows = Self::select_pending_embeddings(
            self.conn,
            prev_last_id,
            model,
            self.embedding_batch_size,
        )?;
        Ok(PendingEmbeddingBatch {
            incarnation,
            prev_last_id,
            recheck,
            fingerprint: model.spec.fingerprint(),
            rows,
        })
    }

    /// Phase 3 of decoupled embedding migration: re-verify DB incarnation and row invariants under a
    /// short transaction, then publish vectors atomically.
    pub fn publish_embedding_batch(
        &self,
        batch: &PendingEmbeddingBatch,
        model_hash: [u8; 32],
        vectors: impl AsRef<[Vec<u8>]>,
    ) -> rusqlite::Result<StepOutcome> {
        let vectors = vectors.as_ref();
        let Some(model) = self.model else {
            return Ok(StepOutcome::EmbeddingsUnavailable);
        };
        if batch.fingerprint != model_hash
            || !valid_embedding_batch(&model.spec, model_hash, batch.rows.len(), vectors)
        {
            return Err(Self::embedding_mismatch_err());
        }
        if batch.recheck && batch.rows.is_empty() {
            return if crate::db_incarnation(self.conn)? == batch.incarnation {
                Ok(StepOutcome::Completed)
            } else {
                Ok(StepOutcome::IncarnationMismatch)
            };
        }
        atomic(self.conn, |tx| {
            if crate::db_incarnation(tx)? != batch.incarnation {
                return Ok(StepOutcome::IncarnationMismatch);
            }
            let Some(last) = batch.rows.last() else {
                tx.execute(
                    "UPDATE memory_migration_state SET status = ?1, updated_at = ?2 WHERE key = ?3",
                    params![STATUS_COMPLETED, now_ms(), PHASE_EMBEDDINGS],
                )?;
                return Ok(StepOutcome::PhaseCompleted {
                    phase: MigrationPhase::Embeddings,
                });
            };
            let (processed, first_skipped_id) = publish_rows(
                tx,
                None,
                &model_hash,
                model.spec.vector_bytes(),
                &batch.rows,
                vectors,
            )?;
            let last_id = first_skipped_id
                .map(|id| (id - 1).max(batch.prev_last_id))
                .unwrap_or(last.id);
            tx.execute(
                "UPDATE memory_migration_state SET status = ?1, last_id = ?2, updated_at = ?3 WHERE key = ?4",
                params![STATUS_IN_PROGRESS, last_id, now_ms(), PHASE_EMBEDDINGS],
            )?;
            Ok(StepOutcome::Progressed {
                phase: MigrationPhase::Embeddings,
                processed,
                last_id,
            })
        })
    }

    /// A skip also requires the selected model and database incarnation to match.
    /// Unavailable rechecks terminate as `StepOutcome::Completed` (matching
    /// `MemoryMigrator::step`) while initial unavailable phases skip ahead so later phases run.
    pub fn mark_embeddings_unavailable_for_batch(
        &self,
        batch: &PendingEmbeddingBatch,
    ) -> rusqlite::Result<StepOutcome> {
        if self
            .model
            .is_none_or(|model| model.spec.fingerprint() != batch.fingerprint)
        {
            return Err(Self::embedding_mismatch_err());
        }
        atomic(self.conn, |tx| {
            if crate::db_incarnation(tx)? != batch.incarnation {
                return Ok(StepOutcome::IncarnationMismatch);
            }
            if batch.recheck {
                return Ok(StepOutcome::Completed);
            }
            self.mark_embeddings_unavailable()
        })
    }

    /// Marks the embeddings phase skipped/unavailable only on genuine artifact unavailability (never
    /// on transient worker contention).
    pub fn mark_embeddings_unavailable(&self) -> rusqlite::Result<StepOutcome> {
        let now = now_ms();
        atomic(self.conn, |tx| {
            tx.execute(
                "UPDATE memory_migration_state SET status = ?1, updated_at = ?2 WHERE key = ?3",
                params![STATUS_SKIPPED_UNAVAILABLE, now, PHASE_EMBEDDINGS],
            )?;
            Ok(())
        })?;
        Ok(StepOutcome::EmbeddingsUnavailable)
    }

    fn step_embeddings(
        &self,
        prev_last_id: i64,
        recheck: bool,
        stop: &AtomicBool,
        expected: Option<&str>,
    ) -> rusqlite::Result<StepOutcome> {
        let (Some(resources), Some(model)) = (self.resources.as_ref(), self.model) else {
            return self.mark_embeddings_unavailable();
        };

        let batch = self.pending_batch(model, prev_last_id, recheck, expected)?;
        if stop.load(Ordering::Acquire) {
            return Ok(StepOutcome::EmbeddingsDeferred);
        }
        // Run inference strictly OUTSIDE SQLite transactions so concurrent readers/writers never stall.
        let encoded = batch.encode(model, resources.as_ref(), stop);
        if stop.load(Ordering::Acquire) {
            return Ok(StepOutcome::EmbeddingsDeferred);
        }
        let (model_hash, vectors) = match encoded {
            BatchEncodeResult::Encoded {
                fingerprint,
                vectors,
            } => (fingerprint, vectors),
            BatchEncodeResult::DeferredBusy => return Ok(StepOutcome::EmbeddingsDeferred),
            BatchEncodeResult::Unavailable => {
                return self.mark_embeddings_unavailable_for_batch(&batch);
            }
        };
        self.publish_embedding_batch(&batch, model_hash, vectors)
    }

    /// Inspect a completed store without opening a writer or touching its migration state.
    /// Edits invalidate earlier IDs, so the completion cursor is irrelevant here.
    pub fn embeddings_pending_readonly(
        conn: &Connection,
        model: &DenseModel,
    ) -> rusqlite::Result<bool> {
        Ok(!Self::select_pending_embeddings(conn, 0, model, 1)?.is_empty())
    }

    fn select_pending_embeddings(
        conn: &Connection,
        prev_last_id: i64,
        model: &DenseModel,
        limit: usize,
    ) -> rusqlite::Result<Vec<PendingRow>> {
        let limit = limit as i64;
        let fingerprint = model.spec.fingerprint();
        let expected_bytes = model.spec.vector_bytes();
        let run_select = |conn: &Connection| -> rusqlite::Result<Vec<PendingRow>> {
            let mut stmt = conn.prepare(
                "SELECT m.id, m.subject, m.content, m.owner_type, m.owner_id, m.scope
                 FROM memory m
                 LEFT JOIN memory_embedding_cache e ON e.memory_id = m.id
                 WHERE m.id > ?1 AND m.archived = 0
                   AND (e.memory_id IS NULL OR e.model <> ?2 OR length(e.embedding) NOT IN (0, ?4))
                 ORDER BY m.id ASC LIMIT ?3",
            )?;
            let rows = stmt
                .query_map(
                    params![prev_last_id, fingerprint.as_slice(), limit, expected_bytes],
                    PendingRow::read,
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        };
        if conn.is_autocommit() {
            let tx = Transaction::new_unchecked(conn, TransactionBehavior::Deferred)?;
            let rows = run_select(&tx)?;
            tx.commit()?;
            Ok(rows)
        } else {
            run_select(conn)
        }
    }

    fn step_initial_cards(&self, prev_last_id: i64) -> rusqlite::Result<StepOutcome> {
        let limit = self.batch_size as i64;
        atomic(self.conn, |tx| {
            let mut stmt = tx.prepare(
                "SELECT m.id, m.owner_type, m.owner_id, m.scope, m.subject, m.content, m.created_at, p.message_seq
                 FROM memory m
                 LEFT JOIN memory_provenance p ON p.memory_id = m.id
                 WHERE m.id > ?1
                   AND m.kind = 'impression'
                   AND m.archived = 0
                   AND p.superseded_by IS NULL
                 ORDER BY m.id ASC
                 LIMIT ?2",
            )?;
            let rows: Vec<LegacyImpressionRow> = stmt
                .query_map(params![prev_last_id, limit], |r| {
                    Ok(LegacyImpressionRow {
                        id: r.get(0)?,
                        owner_type: r.get(1)?,
                        owner_id: r.get(2)?,
                        scope: r.get(3)?,
                        subject: r.get(4)?,
                        content: r.get(5)?,
                        created_at: r.get(6)?,
                        message_seq: r.get(7)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(stmt);

            let now = now_ms();
            if rows.is_empty() {
                tx.execute(
                    "UPDATE memory_migration_state SET status = ?1, updated_at = ?2 WHERE key = ?3",
                    params![STATUS_COMPLETED, now, PHASE_INITIAL_CARDS],
                )?;
                return Ok(StepOutcome::PhaseCompleted {
                    phase: MigrationPhase::InitialCards,
                });
            }

            let mut last_id = prev_last_id;
            for row in &rows {
                last_id = row.id;
                let summary = row.content.trim();
                if summary.is_empty() {
                    continue;
                }
                let (person_id, card_scope, ev_conv, ev_scope) = derive_card_identity(row);
                let exists: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM impression_cards WHERE person_id = ?1 AND scope = ?2)",
                    params![person_id, card_scope],
                    |r| r.get(0),
                )?;
                if exists {
                    continue;
                }
                let created_at = if row.created_at > 0 {
                    row.created_at
                } else {
                    now
                };
                tx.execute(
                    "INSERT INTO impression_cards(person_id, scope, active_version, pending_version, updated_at)
                     VALUES(?1, ?2, 1, NULL, ?3)",
                    params![person_id, card_scope, now],
                )?;
                let card_id = tx.last_insert_rowid();
                let source_run = format!("migration:memory:{}", row.id);
                tx.execute(
                    "INSERT INTO impression_card_versions(card_id, version, summary, provenance, status, created_at, source_run)
                     VALUES(?1, 1, ?2, 'inference', 'active', ?3, ?4)",
                    params![card_id, summary, created_at, source_run],
                )?;
                let version_id = tx.last_insert_rowid();
                tx.execute(
                    "INSERT INTO impression_card_evidence(card_version_id, conversation, scope, message_seq, quote, owner_fact, superseded_by, created_at)
                     VALUES(?1, ?2, ?3, ?4, ?5, 0, NULL, ?6)",
                    params![
                        version_id,
                        ev_conv,
                        ev_scope,
                        row.message_seq,
                        row.content,
                        created_at,
                    ],
                )?;
                super::audit(
                    tx,
                    "migration",
                    "initial-card",
                    Some(row.id),
                    Some(&format!("{person_id}@{card_scope}")),
                )?;
            }

            tx.execute(
                "UPDATE memory_migration_state SET status = ?1, last_id = ?2, updated_at = ?3 WHERE key = ?4",
                params![STATUS_IN_PROGRESS, last_id, now, PHASE_INITIAL_CARDS],
            )?;
            Ok(StepOutcome::Progressed {
                phase: MigrationPhase::InitialCards,
                processed: rows.len(),
                last_id,
            })
        })
    }
}

struct LegacyImpressionRow {
    id: i64,
    owner_type: String,
    owner_id: String,
    scope: String,
    subject: Option<String>,
    content: String,
    created_at: i64,
    message_seq: Option<i64>,
}

fn derive_card_identity(row: &LegacyImpressionRow) -> (String, String, String, String) {
    let person_id = row
        .subject
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            if row.owner_type == "person" {
                Some(
                    row.owner_id
                        .strip_prefix("person:")
                        .unwrap_or(&row.owner_id)
                        .to_string(),
                )
            } else {
                row.owner_id.strip_prefix("private:").map(str::to_string)
            }
        })
        .unwrap_or_else(|| row.owner_id.clone());

    let (card_scope, ev_conv, ev_scope) = if row.owner_id.starts_with("private:") {
        (
            row.owner_id.clone(),
            row.owner_id.clone(),
            "private".to_string(),
        )
    } else if row.owner_id.starts_with("group:") && row.scope == "private" {
        (
            "private".to_string(),
            row.owner_id.clone(),
            "private".to_string(),
        )
    } else if row.owner_id.starts_with("group:") {
        (
            row.owner_id.clone(),
            row.owner_id.clone(),
            "group".to_string(),
        )
    } else if let Some(qq) = row.owner_id.strip_prefix("person:") {
        if row.scope == "private" {
            let conv = format!("private:{qq}");
            (conv.clone(), conv, "private".to_string())
        } else {
            (row.scope.clone(), row.owner_id.clone(), row.scope.clone())
        }
    } else {
        let ev_scope = if row.scope == "private" {
            "private".to_string()
        } else {
            "group".to_string()
        };
        (row.owner_id.clone(), row.owner_id.clone(), ev_scope)
    };

    (person_id, card_scope, ev_conv, ev_scope)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        prepare_connection, recall, write_memory, FileStamp, MemoryInput, MemoryStore,
        ModelResources, Provenance, SemanticQuery, VerifiedMessage,
    };
    use std::path::{Path, PathBuf};

    struct TestResources(PathBuf);

    impl ModelResources for TestResources {
        fn resources_dir(&self) -> &Path {
            &self.0
        }

        fn read_model_file(&self, _relative: &str) -> Option<Vec<u8>> {
            None
        }

        fn model_file_stamp(&self, _relative: &str) -> Option<FileStamp> {
            None
        }
    }

    fn unit_vector(seed: f32) -> Vec<f32> {
        let mut v = vec![0.0f32; crate::MULTILINGUAL_E5_SMALL.dimensions];
        v[0] = seed;
        v[1] = (1.0 - seed * seed).max(0.0).sqrt();
        v
    }

    fn seed_legacy_db(conn: &Connection) {
        conn.execute_batch(include_str!("../spec/memory-schema.sql"))
            .unwrap();
        let rows = [
            (
                "group:101",
                "group",
                "fact",
                Some("爬山"),
                "周六早上一起去爬山看日出",
                "unknown",
                0,
            ),
            (
                "group:101",
                "group",
                "topic",
                Some("豆浆"),
                "喜欢喝热豆浆不放糖",
                "manual",
                0,
            ),
            (
                "private:7001",
                "private",
                "preference",
                Some("作息"),
                "晚上十一点之后休息",
                "agents-md",
                0,
            ),
            (
                "group:101",
                "group",
                "impression",
                Some("5001"),
                "说话温柔爱带零食",
                "auto-digest",
                0,
            ),
            (
                "group:101",
                "group",
                "impression",
                Some("5001"),
                "重复同一群同一人的第二条印象",
                "import",
                0,
            ),
            (
                "private:7001",
                "private",
                "impression",
                Some("7001"),
                "认真工作但偶尔熬夜",
                "manual",
                0,
            ),
            (
                "group:101",
                "group",
                "impression",
                Some("5002"),
                "已归档旧印象",
                "auto-digest",
                1,
            ),
        ];
        for (owner_id, scope, kind, subject, content, source, archived) in rows {
            let id = write_memory(
                conn,
                &MemoryInput {
                    owner_type: "session",
                    owner_id,
                    scope,
                    kind,
                    subject,
                    content,
                    tags: None,
                    source,
                    importance: 0.6,
                },
            )
            .unwrap();
            if archived != 0 {
                conn.execute("UPDATE memory SET archived = 1 WHERE id = ?1", [id])
                    .unwrap();
            }
        }
        conn.execute("PRAGMA user_version = 1", []).unwrap();
    }

    #[test]
    fn private_impression_cannot_be_promoted_to_group_evidence() {
        let store = MemoryStore::open_prepared(
            Connection::open_in_memory().unwrap(),
            Some("private:9".into()),
        )
        .unwrap();
        store.conn().execute_batch(
            "INSERT INTO memory(owner_type,owner_id,scope,kind,subject,content,source,created_at)
             VALUES('session','group:7','private','impression','12','note','fixture',1);"
        ).unwrap();
        store.migrator().unwrap().run_to_completion().unwrap();
        assert!(store
            .for_reader("group:7")
            .visible_cards()
            .unwrap()
            .is_empty());
        let cards = store.for_reader("private:9").visible_cards().unwrap();
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].evidence[0].scope, "private");
    }

    #[test]
    fn migration_is_resumable_preserves_verified_facts_and_creates_no_duplicate_cards() {
        let conn = prepare_connection(Connection::open_in_memory().unwrap()).unwrap();
        // Verify prepare_connection stays at SCHEMA_VERSION (5), untouched by migration.
        assert_eq!(
            conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            SCHEMA_VERSION
        );
        // Simulate legacy rows inserted without provenance + one pre-existing verified Fact.
        let store = MemoryStore::from_connection(conn, Some("private:7001".to_string()));
        // Re-seed via raw connection inside MemoryStore? Easier: open in-memory, seed v1, then prepare_connection.
        drop(store);

        let conn = Connection::open_in_memory().unwrap();
        seed_legacy_db(&conn);
        let conn = prepare_connection(conn).unwrap();

        // Add one verified fact row before migration to confirm migration preserves it.
        let store = MemoryStore::open_prepared(conn, Some("private:7001".to_string())).unwrap();
        let verified = store
            .for_reader("private:7001")
            .write_message(
                VerifiedMessage {
                    id: "msg-verified-1",
                    text: "我明确说过不喜欢辣",
                    author_id: "7001",
                    position: (100, 1),
                },
                None,
            )
            .unwrap()
            .unwrap();

        let resources = Arc::new(TestResources(PathBuf::from("synthetic-resources")));
        let model = DenseModel::with_loader(|_| {
            Some(Box::new(|texts| {
                Some(texts.iter().map(|_| unit_vector(0.8)).collect())
            }))
        });

        // Step batch-by-batch with batch_size=2 and simulate interruption after first provenance step,
        // first embeddings step, and first initial_cards step.
        {
            let mut migrator = store
                .migrator()
                .unwrap()
                .with_batch_size(2)
                .with_embedding_batch_size(2)
                .with_model_resources(resources.clone())
                .with_dense_model(Some(&model));
            migrator
                .record_backup_path("backups/memory/pre-migration.zip")
                .unwrap();

            let s1 = migrator.step().unwrap();
            assert_eq!(
                s1,
                StepOutcome::Progressed {
                    phase: MigrationPhase::Provenance,
                    processed: 2,
                    last_id: 2,
                }
            );
            // Concurrent recall works mid-migration!
            let hits = recall(
                &store.for_reader("group:101"),
                "周六早上一起去爬山看日出",
                None,
                5,
                &[],
            )
            .unwrap();
            assert!(!hits.is_empty());
        }

        // Resume with a brand-new migrator instance from last_id = 2.
        {
            let mut resumed = store
                .migrator()
                .unwrap()
                .with_batch_size(2)
                .with_embedding_batch_size(2)
                .with_model_resources(resources.clone())
                .with_dense_model(Some(&model));
            let st = resumed.status().unwrap();
            assert_eq!(st.provenance.last_id, 2);
            assert_eq!(st.provenance.status, STATUS_IN_PROGRESS);
            assert_eq!(
                st.backup_path.as_deref(),
                Some("backups/memory/pre-migration.zip")
            );

            // Step until embeddings progresses once, then simulate another interruption.
            loop {
                match resumed.step().unwrap() {
                    StepOutcome::Progressed {
                        phase: MigrationPhase::Embeddings,
                        last_id,
                        ..
                    } => {
                        assert_eq!(last_id, 2);
                        break;
                    }
                    StepOutcome::Completed => panic!("completed before embeddings"),
                    _ => {}
                }
            }
        }

        // Resume again until initial_cards progresses once, then interrupt and finish.
        {
            let mut resumed2 = store
                .migrator()
                .unwrap()
                .with_batch_size(2)
                .with_embedding_batch_size(2)
                .with_model_resources(resources.clone())
                .with_dense_model(Some(&model));
            assert_eq!(resumed2.status().unwrap().embeddings.last_id, 2);
            loop {
                match resumed2.step().unwrap() {
                    StepOutcome::Progressed {
                        phase: MigrationPhase::InitialCards,
                        ..
                    } => break,
                    StepOutcome::Completed => panic!("completed before initial_cards"),
                    _ => {}
                }
            }
        }

        // Final resume to completion.
        let mut final_migrator = store
            .migrator()
            .unwrap()
            .with_batch_size(2)
            .with_embedding_batch_size(2)
            .with_model_resources(resources)
            .with_dense_model(Some(&model));
        let final_status = final_migrator.run_to_completion().unwrap();
        assert!(final_status.complete);
        assert_eq!(final_status.provenance.status, STATUS_COMPLETED);
        assert_eq!(final_status.embeddings.status, STATUS_COMPLETED);
        assert_eq!(final_status.initial_cards.status, STATUS_COMPLETED);

        // Verified fact stayed Fact; all legacy rows stayed Inference.
        let hits = store
            .for_reader("private:7001")
            .search("不喜欢辣", &[], 5)
            .unwrap();
        assert_eq!(hits[0].id, verified.id);
        assert!(matches!(hits[0].provenance, Provenance::Fact));

        let legacy_hits = store
            .for_reader("private:7001")
            .search("晚上十一点", &[], 5)
            .unwrap();
        assert!(matches!(legacy_hits[0].provenance, Provenance::Inference));

        // Cards: 2 unique active cards (5001@group:101, 7001@private:7001), no duplicates, no archived card.
        let cards = store.admin().list_people_cards(None).unwrap();
        assert_eq!(cards.len(), 2, "expected 2 cards: {cards:?}");
        for card in &cards {
            assert_eq!(card.active_version, Some(1));
            assert_eq!(card.version_count, 1);
            assert_eq!(card.provenance.as_deref(), Some("inference"));
        }

        // Embeddings populated for all 7 non-archived rows; concurrent hybrid recall works!
        let dense_hits = recall(
            &store.for_reader("group:101"),
            "周六爬山",
            Some(SemanticQuery {
                query: "周六爬山",
                resources: Arc::new(TestResources(PathBuf::from("synthetic-resources"))),
                model: Some(&model),
            }),
            5,
            &[],
        )
        .unwrap();
        assert!(!dense_hits.is_empty());

        // Calling step() again is a complete no-op and does not bump PRAGMA user_version.
        assert_eq!(final_migrator.step().unwrap(), StepOutcome::Completed);
        assert_eq!(store.admin().list_people_cards(None).unwrap().len(), 2);
    }

    #[test]
    fn unavailable_onnx_weights_gracefully_skip_embeddings_and_complete_initial_cards() {
        let conn = Connection::open_in_memory().unwrap();
        seed_legacy_db(&conn);
        let store = MemoryStore::open_prepared(conn, Some("private:7001".to_string())).unwrap();
        let resources = Arc::new(TestResources(PathBuf::from("missing-weights")));
        let unavailable_model = DenseModel::with_loader(|_| None);

        let mut migrator = store
            .migrator()
            .unwrap()
            .with_model_resources(resources)
            .with_dense_model(Some(&unavailable_model));
        let status = migrator.run_to_completion().unwrap();
        assert!(status.complete);
        assert_eq!(status.provenance.status, STATUS_COMPLETED);
        assert_eq!(status.embeddings.status, STATUS_SKIPPED_UNAVAILABLE);
        assert_eq!(status.initial_cards.status, STATUS_COMPLETED);
        assert_eq!(store.admin().list_people_cards(None).unwrap().len(), 2);
    }

    #[test]
    fn embedding_migration_does_not_checkpoint_past_concurrently_mutated_row() {
        let dir =
            std::env::temp_dir().join(format!("her-migrate-concurrent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("memory.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        seed_legacy_db(&conn);
        let conn = prepare_connection(conn).unwrap();
        let store = MemoryStore::open_prepared(conn, Some("private:7001".to_string())).unwrap();

        let resources = Arc::new(TestResources(PathBuf::from("synthetic-resources")));
        let mutated_once = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mutated_flag = Arc::clone(&mutated_once);
        let db_path_for_loader = db_path.clone();
        let model = DenseModel::with_loader(move |_| {
            let flag = Arc::clone(&mutated_flag);
            let path = db_path_for_loader.clone();
            Some(Box::new(move |texts| {
                // During the first non-empty batch encoding (outside any SQLite tx),
                // concurrently mutate row id=2's content so its conditional insert skips.
                if !texts.is_empty() && !flag.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    let c = Connection::open(&path).unwrap();
                    c.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
                    c.execute(
                        "UPDATE memory SET content = ?1 WHERE id = 2",
                        ["并发修改后的新内容：周六下午改去博物馆"],
                    )
                    .unwrap();
                }
                Some(texts.iter().map(|_| unit_vector(0.8)).collect())
            }))
        });

        let mut migrator = store
            .migrator()
            .unwrap()
            .with_batch_size(10)
            .with_embedding_batch_size(3)
            .with_model_resources(resources)
            .with_dense_model(Some(&model));

        // Advance past provenance first.
        loop {
            match migrator.step().unwrap() {
                StepOutcome::Progressed {
                    phase: MigrationPhase::Embeddings,
                    last_id,
                    ..
                } => {
                    assert!(
                        last_id < 2,
                        "last_id must NOT advance past skipped row id=2 (got {last_id})"
                    );
                    break;
                }
                StepOutcome::Completed => panic!("completed before embeddings"),
                _ => {}
            }
        }

        // Complete migration; the next embeddings step must retry row id=2 and populate its embedding!
        let status = migrator.run_to_completion().unwrap();
        assert!(status.complete);
        assert_eq!(status.embeddings.status, STATUS_COMPLETED);

        let verify_conn = Connection::open(&db_path).unwrap();
        let emb_len: i64 = verify_conn
            .query_row(
                "SELECT length(embedding) FROM memory_embedding_cache WHERE memory_id = 2",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            emb_len > 0,
            "mutated row id=2 must have its embedding populated after retry"
        );
        drop(verify_conn);
        drop(migrator);
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r5_06_run_until_stopped_terminates_on_incarnation_mismatch_without_second_batch() {
        check_replacement_during_embedding(false);
    }

    #[test]
    fn r6_migration_must_not_adopt_a_new_incarnation_after_live_demand() {
        check_replacement_during_embedding(true);
    }

    #[test]
    fn r6_migration_stop_on_final_encode_discards_the_entire_batch() {
        check_interrupted_batch(false);
    }

    #[test]
    fn r6_migration_stop_during_model_loading_does_not_record_unavailability() {
        check_interrupted_batch(true);
    }

    fn check_interrupted_batch(stop_at_load: bool) {
        let conn = Connection::open_in_memory().unwrap();
        seed_legacy_db(&conn);
        let store = MemoryStore::open_prepared(conn, Some("private:7001".into())).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let loader_stop = Arc::clone(&stop);
        let model = DenseModel::with_loader(move |_| {
            if stop_at_load {
                loader_stop.store(true, Ordering::Release);
                return None;
            }
            let during = Arc::clone(&loader_stop);
            Some(Box::new(move |texts: &[String]| {
                during.store(true, Ordering::Release);
                Some(texts.iter().map(|_| unit_vector(0.8)).collect())
            }))
        });
        let mut migrator = store
            .migrator()
            .unwrap()
            .with_embedding_batch_size(1)
            .with_model_resources(Arc::new(TestResources(PathBuf::from(
                "synthetic-resources",
            ))))
            .with_dense_model(Some(&model));
        let before = migrator.status().unwrap();
        let stopped = migrator.run_until_stopped(&stop).unwrap();
        assert!(
            stop.load(Ordering::Acquire),
            "control must reach the final model callback"
        );
        assert_eq!(stopped.embeddings, before.embeddings);
        assert_eq!(stopped.initial_cards, before.initial_cards);
        let rows: i64 = store
            .conn()
            .query_row("SELECT COUNT(*) FROM memory_embedding_cache", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(rows, 0);
    }

    fn check_replacement_during_embedding(defer_after_first: bool) {
        let dir = std::env::temp_dir().join(format!(
            "her-memory-job-{}-{}-{defer_after_first}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir(&dir).unwrap();
        let db_path = dir.join("memory.db");
        let conn = crate::prepare_connection(Connection::open(&db_path).unwrap()).unwrap();
        let store = crate::MemoryStore::open_prepared(conn, None).unwrap();
        let reader = store.for_reader("private:9001");
        for idx in 1..=3 {
            reader
                .write(&crate::NewMemory {
                    owner_type: "session",
                    scope: Some("private"),
                    kind: "fact",
                    subject: Some("迁移测试"),
                    content: &format!("迁移条目 {idx}"),
                    tags: None,
                    source: "fixture",
                    importance: 0.7,
                })
                .unwrap();
        }
        drop(reader);

        let encoded_items = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let encoded_items_bg = std::sync::Arc::clone(&encoded_items);
        let db_for_encoder = db_path.clone();
        let resources = Arc::new(TestResources(PathBuf::from("synthetic-resources")));
        let weak_model = Arc::new(std::sync::OnceLock::<
            std::sync::Weak<crate::dense::DenseModel>,
        >::new());
        let model_ref = Arc::clone(&weak_model);
        let live_resources = Arc::clone(&resources);
        let model = Arc::new(crate::dense::DenseModel::with_loader(move |_| {
            let calls = Arc::clone(&encoded_items_bg);
            let path = db_for_encoder.clone();
            let model_ref = Arc::clone(&model_ref);
            let resources = Arc::clone(&live_resources);
            Some(Box::new(move |texts: &[String]| {
                if calls.fetch_add(texts.len(), Ordering::AcqRel) == 0 {
                    let other = Connection::open(&path).unwrap();
                    crate::rotate_incarnation(&other).unwrap();
                    if defer_after_first {
                        // A live query arriving during encoding defers this batch before its second row.
                        let model = model_ref.get().unwrap().upgrade().unwrap();
                        let attempt = model.try_start_query(
                            resources.clone(),
                            "live demand".into(),
                            std::time::Instant::now() + std::time::Duration::from_secs(1),
                        );
                        assert!(matches!(
                            attempt,
                            Err(crate::dense::DenseUnavailableReason::Busy)
                        ));
                    }
                }
                Some(texts.iter().map(|_| unit_vector(0.8)).collect())
            }))
        }));
        assert!(weak_model.set(Arc::downgrade(&model)).is_ok());

        let mut migrator = store
            .migrator()
            .unwrap()
            .with_batch_size(10)
            .with_embedding_batch_size(2)
            .with_model_resources(resources)
            .with_dense_model(Some(&model));

        let stop = AtomicBool::new(false);
        let err = migrator.run_until_stopped(&stop).unwrap_err();
        assert!(
            err.to_string().contains("incarnation changed"),
            "library migration loop must propagate incarnation mismatch, got: {err}"
        );
        assert_eq!(
            encoded_items.load(std::sync::atomic::Ordering::Acquire),
            if defer_after_first { 1 } else { 2 },
            "obsolete migration must not request a later batch"
        );
        let cached: i64 = store
            .conn()
            .query_row("SELECT COUNT(*) FROM memory_embedding_cache", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(
            cached, 0,
            "mismatched migration job must publish zero embeddings into replaced incarnation"
        );

        drop(migrator);
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
