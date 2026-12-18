//! Preserve live replay barriers during forward restore without copying live text
//! into the restored transcript or serializing an unbounded receipt list in memory.
use super::{projection_floor, STORAGE_ERROR};
use crate::conversation_state::ConversationState;
use crate::runtime::RuntimeContext;
use rusqlite::{params, TransactionBehavior};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// The social and SQL snapshots cannot straddle a local history clear. Only
/// conversation identifiers and cutover nonces participate in the comparison.
pub(crate) fn clear_epochs(context: &RuntimeContext) -> Result<BTreeMap<String, String>, String> {
    match super::super::Store::inspect_read_only(context, std::time::Duration::ZERO)? {
        Some((conn, 4)) => read_epochs(&conn),
        _ => Ok(BTreeMap::new()),
    }
}

pub(crate) fn archived_epochs(
    conn: &rusqlite::Connection,
) -> Result<BTreeMap<String, String>, String> {
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(|_| STORAGE_ERROR)?;
    if version == 4 {
        read_epochs(conn)
    } else {
        Ok(BTreeMap::new())
    }
}

fn read_epochs(conn: &rusqlite::Connection) -> Result<BTreeMap<String, String>, String> {
    let mut stmt = conn
        .prepare("SELECT conversation,clear_epoch FROM verbatim_state WHERE clear_epoch<>''")
        .map_err(|_| STORAGE_ERROR)?;
    let rows = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(|_| STORAGE_ERROR)?;
    rows.collect::<rusqlite::Result<_>>()
        .map_err(|_| STORAGE_ERROR.into())
}

/// A backup without social state cannot roll a live clear backwards, or place a
/// new clear beside an existing projection that predates it. A genuinely empty
/// destination has no projection to invalidate.
pub(crate) fn check_retained_projection(
    context: &RuntimeContext,
    archived: &BTreeMap<String, String>,
) -> Result<(), String> {
    let live = clear_epochs(context)?;
    if &live == archived {
        return Ok(());
    }
    let social = ConversationState::for_runtime(context)
        .read_optional_document()
        .map_err(|_| STORAGE_ERROR)?;
    if live
        .iter()
        .any(|(key, epoch)| archived.get(key) != Some(epoch))
        || archived
            .keys()
            .any(|key| !live.contains_key(key) && social.conversation(key).is_some())
    {
        return Err(
            "History clear boundaries differ. Use a full backup that includes state.".into(),
        );
    }
    Ok(())
}

pub(crate) struct Boundary {
    floors: BTreeMap<String, i64>,
    receipts: Option<PathBuf>,
}

impl Boundary {
    /// While stopped, gather the live high-water even from a never-upgraded
    /// projection. The caller extracts only an already verified rollback entry.
    pub(crate) fn capture(
        context: &RuntimeContext,
        prior: impl FnOnce() -> Result<PathBuf, String>,
    ) -> Result<Self, String> {
        let social = ConversationState::for_runtime(context)
            .read_optional_document()
            .map_err(|_| STORAGE_ERROR)?;
        let mut floors = BTreeMap::<String, i64>::new();
        for (key, conv) in social.conversations() {
            let floor = projection_floor(&conv);
            if floor > 0 {
                floors.insert(key.to_owned(), floor);
            }
        }
        let mut receipts = None;
        if let Some((conn, 4)) =
            super::super::Store::inspect_read_only(context, std::time::Duration::ZERO)?
        {
            let mut stmt = conn
                .prepare("SELECT conversation,high_water FROM verbatim_state")
                .map_err(|_| STORAGE_ERROR)?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
                .map_err(|_| STORAGE_ERROR)?;
            let mut any = false;
            for row in rows {
                let (key, high) = row.map_err(|_| STORAGE_ERROR)?;
                let floor = floors.entry(key).or_default();
                *floor = (*floor).max(high);
                any = true;
            }
            if any {
                receipts = Some(prior()?);
            }
        }
        Ok(Self { floors, receipts })
    }

    /// Run after publication gates are released, before reconciliation. The
    /// archive owns all visible rows, sources, index entries and clear epochs.
    /// A live-only identity retires with no sequence link into the archive.
    pub(crate) fn merge(mut self, context: &RuntimeContext) -> Result<(), String> {
        let social = ConversationState::for_runtime(context)
            .read_optional_document()
            .map_err(|_| STORAGE_ERROR)?;
        for (key, conv) in social.conversations() {
            let floor = projection_floor(&conv);
            if floor > 0 {
                self.floors
                    .entry(key.to_owned())
                    .and_modify(|f| *f = (*f).max(floor))
                    .or_insert(floor);
            }
        }
        if self.floors.is_empty() && self.receipts.is_none() {
            return Ok(());
        }
        let mut conn = super::super::open_write_connection(context)?;
        if let Some(path) = self.receipts.as_ref() {
            conn.execute(
                "ATTACH DATABASE ?1 AS prior_history",
                [path.to_str().ok_or(STORAGE_ERROR)?],
            )
            .map_err(|_| STORAGE_ERROR)?;
        }
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| STORAGE_ERROR)?;
        super::super::extraction::invalidate(&tx, None).map_err(|_| STORAGE_ERROR)?;
        for (key, floor) in self.floors {
            tx.execute(
                "INSERT INTO verbatim_state(conversation,high_water,uncaptured_through,reply_epoch)
                 VALUES(?1,?2,?2,?3) ON CONFLICT(conversation) DO UPDATE SET
                 uncaptured_through=CASE WHEN high_water=0 THEN max(uncaptured_through,?2) ELSE uncaptured_through END,
                 high_water=max(high_water,?2),reply_epoch=?3",
                params![key, floor, crate::turn_ledger::mint_id("")],
            )
            .map_err(|_| STORAGE_ERROR)?;
            if self.receipts.is_some() {
                // Forward restore can intentionally restore text. A live Clear
                // still bars learning from the discarded originals.
                let cleared:i64=tx.query_row("SELECT coalesce((SELECT cleared_through FROM prior_history.verbatim_state WHERE conversation=?1),0)",
                    [&key],|row|row.get(0)).map_err(|_| STORAGE_ERROR)?;
                let excluded:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM prior_history.sqlite_schema WHERE type='table' AND name='digest_excluded')",
                    [],|row|row.get(0)).map_err(|_| STORAGE_ERROR)?;
                if cleared > 0 || excluded {
                    tx.execute_batch("CREATE TABLE IF NOT EXISTS digest_excluded(
                        conversation TEXT NOT NULL, seq INTEGER NOT NULL, PRIMARY KEY(conversation,seq)) WITHOUT ROWID").map_err(|_| STORAGE_ERROR)?;
                    tx.execute("INSERT OR IGNORE INTO digest_excluded SELECT conversation,seq FROM verbatim_messages WHERE conversation=?1 AND seq<=?2",
                        params![key,cleared]).map_err(|_|STORAGE_ERROR)?;
                    if excluded {
                        tx.execute("INSERT OR IGNORE INTO digest_excluded SELECT conversation,seq FROM prior_history.digest_excluded WHERE conversation=?1",
                            [&key]).map_err(|_|STORAGE_ERROR)?;
                    }
                }
                tx.execute(
                    "INSERT INTO verbatim_receipts(conversation,identity,transport,seq,source)
                     SELECT conversation,identity,transport,0,'' FROM prior_history.verbatim_receipts
                     WHERE conversation=?1 ON CONFLICT DO NOTHING",
                    [&key],
                ).map_err(|_|STORAGE_ERROR)?;
                // A clash on one UNIQUE key must not forget the other. Keep only
                // the missing digest, with no link to the other lineage's row.
                tx.execute(
                    "INSERT INTO verbatim_receipts(conversation,identity,seq,source)
                     SELECT p.conversation,p.identity,0,'' FROM prior_history.verbatim_receipts p
                     WHERE p.conversation=?1 AND NOT EXISTS (
                         SELECT 1 FROM verbatim_receipts r WHERE r.conversation=?1 AND r.identity=p.identity
                     )", [&key],
                ).map_err(|_|STORAGE_ERROR)?;
                // The prefix separates a transport-only tombstone from every
                // fixed-width admission digest.
                tx.execute(
                    "INSERT INTO verbatim_receipts(conversation,identity,transport,seq,source)
                     SELECT p.conversation,CAST(x'00'||p.transport AS BLOB),p.transport,0,''
                     FROM prior_history.verbatim_receipts p
                     WHERE p.conversation=?1 AND p.transport IS NOT NULL AND NOT EXISTS (
                         SELECT 1 FROM verbatim_receipts r WHERE r.conversation=?1 AND r.transport=p.transport
                     )", [&key],
                ).map_err(|_|STORAGE_ERROR)?;
            }
        }
        tx.commit().map_err(|_| STORAGE_ERROR.into())
    }
}
