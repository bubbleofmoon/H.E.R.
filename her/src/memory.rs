//! Bridge-specific database selection, containment and owner configuration.

pub(crate) mod legacy_impressions;

use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::path::PathBuf;

use crate::runtime::{PathIntent, RuntimeArea, RuntimeContext};
#[cfg(test)]
pub(crate) use fixture::{
    install as install_fixture_embeddings, install_loader as install_fixture_embedding_loader,
    install_open_probe,
};
pub use her_memory::{
    index_hint_within, run_sql_within, search_error_message, ActiveMemoryRecord,
    AffinityAdminAction, CardEvidenceInput, DigestCardWrite, DigestCursor, DigestMemorySupersession,
    EventSourceLink, ForgetError, Hit, ImpressionCardEvidence, MemoryMigrator, MemoryStore,
    MigrationPhaseState, MigrationStatus, NewDatedEvent, NewMemory, PersonCardDetail, StepOutcome,
    VerifiedMessage, VisibleCard,
};
#[cfg(test)]
pub use her_memory::{
    list_acl_json, segment, write_memory, AffinityRejectReason, AffinityUpdateOutcome, MemoryInput,
};

struct RuntimeModelResources(RuntimeContext);

impl her_memory::ModelResources for RuntimeModelResources {
    fn resources_dir(&self) -> &std::path::Path {
        self.0.resources_dir()
    }

    fn read_model_file(&self, relative: &str) -> Option<Vec<u8>> {
        self.0.read_file(RuntimeArea::Resources, relative).ok()
    }

    fn model_file_stamp(&self, relative: &str) -> Option<her_memory::FileStamp> {
        let path = self
            .0
            .resolve_path(RuntimeArea::Resources, relative, PathIntent::ReadFile)
            .ok()?;
        let metadata = std::fs::metadata(path).ok()?;
        Some(her_memory::FileStamp::from_metadata(&metadata))
    }
}

struct DirectoryModelResources(PathBuf);

impl DirectoryModelResources {
    fn resolve_relative(&self, relative: &str) -> Option<PathBuf> {
        let rel = std::path::Path::new(relative);
        if rel.is_absolute()
            || rel
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir | std::path::Component::Prefix(_)))
        {
            return None;
        }
        let joined = self.0.join(rel);
        crate::guarded_file::open_no_follow_regular(&joined, false).ok()?;
        Some(joined)
    }
}

impl her_memory::ModelResources for DirectoryModelResources {
    fn resources_dir(&self) -> &std::path::Path {
        &self.0
    }

    fn read_model_file(&self, relative: &str) -> Option<Vec<u8>> {
        let path = self.resolve_relative(relative)?;
        std::fs::read(path).ok()
    }

    fn model_file_stamp(&self, relative: &str) -> Option<her_memory::FileStamp> {
        let path = self.resolve_relative(relative)?;
        let metadata = std::fs::metadata(path).ok()?;
        Some(her_memory::FileStamp::from_metadata(&metadata))
    }
}

/// Build a read-only `ModelResources` provider over an isolated local `resources/` directory
/// without mutating or opening SQLite under that root.
pub(crate) fn model_resources_from_dir(
    dir: PathBuf,
) -> std::sync::Arc<dyn her_memory::ModelResources> {
    std::sync::Arc::new(DirectoryModelResources(dir))
}

/// A model selector is process-local. Deploying files never activates inference.
pub(crate) fn selected_dense_spec() -> Option<her_memory::DenseModelSpec> {
    static SELECTION: std::sync::LazyLock<Option<her_memory::DenseModelSpec>> =
        std::sync::LazyLock::new(|| {
            let name = std::env::var_os("HER_DENSE_MODEL")?;
            if name == her_memory::MULTILINGUAL_E5_SMALL.id {
                Some(her_memory::MULTILINGUAL_E5_SMALL)
            } else {
                crate::safe_eprintln!("[memory] unsupported HER_DENSE_MODEL, using sparse recall");
                None
            }
        });
    SELECTION.clone()
}

/// Resolve the active process/shadow dense model handle for Wake recall, if dense mode is enabled.
pub(crate) fn dense_model_for_wake(context: &RuntimeContext) -> Option<her_memory::DenseModel> {
    dense_model(context)
}

/// Resolve the `ModelResources` provider for runtime or isolated shadow directory lookups.
pub(crate) fn model_resources(
    context: &RuntimeContext,
) -> std::sync::Arc<dyn her_memory::ModelResources> {
    if let Some(res) = context
        .shadow
        .as_ref()
        .and_then(|shadow| shadow.model_resources.as_ref())
    {
        return std::sync::Arc::clone(res);
    }
    std::sync::Arc::new(RuntimeModelResources(context.clone()))
}

fn dense_model(context: &RuntimeContext) -> Option<her_memory::DenseModel> {
    if let Some(shadow) = &context.shadow {
        if !shadow.allow_dense {
            return None;
        }
        if let Some(model) = &shadow.dense_model {
            return Some(model.clone());
        }
    }
    if context.scenario.is_some() {
        return None;
    }
    #[cfg(test)]
    if let Some(model) = fixture::model(context) {
        return Some(model);
    }
    selected_dense_spec().map(|spec| her_memory::DenseModel::shared().with_spec(spec))
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn recall(
    reader: &her_memory::Reader<'_>,
    text: &str,
    semantic: Option<(&RuntimeContext, &str)>,
    limit: usize,
    exclude: &[i64],
) -> rusqlite::Result<Vec<Hit>> {
    // Offline evaluations use disposable resources and sparse recall. Even
    // an unavailable model would register the temporary path in the shared runner.
    let semantic = semantic.filter(|(context, _)| context.scenario.is_none());
    if let Some((context, _)) = semantic {
        if let Some(shadow) = &context.shadow {
            if !shadow.allow_dense {
                return her_memory::recall_with_config(
                    reader, text, None, None, limit, exclude, &shadow.recall_config(),
                );
            }
        }
    }
    let model = semantic.and_then(|(context, _)| dense_model(context));
    let semantic = semantic.zip(model.as_ref()).map(|((context, query), model)| her_memory::SemanticQuery {
        query,
        resources: std::sync::Arc::new(RuntimeModelResources(context.clone())),
        model: Some(model),
    });
    her_memory::recall(reader, text, semantic, limit, exclude)
}

/// A selected runtime always owns its database under its memory directory.
pub fn db_path_for_runtime(context: &RuntimeContext) -> Result<PathBuf, String> {
    context
        .resolve_path(RuntimeArea::Memory, "memory.db", PathIntent::WriteFile)
        .map_err(str::to_string)
}

/// Whether `data/memory.db` exists under the selected runtime, failing closed on path or stat errors.
pub(crate) fn db_exists_for_runtime(context: &RuntimeContext) -> Result<bool, String> {
    let path = db_path_for_runtime(context)?;
    match std::fs::symlink_metadata(&path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("cannot inspect memory database: {e}")),
    }
}

fn validated_db_path_for_runtime_nonblocking(context: &RuntimeContext) -> Result<PathBuf, String> {
    // SQLite opens its own sidecars outside Rust's filesystem wrappers. Validate every
    // existing leaf immediately before opening, then ask SQLite not to follow a reparse
    // point at the database itself.
    let checked_candidate = |suffix: &str| -> Result<PathBuf, String> {
        let candidate = context
            .resolve_path(
                RuntimeArea::Memory,
                &format!("memory.db{suffix}"),
                PathIntent::WriteFile,
            )
            .map_err(|_| "selected memory database is unavailable".to_string())?;
        crate::guarded_file::open_no_follow_regular(&candidate, true)
            .map_err(|_| "selected memory database is unavailable".to_string())?;
        Ok(candidate)
    };
    for suffix in ["-wal", "-shm", "-journal"] {
        let _ = checked_candidate(suffix)?;
    }
    checked_candidate("")
}

fn validated_db_path_for_runtime(context: &RuntimeContext) -> Result<PathBuf, String> {
    for attempt in 0..10 {
        match validated_db_path_for_runtime_nonblocking(context) {
            Ok(path) => return Ok(path),
            Err(err) => {
                if !cfg!(windows) || attempt == 9 {
                    return Err(err);
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
    }
    Err("selected memory database is unavailable".to_string())
}

/// Acquire `locks/restore-writers.lock` and validate sidecars without sleeping while holding the
/// restore gate; if Windows sidecar unlink contention occurs, drop the gate before sleeping.
fn open_under_wake_gate_within<T>(
    context: &RuntimeContext,
    deadline: std::time::Instant,
    open_fn: impl Fn(&std::path::Path, std::time::Duration, Option<std::fs::File>) -> Result<T, String>,
) -> Result<T, String> {
    for attempt in 0..10 {
        if std::time::Instant::now() >= deadline {
            return Err("memory wake budget expired".into());
        }
        let restore_gate = crate::restore::writer_gate_shared_within(context, deadline)?;
        if crate::restore::recovery_pending(context) {
            return Err(crate::restore::RECOVERY_REASON.into());
        }
        match validated_db_path_for_runtime_nonblocking(context) {
            Ok(path) => {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    return Err("memory wake budget expired".into());
                }
                return open_fn(&path, remaining, restore_gate);
            }
            Err(err) => {
                drop(restore_gate);
                if !cfg!(windows) || attempt == 9 {
                    return Err(err);
                }
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    return Err("memory wake budget expired".into());
                }
                std::thread::sleep(remaining.min(std::time::Duration::from_millis(5)));
            }
        }
    }
    Err("selected memory database is unavailable".into())
}

/// Open an existing database read-only, sharing runtime selection and sidecar containment
/// with the bridge. Never creates the source or follows a redirected database leaf.
pub fn open_read_only_for_runtime(context: &RuntimeContext) -> Result<Connection, String> {
    let path = validated_db_path_for_runtime(context)?;
    Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| "cannot open memory backup source".to_string())
}

/// Rotate the selected `memory.db` incarnation after a restore while the caller holds
/// `writer_gate_exclusive`; returns `Ok(())` only when absent or uninitialized (`memory` table missing).
pub(crate) fn rotate_incarnation_on_restore(context: &RuntimeContext) -> Result<(), String> {
    if !db_exists_for_runtime(context)? {
        return Ok(());
    }
    let path = validated_db_path_for_runtime(context)?;
    let conn = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|e| format!("cannot open restored memory database for incarnation rotation: {e}"))?;
    let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
    let user_version: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(|e| format!("cannot read restored memory database version: {e}"))?;
    if user_version > her_memory::SCHEMA_VERSION {
        return Err("unsupported memory database version".to_string());
    }
    let has_memory: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='memory')",
            [],
            |r| r.get(0),
        )
        .map_err(|e| format!("cannot inspect restored memory database schema: {e}"))?;
    if has_memory {
        her_memory::rotate_incarnation(&conn)
            .map_err(|e| format!("cannot rotate restored memory database incarnation: {e}"))?;
    }
    Ok(())
}

/// Open an existing SQLite database under `root/<area>/<db_name>` strictly read-only without
/// mutating the root or creating WAL/SHM sidecars when none are active. Returns `Ok(None)` when absent.
pub(crate) fn open_sqlite_read_only(
    root: &std::path::Path,
    area: &str,
    db_name: &str,
) -> Result<Option<Connection>, String> {
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = format!("{db_name}{suffix}");
        crate::runtime::resolve_contained_path(root, area, &sidecar, PathIntent::ReadOptionalFile)
            .map_err(|_| format!("selected {db_name} database is unavailable"))?;
    }
    let path =
        crate::runtime::resolve_contained_path(root, area, db_name, PathIntent::ReadOptionalFile)
            .map_err(|_| format!("selected {db_name} database is unavailable"))?;
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() && !crate::guarded_file::is_link(&meta) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        _ => return Err(format!("selected {db_name} database is unavailable")),
    }
    let wal_path = path.with_file_name(format!("{db_name}-wal"));
    let shm_path = path.with_file_name(format!("{db_name}-shm"));
    let wal_active = matches!(std::fs::symlink_metadata(&wal_path), Ok(m) if m.len() > 0)
        || std::fs::symlink_metadata(&shm_path).is_ok();
    let conn = if !wal_active {
        if let Some(raw) = path.to_str() {
            let escaped = raw
                .replace('%', "%25")
                .replace('#', "%23")
                .replace('?', "%3F")
                .replace('\\', "/");
            let uri = if escaped.starts_with('/') {
                format!("file://{escaped}?mode=ro&immutable=1")
            } else {
                format!("file:///{escaped}?mode=ro&immutable=1")
            };
            Connection::open_with_flags(
                uri,
                OpenFlags::SQLITE_OPEN_READ_ONLY
                    | OpenFlags::SQLITE_OPEN_NOFOLLOW
                    | OpenFlags::SQLITE_OPEN_URI,
            )
        } else {
            Connection::open_with_flags(
                &path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )
        }
    } else {
        Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
    }
    .map_err(|_| format!("cannot open {db_name} read-only"))?;
    let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
    Ok(Some(conn))
}

/// Open an existing `data/memory.db` at `root` strictly read-only without mutating the root
/// or creating WAL/SHM sidecars when none are active. Returns `Ok(None)` when absent.
pub(crate) fn open_read_only_at_root(root: &std::path::Path) -> Result<Option<Connection>, String> {
    open_sqlite_read_only(root, "data", "memory.db")
}

/// Open the selected runtime's memory database without imposing caller-specific PRAGMA policy.
#[cfg(test)]
pub fn open_for_runtime(context: &RuntimeContext) -> Result<Connection, String> {
    let _restore_gate = crate::restore::writer_gate_shared(context)?;
    open_for_runtime_unlocked(context)
}

fn open_for_runtime_unlocked(context: &RuntimeContext) -> Result<Connection, String> {
    let path = validated_db_path_for_runtime(context)?;
    Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| "cannot open selected memory database".to_string())
}

/// Open the selected runtime's database at the current memory schema version.
pub fn open_ready_for_runtime(context: &RuntimeContext) -> Result<Connection, String> {
    let _restore_gate = crate::restore::writer_gate_shared(context)?;
    her_memory::prepare_connection(open_for_runtime_unlocked(context)?)
}

pub fn open_store(context: &RuntimeContext, cfg: &Value) -> Result<MemoryStore, String> {
    let restore_gate = crate::restore::writer_gate_shared(context)?;
    open_store_under_gate(context, cfg, restore_gate)
}

/// Open `MemoryStore` for a deadline-bounded Wake operation, capping restore-gate waits,
/// Windows sidecar retries (without holding the restore lock across sleep), and SQLite busy timeout.
pub(crate) fn open_store_within(
    context: &RuntimeContext,
    cfg: &Value,
    deadline: std::time::Instant,
) -> Result<MemoryStore, String> {
    open_under_wake_gate_within(context, deadline, |path, remaining, restore_gate| {
        #[cfg(test)]
        fixture::record_open(context);
        let raw_conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|_| "cannot open selected memory database".to_string())?;
        let guard = her_memory::SqlDeadlineGuard::arm(&raw_conn, deadline)
            .map_err(str::to_string)?;
        let prep = her_memory::prepare_connection_with_timeout(raw_conn, remaining);
        if guard.finish() {
            return Err("memory wake budget expired".into());
        }
        let conn = prep?;
        let store = MemoryStore::from_prepared_connection(
            conn,
            crate::social_state::owner_conversation(cfg),
        );
        Ok(match restore_gate {
            Some(guard) => store.with_guard(guard),
            None => store,
        })
    })
}

/// Open an existing `memory.db` strictly read-only (with provenance) for detached Wake dense
/// ranking, bounding restore-gate, sidecar retries (never sleeping under lock), and SQLite busy waits.
pub(crate) fn open_read_only_for_wake(
    context: &RuntimeContext,
    cfg: &Value,
    deadline: std::time::Instant,
) -> Result<MemoryStore, String> {
    open_under_wake_gate_within(context, deadline, |path, remaining, restore_gate| {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|_| "cannot open selected memory database".to_string())?;
        let _ = conn.busy_timeout(remaining);
        let guard = her_memory::SqlDeadlineGuard::arm(&conn, deadline)
            .map_err(str::to_string)?;
        let opened = MemoryStore::open_read_only_prepared(
            conn,
            crate::social_state::owner_conversation(cfg),
        );
        if guard.finish() {
            return Err("memory wake budget expired".into());
        }
        let store = opened?;
        Ok(match restore_gate {
            Some(guard) => store.with_guard(guard),
            None => store,
        })
    })
}

/// Open `MemoryStore` using a `locks/restore-writers.lock` shared guard already acquired by the
/// caller before taking inner locks such as `locks/social-v2.lock`.
pub(crate) fn open_store_under_gate(
    context: &RuntimeContext,
    cfg: &Value,
    restore_gate: Option<std::fs::File>,
) -> Result<MemoryStore, String> {
    if crate::restore::recovery_pending(context) {
        return Err(crate::restore::RECOVERY_REASON.into());
    }
    #[cfg(test)]
    fixture::record_open(context);
    let store = MemoryStore::open_prepared(
        open_for_runtime_unlocked(context)?,
        crate::social_state::owner_conversation(cfg),
    )?;
    Ok(match restore_gate {
        Some(guard) => store.with_guard(guard),
        None => store,
    })
}

/// Lock order (`CODING_STANDARDS.md`):
/// 1. `locks/memory-migration.lock` (exclusive to the active background/triggered migration runner)
/// 2. `locks/restore-writers.lock` (shared per batch via `restore::writer_gate_shared`)
/// 3. Short SQLite `memory.db` transactions, released before embedding inference.
///    For trait cleanup, drop the connection before trying `locks/social-v2.lock` once.
///    On contention defer cleanup to the next idempotent run and release both outer gates.
///
/// No migration gate spans `.await` or network I/O.
const MEMORY_MIGRATION_LOCK: &str = "locks/memory-migration.lock";

/// Handle for the background migration worker; stops and joins cleanly on shutdown/drop.
pub struct MigrationHandle {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl MigrationHandle {
    pub fn shutdown(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for MigrationHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn default_migration_status() -> MigrationStatus {
    let phase = |key: &str| MigrationPhaseState {
        key: key.to_string(),
        status: her_memory::migrate::STATUS_PENDING.to_string(),
        last_id: 0,
        backup_path: None,
        updated_at: 0,
    };
    MigrationStatus {
        complete: false,
        backup_path: None,
        provenance: phase(her_memory::migrate::PHASE_PROVENANCE),
        embeddings: phase(her_memory::migrate::PHASE_EMBEDDINGS),
        initial_cards: phase(her_memory::migrate::PHASE_INITIAL_CARDS),
    }
}

fn memory_db_exists(context: &RuntimeContext) -> Result<bool, String> {
    let path = validated_db_path_for_runtime(context)?;
    path.try_exists().map_err(|e| e.to_string())
}

fn read_db_incarnation_readonly(ro: &Connection) -> Result<Option<String>, String> {
    use rusqlite::OptionalExtension;
    let version: i64 = ro
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    if version > her_memory::SCHEMA_VERSION {
        return Err("unsupported memory database version".to_string());
    }
    let has_meta: bool = ro
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='memory_runtime_meta')",
            [],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    if !has_meta {
        return Ok(None);
    }
    ro.query_row(
        "SELECT incarnation FROM memory_runtime_meta WHERE id = 1",
        [],
        |r| r.get::<_, String>(0),
    )
    .optional()
    .map_err(|e| e.to_string())
}

fn verify_batch_incarnation_readonly(
    context: &RuntimeContext,
    expected_incarnation: &str,
) -> Result<bool, String> {
    if !memory_db_exists(context)? {
        return Ok(false);
    }
    let ro = open_read_only_for_runtime(context)?;
    Ok(read_db_incarnation_readonly(&ro)?.as_deref() == Some(expected_incarnation))
}

fn check_migration_stop(stop: &std::sync::atomic::AtomicBool) -> Result<(), String> {
    if stop.load(std::sync::atomic::Ordering::Acquire) {
        return Err("memory migration stopped".to_string());
    }
    Ok(())
}

fn migration_permitted(
    context: &RuntimeContext,
    stop: &std::sync::atomic::AtomicBool,
) -> Result<(), String> {
    check_migration_stop(stop)?;
    if crate::restore::recovery_pending(context) {
        return Err("memory migration deferred during restore recovery".to_string());
    }
    if !matches!(
        crate::supervisor::desired(context),
        crate::lifecycle::Effective::Act { wants, .. } if wants.jobs
    ) {
        return Err("memory migration held by desired state".to_string());
    }
    Ok(())
}

/// Read current memory migration status without mutating the database.
pub fn migration_status(context: &RuntimeContext) -> Result<(bool, MigrationStatus), String> {
    if !memory_db_exists(context)? {
        return Ok((false, default_migration_status()));
    }
    let _restore_gate = crate::restore::writer_gate_shared(context)?;
    let conn = open_read_only_for_runtime(context)?;
    let status = her_memory::migrate::status_readonly(&conn).map_err(|e| e.to_string())?;
    Ok((true, status))
}

fn acquire_migration_lock(
    context: &RuntimeContext,
    wait: std::time::Duration,
) -> Result<Option<std::fs::File>, String> {
    let deadline = std::time::Instant::now() + wait;
    loop {
        match context.open_locked_file(RuntimeArea::Data, MEMORY_MIGRATION_LOCK) {
            Ok(file) => return Ok(Some(file)),
            Err(error) if error == "runtime file is already locked" => {
                if std::time::Instant::now() >= deadline {
                    return Ok(None);
                }
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
            Err(error) => return Err(error),
        }
    }
}

/// Run migration batches (creating the pre-migration backup once if needed) while respecting `stop`.
pub fn run_migration_once(
    context: &RuntimeContext,
    stop: &std::sync::atomic::AtomicBool,
    max_steps: Option<usize>,
) -> Result<MigrationStatus, String> {
    // A concurrent migration can be closing or deleting SQLite sidecars. Only
    // probe the database until we own the lock, then validate every leaf at open.
    if !db_exists_for_runtime(context)? && !legacy_impressions::pending(context)? {
        return Ok(default_migration_status());
    }
    let _migration_lock = acquire_migration_lock(context, std::time::Duration::from_secs(5))?
        .ok_or_else(|| "another memory migration run is active".to_string())?;
    run_migration_locked(context, stop, max_steps, false)
}

fn run_migration_locked(
    context: &RuntimeContext,
    stop: &std::sync::atomic::AtomicBool,
    max_steps: Option<usize>,
    background: bool,
) -> Result<MigrationStatus, String> {
    migration_permitted(context, stop)?;
    let mut initial_incarnation: Option<String> = None;
    let precheck = if memory_db_exists(context)? {
        let _restore_gate = crate::restore::writer_gate_shared(context)?;
        let ro = open_read_only_for_runtime(context)?;
        let check = her_memory::migrate::precheck_readonly(&ro).map_err(|e| e.to_string())?;
        if check.user_version > her_memory::SCHEMA_VERSION {
            return Err("unsupported memory database version".to_string());
        }
        initial_incarnation = read_db_incarnation_readonly(&ro)?;
        Some(check)
    } else {
        None
    };
    if precheck.as_ref().is_some_and(|prior| prior.needs_backup) {
        let _restore_gate = crate::restore::writer_gate_shared(context)?;
        if let Some(ref inc) = initial_incarnation {
            if !verify_batch_incarnation_readonly(context, inc)? {
                return Err("memory database incarnation changed during migration".to_string());
            }
        }
        legacy_impressions::preflight_credentials_if_pending(context)?;
        migration_permitted(context, stop)?;
        let check = || migration_permitted(context, stop);
        let path = crate::backup::create_pre_migration_memory_backup(context, &check)?;
        migration_permitted(context, stop)?;
        if let Some(ref inc) = initial_incarnation {
            if !verify_batch_incarnation_readonly(context, inc)? {
                return Err("memory database incarnation changed during migration".to_string());
            }
        }
        let conn = her_memory::prepare_connection(open_for_runtime_unlocked(context)?)?;
        if initial_incarnation.is_none() {
            initial_incarnation = Some(her_memory::db_incarnation(&conn).map_err(|e| e.to_string())?);
        }
        let migrator = MemoryMigrator::new(&conn).map_err(|e| e.to_string())?;
        migrator
            .record_backup_path(&path.to_string_lossy())
            .map_err(|e| e.to_string())?;
    }

    let model = dense_model(context);
    // Social input may outlive an earlier completed migration or precede the first memory.db.
    if !legacy_impressions::import(context, stop)? {
        let Some(prior) = precheck.filter(|prior| prior.has_memory_table) else {
            return Ok(default_migration_status());
        };
        if background && !prior.needs_migration && !(prior.has_rows && model.is_some()) {
            return migration_status(context).map(|(_, status)| status);
        }
    }

    let resources = model_resources(context);

    let steps_limit = max_steps.unwrap_or(usize::MAX);
    let mut deferred_spins = 0usize;
    for _ in 0..steps_limit {
        if migration_permitted(context, stop).is_err() {
            break;
        }
        // Phase 1: select pending rows under the shared restore gate and short SQLite read,
        // then drop both connection and restore gate BEFORE any dense inference.
        enum Phase1 {
            Done(StepOutcome),
            Embed(her_memory::PendingEmbeddingBatch),
        }
        let phase1 = {
            let _restore_gate = crate::restore::writer_gate_shared(context)?;
            if let Some(ref inc) = initial_incarnation {
                if !verify_batch_incarnation_readonly(context, inc)? {
                    return Err("memory database incarnation changed during migration".to_string());
                }
            }
            let conn = her_memory::prepare_connection(open_for_runtime_unlocked(context)?)?;
            if initial_incarnation.is_none() {
                initial_incarnation =
                    Some(her_memory::db_incarnation(&conn).map_err(|e| e.to_string())?);
            }
            let mut migrator = MemoryMigrator::new(&conn)
                .map_err(|e| e.to_string())?
                .with_model_resources(std::sync::Arc::clone(&resources))
                .with_dense_model(model.as_ref());
            if let Some(batch) = migrator.select_embedding_batch().map_err(|e| e.to_string())? {
                Phase1::Embed(batch)
            } else {
                Phase1::Done(migrator.step().map_err(|e| e.to_string())?)
            }
        };
        let outcome = match phase1 {
            Phase1::Done(step_outcome) => step_outcome,
            Phase1::Embed(batch) => {
                if batch.rows.is_empty() {
                    let _restore_gate = crate::restore::writer_gate_shared(context)?;
                    if !verify_batch_incarnation_readonly(context, &batch.incarnation)? {
                        StepOutcome::IncarnationMismatch
                    } else {
                        let conn =
                            her_memory::prepare_connection(open_for_runtime_unlocked(context)?)?;
                        let migrator = MemoryMigrator::new(&conn)
                            .map_err(|e| e.to_string())?
                            .with_model_resources(std::sync::Arc::clone(&resources))
                            .with_dense_model(model.as_ref());
                        migrator
                            .publish_embedding_batch(&batch, [0u8; 32], Vec::new())
                            .map_err(|e| e.to_string())?
                    }
                } else if let Some(ref dense) = model {
                    // Phase 2: inference strictly outside SQLite transactions and restore gate.
                    let texts: Vec<String> = batch
                        .rows
                        .iter()
                        .map(|(_, subject, content)| {
                            dense.spec().passage(subject.as_deref(), content)
                        })
                        .collect();
                    match dense.encode_batch_interruptible(resources.as_ref(), &texts, stop) {
                        her_memory::BatchEncodeResult::Encoded {
                            fingerprint,
                            vectors,
                        } => {
                            // Phase 3: reacquire restore gate, verify existing DB incarnation readonly
                            // before opening read-write or modifying schema/metadata, then publish.
                            let _restore_gate = crate::restore::writer_gate_shared(context)?;
                            if !verify_batch_incarnation_readonly(context, &batch.incarnation)? {
                                StepOutcome::IncarnationMismatch
                            } else {
                                let conn = her_memory::prepare_connection(
                                    open_for_runtime_unlocked(context)?,
                                )?;
                                let migrator = MemoryMigrator::new(&conn)
                                    .map_err(|e| e.to_string())?
                                    .with_model_resources(std::sync::Arc::clone(&resources))
                                    .with_dense_model(model.as_ref());
                                migrator
                                    .publish_embedding_batch(&batch, fingerprint, vectors)
                                    .map_err(|e| e.to_string())?
                            }
                        }
                        her_memory::BatchEncodeResult::DeferredBusy => {
                            StepOutcome::EmbeddingsDeferred
                        }
                        her_memory::BatchEncodeResult::Unavailable => {
                            let _restore_gate = crate::restore::writer_gate_shared(context)?;
                            if !verify_batch_incarnation_readonly(context, &batch.incarnation)? {
                                StepOutcome::IncarnationMismatch
                            } else {
                                let conn = her_memory::prepare_connection(
                                    open_for_runtime_unlocked(context)?,
                                )?;
                                let migrator = MemoryMigrator::new(&conn)
                                    .map_err(|e| e.to_string())?
                                    .with_model_resources(std::sync::Arc::clone(&resources))
                                    .with_dense_model(model.as_ref());
                                migrator
                                    .mark_embeddings_unavailable_for_batch(&batch)
                                    .map_err(|e| e.to_string())?
                            }
                        }
                    }
                } else {
                    StepOutcome::Completed
                }
            }
        };
        match outcome {
            StepOutcome::Completed => break,
            StepOutcome::IncarnationMismatch => {
                return Err("memory database incarnation changed during migration".to_string());
            }
            StepOutcome::EmbeddingsDeferred => {
                deferred_spins += 1;
                if deferred_spins >= 16 {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            _ => {
                deferred_spins = 0;
            }
        }
        std::thread::yield_now();
    }

    migration_status(context).map(|(_, status)| status)
}

/// Spawn background first-start migration for legacy memory rows and social traits.
/// Respects `RuntimeContext` guards and stops cleanly when the returned handle is shut down or dropped.
pub fn spawn_background_migration(context: RuntimeContext) -> MigrationHandle {
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let thread_stop = std::sync::Arc::clone(&stop);
    let thread = std::thread::Builder::new()
        .name("memory-migration".into())
        .spawn(move || {
            if migration_permitted(&context, &thread_stop).is_err() {
                return;
            }
            if matches!(db_exists_for_runtime(&context), Ok(false))
                && matches!(legacy_impressions::pending(&context), Ok(false))
            {
                return;
            }
            let Ok(Some(_migration_lock)) =
                acquire_migration_lock(&context, std::time::Duration::ZERO)
            else {
                return;
            };
            if let Err(error) = run_migration_locked(&context, &thread_stop, None, true) {
                if !thread_stop.load(std::sync::atomic::Ordering::Acquire) {
                    crate::safe_eprintln!("[memory] background migration stopped: {error}");
                }
            }
        })
        .ok();
    MigrationHandle { stop, thread }
}

#[cfg(test)]
mod fixture {
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::{LazyLock, Mutex};

    use her_memory::{DenseModel, EmbeddingFn};

    use crate::runtime::RuntimeContext;

    type Encoder = fn(&[String]) -> Option<Vec<Vec<f32>>>;
    struct FixtureModel {
        model: DenseModel,
        lookups: usize,
    }

    static RUNNERS: LazyLock<Mutex<HashMap<PathBuf, FixtureModel>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    static OPEN_COUNTS: LazyLock<Mutex<HashMap<PathBuf, usize>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    pub(crate) struct StoreOpenProbe(PathBuf);

    impl StoreOpenProbe {
        pub(crate) fn opens(&self) -> usize {
            OPEN_COUNTS
                .lock()
                .unwrap()
                .get(&self.0)
                .copied()
                .unwrap_or(0)
        }
    }

    impl Drop for StoreOpenProbe {
        fn drop(&mut self) {
            OPEN_COUNTS.lock().unwrap().remove(&self.0);
        }
    }

    pub(crate) fn install_open_probe(context: &RuntimeContext) -> StoreOpenProbe {
        let path = context.runtime_root().to_owned();
        OPEN_COUNTS.lock().unwrap().insert(path.clone(), 0);
        StoreOpenProbe(path)
    }

    pub(super) fn record_open(context: &RuntimeContext) {
        if let Some(count) = OPEN_COUNTS.lock().unwrap().get_mut(context.runtime_root()) {
            *count += 1;
        }
    }

    pub(crate) struct FixtureEncoder(PathBuf);

    impl FixtureEncoder {
        pub(crate) fn lookups(&self) -> usize {
            RUNNERS.lock().unwrap()[&self.0].lookups
        }
    }

    impl Drop for FixtureEncoder {
        fn drop(&mut self) {
            RUNNERS.lock().unwrap().remove(&self.0);
        }
    }

    pub(crate) fn install(
        context: &RuntimeContext,
        embed: impl FnMut(&[String]) -> Option<Vec<Vec<f32>>> + Send + 'static,
    ) -> FixtureEncoder {
        let embed = Mutex::new(Some(embed));
        install_model(
            context,
            DenseModel::with_loader(move |_| {
                let f = embed.lock().unwrap().take()?;
                Some(Box::new(f) as EmbeddingFn)
            }),
        )
    }

    pub(crate) fn install_loader(
        context: &RuntimeContext,
        load: impl Fn() -> Option<Encoder> + Send + Sync + 'static,
    ) -> FixtureEncoder {
        install_model(
            context,
            DenseModel::with_loader(move |_| {
                let f = load()?;
                Some(Box::new(f) as EmbeddingFn)
            }),
        )
    }

    fn install_model(context: &RuntimeContext, model: DenseModel) -> FixtureEncoder {
        let path = context.runtime_root().to_owned();
        assert!(RUNNERS
            .lock()
            .unwrap()
            .insert(path.clone(), FixtureModel { model, lookups: 0 })
            .is_none());
        FixtureEncoder(path)
    }

    pub(super) fn model(context: &RuntimeContext) -> Option<DenseModel> {
        let mut runners = RUNNERS.lock().unwrap();
        let fixture = runners.get_mut(context.runtime_root())?;
        fixture.lookups += 1;
        Some(fixture.model.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migration_checks_sidecars_only_after_locking_an_existing_database() {
        let (root, context) = isolated_fixture();
        let data = root.0.join("data");
        let lock = data.join(MEMORY_MIGRATION_LOCK);
        let stop = std::sync::atomic::AtomicBool::new(false);
        run_migration_once(&context, &stop, None).unwrap();
        assert!(!lock.exists(), "an empty runtime needs no migration lock");
        assert!(!data.join("memory.db").exists());

        // A different migrator can be replacing sidecars until the lock is ours.
        drop(open_ready_for_runtime(&context).unwrap());
        let sentinel = data.join("migration-sentinel");
        std::fs::write(&sentinel, b"unchanged").unwrap();
        std::fs::hard_link(&sentinel, data.join("memory.db-shm")).unwrap();
        assert_eq!(
            run_migration_once(&context, &stop, None).unwrap_err(),
            "selected memory database is unavailable"
        );
        assert!(lock.is_file(), "sidecars inspected before acquiring the migration lock");
        assert_eq!(std::fs::read(sentinel).unwrap(), b"unchanged");
    }

    #[test]
    fn dense_activation_rechecks_completed_background_migration() {
        let root = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(format!("her-dense-background-{}", std::process::id())),
            &serde_json::json!({"consoleToken":"runtime-fixture"}),
            &serde_json::json!({"model":"http://127.0.0.1:5104","onebot":"http://127.0.0.1:5105"}),
        );
        let context = RuntimeContext::from_root(&root.0).unwrap();
        let add = |id, text| {
            let store = open_store(&context, &Value::Null).unwrap();
            store.for_reader("private:7001").write_message(
                VerifiedMessage { id, text, author_id: "7001", position: (10, 1) }, None
            ).unwrap().unwrap();
        };
        add("first", "autumn fruit");
        {
            let store = open_store(&context, &Value::Null).unwrap();
            assert!(store.migrator().unwrap().run_to_completion().unwrap().complete);
        }
        let (send, receive) = std::sync::mpsc::channel();
        let _model = install_fixture_embeddings(&context, move |texts| {
            send.send(texts[0].clone()).unwrap();
            Some(vec![vec![1.0; 384]])
        });
        let run = || {
            let mut handle = spawn_background_migration(context.clone());
            handle.thread.take().unwrap().join().unwrap();
        };
        run();
        add("later", "imported fruit");
        run();
        run();
        assert_eq!(receive.try_iter().collect::<Vec<_>>(),
            ["passage: \n7001说：autumn fruit", "passage: \n7001说：imported fruit"],
            "a background activation repairs skipped rows and imports exactly once");
    }

    #[test]
    fn fts_dot_recall_logs_failure_without_payload_and_keeps_index_hint() {
        const PROBE: &str = "FTS_DOT_RECALL_PROBE";
        if std::env::var_os(PROBE).is_some() {
            let (_root, context) = isolated_fixture();
            let conn = open_ready_for_runtime(&context).unwrap();
            write_memory(
                &conn,
                &MemoryInput {
                    owner_type: "session",
                    owner_id: "group:101",
                    scope: "group",
                    kind: "fact",
                    subject: Some("retained-topic"),
                    content: "private-query-token-path",
                    tags: None,
                    source: "fixture",
                    importance: 0.5,
                },
            )
            .unwrap();
            conn.execute_batch("CREATE TRIGGER fail_hits BEFORE UPDATE OF hits ON memory BEGIN SELECT RAISE(FAIL, 'private-query-token-path'); END;").unwrap();
            drop(conn);
            // Rendering never updates `hits`, so the refused update surfaces when the delivery is counted.
            let block = crate::prompt::recall_block_with_runtime(
                &context,
                &serde_json::json!({"memory":{"enabled":true}}),
                &serde_json::json!({"unread":[{"text":"private-query-token-path"}]}),
                "group:101",
            );
            assert!(
                block.contains("retained-topic"),
                "keep the available index hint: {block}"
            );
            crate::prompt::record_recall_hits(&context, &[1]);
            return;
        }
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x08000000);
        }
        let output = command
            .args([
                "--exact",
                "memory::tests::fts_dot_recall_logs_failure_without_payload_and_keeps_index_hint",
                "--nocapture",
            ])
            .env(PROBE, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        let diagnostic = String::from_utf8_lossy(&output.stderr);
        assert!(
            diagnostic.contains("memory recall hit count failed"),
            "missing diagnostic: {diagnostic}"
        );
        assert!(
            !diagnostic.contains("private-query-token-path"),
            "payload leaked: {diagnostic}"
        );
        assert!(
            !diagnostic.contains("ticket03-memory-fixture"),
            "path leaked: {diagnostic}"
        );
    }

    #[test]
    fn ticket17_interrupted_schema_recovers_without_losing_rows_or_grants() {
        let (root, context) = isolated_fixture();
        let path = root.0.join("data/memory.db");
        let conn = Connection::open(&path).unwrap();
        let schema = include_str!("../../her-memory/spec/memory-schema.sql");
        // Simulate an old first-run interruption immediately after the memory table.
        conn.execute_batch(schema.split("CREATE INDEX").next().unwrap())
            .unwrap();
        conn.execute("INSERT INTO memory(owner_type,owner_id,scope,kind,content,source,created_at) VALUES('session','group:17','group','fact','recoverable marker','test',1)", []).unwrap();
        drop(conn);
        let conn = open_ready_for_runtime(&context).unwrap();
        for table in [
            "memory_fts",
            "memory_acl",
            "team",
            "team_member",
            "role_group",
            "role_group_session",
            "memory_audit",
        ] {
            conn.prepare(&format!("SELECT * FROM {table}")).unwrap();
        }
        assert_eq!(
            conn.query_row(
                "SELECT count(*) FROM memory_fts WHERE memory_fts MATCH 'recoverable'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
        conn.execute("DELETE FROM memory_acl", []).unwrap();
        conn.execute("INSERT INTO memory_acl(reader_type,reader_id,read_type,read_id,created_at) VALUES('session','group:19','session','group:17',1)", []).unwrap();
        drop(conn);
        let conn = open_ready_for_runtime(&context).unwrap();
        assert_eq!(
            conn.query_row("SELECT count(*) FROM memory", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            conn.query_row("SELECT reader_id FROM memory_acl", [], |r| r
                .get::<_, String>(0))
                .unwrap(),
            "group:19"
        );
    }

    #[test]
    fn ticket17_schema_failure_rolls_back_and_retry_completes() {
        let (_root, context) = isolated_fixture();
        let conn = open_for_runtime(&context).unwrap();
        conn.execute_batch("CREATE TABLE idx_acl_reader(value TEXT);")
            .unwrap();
        drop(conn);
        assert!(open_ready_for_runtime(&context).is_err());
        let conn = open_for_runtime(&context).unwrap();
        assert_eq!(
            conn.query_row(
                "SELECT count(*) FROM sqlite_master WHERE name='memory'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            0,
            "failed initialization must roll back all schema DDL"
        );
        conn.execute_batch("DROP TABLE idx_acl_reader;").unwrap();
        drop(conn);
        let conn = open_ready_for_runtime(&context).unwrap();
        assert_eq!(
            conn.query_row(
                "SELECT count(*) FROM memory_acl WHERE reader_type='owner'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
        conn.prepare("SELECT * FROM role_group_session").unwrap();
    }

    fn rows(conn: &Connection) -> Vec<String> {
        let mut out = Vec::new();
        for sql in [
            "SELECT * FROM memory",
            "SELECT * FROM memory_acl",
            "SELECT * FROM memory_audit",
            "SELECT * FROM team",
            "SELECT * FROM team_member",
            "SELECT * FROM role_group",
            "SELECT * FROM role_group_session",
            "SELECT rowid, seg FROM memory_fts",
        ] {
            let mut stmt = conn.prepare(&format!("{sql} ORDER BY rowid")).unwrap();
            let columns = stmt.column_count();
            let mapped = stmt
                .query_map([], |r| {
                    (0..columns)
                        .map(|i| r.get::<_, rusqlite::types::Value>(i))
                        .collect::<rusqlite::Result<Vec<_>>>()
                })
                .unwrap();
            for row in mapped {
                out.push(format!("{sql}: {:?}", row.unwrap()));
            }
        }
        out
    }

    #[test]
    fn schema_version_stamps_unversioned_database_without_changing_rows() {
        let (root, context) = isolated_fixture();
        let conn = Connection::open(root.0.join("data/memory.db")).unwrap();
        conn.execute_batch(include_str!("../../her-memory/spec/memory-schema.sql"))
            .unwrap();
        write_memory(
            &conn,
            &MemoryInput {
                owner_type: "session",
                owner_id: "group:55",
                scope: "group",
                kind: "fact",
                subject: Some("topic"),
                content: "versioned marker",
                tags: None,
                source: "fixture",
                importance: 0.5,
            },
        )
        .unwrap();
        conn.execute_batch("INSERT INTO memory_acl(reader_type,reader_id,read_type,read_id,level,created_at) VALUES('session','group:56','session','group:55','read',1);
            INSERT INTO team_member(team_id,member_type,member_id) VALUES('t','session','group:55');
            INSERT INTO memory_audit(at,actor,action,memory_id,detail) VALUES(1,'fixture','write',1,NULL);").unwrap();
        let before = rows(&conn);
        drop(conn);
        let conn = open_ready_for_runtime(&context).unwrap();
        assert_eq!(
            conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            her_memory::SCHEMA_VERSION
        );
        assert_eq!(
            rows(&conn),
            before,
            "migration to version 1 must not change rows"
        );
    }

    #[test]
    fn schema_version_1_skips_completeness_repair_and_newer_versions_refuse() {
        let (root, context) = isolated_fixture();
        drop(open_ready_for_runtime(&context).unwrap());
        let conn = Connection::open(root.0.join("data/memory.db")).unwrap();
        conn.execute_batch("DROP TABLE role_group_session;")
            .unwrap();
        drop(conn);
        let conn = open_ready_for_runtime(&context).unwrap();
        assert!(
            conn.prepare("SELECT * FROM role_group_session").is_err(),
            "a version 1 open must not rerun the unversioned completion"
        );
        let newer = her_memory::SCHEMA_VERSION + 1;
        conn.execute_batch(&format!("PRAGMA user_version={newer};"))
            .unwrap();
        drop(conn);
        assert_eq!(
            open_ready_for_runtime(&context).err().as_deref(),
            Some("unsupported memory database version")
        );
        let conn = Connection::open(root.0.join("data/memory.db")).unwrap();
        assert_eq!(
            conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            newer
        );
    }

    #[test]
    fn schema_version_2_adds_the_digest_cursor_to_a_version_1_database() {
        let (root, context) = isolated_fixture();
        drop(open_ready_for_runtime(&context).unwrap());
        let conn = Connection::open(root.0.join("data/memory.db")).unwrap();
        conn.execute_batch("DROP TABLE IF EXISTS dated_events; DROP TABLE IF EXISTS impression_card_evidence; DROP TABLE IF EXISTS impression_card_versions; DROP TABLE IF EXISTS impression_cards; DROP TABLE IF EXISTS digest_token_usage; DROP TABLE memory_embedding_cache; DROP TRIGGER memory_embedding_delete; DROP TRIGGER memory_embedding_update; DROP TABLE memory_provenance; DROP TRIGGER remove_memory_provenance; DROP TABLE digest_cursor; PRAGMA user_version=1;").unwrap();
        drop(conn);
        let conn = open_ready_for_runtime(&context).unwrap();
        assert_eq!(
            conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            her_memory::SCHEMA_VERSION
        );
        conn.prepare("SELECT conversation, space, through_seq, updated_at, replies_ms, replies_seq, failed_at FROM digest_cursor").unwrap();
        conn.prepare("SELECT memory_id, message_id, attributed_to, author_id, message_at, message_seq, superseded_by FROM memory_provenance").unwrap();
        conn.prepare("SELECT memory_id, model, embedding FROM memory_embedding_cache")
            .unwrap();
    }

    #[test]
    fn schema_version_2_keeps_every_row_and_grant_of_a_populated_version_1_database() {
        let (root, context) = isolated_fixture();
        drop(open_ready_for_runtime(&context).unwrap());
        let conn = Connection::open(root.0.join("data/memory.db")).unwrap();
        conn.execute_batch("DROP TABLE IF EXISTS dated_events; DROP TABLE IF EXISTS impression_card_evidence; DROP TABLE IF EXISTS impression_card_versions; DROP TABLE IF EXISTS impression_cards; DROP TABLE IF EXISTS digest_token_usage; DROP TABLE memory_embedding_cache; DROP TRIGGER memory_embedding_delete; DROP TRIGGER memory_embedding_update; DROP TABLE memory_provenance; DROP TRIGGER remove_memory_provenance; DROP TABLE digest_cursor; PRAGMA user_version=1; PRAGMA wal_autocheckpoint=0;").unwrap();
        write_memory(
            &conn,
            &MemoryInput {
                owner_type: "session",
                owner_id: "group:55",
                scope: "group",
                kind: "fact",
                subject: Some("topic"),
                content: "version one marker",
                tags: None,
                source: "fixture",
                importance: 0.5,
            },
        )
        .unwrap();
        conn.execute_batch("INSERT INTO memory_acl(reader_type,reader_id,read_type,read_id,level,created_at) VALUES('session','group:56','session','group:55','read',1);
            INSERT INTO team_member(team_id,member_type,member_id) VALUES('t','session','group:55');
            INSERT INTO memory_audit(at,actor,action,memory_id,detail) VALUES(1,'fixture','write',1,NULL);").unwrap();
        let before = rows(&conn);
        // The version 1 writer stays open with its rows still in the WAL, as a crashed older bridge leaves them.
        let migrated = open_ready_for_runtime(&context).unwrap();
        assert_eq!(
            migrated
                .query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            her_memory::SCHEMA_VERSION
        );
        assert_eq!(
            rows(&migrated),
            before,
            "migration to version 2 must not change rows"
        );
        migrated.prepare("SELECT conversation, space, through_seq, updated_at, replies_ms, replies_seq, failed_at FROM digest_cursor").unwrap();
        drop((migrated, conn));
    }

    #[test]
    fn schema_version_newer_database_is_refused_before_journal_mode_changes() {
        let (root, context) = isolated_fixture();
        let conn = Connection::open(root.0.join("data/memory.db")).unwrap();
        let newer = her_memory::SCHEMA_VERSION + 1;
        conn.execute_batch(&format!(
            "PRAGMA journal_mode=DELETE; PRAGMA user_version={newer};"
        ))
        .unwrap();
        drop(conn);
        assert_eq!(
            open_ready_for_runtime(&context).err().as_deref(),
            Some("unsupported memory database version")
        );
        let conn = Connection::open(root.0.join("data/memory.db")).unwrap();
        assert_eq!(
            conn.query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))
                .unwrap(),
            "delete",
            "a refused newer database must keep its journal mode"
        );
    }

    #[test]
    fn schema_version_migrates_unversioned_database_missing_fts_with_rows_grants_and_audit() {
        let (root, context) = isolated_fixture();
        let conn = Connection::open(root.0.join("data/memory.db")).unwrap();
        conn.execute_batch(include_str!("../../her-memory/spec/memory-schema.sql"))
            .unwrap();
        write_memory(
            &conn,
            &MemoryInput {
                owner_type: "session",
                owner_id: "group:55",
                scope: "group",
                kind: "fact",
                subject: Some("topic"),
                content: "fts marker",
                tags: None,
                source: "fixture",
                importance: 0.5,
            },
        )
        .unwrap();
        conn.execute_batch("INSERT INTO memory_acl(reader_type,reader_id,read_type,read_id,level,created_at) VALUES('session','group:56','session','group:55','read',1);
            INSERT INTO team_member(team_id,member_type,member_id) VALUES('t','session','group:55');
            INSERT INTO memory_audit(at,actor,action,memory_id,detail) VALUES(1,'fixture','write',1,NULL);").unwrap();
        let before: Vec<String> = rows(&conn)
            .into_iter()
            .filter(|r| !r.starts_with("SELECT rowid, seg FROM memory_fts"))
            .collect();
        conn.execute_batch("DROP TABLE memory_fts;").unwrap();
        drop(conn);
        let conn = open_ready_for_runtime(&context).unwrap();
        assert_eq!(
            conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            her_memory::SCHEMA_VERSION
        );
        let after: Vec<String> = rows(&conn)
            .into_iter()
            .filter(|r| !r.starts_with("SELECT rowid, seg FROM memory_fts"))
            .collect();
        assert_eq!(
            after, before,
            "migration must keep rows, grants and audit unchanged"
        );
        assert_eq!(
            conn.query_row(
                "SELECT count(*) FROM memory_fts WHERE memory_fts MATCH 'marker'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            1,
            "missing FTS must be repopulated from the rows"
        );
    }

    pub(super) struct FixtureRoot(PathBuf);

    impl Drop for FixtureRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    pub(super) fn isolated_fixture() -> (FixtureRoot, RuntimeContext) {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let sequence = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join(".scratch")
            .join(format!(
                "ticket03-memory-fixture-{}-{sequence}",
                std::process::id()
            ));
        let root = crate::install_root::development_root(root);
        std::fs::create_dir_all(root.join("config")).unwrap();
        std::fs::create_dir_all(root.join("data")).unwrap();
        std::fs::create_dir_all(root.join("resources")).unwrap();
        std::fs::write(
            root.join("config/config.json"),
            br#"{"consoleToken":"synthetic-memory-fixture-token"}"#,
        )
        .unwrap();
        std::fs::write(root.join("data/social-v2.json"), b"{}").unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            br#"{"dsh":"http://127.0.0.1:49101","model":"http://127.0.0.1:49102","onebot":"http://127.0.0.1:49103"}"#,
        )
        .unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        let context = RuntimeContext::from_root(&root).expect("synthetic runtime must validate");
        (FixtureRoot(root), context)
    }

    #[cfg(windows)]
    #[test]
    fn isolated_database_rejects_external_sqlite_sidecar_reparse_point() {
        let (root, context) = isolated_fixture();
        let outside = root
            .0
            .parent()
            .unwrap()
            .join(format!("ticket03-memory-sentinel-{}", std::process::id()));
        std::fs::create_dir_all(&outside).unwrap();
        let outside_root = FixtureRoot(outside.clone());
        let sentinel = outside.join("external-sentinel.txt");
        let expected = b"synthetic external sentinel remains unchanged";
        std::fs::write(&sentinel, expected).unwrap();
        let database = root.0.join("data/memory.db");
        let connection = Connection::open(&database).unwrap();
        connection
            .execute("CREATE TABLE fixture_sentinel(value TEXT)", [])
            .unwrap();
        drop(connection);

        let sidecar = root.0.join("data/memory.db-wal");
        let mut junction = std::process::Command::new("cmd.exe");
        use std::os::windows::process::CommandExt;
        junction.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        junction
            .arg("/d")
            .arg("/c")
            .arg("mklink")
            .arg("/J")
            .arg(&sidecar)
            .arg(&outside);
        let output = junction.output().expect("junction helper must start");
        if !output.status.success() {
            eprintln!(
                "SKIP: Windows directory junction unavailable for isolated SQLite sidecar check: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let result = open_for_runtime(&context);
        assert!(
            result.is_err(),
            "isolated opener must reject an external SQLite sidecar reparse point"
        );
        assert_eq!(std::fs::read(&sentinel).unwrap(), expected);
        drop((root, outside_root));
    }

    #[test]
    fn validated_db_path_refuses_hard_linked_memory_db_and_sidecar() {
        // 1. Hard-linked memory.db must be refused before opening or backing up.
        let (root, context) = isolated_fixture();
        let victim = root.0.join("victim.db");
        std::fs::write(&victim, b"not-memory-db").unwrap();
        std::fs::hard_link(&victim, root.0.join("data/memory.db")).unwrap();
        let err = open_read_only_for_runtime(&context).unwrap_err();
        assert_eq!(err, "selected memory database is unavailable");
        assert_eq!(
            open_for_runtime(&context).unwrap_err(),
            "selected memory database is unavailable"
        );

        // 2. Hard-linked memory.db-wal sidecar must also be refused.
        let (root_wal, context_wal) = isolated_fixture();
        {
            let conn = Connection::open(root_wal.0.join("data/memory.db")).unwrap();
            conn.execute("CREATE TABLE memory(content TEXT)", [])
                .unwrap();
        }
        let wal_victim = root_wal.0.join("wal-victim.bin");
        std::fs::write(&wal_victim, b"sidecar-victim").unwrap();
        std::fs::hard_link(&wal_victim, root_wal.0.join("data/memory.db-wal")).unwrap();
        let err_wal = open_read_only_for_runtime(&context_wal).unwrap_err();
        assert_eq!(err_wal, "selected memory database is unavailable");
    }

    #[test]
    fn w2_rotate_incarnation_rejects_unsupported_user_version() {
        let (_root, context) = isolated_fixture();
        let conn = open_ready_for_runtime(&context).unwrap();
        conn.pragma_update(None, "user_version", 999).unwrap();
        drop(conn);
        let err = rotate_incarnation_on_restore(&context).unwrap_err();
        assert!(
            err.contains("unsupported memory database version"),
            "unexpected error for future schema user_version: {err}"
        );

        // Reject future user_version even when a database has no `memory` table yet.
        let (_root2, context2) = isolated_fixture();
        let db2 = db_path_for_runtime(&context2).unwrap();
        let empty_future = Connection::open(db2).unwrap();
        empty_future.pragma_update(None, "user_version", 999).unwrap();
        drop(empty_future);
        assert!(
            rotate_incarnation_on_restore(&context2)
                .unwrap_err()
                .contains("unsupported memory database version"),
            "future schema user_version must fail even when memory table is absent"
        );
    }

    #[test]
    fn w2_run_migration_once_uses_shadow_model_resources() {
        let (root, mut context) = isolated_fixture();
        let outside_res = root.0.join("external-private-resources");
        std::fs::create_dir_all(&outside_res).unwrap();
        let store = open_store(&context, &Value::Null).unwrap();
        store
            .for_reader("private:7001")
            .write_message(
                VerifiedMessage {
                    id: "ext-res-1",
                    text: "外部私有模型目录迁移验证内容",
                    author_id: "7001",
                    position: (1, 1),
                },
                None,
            )
            .unwrap()
            .unwrap();
        drop(store);

        let seen_dirs = std::sync::Arc::new(std::sync::Mutex::new(Vec::<std::path::PathBuf>::new()));
        #[derive(Debug)]
        struct ProbeResources(std::path::PathBuf);
        impl her_memory::ModelResources for ProbeResources {
            fn resources_dir(&self) -> &std::path::Path {
                &self.0
            }
            fn read_model_file(&self, _relative: &str) -> Option<Vec<u8>> {
                None
            }
            fn model_file_stamp(&self, _relative: &str) -> Option<her_memory::FileStamp> {
                None
            }
        }
        let seen_loader = std::sync::Arc::clone(&seen_dirs);
        let probe_model = her_memory::DenseModel::with_loader(move |res| {
            seen_loader.lock().unwrap().push(res.to_path_buf());
            Some(Box::new(|texts| Some(vec![vec![1.0; 384]; texts.len()])))
        });
        context.shadow = Some(std::sync::Arc::new(
            crate::eval::shadow::ShadowCapture::new_for_test(
                1_000_000,
                true,
                Some(probe_model),
                Some(std::sync::Arc::new(ProbeResources(outside_res.clone()))),
                her_memory::RecallConfig::default(),
            ),
        ));

        let stop = std::sync::atomic::AtomicBool::new(false);
        run_migration_once(&context, &stop, None).unwrap();
        let recorded = seen_dirs.lock().unwrap();
        assert!(
            !recorded.is_empty() && recorded.iter().all(|p| p == &outside_res),
            "migration must resolve model files via ShadowCapture.model_resources: {recorded:?}"
        );
    }

    #[test]
    fn migration_aborts_cleanly_without_mutating_replaced_legacy_db_on_incarnation_change() {
        let (root, context) = isolated_fixture();
        // Prepare an empty runtime DB with runtime metadata, then swap it for a fresh unmigrated
        // legacy DB right when Phase 2 inference runs.
        let store = open_store(&context, &Value::Null).unwrap();
        store
            .for_reader("private:7002")
            .write_message(
                VerifiedMessage {
                    id: "inc-swap-1",
                    text: "旧库在迁移批次之间被离线替换的保护测试",
                    author_id: "7002",
                    position: (1, 1),
                },
                None,
            )
            .unwrap()
            .unwrap();
        drop(store);

        let replacement = root.0.join("replacement-legacy.db");
        {
            let legacy_conn = Connection::open(&replacement).unwrap();
            legacy_conn
                .execute_batch(include_str!("../../her-memory/spec/memory-schema.sql"))
                .unwrap();
            legacy_conn
                .execute(
                    "INSERT INTO memory(owner_type,owner_id,scope,kind,content,source,created_at,last_used_at)
                     VALUES('session','private:7002','private','fact','未迁移备份副本','legacy',1,1)",
                    [],
                )
                .unwrap();
        }

        let db_path = context.data_dir().join("memory.db");
        let rep_clone = replacement.clone();
        let db_clone = db_path.clone();
        let swapped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let swapped_flag = std::sync::Arc::clone(&swapped);
        let _probe = install_fixture_embeddings(&context, Box::new(move |texts: &[String]| {
            if !swapped_flag.swap(true, std::sync::atomic::Ordering::AcqRel) {
                for side in ["memory.db-wal", "memory.db-shm"] {
                    let p = db_clone.with_file_name(side);
                    let _ = std::fs::remove_file(&p);
                }
                std::fs::copy(&rep_clone, &db_clone).unwrap();
            }
            Some(vec![vec![1.0; 384]; texts.len()])
        }));

        // First mark provenance/migration up to embeddings so select_embedding_batch yields a batch
        // and triggers the Phase 2 swap hook.
        let stop = std::sync::atomic::AtomicBool::new(false);
        let err = run_migration_once(&context, &stop, None).unwrap_err();
        assert!(
            err.contains("incarnation changed"),
            "replaced DB must fail with incarnation change error, got: {err}"
        );
        assert!(swapped.load(std::sync::atomic::Ordering::Acquire));

        let ro = open_read_only_for_runtime(&context).unwrap();
        let has_migration_table: bool = ro
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='memory_migration_state')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            !has_migration_table,
            "replaced legacy DB must not have memory_migration_state written before fresh precheck/backup"
        );
        assert!(
            !verify_batch_incarnation_readonly(&context, "any-old-inc").unwrap(),
            "readonly incarnation check on DB without memory_runtime_meta must return false instead of write error"
        );
    }
}
