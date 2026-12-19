//! Per-conversation transcript. Receipt identities outlive the text and search index.

use super::{try_open_write_connection, STORAGE_ERROR};
use crate::conversation_state::{Conversation, ConversationState};
use crate::runtime::RuntimeContext;
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde_json::Value;
use sha2::{Digest, Sha256};

const RETAINED_LIMIT: i64 = 100_000;

pub(super) fn create_schema(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute_batch(
        "CREATE TABLE verbatim_state (
            conversation TEXT PRIMARY KEY,
            high_water INTEGER NOT NULL DEFAULT 0,
            retained INTEGER NOT NULL DEFAULT 0,
            uncaptured_through INTEGER NOT NULL DEFAULT 0,
            pruned_through INTEGER NOT NULL DEFAULT 0,
            cleared_through INTEGER NOT NULL DEFAULT 0,
            clear_epoch TEXT NOT NULL DEFAULT '',
            reply_epoch TEXT NOT NULL DEFAULT '',
            reset_through INTEGER NOT NULL DEFAULT 0,
            event_floor INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE verbatim_receipts (
            conversation TEXT NOT NULL, identity BLOB NOT NULL, transport BLOB,
            seq INTEGER NOT NULL, source TEXT NOT NULL,
            PRIMARY KEY(conversation,identity), UNIQUE(conversation,transport)
        ) WITHOUT ROWID;
        CREATE TABLE verbatim_messages (
            id INTEGER PRIMARY KEY, conversation TEXT NOT NULL, seq INTEGER NOT NULL,
            source TEXT NOT NULL, message_id TEXT, at_ms INTEGER NOT NULL,
            direction TEXT NOT NULL, sender_id TEXT, sender TEXT NOT NULL, text TEXT NOT NULL,
            voice_patched INTEGER NOT NULL DEFAULT 0,
            UNIQUE(conversation,seq), UNIQUE(conversation,message_id)
        );
        CREATE VIRTUAL TABLE verbatim_fts USING fts5(conversation UNINDEXED,terms);
        CREATE TRIGGER verbatim_delete AFTER DELETE ON verbatim_messages BEGIN
            DELETE FROM verbatim_fts WHERE conversation=old.conversation AND rowid=old.id;
        END;
        PRAGMA user_version=4;",
    )
}

/// The projection predates SQL. An upgrade can start in either mode or with a reply.
pub(crate) fn projection_floor(conv: &Conversation) -> i64 {
    let cursors = ["lastUnreadSeq", "lastReadThroughSeq"]
        .into_iter()
        .filter_map(|field| conv.field(field).and_then(Value::as_i64));
    let recent = conv
        .field("recentMessages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|m| m["seq"].as_i64());
    cursors
        .chain(recent)
        .chain(conv.unread().iter().filter_map(|m| m.raw_i64_seq()))
        .max()
        .unwrap_or_default()
        .max(0)
}

/// Load potentially blocking credential stores before entering the social gate. Missing
/// optional files are valid, but an unreadable or malformed source cannot be treated as empty.
pub(crate) struct Credentials {
    no_learning: bool,
    known: Vec<String>,
    retired: Vec<(usize, String)>,
}

impl Credentials {
    pub(crate) fn load(context: &RuntimeContext) -> Result<Self, String> {
        Self::load_with_material(context, None, None, None, false)
    }

    /// Deadline-bounded variant of [`Credentials::load`] using `route_redaction_material_within`.
    pub(crate) fn load_within(
        context: &RuntimeContext,
        deadline: std::time::Instant,
        social: Option<&crate::conversation_state::SocialDocument>,
    ) -> Result<Self, String> {
        Self::load_with_material(
            &context.without_read_retries(),
            Some(deadline),
            social,
            None,
            false,
        )
    }

    pub(crate) fn admission(
        context: &RuntimeContext,
        key: &str,
        mode: crate::config::Mode,
        raw: &Value,
        deadline: std::time::Instant,
        captured: Option<i64>,
    ) -> Result<(Self, Option<i64>), String> {
        let cfg = context.normalized_in_mode(raw, Some(mode))?;
        let grant = match captured {
            Some(revision) => match crate::social_state::learning_revision_within(context, &cfg, key, deadline) {
                Ok(current) => current.filter(|current| *current == revision),
                Err(error) => {
                    crate::safe_println!("[her] {key} inbound learning grant unavailable: {error}");
                    None
                }
            },
            None => None,
        };
        let credentials = Self::load_with_material(
            &context.without_read_retries(),
            Some(deadline),
            None,
            Some(raw),
            grant.is_none(),
        )?;
        Ok((credentials, grant))
    }

    fn load_with_material(
        context: &RuntimeContext,
        deadline: Option<std::time::Instant>,
        social: Option<&crate::conversation_state::SocialDocument>,
        raw: Option<&Value>,
        no_learning: bool,
    ) -> Result<Self, String> {
        if deadline.is_some_and(|dl| std::time::Instant::now() >= dl) {
            return Err("wake briefing read budget expired".to_string());
        }
        let loaded_cfg;
        let cfg = if let Some(raw) = raw {
            raw
        } else {
            loaded_cfg = match deadline {
                Some(dl) => context.load_config_document_within(dl),
                None => context.load_config_document(),
            }
            .map_err(|_| STORAGE_ERROR)?;
            &loaded_cfg
        };
        if deadline.is_some_and(|dl| std::time::Instant::now() >= dl) {
            return Err("wake briefing read budget expired".to_string());
        }
        let (mut secrets, retired) = match deadline {
            Some(dl) => crate::settings::route_redaction_material_within(context, dl)?,
            None => crate::settings::route_redaction_material(context)?,
        };
        if deadline.is_some_and(|dl| std::time::Instant::now() >= dl) {
            return Err("wake briefing read budget expired".to_string());
        }
        let loaded;
        let doc = if let Some(social) = social {
            social
        } else {
            loaded = ConversationState::for_runtime(context)
                .read_optional_document()
                .map_err(|_| STORAGE_ERROR)?;
            &loaded
        };
        doc.session_generations()?;
        secrets.extend(doc.active_tokens());
        if deadline.is_some_and(|dl| std::time::Instant::now() >= dl) {
            return Err("wake briefing read budget expired".to_string());
        }
        if let Some(file) =
            context.read_optional_text(crate::runtime::RuntimeArea::Data, "console-token")?
        {
            secrets.push(file.trim().to_owned());
        }
        if let Some(configured) = cfg["consoleToken"].as_str() {
            secrets.push(configured.trim().to_owned());
        }
        Ok(Self {
            no_learning,
            known: crate::model_view::runtime_secrets(cfg, secrets),
            retired,
        })
    }

    pub(crate) fn known(&self) -> &[String] {
        &self.known
    }

    fn protected_ranges(&self, text: &str) -> Vec<(usize, usize)> {
        // Either an active or retired credential can be a prefix of the
        // other. Both matches must refer to the original bytes.
        let mut ranges = crate::pipeline::sensitive_ranges(text, &self.known);
        ranges.extend(crate::harness::routes::retired_credential_ranges(
            text,
            &self.retired,
            None,
        ));
        ranges
    }

    pub(crate) fn mask(&self, text: &str) -> String {
        let masked = crate::activity::mask_ranges(text, self.protected_ranges(text), "***");
        crate::activity::mask_log_text(&masked, &self.known)
    }

    /// Either substitution can break the other one's literal. If the two
    /// orders disagree, merge all protected spans on the original field.
    pub(crate) fn mask_for_view(&self, text: &str, view: &Value) -> String {
        let masked = self.mask(text);
        if masked == text {
            return masked;
        }
        let filtered = crate::model_view::strip_from_model_text(text, view);
        if filtered == text
            || self.mask(&filtered) == crate::model_view::strip_from_model_text(&masked, view)
        {
            return masked;
        }
        let mut ranges = self.protected_ranges(text);
        if crate::activity::mask_ranges(text, ranges.clone(), "***") != masked {
            // Escaped JSON keys can change the source coordinates.
            // An ambiguous field has no safe excerpt.
            return crate::model_view::REDACTION.to_owned();
        }
        for item in crate::model_view::blacklist_literals(view) {
            ranges.extend(
                text.match_indices(item)
                    .map(|(start, _)| (start, start + item.len())),
            );
        }
        crate::activity::mask_ranges(text, ranges, "***")
    }

    fn label(&self, id: &str) -> String {
        if id.starts_with("her_id_") || self.mask(id) != id {
            return super::opaque_label(id, "her_id_");
        }
        id.to_owned()
    }
}

pub(crate) struct Entry<'a> {
    pub identity: &'a str,
    pub message_id: Option<&'a str>,
    pub sender_id: Option<&'a str>,
    pub sender: &'a str,
    pub text: &'a str,
    pub at_ms: i64,
    pub direction: &'static str,
}

/// Runs below the social gate. No waiting for another writer, no callbacks to other stores.
fn write<T>(
    context: &RuntimeContext,
    operation: impl FnOnce(&Transaction<'_>) -> rusqlite::Result<T>,
) -> Result<T, String> {
    let mut conn = try_open_write_connection(context)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| STORAGE_ERROR)?;
    let result = operation(&tx).map_err(|_| STORAGE_ERROR)?;
    tx.commit().map_err(|_| STORAGE_ERROR)?;
    Ok(result)
}

fn fingerprint(value: &str) -> [u8; 32] {
    Sha256::digest(value.as_bytes()).into()
}

pub(crate) fn inbound_receipt(event_key: &str) -> [u8; 32] {
    fingerprint(&format!("in:{event_key}"))
}

/// Capture only a projected receipt tied to the same turn's conversation.
/// Old user facts have no such stamp and are never retroactively numbered.
pub(crate) fn anchor_for(
    tx: &Transaction<'_>,
    turn: &str,
    seq: Option<i64>,
    identity: Option<[u8; 32]>,
    outbound: Option<&str>,
) -> Result<Option<read::Anchor>, String> {
    // The two receipt indexes lead directly to the message, even when the
    // retained set is small compared with the lifetime receipt count.
    let (column, direction, digest) = if let Some(identity) = identity {
        ("identity", "inbound", identity)
    } else if let Some(id) = outbound {
        ("transport", "outbound", fingerprint(id))
    } else {
        return Ok(None);
    };
    tx.query_row(&format!("SELECT m.seq,m.source,m.at_ms FROM turns t
        JOIN verbatim_receipts r ON r.conversation=t.conversation AND r.{column}=?3
        JOIN verbatim_messages m ON m.conversation=r.conversation AND m.seq=r.seq AND m.source=r.source
        WHERE t.id=?1 AND (?2 IS NULL OR r.seq=?2) AND m.direction=?4"),
        params![turn,seq,digest,direction],
        |row|Ok(read::Anchor{seq:row.get(0)?,source:row.get(1)?,at_ms:row.get(2)?})
    ).optional().map_err(|_|STORAGE_ERROR.into())
}

/// Recovery reads the outbox once. Reuse the read handle for all receipt checks,
/// without holding a read transaction across admission or another store.
pub(crate) struct Receipts(Option<rusqlite::Connection>);

impl Receipts {
    /// Under-gate read handle bounded by `TRY_READ_WAIT` so social writers never wait 5s.
    pub(crate) fn open(context: &RuntimeContext) -> Result<Self, String> {
        Self::open_with_wait(context, super::TRY_READ_WAIT)
    }

    /// Outside-gate recovery handle allowed to wait `BUSY_WAIT` across concurrent WAL writes.
    pub(crate) fn open_waiting(context: &RuntimeContext) -> Result<Self, String> {
        Self::open_with_wait(context, super::BUSY_WAIT)
    }

    fn open_with_wait(context: &RuntimeContext, wait: std::time::Duration) -> Result<Self, String> {
        Ok(Self(
            super::Store::inspect_read_only(context, wait)?
                .and_then(|(db, version)| (version >= 4).then_some(db)),
        ))
    }

    pub(crate) fn needs_reply(
        &self,
        key: &str,
        epoch: &str,
        identity: &str,
        transport: Option<i64>,
    ) -> Result<bool, String> {
        let Some(conn) = &self.0 else {
            return Ok(epoch.is_empty());
        };
        let id = transport.map(|v| fingerprint(&v.to_string()));
        conn.prepare_cached(
            "SELECT COALESCE((SELECT reply_epoch FROM verbatim_state WHERE conversation=?1),'')=?2
             AND NOT EXISTS(SELECT 1 FROM verbatim_receipts WHERE conversation=?1 AND identity=?3)
             AND NOT EXISTS(SELECT 1 FROM verbatim_receipts WHERE conversation=?1 AND transport=?4)"
        ).and_then(|mut stmt|stmt.query_row(params![key,epoch,fingerprint(identity),id],|r|r.get(0)))
            .map_err(|_|STORAGE_ERROR.to_string())
    }
}

pub(crate) struct Reply {
    pub seq: i64,
    pub message_id: Option<String>,
    pub text: String,
}

/// Resolve at publication under the social gate. A reset, prune or clear between
/// settlement and publication must not put old text into a fresh projection.
pub(crate) fn reply(
    context: &RuntimeContext,
    key: &str,
    batch: &str,
    idx: usize,
) -> Result<Option<Reply>, (u16, String)> {
    let Some(conn) = Receipts::open(context).map_err(|e| (503, e))?.0 else {
        return Ok(None);
    };
    conn.query_row(
        "SELECT m.seq,m.message_id,m.text FROM verbatim_receipts r
         JOIN verbatim_messages m ON r.conversation=m.conversation AND r.seq=m.seq AND r.source=m.source
         JOIN verbatim_state s ON r.conversation=s.conversation
         WHERE r.conversation=?1 AND r.identity=?2 AND m.direction='outbound' AND m.seq>s.reset_through",
        params![key,fingerprint(&format!("out:{batch}:{idx}"))],
        |row|Ok(Reply{seq:row.get(0)?,message_id:row.get(1)?,text:row.get(2)?}),
    ).optional().map_err(|_|(503,STORAGE_ERROR.into()))
}

pub(super) fn epochs(
    context: &RuntimeContext,
    key: &str,
) -> Result<Option<(String, String)>, String> {
    let Some(conn) = Receipts::open(context)?.0 else {
        return Ok(None);
    };
    conn.query_row(
        "SELECT clear_epoch,reply_epoch FROM verbatim_state WHERE conversation=?1",
        [key],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()
    .map_err(|_| STORAGE_ERROR.to_string())
}

/// Presence of a scope is sticky across prune and Clear. Never fall back to
/// a legacy projection merely because its last original is gone.
pub(crate) fn has_scope(context: &RuntimeContext, key: &str) -> Result<bool, String> {
    Ok(epochs(context, key)?.is_some())
}

pub(crate) fn has_transcript(context: &RuntimeContext, key: &str) -> Result<bool, String> {
    let Some(conn) = Receipts::open(context)?.0 else {
        return Ok(false);
    };
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM verbatim_messages WHERE conversation=?1)",
        [key],
        |row| row.get(0),
    )
    .map_err(|_| STORAGE_ERROR.to_owned())
}

/// Read-only fence for a legacy gateway or projection read across a restore.
pub(crate) fn reply_epoch(context: &RuntimeContext, key: &str) -> Result<String, String> {
    Ok(epochs(context, key)?.unwrap_or_default().1)
}

pub(crate) fn clear_epoch(context: &RuntimeContext, key: &str) -> Result<String, String> {
    Ok(epochs(context, key)?.unwrap_or_default().0)
}

/// A reply may be the first operation in its conversation. Register the scope
/// before dispatch, without allocating a number or storing intent text. A restore
/// can then fence even a receipt whose projection was still pending.
pub(crate) fn begin_reply(context: &RuntimeContext, key: &str) -> Result<String, String> {
    if let Some((_, epoch)) = epochs(context, key)? {
        return Ok(epoch);
    }
    write(context, |tx| {
        tx.execute(
            "INSERT INTO verbatim_state(conversation) VALUES(?1) ON CONFLICT DO NOTHING",
            [key],
        )?;
        tx.query_row(
            "SELECT reply_epoch FROM verbatim_state WHERE conversation=?1",
            [key],
            |r| r.get(0),
        )
    })
}

/// The send outbox is durable before this step. Re-running it can only publish an
/// existing confirmation. It never contacts the transport or creates a new batch.
pub(crate) fn confirmed_reply(
    context: &RuntimeContext,
    key: &str,
    epoch: &str,
    entry: Entry<'_>,
) -> Result<(), String> {
    let credentials = Credentials::load(context)?;
    let _gate = crate::conversation_state::try_acquire(context).map_err(|_| STORAGE_ERROR)?;
    if epochs(context, key)?.unwrap_or_default().1 != epoch {
        return Ok(());
    }
    let doc = ConversationState::for_runtime(context)
        .read_optional_document()
        .map_err(|_| STORAGE_ERROR)?;
    let floor = doc
        .conversation(key)
        .as_ref()
        .map(projection_floor)
        .unwrap_or_default();
    record(context, key, floor, &credentials, entry)?;
    Ok(())
}

pub(crate) fn check_writer(context: &RuntimeContext) -> Result<(), String> {
    let mut conn = try_open_write_connection(context)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| STORAGE_ERROR)?;
    tx.rollback().map_err(|_| STORAGE_ERROR.into())
}

/// The session fence and transcript cutover share one immediate transaction.
/// A reset can be the first write after upgrade.
pub(crate) fn reset_in_tx(
    tx: &Transaction<'_>,
    key: &str,
    floor: i64,
    clear: Option<(&str, &[String])>,
) -> rusqlite::Result<()> {
    super::extraction::invalidate(tx, Some(key))?;
    tx.execute(
        "INSERT INTO verbatim_state(conversation,high_water,uncaptured_through,reset_through)
         VALUES(?1,?2,?2,?2) ON CONFLICT(conversation) DO UPDATE SET
         uncaptured_through=CASE WHEN high_water=0 THEN ?2 ELSE uncaptured_through END,
         high_water=max(high_water,?2), reset_through=max(high_water,?2)",
        params![key, floor],
    )?;
    if let Some((epoch, pending)) = clear {
        let mut retire = tx.prepare(
            "INSERT INTO verbatim_receipts(conversation,identity,transport,seq,source)
             VALUES(?1,?2,?3,0,'') ON CONFLICT DO NOTHING",
        )?;
        let prefix = format!("{key}|message:");
        for id in pending {
            retire.execute(params![
                key,
                fingerprint(&format!("in:{id}")),
                id.strip_prefix(&prefix).map(fingerprint)
            ])?;
        }
        tx.execute("DELETE FROM verbatim_messages WHERE conversation=?1", [key])?;
        tx.execute("UPDATE verbatim_state SET clear_epoch=?2, reply_epoch=?2, cleared_through=high_water, retained=0,
            event_floor=coalesce((SELECT max(e.seq) FROM events e JOIN sessions s ON s.id=e.session_id
              WHERE s.conversation=?1),0) WHERE conversation=?1",params![key,epoch])?;
    }
    Ok(())
}

pub(crate) fn global_reset_in_tx(
    tx: &Transaction<'_>,
    floors: &std::collections::BTreeMap<String, i64>,
) -> rusqlite::Result<()> {
    super::extraction::invalidate(tx, None)?;
    for (key, &floor) in floors {
        tx.execute(
            "INSERT INTO verbatim_state(conversation,high_water,uncaptured_through,reset_through)
             VALUES(?1,?2,?2,?2) ON CONFLICT(conversation) DO UPDATE SET
             uncaptured_through=CASE WHEN high_water=0 THEN max(uncaptured_through,?2) ELSE uncaptured_through END,
             high_water=max(high_water,?2), reset_through=max(high_water,?2)",
            params![key, floor],
        )?;
    }
    tx.execute(
        "UPDATE verbatim_state SET reset_through=high_water WHERE reset_through<high_water",
        [],
    )?;
    Ok(())
}

pub(crate) fn record(
    context: &RuntimeContext,
    key: &str,
    floor: i64,
    credentials: &Credentials,
    entry: Entry<'_>,
) -> Result<Option<i64>, String> {
    let transport = entry.message_id.map(str::trim).filter(|id| !id.is_empty());
    let message_id = transport.map(|id| credentials.label(id));
    let sender_id = entry.sender_id.map(|id| credentials.mask(id));
    let safe = Entry {
        message_id: message_id.as_deref(),
        sender_id: sender_id.as_deref(),
        sender: &credentials.mask(entry.sender),
        text: &credentials.mask(entry.text),
        ..entry
    };
    let terms = her_memory::segment(safe.text).join(" ");
    write(context, |tx| {
        let seq = insert(tx, key, floor, &safe, transport.map(fingerprint), &terms)?;
        if credentials.no_learning {
            if let Some(position) = seq {
                exclude(tx, key, position)?;
            }
        }
        Ok(seq)
    })
}

/// A later permission change cannot turn a previously temporary message into evidence.
pub(super) fn exclude(tx: &Transaction<'_>, key: &str, seq: i64) -> rusqlite::Result<()> {
    create_digest_excluded(tx)?;
    tx.execute(
        "INSERT INTO digest_excluded VALUES(?1,?2) ON CONFLICT DO NOTHING",
        params![key, seq],
    )?;
    Ok(())
}

fn create_digest_excluded(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS digest_excluded(
            conversation TEXT NOT NULL, seq INTEGER NOT NULL, PRIMARY KEY(conversation,seq)
         ) WITHOUT ROWID",
    )
}

/// Both callers bind the conversation at ?1 and supply a fixed SQL expression
/// for the original position. The restore cutoff is independent of visibility.
pub(super) fn excluded_original_sql(db: &Connection, position: &str) -> rusqlite::Result<String> {
    let mut predicate = format!(
        "EXISTS(SELECT 1 FROM verbatim_state WHERE conversation=?1
          AND cleared_through>0 AND {position}<=cleared_through)"
    );
    if db.table_exists(Some("main"), "digest_cleared_originals")? {
        predicate.push_str(&format!(
            " OR EXISTS(SELECT 1 FROM digest_cleared_originals WHERE conversation=?1
              AND {position}<=through_seq)"
        ));
    }
    if db.table_exists(Some("main"), "digest_excluded")? {
        predicate.push_str(&format!(
            " OR EXISTS(SELECT 1 FROM digest_excluded WHERE conversation=?1 AND seq={position})"
        ));
    }
    Ok(predicate)
}

/// Called with a bound conversation at ?1 and the candidate event aliased as e.
pub(super) fn cleared_reply_sql(db: &Connection) -> rusqlite::Result<String> {
    let mut predicate = String::from(
        "e.seq <= coalesce((SELECT event_floor FROM verbatim_state WHERE conversation=?1),0)",
    );
    if db.table_exists(Some("main"), "digest_cleared_replies")? {
        predicate.push_str(
            " OR EXISTS(SELECT 1 FROM digest_cleared_replies
              WHERE conversation=?1 AND turn_id=e.turn_id AND seq=e.seq)",
        );
    }
    Ok(predicate)
}

fn insert(
    tx: &Transaction<'_>,
    key: &str,
    floor: i64,
    entry: &Entry<'_>,
    transport: Option<[u8; 32]>,
    terms: &str,
) -> rusqlite::Result<Option<i64>> {
    let identity = fingerprint(entry.identity);
    let previous:Option<i64> = tx.query_row(
        "SELECT seq FROM verbatim_receipts WHERE conversation=?1 AND identity=?2
         UNION ALL SELECT seq FROM verbatim_receipts WHERE conversation=?1 AND transport=?3 LIMIT 1",
        params![key, identity, transport], |row| row.get(0),
    ).optional()?;
    if let Some(seq) = previous {
        let reset: i64 = tx.query_row(
            "SELECT reset_through FROM verbatim_state WHERE conversation=?1",
            [key],
            |r| r.get(0),
        )?;
        return Ok((seq > reset).then_some(seq));
    }
    let (seq, retained): (i64, i64) = tx.query_row(
        "INSERT INTO verbatim_state(conversation,high_water,retained,uncaptured_through)
         VALUES(?1,?2+1,1,?2) ON CONFLICT(conversation) DO UPDATE SET
         uncaptured_through=CASE WHEN high_water=0 THEN ?2 ELSE uncaptured_through END,
         high_water=max(high_water,?2)+1, retained=retained+1 RETURNING high_water,retained",
        params![key, floor],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let source = crate::turn_ledger::mint_id("");
    tx.execute(
        "INSERT INTO verbatim_receipts(conversation,identity,transport,seq,source)
                VALUES(?1,?2,?3,?4,?5)",
        params![key, identity, transport, seq, source],
    )?;
    tx.execute("INSERT INTO verbatim_messages(conversation,seq,source,message_id,at_ms,direction,sender_id,sender,text)
                VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        params![key,seq,source,entry.message_id,entry.at_ms,entry.direction,entry.sender_id,entry.sender,entry.text])?;
    tx.execute(
        "INSERT INTO verbatim_fts(rowid,conversation,terms) VALUES(?1,?2,?3)",
        params![tx.last_insert_rowid(), key, terms],
    )?;
    if retained > RETAINED_LIMIT {
        let removed: i64 = tx.query_row(
            "SELECT seq FROM verbatim_messages WHERE conversation=?1 ORDER BY seq LIMIT 1 OFFSET ?2",
            params![key, retained - RETAINED_LIMIT - 1], |row| row.get(0),
        )?;
        tx.execute(
            "DELETE FROM verbatim_messages WHERE conversation=?1 AND seq<=?2",
            params![key, removed],
        )?;
        tx.execute(
            "UPDATE verbatim_state SET pruned_through=?2,retained=?3 WHERE conversation=?1",
            params![key, removed, RETAINED_LIMIT],
        )?;
    }
    Ok(Some(seq))
}

pub(crate) fn patch_voice(
    context: &RuntimeContext,
    key: &str,
    seq: i64,
    inbound_key: &str,
    label: &str,
    credentials: &Credentials,
) -> Result<bool, String> {
    let identity = fingerprint(&format!("in:{inbound_key}"));
    write(context, |tx| {
        let current: Option<(i64, String)> = tx
            .query_row(
                "SELECT m.id,m.text FROM verbatim_messages m JOIN verbatim_receipts r
             ON m.conversation=r.conversation AND m.seq=r.seq AND m.source=r.source
             WHERE m.conversation=?1 AND m.seq=?2 AND r.identity=?3 AND m.voice_patched=0",
                params![key, seq, identity],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((id, text)) = current else {
            return Ok(false);
        };
        if !text.contains("[语音]") {
            return Ok(false);
        }
        let safe = credentials.mask(&crate::voice_stt::apply(&text, label));
        let terms = her_memory::segment(&safe).join(" ");
        tx.execute(
            "UPDATE verbatim_messages SET text=?1,voice_patched=1 WHERE conversation=?2 AND id=?3",
            params![safe, key, id],
        )?;
        if tx.execute(
            "UPDATE verbatim_fts SET terms=?1 WHERE conversation=?2 AND rowid=?3",
            params![terms, key, id],
        )? != 1
        {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        Ok(true)
    })
}

#[cfg(test)]
mod tests;

pub(crate) mod read;
pub(crate) mod restore;
