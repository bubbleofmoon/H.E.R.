//! Digest owns its sparse source receipts and the associated effects. A
//! Harness checkpoint, producer name, timestamp or text never proves coverage.
use crate::{atomic, now_ms, MemoryStore, Reader};
use rusqlite::{params, Connection};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct DigestReceipt {
    /// Opaque, versioned original identity shared across projections.
    pub identity: String,
    pub original: Option<i64>,
    /// Position in this run's stream. Replies use their event sequence plus time.
    pub position: i64,
    pub reply_ms: Option<i64>,
    /// A skipped source is never positive evidence.
    pub gap: Option<String>,
}

pub struct DigestCoverage<'a> {
    pub extraction: &'a str,
    pub sources: &'a [DigestReceipt],
    pub expected_replies: (i64, i64),
}

#[derive(serde::Serialize)]
pub struct DigestCounts {
    originals: i64,
    replies: i64,
    gaps: i64,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JointCounts {
    submitted: i64,
    without_verified_digest: i64,
}

/// Inspect committed source receipts only. A missing table is unavailable,
/// distinct from an installed table with no receipts. Never call ensure here.
pub fn digest_counts(
    db: &Connection,
    submissions: Option<&[(String, String)]>,
) -> rusqlite::Result<(DigestCounts, Option<JointCounts>)> {
    let tx = db.unchecked_transaction()?;
    // Both reservations share a physical attempt id. Keep this match optional
    // so an unavailable reservation history cannot hide committed originals.
    let joint = submissions.and_then(|pairs| {
        tx.query_row(
            "SELECT count(*), json_group_array(json(value)) FROM json_each(?1)
             WHERE EXISTS(SELECT 1 FROM digest_reservations WHERE extraction=value->>0)
             HAVING count(*)>0",
            [serde_json::json!(pairs).to_string()],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
        )
        .ok()
    });
    let (digest, verified) = tx.query_row(
        "WITH receipts AS (
             SELECT extraction,conversation,gap,
                    original IS NOT NULL AND reply_ms IS NULL AND gap IS NULL AS examined,
                    original IS NULL AND reply_ms IS NOT NULL AND gap IS NULL AS reply
             FROM digest_coverage
         )
         SELECT count(*) FILTER (WHERE examined), count(*) FILTER (WHERE reply), count(gap),
                count(DISTINCT extraction) FILTER (WHERE examined AND (extraction,conversation)
                    IN (SELECT value->>0,value->>1 FROM json_each(?1)))
         FROM receipts",
        [joint.as_ref().map(|(_, pairs)| pairs)],
        |row| {
            let digest = DigestCounts {
                originals: row.get(0)?,
                replies: row.get(1)?,
                gaps: row.get(2)?,
            };
            Ok((digest, row.get::<_, i64>(3)?))
        },
    )?;
    let counts = joint.map(|(submitted, _)| JointCounts {
        submitted,
        without_verified_digest: submitted - verified,
    });
    Ok((digest, counts))
}

fn ensure(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS digest_coverage(
        conversation TEXT NOT NULL, identity TEXT NOT NULL, original INTEGER,
        space TEXT NOT NULL, position INTEGER NOT NULL, reply_ms INTEGER,
        extraction TEXT NOT NULL, gap TEXT, PRIMARY KEY(conversation,identity)
    ) WITHOUT ROWID;
    CREATE TABLE IF NOT EXISTS digest_reservations(
        extraction TEXT PRIMARY KEY, day TEXT NOT NULL, reserved INTEGER NOT NULL,
        measured INTEGER
    );",
    )
}

impl Reader<'_> {
    pub fn digest_seen(&self, identities: &[String]) -> rusqlite::Result<Vec<bool>> {
        ensure(self.conn)?;
        let mut stmt = self.conn.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM digest_coverage WHERE conversation=?1 AND identity=?2)",
        )?;
        identities
            .iter()
            .map(|id| stmt.query_row(params![self.key, id], |row| row.get(0)))
            .collect()
    }

    /// Called only within the memory, event, card and cursor transaction.
    pub(crate) fn record_coverage(
        &self,
        space: &str,
        coverage: &DigestCoverage<'_>,
    ) -> rusqlite::Result<bool> {
        if coverage.sources.iter().any(|s| s.original.is_some())
            && !self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM digest_reservations WHERE extraction=?1)",
                [coverage.extraction],
                |r| r.get::<_, bool>(0),
            )?
        {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        let previous = self.digest_cursor(space)?.unwrap_or_default();
        if (previous.replies_ms, previous.replies_seq) != coverage.expected_replies {
            return Ok(false);
        }
        let ids: Vec<_> = coverage
            .sources
            .iter()
            .map(|r| r.identity.clone())
            .collect();
        if self.digest_seen(&ids)?.contains(&true) {
            return Ok(false);
        }
        let mut stmt = self.conn.prepare_cached(
            "INSERT INTO digest_coverage
            (conversation,identity,original,space,position,reply_ms,extraction,gap)
            VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
        )?;
        for r in coverage.sources {
            stmt.execute(params![
                self.key,
                r.identity,
                r.original,
                space,
                r.position,
                r.reply_ms,
                coverage.extraction,
                r.gap
            ])?;
        }
        Ok(true)
    }
}

impl MemoryStore {
    /// Reserve the request's complete estimate and maximum output before any
    /// network I/O. A crash or lost meter retains the reservation for this day.
    pub fn reserve_digest(
        &self,
        day: &str,
        id: &str,
        tokens: i64,
        cap: i64,
    ) -> rusqlite::Result<bool> {
        atomic(&self.conn, |db| {
            ensure(db)?;
            let held: i64 = db.query_row(
                "SELECT coalesce(sum(reserved),0) FROM digest_reservations
                WHERE day=?1 AND measured IS NULL",
                [day],
                |r| r.get(0),
            )?;
            let used = self.digest_token_usage(day)?;
            if tokens <= 0 || cap.saturating_sub(used).saturating_sub(held) < tokens {
                return Ok(false);
            }
            Ok(db.execute(
                "INSERT INTO digest_reservations(extraction,day,reserved) VALUES(?1,?2,?3)
                ON CONFLICT DO NOTHING",
                params![id, day, tokens],
            )? == 1)
        })
    }

    /// The dispatch owner proved the provider was never polled. Never release
    /// an interrupted or unmeasured submission just because its meter is absent.
    pub fn release_digest(&self, day: &str, id: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "DELETE FROM digest_reservations WHERE day=?1 AND extraction=?2 AND measured IS NULL",
            params![day, id],
        )?;
        Ok(())
    }

    pub fn settle_digest(&self, day: &str, id: &str, tokens: i64) -> rusqlite::Result<()> {
        atomic(&self.conn, |db| {
            if db.execute(
                "UPDATE digest_reservations SET measured=?3 WHERE extraction=?1 AND day=?2
                AND measured IS NULL",
                params![id, day, tokens],
            )? == 1
            {
                db.execute(
                    "INSERT INTO digest_token_usage(day,tokens_used,updated_at) VALUES(?1,?2,?3)
                  ON CONFLICT(day) DO UPDATE SET tokens_used=tokens_used+excluded.tokens_used,
                  updated_at=excluded.updated_at",
                    params![day, tokens, now_ms()],
                )?;
            }
            Ok(())
        })
    }
}
