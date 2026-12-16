//! Local semantic recall. The vector cache is derived from the authoritative memory rows.
use std::{
    collections::HashMap,
    panic::{catch_unwind, AssertUnwindSafe},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc, Arc, Condvar, LazyLock, Mutex, OnceLock, PoisonError,
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

use fastembed::{OutputKey, TextEmbedding};
use rusqlite::{ffi, Connection, ToSql, Transaction, TransactionBehavior};

use super::{atomic, hit_from_row, read_row, visibility_filter, DenseCandidate, Reader};

#[cfg(test)]
#[path = "calibration.rs"]
mod calibration;
mod spec;
#[cfg(test)]
mod tests;
pub use spec::{DenseModelSpec, MULTILINGUAL_E5_SMALL};

const BACKFILL_BATCH: usize = 16;

pub(super) const CACHE_SCHEMA_V4: &str = "
    CREATE TABLE IF NOT EXISTS memory_embedding_cache (
        memory_id INTEGER PRIMARY KEY,
        model BLOB NOT NULL,
        embedding BLOB NOT NULL
    );
    CREATE TRIGGER IF NOT EXISTS memory_embedding_delete AFTER DELETE ON memory BEGIN
        DELETE FROM memory_embedding_cache WHERE memory_id = OLD.id;
    END;
    CREATE TRIGGER IF NOT EXISTS memory_embedding_update
        AFTER UPDATE OF id, subject, content, archived ON memory BEGIN
        DELETE FROM memory_embedding_cache WHERE memory_id = OLD.id;
    END;";

pub type EmbeddingFn = Box<dyn FnMut(&[String]) -> Option<Vec<Vec<f32>>> + Send>;
type LoadModel = dyn Fn(&DenseModelSpec, &dyn ModelResources) -> Option<LocalModel> + Send + Sync;

#[derive(Clone, PartialEq, Eq)]
pub struct FileStamp {
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub created: Option<SystemTime>,
}

impl FileStamp {
    pub fn from_metadata(metadata: &std::fs::Metadata) -> Self {
        Self {
            size: metadata.len(),
            modified: metadata.modified().ok(),
            created: metadata.created().ok(),
        }
    }
}

/// Host-provided access to the local embedding model directory.
pub trait ModelResources: Send + Sync {
    fn resources_dir(&self) -> &Path;
    fn read_model_file(&self, relative: &str) -> Option<Vec<u8>>;
    fn model_file_stamp(&self, relative: &str) -> Option<FileStamp>;
}

#[derive(Clone)]
pub struct DenseModel {
    pub(crate) spec: DenseModelSpec,
    runner: Arc<ModelRunner>,
}

/// Reason a dense query or model dispatch could not complete within the Wake contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DenseUnavailableReason {
    Busy,
    DeadlineExceeded,
    Unavailable,
}

/// Outcome of encoding a batch of memories outside the restore gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchEncodeResult {
    Encoded {
        fingerprint: [u8; 32],
        vectors: Vec<Vec<u8>>,
    },
    DeferredBusy,
    Unavailable,
}

type QueryEmbedReply = (u64, Option<([u8; 32], Vec<u8>)>);

/// Pending single-query embedding computation dispatched to the bounded dense worker.
pub struct PendingQueryEmbed {
    req_id: u64,
    rx: mpsc::Receiver<QueryEmbedReply>,
    latest_req_id: Arc<AtomicU64>,
    _demand: LiveDemandGuard,
}

impl PendingQueryEmbed {
    /// Waits for the single-query embedding until `deadline` without holding any store or restore
    /// lock. Expired or superseded answers are discarded; the worker retains its admission permit
    /// until the native inference call actually finishes.
    pub fn recv_before(
        &self,
        deadline: Instant,
    ) -> Result<([u8; 32], Vec<u8>), DenseUnavailableReason> {
        let Some((req_id, payload)) = receive_before(&self.rx, deadline) else {
            return Err(DenseUnavailableReason::DeadlineExceeded);
        };
        if req_id != self.req_id || self.latest_req_id.load(Ordering::Acquire) != self.req_id {
            return Err(DenseUnavailableReason::DeadlineExceeded);
        }
        payload.ok_or(DenseUnavailableReason::Unavailable)
    }
}

impl DenseModel {
    /// Select a model on the same single-worker inference runner.
    pub fn with_spec(&self, spec: DenseModelSpec) -> Self {
        Self {
            spec,
            runner: Arc::clone(&self.runner),
        }
    }

    pub fn shared() -> &'static Self {
        static SHARED: LazyLock<DenseModel> = LazyLock::new(|| DenseModel {
            spec: MULTILINGUAL_E5_SMALL,
            runner: Arc::new(ModelRunner::new(LocalModel::load)),
        });
        &SHARED
    }

    pub fn with_loader(
        load: impl Fn(&Path) -> Option<EmbeddingFn> + Send + Sync + 'static,
    ) -> Self {
        Self {
            spec: MULTILINGUAL_E5_SMALL,
            runner: Arc::new(ModelRunner::new(move |spec, resources| {
                Some(LocalModel {
                    fingerprint: spec.fingerprint(),
                    embed: load(resources.resources_dir())?,
                })
            })),
        }
    }

    /// Access the selected embedding model specification.
    pub fn spec(&self) -> &DenseModelSpec {
        &self.spec
    }

    /// Returns true while the single bounded worker holds an active inference or load permit.
    pub fn is_busy(&self) -> bool {
        self.runner.busy.load(Ordering::Acquire)
    }

    /// Non-blocking single-query admission for the 250 ms Wake path. Never runs backfill on the
    /// Wake return path and never spawns a thread per timeout.
    pub fn try_start_query(
        &self,
        resources: Arc<dyn ModelResources>,
        query: String,
        deadline: Instant,
    ) -> Result<PendingQueryEmbed, DenseUnavailableReason> {
        self.runner
            .try_start_query(self.spec.clone(), resources, query, deadline)
    }

    /// Interruptible batch encoding for background migration, strictly outside SQLite and restore
    /// locks. Defers promptly without marking unavailable when live queries demand the worker.
    pub fn encode_batch_interruptible(
        &self,
        resources: &dyn ModelResources,
        texts: &[String],
        stop: &AtomicBool,
    ) -> BatchEncodeResult {
        if stop.load(Ordering::Acquire) || self.runner.take_live_demand() {
            return BatchEncodeResult::DeferredBusy;
        }
        let Some(_permit) = self.runner.try_acquire_permit() else {
            return BatchEncodeResult::DeferredBusy;
        };
        let mut state = self
            .runner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(model) = state.model(&self.spec, resources, &*self.runner.load) else {
            return BatchEncodeResult::Unavailable;
        };
        let fingerprint = model.fingerprint;
        let mut vectors = Vec::with_capacity(texts.len());
        for text in texts {
            if stop.load(Ordering::Acquire) || self.runner.take_live_demand() {
                return BatchEncodeResult::DeferredBusy;
            }
            vectors
                .push(encode_one(&self.spec, &mut model.embed, text.clone()).unwrap_or_default());
        }
        BatchEncodeResult::Encoded {
            fingerprint,
            vectors,
        }
    }

    /// Encode a batch of texts outside any SQLite transaction for background migration or tests.
    /// Returns `None` if the local ONNX runtime or model weights are unavailable (or busy).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn encode_batch(
        &self,
        resources: &dyn ModelResources,
        texts: &[String],
    ) -> Option<([u8; 32], Vec<Vec<u8>>)> {
        let deadline = Instant::now() + Duration::from_millis(500);
        let _permit = loop {
            if let Some(permit) = self.runner.try_acquire_permit() {
                break permit;
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(10));
        };
        let mut state = self
            .runner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let model = state.model(&self.spec, resources, &*self.runner.load)?;
        let fingerprint = model.fingerprint;
        let mut vectors = Vec::with_capacity(texts.len());
        for text in texts {
            vectors
                .push(encode_one(&self.spec, &mut model.embed, text.clone()).unwrap_or_default());
        }
        Some((fingerprint, vectors))
    }
}

pub struct SemanticQuery<'a> {
    pub query: &'a str,
    pub resources: Arc<dyn ModelResources>,
    pub model: Option<&'a DenseModel>,
}

struct LocalModel {
    fingerprint: [u8; 32],
    embed: EmbeddingFn,
}

impl LocalModel {
    fn load(spec: &DenseModelSpec, resources: &dyn ModelResources) -> Option<Self> {
        // ort otherwise falls back to a DLL name resolved through the Windows search path.
        #[cfg(windows)]
        if !std::env::var("ORT_DYLIB_PATH")
            .is_ok_and(|path| std::path::Path::new(&path).is_absolute())
        {
            return None;
        }

        let model = spec.verified_model(resources)?;
        let mut encoder = TextEmbedding::try_new_from_user_defined(model, spec.options()).ok()?;
        let pooling = spec.pooling.clone();
        Some(Self {
            fingerprint: spec.fingerprint(),
            embed: Box::new(move |texts| {
                // Independent one-text inference keeps dynamic INT8 scales independent of neighbors.
                let [text] = texts else { return None };
                let output = encoder
                    .transform(std::slice::from_ref(text), None)
                    .ok()?
                    .into_raw();
                let [batch] = output.as_slice() else {
                    return None;
                };
                let pooled = batch
                    .select_and_pool_output(&&OutputKey::OnlyOne, Some(pooling.clone()))
                    .ok()?;
                (pooled.nrows() == 1).then(|| vec![pooled.row(0).to_vec()])
            }),
        })
    }
}

type ModelFiles = (Option<FileStamp>, [Option<FileStamp>; 5]);

fn model_files(spec: &DenseModelSpec, resources: &dyn ModelResources) -> ModelFiles {
    (
        resources.model_file_stamp(&spec.path("revision")),
        spec.artifacts
            .map(|(file, _)| resources.model_file_stamp(&spec.path(file))),
    )
}

fn guarded<T>(attempt: impl FnOnce() -> Option<T>) -> Option<T> {
    catch_unwind(AssertUnwindSafe(attempt)).ok().flatten()
}

#[derive(PartialEq, Eq, Hash)]
struct ModelKey {
    path: PathBuf,
    fingerprint: [u8; 32],
    threads: usize,
}

#[derive(Default)]
struct ModelState {
    active: Option<(ModelKey, ModelFiles, LocalModel)>,
    failed: HashMap<ModelKey, ModelFiles>,
}

impl ModelState {
    fn model(
        &mut self,
        spec: &DenseModelSpec,
        resources: &dyn ModelResources,
        load: &LoadModel,
    ) -> Option<&mut LocalModel> {
        let path = resources.resources_dir();
        let key = ModelKey {
            path: path.join(spec.directory),
            fingerprint: spec.fingerprint(),
            threads: spec.intra_threads,
        };
        let files = model_files(spec, resources);
        if self
            .active
            .as_ref()
            .is_some_and(|(loaded, stamps, _)| loaded == &key && stamps == &files)
        {
            return self.active.as_mut().map(|(_, _, model)| model);
        }
        if self.failed.get(&key) == Some(&files) {
            return None;
        }
        let Some(model) = guarded(|| load(spec, resources)) else {
            self.failed.insert(key, files);
            return None;
        };
        self.failed.remove(&key);
        let (_, _, model) = self.active.insert((key, files, model));
        Some(model)
    }
}

struct PermitGuard {
    busy: Arc<AtomicBool>,
}

impl Drop for PermitGuard {
    fn drop(&mut self) {
        self.busy.store(false, Ordering::Release);
    }
}

struct LiveDemandGuard {
    live_demand: Arc<AtomicUsize>,
}

impl Drop for LiveDemandGuard {
    fn drop(&mut self) {
        self.live_demand.fetch_sub(1, Ordering::Release);
    }
}

enum WorkerJob {
    QueryOnly {
        req_id: u64,
        spec: DenseModelSpec,
        resources: Arc<dyn ModelResources>,
        query: String,
        deadline: Instant,
        reply: mpsc::SyncSender<QueryEmbedReply>,
        _permit: PermitGuard,
    },
    QueryAndBackfill {
        spec: DenseModelSpec,
        resources: Arc<dyn ModelResources>,
        query: String,
        deadline: Instant,
        send_query: mpsc::SyncSender<([u8; 32], Vec<u8>)>,
        receive_rows: mpsc::Receiver<Vec<String>>,
        send_vector: mpsc::SyncSender<Vec<u8>>,
        _permit: PermitGuard,
    },
}

struct ModelRunner {
    // Admission permit stays true until the worker finishes; timeouts never free it early.
    busy: Arc<AtomicBool>,
    live_demand: Arc<AtomicUsize>,
    demand_latched: Arc<AtomicBool>,
    next_req_id: AtomicU64,
    latest_req_id: Arc<AtomicU64>,
    state: Arc<Mutex<ModelState>>,
    load: Arc<LoadModel>,
    worker: OnceLock<mpsc::SyncSender<WorkerJob>>,
}

struct Inference {
    query: mpsc::Receiver<([u8; 32], Vec<u8>)>,
    rows: mpsc::Sender<Vec<String>>,
    vectors: mpsc::Receiver<Vec<u8>>,
}

fn receive_before<T>(receiver: &mpsc::Receiver<T>, deadline: Instant) -> Option<T> {
    let remaining = deadline.checked_duration_since(Instant::now())?;
    receiver.recv_timeout(remaining).ok()
}

impl ModelRunner {
    fn new(
        load: impl Fn(&DenseModelSpec, &dyn ModelResources) -> Option<LocalModel>
            + Send
            + Sync
            + 'static,
    ) -> Self {
        Self {
            busy: Arc::new(AtomicBool::new(false)),
            live_demand: Arc::new(AtomicUsize::new(0)),
            demand_latched: Arc::new(AtomicBool::new(false)),
            next_req_id: AtomicU64::new(0),
            latest_req_id: Arc::new(AtomicU64::new(0)),
            state: Arc::new(Mutex::new(ModelState::default())),
            load: Arc::new(load),
            worker: OnceLock::new(),
        }
    }

    fn take_live_demand(&self) -> bool {
        let latched = self.demand_latched.swap(false, Ordering::AcqRel);
        latched || self.live_demand.load(Ordering::Acquire) > 0
    }

    fn try_acquire_permit(&self) -> Option<PermitGuard> {
        self.busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| PermitGuard {
                busy: Arc::clone(&self.busy),
            })
    }

    fn worker_tx(&self) -> Option<&mpsc::SyncSender<WorkerJob>> {
        if let Some(tx) = self.worker.get() {
            return Some(tx);
        }
        let (tx, rx) = mpsc::sync_channel::<WorkerJob>(1);
        let state = Arc::clone(&self.state);
        let load = Arc::clone(&self.load);
        let latest_req_id = Arc::clone(&self.latest_req_id);
        let handle = thread::Builder::new()
            .name("recall-dense-worker".into())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    match job {
                        WorkerJob::QueryOnly {
                            req_id,
                            spec,
                            resources,
                            query,
                            deadline,
                            reply,
                            _permit,
                        } => {
                            let res = (|| {
                                if Instant::now() >= deadline
                                    || latest_req_id.load(Ordering::Acquire) != req_id
                                {
                                    return None;
                                }
                                let mut guard =
                                    state.lock().unwrap_or_else(PoisonError::into_inner);
                                let model = guard.model(&spec, &*resources, &*load)?;
                                if Instant::now() >= deadline
                                    || latest_req_id.load(Ordering::Acquire) != req_id
                                {
                                    return None;
                                }
                                let qv = encode_query(&spec, &mut model.embed, &query)?;
                                Some((model.fingerprint, qv))
                            })();
                            let _ = reply.try_send((req_id, res));
                        }
                        WorkerJob::QueryAndBackfill {
                            spec,
                            resources,
                            query,
                            deadline,
                            send_query,
                            receive_rows,
                            send_vector,
                            _permit,
                        } => {
                            let _ = (|| {
                                let mut guard =
                                    state.lock().unwrap_or_else(PoisonError::into_inner);
                                let model = guard.model(&spec, &*resources, &*load)?;
                                if Instant::now() >= deadline {
                                    return None;
                                }
                                let query_vector = encode_query(&spec, &mut model.embed, &query)?;
                                send_query.send((model.fingerprint, query_vector)).ok()?;
                                for text in receive_before(&receive_rows, deadline)? {
                                    if Instant::now() >= deadline {
                                        break;
                                    }
                                    let vector = encode_one(&spec, &mut model.embed, text)
                                        .unwrap_or_default();
                                    if Instant::now() >= deadline
                                        || send_vector.send(vector).is_err()
                                    {
                                        break;
                                    }
                                }
                                Some(())
                            })();
                        }
                    }
                }
            })
            .ok()?;
        let _ = handle;
        let _ = self.worker.set(tx);
        self.worker.get()
    }

    fn try_start_query(
        &self,
        spec: DenseModelSpec,
        resources: Arc<dyn ModelResources>,
        query: String,
        deadline: Instant,
    ) -> Result<PendingQueryEmbed, DenseUnavailableReason> {
        self.live_demand.fetch_add(1, Ordering::AcqRel);
        self.demand_latched.store(true, Ordering::Release);
        let demand = LiveDemandGuard {
            live_demand: Arc::clone(&self.live_demand),
        };
        if Instant::now() >= deadline {
            return Err(DenseUnavailableReason::DeadlineExceeded);
        }
        let Some(permit) = self.try_acquire_permit() else {
            return Err(DenseUnavailableReason::Busy);
        };
        let Some(tx) = self.worker_tx() else {
            drop(permit);
            return Err(DenseUnavailableReason::Unavailable);
        };
        let req_id = self.next_req_id.fetch_add(1, Ordering::AcqRel) + 1;
        self.latest_req_id.store(req_id, Ordering::Release);
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if tx
            .try_send(WorkerJob::QueryOnly {
                req_id,
                spec,
                resources,
                query,
                deadline,
                reply: reply_tx,
                _permit: permit,
            })
            .is_err()
        {
            return Err(DenseUnavailableReason::Busy);
        }
        Ok(PendingQueryEmbed {
            req_id,
            rx: reply_rx,
            latest_req_id: Arc::clone(&self.latest_req_id),
            _demand: demand,
        })
    }

    fn start(
        &self,
        spec: DenseModelSpec,
        resources: Arc<dyn ModelResources>,
        query: String,
        deadline: Instant,
    ) -> Option<Inference> {
        let permit = self.try_acquire_permit()?;
        let tx = self.worker_tx()?;
        let (send_query, receive_query) = mpsc::sync_channel(1);
        let (send_rows, receive_rows) = mpsc::channel::<Vec<String>>();
        let (send_vector, receive_vector) = mpsc::sync_channel(BACKFILL_BATCH.max(1));
        tx.try_send(WorkerJob::QueryAndBackfill {
            spec,
            resources,
            query,
            deadline,
            send_query,
            receive_rows,
            send_vector,
            _permit: permit,
        })
        .ok()?;
        Some(Inference {
            query: receive_query,
            rows: send_rows,
            vectors: receive_vector,
        })
    }
}

/// An offline query vector carries the embedding contract that produced it.
pub struct DenseProbe {
    model: [u8; 32],
    vector: Vec<u8>,
}

impl DenseProbe {
    pub fn new(spec: &DenseModelSpec, vector: Vec<f32>) -> Option<Self> {
        Some(Self {
            model: spec.fingerprint(),
            vector: encode_vector(spec, vector)?,
        })
    }
}

impl Reader<'_> {
    /// Offline sweeps must scope both probe selection and ranked candidates to this reader.
    pub fn cached_probes(
        &self,
        spec: &DenseModelSpec,
        limit: usize,
    ) -> rusqlite::Result<Vec<DenseProbe>> {
        let tx = Transaction::new_unchecked(self.conn, TransactionBehavior::Deferred)?;
        // Older snapshots need to remain usable read-only, without migrating the source.
        if !tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='memory_embedding_cache')",
            [],
            |r| r.get::<_, bool>(0)
        )? {
            return Ok(Vec::new());
        }
        let (visibility, args) = scope(&tx, self)?;
        let sql = format!(
            "SELECT e.embedding FROM memory_embedding_cache e
             JOIN memory m ON m.id = e.memory_id
             WHERE e.model = ?1 AND length(e.embedding) = ?2 AND {visibility}
             ORDER BY m.id LIMIT {limit}"
        );
        let model = spec.fingerprint();
        let width = spec.vector_bytes();
        let mut refs: Vec<&dyn ToSql> = vec![&model, &width];
        refs.extend(args.iter().map(|arg| arg as &dyn ToSql));
        let mut stmt = tx.prepare(&sql)?;
        let mut probes = Vec::new();
        for row in stmt.query_map(refs.as_slice(), |r| r.get::<_, Vec<u8>>(0))? {
            let raw = row?
                .as_chunks::<4>()
                .0
                .iter()
                .map(|v| f32::from_ne_bytes(*v))
                .collect();
            if let Some(probe) = DenseProbe::new(spec, raw) {
                probes.push(probe);
            }
        }
        Ok(probes)
    }
}

/// Statement-level SQLite interrupt guard that enforces a wall-clock `deadline` via SQLite's
/// `InterruptHandle` and verifies final completion against `deadline` after joining its timer thread.
pub struct SqlDeadlineGuard {
    deadline: Instant,
    state: Arc<(Mutex<bool>, Condvar)>,
    timed_out: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<()>>,
}

impl SqlDeadlineGuard {
    /// Arm an interrupt timer against `conn` for `deadline`; returns `Err(...)` if already expired
    /// or if the watchdog thread cannot be spawned so callers fail closed.
    pub fn arm(conn: &Connection, deadline: Instant) -> Result<Self, &'static str> {
        if Instant::now() >= deadline {
            return Err("memory wake budget expired");
        }
        let state = Arc::new((Mutex::new(false), Condvar::new()));
        let timed_out = Arc::new(AtomicBool::new(false));
        let handle = conn.get_interrupt_handle();
        let state_bg = Arc::clone(&state);
        let timed_out_bg = Arc::clone(&timed_out);
        let join = thread::Builder::new()
            .name("memory-sql-deadline".into())
            .spawn(move || {
                let (lock, cvar) = &*state_bg;
                let mut done = lock.lock().unwrap_or_else(PoisonError::into_inner);
                while !*done {
                    let triggered = match deadline.checked_duration_since(Instant::now()) {
                        None => true,
                        Some(rem) => {
                            let (guard, wait_res) = cvar
                                .wait_timeout(done, rem)
                                .unwrap_or_else(PoisonError::into_inner);
                            done = guard;
                            !*done && wait_res.timed_out()
                        }
                    };
                    if triggered {
                        timed_out_bg.store(true, Ordering::Release);
                        while !*done {
                            handle.interrupt();
                            let (guard, _) = cvar
                                .wait_timeout(done, Duration::from_millis(1))
                                .unwrap_or_else(PoisonError::into_inner);
                            done = guard;
                        }
                        break;
                    }
                }
            })
            .map_err(|_| "sql deadline watchdog unavailable")?;
        Ok(Self {
            deadline,
            state,
            timed_out,
            join: Some(join),
        })
    }

    /// Disarm and join the interrupt watchdog thread first, then report `true` if the statement
    /// was interrupted or wall-clock time reached `deadline` at completion.
    pub fn finish(mut self) -> bool {
        self.stop_watchdog();
        self.timed_out.load(Ordering::Acquire) || Instant::now() >= self.deadline
    }

    fn stop_watchdog(&mut self) {
        let (lock, cvar) = &*self.state;
        {
            let mut done = lock.lock().unwrap_or_else(PoisonError::into_inner);
            *done = true;
            cvar.notify_all();
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

/// Run a single synchronous SQL closure under an active `SqlDeadlineGuard`, failing closed
/// with `Err("memory wake budget expired")` if the deadline expires before or during execution.
pub fn run_sql_within<T>(
    conn: &Connection,
    deadline: Instant,
    f: impl FnOnce() -> T,
) -> Result<T, &'static str> {
    if Instant::now() >= deadline {
        return Err("memory wake budget expired");
    }
    let guard = SqlDeadlineGuard::arm(conn, deadline)?;
    let out = f();
    if guard.finish() {
        return Err("memory wake budget expired");
    }
    Ok(out)
}

impl Drop for SqlDeadlineGuard {
    fn drop(&mut self) {
        self.stop_watchdog();
    }
}

/// Rank cached embedding vectors visible to `reader` within `ceiling` cosine distance, enforcing
/// an optional execution `deadline` via SQLite's interrupt handle so long scans fail back cleanly.
pub(super) fn rank_cached_vector_within(
    reader: &Reader<'_>,
    query_vector: &[u8],
    excluded: &str,
    limit: usize,
    model: &[u8],
    ceiling: f64,
    deadline: Option<Instant>,
) -> Result<Vec<DenseCandidate>, super::DenseFallbackReason> {
    if let Some(limit_at) = deadline {
        if Instant::now() >= limit_at {
            return Err(super::DenseFallbackReason::DeadlineExceeded);
        }
    }
    if !reader.conn.is_autocommit() {
        return Err(super::DenseFallbackReason::Unavailable);
    }
    register_sqlite_vec(reader.conn).map_err(|_| super::DenseFallbackReason::Unavailable)?;
    let guard = match deadline {
        Some(limit_at) => Some(
            SqlDeadlineGuard::arm(reader.conn, limit_at)
                .map_err(|_| super::DenseFallbackReason::DeadlineExceeded)?,
        ),
        None => None,
    };
    let res = rank_cached(reader, query_vector, excluded, limit, model, ceiling);
    let timed_out = guard.is_some_and(SqlDeadlineGuard::finish);
    if timed_out || deadline.is_some_and(|limit_at| Instant::now() >= limit_at) {
        return Err(super::DenseFallbackReason::DeadlineExceeded);
    }
    res.ok_or(super::DenseFallbackReason::Unavailable)
}

/// Rank cached embedding vectors visible to `reader` within `ceiling` cosine distance.
pub(super) fn rank_cached_vector(
    reader: &Reader<'_>,
    query_vector: &[u8],
    excluded: &str,
    limit: usize,
    model: &[u8],
    ceiling: f64,
) -> Option<Vec<DenseCandidate>> {
    rank_cached_vector_within(reader, query_vector, excluded, limit, model, ceiling, None).ok()
}

/// Rank cached embedding vectors using a precomputed `DenseProbe`.
pub(super) fn rank_cached_probe(
    reader: &Reader<'_>,
    probe: &DenseProbe,
    excluded: &str,
    limit: usize,
    ceiling: f64,
) -> Option<Vec<DenseCandidate>> {
    rank_cached_vector(
        reader,
        &probe.vector,
        excluded,
        limit,
        &probe.model,
        ceiling,
    )
}

pub(super) fn rank_with_ceiling(
    semantic: SemanticQuery<'_>,
    reader: &Reader<'_>,
    excluded: &str,
    limit: usize,
    ceiling: f64,
) -> Option<Vec<DenseCandidate>> {
    if !reader.conn.is_autocommit() {
        return None;
    }
    let selected = semantic.model?;
    let spec = &selected.spec;
    let deadline = Instant::now().checked_add(spec.inference_budget)?;
    let incarnation = super::db_incarnation(reader.conn).ok()?;
    let Inference {
        query: result,
        rows,
        vectors,
    } = selected.runner.start(
        spec.clone(),
        semantic.resources,
        semantic.query.to_owned(),
        deadline,
    )?;
    let (model, query_vector) = receive_before(&result, deadline)?;
    register_sqlite_vec(reader.conn).ok()?;

    let pending = pending_rows(reader, &model, spec.vector_bytes()).unwrap_or_default();
    let _ = rows.send(pending.iter().map(|row| row.text(spec)).collect());
    let mut completed = Vec::new();
    while let Some(vector) = receive_before(&vectors, deadline) {
        completed.push(vector);
    }
    if !completed.is_empty() {
        let _ = publish(
            reader,
            &incarnation,
            &model,
            spec.vector_bytes(),
            &pending,
            completed,
        );
    }
    rank_cached(reader, &query_vector, excluded, limit, &model, ceiling)
}

fn encode_query(
    spec: &DenseModelSpec,
    embed: &mut impl FnMut(&[String]) -> Option<Vec<Vec<f32>>>,
    query: &str,
) -> Option<Vec<u8>> {
    let query = format!("{}{query}", spec.query_prefix);
    encode_one(spec, embed, query)
}

fn rank_cached(
    reader: &Reader<'_>,
    query_vector: &[u8],
    excluded: &str,
    limit: usize,
    model: &[u8],
    ceiling: f64,
) -> Option<Vec<DenseCandidate>> {
    if limit == 0 || !ceiling.is_finite() || !(0.0..=2.0).contains(&ceiling) {
        return Some(Vec::new());
    }
    // Resolve grants and read ranked rows in the same snapshot. A previously indexed memory
    // must still pass the current reader's ACL before it can compete for a dense rank.
    let tx = Transaction::new_unchecked(reader.conn, TransactionBehavior::Deferred).ok()?;
    let (visibility, args) = scope(&tx, reader).ok()?;
    let sql = format!(
        "WITH scoped AS MATERIALIZED (
            SELECT m.id, vec_distance_cosine(e.embedding, ?1) AS distance
            FROM memory m JOIN memory_embedding_cache e ON e.memory_id = m.id
            WHERE e.model = ?2 AND length(e.embedding) = length(?1) AND {visibility}{excluded}
         )
         SELECT m.id, m.owner_id, m.scope, m.kind, m.subject, m.content,
                s.distance, m.pinned, m.importance, m.hits, m.created_at,
                m.tags, m.source, m.last_used_at, m.owner_type, m.archived, m.expires_at
         FROM scoped s JOIN memory m ON m.id = s.id
         WHERE s.distance <= ?
         ORDER BY s.distance, m.id LIMIT {limit}"
    );
    let mut refs: Vec<&dyn ToSql> = vec![&query_vector, &model];
    refs.extend(args.iter().map(|arg| arg as &dyn ToSql));
    refs.push(&ceiling);
    let mut stmt = tx.prepare(&sql).ok()?;
    let mut candidates = stmt
        .query_map(refs.as_slice(), |row| {
            let row = read_row(row)?;
            let distance = row.6;
            let similarity = 1.0 - distance;
            Ok(DenseCandidate {
                hit: hit_from_row(row, similarity),
                distance,
            })
        })
        .ok()?
        .collect::<rusqlite::Result<Vec<_>>>()
        .ok()?;
    candidates.retain(|c| c.distance.is_finite() && c.distance >= 0.0 && c.distance <= ceiling);
    candidates.sort_by(|a, b| {
        a.distance
            .total_cmp(&b.distance)
            .then(a.hit.id.cmp(&b.hit.id))
    });
    Some(candidates)
}

fn scope(conn: &Connection, reader: &Reader<'_>) -> rusqlite::Result<(String, Vec<String>)> {
    visibility_filter(conn, &reader.key, reader.is_owner, &[])
}

struct PendingRow {
    id: i64,
    subject: Option<String>,
    content: String,
}

impl PendingRow {
    fn text(&self, spec: &DenseModelSpec) -> String {
        spec.passage(self.subject.as_deref(), &self.content)
    }
}

fn pending_rows(
    reader: &Reader<'_>,
    model: &[u8],
    expected_bytes: i64,
) -> rusqlite::Result<Vec<PendingRow>> {
    let tx = Transaction::new_unchecked(reader.conn, TransactionBehavior::Deferred)?;
    let (visibility, args) = scope(&tx, reader)?;
    let sql = format!(
        "SELECT m.id, m.subject, m.content
         FROM memory m LEFT JOIN memory_embedding_cache e
           ON e.memory_id = m.id AND e.model = ?1 AND length(e.embedding) IN (0, ?2)
         WHERE e.memory_id IS NULL AND {visibility}
         ORDER BY m.created_at DESC, m.id DESC LIMIT {BACKFILL_BATCH}"
    );
    let mut refs: Vec<&dyn ToSql> = vec![&model, &expected_bytes];
    refs.extend(args.iter().map(|arg| arg as &dyn ToSql));
    let pending = {
        let mut stmt = tx.prepare(&sql)?;
        let rows = stmt.query_map(refs.as_slice(), |row| {
            Ok(PendingRow {
                id: row.get(0)?,
                subject: row.get(1)?,
                content: row.get(2)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    tx.commit()?;
    Ok(pending)
}

fn publish(
    reader: &Reader<'_>,
    expected_incarnation: &str,
    model: &[u8],
    expected_bytes: i64,
    pending: &[PendingRow],
    vectors: Vec<Vec<u8>>,
) -> rusqlite::Result<()> {
    // Inference holds no SQLite transaction. Revalidate incarnation, each row, and scope when
    // publishing in case a restore replaced memory.db or the row/grant changed meanwhile.
    atomic(reader.conn, |conn| {
        if super::db_incarnation(conn)? != expected_incarnation {
            return Ok(());
        }
        let (visibility, args) = scope(conn, reader)?;
        let sql = format!(
            "INSERT INTO memory_embedding_cache(memory_id, model, embedding)
             SELECT m.id, ?1, ?2 FROM memory m
             WHERE m.id = ?3 AND m.subject IS ?4 AND m.content = ?5 AND {visibility}
             ON CONFLICT(memory_id) DO UPDATE SET model = excluded.model, embedding = excluded.embedding
             WHERE memory_embedding_cache.model <> excluded.model
                OR length(memory_embedding_cache.embedding) <> {expected_bytes}"
        );
        let mut stmt = conn.prepare(&sql)?;
        for (row, vector) in pending.iter().zip(vectors) {
            let mut refs: Vec<&dyn ToSql> =
                vec![&model, &vector, &row.id, &row.subject, &row.content];
            refs.extend(args.iter().map(|arg| arg as &dyn ToSql));
            stmt.execute(refs.as_slice())?;
        }
        Ok(())
    })
}

fn encode_one(
    spec: &DenseModelSpec,
    embed: &mut impl FnMut(&[String]) -> Option<Vec<Vec<f32>>>,
    text: String,
) -> Option<Vec<u8>> {
    let mut vectors = guarded(|| embed(&[text]))?;
    if vectors.len() != 1 {
        return None;
    }
    encode_vector(spec, vectors.pop()?)
}

fn encode_vector(spec: &DenseModelSpec, mut vector: Vec<f32>) -> Option<Vec<u8>> {
    if vector.len() != spec.dimensions {
        return None;
    }
    let norm = vector
        .iter()
        .map(|&v| f64::from(v).powi(2))
        .sum::<f64>()
        .sqrt();
    if norm == 0.0 || !norm.is_finite() {
        return None;
    }
    if spec.normalize {
        for v in &mut vector {
            *v = (f64::from(*v) / norm) as f32;
        }
    }
    Some(vector.into_iter().flat_map(f32::to_ne_bytes).collect())
}

fn register_sqlite_vec(conn: &Connection) -> rusqlite::Result<()> {
    // sqlite-vec exposes an untyped entry point. Its C initializer has the same signature
    // as SQLite's extension callback and is built with SQLITE_CORE, so no API table is needed.
    let init: rusqlite::auto_extension::RawAutoExtension =
        unsafe { std::mem::transmute(sqlite_vec::sqlite3_vec_init as *const ()) };
    let mut message = std::ptr::null_mut();
    let code = unsafe { init(conn.handle(), &mut message, std::ptr::null()) };
    unsafe { ffi::sqlite3_free(message.cast()) };
    if code == ffi::SQLITE_OK {
        Ok(())
    } else {
        Err(rusqlite::Error::SqliteFailure(ffi::Error::new(code), None))
    }
}
