//! Local semantic recall. The vector cache is derived from the authoritative memory rows.
use std::{
    collections::HashMap,
    panic::{catch_unwind, AssertUnwindSafe},
    path::{Path, PathBuf},
    sync::{mpsc, Arc, LazyLock, Mutex, PoisonError, TryLockError},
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

    /// Encode a batch of texts outside any SQLite transaction for background migration.
    /// Returns `None` if the local ONNX runtime or model weights are unavailable (or busy).
    pub(crate) fn encode_batch(
        &self,
        resources: &dyn ModelResources,
        texts: &[String],
    ) -> Option<([u8; 32], Vec<Vec<u8>>)> {
        let deadline = Instant::now() + Duration::from_millis(500);
        let state = loop {
            let attempt = match self.runner.state.try_lock() {
                Ok(mut guard) => guard.take(),
                Err(TryLockError::Poisoned(error)) => error.into_inner().take(),
                Err(TryLockError::WouldBlock) => None,
            };
            if let Some(state) = attempt {
                break state;
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(10));
        };
        let mut lease = ModelLease {
            runner: Arc::clone(&self.runner),
            state: Some(state),
        };
        let model = lease
            .state
            .as_mut()?
            .model(&self.spec, resources, &*lease.runner.load)?;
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

struct ModelRunner {
    // This lock only transfers ownership of the model state. It is released before spawning,
    // reading files, touching SQLite or waiting on a channel. None means one worker owns it.
    state: Mutex<Option<ModelState>>,
    load: Box<LoadModel>,
}

struct ModelLease {
    runner: Arc<ModelRunner>,
    state: Option<ModelState>,
}

impl Drop for ModelLease {
    fn drop(&mut self) {
        *self
            .runner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = self.state.take();
    }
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
            state: Mutex::new(Some(ModelState::default())),
            load: Box::new(load),
        }
    }

    fn start(
        self: &Arc<Self>,
        spec: DenseModelSpec,
        resources: Arc<dyn ModelResources>,
        query: String,
        deadline: Instant,
    ) -> Option<Inference> {
        let state = match self.state.try_lock() {
            Ok(mut state) => state.take(),
            Err(TryLockError::Poisoned(error)) => error.into_inner().take(),
            Err(TryLockError::WouldBlock) => None,
        }?;
        let mut lease = ModelLease {
            runner: Arc::clone(self),
            state: Some(state),
        };
        let (send_query, receive_query) = mpsc::channel();
        let (send_rows, receive_rows) = mpsc::channel::<Vec<String>>();
        let (send_vector, receive_vector) = mpsc::channel();
        thread::Builder::new()
            .name("recall-inference".into())
            .spawn(move || {
                let _ = (|| {
                    let model =
                        lease
                            .state
                            .as_mut()?
                            .model(&spec, &*resources, &*lease.runner.load)?;
                    if Instant::now() >= deadline {
                        return None;
                    }
                    let query_vector = encode_query(&spec, &mut model.embed, &query)?;
                    send_query.send((model.fingerprint, query_vector)).ok()?;
                    for text in receive_before(&receive_rows, deadline)? {
                        if Instant::now() >= deadline {
                            break;
                        }
                        // Empty blobs record failed rows for this model without entering ranking.
                        let vector = encode_one(&spec, &mut model.embed, text).unwrap_or_default();
                        if Instant::now() >= deadline || send_vector.send(vector).is_err() {
                            break;
                        }
                    }
                    Some(())
                })();
                // A completed wake can start another job as soon as either channel disconnects.
                drop(lease);
                drop((send_query, send_vector));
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

pub(super) fn rank_cached_probe(
    reader: &Reader<'_>,
    probe: &DenseProbe,
    excluded: &str,
    limit: usize,
    ceiling: f64,
) -> Option<Vec<DenseCandidate>> {
    if !reader.conn.is_autocommit() {
        return None;
    }
    register_sqlite_vec(reader.conn).ok()?;
    rank_cached(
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
        let _ = publish(reader, &model, spec.vector_bytes(), &pending, completed);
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
    model: &[u8],
    expected_bytes: i64,
    pending: &[PendingRow],
    vectors: Vec<Vec<u8>>,
) -> rusqlite::Result<()> {
    // Inference holds no SQLite transaction. Revalidate each row and the scope when publishing
    // in case the memory was edited, forgotten, archived, or its grant was revoked meanwhile.
    atomic(reader.conn, |conn| {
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
