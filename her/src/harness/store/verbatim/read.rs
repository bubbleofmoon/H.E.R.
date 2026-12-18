//! Conversation-bound reader. Session authority and the current model view belong to the caller.
use crate::runtime::RuntimeContext;
use serde_json::Value;

#[cfg(test)]
pub(super) static TEST_PINNED_ANCHOR_QUERIES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
std::thread_local! {
    pub(super) static AFTER_PINNED_ANCHOR_HOOK: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        const { std::cell::RefCell::new(None) };
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Message {
    pub seq: i64,
    pub source: String,
    pub message_id: Option<String>,
    pub at_ms: i64,
    pub direction: String,
    pub sender_id: Option<String>,
    pub sender: String,
    pub text: String,
}

/// A local sequence alone cannot identify a message across a full restore.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Anchor {
    pub seq: i64,
    pub source: String,
    pub at_ms: i64,
}

impl Message {
    pub(crate) fn anchor(&self) -> Anchor {
        Anchor {
            seq: self.seq,
            source: self.source.clone(),
            at_ms: self.at_ms,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Availability {
    pub uncaptured: bool,
    pub pruned: bool,
    pub cleared: bool,
    pub missing: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Detail {
    Found(Message),
    Unavailable(Availability),
    LegacyMiss,
}

#[derive(Debug, Default)]
pub(crate) struct Window {
    pub messages: Vec<Message>,
    pub earliest: Option<i64>,
    pub availability: Availability,
}

use super::{fingerprint, Credentials, STORAGE_ERROR};
use rusqlite::{params, Connection, OptionalExtension, Row};

const SELECT: &str = "SELECT m.seq,m.source,m.message_id,m.at_ms,m.direction,m.sender_id,m.sender,m.text FROM verbatim_messages m";
// Verify the original private sender before display masking can make two
// different peers look identical. Outbound receipts already bind the target.
// A conflicting transport receipt still blocks every remote fallback.
const SCOPED_ROW: &str = "m.conversation=?1 AND (
    m.direction='outbound' OR ?1 NOT LIKE 'private:%' OR ?1='private:'||m.sender_id)";
const INVALID: &str = "invalid history selector";

pub(crate) struct Reader<'a> {
    history: super::super::WakeHistory,
    key: &'a str,
    view: &'a Value,
    credentials: Credentials,
}

#[derive(Default)]
struct Bounds {
    earliest: Option<i64>,
    uncaptured: i64,
    pruned: i64,
    cleared: i64,
    clear_epoch: String,
}

impl Bounds {
    fn load(conn: &Connection, key: &str) -> rusqlite::Result<Self> {
        conn.query_row(
            &format!(
                "SELECT (SELECT min(m.seq) FROM verbatim_messages m WHERE {SCOPED_ROW}),
                uncaptured_through,pruned_through,cleared_through,clear_epoch
                FROM verbatim_state WHERE conversation=?1"
            ),
            [key],
            |r| {
                Ok(Self {
                    earliest: r.get(0)?,
                    uncaptured: r.get(1)?,
                    pruned: r.get(2)?,
                    cleared: r.get(3)?,
                    clear_epoch: r.get(4)?,
                })
            },
        )
        .optional()
        .map(Option::unwrap_or_default)
    }

    fn availability(&self, from: i64, to: i64) -> Availability {
        Availability {
            cleared: from <= self.cleared,
            uncaptured: from <= self.uncaptured && to > self.cleared
                || (self.earliest.is_none() && self.clear_epoch.is_empty()),
            pruned: from <= self.pruned && to > self.uncaptured.max(self.cleared),
            missing: false,
        }
    }
}

/// Existing projection and gateway adapters call this before dispatch and again at
/// delivery. Unknown transport IDs are legitimate legacy misses only before a clear.
pub(crate) fn available(
    context: &RuntimeContext,
    key: &str,
    transport: Option<&str>,
    sequence: Option<i64>,
) -> Result<bool, String> {
    let reader = Reader::open(context, key, &Value::Null)?;
    if let Some(seq) = sequence.filter(|seq| *seq > 0) {
        if matches!(reader.sequence(seq)?,Detail::Unavailable(v) if v.cleared || v.pruned) {
            return Ok(false);
        }
    }
    if let Some(id) = transport.filter(|id| !id.trim().is_empty()) {
        return Ok(!matches!(reader.transport(id)?, Detail::Unavailable(_)));
    }
    Ok(true)
}

impl<'a> Reader<'a> {
    /// Use a fresh reader at each delivery, passing the caller's already merged blacklist.
    /// Every selector reads the boundary and its own rows in one short SQLite snapshot.
    pub(crate) fn open(
        context: &RuntimeContext,
        key: &'a str,
        view: &'a Value,
    ) -> Result<Self, String> {
        Self::open_within(context, key, view, None)
    }

    /// Deadline-bounded variant of [`Reader::open`].
    pub(crate) fn open_within(
        context: &RuntimeContext,
        key: &'a str,
        view: &'a Value,
        deadline: Option<std::time::Instant>,
    ) -> Result<Self, String> {
        Self::for_wake(context, key, view, deadline, None, None)
    }

    pub(crate) fn for_wake(
        context: &RuntimeContext,
        key: &'a str,
        view: &'a Value,
        deadline: Option<std::time::Instant>,
        history: Option<super::super::WakeHistory>,
        social: Option<&crate::conversation_state::SocialDocument>,
    ) -> Result<Self, String> {
        if deadline.is_some_and(|dl| std::time::Instant::now() >= dl) {
            return Err("wake briefing read budget expired".into());
        }
        let credentials = match deadline {
            Some(dl) => Credentials::load_within(context, dl, social)?,
            None => Credentials::load(context)?,
        };
        if deadline.is_some_and(|dl| std::time::Instant::now() >= dl) {
            return Err("wake briefing read budget expired".into());
        }
        let history = match history {
            Some(history) => history,
            None => super::super::WakeHistory::inspect(context, deadline)?,
        };
        if deadline.is_some_and(|dl| std::time::Instant::now() >= dl) {
            return Err("wake briefing read budget expired".into());
        }
        Ok(Self {
            history,
            key,
            view,
            credentials,
        })
    }

    /// The Checkpoint must refer to this reader's conversation and requested generation.
    pub(crate) fn checkpoint_summary(
        &self,
        generation: &str,
        deadline: Option<std::time::Instant>,
    ) -> Result<Option<(String, Vec<Anchor>)>, String> {
        super::super::Store::latest_checkpoint_summary_within(
            &self.history,
            self.key,
            generation,
            deadline,
        )
    }

    /// Keep the same credential snapshot for Material without retaining
    /// the history connection across ranking or model waits.
    pub(crate) fn into_credentials(self) -> Credentials {
        self.credentials
    }

    /// Credentials and configured literals may cross field boundaries. A
    /// generic assignment or a path belongs only to the field it appears in.
    /// Preserve original byte offsets until the prompt has split the fields.
    pub(crate) fn cue_visibility(
        &self,
        text: &str,
        fields: impl IntoIterator<Item = std::ops::Range<usize>>,
        deadline: Option<std::time::Instant>,
    ) -> Option<String> {
        let expired = || deadline.is_some_and(|dl| std::time::Instant::now() >= dl);
        let known = self.credentials.known();
        let mut ranges = crate::harness::routes::retired_credential_ranges(
            text,
            &self.credentials.retired,
            deadline,
        );
        if expired() {
            return None;
        }
        ranges.extend(crate::activity::session_token_ranges(text, known));
        for field in fields {
            if expired() {
                return None;
            }
            let raw = &text[field.clone()];
            if raw.contains('"')
                && crate::activity::mask_log_text(raw, known)
                    != crate::activity::mask_session_tokens(raw, known)
            {
                // Decoded JSON has no reliable offsets in the original field.
                ranges.push((field.start, field.end));
                continue;
            }
            ranges.extend(
                crate::pipeline::sensitive_ranges(raw, &[])
                    .into_iter()
                    .map(|(start, end)| (field.start + start, field.start + end)),
            );
        }
        let mut visible = text.to_owned();
        for (i, (start, end)) in ranges.into_iter().enumerate() {
            if i.is_multiple_of(64) && expired() {
                return None;
            }
            visible.replace_range(start..end, &" ".repeat(end - start));
        }
        for literal in crate::model_view::blacklist_literals(self.view).chain([
            crate::model_view::REDACTION,
            "[REDACTED]",
            "***",
        ]) {
            if expired() {
                return None;
            }
            let spaces = " ".repeat(literal.len());
            for (i, (start, _)) in text.match_indices(literal).enumerate() {
                if i.is_multiple_of(64) && expired() {
                    return None;
                }
                visible.replace_range(start..start + literal.len(), &spaces);
            }
        }
        (!expired()).then_some(visible)
    }

    pub(crate) fn visible(&self, text: &str) -> String {
        crate::model_view::strip_from_model_text(
            &self.credentials.mask_for_view(text, self.view),
            self.view,
        )
    }

    fn message(&self, r: &Row<'_>) -> rusqlite::Result<Message> {
        let visible = |text: String| self.visible(&text);
        Ok(Message {
            seq: r.get(0)?,
            source: r.get(1)?,
            message_id: r.get::<_, Option<String>>(2)?.map(|id| {
                if id.starts_with("her_id_") {
                    id
                } else {
                    visible(self.credentials.label(&id))
                }
            }),
            at_ms: r.get(3)?,
            direction: r.get(4)?,
            sender_id: r.get::<_, Option<String>>(5)?.map(visible),
            sender: visible(r.get(6)?),
            text: visible(r.get(7)?),
        })
    }

    /// Reacquire exactly the original rows in the supplied order. A gap
    /// remains a gap even when the same number exists in a restored database.
    pub(crate) fn pinned(&self, links: &[Anchor]) -> Result<Window, String> {
        self.pinned_within(links, None)
    }

    /// Deadline-bounded variant of [`Reader::pinned`] protecting bounds + anchor lookup via
    /// [`her_memory::SqlDeadlineGuard`].
    pub(crate) fn pinned_within(
        &self,
        links: &[Anchor],
        deadline: Option<std::time::Instant>,
    ) -> Result<Window, String> {
        if deadline.is_some_and(|dl| std::time::Instant::now() >= dl) {
            return Err("wake briefing read budget expired".into());
        }
        let Some(conn) = self.history.verbatim() else {
            return Ok(Window::uncaptured());
        };
        let guard = match deadline {
            Some(dl) => Some(
                her_memory::SqlDeadlineGuard::arm(conn, dl)
                    .map_err(|_| "wake briefing read budget expired".to_string())?,
            ),
            None => None,
        };
        let res = (|| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|_| STORAGE_ERROR.to_string())?;
            let bounds = Bounds::load(&tx, self.key).map_err(|_| STORAGE_ERROR.to_string())?;
            self.pinned_window_within(&tx, &bounds, links, deadline)
        })();
        if guard.is_some_and(her_memory::SqlDeadlineGuard::finish)
            || deadline.is_some_and(|dl| std::time::Instant::now() >= dl)
        {
            return Err("wake briefing read budget expired".into());
        }
        res
    }

    /// Walk genuine summaries across sessions in the same read transaction
    /// as their sources. Skipped copies and lost sources do not consume slots.
    pub(crate) fn checkpoints(
        &self,
        deadline: Option<std::time::Instant>,
        visit: impl FnMut(Window, usize) -> bool,
    ) -> Result<(), String> {
        let Some(conn) = self.history.verbatim() else {
            return Ok(());
        };
        let read = || self.checkpoint_snapshot(conn, deadline, visit);
        match deadline {
            Some(dl) => her_memory::run_sql_within(conn, dl, read)?,
            None => read(),
        }
    }

    fn checkpoint_snapshot(
        &self,
        conn: &Connection,
        deadline: Option<std::time::Instant>,
        mut visit: impl FnMut(Window, usize) -> bool,
    ) -> Result<(), String> {
        let tx = conn.unchecked_transaction().map_err(|_| STORAGE_ERROR)?;
        let bounds = Bounds::load(&tx, self.key).map_err(|_| STORAGE_ERROR)?;
        let mut stmt = tx
            .prepare(
                "SELECT e.payload FROM events e JOIN sessions s ON s.id=e.session_id
             JOIN verbatim_state v ON v.conversation=s.conversation
             WHERE s.conversation=?1 AND e.kind='checkpoint' AND e.seq>v.event_floor
             ORDER BY e.seq DESC",
            )
            .map_err(|_| STORAGE_ERROR)?;
        let mut rows = stmt.query([self.key]).map_err(|_| STORAGE_ERROR)?;
        loop {
            if deadline.is_some_and(|dl| std::time::Instant::now() >= dl) {
                return Err("wake briefing read budget expired".into());
            }
            let Some(row) = rows.next().map_err(|_| STORAGE_ERROR)? else {
                break;
            };
            let payload: String = row.get(0).map_err(|_| STORAGE_ERROR)?;
            let mut checkpoint: Value =
                serde_json::from_str(&payload).map_err(|_| STORAGE_ERROR)?;
            if checkpoint["newSummary"] != true || !checkpoint["summary"].is_string() {
                continue;
            }
            let links: Vec<Anchor> =
                serde_json::from_value(if checkpoint.get("freshAnchors").is_some() {
                    checkpoint["freshAnchors"].take()
                } else {
                    checkpoint["anchors"].take()
                })
                .map_err(|_| STORAGE_ERROR)?;
            if !links.is_empty() {
                let window = self.pinned_window_within(&tx, &bounds, &links, deadline)?;
                if !visit(window, links.len()) {
                    break;
                }
            }
        }
        Ok(())
    }

    fn pinned_window_within(
        &self,
        tx: &Connection,
        bounds: &Bounds,
        links: &[Anchor],
        deadline: Option<std::time::Instant>,
    ) -> Result<Window, String> {
        if deadline.is_some_and(|dl| std::time::Instant::now() >= dl) {
            return Err("wake briefing read budget expired".into());
        }
        let mut window = Window {
            earliest: bounds.earliest,
            ..Default::default()
        };
        let mut stmt = tx
            .prepare(&format!(
                "{SELECT} WHERE {SCOPED_ROW} AND m.seq=?2 AND m.source=?3 AND m.at_ms=?4"
            ))
            .map_err(|_| STORAGE_ERROR)?;
        for link in links {
            if deadline.is_some_and(|dl| std::time::Instant::now() >= dl) {
                return Err("wake briefing read budget expired".into());
            }
            #[cfg(test)]
            TEST_PINNED_ANCHOR_QUERIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let row = stmt
                .query_row(
                    params![self.key, link.seq, link.source, link.at_ms],
                    |row| self.message(row),
                )
                .optional()
                .map_err(|_| STORAGE_ERROR)?;
            if let Some(message) = row {
                window.messages.push(message);
            } else {
                let status = bounds.availability(link.seq, link.seq);
                window.availability.cleared |= status.cleared;
                window.availability.uncaptured |= status.uncaptured;
                window.availability.pruned |= status.pruned;
                window.availability.missing = true;
            }
            #[cfg(test)]
            AFTER_PINNED_ANCHOR_HOOK.with(|slot| {
                if let Some(hook) = slot.borrow_mut().as_mut() {
                    hook();
                }
            });
        }
        Ok(window)
    }

    /// Resolve from the journal's immutable event key, never by text or sequence.
    pub(crate) fn inbound(&self, event_key: &str) -> Result<Option<Message>, String> {
        let Some(db) = self.history.verbatim() else {
            return Ok(None);
        };
        let sql=format!("{SELECT} JOIN verbatim_receipts r ON r.conversation=m.conversation
            AND r.seq=m.seq AND r.source=m.source WHERE {SCOPED_ROW} AND r.identity=?2 AND m.direction='inbound'");
        db.query_row(
            &sql,
            params![self.key, super::inbound_receipt(event_key)],
            |r| self.message(r),
        )
        .optional()
        .map_err(|_| STORAGE_ERROR.into())
    }

    pub(crate) fn excluded(&self, seq: i64) -> Result<bool, String> {
        let Some(db) = self.history.verbatim() else {
            return Ok(true);
        };
        let tx = db.unchecked_transaction().map_err(|_| STORAGE_ERROR)?;
        let condition = super::excluded_original_sql(&tx, "?2").map_err(|_| STORAGE_ERROR)?;
        let mut denied = tx
            .prepare_cached(&format!("SELECT {condition}"))
            .map_err(|_| STORAGE_ERROR)?;
        denied
            .query_row(params![self.key, seq], |row| row.get(0))
            .map_err(|_| STORAGE_ERROR.into())
    }

    pub(crate) fn has_denied_replies(
        &self,
        positions: &[i64],
        revision: i64,
    ) -> Result<bool, String> {
        if positions.is_empty() {
            return Ok(false);
        }
        let Some(db) = self.history.verbatim() else {
            return Ok(false);
        };
        let tx = db.unchecked_transaction().map_err(|_| STORAGE_ERROR)?;
        let cleared = super::cleared_reply_sql(&tx).map_err(|_| STORAGE_ERROR)?;
        let stale = super::super::denied_reply_grant_sql("?3", true);
        let mut denied = tx
            .prepare_cached(&format!(
                "SELECT EXISTS(SELECT 1 FROM events e JOIN sessions s ON s.id=e.session_id
                 WHERE s.conversation=?1 AND e.seq=?2 AND e.kind='assistant'
                   AND ({cleared} OR {stale}))"
            ))
            .map_err(|_| STORAGE_ERROR)?;
        for position in positions {
            if denied
                .query_row(params![self.key, position, revision], |row| {
                    row.get::<_, bool>(0)
                })
                .map_err(|_| STORAGE_ERROR)?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Check the receipt on the exact latest Checkpoint read by preparation.
    pub(crate) fn checkpoint_learning_current(
        &self,
        session: &str,
        through: i64,
        summary: &str,
        reply_epoch: &str,
        revision: i64,
    ) -> Result<bool, String> {
        let Some(db) = self.history.verbatim() else {
            return Ok(false);
        };
        db.query_row(
            "SELECT json_extract(e.payload,'$.through') IS ?3
                AND json_extract(e.payload,'$.summary') IS ?4
                AND json_extract(e.payload,'$.learningBasis.replyEpoch') IS ?5
                AND json_extract(e.payload,'$.learningBasis.revision') IS ?6
             FROM events e JOIN sessions s ON s.id=e.session_id
             WHERE s.conversation=?1 AND s.id=?2 AND e.kind='checkpoint'
             ORDER BY e.seq DESC LIMIT 1",
            params![self.key, session, through, summary, reply_epoch, revision],
            |row| row.get(0),
        )
        .optional()
        .map(Option::unwrap_or_default)
        .map_err(|_| STORAGE_ERROR.into())
    }

    pub(crate) fn sequence(&self, seq: i64) -> Result<Detail, String> {
        let window = self.range(seq, seq, 1)?;
        Ok(match window.messages.into_iter().next() {
            Some(message) => Detail::Found(message),
            None => Detail::Unavailable(window.availability),
        })
    }

    /// Only a genuine legacy transport miss permits a fallback. Sequence IDs are
    /// never reinterpreted as gateway IDs and a clear also covers unrecorded history.
    pub(crate) fn transport(&self, id: &str) -> Result<Detail, String> {
        let id = id.trim();
        if id.is_empty() {
            return Err(INVALID.into());
        }
        let Some(conn) = self.history.verbatim() else {
            return Ok(Detail::LegacyMiss);
        };
        let tx = conn.unchecked_transaction().map_err(|_| STORAGE_ERROR)?;
        let bounds = Bounds::load(&tx, self.key).map_err(|_| STORAGE_ERROR)?;
        let receipt: Option<(i64, String)> = tx
            .query_row(
                "SELECT seq,source FROM verbatim_receipts WHERE conversation=?1 AND transport=?2",
                params![self.key, fingerprint(id)],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|_| STORAGE_ERROR)?;
        let Some((seq, source)) = receipt else {
            return Ok(if bounds.clear_epoch.is_empty() {
                Detail::LegacyMiss
            } else {
                Detail::Unavailable(Availability {
                    cleared: true,
                    ..Default::default()
                })
            });
        };
        let message = tx
            .query_row(
                &format!("{SELECT} WHERE {SCOPED_ROW} AND m.seq=?2 AND m.source=?3"),
                params![self.key, seq, source],
                |r| self.message(r),
            )
            .optional()
            .map_err(|_| STORAGE_ERROR)?;
        if seq == 0 {
            return Ok(Detail::Unavailable(Availability {
                cleared: !bounds.clear_epoch.is_empty(),
                missing: true,
                ..Default::default()
            }));
        }
        let mut status = bounds.availability(seq, seq);
        status.missing = !status.cleared && !status.pruned;
        Ok(message
            .map(Detail::Found)
            .unwrap_or(Detail::Unavailable(status)))
    }

    pub(crate) fn range(&self, from: i64, to: i64, limit: usize) -> Result<Window, String> {
        self.window(from, to, None, limit)
    }

    pub(crate) fn around(&self, seq: i64, limit: usize) -> Result<Window, String> {
        if seq < 1 || limit == 0 {
            return Err(INVALID.into());
        }
        let width = limit.min(20) as i64;
        let from = (seq - width / 2).max(1);
        self.window(from, seq.saturating_add((width - 1) / 2), Some(seq), limit)
    }

    fn window(
        &self,
        from: i64,
        to: i64,
        center: Option<i64>,
        limit: usize,
    ) -> Result<Window, String> {
        if from < 1 || to < from || limit == 0 {
            return Err(INVALID.into());
        }
        let Some(conn) = self.history.verbatim() else {
            return Ok(Window::uncaptured());
        };
        let tx = conn.unchecked_transaction().map_err(|_| STORAGE_ERROR)?;
        let bounds = Bounds::load(&tx, self.key).map_err(|_| STORAGE_ERROR)?;
        let mut availability = bounds.availability(from, to);
        let mut stmt = tx
            .prepare(&format!(
                "{SELECT} WHERE {SCOPED_ROW} AND m.seq BETWEEN ?2 AND ?3 ORDER BY m.seq LIMIT ?4"
            ))
            .map_err(|_| STORAGE_ERROR)?;
        let mut messages = stmt
            .query_map(params![self.key, from, to, limit.min(20) as i64], |r| {
                self.message(r)
            })
            .map_err(|_| STORAGE_ERROR)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|_| STORAGE_ERROR)?;
        if center.is_some_and(|seq| !messages.iter().any(|m| m.seq == seq)) {
            messages.clear();
        }
        availability.missing = messages.len() as i64 != to - from + 1;
        Ok(Window {
            messages,
            availability,
            earliest: bounds.earliest,
        })
    }

    #[cfg(test)]
    pub(crate) fn search(&self, query: &str, limit: usize) -> Result<Window, String> {
        self.matching(Some(query), limit, |_| true)
    }

    /// Both FTS and speaker-only/date-only reads apply all visible predicates in
    /// one scoped snapshot. The predicate must do no I/O or acquire any gate.
    pub(crate) fn matching(
        &self,
        query: Option<&str>,
        limit: usize,
        include: impl Fn(&Message) -> bool,
    ) -> Result<Window, String> {
        let mut terms = query.map(her_memory::segment).unwrap_or_default();
        terms.sort_unstable();
        terms.dedup();
        if (query.is_some() && terms.is_empty()) || limit == 0 {
            return Err(INVALID.into());
        }
        let Some(conn) = self.history.verbatim() else {
            return Ok(Window::uncaptured());
        };
        let tx = conn.unchecked_transaction().map_err(|_| STORAGE_ERROR)?;
        let bounds = Bounds::load(&tx, self.key).map_err(|_| STORAGE_ERROR)?;
        let filter = terms
            .iter()
            .map(|term| format!("\"{term}\""))
            .collect::<Vec<_>>()
            .join(" AND ");
        let sql = if query.is_some() {
            format!(
                "{SELECT} JOIN verbatim_fts f ON m.id=f.rowid
                WHERE {SCOPED_ROW} AND f.conversation=?1 AND verbatim_fts MATCH ?2
                ORDER BY f.rowid DESC"
            )
        } else {
            format!("{SELECT} WHERE {SCOPED_ROW} ORDER BY m.seq DESC")
        };
        let mut stmt = tx.prepare(&sql).map_err(|_| STORAGE_ERROR)?;
        let mut rows = if query.is_some() {
            stmt.query(params![self.key, filter])
        } else {
            stmt.query([self.key])
        }
        .map_err(|_| STORAGE_ERROR)?;
        let mut messages = Vec::new();
        while let Some(row) = rows.next().map_err(|_| STORAGE_ERROR)? {
            let message = self.message(row).map_err(|_| STORAGE_ERROR)?;
            if !include(&message) {
                continue;
            }
            // Neither a raw match nor a word in a redaction marker is visible evidence.
            let visible_match = || {
                let words = her_memory::segment(
                    &message
                        .text
                        .replace(crate::model_view::REDACTION, " ")
                        .replace("[REDACTED]", " ")
                        .replace("***", " "),
                );
                terms.iter().all(|term| words.contains(term))
            };
            if terms.is_empty() || visible_match() {
                messages.push(message);
                if messages.len() == limit.min(20) {
                    break;
                }
            }
        }
        Ok(Window {
            messages,
            availability: bounds.availability(1, i64::MAX),
            earliest: bounds.earliest,
        })
    }
}

impl Window {
    fn uncaptured() -> Self {
        Self {
            availability: Availability {
                uncaptured: true,
                ..Default::default()
            },
            ..Default::default()
        }
    }
}
