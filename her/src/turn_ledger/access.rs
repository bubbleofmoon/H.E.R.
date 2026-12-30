//! Access reset receipts share the transaction and sequence of the reset they prove.
//! The caller serializes policy writers. This module takes only the ledger writer.
use super::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

pub(super) const IDENTITY: &str = "access-ledger";
const CONFLICT: &str = "access ledger evidence conflict";
pub(crate) type Metadata = BTreeMap<String, String>;
pub(crate) type Hold = (String, String, i64);
pub(crate) type TurnId = (String, String, String);

#[derive(Default, Debug, Serialize, Deserialize)]
pub(crate) struct Inventory {
    pub ledger: String,
    pub turns: Vec<TurnId>,
    pub holds: Vec<Hold>,
}

#[derive(Deserialize, Serialize)]
struct Receipt {
    ledger: String,
    seq: i64,
    digest: String,
    row: String,
}

fn digest(value: &Value) -> String {
    format!("{:x}", Sha256::digest(value.to_string().as_bytes()))
}

pub(crate) fn valid_id(id: &str, prefix: &str) -> bool {
    id.strip_prefix(prefix).is_some_and(|tail| {
        tail.len() == 24
            && tail
                .bytes()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    })
}

fn row_digest(conn: &Connection, seq: i64, scope: &str) -> Result<String, String> {
    conn.query_row(
        "SELECT at,why,policy,mode FROM turn_ledger_resets WHERE seq=?1 AND key=?2",
        params![seq, scope],
        |r| {
            Ok(digest(&json!([
                r.get::<_, i64>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?
            ])))
        },
    )
    .map_err(|_| CONFLICT.into())
}

fn verify(conn: &Connection, ledger: &str, scope: &str, raw: &str) -> Result<Receipt, String> {
    let proof: Receipt = serde_json::from_str(raw).map_err(|_| CONFLICT)?;
    if proof.ledger != ledger || proof.seq <= 0 || proof.row != row_digest(conn, proof.seq, scope)?
    {
        return Err(CONFLICT.into());
    }
    Ok(proof)
}

pub(super) fn metadata(conn: &Connection) -> Result<Metadata, String> {
    let mut q = conn
        .prepare("SELECT key,value FROM turn_ledger_meta WHERE key=?1 OR key GLOB 'access-reset/*'")
        .map_err(db_err)?;
    let rows = q
        .query_map([IDENTITY], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(db_err)?;
    rows.collect::<Result<_, _>>().map_err(db_err)
}

fn validate_metadata_with(
    values: &Metadata,
    lookup: impl Fn(i64, &str) -> Result<String, String>,
) -> Result<(), String> {
    if values.is_empty() {
        return Ok(());
    }
    let ledger = values
        .get(IDENTITY)
        .filter(|id| valid_id(id, "ledger-"))
        .ok_or(CONFLICT)?;
    let mut seen = HashSet::new();
    for (key, value) in values {
        if key != IDENTITY {
            let (operation, scope) = key
                .strip_prefix("access-reset/")
                .and_then(|s| s.split_once('/'))
                .ok_or(CONFLICT)?;
            if !valid_id(operation, "access-") {
                return Err(CONFLICT.into());
            }
            let proof: Receipt = serde_json::from_str(value).map_err(|_| CONFLICT)?;
            if proof.ledger != *ledger
                || proof.seq <= 0
                || proof.row != lookup(proof.seq, scope)?
                || !seen.insert(proof.seq)
            {
                return Err(CONFLICT.into());
            }
        }
    }
    Ok(())
}

pub(super) fn validate_metadata(conn: &Connection, values: &Metadata) -> Result<(), String> {
    validate_metadata_with(values, |seq, scope| row_digest(conn, seq, scope))
}

pub(super) fn validate_metadata_snapshot(snapshot: &LiveSnapshot) -> Result<(), String> {
    validate_metadata_with(&snapshot.access, |seq, scope| {
        let row = snapshot
            .resets
            .iter()
            .find(|(s, _, k, _, _, _)| *s == seq && k == scope)
            .ok_or(CONFLICT)?;
        Ok(digest(&json!([row.1, row.3, row.4, row.5])))
    })
}

pub(super) fn restore_metadata(tx: &Transaction<'_>, values: &Metadata) -> Result<(), String> {
    validate_metadata(tx, values)?;
    for (key, value) in values {
        tx.execute(
            "INSERT INTO turn_ledger_meta(key,value) VALUES(?1,?2)",
            params![key, value],
        )
        .map_err(db_err)?;
    }
    Ok(())
}

fn holds(conn: &Connection) -> Result<Vec<Hold>, String> {
    let mut q = conn
        .prepare("SELECT conversation,event_key,at FROM turn_ledger_held ORDER BY id")
        .map_err(db_err)?;
    let rows = q
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .map_err(db_err)?;
    rows.collect::<Result<_, _>>().map_err(db_err)
}

fn identity(conn: &Connection) -> Result<Option<String>, String> {
    conn.query_row(
        "SELECT value FROM turn_ledger_meta WHERE key=?1",
        [IDENTITY],
        |r| r.get(0),
    )
    .optional()
    .map_err(db_err)
}

pub(crate) struct ArchiveEvidence {
    pub(crate) inventory: Inventory,
    pub(crate) live: BTreeMap<String, String>,
}

pub(crate) fn archived(
    context: &RuntimeContext,
    generations: &BTreeMap<String, String>,
) -> Result<Option<ArchiveEvidence>, String> {
    let Some(conn) = crate::harness::store::open_revocation_ledger(context)? else {
        return Ok(None);
    };
    // Capture the requested sessions and ledger rows from the same
    // read-only archive snapshot, before reinstating the live ledger.
    let tx = conn.unchecked_transaction().map_err(db_err)?;
    let ledger = match identity(&tx)? {
        Some(id) if valid_id(&id, "ledger-") => id,
        None => mint_id("ledger-"),
        Some(_) => return Err(CONFLICT.into()),
    };
    let inventory = Inventory {
        ledger,
        turns: turn_ids(&tx)?,
        holds: holds(&tx)?,
    };
    let live = if generations.is_empty() {
        BTreeMap::new()
    } else {
        crate::harness::store::Store::sessions_on(&tx, generations)?
    };
    tx.commit().map_err(db_err)?;
    Ok(Some(ArchiveEvidence { inventory, live }))
}

pub(crate) fn destination(metadata: &mut Metadata) -> Result<String, String> {
    if metadata.is_empty() {
        metadata.insert(IDENTITY.into(), mint_id("ledger-"));
    }
    metadata
        .get(IDENTITY)
        .filter(|v| valid_id(v, "ledger-"))
        .cloned()
        .ok_or_else(|| CONFLICT.into())
}

pub(crate) fn inventory(context: &RuntimeContext, bound: bool) -> Result<Inventory, String> {
    let mut conn = if bound {
        crate::harness::store::try_open_existing_ledger_writer(context)?
    } else {
        crate::harness::store::try_open_write_connection(context)?
    };
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_err)?;
    let ledger = match identity(&tx)? {
        Some(id) if valid_id(&id, "ledger-") => id,
        None if !bound && metadata(&tx)?.is_empty() => {
            let id = mint_id("ledger-");
            tx.execute(
                "INSERT INTO turn_ledger_meta(key,value) VALUES(?1,?2)",
                params![IDENTITY, id],
            )
            .map_err(db_err)?;
            id
        }
        _ => return Err(CONFLICT.into()),
    };
    let turns = turn_ids(&tx)?;
    let holds = holds(&tx)?;
    tx.commit().map_err(db_err)?;
    Ok(Inventory {
        ledger,
        turns,
        holds,
    })
}

fn turn_ids(conn: &Connection) -> Result<Vec<TurnId>, String> {
    let mut q = conn
        .prepare(
            "SELECT key,id,epoch FROM turn_ledger_turns
             WHERE state IN ('begun','attempted','running','paused') ORDER BY begun_order",
        )
        .map_err(db_err)?;
    let rows = q
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .map_err(db_err)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(db_err)
}

pub(crate) fn read_only_prior(
    context: &RuntimeContext,
) -> Result<Option<(Vec<Hold>, i64)>, String> {
    let Some(conn) = crate::harness::store::open_revocation_ledger(context)? else {
        return Ok(None);
    };
    let tx = conn.unchecked_transaction().map_err(db_err)?;
    let prior_holds = holds(&tx)?;
    let max_order: i64 = tx
        .query_row(
            "SELECT COALESCE(MAX(begun_order), 0) FROM turn_ledger_turns",
            [],
            |r| r.get(0),
        )
        .map_err(db_err)?;
    tx.commit().map_err(db_err)?;
    Ok(Some((prior_holds, max_order)))
}

pub(crate) fn has_replacement_turn(
    context: &RuntimeContext,
    ledger: &str,
    key: &str,
    original_epoch: &str,
    after_begun_order: i64,
) -> Result<bool, String> {
    let Some(conn) = crate::harness::store::open_revocation_ledger(context)? else {
        return Err(CONFLICT.into());
    };
    let tx = conn.unchecked_transaction().map_err(db_err)?;
    if identity(&tx)?.as_deref() != Some(ledger) {
        return Err(CONFLICT.into());
    }
    let exists: bool = tx
        .query_row(
            "SELECT EXISTS(
                SELECT 1 FROM turn_ledger_turns
                WHERE key=?1 AND begun_order > ?2 AND epoch != ?3
            )",
            params![key, after_begun_order, original_epoch],
            |r| r.get(0),
        )
        .map_err(db_err)?;
    tx.commit().map_err(db_err)?;
    Ok(exists)
}

pub(crate) struct Boundary<'a> {
    pub operation: &'a str,
    pub scope: &'a str,
    pub entry: &'a Value,
    pub policy: Option<&'a Value>,
    pub holds: &'a [Hold],
    pub reset: bool,
    pub safe: bool,
}

impl Boundary<'_> {
    fn matches(&self, key: &str) -> bool {
        is_reset_match(
            self.scope,
            self.policy,
            self.entry["mode"].as_str(),
            key,
        )
    }

    fn intent(&self) -> String {
        digest(&json!([
            self.operation,
            self.scope,
            self.entry["id"],
            self.entry["before"],
            self.entry["after"],
            self.entry["why"],
            self.entry["mode"]
        ]))
    }
}

pub(crate) fn commit(
    context: &RuntimeContext,
    ledger: &str,
    boundaries: &[Boundary<'_>],
) -> Result<BTreeMap<String, i64>, String> {
    let mut conn = crate::harness::store::try_open_existing_ledger_writer(context)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_err)?;
    if identity(&tx)?.as_deref() != Some(ledger) {
        return Err(CONFLICT.into());
    }
    let mut cutoffs = BTreeMap::<String, i64>::new();
    let mut missing = Vec::new();
    let mut seen = HashSet::new();
    let mut expected = BTreeSet::new();
    let mut note = |key: &str, seq| {
        if key != POLICY_RESET {
            cutoffs
                .entry(key.to_owned())
                .and_modify(|v| *v = (*v).min(seq))
                .or_insert(seq);
        }
    };
    for b in boundaries {
        expected.extend(b.holds.iter().cloned());
        let key = format!("access-reset/{}/{}", b.operation, b.scope);
        let existing: Option<String> = tx
            .query_row(
                "SELECT value FROM turn_ledger_meta WHERE key=?1",
                [&key],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_err)?;
        if let Some(raw) = existing {
            let proof = verify(&tx, ledger, b.scope, &raw)?;
            if proof.digest != b.intent() || !seen.insert(proof.seq) {
                return Err(CONFLICT.into());
            }
            note(b.scope, proof.seq);
        } else if b.reset {
            if !b.safe {
                return Err(CONFLICT.into());
            }
            missing.push((key, b));
        }
    }
    let current = holds(&tx)?;
    for h in &current {
        if missing.iter().any(|(_, b)| b.matches(&h.0)) && !expected.contains(h) {
            return Err(CONFLICT.into());
        }
    }
    for (key, event, at) in expected {
        let mut found = current.iter().filter(|h| h.0 == key && h.1 == event);
        if let Some(h) = found.next() {
            if h.2 != at || found.next().is_some() {
                return Err(CONFLICT.into());
            }
            record_ended_hold_in_tx(&tx, &key, &[event])?;
        } else {
            let ended: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM turn_ledger_ended_holds WHERE conversation=?1 AND event_key=?2)",
                params![key,event], |r| r.get(0)).map_err(db_err)?;
            if !ended {
                return Err(CONFLICT.into());
            }
        }
    }
    for (key, b) in missing {
        let at = now_ms();
        bump_min_record_at(&tx, at)?;
        let policy = (b.scope == POLICY_RESET).then_some(b.policy).flatten();
        let mode = policy.and_then(|_| b.entry["mode"].as_str());
        let seq = apply_reset_in_tx(&tx, at, b.scope, b.entry["why"].as_str(), policy, mode)?;
        let receipt = Receipt {
            ledger: ledger.into(),
            seq,
            digest: b.intent(),
            row: row_digest(&tx, seq, b.scope)?,
        };
        let raw = serde_json::to_string(&receipt).map_err(|_| CONFLICT)?;
        tx.execute(
            "INSERT INTO turn_ledger_meta(key,value) VALUES(?1,?2)",
            params![key, raw],
        )
        .map_err(db_err)?;
        note(b.scope, seq);
    }
    tx.commit().map_err(db_err)?;
    Ok(cutoffs)
}

pub(crate) fn settle(
    context: &RuntimeContext,
    turn: &TurnId,
    cutoff: Option<i64>,
    why: &str,
) -> Result<(), String> {
    let (key, id, epoch) = turn;
    let recorder = Recorder::attach(context, id, key);
    recorder.end_checked(
        crate::harness::store::try_open_existing_ledger_writer(context)?,
        "cancelled",
        why,
        "cancel-requested",
        None,
        Some((epoch, cutoff)),
    )?;
    let conn = crate::harness::store::open_revocation_ledger(context)?.ok_or(CONFLICT)?;
    let current = load_turns_from_conn(&conn, Some(("id=?1", id)))?;
    if !current.first().is_some_and(|t| t.state.is_final()) {
        return Err(CONFLICT.into());
    }
    Ok(())
}
