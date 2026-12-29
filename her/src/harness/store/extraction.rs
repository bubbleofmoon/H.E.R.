//! A background reading outlives its caller. Each database commits its own result.
//! The lease serializes producers, never admissions. Transactions here are leaf
//! operations and no transaction or connection mutex spans a model call.
use super::*;
use crate::parity_clock::now_ms;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub(crate) const MAX_PACKET_BYTES: usize = 256 * 1024;
pub(crate) const MAX_POLICY_CHECKS: usize = 2;


#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PolicyError {
    PolicyChanged,
    StoreReplaced,
    Withdrawn,
    Read,
}

// Candidate admission tries one permit after releasing the store connection, never
// waits for it (including under CASE_SLOTS), and transfers it without retaining
// ScenarioContext on that worker. Each live scenario owns its own bounded pool
// so lingering synthetic workers cannot cross scenarios or consume live slots.
// The permit precedes the worker's social gate, settings and memory reads and is
// released when that worker exits, even if its caller timed out.
static ORDINARY_CHECKS: std::sync::LazyLock<std::sync::Arc<tokio::sync::Semaphore>> =
    std::sync::LazyLock::new(|| std::sync::Arc::new(tokio::sync::Semaphore::new(MAX_POLICY_CHECKS)));
const VALID_FOR_MS: i64 = 24 * 60 * 60 * 1000;

#[cfg(test)]
pub(crate) fn try_acquire_policy_check(
    context: &RuntimeContext,
) -> Result<tokio::sync::OwnedSemaphorePermit, &'static str> {
    acquire_policy_check(context, "")
}

fn acquire_policy_check(
    context: &RuntimeContext,
    #[cfg(test)] turn: &str,
) -> Result<tokio::sync::OwnedSemaphorePermit, &'static str> {
    let checks = match &context.scenario {
        Some(binding) => {
            let Some(scenario) = binding.upgrade() else {
                #[cfg(test)]
                observe(context, turn, "binding-expired");
                return Err("unavailable");
            };
            scenario.policy_checks.clone()
        }
        None => ORDINARY_CHECKS.clone(),
    };
    checks.try_acquire_owned().map_err(|err| match err {
        tokio::sync::TryAcquireError::Closed => {
            #[cfg(test)]
            observe(context, turn, "permit-closed");
            "unavailable"
        }
        tokio::sync::TryAcquireError::NoPermits => {
            #[cfg(test)]
            observe(context, turn, "busy");
            "busy"
        }
    })
}

#[cfg(test)]
pub(crate) fn hold_ordinary_policy_checks() -> tokio::sync::SemaphorePermit<'static> {
    ORDINARY_CHECKS.try_acquire_many(MAX_POLICY_CHECKS as u32).unwrap()
}

pub(crate) fn digest(bytes: impl AsRef<[u8]>) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Binding {
    pub generation: Option<String>,
    pub temporary: bool,
    pub policy: String,
    store: Option<String>,
    pub clear: String,
    pub restore: String,
}

#[cfg(unix)]
fn memory_file(context: &RuntimeContext) -> Result<Option<String>, String> {
    use std::os::unix::fs::MetadataExt;
    let path = crate::memory::db_path_for_runtime(context)?;
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Ok(metadata) if metadata.is_file() => {
            Ok(Some(format!("{}:{}", metadata.dev(), metadata.ino())))
        }
        _ => Err(STORAGE_ERROR.into()),
    }
}

#[cfg(windows)]
fn memory_file(context: &RuntimeContext) -> Result<Option<String>, String> {
    let path = crate::memory::db_path_for_runtime(context)?;
    let Some(file) = crate::guarded_fs::open_protected_file(&path).map_err(|_| STORAGE_ERROR)?
    else {
        return Ok(None);
    };
    // A replacement at the same path can inherit its predecessor's creation time.
    let (volume, id) = crate::guarded_file::file_identity(&file).map_err(|_| STORAGE_ERROR)?;
    Ok(Some(format!("win:{volume}:{id}")))
}

/// Use the social writer's one-use marker across the slow, unlocked policy
/// read. Only the nonblocking finish is allowed at a publication boundary.
pub(crate) struct Policy {
    read: crate::conversation_state::PolicyRead,
    file: Option<String>,
}

pub(super) struct Approval {
    _gate: crate::conversation_state::Gate,
    _restore: Option<std::fs::File>,
}

impl Policy {
    pub(crate) fn under_restore(
        self,
        context: &RuntimeContext,
    ) -> Result<crate::conversation_state::Gate, PolicyError> {
        let gate = self
            .read
            .try_finish(context)
            .map_err(|(status, _)| {
                if status == 401 {
                    PolicyError::Withdrawn
                } else {
                    PolicyError::Read
                }
            })?
            .ok_or(PolicyError::PolicyChanged)?;
        if crate::restore::recovery_pending(context) {
            return Err(PolicyError::Withdrawn);
        }
        if self.file != memory_file(context).map_err(|_| PolicyError::Read)? {
            return Err(PolicyError::StoreReplaced);
        }
        Ok(gate)
    }

    fn approve(self, context: &RuntimeContext) -> Option<Approval> {
        let restore =
            crate::restore::writer_gate_shared_within(context, std::time::Instant::now()).ok()?;
        Some(Approval {
            _gate: self.under_restore(context).ok()?,
            _restore: restore,
        })
    }
}

impl Binding {
    /// Resolve credentials and settings before entering the conversation writer.
    /// Store only a fingerprint. A replacement database invalidates pending work
    /// even where the restored copy carries the same logical cursor.
    pub(crate) fn current(
        context: &RuntimeContext,
        cfg: &Value,
        key: &str,
    ) -> Result<Self, PolicyError> {
        let mode = crate::social_state::mode_stamp_now(context).map_err(|_| PolicyError::Read)?;
        if crate::restore::recovery_pending(context) {
            return Err(PolicyError::Withdrawn);
        }
        if !crate::digest::scope_admitted(context, cfg, mode.mode, key)
            .map_err(|_| PolicyError::Read)?
        {
            return Err(PolicyError::Withdrawn);
        }
        let generation = crate::social_state::token(context, key)
            .map_err(|_| PolicyError::Read)?
            .map(|token| crate::social_state::generation(&token));
        let view =
            crate::model_view::with_blacklist_checked(context, cfg).map_err(|_| PolicyError::Read)?;
        let model =
            crate::settings::resolve_model_endpoint_and_key(context).map_err(|_| PolicyError::Read)?;
        let store = memory_file(context).map_err(|_| PolicyError::Read)?;
        let temporary =
            crate::settings::temporary(context, cfg, key).map_err(|_| PolicyError::Read)?;
        let (clear, restore) = verbatim::epochs(context, key)
            .map_err(|_| PolicyError::Read)?
            .unwrap_or_default();
        let policy = digest(
            json!([
                key,
                mode.mode,
                mode.revision(),
                mode.closed_agent_preset,
                crate::settings::store_mark(context).ok_or(PolicyError::Read)?,
                view,
                temporary,
                crate::harness::routes::selected(context, cfg, key),
                crate::playbook::active_digest_prompt(context),
                model.effective_endpoint,
                model.harness_api_key()
            ])
            .to_string(),
        );
        Ok(Self {
            generation,
            temporary: temporary.0,
            policy,
            store,
            clear,
            restore,
        })
    }

    pub(crate) fn same_store(&self, context: &RuntimeContext) -> Result<bool, String> {
        Ok(self.store == memory_file(context)?)
    }

    pub(crate) fn verify(&self, context: &RuntimeContext, key: &str) -> Result<bool, PolicyError> {
        let cfg = context.load_config().map_err(|_| PolicyError::Read)?;
        Ok(Self::current(context, &cfg, key)? == *self)
    }

    pub(crate) fn preflight(
        &self,
        context: &RuntimeContext,
        key: &str,
    ) -> Result<Option<Policy>, PolicyError> {
        let (read, cfg) = crate::conversation_state::PolicyRead::begin(
            context,
            std::time::Instant::now() + Duration::from_millis(50),
            || {
                context
                    .load_config()
                    .map_err(|error| (503, error.to_owned()))
            },
        )
        .map_err(|(status, _)| {
            if status == 401 {
                PolicyError::Withdrawn
            } else {
                PolicyError::Read
            }
        })?;
        let current = Self::current(context, &cfg, key)?;
        Ok((current == *self).then_some(Policy {
            read,
            file: current.store,
        }))
    }

    fn current_in(&self, db: &Connection, key: &str) -> Result<bool, String> {
        let epochs = db
            .query_row(
                "SELECT clear_epoch,reply_epoch FROM verbatim_state WHERE conversation=?1",
                [key],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(|_| STORAGE_ERROR)?
            .unwrap_or_default();
        Ok(epochs.0 == self.clear && epochs.1 == self.restore)
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Candidate {
    pub session: String,
    pub prior: i64,
    pub revision: String,
    pub binding: Binding,
    pub checkpoint: Value,
    pub expires: i64,
    pub checksum: String,
}

impl Candidate {
    /// Detect damaged local packets, including a changed boundary that happens
    /// to name another complete turn. Authority is checked separately.
    fn checksum(&self) -> Result<String, String> {
        serde_json::to_vec(&(
            &self.session,
            self.prior,
            &self.revision,
            &self.binding,
            &self.checkpoint,
            self.expires,
        ))
        .map(digest)
        .map_err(|_| STORAGE_ERROR.into())
    }

    fn boundary_valid(&self, db: &Connection, key: &str, session: &str) -> Result<bool, String> {
        if self.expires <= now_ms()
            || self.session != session
            || !self.binding.current_in(db, key)?
            || latest_checkpoint(db, session)?.0 != self.prior
        {
            return Ok(false);
        }
        let Some(through) = self.checkpoint["through"]
            .as_i64()
            .filter(|n| *n > self.prior)
        else {
            return Ok(false);
        };
        // Completed facts are append-only. Require the exact boundary in the
        // same session and reject a partial round even after recovery.
        let complete: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM events e JOIN turns t ON e.turn_id=t.id
            WHERE e.session_id=?1 AND e.seq=?2 AND t.state='completed'
            AND e.kind IN ('user','user_reassembled','assistant','tool_result')
            AND NOT EXISTS(SELECT 1 FROM events later WHERE later.session_id=e.session_id
              AND later.turn_id=e.turn_id AND later.seq>e.seq
              AND later.kind IN ('user','user_reassembled','assistant','tool_result')))",
                params![session, through],
                |r| r.get(0),
            )
            .map_err(|_| STORAGE_ERROR)?;
        Ok(complete)
    }

    fn sources_valid(&self, db: &Connection, key: &str) -> Result<bool, String> {
        let links: Vec<verbatim::read::Anchor> =
            serde_json::from_value(self.checkpoint["anchors"].clone())
                .map_err(|_| STORAGE_ERROR)?;
        Ok(source_revision(db, key, &links)?.as_ref() == Some(&self.revision))
    }
}

/// Only originals contributing to the prefix are checked. New appends do not
/// invalidate the candidate. Voice replacement and retention do.
fn source_revision(
    db: &Connection,
    key: &str,
    links: &[verbatim::read::Anchor],
) -> Result<Option<String>, String> {
    let mut hash = Sha256::new();
    let mut check = db
        .prepare_cached(
            "SELECT text,sender_id,direction,voice_patched FROM verbatim_messages
         WHERE conversation=?1 AND seq=?2 AND source=?3 AND at_ms=?4",
        )
        .map_err(|_| STORAGE_ERROR)?;
    for a in links {
        let Some(row) = check
            .query_row(params![key, a.seq, a.source, a.at_ms], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })
            .optional()
            .map_err(|_| STORAGE_ERROR)?
        else {
            return Ok(None);
        };
        hash.update(json!([a, row]).to_string());
    }
    Ok(Some(format!("{:x}", hash.finalize())))
}

pub(crate) fn revision(
    context: &RuntimeContext,
    key: &str,
    links: &[verbatim::read::Anchor],
) -> Result<String, String> {
    let db = Store::open_read_only(context, BUSY_WAIT)?.ok_or(STORAGE_ERROR)?;
    source_revision(&db, key, links)?.ok_or_else(|| STORAGE_ERROR.into())
}

/// Independent durable slots for a verified continuation and the Digest's
/// unacknowledged work. Neither slot implies a commit by the other owner.
pub(crate) struct Lease<'a> {
    pub(super) context: &'a RuntimeContext,
    pub(super) key: &'a str,
    pub id: String,
    pub pending: Option<Value>,
    pub ready: bool,
}

pub(crate) enum Publication {
    Complete,
    CheckpointRejected(&'static str),
}

pub(super) fn installed(db: &Connection) -> rusqlite::Result<bool> {
    db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='history_extraction')", [], |row| row.get(0))
}

pub(super) fn invalidate(db: &Connection, key: Option<&str>) -> rusqlite::Result<()> {
    if installed(db)? {
        db.execute(
            "DELETE FROM history_extraction WHERE ?1 IS NULL OR conversation=?1",
            [key],
        )?;
    }
    Ok(())
}

impl<'a> Lease<'a> {
    pub fn claim(
        context: &'a RuntimeContext,
        key: &'a str,
        timeout: Duration,
    ) -> Result<Option<Self>, String> {
        if Store::open_read_only(context, Duration::ZERO)?.is_none() {
            return Ok(None);
        }
        let mut db = open_write_connection(context)?;
        let owner = crate::process_identity::current_identity().map_err(|_| STORAGE_ERROR)?;
        // Probe the recorded process outside the writer. A reused PID is a
        // different owner. Unknown liveness must wait for the normal expiry.
        let mut abandoned = None;
        if installed(&db).map_err(|_| STORAGE_ERROR)? {
            let prior = db
                .query_row(
                    "SELECT lease,owner_pid,owner_start FROM history_extraction
                WHERE conversation=?1 AND lease IS NOT NULL",
                    [key],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, u32>(1)?,
                            row.get::<_, i64>(2)?,
                        ))
                    },
                )
                .optional()
                .map_err(|_| STORAGE_ERROR)?;
            if let Some((id, pid, start)) = prior {
                if crate::process_identity::identity_of(pid)
                    .is_ok_and(|process| process.is_none_or(|live| live.start != start as u64))
                {
                    abandoned = Some(id);
                }
            }
        }
        let now = now_ms();
        let expires = now
            .saturating_add(timeout.as_millis() as i64)
            .saturating_add(5_000);
        let id = crate::turn_ledger::mint_id("reading-");
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| STORAGE_ERROR)?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS history_extraction(
            conversation TEXT PRIMARY KEY, lease TEXT, until_ms INTEGER NOT NULL,
            candidate TEXT, pending TEXT, owner_pid INTEGER NOT NULL, owner_start INTEGER NOT NULL
        )",
        )
        .map_err(|_| STORAGE_ERROR)?;
        // A verified source receipt stays true until one of its originals
        // changes. Revoke in the same write. New appends do not touch it.
        for operation in ["UPDATE", "DELETE"] {
            tx.execute_batch(&format!(
                "CREATE TRIGGER IF NOT EXISTS revoke_candidate_{operation}
                 AFTER {operation} ON verbatim_messages BEGIN
                    UPDATE history_extraction SET candidate=NULL
                    WHERE conversation=OLD.conversation AND candidate IS NOT NULL
                    AND CASE WHEN json_valid(candidate) THEN EXISTS(
                        SELECT 1 FROM json_each(candidate,'$.checkpoint.anchors')
                        WHERE CASE WHEN type='object' THEN json_extract(value,'$.seq')=OLD.seq ELSE 1 END)
                    ELSE 1 END;
                 END;"
            )).map_err(|_| STORAGE_ERROR)?;
        }
        if tx.execute(
            "INSERT INTO history_extraction(conversation,lease,until_ms,owner_pid,owner_start) VALUES(?1,?2,?3,?5,?6)
             ON CONFLICT(conversation) DO UPDATE SET lease=excluded.lease, until_ms=excluded.until_ms,
                 owner_pid=excluded.owner_pid, owner_start=excluded.owner_start
             WHERE history_extraction.lease IS NULL OR history_extraction.until_ms<=?4 OR history_extraction.lease=?7",
            params![key,id,expires,now,owner.pid,owner.start as i64,abandoned],
        ).map_err(|_| STORAGE_ERROR)? == 0 { return Ok(None); }
        let (candidate, pending) = tx
            .query_row(
                "SELECT CASE WHEN length(CAST(candidate AS BLOB))>?2 THEN '' ELSE candidate END,
                        CASE WHEN length(CAST(pending AS BLOB))>?2 THEN '' ELSE pending END
                 FROM history_extraction WHERE conversation=?1",
                params![key, MAX_PACKET_BYTES as i64],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                    ))
                },
            )
            .map_err(|_| STORAGE_ERROR)?;
        tx.commit().map_err(|_| STORAGE_ERROR)?;
        #[cfg(test)]
        if let Some(hook) = AFTER_CLAIM.take() {
            hook();
        }
        let mut lease = Self {
            context,
            key,
            id,
            pending: None,
            ready: false,
        };
        if let Some(raw) = candidate {
            lease.ready = raw.len() <= MAX_PACKET_BYTES
                && serde_json::from_str::<Candidate>(&raw).is_ok_and(|packet| {
                    packet.expires > now
                        && packet.checksum().is_ok_and(|hash| hash == packet.checksum)
                        && packet.binding.verify(context, key) == Ok(true)
                });
            if !lease.ready {
                lease.clear("candidate")?;
            }
        }
        if let Some(raw) = pending {
            match serde_json::from_str(&raw) {
                Ok(packet) => lease.pending = Some(packet),
                Err(_) => {
                    lease.acknowledge()?;
                    crate::safe_eprintln!("[extraction] discarded an unreadable pending result");
                }
            }
        }
        Ok(Some(lease))
    }

    pub fn publish(
        &self,
        binding: &Binding,
        mut candidate: Option<Candidate>,
        pending: Option<String>,
        policy: Policy,
        cancelled: impl FnOnce() -> bool,
    ) -> Result<Publication, String> {
        let mut db = open_write_connection(self.context)?;
        // Verify the original rows in a WAL reader snapshot. Take the writer
        // only for the conditional publication. A competing write invalidates
        // the snapshot and prevents promotion of stale evidence.
        db.busy_timeout(Duration::ZERO).map_err(|_| STORAGE_ERROR)?;
        let tx = db.transaction().map_err(|_| STORAGE_ERROR)?;
        if !binding.current_in(&tx, self.key)? {
            return Err("withdrawn extraction".into());
        }
        let mut result = Publication::Complete;
        if let Some(packet) = &mut candidate {
            if packet.binding != *binding {
                return Err("withdrawn extraction".into());
            }
            packet.expires = now_ms().saturating_add(VALID_FOR_MS);
            if !packet.boundary_valid(&tx, self.key, &packet.session)?
                || !packet.sources_valid(&tx, self.key)?
            {
                // A prior Checkpoint anchor can change without changing any
                // of the originals independently verified by Digest.
                result = Publication::CheckpointRejected("stale-checkpoint");
                candidate = None;
            } else {
                packet.checksum = packet.checksum()?;
            }
        }
        let mut expires = candidate.as_ref().map(|packet| packet.expires);
        let mut candidate = candidate
            .map(|c| serde_json::to_string(&c))
            .transpose()
            .map_err(|_| STORAGE_ERROR)?;
        if candidate.as_ref().is_some_and(|value| value.len() > MAX_PACKET_BYTES) {
            result = Publication::CheckpointRejected("oversized-summary");
            candidate = None;
            expires = None;
        }
        if pending.as_ref().is_some_and(|value| value.len() > MAX_PACKET_BYTES) {
            return Err("oversized extraction result".into());
        }
        let _approval = policy.approve(self.context).ok_or("withdrawn extraction")?;
        if cancelled() {
            return Err("withdrawn extraction".into());
        }
        if tx.execute("UPDATE history_extraction SET candidate=coalesce(?3,candidate),pending=coalesce(?4,pending)
            WHERE conversation=?1 AND lease=?2 AND until_ms>?5 AND pending IS NULL
              AND (?3 IS NULL OR candidate IS NULL)",
            params![self.key,self.id,candidate,pending,now_ms()]).map_err(|_| STORAGE_ERROR)? != 1 {
            return Err("expired extraction".into());
        }
        if let Some(expires) = expires {
            if tx
                .execute(
                    "UPDATE checkpoint_attempts SET outcome='ready',candidate_expires_ms=?2
                 WHERE id=?1 AND submitted_ms IS NOT NULL AND outcome='received'",
                    params![self.id, expires],
                )
                .map_err(|_| STORAGE_ERROR)?
                != 1
            {
                return Err("missing preparation submission".into());
            }
        }
        tx.commit().map_err(|_| STORAGE_ERROR.to_owned())?;
        Ok(result)
    }

    pub fn acknowledge(&self) -> Result<(), String> {
        self.clear("pending")
    }

    fn clear(&self, field: &'static str) -> Result<(), String> {
        let db = open_write_connection(self.context)?;
        if db
            .execute(
                &format!(
                    "UPDATE history_extraction SET {field}=NULL WHERE conversation=?1 AND lease=?2"
                ),
                params![self.key, self.id],
            )
            .map_err(|_| STORAGE_ERROR)?
            != 1
        {
            return Err("withdrawn extraction".into());
        }
        Ok(())
    }
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        let released = open_write_connection(self.context).and_then(|db| {
            db.execute(
                "UPDATE history_extraction SET lease=NULL WHERE conversation=?1 AND lease=?2",
                params![self.key, self.id],
            )
            .map_err(|_| STORAGE_ERROR.to_owned())
        });
        if released.is_err() {
            crate::safe_eprintln!("[extraction] could not release lease, expiry retained");
        }
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static AFTER_CLAIM: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
    pub(crate) static BEFORE_COMMIT: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) fn before_commit() {
    if let Some(hook) = BEFORE_COMMIT.take() {
        hook();
    }
}

#[cfg(test)]
#[derive(Clone, Copy)]
pub(crate) enum PreflightControl {
    Clean,
    Slow,
    Read,
    Withdrawn,
    Stale,
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct CheckpointTrace {
    control: Option<PreflightControl>,
    turn: Option<&'static str>,
    // Leaf lock, always last after any store or fixture locks. Never held across calls.
    pub(crate) events: std::sync::Mutex<Vec<&'static str>>,
}

#[cfg(test)]
impl CheckpointTrace {
    pub(crate) fn for_preflight(control: PreflightControl) -> Self {
        Self {
            control: Some(control),
            ..Self::default()
        }
    }

    pub(crate) fn for_turn(turn: &'static str) -> Self {
        Self {
            turn: Some(turn),
            ..Self::default()
        }
    }

    fn preflight(
        &self,
        control: PreflightControl,
        wait: std::sync::mpsc::Receiver<()>,
        mut binding: Binding,
        context: &RuntimeContext,
        key: &str,
    ) -> Result<Option<Policy>, PolicyError> {
        self.record("", "entered");
        match control {
            PreflightControl::Slow => {
                // No settings handle or conversation gate has been acquired.
                // Disconnection is sticky, including for a late worker.
                let _ = wait.recv();
                self.record("", "released");
            }
            PreflightControl::Read => return Err(PolicyError::Read),
            PreflightControl::Withdrawn => return Err(PolicyError::Withdrawn),
            PreflightControl::Stale => binding.policy.clear(),
            PreflightControl::Clean => {}
        }
        binding.preflight(context, key)
    }

    pub(crate) fn record(&self, turn: &str, event: &'static str) {
        if self.turn.is_none_or(|target| target == turn) {
            self.events.lock().unwrap().push(event);
        }
    }
}

#[cfg(test)]
fn observe(context: &RuntimeContext, turn: &str, event: &'static str) {
    if let Some(trace) = context.checkpoint_trace.upgrade() {
        trace.record(turn, event);
    }
}

pub(super) enum Admission {
    Skip(&'static str),
    Discard(String, &'static str),
    Ready(String, Box<Candidate>, Box<Policy>),
}

impl Store {
    pub(super) fn candidate(&self, request: &TurnRequest) -> Result<Admission, String> {
        use Admission::{Discard, Ready, Skip};
        let key = &request.conversation;
        let early = |status| {
            #[cfg(test)]
            observe(
                &self.context,
                &request.id,
                match status {
                    "absent" => "skip-absent",
                    "invalid" => "skip-invalid",
                    "pending" => "skip-pending",
                    "stale" => "skip-stale",
                    "interrupted" => "skip-interrupted",
                    "cancelled" => "skip-cancelled",
                    "failed" => "skip-failed",
                    _ => "skip-unknown",
                },
            );
            Skip(status)
        };
        let raw = {
            let db = self.conn.lock().map_err(|_| STORAGE_ERROR)?;
            if !installed(&db).map_err(|_| STORAGE_ERROR)? {
                return Ok(early("absent"));
            }
            let row: Option<(Option<String>, bool, bool)> = db
                .query_row(
                    "SELECT CASE WHEN length(CAST(candidate AS BLOB))<=?2 THEN candidate END,
                        candidate IS NOT NULL, lease IS NOT NULL AND until_ms>?3
                 FROM history_extraction WHERE conversation=?1",
                    params![key, MAX_PACKET_BYTES as i64, now_ms()],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()
                .map_err(|_| STORAGE_ERROR)?;
            match row {
                Some((Some(raw), _, _)) => raw,
                Some((_, true, _)) => return Ok(early("invalid")),
                Some((_, _, true)) => return Ok(early("pending")),
                _ => {
                    return Ok(early(
                        match preparation::last(&db, key)?.map(|p| p.outcome).as_deref() {
                            Some("ready") => "stale",
                            Some("unknown") => "interrupted",
                            Some("cancelled") => "cancelled",
                            Some("failed" | "received") => "failed",
                            _ => "absent",
                        },
                    ));
                }
            }
        };
        let Ok(packet) = serde_json::from_str::<Candidate>(&raw) else {
            #[cfg(test)]
            observe(&self.context, &request.id, "discard-invalid");
            return Ok(Discard(raw, "invalid"));
        };
        if packet.expires <= now_ms() {
            #[cfg(test)]
            observe(&self.context, &request.id, "discard-expired");
            return Ok(Discard(raw, "expired"));
        }
        if packet.checksum()? != packet.checksum {
            #[cfg(test)]
            observe(&self.context, &request.id, "discard-invalid");
            return Ok(Discard(raw, "invalid"));
        }
        if packet.binding.generation.as_ref() != Some(&request.generation) {
            #[cfg(test)]
            observe(&self.context, &request.id, "generation-stale");
            return Ok(Skip("stale"));
        }
        // Optional policy reads can retry a settings WAL transition for many
        // seconds. Bound both their time on this path and the number left in
        // flight. Each live synthetic evaluation scenario uses its own bounded
        // pool, failing closed if expired, so neither prior ordinary work nor
        // lingering synthetic workers from other scenarios can starve it or
        // consume live slots. No gate is held while reading settings or waiting
        // on the worker.
        // A live turn can fall back to its prior Checkpoint. A synthetic
        // exercise cannot score a comparison it never got to perform.
        let missed = |status| {
            if let Some(scenario) = self.context.scenario.as_ref().and_then(|s| s.upgrade()) {
                scenario.note_checkpoint_miss(key, &request.id);
            }
            Skip(status)
        };
        let permit = match acquire_policy_check(
            &self.context,
            #[cfg(test)]
            &request.id,
        ) {
            Ok(permit) => permit,
            Err("busy") => return Ok(missed("busy")),
            Err(status) => return Ok(Skip(status)),
        };
        let context = self.context.clone();
        let key = key.clone();
        let binding = packet.binding.clone();
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        // Only the admission worker can consume the control. Dropping the sole
        // sender on any exit releases a blocked read before EvalServers drains
        // the worker's permit, including during unwinding.
        #[cfg(test)]
        let (_release, probe) = context.checkpoint_trace.upgrade()
            .and_then(|trace| trace.control.map(|control| {
                let (release, wait) = std::sync::mpsc::channel();
                (release, (trace, control, wait))
            }))
            .unzip();
        if std::thread::Builder::new()
            .name("checkpoint-policy".into())
            .spawn(move || {
                let _permit = permit;
                #[cfg(test)]
                if let Some((trace, control, wait)) = probe {
                    let result = trace.preflight(control, wait, binding, &context, &key);
                    trace.record("", match &result {
                        Ok(Some(_)) => "worker-ready",
                        Ok(None) => "worker-stale",
                        Err(PolicyError::Read) => "worker-read",
                        Err(_) => "worker-policy",
                    });
                    let _ = send.send(result);
                    return;
                }
                let _ = send.send(binding.preflight(&context, &key));
            })
            .is_err()
        {
            #[cfg(test)]
            observe(&self.context, &request.id, "launch");
            return Ok(missed("unavailable"));
        }
        let received = receive.recv_timeout(Duration::from_millis(75));
        #[cfg(test)]
        if let Some(trace) = self.context.checkpoint_trace.upgrade() {
            let event = match &received {
                Ok(Ok(Some(_))) => "ready",
                Ok(Ok(None)) => "stale",
                Ok(Err(PolicyError::Read)) => "read",
                Ok(Err(PolicyError::PolicyChanged)) => "changed",
                Ok(Err(PolicyError::StoreReplaced)) => "replaced",
                Ok(Err(PolicyError::Withdrawn)) => "withdrawn",
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => "timeout",
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => "disconnected",
            };
            trace.record(&request.id, event);
        }
        Ok(match received {
            Ok(Ok(Some(policy))) => Ready(raw, Box::new(packet), Box::new(policy)),
            Ok(Ok(None)) => Discard(raw, "stale"),
            Ok(Err(PolicyError::Read)) => missed("unavailable"),
            Ok(Err(_)) => Skip("unavailable"),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => missed("slow"),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => missed("unavailable"),
        })
    }
}

pub(super) fn adopt(
    context: &RuntimeContext,
    tx: &Transaction<'_>,
    known: &[String],
    key: &str,
    session: &str,
    turn: &str,
    candidate: Admission,
) -> Result<(&'static str, Option<Approval>), String> {
    let (raw, packet, outcome, approval) = match candidate {
        Admission::Skip(status) => return Ok((status, None)),
        Admission::Discard(raw, status) => (raw, None, status, None),
        Admission::Ready(raw, packet, policy) => {
            let Some(approval) = policy.approve(context) else {
                return Ok(("stale", None));
            };
            (raw, Some(packet), "adopted", Some(approval))
        }
    };
    if tx
        .execute(
            "UPDATE history_extraction SET candidate=NULL WHERE conversation=?1 AND candidate=?2",
            params![key, raw],
        )
        .map_err(|_| STORAGE_ERROR)?
        == 0
    {
        return Ok(("stale", None));
    }
    let Some(candidate) = packet else {
        return Ok((outcome, None));
    };
    if !candidate.boundary_valid(tx, key, session)? {
        return Ok(("stale", None));
    }
    if tx.execute("UPDATE checkpoint_attempts SET outcome='adopted' WHERE id=?1 AND conversation=?2 AND outcome='ready'",
        params![candidate.checkpoint["extractionId"].as_str().ok_or(STORAGE_ERROR)?,key])
        .map_err(|_|STORAGE_ERROR)? != 1 {
        return Ok(("stale", None));
    }
    let appended = append(
        known,
        tx,
        session,
        turn,
        None,
        "checkpoint",
        candidate.checkpoint,
    );
    #[cfg(test)]
    observe(
        context,
        turn,
        if appended.is_ok() {
            "append-ok"
        } else {
            "append-error"
        },
    );
    appended?;
    Ok((outcome, approval))
}
