//! A preparation has one reservation, even when Digest also authorizes the
//! same request. This accounting never modifies a turn or its retry history.
use super::{open_write_connection, Store, STORAGE_ERROR};
use crate::runtime::RuntimeContext;
use rusqlite::{params, Connection, OptionalExtension};
use std::time::Duration;

/// Only these content-free decisions can cross the console boundary.
#[derive(Clone, Copy, Debug, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Sharing {
    Shared,
    Separate,
    Temporary,
    LearningDisabled,
    DigestDisabled,
    ScheduledOnly,
    DigestPaused,
    DigestBudget,
    CustomPrompt,
    NoOverlap,
}

fn has_column(db: &Connection, name: &str) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('checkpoint_attempts') WHERE name=?1)",
        [name],
        |r| r.get(0),
    )
}

fn ensure_receipts(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS checkpoint_attempts(
            id TEXT PRIMARY KEY, conversation TEXT NOT NULL, at_ms INTEGER NOT NULL,
            day TEXT NOT NULL, reserved INTEGER NOT NULL, measured INTEGER, last_turn TEXT NOT NULL,
            outcome TEXT NOT NULL DEFAULT 'unknown',
            submitted_ms INTEGER, candidate_expires_ms INTEGER, sharing_reason TEXT);
         CREATE INDEX IF NOT EXISTS preparation_by_day ON checkpoint_attempts(day);
         CREATE INDEX IF NOT EXISTS preparation_by_key ON checkpoint_attempts(conversation,at_ms);",
    )?;
    for (field, kind) in [
        ("submitted_ms", "INTEGER"),
        ("candidate_expires_ms", "INTEGER"),
        ("sharing_reason", "TEXT"),
    ] {
        if !has_column(db, field)? {
            db.execute_batch(&format!(
                "ALTER TABLE checkpoint_attempts ADD COLUMN {field} {kind}"
            ))?;
        }
    }
    Ok(())
}

/// A physical request remains chargeable when restoring an earlier history.
/// Never carry a draft or original text across the restore boundary.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct Charge {
    id: String,
    conversation: String,
    at: i64,
    day: String,
    reserved: i64,
    measured: Option<i64>,
    turn: String,
    outcome: String,
    #[serde(default)]
    submitted_ms: Option<i64>,
    #[serde(default)]
    candidate_expires_ms: Option<i64>,
    #[serde(default)]
    sharing_reason: Option<String>,
}

pub(crate) fn snapshot(db: &Connection) -> rusqlite::Result<Vec<Charge>> {
    if !db.table_exists(None, "checkpoint_attempts")? {
        return Ok(Vec::new());
    }
    // Snapshot readers never upgrade an older archive.
    let column = |name: &'static str| -> rusqlite::Result<&'static str> {
        Ok(if has_column(db, name)? { name } else { "NULL" })
    };
    let mut stmt = db.prepare(&format!(
        "SELECT id,conversation,at_ms,day,reserved,measured,last_turn,outcome,{},{},{}
        FROM checkpoint_attempts ORDER BY rowid",
        column("submitted_ms")?,
        column("candidate_expires_ms")?,
        column("sharing_reason")?,
    ))?;
    let rows = stmt.query_map([], |r| {
        Ok(Charge {
            id: r.get(0)?,
            conversation: r.get(1)?,
            at: r.get(2)?,
            day: r.get(3)?,
            reserved: r.get(4)?,
            measured: r.get(5)?,
            turn: r.get(6)?,
            outcome: r.get(7)?,
            submitted_ms: r.get(8)?,
            candidate_expires_ms: r.get(9)?,
            sharing_reason: r.get(10)?,
        })
    })?;
    rows.collect()
}

pub(crate) fn restore(db: &Connection, live: &[Charge]) -> rusqlite::Result<()> {
    // Some conversations have never acquired a Verbatim scope. They still
    // own candidates and pending results which must not cross this fence.
    super::extraction::invalidate(db, None)?;
    if live.is_empty() {
        return Ok(());
    }
    ensure_receipts(db)?;
    let mut write=db.prepare(
        "INSERT OR REPLACE INTO checkpoint_attempts(id,conversation,at_ms,day,reserved,measured,last_turn,outcome,
         submitted_ms,candidate_expires_ms,sharing_reason) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)"
    )?;
    for row in live {
        write.execute(params![
            row.id,
            row.conversation,
            row.at,
            row.day,
            row.reserved,
            row.measured,
            row.turn,
            row.outcome,
            row.submitted_ms,
            row.candidate_expires_ms,
            row.sharing_reason
        ])?;
    }
    Ok(())
}

/// Cross-process priority check, including other conversations. A busy
/// database cannot grant permission for speculative model work.
pub(crate) fn foreground(context: &RuntimeContext) -> Result<bool, String> {
    // The background check can coincide with its own submission receipt.
    // Let SQLite resolve a short WAL conflict without retrying the request.
    let Some(db) = Store::open_read_only(context, Duration::from_millis(10))? else {
        return Ok(false);
    };
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM turns WHERE state='running')",
        [],
        |r| r.get(0),
    )
    .map_err(|_| STORAGE_ERROR.into())
}

#[derive(Default)]
pub(crate) struct Inspection {
    pub pending: Option<i64>,
    pub last: Option<serde_json::Value>,
    pub submissions: Option<Vec<(String, String)>>,
}

/// Inspect each optional receipt independently. A submitted but unsettled
/// reading has an unknown outcome, even when an earlier one succeeded.
pub(crate) fn inspect(context: &RuntimeContext) -> Inspection {
    let Ok(Some(conn)) = Store::open_read_only(context, Duration::ZERO) else {
        return Inspection::default();
    };
    let Ok(db) = conn.unchecked_transaction() else {
        return Inspection::default();
    };
    let pending = db
        .query_row("SELECT count(pending) FROM history_extraction", [], |r| {
            r.get(0)
        })
        .ok();
    let last = db
        .query_row(
            "SELECT outcome,sharing_reason FROM checkpoint_attempts WHERE submitted_ms IS NOT NULL
         ORDER BY submitted_ms DESC,rowid DESC LIMIT 1",
            [],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
        )
        .ok()
        .and_then(|(outcome, reason)| match outcome.as_str() {
            "failed" | "cancelled" => Some(serde_json::json!(outcome)),
            "received" | "ready" | "adopted" => {
                let reason =
                    serde_json::from_value::<Sharing>(serde_json::Value::String(reason?)).ok()?;
                Some(serde_json::json!(reason))
            }
            _ => None,
        });
    // Bound the cross-store match. Never present a partial window as totals.
    const LIMIT: usize = 4096;
    let submissions = db
        .prepare("SELECT id,conversation FROM checkpoint_attempts WHERE submitted_ms IS NOT NULL LIMIT ?1")
        .and_then(|mut stmt| {
            let rows = stmt.query_map([LIMIT as i64 + 1], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
        })
        .ok()
        .filter(|rows| !rows.is_empty() && rows.len() <= LIMIT);
    Inspection {
        pending,
        last,
        submissions,
    }
}

/// Advance by an indexed key, including past sessions that have been reset.
/// The scheduler never keeps an unbounded list of conversation keys.
#[derive(Default)]
pub(crate) struct Cursor {
    key: String,
    generation: String,
}

pub(crate) struct Activity {
    pub key: String,
    pub generation: String,
    pub turn: String,
    pub ended: Option<i64>,
}

/// Session admission is serialized. The newest completed turn is the last
/// inserted one, even when a clock adjustment moved its timestamp backwards.
pub(super) fn latest(
    db: &Connection,
    session: &str,
) -> Result<Option<(String, Option<i64>)>, String> {
    db.prepare_cached(
        "SELECT id,ended_ms FROM turns WHERE session_id=?1 AND state='completed'
         ORDER BY rowid DESC LIMIT 1",
    )
    .and_then(|mut stmt| {
        stmt.query_row([session], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()
    })
    .map_err(|_| STORAGE_ERROR.into())
}

impl Cursor {
    pub(crate) fn page(&mut self, context: &RuntimeContext) -> Result<Vec<Activity>, String> {
        let Some(db) = Store::open_read_only(context, Duration::ZERO)? else {
            return Ok(Vec::new());
        };
        let mut scan = db
            .prepare(
                "SELECT conversation,generation,id FROM sessions
             WHERE (conversation,generation)>(?1,?2) ORDER BY conversation,generation LIMIT 8",
            )
            .map_err(|_| STORAGE_ERROR)?;
        let mut rows = scan
            .query(params![self.key, self.generation])
            .map_err(|_| STORAGE_ERROR)?;
        let mut activity = Vec::new();
        let mut advanced = false;
        while let Some(row) = rows.next().map_err(|_| STORAGE_ERROR)? {
            advanced = true;
            self.key = row.get(0).map_err(|_| STORAGE_ERROR)?;
            self.generation = row.get(1).map_err(|_| STORAGE_ERROR)?;
            let session: String = row.get(2).map_err(|_| STORAGE_ERROR)?;
            let Some((turn, ended)) = latest(&db, &session)? else {
                continue;
            };
            if cooling_down(&db, &self.key, &turn)? {
                continue;
            }
            activity.push(Activity {
                key: self.key.clone(),
                generation: self.generation.clone(),
                turn,
                ended,
            });
        }
        if !advanced {
            *self = Self::default();
        }
        Ok(activity)
    }

    pub(crate) fn resume_after(&mut self, activity: &Activity) {
        self.key.clone_from(&activity.key);
        self.generation.clone_from(&activity.generation);
    }
}

pub(super) struct Previous {
    turn: String,
    at: i64,
    pub outcome: String,
}

// The idle scanner and a scheduled joint reading share the same rule.
// A quiet conversation never triggers a repeat, even after a restart.
fn cooling_down(db: &Connection, key: &str, turn: &str) -> Result<bool, String> {
    Ok(last(db, key)?.is_some_and(|previous| {
        let delay = if previous.outcome == "adopted" { 60_000 } else { 300_000 };
        previous.turn == turn || crate::parity_clock::now_ms() < previous.at.saturating_add(delay)
    }))
}

pub(super) fn last(db: &Connection, key: &str) -> Result<Option<Previous>, String> {
    let installed: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='checkpoint_attempts')",
        [],|r|r.get(0)
    ).map_err(|_|STORAGE_ERROR)?;
    if !installed {
        return Ok(None);
    }
    db.query_row(
        "SELECT last_turn,at_ms,outcome FROM checkpoint_attempts WHERE conversation=?1
         ORDER BY at_ms DESC,rowid DESC LIMIT 1",
        [key],
        |r| {
            Ok(Previous {
                turn: r.get(0)?,
                at: r.get(1)?,
                outcome: r.get(2)?,
            })
        },
    )
    .optional()
    .map_err(|_| STORAGE_ERROR.into())
}

/// Record a possible charge only after the final route and capacity checks.
/// The write completes before dispatch. A lost response keeps the reservation.
pub(crate) fn submit(context: &RuntimeContext, id: &str) -> Result<(), String> {
    let db = super::try_open_write_connection(context)?;
    let changed = db
        .execute(
            "UPDATE checkpoint_attempts SET submitted_ms=?2 WHERE id=?1 AND submitted_ms IS NULL
         AND EXISTS(SELECT 1 FROM history_extraction WHERE lease=?1 AND until_ms>?2)
         AND NOT EXISTS(SELECT 1 FROM turns WHERE state='running')",
            params![id, crate::parity_clock::now_ms()],
        )
        .map_err(|_| STORAGE_ERROR)?;
    if changed != 1 {
        return Err("preparation reservation is no longer current".into());
    }
    Ok(())
}

pub(crate) struct Reservation<'a> {
    context: &'a RuntimeContext,
    id: &'a str,
    submitted: bool,
}

impl<'a> Reservation<'a> {
    pub(crate) fn reserve(
        lease: &'a super::extraction::Lease<'_>,
        captured: &str,
        day: &str,
        tokens: i64,
        cap: i64,
    ) -> Result<Option<Self>, String> {
        if tokens > cap {
            return Ok(None);
        }
        let (context, key, id) = (lease.context, lease.key, lease.id.as_str());
        let db = open_write_connection(context)?;
        // A page may have been selected before another producer acquired
        // this lease. Check again while this attempt owns the conversation.
        if cooling_down(&db, key, captured)? {
            return Ok(None);
        }
        ensure_receipts(&db).map_err(|_| STORAGE_ERROR)?;
        // This one SQLite statement serializes the aggregate and reservation.
        let count = db.execute(
            "INSERT INTO checkpoint_attempts(id,conversation,at_ms,day,reserved,last_turn)
             SELECT ?1,?2,?3,?4,?5,?7
             WHERE EXISTS(SELECT 1 FROM history_extraction
                          WHERE conversation=?2 AND lease=?1 AND until_ms>?3)
               AND NOT EXISTS(SELECT 1 FROM turns WHERE state='running')
               AND ?7=(SELECT id FROM turns WHERE conversation=?2 AND state='completed' ORDER BY rowid DESC LIMIT 1)
               AND ?5 + (SELECT coalesce(sum(coalesce(measured,reserved)),0)
                         FROM checkpoint_attempts WHERE day=?4) <= ?6",
            params![id,key,crate::parity_clock::now_ms(),day,tokens,cap,captured]
        ).map_err(|_| STORAGE_ERROR)?;
        if count == 0 {
            return Ok(None);
        }
        Ok(Some(Self {
            context,
            id,
            submitted: false,
        }))
    }

    /// A final local refusal can occur after the durable intent was written.
    /// Only the dispatch owner can prove that the provider was never polled.
    pub(crate) fn withdraw(&mut self) -> Result<(), String> {
        let db = open_write_connection(self.context)?;
        db.execute(
            "DELETE FROM checkpoint_attempts WHERE id=?1 AND measured IS NULL AND outcome='unknown'",
            [self.id],
        ).map_err(|_| STORAGE_ERROR)?;
        self.submitted = true;
        Ok(())
    }

    /// Preserve a dispatched attempt even if settlement fails.
    pub(crate) fn settle(
        &mut self,
        measured: Option<i64>,
        outcome: &str,
        sharing: Sharing,
    ) -> Result<(), String> {
        self.submitted = true;
        let db = open_write_connection(self.context)?;
        if db
            .execute(
                "UPDATE checkpoint_attempts SET measured=?2,outcome=?3,sharing_reason=?4
                 WHERE id=?1 AND submitted_ms IS NOT NULL",
                params![
                    self.id,
                    measured,
                    outcome,
                    serde_json::json!(sharing).as_str()
                ],
            )
            .map_err(|_| STORAGE_ERROR)?
            != 1
        {
            return Err(STORAGE_ERROR.into());
        }
        Ok(())
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if !self.submitted
            && open_write_connection(self.context)
                .and_then(|db| {
                    db.execute(
                        "DELETE FROM checkpoint_attempts WHERE id=?1 AND submitted_ms IS NULL",
                        [self.id],
                    )
                    .map_err(|_| STORAGE_ERROR.to_string())
                })
                .is_err()
        {
            crate::safe_eprintln!("[extraction] could not release unused preparation reservation");
        }
    }
}

#[cfg(test)]
mod receipt_tests {
    use super::*;

    #[test]
    fn preparation_receipts_preserve_unknown_legacy_submission_and_new_timing_on_restore() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE checkpoint_attempts(
             id TEXT PRIMARY KEY, conversation TEXT NOT NULL, at_ms INTEGER NOT NULL,
             day TEXT NOT NULL, reserved INTEGER NOT NULL, measured INTEGER, last_turn TEXT NOT NULL,
             outcome TEXT NOT NULL DEFAULT 'unknown');
             INSERT INTO checkpoint_attempts VALUES('earlier','group:1',1,'day',50,32,'a','ready');",
        ).unwrap();
        let legacy = snapshot(&db).unwrap();
        assert_eq!(legacy.len(), 1);
        ensure_receipts(&db).unwrap();
        ensure_receipts(&db).unwrap();
        db.execute(
            "INSERT INTO checkpoint_attempts(id,conversation,at_ms,day,reserved,last_turn,outcome,
             submitted_ms,candidate_expires_ms) VALUES('later','group:1',2,'day',60,'b','adopted',3,15)",
            [],
        ).unwrap();
        let live = snapshot(&db).unwrap();
        let target = Connection::open_in_memory().unwrap();
        restore(&target, &live).unwrap();
        let rows = target.prepare(
            "SELECT submitted_ms,candidate_expires_ms,outcome FROM checkpoint_attempts ORDER BY at_ms",
        ).unwrap().query_map([], |r| {
            Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, Option<i64>>(1)?, r.get::<_, String>(2)?))
        }).unwrap().collect::<rusqlite::Result<Vec<_>>>().unwrap();
        assert_eq!(
            rows,
            [
                (None, None, "ready".into()),
                (Some(3), Some(15), "adopted".into())
            ]
        );
    }
}
