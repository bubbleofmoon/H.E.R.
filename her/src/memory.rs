//! Bridge-specific database selection, containment and owner configuration.

pub(crate) mod legacy_impressions;

use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::path::PathBuf;

use crate::runtime::{PathIntent, RuntimeArea, RuntimeContext};
#[cfg(test)]
pub(crate) use fixture::{
    install as install_fixture_embeddings, install_loader as install_fixture_embedding_loader,
    install_open_probe, on_next_fixture_open,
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

#[cfg(test)]
std::thread_local! {
    pub(crate) static AFTER_WAL_STAT: std::cell::Cell<Option<Box<dyn FnOnce(bool)>>> =
        const { std::cell::Cell::new(None) };
    pub(crate) static AFTER_WAKE_OPEN: std::cell::RefCell<
        Option<Box<dyn FnMut(std::time::Instant, Option<&str>)>>,
    > = const { std::cell::RefCell::new(None) };
}

/// Acquire `locks/restore-writers.lock` and validate sidecars without sleeping while holding the
/// restore gate; if Windows sidecar unlink contention occurs, drop the gate before sleeping.
fn wake_path_within(
    context: &RuntimeContext,
    deadline: std::time::Instant,
) -> Result<(PathBuf, std::time::Duration, Option<std::fs::File>), String> {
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
                return Ok((path, remaining, restore_gate));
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

/// Rotate an existing incarnation under `writer_gate_exclusive`. An untagged archive must
/// stay intact until a fresh migration preflight and backup establish its first identity.
pub(crate) fn rotate_incarnation_on_restore(context: &RuntimeContext) -> Result<(), String> {
    let path = validated_db_path_for_runtime_nonblocking(context)?;
    // A plain read-only open can still create sidecars for a restored WAL-mode database.
    let Some(restored) = open_read_only_at_root(context.runtime_root())? else {
        return Ok(());
    };
    restored
        .busy_timeout(std::time::Duration::ZERO)
        .map_err(|e| e.to_string())?;
    if read_db_incarnation_readonly(&restored)?.is_none() {
        return Ok(());
    }
    let has_memory: bool = restored
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='memory')",
            [],
            |r| r.get(0),
        )
        .map_err(|e| format!("cannot inspect restored memory database schema: {e}"))?;
    if !has_memory {
        return Ok(());
    }
    drop(restored);
    let conn = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|e| format!("cannot open restored memory database for incarnation rotation: {e}"))?;
    conn.busy_timeout(std::time::Duration::ZERO)
        .map_err(|e| e.to_string())?;
    her_memory::rotate_incarnation(&conn)
        .map_err(|e| format!("cannot rotate restored memory database incarnation: {e}"))?;
    Ok(())
}

/// SQLite can create WAL sidecars even for SQLITE_OPEN_READ_ONLY. Only use this URI
/// when the database has no live journal to consult.
fn open_immutable_database(raw: &str) -> rusqlite::Result<Connection> {
    #[cfg(windows)]
    let raw = crate::subprocess::external_path(raw)
        .map_err(|_| rusqlite::Error::InvalidPath(PathBuf::from(raw)))?;
    let escaped = raw
        .replace('%', "%25")
        .replace('#', "%23")
        .replace('?', "%3F");
    #[cfg(windows)]
    let escaped = escaped.replace('\\', "/");
    #[cfg(not(windows))]
    let escaped = escaped.replace('\\', "%5C");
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
}

#[cfg(test)]
thread_local! {
    pub(crate) static FAIL_SIDECAR_STAT: std::cell::Cell<Option<&'static str>> =
        const { std::cell::Cell::new(None) };
}

fn sidecar_metadata(path: &std::path::Path) -> std::io::Result<std::fs::Metadata> {
    #[cfg(test)]
    if FAIL_SIDECAR_STAT
        .get()
        .is_some_and(|name| path.file_name() == Some(std::ffi::OsStr::new(name)))
    {
        FAIL_SIDECAR_STAT.set(None);
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    std::fs::symlink_metadata(path)
}

/// A checked file set, before any SQLite operation. WAL readers require both
/// members. Only a live online backup may let SQLite arbitrate a rollback journal.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SqliteFiles {
    pub main: PathBuf,
    pub wal: Option<PathBuf>,
    pub rollback: bool,
}

pub(crate) fn sqlite_files(
    root: &std::path::Path,
    area: &str,
    db_name: &str,
) -> Result<Option<SqliteFiles>, String> {
    let unavailable = || format!("selected {db_name} database is unavailable");
    let inspect = |suffix: &str| -> Result<Option<(PathBuf, u64)>, String> {
        let path = crate::runtime::resolve_contained_path(
            root,
            area,
            &format!("{db_name}{suffix}"),
            PathIntent::ReadOptionalFile,
        )
        .map_err(|_| unavailable())?;
        let metadata = match sidecar_metadata(&path) {
            Ok(metadata) if metadata.is_file() && !crate::guarded_file::is_link(&metadata) => {
                metadata
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            _ => return Err(unavailable()),
        };
        crate::guarded_file::open_no_follow_regular(&path, true)
            .map_err(|_| unavailable())?
            .ok_or_else(unavailable)?;
        Ok(Some((path, metadata.len())))
    };
    let main = inspect("")?;
    let wal = inspect("-wal")?;
    let shm = inspect("-shm")?;
    let rollback = inspect("-journal")?.is_some();
    if wal.is_some() != shm.is_some()
        || shm.is_some_and(|(_, len)| len == 0)
        || (rollback && wal.is_some())
    {
        return Err(unavailable());
    }
    match main {
        Some((main, _)) => Ok(Some(SqliteFiles {
            main,
            wal: wal.map(|(path, _)| path),
            rollback,
        })),
        None if wal.is_none() && !rollback => Ok(None),
        None => Err(unavailable()),
    }
}

/// A detached input cannot be repaired, recovered or silently treated as empty.
pub(crate) fn open_sqlite_read_only(
    root: &std::path::Path,
    area: &str,
    db_name: &str,
) -> Result<Option<Connection>, String> {
    let Some(files) = sqlite_files(root, area, db_name)? else {
        return Ok(None);
    };
    if files.rollback {
        return Err(format!("selected {db_name} has a pending journal"));
    }
    let conn = if files.wal.is_none() {
        let path = files.main.to_str().ok_or("database path is not Unicode")?;
        open_immutable_database(path)
    } else {
        Connection::open_with_flags(
            &files.main,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
    }
    .map_err(|_| format!("cannot open {db_name} read-only"))?;
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(|_| format!("cannot configure {db_name} read-only"))?;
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
    let (path, _, restore_gate) = wake_path_within(context, deadline)?;
    open_prepared_store_within(context, cfg, path, restore_gate, deadline)
}

/// Tool admission already owns the restore lease. Open without waiting on
/// sidecars or a SQLite writer while retaining that same lease.
pub(crate) fn open_tool_store(
    context: &RuntimeContext,
    cfg: &Value,
    restore_gate: Option<std::fs::File>,
    deadline: std::time::Instant,
) -> Result<MemoryStore, String> {
    let path = validated_db_path_for_runtime_nonblocking(context)?;
    open_prepared_store_within(context, cfg, path, restore_gate, deadline)
}

fn open_prepared_store_within(
    _context: &RuntimeContext,
    cfg: &Value,
    path: PathBuf,
    restore_gate: Option<std::fs::File>,
    deadline: std::time::Instant,
) -> Result<MemoryStore, String> {
    if std::time::Instant::now() >= deadline {
        return Err("memory store deadline expired".into());
    }
    #[cfg(test)]
    fixture::record_open(_context);
    let raw_conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| "cannot open selected memory database".to_string())?;
    let conn =
        her_memory::prepare_connection_within(raw_conn, std::time::Duration::ZERO, deadline)?;
    let store =
        MemoryStore::from_prepared_connection(conn, crate::social_state::owner_conversation(cfg));
    Ok(match restore_gate {
        Some(guard) => store.with_guard(guard),
        None => store,
    })
}

/// A closed WAL database has no sidecars. Opening it normally would create them.
/// Keep SQLite locking for rollback mode and for live WAL readers. Refuse an incomplete
/// WAL pair or a pending rollback journal instead of creating or recovering anything.
/// Only a witnessed WAL transition returns None. A static mismatch is not proof of a transition.
fn open_scoped_reader(path: &std::path::Path) -> Result<Option<Connection>, String> {
    use std::io::Read;

    let unavailable = || "cannot open selected memory database".to_string();
    // SQLite's default busy handler can outlive the caller's deadline.
    // A scoped read must fail before waiting under restore or social approval.
    let no_wait = |opened: rusqlite::Result<Connection>| {
        let conn = opened.map_err(|_| unavailable())?;
        conn.busy_timeout(std::time::Duration::ZERO)
            .map_err(|e| e.to_string())?;
        Ok(Some(conn))
    };
    let exists = |name| {
        path.with_file_name(name)
            .try_exists()
            .map_err(|_| unavailable())
    };
    let wal = exists("memory.db-wal")?;
    #[cfg(test)]
    if let Some(observe) = AFTER_WAL_STAT.take() {
        observe(wal);
    }
    let shm = exists("memory.db-shm")?;
    let journal = exists("memory.db-journal")?;
    if !journal
        && wal != shm
        && (wal != exists("memory.db-wal")? || shm != exists("memory.db-shm")?)
    {
        return Ok(None);
    }
    if wal != shm || journal {
        #[cfg(test)]
        eprintln!("memory reader rejected sidecars wal={wal} shm={shm} journal={journal}");
        return Err(unavailable());
    }
    if !wal {
        let mut db = crate::guarded_file::open_no_follow_regular(path, true)
            .map_err(|_| unavailable())?
            .ok_or_else(unavailable)?;
        let mut header = [0_u8; 20];
        if db.metadata().map_err(|_| unavailable())?.len() > 0 {
            db.read_exact(&mut header).map_err(|_| unavailable())?;
        }
        // The SQLite header's write/read format bytes are both 2 in WAL mode.
        if header[18..20] == [2, 2] {
            return no_wait(open_immutable_database(
                path.to_str().ok_or_else(unavailable)?,
            ));
        }
    }
    no_wait(Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    ))
}

/// Open an existing `memory.db` strictly read-only for preview, ChatOnly and dense ranking.
pub(crate) fn open_read_only_for_wake(
    context: &RuntimeContext,
    cfg: &Value,
    deadline: std::time::Instant,
) -> Result<MemoryStore, String> {
    use her_memory::ReadOnlyOpenError;

    // Only retry preparation of a fresh read connection. The caller's operation and
    // the write path each run at most once. A permanent lock remains unavailable.
    let mut retried = false;
    loop {
        let opened: Result<MemoryStore, &'static str> = {
            let (path, _, restore_gate) = wake_path_within(context, deadline)?;
            if let Some(conn) = open_scoped_reader(&path)? {
                #[cfg(test)]
                fixture::record_open(context);
                match MemoryStore::open_read_only_within(
                    conn,
                    crate::social_state::owner_conversation(cfg),
                    deadline,
                ) {
                    Ok(store) => Ok(match restore_gate {
                        Some(guard) => store.with_guard(guard),
                        None => store,
                    }),
                    Err(ReadOnlyOpenError::Sqlite(error))
                        if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy) =>
                    {
                        Err("database is locked")
                    }
                    Err(error) => return Err(error.into_message()),
                }
            } else {
                Err("cannot open selected memory database")
            }
        };
        #[cfg(test)]
        AFTER_WAKE_OPEN.with(|slot| {
            if let Some(observe) = slot.borrow_mut().as_mut() {
                observe(deadline, opened.as_ref().err().copied());
            }
        });
        let reason = match opened {
            Ok(store) => return Ok(store),
            Err(reason) => reason,
        };
        // The failed SQLite handle and shared restore lease have both dropped here.
        let delay = std::time::Duration::from_millis(5);
        if retried || deadline.saturating_duration_since(std::time::Instant::now()) <= delay {
            return Err(reason.into());
        }
        retried = true;
        std::thread::sleep(delay);
    }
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

pub(crate) enum LookupStore {
    Missing,
    Retry,
    Ready(MemoryStore, bool),
}

/// Search under the already-admitted restore lease without preparing SQLite.
/// Account for hits only on a current-schema database with a verified tag.
pub(crate) fn open_lookup_under_gate(
    context: &RuntimeContext,
    cfg: &Value,
    restore_gate: Option<std::fs::File>,
    deadline: std::time::Instant,
    requested_hits: bool,
) -> Result<LookupStore, String> {
    let guard = restore_gate.ok_or("missing restore gate for memory search")?;
    if crate::restore::recovery_pending(context) {
        return Err(crate::restore::RECOVERY_REASON.into());
    }
    if std::time::Instant::now() >= deadline {
        return Err("memory search deadline expired".into());
    }
    // Windows can temporarily refuse inspection during the last WAL
    // close. Retry outside the leases, always checking every leaf again.
    let path = || match validated_db_path_for_runtime_nonblocking(context) {
        Ok(path) => Ok(Some(path)),
        Err(_) if cfg!(windows) => Ok(None),
        Err(error) => Err(error),
    };
    let Some(database) = path()? else {
        return Ok(LookupStore::Retry);
    };
    if !database.try_exists().map_err(|error| error.to_string())? {
        return Ok(LookupStore::Missing);
    }
    #[cfg(test)]
    fixture::record_open(context);
    let Some(reader) = open_scoped_reader(&database)? else {
        return Ok(LookupStore::Retry);
    };
    // Keep contention distinct from a legacy database without a writable
    // incarnation. Retry only before the caller starts a lookup transaction.
    enum Identity {
        Busy,
        ReadOnly,
        Current(String),
    }
    let search_identity = |db: &Connection| -> Result<Identity, String> {
        match her_memory::run_sql_within(db, deadline, || read_db_version_and_incarnation(db))
            .map_err(str::to_owned)?
        {
            Ok((her_memory::SCHEMA_VERSION, Some(tag))) if !tag.is_empty() => {
                Ok(Identity::Current(tag))
            }
            Ok(_) => Ok(Identity::ReadOnly),
            Err(her_memory::MigrationError::Sqlite(error))
                if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy) =>
            {
                Ok(Identity::Busy)
            }
            Err(error) => Err(error.into_message()),
        }
    };
    let owner = crate::social_state::owner_conversation(cfg);
    let identity = if requested_hits {
        search_identity(&reader)?
    } else {
        Identity::ReadOnly
    };
    let expected = match identity {
        Identity::Busy => return Ok(LookupStore::Retry),
        Identity::Current(tag) => tag,
        Identity::ReadOnly => {
            let store = match MemoryStore::open_read_only_within(reader, owner, deadline) {
                Ok(store) => store,
                Err(her_memory::ReadOnlyOpenError::Sqlite(error))
                    if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy) =>
                {
                    return Ok(LookupStore::Retry);
                }
                Err(error) => return Err(error.into_message()),
            };
            return Ok(LookupStore::Ready(store.with_guard(guard), false));
        }
    };

    drop(reader);
    let Some(path) = path()? else {
        return Ok(LookupStore::Retry);
    };
    let writer = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| "cannot open selected memory database".to_string())?;
    writer
        .busy_timeout(std::time::Duration::ZERO)
        .map_err(|error| error.to_string())?;
    match search_identity(&writer)? {
        Identity::Current(actual) if actual == expected => {}
        Identity::Busy => return Ok(LookupStore::Retry),
        _ => return Err("memory search source changed".into()),
    }
    let store = MemoryStore::from_prepared_connection(writer, owner);
    Ok(LookupStore::Ready(store.with_guard(guard), true))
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
            thread.thread().unpark();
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
    let path = validated_db_path_for_runtime_nonblocking(context)?;
    path.try_exists().map_err(|e| e.to_string())
}

/// The caller holds the restore lease for each inspection or write. Do not start
/// Windows sidecar retries or a SQLite busy wait while the lease is held.
fn open_existing_reader(context: &RuntimeContext) -> Result<Connection, String> {
    let path = validated_db_path_for_runtime_nonblocking(context)?;
    open_scoped_reader(&path)?.ok_or_else(|| "cannot open selected memory database".into())
}

/// Inspect current preview sources under the caller's shared restore lease.
/// No sidecar retry, lock acquisition or SQLite busy wait is allowed here.
pub(crate) fn open_preview_under_gate(
    context: &RuntimeContext,
    cfg: &Value,
    deadline: std::time::Instant,
) -> Result<MemoryStore, String> {
    MemoryStore::open_read_only_within(
        open_existing_reader(context)?,
        crate::social_state::owner_conversation(cfg),
        deadline,
    )
    .map_err(her_memory::ReadOnlyOpenError::into_message)
}

/// A late delivery receipt may update only the prepared database that issued its IDs.
/// Check read-only before opening a writer, then check the exact writer before the
/// idempotent transaction. Neither open may create a database or run migrations.
pub(crate) fn record_confirmed_hits(
    context: &RuntimeContext,
    receipt_id: &str,
    expected_incarnation: Option<&str>,
    ids: &[i64],
) -> Result<bool, String> {
    let _restore = crate::restore::writer_gate_shared(context)?;
    if crate::restore::recovery_pending(context) {
        return Err(crate::restore::RECOVERY_REASON.into());
    }
    if !memory_db_exists(context)? {
        return Ok(false);
    }
    let unavailable =
        |_| "memory recall hit count failed (database unavailable or update refused)".to_string();
    let matches = |conn: &Connection| -> rusqlite::Result<bool> {
        let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version != her_memory::SCHEMA_VERSION {
            return Ok(false);
        }
        let ready: bool = conn.query_row(
            "SELECT count(*) = 3 FROM sqlite_schema WHERE type = 'table'
             AND name IN ('memory', 'memory_runtime_meta', 'memory_hit_receipts')",
            [],
            |row| row.get(0),
        )?;
        if !ready {
            return Ok(false);
        }
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM memory_runtime_meta WHERE id=1
             AND length(incarnation)>0 AND (?1 IS NULL OR incarnation=?1))",
            [expected_incarnation],
            |row| row.get(0),
        )
    };
    let reader = open_existing_reader(context)?;
    if !matches(&reader).map_err(unavailable)? {
        return Ok(false);
    }
    // An untagged retry can acknowledge a prior receipt but cannot authorize a new one.
    if expected_incarnation.is_none() {
        return reader
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM memory_hit_receipts WHERE receipt_id=?1)",
                [receipt_id],
                |row| row.get(0),
            )
            .map_err(unavailable);
    }
    drop(reader);
    let path = validated_db_path_for_runtime_nonblocking(context)?;
    let writer = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(unavailable)?;
    writer
        .busy_timeout(std::time::Duration::ZERO)
        .map_err(unavailable)?;
    if !matches(&writer).map_err(unavailable)? {
        return Ok(false);
    }
    #[cfg(test)]
    fixture::record_open(context);
    her_memory::record_hits_idempotent(&writer, receipt_id, expected_incarnation, ids)
        .map_err(unavailable)
}

fn open_migration_writer(
    context: &RuntimeContext,
    initially_absent: bool,
) -> Result<Connection, String> {
    let conn = open_migration_connection(context, initially_absent)
        .map_err(her_memory::MigrationError::into_message)?;
    her_memory::prepare_connection_with_timeout(conn, std::time::Duration::ZERO)
}

fn open_migration_connection(
    context: &RuntimeContext,
    initially_absent: bool,
) -> Result<Connection, her_memory::MigrationError> {
    let path = validated_db_path_for_runtime_nonblocking(context)?;
    if initially_absent {
        // Only a fresh legacy import may create memory.db. Never adopt a racing replacement.
        std::fs::File::create_new(&path).map_err(|error| match error.kind() {
            std::io::ErrorKind::AlreadyExists => MIGRATION_INCARNATION_CHANGED.to_string(),
            _ => "cannot create selected memory database".to_string(),
        })?;
    }
    Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|error| match error.sqlite_error_code() {
        Some(rusqlite::ErrorCode::DatabaseBusy) => error.into(),
        _ => "cannot open selected memory database".to_string().into(),
    })
}

pub(crate) fn read_db_incarnation_readonly(ro: &Connection) -> Result<Option<String>, String> {
    read_db_version_and_incarnation(ro)
        .map(|(_, incarnation)| incarnation)
        .map_err(her_memory::MigrationError::into_message)
}

fn read_db_version_and_incarnation(
    ro: &Connection,
) -> Result<(i64, Option<String>), her_memory::MigrationError> {
    use rusqlite::OptionalExtension;
    let version = ro.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version > her_memory::SCHEMA_VERSION {
        return Err("unsupported memory database version".to_string().into());
    }
    let has_meta: bool = ro.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='memory_runtime_meta')",
        [],
        |r| r.get(0),
    )?;
    let incarnation = if has_meta {
        ro.query_row(
            "SELECT incarnation FROM memory_runtime_meta WHERE id = 1",
            [],
            |r| r.get::<_, String>(0),
        )
        .optional()?
    } else {
        None
    };
    Ok((version, incarnation))
}

fn verify_batch_incarnation_readonly(
    context: &RuntimeContext,
    expected_incarnation: &str,
) -> Result<bool, her_memory::MigrationError> {
    if !memory_db_exists(context)? {
        return Ok(false);
    }
    let ro = open_existing_reader(context)?;
    let (_, incarnation) = read_db_version_and_incarnation(&ro)?;
    Ok(incarnation.as_deref() == Some(expected_incarnation))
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
    let _restore_gate = crate::restore::writer_gate_shared(context)?;
    if crate::restore::recovery_pending(context) {
        return Err(crate::restore::RECOVERY_REASON.into());
    }
    if !memory_db_exists(context)? {
        return Ok((false, default_migration_status()));
    }
    let conn = open_existing_reader(context)?;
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
    run_migration_locked(context, stop, MigrationRun::Manual(max_steps))
}

#[cfg(test)]
std::thread_local! {
    static AFTER_MIGRATION_PRECHECK_HOOK: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        const { std::cell::RefCell::new(None) };
    static AFTER_MIGRATION_SQL_BUSY_HOOK: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
}

const MIGRATION_INCARNATION_CHANGED: &str =
    "memory database incarnation changed during migration";

/// Established identity of the store admitted for a migration run.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum InitialStoreIdentity {
    /// Verified existing database with a durable `memory_runtime_meta.incarnation`.
    Tagged(String),
    /// Retain the original object until initialization. A restore may install
    /// byte-identical data under the same path while the lease is released.
    UntaggedLegacy {
        file: same_file::Handle,
        digest: [u8; 32],
    },
    /// No `memory.db` existed when preflight ran (legacy-impressions-only bootstrap).
    InitiallyAbsent,
}

#[cfg(test)]
fn db_file_fingerprint_readonly(context: &RuntimeContext) -> Result<[u8; 32], String> {
    let path = validated_db_path_for_runtime_nonblocking(context)?;
    db_file_fingerprint_at(&path)
}

pub(crate) fn db_file_fingerprint_at(db_path: &std::path::Path) -> Result<[u8; 32], String> {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    let db_bytes = std::fs::read(db_path).map_err(|e| e.to_string())?;
    hasher.update((db_bytes.len() as u64).to_le_bytes());
    hasher.update(&db_bytes);
    let wal_path = db_path.with_file_name("memory.db-wal");
    match std::fs::read(&wal_path) {
        Ok(wal_bytes) => {
            hasher.update([1u8]);
            hasher.update((wal_bytes.len() as u64).to_le_bytes());
            hasher.update(&wal_bytes);
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            hasher.update([0u8]);
        }
        Err(err) => return Err(err.to_string()),
    }
    Ok(hasher.finalize().into())
}

impl InitialStoreIdentity {
    fn inspect(context: &RuntimeContext, reader: &Connection) -> Result<Self, String> {
        match read_db_incarnation_readonly(reader)? {
            Some(incarnation) if !incarnation.is_empty() => Ok(Self::Tagged(incarnation)),
            Some(_) => Err("memory database identity is invalid".into()),
            None => {
                let path = validated_db_path_for_runtime_nonblocking(context)?;
                let file = crate::guarded_file::open_no_follow_regular(&path, true)
                    .map_err(|e| e.to_string())?
                    .ok_or(MIGRATION_INCARNATION_CHANGED)?;
                Ok(Self::UntaggedLegacy {
                    file: same_file::Handle::from_file(file).map_err(|e| e.to_string())?,
                    digest: db_file_fingerprint_at(&path)?,
                })
            }
        }
    }

    /// The caller owns restore exclusion. Verify absence before any SQLite open.
    fn checked_reader(&self, context: &RuntimeContext) -> Result<Option<Connection>, String> {
        if !memory_db_exists(context)? {
            return if matches!(self, Self::InitiallyAbsent) {
                Ok(None)
            } else {
                Err(MIGRATION_INCARNATION_CHANGED.into())
            };
        }
        if matches!(self, Self::InitiallyAbsent) {
            return Err(MIGRATION_INCARNATION_CHANGED.into());
        }
        let reader = open_existing_reader(context)?;
        if &Self::inspect(context, &reader)? != self {
            return Err(MIGRATION_INCARNATION_CHANGED.into());
        }
        Ok(Some(reader))
    }

    /// Check the object copied into the private archive, independently of the
    /// selected pathname. Legacy digests are compared before SQLite opens the copy.
    pub(crate) fn verify_backup_copy(&self, copy: &Connection) -> Result<(), String> {
        let captured = read_db_incarnation_readonly(copy)?;
        let matches = match self {
            Self::Tagged(expected) => captured.as_ref() == Some(expected),
            Self::UntaggedLegacy { .. } => captured.is_none(),
            Self::InitiallyAbsent => false,
        };
        if matches {
            Ok(())
        } else {
            Err(MIGRATION_INCARNATION_CHANGED.into())
        }
    }

    /// May run under the destination lock. Never queue for restore here.
    /// Release the lease before retrying a snapshot or publication.
    pub(crate) fn backup_publication_guard(
        &self,
        context: &RuntimeContext,
    ) -> Result<Option<std::fs::File>, String> {
        let guard = crate::restore::writer_gate_shared_within(context, std::time::Instant::now())?;
        if crate::restore::recovery_pending(context) {
            return Err(crate::restore::RECOVERY_REASON.into());
        }
        drop(
            self.checked_reader(context)?
                .ok_or(MIGRATION_INCARNATION_CHANGED)?,
        );
        Ok(guard)
    }

    fn current_status(
        &self,
        context: &RuntimeContext,
        run: MigrationRun,
    ) -> Result<MigrationStatus, String> {
        let _restore = run.restore_gate(context)?;
        let Some(reader) = self.checked_reader(context)? else {
            return Ok(default_migration_status());
        };
        her_memory::migrate::status_readonly(&reader).map_err(|e| e.to_string())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MigrationRun {
    Manual(Option<usize>),
    Startup,
    Backfill,
}

impl MigrationRun {
    fn restore_gate(self, context: &RuntimeContext) -> Result<Option<std::fs::File>, String> {
        if self == Self::Backfill {
            // A later pass can start a fresh preflight. Never queue behind restore.
            crate::restore::writer_gate_shared_within(context, std::time::Instant::now())
        } else {
            crate::restore::writer_gate_shared(context)
        }
    }
}

/// Retry a single admitted SQL operation. Each attempt releases SQLite and
/// restore exclusion before sleeping. Retain the migration lock and the
/// original incarnation, including across embedding publication retries.
fn run_migration_sql_unit<T>(
    context: &RuntimeContext,
    stop: &std::sync::atomic::AtomicBool,
    run: MigrationRun,
    expected_inc: &str,
    mut operation: impl FnMut(&Connection) -> rusqlite::Result<T>,
) -> Result<Option<T>, String> {
    let mut busy_retries = 3;
    loop {
        if migration_permitted(context, stop).is_err() {
            return Ok(None);
        }
        let result = (|| -> Result<Option<T>, her_memory::MigrationError> {
            let _restore = run.restore_gate(context)?;
            if !verify_batch_incarnation_readonly(context, expected_inc)? {
                return Err(MIGRATION_INCARNATION_CHANGED.to_string().into());
            }
            if migration_permitted(context, stop).is_err() {
                return Ok(None);
            }
            let conn = open_migration_connection(context, false)?;
            let conn = her_memory::prepare_connection_for_migration(conn)?;
            Ok(Some(operation(&conn)?))
        })();
        match result {
            Err(her_memory::MigrationError::Sqlite(error))
                if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy)
                    && busy_retries > 0 =>
            {
                busy_retries -= 1;
                #[cfg(test)]
                if let Some(after_busy) = AFTER_MIGRATION_SQL_BUSY_HOOK.take() {
                    after_busy();
                }
                if migration_permitted(context, stop).is_err() {
                    return Ok(None);
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            result => return result.map_err(her_memory::MigrationError::into_message),
        }
    }
}

fn run_migration_locked(
    context: &RuntimeContext,
    stop: &std::sync::atomic::AtomicBool,
    run: MigrationRun,
) -> Result<MigrationStatus, String> {
    migration_permitted(context, stop)?;
    let model = dense_model(context);
    let background = !matches!(run, MigrationRun::Manual(_));
    let (mut store_identity, precheck) = {
        let _restore = run.restore_gate(context)?;
        if memory_db_exists(context)? {
            let reader = open_existing_reader(context)?;
            let check =
                her_memory::migrate::precheck_readonly(&reader).map_err(|e| e.to_string())?;
            let identity = InitialStoreIdentity::inspect(context, &reader)?;
            if run == MigrationRun::Backfill {
                let dense = model
                    .as_ref()
                    .ok_or("memory backfill requires a dense model")?;
                if !check.has_rows
                    || (check.complete
                        && check.user_version == her_memory::SCHEMA_VERSION
                        && matches!(identity, InitialStoreIdentity::Tagged(_))
                        && !MemoryMigrator::embeddings_pending_readonly(&reader, dense)
                            .map_err(|e| e.to_string())?)
                {
                    return her_memory::migrate::status_readonly(&reader)
                        .map_err(|e| e.to_string());
                }
            }
            (identity, Some(check))
        } else if run == MigrationRun::Backfill {
            return Ok(default_migration_status());
        } else {
            (InitialStoreIdentity::InitiallyAbsent, None)
        }
    };
    #[cfg(test)]
    AFTER_MIGRATION_PRECHECK_HOOK.with(|slot| {
        if let Some(mut hook) = slot.borrow_mut().take() {
            hook();
        }
    });

    if let Some(check) = precheck.as_ref() {
        // An existing database without the memory table is not a bootstrap target.
        if !check.has_memory_table {
            return if legacy_impressions::pending(context)? {
                Err("legacy import deferred: selected database has no memory table".into())
            } else {
                Ok(default_migration_status())
            };
        }
        let needs_initialization =
            matches!(store_identity, InitialStoreIdentity::UntaggedLegacy { .. });
        // A populated pre-upgrade database can have completed every migration
        // phase before read-only recall required incarnation metadata.
        if background
            && !check.needs_migration
            && !(check.has_rows && (model.is_some() || needs_initialization))
            && !legacy_impressions::pending(context)?
        {
            return store_identity.current_status(context, run);
        }
        if check.needs_backup || needs_initialization {
            legacy_impressions::preflight_credentials_if_pending(context)?;
        }
        let backup = if check.needs_backup {
            migration_permitted(context, stop)?;
            // Authorize the original identity. Backup captures its own consistent image
            // and rechecks the staged identity and live source before publication.
            {
                let _restore = run.restore_gate(context)?;
                drop(
                    store_identity
                        .checked_reader(context)?
                        .ok_or(MIGRATION_INCARNATION_CHANGED)?,
                );
            }
            Some(crate::backup::create_pre_migration_memory_backup(
                context,
                &store_identity,
                &|| migration_permitted(context, stop),
            )?)
        } else {
            None
        };
        if backup.is_some() || needs_initialization {
            migration_permitted(context, stop)?;
            let _restore = run.restore_gate(context)?;
            drop(store_identity.checked_reader(context)?);
            migration_permitted(context, stop)?;
            let conn = open_migration_writer(context, false)?;
            let inc = her_memory::db_incarnation(&conn).map_err(|e| e.to_string())?;
            store_identity = InitialStoreIdentity::Tagged(inc);
            if let Some(path) = backup {
                let migrator = MemoryMigrator::new(&conn).map_err(|e| e.to_string())?;
                migrator
                    .record_backup_path(&path.to_string_lossy())
                    .map_err(|e| e.to_string())?;
            }
        }
    }

    // Social input may outlive an earlier completed migration or precede the first memory.db.
    let (imported, imported_inc) = if run == MigrationRun::Backfill {
        (false, None)
    } else {
        legacy_impressions::import_with_identity(context, stop, &store_identity)?
    };
    if let Some(inc) = imported_inc {
        store_identity = InitialStoreIdentity::Tagged(inc);
    }
    if !imported {
        let Some(prior) = precheck.filter(|prior| prior.has_memory_table) else {
            return Ok(default_migration_status());
        };
        if background && !prior.needs_migration && !(prior.has_rows && model.is_some()) {
            return store_identity.current_status(context, run);
        }
    }

    let InitialStoreIdentity::Tagged(ref expected_inc) = store_identity else {
        return Err(MIGRATION_INCARNATION_CHANGED.to_string());
    };

    let resources = model_resources(context);

    // Each incremental pass is a fresh job. Count deferred attempts against
    // the same limit as useful work. The cache records what remains to do.
    let steps_limit = match run {
        MigrationRun::Manual(limit) => limit.unwrap_or(usize::MAX),
        MigrationRun::Startup => usize::MAX,
        MigrationRun::Backfill => 4,
    };
    let mut deferred_spins = 0usize;
    for step in 0..steps_limit {
        if migration_permitted(context, stop).is_err() {
            break;
        }
        // Phase 1: select pending rows under the shared restore gate and short SQLite read,
        // then drop both connection and restore gate BEFORE any dense inference.
        enum Phase1 {
            Done(StepOutcome),
            Embed(her_memory::PendingEmbeddingBatch),
        }
        let Some(phase1) = run_migration_sql_unit(context, stop, run, expected_inc, |conn| {
            let mut migrator = MemoryMigrator::new(conn)?
                .with_model_resources(std::sync::Arc::clone(&resources))
                .with_dense_model(model.as_ref());
            if let Some(batch) = migrator.select_embedding_batch()? {
                if batch.incarnation != *expected_inc {
                    Ok(Phase1::Done(StepOutcome::IncarnationMismatch))
                } else {
                    Ok(Phase1::Embed(batch))
                }
            } else {
                Ok(Phase1::Done(migrator.step()?))
            }
        })? else {
            break;
        };
        let outcome = match phase1 {
            Phase1::Done(step_outcome) => step_outcome,
            Phase1::Embed(batch) => {
                use her_memory::BatchEncodeResult;

                let dense = model
                    .as_ref()
                    .ok_or("migration batch lacks a dense model")?;
                // Phase 2 runs without either a database connection or the restore lease.
                let encoded = batch.encode(dense, resources.as_ref(), stop);
                if migration_permitted(context, stop).is_err() {
                    break;
                }
                match encoded {
                    BatchEncodeResult::DeferredBusy => StepOutcome::EmbeddingsDeferred,
                    BatchEncodeResult::Encoded { .. } | BatchEncodeResult::Unavailable => {
                        // Retry publication only. The selection and paid encoding stay fixed.
                        let Some(outcome) =
                            run_migration_sql_unit(context, stop, run, &batch.incarnation, |conn| {
                                let migrator = MemoryMigrator::new(conn)?
                                    .with_model_resources(std::sync::Arc::clone(&resources))
                                    .with_dense_model(Some(dense));
                                if let BatchEncodeResult::Encoded { fingerprint, vectors } = &encoded {
                                    migrator.publish_embedding_batch(&batch, *fingerprint, vectors)
                                } else {
                                    migrator.mark_embeddings_unavailable_for_batch(&batch)
                                }
                            })?
                        else {
                            break;
                        };
                        outcome
                    }
                }
            }
        };
        match outcome {
            StepOutcome::Completed => break,
            StepOutcome::IncarnationMismatch => {
                return Err(MIGRATION_INCARNATION_CHANGED.to_string());
            }
            StepOutcome::EmbeddingsDeferred => {
                if stop.load(std::sync::atomic::Ordering::Acquire) {
                    break;
                }
                deferred_spins += 1;
                if deferred_spins >= 16
                    || (run == MigrationRun::Backfill && step + 1 == steps_limit)
                {
                    return Err("memory embedding worker is busy, retry migration later".into());
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            _ => {
                deferred_spins = 0;
            }
        }
        std::thread::yield_now();
    }

    store_identity.current_status(context, run)
}

pub(crate) fn spawn_live_migration(
    context: RuntimeContext,
    interval: std::time::Duration,
) -> MigrationHandle {
    spawn_migration_worker(context, Some(interval))
}

/// Spawn background first-start migration for legacy memory rows and social traits.
/// Respects `RuntimeContext` guards and stops cleanly when the returned handle is shut down or dropped.
pub fn spawn_background_migration(context: RuntimeContext) -> MigrationHandle {
    spawn_migration_worker(context, None)
}

fn background_pass(
    context: &RuntimeContext,
    stop: &std::sync::atomic::AtomicBool,
    run: MigrationRun,
) -> Result<(), String> {
    if migration_permitted(context, stop).is_err()
        || (!db_exists_for_runtime(context)?
            && (run == MigrationRun::Backfill || !legacy_impressions::pending(context)?))
    {
        return Ok(());
    }
    let Some(_migration_lock) = acquire_migration_lock(context, std::time::Duration::ZERO)? else {
        return Ok(());
    };
    run_migration_locked(context, stop, run).map(|_| ())
}

fn spawn_migration_worker(
    context: RuntimeContext,
    backfill_interval: Option<std::time::Duration>,
) -> MigrationHandle {
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let thread_stop = std::sync::Arc::clone(&stop);
    let thread = std::thread::Builder::new()
        .name("memory-migration".into())
        .spawn(move || {
            let run = |kind| {
                if let Err(error) = background_pass(&context, &thread_stop, kind) {
                    if !thread_stop.load(std::sync::atomic::Ordering::Acquire) {
                        crate::safe_eprintln!("[memory] background migration stopped: {error}");
                    }
                }
            };
            run(MigrationRun::Startup);
            let Some(interval) = backfill_interval else {
                return;
            };
            if context.shadow.is_some() || dense_model(&context).is_none() {
                return;
            }
            // One live worker, no tick queue. Release all leases before waiting.
            while !thread_stop.load(std::sync::atomic::Ordering::Acquire) {
                std::thread::park_timeout(interval);
                run(MigrationRun::Backfill);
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
        next_open: Option<Box<dyn FnOnce() + Send>>,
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

    pub(crate) fn on_next_fixture_open(context: &RuntimeContext, hook: impl FnOnce() + Send + 'static) {
        let mut runners = RUNNERS.lock().unwrap();
        let fixture = runners.get_mut(context.runtime_root()).unwrap();
        assert!(fixture.next_open.replace(Box::new(hook)).is_none());
    }

    pub(super) fn record_open(context: &RuntimeContext) {
        let pending = RUNNERS
            .lock()
            .unwrap()
            .get_mut(context.runtime_root())
            .and_then(|fixture| fixture.next_open.take());
        if let Some(hook) = pending {
            hook();
        }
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
            .insert(path.clone(), FixtureModel { model, lookups: 0, next_open: None })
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
    fn r6_sparse_activation_tags_completed_populated_stores_before_read_only_recall() {
        let (_root, context) = isolated_fixture();
        let cfg = context.load_config().unwrap();
        let key = "group:101";
        let id = {
            let store = open_store(&context, &cfg).unwrap();
            let id = store
                .for_reader(key)
                .write(&NewMemory {
                    owner_type: "session",
                    scope: Some("group"),
                    kind: "fact",
                    subject: Some("orchard"),
                    content: "orchard harvest",
                    tags: None,
                    source: "fixture",
                    importance: 0.9,
                })
                .unwrap()
                .id;
            assert!(
                store
                    .migrator()
                    .unwrap()
                    .run_to_completion()
                    .unwrap()
                    .complete
            );
            store
                .conn()
                .execute_batch("DROP TABLE memory_runtime_meta; DROP TABLE memory_hit_receipts;")
                .unwrap();
            let state = her_memory::migrate::precheck_readonly(store.conn()).unwrap();
            assert!(state.has_rows && !state.needs_migration);
            id
        };
        assert!(dense_model(&context).is_none());
        let mut job = spawn_background_migration(context.clone());
        job.thread.take().unwrap().join().unwrap();
        let db = db_path_for_runtime(&context).unwrap();
        let before = std::fs::read(&db).unwrap();
        let reader = open_read_only_at_root(context.runtime_root())
            .unwrap()
            .unwrap();
        let inc = read_db_incarnation_readonly(&reader)
            .unwrap()
            .expect("startup did not tag the existing store");
        drop(reader);
        let state = serde_json::json!({"agentToken":"upgrade","unread":[
            {"text":"orchard","sender":"Aster","userId":"1","seq":1,"isSelf":false}
        ]});
        let preview =
            crate::briefing::preview_recall(&context, &cfg, &state, key, std::time::Instant::now());
        assert!(
            preview.ok && preview.recalled == [id],
            "preview lost the upgraded row"
        );
        let conv = crate::conversation_state::Conversation::from_value(&state).unwrap();
        let chat = crate::briefing::build_chatonly_material(
            &context,
            &cfg,
            key,
            &crate::send_outbox::token_epoch("upgrade"),
            &conv,
            &crate::chat::Prompt::from("orchard"),
            std::time::Instant::now(),
        );
        assert_eq!(chat.recalled, [id]);
        assert_eq!(chat.memory_incarnation.as_deref(), Some(inc.as_str()));
        assert!(before == std::fs::read(db).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn immutable_wal_reader_preserves_a_literal_backslash_in_the_runtime_root() {
        let temp = tempfile::tempdir().unwrap();
        let selected = temp.path().join(r"left\right");
        let sibling = temp.path().join("left/right");
        let seed = |root: &std::path::Path| {
            std::fs::create_dir_all(root.join("data")).unwrap();
            let db = root.join("data/memory.db");
            let conn = Connection::open(&db).unwrap();
            let conn = her_memory::prepare_connection_with_timeout(conn, std::time::Duration::ZERO)
                .unwrap();
            let id = her_memory::db_incarnation(&conn).unwrap();
            let mode: String = conn
                .query_row("PRAGMA journal_mode", [], |r| r.get(0))
                .unwrap();
            assert!(mode.eq_ignore_ascii_case("wal"));
            drop(conn);
            assert!(!db.with_extension("db-wal").exists());
            id
        };
        let expected = seed(&selected);
        assert_ne!(seed(&sibling), expected);
        for reader in [
            open_scoped_reader(&selected.join("data/memory.db"))
                .unwrap()
                .unwrap(),
            open_read_only_at_root(&selected).unwrap().unwrap(),
        ] {
            assert_eq!(
                read_db_incarnation_readonly(&reader).unwrap().as_deref(),
                Some(expected.as_str())
            );
        }
    }

    #[test]
    fn live_backfill_recovers_dense_only_recall_after_insert_and_edit() {
        use std::time::{Duration, Instant};

        let (_root, context) = isolated_fixture();
        let cfg = context.load_config().unwrap();
        let key = "group:101";
        let add = |content| {
            open_store(&context, &cfg)
                .unwrap()
                .for_reader(key)
                .write(&NewMemory {
                    owner_type: "session",
                    scope: Some("group"),
                    kind: "fact",
                    subject: None,
                    content,
                    tags: None,
                    source: "fixture",
                    importance: 0.9,
                })
                .unwrap()
                .id
        };
        let conv = crate::conversation_state::Conversation::from_value(
            &serde_json::json!({"agentToken": "live"}),
        )
        .unwrap();
        let recall = |query| {
            crate::briefing::build_chatonly_material(
                &context,
                &cfg,
                key,
                &crate::send_outbox::token_epoch("live"),
                &conv,
                &crate::chat::Prompt::from(query),
                Instant::now(),
            )
        };
        let (send, encoded) = std::sync::mpsc::channel();
        let _model = install_fixture_embeddings(&context, move |texts| {
            let text = &texts[0];
            if text.starts_with("passage: ") {
                send.send(text.clone()).unwrap();
            }
            let mut vector = vec![0.0; 384];
            let index = if text.contains("apricot") || text.contains("orchard") {
                0
            } else if text.contains("sailboat") || text.contains("harbor") {
                1
            } else {
                2
            };
            vector[index] = 1.0;
            Some(vec![vector])
        });
        let wait = Duration::from_secs(5);
        let settled = || acquire_migration_lock(&context, wait).unwrap().unwrap();
        add("unrelated seed");
        let _worker = spawn_live_migration(context.clone(), Duration::from_millis(20));
        assert!(encoded
            .recv_timeout(wait)
            .unwrap()
            .contains("unrelated seed"));
        let startup = settled();
        assert!(migration_status(&context).unwrap().1.complete);
        let id = add("apricot");
        assert!(recall("orchard").recalled.is_empty());
        drop(startup);
        for (term, content) in [("orchard", "apricot"), ("harbor", "sailboat")] {
            let passage = encoded.recv_timeout(wait);
            let _settled = settled();
            let material = recall(term);
            assert_eq!(
                material.recalled,
                [id],
                "missing dense-only recall for {content} after startup, passage={passage:?}"
            );
            assert_eq!(material.recall_path, her_memory::RecallPath::HybridSuccess);
            assert!(material.recall_block.contains(content));
            if term == "orchard" {
                open_store(&context, &cfg)
                    .unwrap()
                    .conn()
                    .execute("UPDATE memory SET content='sailboat' WHERE id=?1", [id])
                    .unwrap();
                assert!(recall("orchard").recalled.is_empty());
                assert!(recall("harbor").recalled.is_empty());
            }
        }
        assert!(recall("orchard").recalled.is_empty());
    }

    #[test]
    fn live_backfill_preserves_pending_digest_on_contention_replacement_and_stop() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};

        let (_root, context) = isolated_fixture();
        let stop = AtomicBool::new(false);
        let tick = || background_pass(&context, &stop, MigrationRun::Backfill);
        let _fixture =
            install_fixture_embeddings(&context, |texts| Some(vec![vec![1.0; 384]; texts.len()]));
        let model = dense_model_for_wake(&context).unwrap();
        let pending = || {
            let reader = open_read_only_at_root(context.runtime_root())
                .unwrap()
                .unwrap();
            MemoryMigrator::embeddings_pending_readonly(&reader, &model).unwrap()
        };
        tick().unwrap();
        assert!(!db_exists_for_runtime(&context).unwrap());
        assert!(!context.data_dir().join(MEMORY_MIGRATION_LOCK).exists());
        let store = open_store(&context, &Value::Null).unwrap();
        let prior = store.migrator().unwrap().run_to_completion().unwrap();
        let note = NewMemory {
            owner_type: "session",
            scope: None,
            kind: "inference",
            subject: None,
            content: "windbreak",
            tags: None,
            source: "digest:group:101:msg:1-4",
            importance: 0.5,
        };
        store
            .for_reader("group:101")
            .write_digest("msg", 0, 4, (7, 3), &[note])
            .unwrap()
            .unwrap();
        drop(store);
        let other_job = acquire_migration_lock(&context, Duration::ZERO)
            .unwrap()
            .unwrap();
        tick().unwrap();
        assert!(pending());
        drop(other_job);

        let deadline = Instant::now() + Duration::from_secs(10);
        let query = model
            .try_start_query(model_resources(&context), "live".into(), deadline)
            .unwrap();
        let busy = tick();
        query.recv_before(deadline).unwrap();
        drop(query);
        assert!(
            busy.is_err_and(|error| error.contains("embedding worker is busy")),
            "an exhausted incremental pass claimed success while live demand prevented indexing"
        );
        assert_eq!(migration_status(&context).unwrap().1, prior);
        assert!(pending());
        tick().unwrap();
        assert!(!pending());

        let writer = open_ready_for_runtime(&context).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        tick().expect("an idle pass must not try to write");
        writer
            .execute_batch("UPDATE memory SET subject='edited'; COMMIT;")
            .unwrap();
        drop(writer);
        assert!(pending());
        let replacing = context.clone();
        AFTER_MIGRATION_PRECHECK_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                let conn = open_ready_for_runtime(&replacing).unwrap();
                her_memory::rotate_incarnation(&conn).unwrap();
            }));
        });
        assert_eq!(tick().unwrap_err(), MIGRATION_INCARNATION_CHANGED);
        stop.store(true, Ordering::Release);
        tick().unwrap();
        assert!(pending(), "an obsolete or stopped pass published a vector");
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

    fn restored_v1_store() -> (FixtureRoot, RuntimeContext) {
        let fixture = isolated_fixture();
        let conn = open_for_runtime(&fixture.1).unwrap();
        conn.execute_batch(include_str!("../../her-memory/spec/memory-schema.sql"))
            .unwrap();
        conn.pragma_update(None, "user_version", 1).unwrap();
        fixture
    }

    fn database_inventory(data: &std::path::Path) -> Vec<std::ffi::OsString> {
        let mut names: Vec<_> = std::fs::read_dir(data)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        names
    }

    fn checked_search_fixture() -> (FixtureRoot, RuntimeContext) {
        let (root, context) = isolated_fixture();
        let config = serde_json::json!({
            "consoleToken": "fixture-search-console-token",
            "ownerQQ": 78,
            "allow": {"groups": [77], "private": [78]},
            "memory": {"enabled": true},
        });
        context
            .write_atomic(
                RuntimeArea::Config,
                "config.json",
                config.to_string().as_bytes(),
            )
            .unwrap();
        context
            .write_atomic(
                RuntimeArea::Data,
                "social-v2.json",
                br#"{"conversations":{"group:77":{"agentToken":"fixture-checked-search-token"}}}"#,
            )
            .unwrap();
        (root, context)
    }

    fn checked_orchard_search(context: &RuntimeContext) -> Value {
        let request = serde_json::json!({"key": "group:77", "query": "orchard"});
        let (status, response) = crate::console::agent_request(
            context,
            "POST",
            "/api/memory/search",
            Some(&request),
            "fixture-checked-search-token",
        );
        assert_eq!(status, 200, "search failed: {response}");
        response
    }

    #[test]
    fn scoped_readers_have_no_busy_wait_even_with_a_rollback_writer() {
        let (_root, context) = restored_v1_store();
        let path = db_path_for_runtime(&context).unwrap();
        let writer = open_for_runtime(&context).unwrap();
        writer
            .pragma_update(None, "journal_mode", "DELETE")
            .unwrap();
        writer.execute_batch("BEGIN EXCLUSIVE").unwrap();
        let reader = open_scoped_reader(&path).unwrap().unwrap();
        let timeout: i64 = reader
            .pragma_query_value(None, "busy_timeout", |r| r.get(0))
            .unwrap();
        assert_eq!(
            timeout, 0,
            "a busy writer must not hold up lookup admission"
        );
        let blocked = reader.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0));
        assert_eq!(
            blocked.unwrap_err().sqlite_error_code(),
            Some(rusqlite::ErrorCode::DatabaseBusy)
        );
        drop(reader);
        writer.execute_batch("ROLLBACK").unwrap();
        writer.pragma_update(None, "journal_mode", "WAL").unwrap();
        writer.close().unwrap();
        let reader = open_scoped_reader(&path).unwrap().unwrap();
        let timeout: i64 = reader
            .pragma_query_value(None, "busy_timeout", |r| r.get(0))
            .unwrap();
        assert_eq!(
            timeout, 0,
            "a closed WAL reader has the same deadline contract"
        );
    }

    #[cfg(windows)]
    #[test]
    fn explicit_search_revalidates_the_runtime_after_a_windows_sidecar_closes() {
        use std::os::windows::fs::OpenOptionsExt;

        let (_root, context) = checked_search_fixture();
        open_ready_for_runtime(&context).unwrap().close().unwrap();
        let sidecar = context.data_dir().join("memory.db-wal");
        // Simulate the short window where the previous connection owns
        // the sidecar exclusively as it closes the last WAL handle.
        let handle = std::fs::OpenOptions::new()
            .write(true).create_new(true).share_mode(0)
            .open(&sidecar).unwrap();
        let other = context.clone();
        crate::memory_actions::AFTER_LOOKUP_BUSY.set(Some(Box::new(move || {
            let _restore = other.open_locked_file(
                RuntimeArea::Data, "locks/restore-writers.lock",
            ).unwrap();
            let _social = crate::conversation_state::try_acquire(&other).unwrap();
            drop(handle);
            std::fs::remove_file(sidecar).unwrap();
        })));
        assert_eq!(checked_orchard_search(&context)["count"], 0);
        assert!(crate::memory_actions::AFTER_LOOKUP_BUSY.take().is_none());
    }

    #[test]
    fn explicit_search_busy_writer_releases_both_gates_and_rechecks_the_session() {
        check_search_busy_writer(false);
    }

    #[test]
    fn explicit_search_busy_schema_releases_both_gates_and_rechecks_the_session() {
        check_search_busy_writer(true);
    }

    #[test]
    fn explicit_search_read_only_busy_schema_requests_fresh_admission() {
        let (_root, context) = checked_search_fixture();
        let holder = open_ready_for_runtime(&context).unwrap();
        holder
            .pragma_update(None, "journal_mode", "DELETE")
            .unwrap();
        holder.execute_batch("BEGIN EXCLUSIVE").unwrap();
        let cfg = context.load_config().unwrap();
        let open = || {
            open_lookup_under_gate(
                &context,
                &cfg,
                crate::restore::writer_gate_shared(&context).unwrap(),
                std::time::Instant::now() + std::time::Duration::from_secs(1),
                false,
            )
        };
        assert!(matches!(open().unwrap(), LookupStore::Retry));
        holder.execute_batch("ROLLBACK").unwrap();
        assert!(matches!(open().unwrap(), LookupStore::Ready(_, false)));
    }

    fn check_search_busy_writer(block_schema: bool) {
        for revoke in [false, true] {
            let (_root, context) = checked_search_fixture();
            let holder = open_ready_for_runtime(&context).unwrap();
            if block_schema {
                holder
                    .pragma_update(None, "journal_mode", "DELETE")
                    .unwrap();
            }
            holder.execute_batch(
                "INSERT INTO memory(id,owner_type,owner_id,scope,kind,content,source,created_at)
                 VALUES (1,'session','group:77','group','fact','north orchard','manual',1);
                 INSERT INTO memory_fts(rowid,seg) VALUES (1,'north orchard');",
            ).unwrap();
            holder
                .execute_batch(if block_schema {
                    "BEGIN EXCLUSIVE"
                } else {
                    "BEGIN IMMEDIATE"
                })
                .unwrap();
            let other = context.clone();
            crate::memory_actions::AFTER_LOOKUP_BUSY.set(Some(Box::new(move || {
                let restore = other
                    .open_locked_file(RuntimeArea::Data, "locks/restore-writers.lock")
                    .unwrap();
                let social = crate::conversation_state::try_acquire(&other).unwrap();
                drop(social);
                drop(restore);
                holder.execute_batch("ROLLBACK").unwrap();
                if revoke {
                    crate::conversation_state::update_raw(&other, |state| {
                        state["conversations"]["group:77"]["agentToken"] = serde_json::Value::Null;
                        Ok(())
                    })
                    .unwrap();
                }
            })));

            let request = serde_json::json!({"key":"group:77","query":"orchard"});
            let (status, response) = crate::console::agent_request(
                &context,
                "POST",
                "/api/memory/search",
                Some(&request),
                "fixture-checked-search-token",
            );
            assert!(crate::memory_actions::AFTER_LOOKUP_BUSY.take().is_none());
            assert_eq!(status, if revoke { 403 } else { 200 }, "{response}");
            let hits = open_existing_reader(&context)
                .unwrap()
                .query_row("SELECT hits FROM memory WHERE id=1", [], |row| {
                    row.get::<_, i64>(0)
                })
                .unwrap();
            assert_eq!(hits, i64::from(!revoke));
        }
    }

    #[test]
    fn explicit_search_rolls_back_all_hits_when_the_second_increment_fails() {
        let (_root, context) = checked_search_fixture();
        let seed = open_ready_for_runtime(&context).unwrap();
        seed.execute_batch(
            "INSERT INTO memory(id, owner_type, owner_id, scope, kind, content, source, created_at)
             VALUES (1,'session','group:77','group','fact','north orchard','manual',1),
                    (2,'session','group:77','group','fact','south orchard','manual',2);
             INSERT INTO memory_fts(rowid,seg) VALUES (1,'north orchard'),(2,'south orchard');
             CREATE TRIGGER stop_second_hit BEFORE UPDATE OF hits ON memory
               WHEN EXISTS(SELECT 1 FROM memory WHERE hits>0)
               BEGIN SELECT RAISE(ABORT,'second hit'); END;",
        )
        .unwrap();
        let request = serde_json::json!({"key":"group:77","query":"orchard"});
        let (status, _) = crate::console::agent_request(
            &context,
            "POST",
            "/api/memory/search",
            Some(&request),
            "fixture-checked-search-token",
        );
        assert_eq!(status, 500);
        let hits = || {
            seed.query_row(
                "SELECT sum(hits), count(last_used_at) FROM memory",
                [],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )
            .unwrap()
        };
        assert_eq!(hits(), (0, 0), "a failed lookup must count no hits");
        seed.execute_batch("DROP TRIGGER stop_second_hit").unwrap();
        assert_eq!(checked_orchard_search(&context)["count"], 2);
        assert_eq!(hits(), (2, 2));
    }

    fn check_read_only_lookups(context: &RuntimeContext, key: &str, token: &str, total: i64) {
        let request = serde_json::json!({"key":key, "id":1});
        let (status, index) = crate::console::agent_request(
            context,
            "POST",
            "/api/memory/index",
            Some(&request),
            token,
        );
        assert_eq!(status, 200, "{index}");
        assert_eq!(index["total"], total);
        let (status, _) = crate::console::agent_request(
            context,
            "POST",
            "/api/memory/history",
            Some(&request),
            token,
        );
        assert_eq!(status, 404, "neither fixture contains corrected entries");
    }

    #[test]
    fn explicit_search_counts_hits_on_the_current_store_while_backfill_is_pending() {
        let (_root, context) = checked_search_fixture();
        let seed = open_ready_for_runtime(&context).unwrap();
        seed.execute_batch(
            "INSERT INTO memory(id, owner_type, owner_id, scope, kind, content, source, created_at)
             VALUES (1,'session','group:77','group','fact','local orchard','manual',1);
             INSERT INTO memory_fts(rowid,seg) VALUES (1,'local orchard');",
        )
        .unwrap();
        MemoryMigrator::new(&seed).unwrap();
        let incarnation = her_memory::db_incarnation(&seed).unwrap();
        assert!(!incarnation.is_empty());
        assert!(
            !her_memory::migrate::status_readonly(&seed)
                .unwrap()
                .complete
        );
        seed.close().unwrap();

        let response = checked_orchard_search(&context);
        assert_eq!(response["count"], 1, "{response}");
        assert_eq!(response["memories"][0]["id"], 1);
        let reader = open_existing_reader(&context).unwrap();
        let hits: i64 = reader
            .query_row("SELECT hits FROM memory WHERE id=1", [], |row| row.get(0))
            .unwrap();
        assert_eq!(hits, 1);
        assert_eq!(her_memory::db_incarnation(&reader).unwrap(), incarnation);
        assert!(
            !her_memory::migrate::status_readonly(&reader)
                .unwrap()
                .complete
        );
    }

    #[test]
    fn explicit_search_of_an_absent_database_does_not_create_one() {
        let (_root, context) = checked_search_fixture();
        assert!(!db_exists_for_runtime(&context).unwrap());

        let response = checked_orchard_search(&context);
        assert_eq!(
            response,
            serde_json::json!({"ok": true, "count": 0, "memories": []})
        );
        assert!(!db_exists_for_runtime(&context).unwrap());
        check_read_only_lookups(&context, "group:77", "fixture-checked-search-token", 0);
        assert!(!db_exists_for_runtime(&context).unwrap());
        for name in ["memory.db-wal", "memory.db-shm", "memory.db-journal"] {
            assert!(!context.data_dir().join(name).exists(), "{name}");
        }
    }

    #[test]
    fn busy_migration_retries_the_admitted_card_cursor_without_holding_restore() {
        use std::cell::RefCell;
        use std::rc::Rc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        enum OnBusy {
            Resume,
            Cancel,
            Replace,
        }

        for action in [OnBusy::Resume, OnBusy::Cancel, OnBusy::Replace] {
            let (_root, context) = restored_v1_store();
            let writer = open_for_runtime(&context).unwrap();
            writer.execute_batch(
                "INSERT INTO memory(id, owner_type, owner_id, scope, kind, subject, content, source, created_at)
                 VALUES (1,'session','group:77','group','impression','79','fixture orchard','manual',1);",
            ).unwrap();
            writer.close().unwrap();

            let stop = Arc::new(AtomicBool::new(false));
            let prior = run_migration_once(&context, &stop, Some(4)).unwrap();
            assert_eq!(prior.provenance.status, "completed");
            assert_eq!(prior.embeddings.status, "skipped_unavailable");
            assert_eq!(prior.initial_cards.status, "in_progress");
            assert_eq!(prior.initial_cards.last_id, 1);
            assert!(prior.backup_path.as_ref().is_some_and(|path| PathBuf::from(path).is_file()));
            let blocker = Rc::new(RefCell::new(None::<Connection>));
            let before = Rc::clone(&blocker);
            let path = db_path_for_runtime(&context).unwrap();
            AFTER_MIGRATION_PRECHECK_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move || {
                    let writer = Connection::open(&path).unwrap();
                    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
                    *before.borrow_mut() = Some(writer);
                }));
            });

            let after = Rc::clone(&blocker);
            let retry_context = context.clone();
            let retry_stop = Arc::clone(&stop);
            let rotate = matches!(&action, OnBusy::Replace);
            let cancel = matches!(&action, OnBusy::Cancel);
            AFTER_MIGRATION_SQL_BUSY_HOOK.with(|slot| {
                slot.set(Some(Box::new(move || {
                    let _exclusive = retry_context
                        .open_locked_file(RuntimeArea::Data, "locks/restore-writers.lock")
                        .expect("SQLite busy retry retained its restore gate");
                    let writer = after.borrow_mut().take().expect("real busy writer");
                    writer.execute_batch("ROLLBACK").unwrap();
                    writer.close().unwrap();
                    if rotate {
                        let replacement = open_for_runtime_unlocked(&retry_context).unwrap();
                        her_memory::rotate_incarnation(&replacement).unwrap();
                    }
                    if cancel {
                        retry_stop.store(true, Ordering::Release);
                    }
                })));
            });

            let result = run_migration_once(&context, &stop, None);
            let did_retry = AFTER_MIGRATION_SQL_BUSY_HOOK.with(|slot| slot.take().is_none());
            drop(blocker.borrow_mut().take());
            assert!(did_retry, "resumable migration did not retry SQLite busy: {result:?}");
            let (_, status) = migration_status(&context).unwrap();
            assert_eq!(status.backup_path, prior.backup_path);
            match &action {
                OnBusy::Resume => assert!(result.unwrap().complete),
                OnBusy::Cancel => assert_eq!(result.unwrap(), prior),
                OnBusy::Replace => assert_eq!(result.unwrap_err(), MIGRATION_INCARNATION_CHANGED),
            }
            if !matches!(action, OnBusy::Resume) {
                assert_eq!(status, prior);
            }
            let read = open_existing_reader(&context).unwrap();
            let cards: i64 = read.query_row("SELECT count(*) FROM impression_cards", [], |row| row.get(0)).unwrap();
            assert_eq!(cards, 1);
            let archives = std::fs::read_dir(context.runtime_root().join("backups/memory"))
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "zip"))
                .count();
            assert_eq!(archives, 1);
        }
    }

    #[test]
    fn r6_cleanup_invalid_credentials_preserve_untagged_empty_v1_and_source() {
        let (_fixture, context) = restored_v1_store();
        let source = serde_json::json!({"conversations":{"group:101":{"memberImpressions":{
            "1001":{"traits":["violet"]}
        }}}});
        context
            .write_atomic(
                RuntimeArea::Data,
                "social-v2.json",
                source.to_string().as_bytes(),
            )
            .unwrap();
        let credentials = context.data_dir().join("console-token");
        std::fs::create_dir(&credentials).unwrap();
        let path = db_path_for_runtime(&context).unwrap();
        let before = std::fs::read(&path).unwrap();
        let inventory = database_inventory(context.data_dir());
        let stop = std::sync::atomic::AtomicBool::new(false);
        assert!(run_migration_once(&context, &stop, None).is_err());
        assert!(
            before == std::fs::read(&path).unwrap(),
            "invalid credentials caused a v1 upgrade before import"
        );
        assert_eq!(database_inventory(context.data_dir()), inventory);
        assert_eq!(context.read_social_state().unwrap(), source);

        std::fs::remove_dir(&credentials).unwrap();
        std::fs::write(&credentials, b"synthetic-ready").unwrap();
        let status = run_migration_once(&context, &stop, None).unwrap();
        assert!(status.complete && status.backup_path.is_none());
        run_migration_once(&context, &stop, None).unwrap();
        let reader = open_read_only_at_root(context.runtime_root())
            .unwrap()
            .unwrap();
        let count: i64 = reader.query_row(
            "SELECT count(*) FROM memory WHERE kind='impression' AND owner_id='group:101' AND subject='1001'",
            [], |row| row.get(0),
        ).unwrap();
        assert_eq!(count, 1);
        assert_eq!(
            context.read_social_state().unwrap()["conversations"]["group:101"]["memberImpressions"],
            serde_json::json!({})
        );
    }

    #[test]
    fn r6_cleanup_manual_activation_does_not_adopt_an_unrecognized_store() {
        let (_fixture, context) = isolated_fixture();
        let writer = open_for_runtime(&context).unwrap();
        writer
            .execute_batch(
                "CREATE TABLE unrelated(value TEXT); INSERT INTO unrelated VALUES('fixture');",
            )
            .unwrap();
        writer.close().unwrap();
        let path = db_path_for_runtime(&context).unwrap();
        let before = std::fs::read(&path).unwrap();
        let inventory = database_inventory(context.data_dir());
        let stop = std::sync::atomic::AtomicBool::new(false);
        let status = run_migration_once(&context, &stop, None).unwrap();
        assert!(
            before == std::fs::read(&path).unwrap(),
            "migration initialized an unrelated database"
        );
        assert_eq!(database_inventory(context.data_dir()), inventory);
        assert_eq!(status, default_migration_status());
    }

    #[test]
    fn r6_restore_identical_untagged_replacement_needs_a_fresh_migration() {
        for populated in [false, true] {
            let (root, context) = restored_v1_store();
            if populated {
                open_for_runtime(&context)
                    .unwrap()
                    .execute(
                        "INSERT INTO memory(owner_type,owner_id,scope,kind,content,source,created_at)
                         VALUES('session','group:77','group','fact','violet','fixture',1)",
                        [],
                    )
                    .unwrap();
            }
            let path = db_path_for_runtime(&context).unwrap();
            let before = std::fs::read(&path).unwrap();
            let inventory = database_inventory(context.data_dir());
            let replacement = root.0.join("identical.db");
            std::fs::copy(&path, &replacement).unwrap();
            let target = path.clone();
            AFTER_MIGRATION_PRECHECK_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move || {
                    std::fs::rename(&replacement, &target).unwrap();
                }));
            });
            let stop = std::sync::atomic::AtomicBool::new(false);
            let result = run_migration_once(&context, &stop, None);
            assert!(
                before == std::fs::read(&path).unwrap(),
                "obsolete migration initialized a byte-identical replacement"
            );
            assert_eq!(result.unwrap_err(), MIGRATION_INCARNATION_CHANGED);
            assert_eq!(database_inventory(context.data_dir()), inventory);
            let reader = open_existing_reader(&context).unwrap();
            assert_eq!(read_db_incarnation_readonly(&reader).unwrap(), None);
            drop(reader);

            let fresh = run_migration_once(&context, &stop, None).unwrap();
            assert!(fresh.complete);
            assert_eq!(fresh.backup_path.is_some(), populated);
        }
    }

    #[test]
    fn r6_cleanup_manual_activation_preserves_empty_v1_migration() {
        let (_fixture, context) = restored_v1_store();
        let stop = std::sync::atomic::AtomicBool::new(false);
        let completed = run_migration_once(&context, &stop, None).unwrap();
        assert!(completed.complete && completed.backup_path.is_none());
        let reader = open_read_only_at_root(context.runtime_root())
            .unwrap()
            .unwrap();
        assert_eq!(
            reader
                .query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            her_memory::SCHEMA_VERSION
        );
        assert!(read_db_incarnation_readonly(&reader).unwrap().is_some());
    }

    #[test]
    fn migration_status_preserves_an_idle_wal_store() {
        let (_root, context) = restored_v1_store();
        let path = db_path_for_runtime(&context).unwrap();
        let before = std::fs::read(&path).unwrap();
        let names = database_inventory(context.data_dir());
        assert!(migration_status(&context).unwrap().0);
        assert!(before == std::fs::read(&path).unwrap());
        assert_eq!(
            names,
            database_inventory(context.data_dir()),
            "read-only migration status created WAL sidecars"
        );
    }

    #[test]
    fn explicit_search_preserves_the_admitted_legacy_backup_source() {
        let (_root, context) = restored_v1_store();
        let key = "group:77";
        let token = "fixture-legacy-search-token";
        let config = serde_json::json!({
            "consoleToken": "fixture-legacy-search-console-token",
            "ownerQQ": 78,
            "allow": {"groups": [77, 79], "private": [78]},
            "memory": {"enabled": true},
        });
        context
            .write_atomic(RuntimeArea::Config, "config.json", config.to_string().as_bytes())
            .unwrap();
        let social = serde_json::json!({"conversations": {(key): {"agentToken": token}}});
        context
            .write_atomic(RuntimeArea::Data, "social-v2.json", social.to_string().as_bytes())
            .unwrap();

        let path = db_path_for_runtime(&context).unwrap();
        let seed = open_for_runtime(&context).unwrap();
        seed.execute_batch(
            "INSERT INTO memory(id, owner_type, owner_id, scope, kind, content, source, created_at)
             VALUES (1,'session','group:79','group','fact','shared orchard','manual',1),
                    (2,'session','private:78','private','fact','private orchard','manual',1);
             INSERT INTO memory_fts(rowid,seg) VALUES (1,'shared orchard'),(2,'private orchard');
             INSERT INTO memory_acl(reader_type,reader_id,read_type,read_id,level,created_at)
             VALUES ('session','group:77','session','group:79','read',1),
                    ('session','group:77','*','*','read',2);
             PRAGMA journal_mode=DELETE;",
        )
        .unwrap();
        seed.close().unwrap();
        let fingerprint = db_file_fingerprint_at(&path).unwrap();
        let search = move |ctx: &RuntimeContext| {
            let request = serde_json::json!({"key":key,"query":"orchard"});
            let (status, response) =
                crate::console::agent_request(ctx, "POST", "/api/memory/search", Some(&request), token);
            assert_eq!(status, 200, "search failed: {response}");
            assert_eq!(response["count"], 1, "{response}");
            assert_eq!(response["memories"][0]["id"], 1);
        };

        let probe = context.clone();
        let legacy_path = path.clone();
        AFTER_MIGRATION_PRECHECK_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                search(&probe);
                check_read_only_lookups(&probe, key, token, 1);
                assert_eq!(
                    db_file_fingerprint_at(&legacy_path).unwrap(),
                    fingerprint,
                    "authenticated search changed the admitted v1 database before backup"
                );
            }));
        });
        let stop = std::sync::atomic::AtomicBool::new(false);
        let status = run_migration_once(&context, &stop, None).unwrap();
        assert!(status.complete);
        let archive_path = PathBuf::from(status.backup_path.unwrap());
        crate::backup::verify_archive_for_restore(&archive_path, false).unwrap();
        let mut archive = zip::ZipArchive::new(std::fs::File::open(archive_path).unwrap()).unwrap();
        let restored = context.data_dir().join("fixture-verified-memory.db");
        {
            let mut snapshot = archive.by_name("memory.db").unwrap();
            let mut file = std::fs::File::create_new(&restored).unwrap();
            std::io::copy(&mut snapshot, &mut file).unwrap();
        }
        let backup = Connection::open_with_flags(restored, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        assert_eq!(
            backup.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0)).unwrap(),
            1,
        );
        assert_eq!(
            backup.query_row("SELECT COUNT(*) FROM memory WHERE hits=0 AND last_used_at IS NULL",
                [], |row| row.get::<_, i64>(0)).unwrap(),
            2,
        );
        assert_eq!(
            backup.query_row("SELECT COUNT(*) FROM memory_acl WHERE reader_id='group:77'
                AND ((read_type='session' AND read_id='group:79') OR (read_type='*' AND read_id='*'))",
                [], |row| row.get::<_, i64>(0)).unwrap(),
            2,
        );

        search(&context);
        let migrated = open_existing_reader(&context).unwrap();
        assert_eq!(
            migrated.query_row("SELECT hits FROM memory WHERE id=1", [], |row| row.get::<_, i64>(0)).unwrap(),
            1,
            "ordinary search must count the hit after migration"
        );
    }

    #[test]
    fn migration_releases_restore_after_preflight_before_backing_up() {
        let (_root, context) = restored_v1_store();
        open_for_runtime(&context)
            .unwrap()
            .execute(
                "INSERT INTO memory(owner_type,owner_id,scope,kind,content,source,created_at)
             VALUES('session','group:77','group','fact','茶杯','fixture',1)",
                [],
            )
            .unwrap();
        let probe = context.clone();
        AFTER_MIGRATION_PRECHECK_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                let guard = probe.open_locked_file(RuntimeArea::Data, "locks/restore-writers.lock");
                assert!(
                    guard.is_ok(),
                    "migration held the restore gate beyond preflight"
                );
            }));
        });
        let status =
            run_migration_once(&context, &std::sync::atomic::AtomicBool::new(false), None).unwrap();
        assert!(status.complete && status.backup_path.is_some());
    }

    #[test]
    fn migration_never_reads_or_initializes_an_unexpected_legacy_import_target() {
        let (_root, context) = isolated_fixture();
        let (_replacement_root, other) = restored_v1_store();
        let source = serde_json::json!({"conversations": {
            "group:77": {"memberImpressions": {"45": {"traits": ["tea"]}}}
        }});
        context
            .write_atomic(
                RuntimeArea::Data,
                "social-v2.json",
                source.to_string().as_bytes(),
            )
            .unwrap();
        let path = db_path_for_runtime(&context).unwrap();
        let replacement = db_path_for_runtime(&other).unwrap();
        let target = path.clone();
        let copy = replacement.clone();
        AFTER_MIGRATION_PRECHECK_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                std::fs::copy(&copy, &target).unwrap();
            }));
        });
        let result = run_migration_once(&context, &std::sync::atomic::AtomicBool::new(false), None);
        assert_eq!(result.unwrap_err(), MIGRATION_INCARNATION_CHANGED);
        assert_eq!(context.read_social_state().unwrap(), source);
        assert!(std::fs::read(&path).unwrap() == std::fs::read(&replacement).unwrap());
        assert!(
            !path.with_file_name("memory.db-wal").exists()
                && !path.with_file_name("memory.db-shm").exists(),
            "legacy import opened the replacement WAL before checking initial absence"
        );
    }

    #[test]
    fn w2_rotate_incarnation_refuses_a_busy_writer_without_waiting() {
        let (_root, context) = restored_v1_store();
        let writer = open_for_runtime(&context).unwrap();
        writer.pragma_update(None, "journal_mode", "WAL").unwrap();
        let previous = her_memory::db_incarnation(&writer).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let gate = context
            .open_locked_file(
                crate::runtime::RuntimeArea::Data,
                "locks/restore-writers.lock",
            )
            .unwrap();
        let start = std::time::Instant::now();
        let refused = rotate_incarnation_on_restore(&context);
        let elapsed = start.elapsed();
        writer.execute_batch("ROLLBACK").unwrap();
        assert!(refused.is_err());
        assert!(
            elapsed < std::time::Duration::from_secs(1),
            "waited under restore exclusion for {elapsed:?}"
        );
        assert_eq!(
            read_db_incarnation_readonly(&writer).unwrap(),
            Some(previous.clone())
        );
        rotate_incarnation_on_restore(&context).unwrap();
        assert_ne!(
            read_db_incarnation_readonly(&writer).unwrap(),
            Some(previous)
        );
        drop(gate);
    }

    #[test]
    fn w2_rotate_incarnation_preserves_untagged_legacy_store() {
        let (_root, context) = restored_v1_store();
        let archived = db_file_fingerprint_readonly(&context).unwrap();
        rotate_incarnation_on_restore(&context).unwrap();
        assert_eq!(db_file_fingerprint_readonly(&context).unwrap(), archived);
    }

    #[test]
    fn w2_rotate_incarnation_invalidates_old_jobs_on_tagged_legacy_store() {
        let (_root, context) = restored_v1_store();
        let old = her_memory::db_incarnation(&open_for_runtime(&context).unwrap()).unwrap();
        rotate_incarnation_on_restore(&context).unwrap();
        let restored = open_read_only_for_runtime(&context).unwrap();
        let new = read_db_incarnation_readonly(&restored).unwrap().unwrap();
        assert_ne!(new, old);
        assert!(!verify_batch_incarnation_readonly(&context, &old).unwrap());
    }

    #[test]
    fn w2_rotate_incarnation_rejects_unreadable_identity_without_repair() {
        let (_root, context) = restored_v1_store();
        open_for_runtime(&context)
            .unwrap()
            .execute_batch(
                "CREATE TABLE memory_runtime_meta(id INTEGER PRIMARY KEY, incarnation TEXT NOT NULL);
                 INSERT INTO memory_runtime_meta VALUES (1, X'00');",
            )
            .unwrap();
        let archived = db_file_fingerprint_readonly(&context).unwrap();
        assert!(rotate_incarnation_on_restore(&context).is_err());
        assert_eq!(db_file_fingerprint_readonly(&context).unwrap(), archived);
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
    fn r6_migration_busy_recheck_is_not_another_successful_completion() {
        use std::sync::atomic::AtomicBool;
        use std::time::{Duration, Instant};

        let (_root, context) = isolated_fixture();
        let store = open_store(&context, &Value::Null).unwrap();
        store
            .for_reader("private:77")
            .write_message(
                VerifiedMessage {
                    id: "recheck",
                    text: "pending derived record",
                    author_id: "77",
                    position: (1, 1),
                },
                None,
            )
            .unwrap()
            .unwrap();
        drop(store);
        let stop = AtomicBool::new(false);
        let original = run_migration_once(&context, &stop, None).unwrap();
        assert!(original.complete);
        let _fixture =
            install_fixture_embeddings(&context, |texts| Some(vec![vec![1.0; 384]; texts.len()]));
        let model = dense_model_for_wake(&context).unwrap();
        let resources = model_resources(&context);
        // A pending live query retains its demand guard until the caller collects the result.
        let deadline = Instant::now() + Duration::from_secs(10);
        let query = model
            .try_start_query(resources.clone(), "live".into(), deadline)
            .unwrap();
        let store = open_store(&context, &Value::Null).unwrap();
        let library = store
            .migrator()
            .unwrap()
            .with_model_resources(resources)
            .with_dense_model(Some(&model))
            .run_until_stopped(&stop);
        drop(store);
        let bridge = run_migration_once(&context, &stop, None);
        query.recv_before(deadline).unwrap();
        drop(query);
        assert_eq!(migration_status(&context).unwrap().1, original);
        assert!(
            library.as_ref().is_err_and(
                |error| error.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy)
            ) && bridge
                .as_ref()
                .is_err_and(|error| error.contains("embedding worker is busy")),
            "recheck lost contention: library ok={}, bridge ok={}",
            library.is_ok(),
            bridge.is_ok()
        );
        assert!(run_migration_once(&context, &stop, None).unwrap().complete);
        let db = open_read_only_at_root(context.runtime_root())
            .unwrap()
            .unwrap();
        let cached: i64 = db
            .query_row("SELECT count(*) FROM memory_embedding_cache", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(
            cached, 1,
            "a later explicit activation must be able to catch up"
        );
    }

    fn cancel_before_embedding_publication(unavailable: bool) {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let (_root, context) = isolated_fixture();
        let store = open_store(&context, &Value::Null).unwrap();
        store
            .for_reader("private:77")
            .write_message(
                VerifiedMessage {
                    id: "cancel-publication",
                    text: "an unfinished embedding",
                    author_id: "77",
                    position: (1, 1),
                },
                None,
            )
            .unwrap()
            .unwrap();
        drop(store);

        let stop = Arc::new(AtomicBool::new(false));
        let signal = Arc::clone(&stop);
        let model = if unavailable {
            install_fixture_embedding_loader(&context, move || {
                signal.store(true, Ordering::Release);
                None
            })
        } else {
            install_fixture_embeddings(&context, move |texts| {
                signal.store(true, Ordering::Release);
                Some(vec![vec![1.0; 384]; texts.len()])
            })
        };
        let pending = run_migration_once(&context, &stop, Some(2)).unwrap();
        assert_eq!(
            pending.provenance.status,
            her_memory::migrate::STATUS_COMPLETED
        );
        assert_eq!(
            pending.embeddings.status,
            her_memory::migrate::STATUS_PENDING
        );
        let stopped = run_migration_once(&context, &stop, None).unwrap();
        assert!(
            stop.load(Ordering::Acquire),
            "the loader or final encoding must have run"
        );
        drop(model);
        let vectors = || {
            open_read_only_at_root(context.runtime_root())
                .unwrap()
                .unwrap()
                .query_row("SELECT count(*) FROM memory_embedding_cache", [], |r| {
                    r.get::<_, i64>(0)
                })
                .unwrap()
        };
        assert_eq!(vectors(), 0, "cancelled migration published a late vector");
        assert!(
            stopped == pending,
            "cancelled migration advanced its embedding receipt"
        );
        assert!(migration_status(&context).unwrap().1 == pending);

        let _fresh =
            install_fixture_embeddings(&context, |texts| Some(vec![vec![1.0; 384]; texts.len()]));
        let resumed = run_migration_once(&context, &AtomicBool::new(false), None).unwrap();
        assert!(resumed.complete && resumed.backup_path == pending.backup_path);
        assert_eq!(
            vectors(),
            1,
            "a fresh run must retain the cancelled batch's eligibility"
        );
    }

    #[test]
    fn migration_cancelled_during_final_encoding_does_not_publish() {
        cancel_before_embedding_publication(false);
    }

    #[test]
    fn migration_cancelled_during_model_load_does_not_mark_unavailable() {
        cancel_before_embedding_publication(true);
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
        let inventory = std::sync::Arc::new(std::sync::OnceLock::new());
        let replaced = std::sync::Arc::clone(&inventory);
        let swapped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let swapped_flag = std::sync::Arc::clone(&swapped);
        let _probe = install_fixture_embeddings(
            &context,
            Box::new(move |texts: &[String]| {
                if !swapped_flag.swap(true, std::sync::atomic::Ordering::AcqRel) {
                    for side in ["memory.db-wal", "memory.db-shm"] {
                        let p = db_clone.with_file_name(side);
                        let _ = std::fs::remove_file(&p);
                    }
                    std::fs::copy(&rep_clone, &db_clone).unwrap();
                    replaced
                        .set(database_inventory(db_clone.parent().unwrap()))
                        .unwrap();
                }
                Some(vec![vec![1.0; 384]; texts.len()])
            }),
        );

        // First mark provenance/migration up to embeddings so select_embedding_batch yields a batch
        // and triggers the Phase 2 swap hook.
        let stop = std::sync::atomic::AtomicBool::new(false);
        let err = run_migration_once(&context, &stop, None).unwrap_err();
        assert!(
            err.contains("incarnation changed"),
            "replaced DB must fail with incarnation change error, got: {err}"
        );
        assert!(swapped.load(std::sync::atomic::Ordering::Acquire));
        assert!(std::fs::read(&db_path).unwrap() == std::fs::read(&replacement).unwrap());
        assert_eq!(
            inventory.get().unwrap(),
            &database_inventory(context.data_dir()),
            "obsolete migration created WAL sidecars on a replacement during inference"
        );

        let ro = open_read_only_at_root(context.runtime_root())
            .unwrap()
            .unwrap();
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

    #[test]
    fn r5_05_untagged_legacy_db_replacement_before_init_aborts_without_mutating_replacement() {
        let (root, context) = isolated_fixture();
        let db_path = context.data_dir().join("memory.db");
        {
            let orig_conn = Connection::open(&db_path).unwrap();
            orig_conn
                .execute_batch(include_str!("../../her-memory/spec/memory-schema.sql"))
                .unwrap();
            orig_conn
                .execute(
                    "INSERT INTO memory(owner_type,owner_id,scope,kind,content,source,created_at,last_used_at)
                     VALUES('session','private:7003','private','fact','原始未标注旧库条目','legacy',1,1)",
                    [],
                )
                .unwrap();
        }

        let replacement = root.0.join("replacement-untagged.db");
        {
            let rep_conn = Connection::open(&replacement).unwrap();
            rep_conn
                .execute_batch(include_str!("../../her-memory/spec/memory-schema.sql"))
                .unwrap();
            rep_conn
                .execute(
                    "INSERT INTO memory(owner_type,owner_id,scope,kind,content,source,created_at,last_used_at)
                     VALUES('session','private:7003','private','fact','替换后的另一份未标注旧库','legacy',2,2)",
                    [],
                )
                .unwrap();
        }

        let db_clone = db_path.clone();
        let rep_clone = replacement.clone();
        let inventory = std::sync::Arc::new(std::sync::OnceLock::new());
        let replaced = std::sync::Arc::clone(&inventory);
        AFTER_MIGRATION_PRECHECK_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                for side in ["memory.db-wal", "memory.db-shm"] {
                    let _ = std::fs::remove_file(db_clone.with_file_name(side));
                }
                std::fs::copy(&rep_clone, &db_clone).unwrap();
                replaced
                    .set(database_inventory(db_clone.parent().unwrap()))
                    .unwrap();
            }));
        });

        let stop = std::sync::atomic::AtomicBool::new(false);
        let err = run_migration_once(&context, &stop, None).expect_err(
            "replacing an untagged legacy DB before first initialization must abort the obsolete migration job",
        );
        assert!(
            err.contains("incarnation changed") || err.contains("identity"),
            "unexpected error for untagged DB replacement: {err}"
        );

        assert!(std::fs::read(&db_path).unwrap() == std::fs::read(&replacement).unwrap());
        assert_eq!(
            inventory.get().unwrap(),
            &database_inventory(context.data_dir()),
            "obsolete preflight created WAL sidecars on an untagged replacement"
        );
        let ro = open_read_only_at_root(context.runtime_root())
            .unwrap()
            .unwrap();
        let has_meta: bool = ro
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='memory_runtime_meta')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let has_mig: bool = ro
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='memory_migration_state')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let content: String = ro
            .query_row("SELECT content FROM memory LIMIT 1", [], |r| r.get(0))
            .unwrap();
        drop(ro);
        assert!(
            !has_meta && !has_mig,
            "obsolete migration job must not initialize or mutate replacement legacy DB (has_meta={has_meta}, has_mig={has_mig})"
        );
        assert_eq!(content, "替换后的另一份未标注旧库");

        // Fresh subsequent migration job starts its own preflight and succeeds cleanly on the replacement legacy DB.
        let status = run_migration_once(&context, &stop, None).unwrap();
        assert!(status.complete, "fresh migration on legacy DB must succeed: {status:?}");
        assert!(status.backup_path.is_some());
    }
}
